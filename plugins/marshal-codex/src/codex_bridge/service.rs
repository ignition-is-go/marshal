//! One long-lived subscription connection per server. The connection survives
//! frontend exits. Reconnect only threads this service previously subscribed
//! to, explicitly requested IDs, and currently loaded interactive threads.
use super::*;

pub(super) struct Service {
    endpoint: AppServerEndpoint,
    ready: Option<PathBuf>,
    path: PathBuf,
    remembered: HashSet<String>,
    requested: HashSet<String>,
    active: tokio::sync::watch::Sender<HashSet<String>>,
    idle: tokio::sync::watch::Sender<HashSet<String>>,
}

impl Service {
    pub(super) fn new(
        args: &BridgeArgs,
        active: tokio::sync::watch::Sender<HashSet<String>>,
        idle: tokio::sync::watch::Sender<HashSet<String>>,
    ) -> Result<Self> {
        let home = crate::codex_setup::codex_home(None)?;
        let key = Sha256::digest(format!("{}\n{}", args.app_server, args.daemon));
        let path = home
            .join("marshal")
            .join(format!("subscriptions-{key:x}.json"));
        let remembered = match fs::read(&path) {
            Ok(data) => {
                serde_json::from_slice(&data).context("reading remembered Codex thread IDs")?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            endpoint: args.app_server.clone(),
            ready: args.ready_file.clone(),
            path,
            remembered,
            requested: args.retain.clone(),
            active,
            idle,
        })
    }

    fn persist(&self) -> Result<()> {
        let directory = self
            .path
            .parent()
            .context("missing subscription directory")?;
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, &self.remembered)?;
        file.persist(&self.path)?;
        Ok(())
    }

    pub(super) async fn run(mut self, base: String) -> Result<()> {
        loop {
            let result = self.connect(&base).await;
            self.active.send_replace(HashSet::new());
            self.idle.send_replace(HashSet::new());
            if let Err(error) = result {
                log::warn!("Codex subscription disconnected, retrying: {error:#}");
            }
            tokio::time::sleep(RETRY_COOLDOWN).await;
        }
    }

    async fn connect(&mut self, base: &str) -> Result<()> {
        match &self.endpoint {
            AppServerEndpoint::WebSocket(endpoint) => {
                let socket = connect_tcp_app_server(endpoint).await?;
                self.observe(socket, base).await
            }
            #[cfg(unix)]
            AppServerEndpoint::Unix(path) => {
                let socket = connect_unix_app_server(path).await?;
                self.observe(socket, base).await
            }
            #[cfg(not(unix))]
            AppServerEndpoint::Unix(_) => anyhow::bail!("Unix sockets require Unix"),
        }
    }

    async fn observe<S>(&mut self, mut socket: WebSocketStream<S>, base: &str) -> Result<()>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        initialize_app_server(&mut socket).await?;
        log::info!("Connected to Codex at {}", self.endpoint);
        if let Some(path) = self.ready.take() {
            fs::write(path, b"ready")?;
        }
        let mut id = 10;
        let mut subscribed = HashSet::new();
        let mut idle = HashSet::new();
        let mut pending = HashMap::new();

        let mut poll = tokio::time::interval(Duration::from_secs(5));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let mut events = Vec::new();
            tokio::select! {
                frame = socket.next() => match frame.context("Codex disconnected")?? {
                    WebSocketMessage::Ping(payload) => {
                        socket.send(WebSocketMessage::Pong(payload)).await?;
                        continue;
                    }
                    WebSocketMessage::Close(_) => anyhow::bail!("Codex closed the connection"),
                    WebSocketMessage::Text(text) => {
                        let event: Value = serde_json::from_str(&text)?;
                        if !matches!(event["method"].as_str(), Some("thread/started" | "thread/closed" | "thread/archived" | "thread/status/changed" | "turn/started" | "turn/completed")) {
                            continue;
                        }
                        events.push(event);
                    }
                    _ => continue,
                },
                _ = poll.tick() => {
                    // Resume can happen without a thread/started notification.
                    let mut targets = loaded_threads(&mut socket, &mut id, |batch| events.extend(batch)).await?;
                    // A missed close notification must not strand a remembered thread.
                    subscribed.retain(|thread| targets.contains(thread));
                    pending.retain(|thread, _| subscribed.contains(thread));
                    targets.extend(self.remembered.iter().cloned());
                    targets.extend(self.requested.iter().cloned());
                    let mut dirty = false;
                    for thread in targets {
                        if subscribed.contains(&thread) { continue; }
                        let result = subscribe(&mut socket, &thread, &mut id, &mut events).await;
                        match result {
                            Ok(Some((registration,is_idle))) => {
                                if is_idle {idle.insert(thread.clone());}else{idle.remove(&thread);}
                                log::info!("Retaining Codex thread {thread}");
                                self.requested.remove(&thread);
                                dirty |= self.remembered.insert(thread.clone());
                                subscribed.insert(thread.clone());
                                pending.insert(thread, registration);
                            }
                            Ok(None) => {
                                dirty |= self.remembered.remove(&thread);
                                self.requested.remove(&thread);
                            }
                            Err(error) if error.downcast_ref::<AppServerRpcError>().is_some() => {
                                // New threads can precede their first persisted rollout.
                                log::debug!("Could not retain {thread}, will retry: {error:#}");
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    if dirty { self.persist()?; }
                    for thread in pending.keys().cloned().collect::<Vec<_>>() {
                        let registration = pending[&thread].clone();
                        let url = base.to_owned();
                        let registered = tokio::task::spawn_blocking(move || {
                            crate::codex_hook::register_session(&url, &registration.thread_id, &registration.cwd, None)
                        }).await?;
                        if registered.is_some() { pending.remove(&thread); }
                    }
                }
            }
            for event in events {
                let method = event["method"].as_str();
                if let Some(id) = event["params"]["threadId"].as_str() {
                    match method {
                        Some("thread/status/changed")
                            if event["params"]["status"]["type"] == "idle" =>
                        {
                            idle.insert(id.to_owned());
                        }
                        Some("thread/status/changed" | "turn/started") => {
                            idle.remove(id);
                        }
                        Some("turn/completed") => {
                            idle.insert(id.to_owned());
                        }
                        _ => {}
                    }
                }
                if matches!(method, Some("thread/archived" | "thread/closed"))
                    && let Some(thread) = event["params"]["threadId"].as_str()
                {
                    subscribed.remove(thread);
                    pending.remove(thread);
                    if method == Some("thread/archived") {
                        self.requested.remove(thread);
                        if self.remembered.remove(thread) {
                            self.persist()?;
                        }
                    }
                }
                if let Some(registration) = thread_registration(&event)
                    && !subscribed.contains(&registration.thread_id)
                {
                    poll.reset_immediately();
                }
            }
            idle.retain(|thread| subscribed.contains(thread));
            self.idle.send_if_modified(|current| {
                if *current == idle {
                    return false;
                }
                current.clone_from(&idle);
                true
            });
            self.active.send_if_modified(|current| {
                if *current == subscribed {
                    return false;
                }
                current.clone_from(&subscribed);
                true
            });
        }
    }
}

async fn subscribe<S>(
    socket: &mut WebSocketStream<S>,
    thread: &str,
    id: &mut i64,
    events: &mut Vec<Value>,
) -> Result<Option<(ThreadRegistration, bool)>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    for method in ["thread/read", "thread/resume"] {
        let params = if method == "thread/read" {
            json!({"threadId":thread,"includeTurns":false})
        } else {
            json!({"threadId":thread,"excludeTurns":true})
        };
        *id += 1;
        write_rpc(socket, &json!({"method":method,"id":*id,"params":params})).await?;
        let (result, notifications) = read_response_collecting(socket, *id).await?;
        events.extend(notifications);
        let value = &result["thread"];
        anyhow::ensure!(
            value["id"] == thread,
            "Codex returned another thread for {method}"
        );
        if !eligible(value) {
            return Ok(None);
        }
        if method == "thread/resume" {
            anyhow::ensure!(
                value["status"]["type"] != "notLoaded",
                "Codex did not load {thread}"
            );
            return Ok(
                thread_value_registration(value).map(|r| (r, value["status"]["type"] == "idle"))
            );
        }
    }
    unreachable!()
}

fn eligible(value: &Value) -> bool {
    !(value["ephemeral"] != false
        || value["canAcceptDirectInput"] == false
        || !value["parentThreadId"].is_null()
        || !value["attachedToThreadId"].is_null()
        || value["source"].get("subAgent").is_some()
        || value["path"].as_str().is_some_and(|path| {
            Path::new(path)
                .components()
                .any(|part| part.as_os_str() == "archived_sessions")
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_persistent_interactive_threads_can_be_retained() {
        assert!(eligible(
            &json!({"ephemeral":false,"status":{"type":"notLoaded"}})
        ));
        for excluded in [
            json!({}),
            json!({"ephemeral":true}),
            json!({"ephemeral":false,"canAcceptDirectInput":false}),
            json!({"ephemeral":false,"parentThreadId":"parent"}),
            json!({"ephemeral":false,"attachedToThreadId":"owner"}),
            json!({"ephemeral":false,"source":{"subAgent":{}}}),
            json!({"ephemeral":false,"path":"/home/test/.codex/archived_sessions/thread.jsonl"}),
        ] {
            assert!(!eligible(&excluded), "{excluded}");
        }
    }
}
