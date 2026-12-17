use super::*;
use marshal_entities::{
    MANAGED_PRESENCE_SCAN, ManagedThreadRegistration, ReconcileManagedPresence,
};

type Source = tokio::sync::watch::Receiver<HashSet<String>>;
pub(super) async fn run(endpoint: AppServerEndpoint, daemon: String, source: Source) {
    loop {
        let client = OwnerConnection(MykoClient::new());
        let sessions = client.watch_query::<GetAllSessions>(GetAllSessions {});
        client.set_address(Some(daemon.clone()));
        let result = match &endpoint {
            AppServerEndpoint::WebSocket(address) => match connect_tcp_app_server(address).await {
                Ok(mut socket) => observe(&mut socket, &client, &sessions, &source).await,
                Err(error) => Err(error),
            },
            AppServerEndpoint::Unix(path) => observe_unix(path, &client, &sessions, &source).await,
        };
        client.0.set_address(None);
        if let Err(error) = result {
            log::debug!("[codex-presence] observer generation ended: {error:#}");
        }
        tokio::time::sleep(RETRY_COOLDOWN).await;
    }
}

type Sessions = hyphae::Cell<Vec<Arc<Session>>, hyphae::CellImmutable>;

#[cfg(unix)]
async fn observe_unix(
    path: &Path,
    client: &MykoClient,
    sessions: &Sessions,
    source: &Source,
) -> Result<()> {
    let mut socket = connect_unix_app_server(path).await?;
    observe(&mut socket, client, sessions, source).await
}

#[cfg(not(unix))]
async fn observe_unix(
    _path: &Path,
    _client: &MykoClient,
    _sessions: &Sessions,
    _source: &Source,
) -> Result<()> {
    anyhow::bail!("Unix-domain presence endpoints are unavailable")
}

async fn observe<S>(
    socket: &mut WebSocketStream<S>,
    client: &MykoClient,
    sessions: &Sessions,
    source: &Source,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    initialize_app_server(socket).await?;
    let mut poll = tokio::time::interval(Duration::from_secs(1));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut next_scan = Instant::now();
    let mut request_id = 20_000;
    let mut sequence = 0;
    let mut last_selection = None;
    let mut last_claims: Vec<SessionId> = Vec::new();
    let mut closed = HashSet::<String>::new();
    loop {
        tokio::select! {
            _ = poll.tick() => {},
            frame = socket.next() => {
                let frame = frame.context("presence app-server disconnected")??;
                match frame {
                    WebSocketMessage::Text(text) => {
                        let notification: Value = serde_json::from_str(&text)?;
                        if let Some(id) = closed_thread_id(&notification)
                            && relevant_thread(source, id).await {
                            closed.insert(id.to_owned());
                            next_scan = Instant::now();
                        }
                        if let Some(registration) = thread_registration(&notification)
                            && relevant_thread(source, &registration.thread_id).await {
                            closed.remove(&registration.thread_id);
                            next_scan = Instant::now();
                        }
                    },
                    WebSocketMessage::Ping(payload) => { socket.send(WebSocketMessage::Pong(payload)).await?; },
                    WebSocketMessage::Close(_) => anyhow::bail!("presence app-server closed"),
                    _ => {},
                }
            }
        }
        let targets = source.borrow().clone();
        closed.retain(|id| targets.contains(id));
        let missing = last_claims.iter().any(|id| {
            !sessions
                .get()
                .iter()
                .any(|row| &row.id == id && row.managed_presence)
        });
        if last_selection.as_ref() == Some(&targets) && !missing && Instant::now() < next_scan {
            continue;
        }
        if !matches!(
            client.connection_status_sync(),
            ConnectionStatus::Connected(_)
        ) {
            continue;
        }
        let threads = tokio::time::timeout(
            RPC_TIMEOUT,
            scan(socket, &targets, &mut closed, &mut request_id),
        )
        .await
        .context("presence inventory scan timed out")??;
        let current = source.borrow().clone();
        if targets != current {
            anyhow::bail!("presence observation crossed a subscription change");
        }
        sequence += 1;
        let command = ReconcileManagedPresence {
            sequence,
            threads,
            retire: false,
        };
        let response = client.send_command::<ReconcileManagedPresence, ()>(&command);
        crate::tools::await_command(response, RPC_TIMEOUT)
            .await
            .map_err(anyhow::Error::msg)?;
        last_claims = command
            .threads
            .iter()
            .map(|thread| thread.session_id.clone())
            .collect();
        let current = source.borrow().clone();
        anyhow::ensure!(
            targets == current,
            "presence publish crossed a subscription change"
        );
        last_selection = Some(targets);
        next_scan = Instant::now() + MANAGED_PRESENCE_SCAN;
    }
}

struct OwnerConnection(MykoClient);
impl std::ops::Deref for OwnerConnection {
    type Target = MykoClient;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Drop for OwnerConnection {
    fn drop(&mut self) {
        self.0.set_address(None);
    }
}

pub(super) struct ObserverTask(pub(super) tokio::task::JoinHandle<()>);
impl Drop for ObserverTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn scan<S>(
    socket: &mut WebSocketStream<S>,
    targets: &HashSet<String>,
    closed: &mut HashSet<String>,
    request_id: &mut i64,
) -> Result<Vec<ManagedThreadRegistration>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    anyhow::ensure!(
        targets.len() <= 128,
        "presence target inventory exceeds limits"
    );
    closed.clear();
    let loaded =
        loaded_threads(socket, request_id, |events| record_closes(closed, &events)).await?;
    let mut threads = Vec::new();
    for id in targets.intersection(&loaded) {
        if closed.contains(id) {
            continue;
        }
        let rpc_id = *request_id;
        *request_id += 1;
        write_rpc(socket, &json!({"id":rpc_id,"method":"thread/read","params":{"threadId":id,"includeTurns":false}})).await?;
        let (response, notifications) = read_response_collecting(socket, rpc_id).await?;
        record_closes(closed, &notifications);
        let thread = response
            .get("thread")
            .context("presence read omitted thread")?;
        match thread.pointer("/status/type").and_then(Value::as_str) {
            Some("notLoaded") => continue,
            Some("idle" | "active" | "systemError") => {}
            _ => anyhow::bail!("presence requires an explicit loaded thread status"),
        }
        let registration =
            thread_value_registration(thread).context("presence read omitted identity or cwd")?;
        anyhow::ensure!(
            &registration.thread_id == id,
            "presence read returned another thread"
        );
        threads.push(ManagedThreadRegistration {
            session_id: SessionId(Arc::from(registration.thread_id.clone())),
            thread_id: registration.thread_id,
            cwd: registration.cwd,
            title: registration.name,
            agent_id: None,
            operator: Some(crate::codex_hook::operator()),
            host: Some(marshal_entities::HostInfo {
                name: short_host(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
            }),
        });
    }
    threads.retain(|thread| !closed.contains(&thread.thread_id));
    Ok(threads)
}

fn record_closes(closed: &mut HashSet<String>, notifications: &[Value]) {
    for notification in notifications {
        if let Some(id) = closed_thread_id(notification) {
            closed.insert(id.to_owned());
        }
    }
}

async fn relevant_thread(source: &Source, id: &str) -> bool {
    source.borrow().contains(id)
}
