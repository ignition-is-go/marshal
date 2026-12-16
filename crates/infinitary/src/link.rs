//! One autoreconnecting WebSocket to the Marshal daemon, built on Marshal's
//! own client stack (`myko` and `marshal-entities`). The service registers a
//! `Session` over it and keeps that session alive; the MCP half uses it
//! without registering anything and acts as the service's session through
//! `asSession`.

use std::any::Any;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyphae::{Cell, CellImmutable, Gettable as _, Signal, Watchable as _};
use marshal_entities::{
    AckMessages, AckMessagesResult, GetAllSessionNicknames, GetAllSessions, JoinRoom,
    JoinRoomResult, LeaveRoom, LeaveRoomResult, MessageId, NotifyChannel, ReadMessages,
    ReadMessagesResult, RegisterSession, SendMessage, SendMessageResult, Session, SessionId,
    SessionNickname, SetSessionCurrentTask, SetSessionLastActivityAt,
};
use myko::client::{ConnectionStatus, MykoClient};
use tokio::sync::mpsc;

/// A disconnected myko client keeps a command pending while it reconnects, so bound every call.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a command did not return an answer. `Disconnected` is known not sent;
/// `Timeout` may have been sent; `Rejected` is Marshal's own refusal of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    Disconnected,
    Timeout(String),
    Rejected(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => f.write_str("marshal is disconnected"),
            Self::Timeout(what) => write!(f, "marshal command {what} timed out"),
            Self::Rejected(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for LinkError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkEvent {
    /// A live push arrived. Its body is ignored on purpose: the service re-reads the durable message.
    Notify,
    Connection(bool),
}

pub type LinkResult<T> = Result<T, LinkError>;

/// What the service and the MCP server need of Marshal. Tests stand in for it with an in-memory fake.
pub trait Link: Send + Sync + 'static {
    /// Begin connecting. Call once, from inside the runtime.
    fn start(&self);
    /// Disconnect without deleting the session row. The first mate's session is
    /// durable: peers can keep messaging it while the service restarts, and the
    /// service drains that mail on start. The daemon's own sweeper reaps a row
    /// whose service never comes back.
    fn stop(&self);
    /// The stream of live pushes and connection changes. Take it once.
    fn events(&self) -> mpsc::UnboundedReceiver<LinkEvent>;
    fn is_connected(&self) -> bool;
    /// Publish (or republish) the session row, and keep it for re-registering after a reconnect.
    fn set_session(&self, row: Session);
    fn session_row(&self, id: &str) -> Option<Session>;
    fn roster(&self) -> Vec<Session>;
    fn nickname_for(&self, id: &str) -> String;

    fn read_messages(
        &self,
        command: ReadMessages,
    ) -> impl Future<Output = LinkResult<ReadMessagesResult>> + Send;
    fn ack(
        &self,
        command: AckMessages,
    ) -> impl Future<Output = LinkResult<AckMessagesResult>> + Send;
    fn send_message(
        &self,
        command: SendMessage,
    ) -> impl Future<Output = LinkResult<SendMessageResult>> + Send;
    fn join_room(
        &self,
        command: JoinRoom,
    ) -> impl Future<Output = LinkResult<JoinRoomResult>> + Send;
    fn leave_room(
        &self,
        command: LeaveRoom,
    ) -> impl Future<Output = LinkResult<LeaveRoomResult>> + Send;
    fn set_current_task(
        &self,
        session: &str,
        task: Option<String>,
    ) -> impl Future<Output = LinkResult<()>> + Send;
    fn set_last_activity(
        &self,
        session: &str,
        at: i64,
    ) -> impl Future<Output = LinkResult<()>> + Send;
}

pub fn session_id(id: &str) -> SessionId {
    SessionId(Arc::from(id))
}

pub fn message_id(id: &str) -> MessageId {
    MessageId(Arc::from(id))
}

/// Wait for a `send_command` cell to settle, at most `timeout`.
async fn settle<R>(
    cell: Cell<Option<Result<R, String>>, CellImmutable>,
    what: &str,
    timeout: Duration,
) -> LinkResult<R>
where
    R: Clone + std::fmt::Debug + PartialEq + Send + Sync + 'static,
{
    if let Some(result) = cell.get() {
        return result.map_err(LinkError::Rejected);
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<R, String>>();
    let slot = Arc::new(Mutex::new(Some(tx)));
    let guard = cell.subscribe(move |signal| {
        if let Signal::Value(value) = signal
            && let Some(result) = (**value).clone()
            && let Ok(mut slot) = slot.lock()
            && let Some(tx) = slot.take()
        {
            let _ = tx.send(result);
        }
    });
    cell.own(guard);
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(result)) => result.map_err(LinkError::Rejected),
        Ok(Err(_)) => Err(LinkError::Rejected(
            "command response handler dropped".into(),
        )),
        Err(_) => Err(LinkError::Timeout(what.to_string())),
    }
}

pub struct MykoLink {
    client: Arc<MykoClient>,
    address: String,
    connected: Arc<AtomicBool>,
    session: Arc<Mutex<Option<Session>>>,
    sessions: Cell<Vec<Arc<Session>>, CellImmutable>,
    nicknames: Cell<Vec<Arc<SessionNickname>>, CellImmutable>,
    raw_tx: mpsc::UnboundedSender<LinkEvent>,
    raw_rx: Mutex<Option<mpsc::UnboundedReceiver<LinkEvent>>>,
    out_tx: mpsc::UnboundedSender<LinkEvent>,
    out_rx: Mutex<Option<mpsc::UnboundedReceiver<LinkEvent>>>,
    guards: Mutex<Vec<Box<dyn Any + Send>>>,
}

impl MykoLink {
    pub fn new(address: &str) -> Self {
        marshal_entities::link();
        let client = Arc::new(MykoClient::new());
        // Subscriptions open before the handshake so they are primed when it completes.
        let sessions = client.watch_query::<GetAllSessions>(GetAllSessions {});
        let nicknames = client.watch_query::<GetAllSessionNicknames>(GetAllSessionNicknames {});
        let (raw_tx, raw_rx) = mpsc::unbounded_channel();
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        Self {
            client,
            address: address.to_string(),
            connected: Arc::new(AtomicBool::new(false)),
            session: Arc::new(Mutex::new(None)),
            sessions,
            nicknames,
            raw_tx,
            raw_rx: Mutex::new(Some(raw_rx)),
            out_tx,
            out_rx: Mutex::new(Some(out_rx)),
            guards: Mutex::new(Vec::new()),
        }
    }

    fn register(client: Arc<MykoClient>, row: Session) {
        tokio::spawn(async move {
            let cell =
                client.send_command::<RegisterSession, ()>(&RegisterSession { session: row });
            if let Err(error) = settle(cell, "RegisterSession", COMMAND_TIMEOUT).await {
                log::warn!("[marshal-infinitary] registration failed: {error}");
            }
        });
    }

    async fn command<R>(
        &self,
        what: &str,
        cell: Cell<Option<Result<R, String>>, CellImmutable>,
    ) -> LinkResult<R>
    where
        R: Clone + std::fmt::Debug + PartialEq + Send + Sync + 'static,
    {
        settle(cell, what, COMMAND_TIMEOUT).await
    }

    fn require_connection(&self) -> LinkResult<()> {
        if self.is_connected() {
            Ok(())
        } else {
            Err(LinkError::Disconnected)
        }
    }
}

impl Link for MykoLink {
    fn start(&self) {
        let Some(mut raw_rx) = self.raw_rx.lock().unwrap().take() else {
            return;
        };

        let tx = self.raw_tx.clone();
        let push_guard = self
            .client
            .on_command::<NotifyChannel, _>(move |_command, _responder| {
                let _ = tx.send(LinkEvent::Notify);
            });
        let tx = self.raw_tx.clone();
        let connected = Arc::clone(&self.connected);
        let status_guard = self.client.connection_status().subscribe(move |signal| {
            if let Signal::Value(status) = signal {
                match &**status {
                    ConnectionStatus::Connected(_) => {
                        connected.store(true, Ordering::SeqCst);
                        let _ = tx.send(LinkEvent::Connection(true));
                    }
                    ConnectionStatus::Disconnected => {
                        connected.store(false, Ordering::SeqCst);
                        let _ = tx.send(LinkEvent::Connection(false));
                    }
                    _ => {}
                }
            }
        });
        self.client.connection_status().own(status_guard);
        self.guards.lock().unwrap().push(Box::new(push_guard));

        // The daemon's roster is in memory: a reconnect, or a daemon restart, loses our row.
        // The pump runs in the runtime, so registering never happens inside a client callback.
        let client = Arc::clone(&self.client);
        let session = Arc::clone(&self.session);
        let out = self.out_tx.clone();
        tokio::spawn(async move {
            while let Some(event) = raw_rx.recv().await {
                if event == LinkEvent::Connection(true)
                    && let Some(row) = session.lock().unwrap().clone()
                {
                    Self::register(Arc::clone(&client), row);
                }
                if out.send(event).is_err() {
                    break;
                }
            }
        });
        self.client.set_address(Some(self.address.clone()));
    }

    fn stop(&self) {
        *self.session.lock().unwrap() = None;
        self.client.disconnect();
        self.connected.store(false, Ordering::SeqCst);
    }

    fn events(&self) -> mpsc::UnboundedReceiver<LinkEvent> {
        self.out_rx
            .lock()
            .unwrap()
            .take()
            .expect("link events are taken once")
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    fn set_session(&self, row: Session) {
        *self.session.lock().unwrap() = Some(row.clone());
        if self.is_connected() {
            Self::register(Arc::clone(&self.client), row);
        }
    }

    fn session_row(&self, id: &str) -> Option<Session> {
        self.sessions
            .get()
            .iter()
            .find(|s| s.id.0.as_ref() == id)
            .map(|s| (**s).clone())
    }

    fn roster(&self) -> Vec<Session> {
        self.sessions.get().iter().map(|s| (**s).clone()).collect()
    }

    fn nickname_for(&self, id: &str) -> String {
        self.nicknames
            .get()
            .iter()
            .find(|n| n.id.0.as_ref() == id)
            .map(|n| n.nickname.clone())
            .unwrap_or_else(|| id.to_string())
    }

    async fn read_messages(&self, command: ReadMessages) -> LinkResult<ReadMessagesResult> {
        self.require_connection()?;
        let cell = self
            .client
            .send_command::<ReadMessages, ReadMessagesResult>(&command);
        self.command("ReadMessages", cell).await
    }

    async fn ack(&self, command: AckMessages) -> LinkResult<AckMessagesResult> {
        self.require_connection()?;
        let cell = self
            .client
            .send_command::<AckMessages, AckMessagesResult>(&command);
        self.command("AckMessages", cell).await
    }

    async fn send_message(&self, command: SendMessage) -> LinkResult<SendMessageResult> {
        self.require_connection()?;
        let cell = self
            .client
            .send_command::<SendMessage, SendMessageResult>(&command);
        self.command("SendMessage", cell).await
    }

    async fn join_room(&self, command: JoinRoom) -> LinkResult<JoinRoomResult> {
        self.require_connection()?;
        let cell = self
            .client
            .send_command::<JoinRoom, JoinRoomResult>(&command);
        self.command("JoinRoom", cell).await
    }

    async fn leave_room(&self, command: LeaveRoom) -> LinkResult<LeaveRoomResult> {
        self.require_connection()?;
        let cell = self
            .client
            .send_command::<LeaveRoom, LeaveRoomResult>(&command);
        self.command("LeaveRoom", cell).await
    }

    async fn set_current_task(&self, session: &str, task: Option<String>) -> LinkResult<()> {
        self.require_connection()?;
        let cell = self
            .client
            .send_command::<SetSessionCurrentTask, ()>(&SetSessionCurrentTask {
                id: session_id(session),
                current_task: task.map(|t| Arc::from(t.as_str())),
            });
        self.command("SetSessionCurrentTask", cell).await
    }

    async fn set_last_activity(&self, session: &str, at: i64) -> LinkResult<()> {
        self.require_connection()?;
        let cell =
            self.client
                .send_command::<SetSessionLastActivityAt, ()>(&SetSessionLastActivityAt {
                    id: session_id(session),
                    last_activity_at: Some(at),
                });
        self.command("SetSessionLastActivityAt", cell).await
    }
}
