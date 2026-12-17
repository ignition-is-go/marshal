use super::*;
use marshal_entities::{
    MANAGED_PRESENCE_SCAN, ManagedThreadRegistration, ReconcileManagedPresence,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PresenceSelection {
    generation: u64,
    requested: u64,
    confirmed: u64,
    launch_thread: Option<String>,
    active_thread: Option<String>,
    retained_thread: Option<String>,
    kept_threads: HashSet<String>,
}

impl PresenceSelection {
    fn snapshot(launcher: &LauncherStateWriter) -> Self {
        Self {
            generation: launcher.state.generation,
            requested: launcher.selection_sequence,
            confirmed: launcher.confirmed_sequence,
            launch_thread: launcher.state.thread_id.clone(),
            active_thread: launcher.state.active_thread_id.clone(),
            retained_thread: launcher.state.retained_thread_id.clone(),
            kept_threads: launcher.state.kept_threads.clone(),
        }
    }

    fn targets(&self) -> HashSet<String> {
        let mut targets = self.kept_threads.clone();
        targets.extend(
            self.active_thread
                .as_ref()
                .or(self.launch_thread.as_ref())
                .cloned(),
        );
        targets.extend(self.retained_thread.iter().cloned());
        targets
    }
}

pub(super) enum Source {
    Launcher(SharedLauncherState),
    Service(tokio::sync::watch::Receiver<HashSet<String>>),
}

impl Source {
    async fn snapshot(&self) -> (PresenceSelection, Option<String>) {
        match self {
            Self::Launcher(state) => {
                let state = state.lock().await;
                (PresenceSelection::snapshot(&state), state.launch_id.clone())
            }
            Self::Service(threads) => (
                PresenceSelection {
                    kept_threads: threads.borrow().clone(),
                    ..Default::default()
                },
                None,
            ),
        }
    }
}

pub(super) async fn run(
    endpoint: AppServerEndpoint,
    daemon: String,
    launcher: Source,
    evidence: Option<Arc<adoption::Evidence>>,
) {
    loop {
        if let Some(evidence) = &evidence
            && evidence.validate().is_err()
        {
            return;
        }
        let client = OwnerConnection(MykoClient::new());
        let sessions = client.watch_query::<GetAllSessions>(GetAllSessions {});
        client.set_address(Some(daemon.clone()));
        let result = match &endpoint {
            AppServerEndpoint::WebSocket(address) => match connect_tcp_app_server(address).await {
                Ok(mut socket) => {
                    observe(
                        &mut socket,
                        &client,
                        &sessions,
                        &launcher,
                        evidence.as_deref(),
                    )
                    .await
                }
                Err(error) => Err(error),
            },
            AppServerEndpoint::Unix(path) => {
                observe_unix(path, &client, &sessions, &launcher, evidence.as_deref()).await
            }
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
    launcher: &Source,
    evidence: Option<&adoption::Evidence>,
) -> Result<()> {
    let mut socket = connect_unix_app_server(path).await?;
    observe(&mut socket, client, sessions, launcher, evidence).await
}

#[cfg(not(unix))]
async fn observe_unix(
    _path: &Path,
    _client: &MykoClient,
    _sessions: &Sessions,
    _launcher: &Source,
    _evidence: Option<&adoption::Evidence>,
) -> Result<()> {
    anyhow::bail!("Unix-domain presence endpoints are unavailable")
}

async fn observe<S>(
    socket: &mut WebSocketStream<S>,
    client: &MykoClient,
    sessions: &Sessions,
    launcher: &Source,
    evidence: Option<&adoption::Evidence>,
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
                            && relevant_thread(launcher, id).await {
                            closed.insert(id.to_owned());
                            next_scan = Instant::now();
                        }
                        if let Some(registration) = thread_registration(&notification)
                            && relevant_thread(launcher, &registration.thread_id).await {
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
        if let Some(evidence) = evidence {
            evidence.validate()?;
        }
        let (selection, agent_id) = launcher.snapshot().await;
        let targets = selection.targets();
        closed.retain(|id| targets.contains(id));
        let missing = last_claims.iter().any(|id| {
            !sessions
                .get()
                .iter()
                .any(|row| &row.id == id && row.managed_presence)
        });
        if last_selection.as_ref() == Some(&selection) && !missing && Instant::now() < next_scan {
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
            scan(
                socket,
                &targets,
                &mut closed,
                &mut request_id,
                &agent_id,
                selection.launch_thread.as_deref(),
            ),
        )
        .await
        .context("presence inventory scan timed out")??;
        if let Some(evidence) = evidence {
            evidence.validate()?;
        }
        let (current, _) = launcher.snapshot().await;
        if selection != current {
            anyhow::bail!("presence observation crossed a launcher generation");
        }
        sequence += 1;
        let command = ReconcileManagedPresence {
            sequence,
            threads,
            retire: false,
        };
        let response = client.send_command::<ReconcileManagedPresence, ()>(&command);
        marshal_shim::await_command(response, RPC_TIMEOUT)
            .await
            .map_err(anyhow::Error::msg)?;
        last_claims = command
            .threads
            .iter()
            .map(|thread| thread.session_id.clone())
            .collect();
        if let Some(evidence) = evidence {
            evidence.validate()?;
        }
        let (current, _) = launcher.snapshot().await;
        anyhow::ensure!(
            selection == current,
            "presence publish crossed a launcher generation"
        );
        last_selection = Some(selection);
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
    agent_id: &Option<String>,
    launch_thread: Option<&str>,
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
            agent_id: if launch_thread == Some(id.as_str()) {
                agent_id.clone()
            } else {
                None
            },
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

async fn relevant_thread(launcher: &Source, id: &str) -> bool {
    launcher.snapshot().await.0.targets().contains(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    async fn inventory(
        loaded: Vec<&str>,
        targets: &[&str],
        close_during_second_read: bool,
        status: Option<&str>,
    ) -> (Result<Vec<ManagedThreadRegistration>>, Vec<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let loaded: Vec<String> = loaded.into_iter().map(str::to_owned).collect();
        let status = status.map(str::to_owned);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let mut reads = Vec::new();
            while let Some(Ok(WebSocketMessage::Text(text))) = socket.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "thread/loaded/list" => json!({"data":loaded,"nextCursor":null}),
                    "thread/read" => {
                        let id = request["params"]["threadId"].as_str().unwrap();
                        assert_eq!(request["params"]["includeTurns"], false);
                        reads.push(id.to_owned());
                        if close_during_second_read && reads.len() == 2 {
                            socket.send(WebSocketMessage::Text(json!({"method":"thread/closed","params":{"threadId":reads[0]}}).to_string().into())).await.unwrap();
                        }
                        let mut row = json!({"id":id,"sessionId":"shared-root","cwd":"/repo"});
                        if let Some(status) = &status {
                            row["status"] = json!({"type":status});
                        }
                        json!({"thread":row})
                    }
                    method => panic!("presence sent a mutating or unsupported RPC: {method}"),
                };
                socket
                    .send(WebSocketMessage::Text(
                        json!({"id":request["id"],"result":result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            reads
        });
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        let targets = targets.iter().map(|id| (*id).to_owned()).collect();
        let result = scan(
            &mut socket,
            &targets,
            &mut HashSet::new(),
            &mut 1,
            &Some("selected-launch".into()),
            Some("selected"),
        )
        .await;
        socket.close(None).await.unwrap();
        (result, server.await.unwrap())
    }

    #[tokio::test]
    async fn empty_loaded_inventory_never_reads_cached_selected_history() {
        let (result, reads) = inventory(vec![], &["cached-selected"], false, Some("idle")).await;
        assert!(result.unwrap().is_empty());
        assert!(reads.is_empty());
        let (result, reads) = inventory(
            vec!["selected", "unrelated"],
            &["selected"],
            false,
            Some("idle"),
        )
        .await;
        assert_eq!(
            result
                .unwrap()
                .iter()
                .map(|row| row.thread_id.as_str())
                .collect::<Vec<_>>(),
            vec!["selected"]
        );
        assert_eq!(reads, vec!["selected"]);
    }

    #[tokio::test]
    async fn shared_root_presence_keeps_distinct_addresses_and_original_launch_binding() {
        let (result, _) = inventory(
            vec!["selected", "child", "unrelated"],
            &["selected", "child"],
            false,
            Some("idle"),
        )
        .await;
        let rows = result.unwrap();
        assert_eq!(rows.len(), 2);
        for id in ["selected", "child"] {
            let row = rows.iter().find(|row| row.thread_id == id).unwrap();
            assert_eq!(row.session_id.0.as_ref(), id);
            assert_eq!(
                row.agent_id.as_deref(),
                if id == "selected" {
                    Some("selected-launch")
                } else {
                    None
                }
            );
        }
    }

    #[tokio::test]
    async fn close_during_later_read_removes_the_earlier_observation() {
        let (result, reads) = inventory(
            vec!["selected", "retained"],
            &["selected", "retained"],
            true,
            Some("idle"),
        )
        .await;
        let rows = result.unwrap();
        assert_eq!(reads.len(), 2);
        assert_eq!(
            rows.iter()
                .map(|row| row.thread_id.as_str())
                .collect::<Vec<_>>(),
            vec![reads[1].as_str()]
        );
    }

    #[tokio::test]
    async fn unknown_loaded_status_is_not_presence_evidence() {
        let (result, _) = inventory(vec!["selected"], &["selected"], false, None).await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("explicit loaded thread status")
        );
        let (result, _) =
            inventory(vec!["selected"], &["selected"], false, Some("notLoaded")).await;
        assert!(result.unwrap().is_empty());
    }
}
