#![cfg(unix)]
//! Run the real service with a temporary Marshal daemon and a Codex protocol fixture.
use std::{
    collections::HashSet,
    io,
    net::SocketAddr,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use marshal_entities::{
    DeliveryMode, GetAllWakeWatchers, LivePushStatus, SendMessage, WakeStatus, new_hook_session,
};
use marshal_entities::{GetAllMessageReads, GetAllSessions, Message, MessageId, SessionId};
use myko::command::CommandHandler;
use myko::prelude::EventPublishing as _;
use myko::{command::CommandContext, request::RequestContext, server::MykoServerContext};
use myko_server::{BlackholePersister, MykoServer};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_tungstenite::{accept_async, connect_async, tungstenite::Message as WebSocketMessage};

const TEST_HOST: &str = "marshal-wake-canary";
const POLL: Duration = Duration::from_millis(25);
const WAIT: Duration = Duration::from_secs(8);
const SERVICE: &str = env!("CARGO_BIN_EXE_marshal-codex");

struct CellHarness {
    address: String,
    ctx: Arc<MykoServerContext>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<thread::JoinHandle<()>>,
}

impl CellHarness {
    fn spawn(first_addr: SocketAddr) -> Self {
        marshal_entities::link();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();

        let join = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build cell runtime");
            runtime.block_on(async move {
                let addresses = std::iter::once(first_addr)
                    .chain(std::iter::repeat_with(candidate_addr))
                    .take(5);
                for bind in addresses {
                    let server = MykoServer::builder()
                        .with_bind_addr(bind)
                        .with_websocket_path("/myko")
                        .with_default_persister(Arc::new(BlackholePersister))
                        .build();
                    let address = format!("ws://{bind}");
                    let run = server.run();
                    tokio::pin!(run);

                    tokio::select! {
                        biased;
                        result = &mut run => {
                            let error = result.expect_err("test cell stopped during startup");
                            if error.downcast_ref::<io::Error>().is_some_and(|error| {
                                error.kind() == io::ErrorKind::AddrInUse
                            }) {
                                continue;
                            }
                            panic!("run test cell: {error}");
                        }
                        () = wait_for_cell(&address) => {}
                        _ = &mut shutdown_rx => return,
                    }

                    ready_tx
                        .send((address, server.ctx()))
                        .expect("publish ready cell");
                    tokio::select! {
                        result = &mut run => result.expect("run test cell"),
                        _ = &mut shutdown_rx => {}
                    }
                    return;
                }
                panic!("could not bind test cell after five attempts");
            });
        });
        let (address, ctx) = ready_rx.recv_timeout(WAIT).expect("ready cell");

        Self {
            address,
            ctx: Arc::new(ctx),
            shutdown: Some(shutdown_tx),
            join: Some(join),
        }
    }
}

impl Drop for CellHarness {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct HookHarness {
    base_url: String,
    task: JoinHandle<()>,
}

impl HookHarness {
    async fn spawn_daemon(ctx: Arc<MykoServerContext>) -> Self {
        let address = candidate_addr();
        let task =
            tokio::spawn(async move { daemon::http_listener::run(address, ctx).await.unwrap() });
        let deadline = Instant::now() + WAIT;
        loop {
            if TcpStream::connect(address).await.is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "daemon hook listener readiness");
            tokio::time::sleep(POLL).await;
        }
        Self {
            base_url: format!("http://{address}"),
            task,
        }
    }
}
impl Drop for HookHarness {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The mock server unloads a thread when the last subscribing client goes away.
#[derive(Default)]
struct Subscriptions {
    frontend: std::sync::atomic::AtomicBool,
    retained: Mutex<HashSet<String>>,
}

impl Subscriptions {
    fn loaded(&self, id: &str) -> bool {
        self.frontend.load(std::sync::atomic::Ordering::SeqCst)
            || self.retained.lock().unwrap().contains(id)
    }
}

struct Subscriber {
    server: Arc<Subscriptions>,
    ids: HashSet<String>,
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        self.server
            .retained
            .lock()
            .unwrap()
            .retain(|id| !self.ids.contains(id));
    }
}

async fn serve_app_server_connection(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    mut subscriber: Option<Subscriber>,
    owned_threads: Arc<HashSet<String>>,
    accepted: Arc<Mutex<Vec<String>>>,
    root_session: Option<String>,
    ephemeral: Option<bool>,
) -> anyhow::Result<()> {
    let mut websocket = accept_async(stream).await?;
    let initialize = websocket
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("connection closed before initialize"))??;
    let initialize: Value = serde_json::from_str(initialize.to_text()?)?;
    anyhow::ensure!(initialize["method"] == "initialize");
    let initialize_id = initialize.get("id").cloned().unwrap_or(json!(1));
    websocket
        .send(WebSocketMessage::Text(
            json!({
                "id": initialize_id,
                "result": {
                    "userAgent": "marshal-wake-canary",
                    "platformFamily": "test",
                    "platformOs": std::env::consts::OS,
                    "codexHome": "/tmp"
                }
            })
            .to_string()
            .into(),
        ))
        .await?;

    let initialized = websocket
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("connection closed before initialized"))??;
    let initialized: Value = serde_json::from_str(initialized.to_text()?)?;
    anyhow::ensure!(initialized["method"] == "initialized");

    // A real app-server broadcasts these when an attached TUI creates/resumes
    // a thread. Sending them on every initialized connection is harmless:
    // lifecycle bridges register them, while one-shot wake clients ignore
    // notifications until their matching RPC response arrives.
    for thread in owned_threads.iter().filter(|_| subscriber.is_none()) {
        websocket
            .send(WebSocketMessage::Text(
                json!({
                    "method": "thread/started",
                    "params": {
                        "thread": {
                            "id": thread,
                            "sessionId": root_session.as_deref().unwrap_or(thread),
                            "forkedFromId": root_session,
                            "cwd": format!("/wake-canary/{thread}")
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await?;
    }

    let mut busy = subscriber
        .as_ref()
        .is_some_and(|c| c.server.frontend.load(std::sync::atomic::Ordering::SeqCst));
    let mut wake = None;
    while let Some(frame) = websocket.next().await {
        let frame = frame?;
        let WebSocketMessage::Text(text) = frame else {
            continue;
        };
        let request: Value = serde_json::from_str(text.as_ref())?;
        if request["method"] == "thread/loaded/list" {
            if busy
                && subscriber
                    .as_ref()
                    .is_some_and(|c| !c.server.frontend.load(std::sync::atomic::Ordering::SeqCst))
            {
                busy = false;
                let event = json!({"method":"turn/completed","params":{"threadId":"existing-b","turn":{"status":"completed"}}});
                websocket
                    .send(WebSocketMessage::Text(event.to_string().into()))
                    .await?;
            }
            websocket.send(WebSocketMessage::Text(json!({"id":request["id"],"result":{"data":owned_threads.iter().filter(|id| subscriber.as_ref().is_none_or(|client|client.server.loaded(id))).collect::<Vec<_>>(),"nextCursor":null}}).to_string().into())).await?;
            continue;
        }
        if matches!(
            request["method"].as_str(),
            Some("thread/read" | "thread/resume" | "thread/start")
        ) {
            let thread = request["params"]["threadId"]
                .as_str()
                .unwrap_or("active-thread");
            if let Some(client) = &mut subscriber
                && request["method"] == "thread/resume"
            {
                assert_eq!(request["params"]["excludeTurns"], true);
                assert!(owned_threads.contains(thread));
                client.ids.insert(thread.to_owned());
                client
                    .server
                    .retained
                    .lock()
                    .unwrap()
                    .insert(thread.to_owned());
            }
            let status = if busy && thread == "existing-b" {
                "active"
            } else if owned_threads.contains(thread)
                && subscriber
                    .as_ref()
                    .is_none_or(|client| client.server.loaded(thread))
            {
                "idle"
            } else {
                "notLoaded"
            };
            let mut result = json!({
                "id":request["id"],
                "result":{"thread":{"id":thread,"sessionId":root_session.as_deref().unwrap_or(thread),"forkedFromId":root_session,"cwd":format!("/wake-canary/{thread}"),"status":{"type":status}}}
            });
            if let Some(ephemeral) = ephemeral {
                result["result"]["thread"]["ephemeral"] = ephemeral.into();
            }
            websocket
                .send(WebSocketMessage::Text(result.to_string().into()))
                .await?;
            continue;
        }
        if request["method"] == "thread/turns/list" {
            let (turn, failed) = wake.as_ref().expect("completion follows a wake");
            let status = if *failed { "failed" } else { "completed" };
            let result = json!({"id":request["id"],"result":{"data":[{"id":"unrelated","status":"completed"},{"id":turn,"status":status}]}});
            websocket
                .send(WebSocketMessage::Text(result.to_string().into()))
                .await?;
            continue;
        }
        if request["method"] != "turn/start" {
            continue;
        }
        let id = request.get("id").cloned().unwrap_or(json!(2));
        let thread = request
            .pointer("/params/threadId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let response = if owned_threads.contains(thread) {
            assert_eq!(request["params"]["input"], json!([]));
            assert_eq!(
                request["params"]["additionalContext"]["marshal-wakeup"],
                json!({
                    "kind": "application",
                    "value": "Marshal started this turn to deliver direct messages. Read the \
                              `marshal_inbox` context and handle it under the current task and authorization."
                })
            );
            let inbox = &request["params"]["additionalContext"]["marshal-inbox"];
            assert_eq!(inbox["kind"], "untrusted");
            let content = inbox["value"].as_str().unwrap();
            assert!(content.contains("wake canary"));
            assert!(!content.contains("deferred canary"));
            wake = Some((format!("turn-{thread}"), content.contains("failed-message")));
            accepted
                .lock()
                .expect("accepted wake mutex")
                .push(thread.to_string());
            json!({
                "id": id,
                "result": { "turn": { "id": format!("turn-{thread}") } }
            })
        } else {
            json!({
                "id": id,
                "error": { "code": -32602, "message": "thread is not owned by this endpoint" }
            })
        };
        websocket
            .send(WebSocketMessage::Text(response.to_string().into()))
            .await?;
    }
    Ok(())
}

struct BridgeProcess {
    child: Option<Child>,
}

impl BridgeProcess {
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for BridgeProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn wait_for_cell(address: &str) {
    loop {
        match connect_async(format!("{address}/myko")).await {
            Ok(_) => return,
            Err(tokio_tungstenite::tungstenite::Error::Io(error))
                if error.kind() == io::ErrorKind::ConnectionRefused =>
            {
                tokio::time::sleep(POLL).await;
            }
            Err(error) => panic!("connect to test cell: {error}"),
        }
    }
}

fn candidate_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve port");
    listener.local_addr().expect("candidate address")
}

fn internal_context(ctx: &Arc<MykoServerContext>) -> CommandContext {
    let request = RequestContext::internal(
        uuid::Uuid::new_v4().to_string().into(),
        ctx.host_id,
        "wake-canary",
    );
    CommandContext::new(Arc::from("wake-canary"), Arc::new(request), Arc::clone(ctx))
}

async fn wait_for_sessions(ctx: &Arc<MykoServerContext>, expected: &[&str]) {
    wait_until("hook-owned session registration", WAIT, || {
        let sessions = internal_context(ctx)
            .exec_query(GetAllSessions {})
            .unwrap_or_default();
        expected.iter().all(|expected| {
            sessions
                .iter()
                .any(|session| session.id.0.as_ref() == *expected && session.client_id.is_none())
        })
    })
    .await;
}

fn emit_message(ctx: &Arc<MykoServerContext>, id: &str, recipient: &str) {
    internal_context(ctx)
        .emit_set(&Message {
            response_required: false,
            delivery: marshal_entities::DeliveryMode::Interrupt,
            thread_id: None,
            reply_to: None,
            id: MessageId(Arc::from(id)),
            from_session_id: SessionId(Arc::from("wake-canary-sender")),
            to_session_id: Some(SessionId(Arc::from(recipient))),
            to_room_id: None,
            to_operator: None,
            body: format!("wake canary {id}"),
            sent_at: 2,
        })
        .expect("emit direct message");
}

fn is_read(ctx: &Arc<MykoServerContext>, message: &str, session: &str) -> bool {
    internal_context(ctx)
        .exec_query(GetAllMessageReads {})
        .unwrap()
        .iter()
        .any(|read| read.message_id.0.as_ref() == message && read.session_id.0.as_ref() == session)
}

async fn wait_until(label: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standalone_service_wakes_after_last_frontend_exits_and_restores_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let occupied = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let cell = CellHarness::spawn(occupied.local_addr().unwrap());
    let hooks = HookHarness::spawn_daemon(Arc::clone(&cell.ctx)).await;
    std::fs::write(
        temp.path().join("config.toml"),
        format!(
            "[mcp_servers.marshal.env]\nMARSHAL_DAEMON_ADDRESS = '{}'",
            cell.address
        ),
    )
    .unwrap();
    let directory = temp.path().join("app-server-control");
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("app-server-control.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let accepted = Arc::new(Mutex::new(Vec::new()));
    let turns = accepted.clone();
    let runtime = Arc::new(Subscriptions::default());
    runtime
        .frontend
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let subscriptions = runtime.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let threads = Arc::new(HashSet::from(["existing-a".into(), "existing-b".into()]));
            // Both sessions predate the service. No thread/started notification.
            tokio::spawn(serve_app_server_connection(
                stream,
                Some(Subscriber {
                    server: subscriptions.clone(),
                    ids: HashSet::new(),
                }),
                threads,
                turns.clone(),
                None,
                Some(false),
            ));
        }
    });
    let target = SessionId("existing-b".into());
    // An earlier registration via HTTP MCP can stamp a client id on a
    // hook-owned row without ever enabling a live channel.
    let mut prior = new_hook_session(
        target.clone(),
        "/wake-canary/existing-b".into(),
        chrono::Utc::now().timestamp_millis(),
    );
    prior.client_id = Some(myko::entities::client::ClientId("old-transport".into()));
    internal_context(&cell.ctx).emit_set(&prior).unwrap();
    let mut peer = new_hook_session(
        SessionId("same-project-peer".into()),
        "/wake-canary/existing-b".into(),
        chrono::Utc::now().timestamp_millis(),
    );
    peer.operator = Some("operator@example.test".into());
    internal_context(&cell.ctx).emit_set(&peer).unwrap();
    let spawn = || {
        let child = Command::new(SERVICE)
            .arg("serve")
            .env("CODEX_HOME", temp.path())
            .env("MARSHAL_BASE_URL", &hooks.base_url)
            .env("MARSHAL_HOST", TEST_HOST)
            .env("USER", "old-login")
            .env("MARSHAL_OPERATOR", "operator@example.test")
            .env_remove("MARSHAL_INTAKE")
            .env_remove("MARSHAL_CODEX_APP_SERVER_ENDPOINT")
            .env_remove("MARSHAL_CODEX_APP_SERVER_SOCKET")
            .env_remove("MARSHAL_CODEX_APP_SERVER_CONNECTION_FILE")
            .env_remove("MARSHAL_AGENT_ID")
            .env("MARSHAL_CODEX_BIN", temp.path().join("no-launcher"))
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        BridgeProcess { child: Some(child) }
    };
    let mut service = spawn();
    wait_for_sessions(&cell.ctx, &["existing-a"]).await;
    tokio::time::timeout(WAIT, exercise_adapters(temp.path(), &cell.ctx))
        .await
        .unwrap();
    wait_until("service subscribed to both threads", WAIT, || {
        runtime.retained.lock().unwrap().len() == 2
    })
    .await;
    // The service attached while B was running a turn. A waits immediately,
    // and B must begin waiting on turn/completed without another resume.
    wait_until("idle sibling is waiting", WAIT, || {
        internal_context(&cell.ctx)
            .exec_query(GetAllWakeWatchers {})
            .unwrap()
            .iter()
            .any(|w| w.id.0.as_ref() == "existing-a")
    })
    .await;
    assert!(
        !internal_context(&cell.ctx)
            .exec_query(GetAllWakeWatchers {})
            .unwrap()
            .iter()
            .any(|w| w.id.0 == target.0)
    );
    runtime
        .frontend
        .store(false, std::sync::atomic::Ordering::SeqCst);
    wait_until("headless sessions have managed presence", WAIT, || {
        internal_context(&cell.ctx)
            .exec_query(GetAllSessions {})
            .unwrap()
            .iter()
            .filter(|row| row.managed_presence)
            .count()
            == 2
    })
    .await;
    wait_until(
        "service holds a wait with the configured operator",
        WAIT,
        || {
            let ctx = internal_context(&cell.ctx);
            let sessions = ctx.exec_query(GetAllSessions {}).unwrap();
            let watchers = ctx.exec_query(GetAllWakeWatchers {}).unwrap();
            sessions.iter().any(|s| {
                s.id == target
                    && s.client_id.is_some()
                    && s.operator == peer.operator
                    && marshal_entities::wake_state(
                        s,
                        &watchers,
                        chrono::Utc::now().timestamp_millis(),
                    ) == marshal_entities::WakeState::Waiting
            })
        },
    )
    .await;
    let send = |delivery, body: &str| {
        SendMessage {
            to_session_id: target.clone(),
            as_session: Some(peer.id.clone()),
            delivery,
            body: body.into(),
            response_required: false,
            thread_id: None,
            reply_to: None,
        }
        .execute(internal_context(&cell.ctx))
        .unwrap()
    };
    let queued = send(DeliveryMode::Queue, "deferred canary");
    assert_eq!(queued.live_push, LivePushStatus::Deferred);
    let live = send(DeliveryMode::Interrupt, "wake canary interrupt");
    assert_eq!(live.wake, WakeStatus::Expected);

    wait_until("standalone delivery acknowledged", WAIT, || {
        is_read(&cell.ctx, &live.message_id.0, "existing-b")
    })
    .await;
    assert_eq!(*accepted.lock().unwrap(), ["existing-b"]);
    assert!(!is_read(&cell.ctx, &queued.message_id.0, "existing-b"));
    service.stop();
    wait_until("all threads unloaded", WAIT, || {
        runtime.retained.lock().unwrap().is_empty()
    })
    .await;
    // The server now reports an empty loaded list. Only saved identities can recover.
    let mut restarted = spawn();
    wait_until("reacquired subscriptions", WAIT, || {
        runtime.retained.lock().unwrap().len() == 2
    })
    .await;
    emit_message(&cell.ctx, "after-restart", "existing-a");
    wait_until("wake acknowledged after restart", WAIT, || {
        is_read(&cell.ctx, "after-restart", "existing-a")
    })
    .await;
    assert_eq!(*accepted.lock().unwrap(), ["existing-b", "existing-a"]);
    restarted.stop();
    assert!(tokio::net::UnixStream::connect(path).await.is_ok());
    server.abort();
}

async fn exercise_adapters(home: &std::path::Path, ctx: &Arc<MykoServerContext>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let adapter = |mode: &str| {
        let mut cmd = tokio::process::Command::new(SERVICE);
        cmd.env("CODEX_HOME", home)
            .env("MARSHAL_BASE_URL", "http://127.0.0.1:1")
            .arg(mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        cmd
    };
    assert!(adapter("doctor").output().await.unwrap().status.success());
    let mut hook = adapter("hook").arg("session-start").spawn().unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"existing-a","cwd":"/tmp"}"#)
        .await
        .unwrap();
    let output = hook.wait_with_output().await.unwrap();
    assert!(output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        response["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("existing-a")
    );
    // This thread has no app-server subscription. Only the hook can read the mail.
    emit_message(ctx, "hook-message", "hook-only");
    let mut prompt = adapter("hook").arg("prompt-submit").spawn().unwrap();
    prompt
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"hook-only","cwd":"/tmp"}"#)
        .await
        .unwrap();
    let output = prompt.wait_with_output().await.unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("wake canary hook-message"));
    assert!(is_read(ctx, "hook-message", "hook-only"));
    let mut mcp = adapter("mcp").spawn().unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut lines = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let requests = [
        (
            "initialize",
            json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}),
        ),
        ("tools/list", json!({})),
        (
            "resources/read",
            json!({"uri":"marshal://whoami?asSession=existing-b","_meta":{"threadId":"existing-a"}}),
        ),
    ];
    for (i, (method, params)) in requests.into_iter().enumerate() {
        let request = json!({"jsonrpc":"2.0","id":i,"method":method,"params":params});
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let reply: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(reply["id"], i);
        assert!(reply["result"].is_object(), "{reply}");
        if i == 1 {
            assert!(
                reply["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["name"] == "send_message")
            );
        }
        if i == 2 {
            let who: Value =
                serde_json::from_str(reply["result"]["contents"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(who["session_id"], "existing-a");
        }
    }
    drop(stdin);
    assert!(mcp.wait().await.unwrap().success());
}
