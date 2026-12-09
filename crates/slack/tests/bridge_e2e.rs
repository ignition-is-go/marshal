use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use hyphae::Gettable as _;
use marshal_entities::{
    NotifyChannel, RegisterSession, SendMessage, Session, SessionId, SessionIntake,
};
use myko::client::{ConnectionStatus, MykoClient, MykoProtocol};
use myko::server::{MykoServerContext, Persister};
use myko_server::{BlackholePersister, MykoServer};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use marshal_slack::config::Config;
use marshal_slack::runner::BridgeRunner;
use marshal_slack::slack::SocketEnvelope;

struct ServerHandle {
    _ctx: MykoServerContext,
    shutdown: Option<std::sync::mpsc::Sender<()>>,
    join: Option<thread::JoinHandle<()>>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn pick_free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("pick free port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn spawn_server(bind: SocketAddr) -> ServerHandle {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<MykoServerContext>(1);
    let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel::<()>();

    let join = thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build runtime");
        rt.block_on(async move {
            let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
            let server = Arc::new(
                MykoServer::builder()
                    .with_auth_provider(daemon::auth::trusted_relay_provider())
                    .with_bind_addr(bind)
                    .with_default_persister(blackhole)
                    .build(),
            );
            ready_tx.send(server.ctx()).expect("send ctx");
            tokio::select! {
                _ = server.run() => {}
                _ = tokio::task::spawn_blocking(move || {
                    let _ = shutdown_rx.recv();
                }) => {}
            }
        });
        drop(rt);
    });

    let ctx = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server thread came up");

    ServerHandle {
        _ctx: ctx,
        shutdown: Some(shutdown_tx),
        join: Some(join),
    }
}

#[derive(Clone, Debug)]
pub struct MockRecordedMessage {
    pub channel: String,
    pub thread_ts: Option<String>,
    pub text: String,
    pub username: Option<String>,
    pub icon_emoji: Option<String>,
}

#[derive(Clone, Debug)]
pub struct MockRecordedReaction {
    pub channel: String,
    pub timestamp: String,
    pub name: String,
}

#[derive(Clone, Default)]
pub struct MockSlackState {
    pub posted_messages: Arc<Mutex<Vec<MockRecordedMessage>>>,
    pub added_reactions: Arc<Mutex<Vec<MockRecordedReaction>>>,
}

pub struct MockSlackHttpServer {
    pub base_url: String,
    pub state: MockSlackState,
    shutdown: Option<broadcast::Sender<()>>,
}

impl MockSlackHttpServer {
    pub async fn spawn(ws_url: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let state = MockSlackState::default();
        let (shutdown_tx, mut shutdown_rx) = broadcast::channel::<()>(1);

        let state_clone = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    accept_res = listener.accept() => {
                        let Ok((mut socket, _)) = accept_res else { continue; };
                        let state = state_clone.clone();
                        let ws_url = ws_url.clone();
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 16384];
                            let n = match socket.read(&mut buf).await {
                                Ok(n) if n > 0 => n,
                                _ => return,
                            };
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let mut parts = first_line.split_whitespace();
                            let _method = parts.next().unwrap_or("");
                            let path = parts.next().unwrap_or("");

                            let body_start = req.find("\r\n\r\n").map(|idx| idx + 4).unwrap_or(n);
                            let body_str = &req[body_start..];
                            let body_json: serde_json::Value = serde_json::from_str(body_str).unwrap_or_default();

                            let resp_body = if path.starts_with("/auth.test") {
                                serde_json::json!({
                                    "ok": true,
                                    "user_id": "UBOT",
                                    "bot_id": "BBOT",
                                    "team_id": "T123",
                                    "team": "Lucid"
                                })
                            } else if path.starts_with("/apps.connections.open") {
                                serde_json::json!({
                                    "ok": true,
                                    "url": ws_url
                                })
                            } else if path.starts_with("/users.info") {
                                serde_json::json!({
                                    "ok": true,
                                    "user": {
                                        "id": "U_OPERATOR",
                                        "profile": {
                                            "email": "operator@lucid.rocks"
                                        }
                                    }
                                })
                            } else if path.starts_with("/users.lookupByEmail") {
                                serde_json::json!({
                                    "ok": true,
                                    "user": {
                                        "id": "U_OPERATOR"
                                    }
                                })
                            } else if path.starts_with("/conversations.open") {
                                serde_json::json!({
                                    "ok": true,
                                    "channel": {
                                        "id": "D_OPERATOR"
                                    }
                                })
                            } else if path.starts_with("/conversations.info") {
                                serde_json::json!({
                                    "ok": true,
                                    "channel": {
                                        "name": "general"
                                    }
                                })
                            } else if path.starts_with("/chat.postMessage") {
                                let channel = body_json.get("channel").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let thread_ts = body_json.get("thread_ts").and_then(|v| v.as_str()).map(|s| s.to_string());
                                let text = body_json.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let username = body_json.get("username").and_then(|v| v.as_str()).map(|s| s.to_string());
                                let icon_emoji = body_json.get("icon_emoji").and_then(|v| v.as_str()).map(|s| s.to_string());
                                state.posted_messages.lock().unwrap().push(MockRecordedMessage {
                                    channel,
                                    thread_ts,
                                    text,
                                    username,
                                    icon_emoji,
                                });
                                serde_json::json!({
                                    "ok": true,
                                    "ts": "1700000000.123456"
                                })
                            } else if path.starts_with("/reactions.add") {
                                let channel = body_json.get("channel").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let timestamp = body_json.get("timestamp").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let name = body_json.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                state.added_reactions.lock().unwrap().push(MockRecordedReaction {
                                    channel,
                                    timestamp,
                                    name,
                                });
                                serde_json::json!({
                                    "ok": true
                                })
                            } else {
                                serde_json::json!({
                                    "ok": false,
                                    "error": "not_found"
                                })
                            };

                            let resp_bytes = serde_json::to_vec(&resp_body).unwrap();
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                resp_bytes.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&resp_bytes).await;
                        });
                    }
                }
            }
        });

        Self {
            base_url,
            state,
            shutdown: Some(shutdown_tx),
        }
    }
}

impl Drop for MockSlackHttpServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

pub struct MockSlackSocketModeWsServer {
    pub ws_url: String,
    pub event_tx: mpsc::Sender<SocketEnvelope>,
    pub received_acks: Arc<Mutex<Vec<String>>>,
    shutdown: Option<broadcast::Sender<()>>,
}

impl MockSlackSocketModeWsServer {
    pub async fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{addr}");
        let (event_tx, mut event_rx) = mpsc::channel::<SocketEnvelope>(32);
        let received_acks = Arc::new(Mutex::new(Vec::new()));
        let (shutdown_tx, mut shutdown_rx) = broadcast::channel::<()>(1);

        let acks_clone = Arc::clone(&received_acks);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acks = Arc::clone(&acks_clone);
                let Ok(mut ws_stream) = tokio_tungstenite::accept_async(stream).await else {
                    continue;
                };

                loop {
                    tokio::select! {
                        _ = shutdown_rx.recv() => break,
                        envelope_opt = event_rx.recv() => {
                            let Some(envelope) = envelope_opt else { break; };
                            let json_str = serde_json::to_string(&envelope).unwrap();
                            if ws_stream.send(WsMessage::Text(json_str.into())).await.is_err() {
                                break;
                            }
                        }
                        msg_opt = ws_stream.next() => {
                            let Some(Ok(msg)) = msg_opt else { break; };
                            if let WsMessage::Text(text) = msg
                                && let Ok(val) = serde_json::from_str::<serde_json::Value>(text.as_str())
                                && let Some(env_id) = val.get("envelope_id").and_then(|v| v.as_str())
                            {
                                acks.lock().unwrap().push(env_id.to_string());
                            }
                        }
                    }
                }
            }
        });

        Self {
            ws_url,
            event_tx,
            received_acks,
            shutdown: Some(shutdown_tx),
        }
    }
}

impl Drop for MockSlackSocketModeWsServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Clone, Debug)]
pub struct MockManagedLaunchCall {
    pub environment_id: String,
    pub preset_id: String,
    pub workspace: serde_json::Value,
    pub operator_email: Option<String>,
}

#[derive(Clone, Debug)]
pub struct MockFirstTaskCall {
    pub environment_id: String,
    pub launch_id: String,
    pub task: String,
    pub operator_email: Option<String>,
}

#[derive(Clone, Default)]
pub struct MockPulseAgentsState {
    pub launches: Arc<Mutex<Vec<MockManagedLaunchCall>>>,
    pub first_tasks: Arc<Mutex<Vec<MockFirstTaskCall>>>,
}

pub struct MockPulseAgentsServer {
    pub base_url: String,
    pub state: MockPulseAgentsState,
    shutdown: Option<broadcast::Sender<()>>,
}

impl MockPulseAgentsServer {
    pub async fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let state = MockPulseAgentsState::default();
        let (shutdown_tx, mut shutdown_rx) = broadcast::channel::<()>(1);

        let state_clone = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    accept_res = listener.accept() => {
                        let Ok((mut socket, _)) = accept_res else { continue; };
                        let state = state_clone.clone();
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 16384];
                            let n = match socket.read(&mut buf).await {
                                Ok(n) if n > 0 => n,
                                _ => return,
                            };
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let mut parts = first_line.split_whitespace();
                            let method = parts.next().unwrap_or("");
                            let path = parts.next().unwrap_or("");

                            let body_start = req.find("\r\n\r\n").map(|idx| idx + 4).unwrap_or(n);
                            let body_str = &req[body_start..];
                            let body_json: serde_json::Value = serde_json::from_str(body_str).unwrap_or_default();

                            let mut op_email = None;
                            for line in req.lines() {
                                if let Some(val) = line.strip_prefix("x-pulse-operator: ") {
                                    op_email = Some(val.trim().to_string());
                                } else if let Some(val) = line.strip_prefix("X-Pulse-Operator: ") {
                                    op_email = Some(val.trim().to_string());
                                }
                            }

                            let (status, resp_body) = if method == "POST" && path.ends_with("/managed-launches") {
                                let env_id = path
                                    .trim_start_matches("/api/v1/environments/")
                                    .trim_end_matches("/managed-launches");
                                let preset_id = body_json.get("presetId").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let workspace = body_json.get("workspace").cloned().unwrap_or_default();
                                let launch_id = body_json.get("launchId").and_then(|v| v.as_str()).unwrap_or("launch-default").to_string();

                                state.launches.lock().unwrap().push(MockManagedLaunchCall {
                                    environment_id: env_id.to_string(),
                                    preset_id,
                                    workspace,
                                    operator_email: op_email,
                                });

                                ("201 Created", serde_json::json!({
                                    "launchId": launch_id,
                                    "state": "pending"
                                }))
                            } else if method == "GET" && path.contains("/managed-launches/") {
                                let launch_id = path.split('/').next_back().unwrap_or("launch-default");
                                ("200 OK", serde_json::json!({
                                    "launchId": launch_id,
                                    "state": "ready",
                                    "identity": {
                                        "sessionId": format!("sess-{launch_id}"),
                                        "host": "worker-host-1",
                                        "cwd": "/workspace"
                                    },
                                    "turnSubmitted": false
                                }))
                            } else if method == "POST" && path.ends_with("/first-task") {
                                let parts: Vec<&str> = path.split('/').collect();
                                let env_id = parts.get(4).unwrap_or(&"");
                                let launch_id = parts.get(6).unwrap_or(&"");
                                let task = body_json.get("task").and_then(|v| v.as_str()).unwrap_or("").to_string();

                                state.first_tasks.lock().unwrap().push(MockFirstTaskCall {
                                    environment_id: env_id.to_string(),
                                    launch_id: launch_id.to_string(),
                                    task,
                                    operator_email: op_email,
                                });

                                ("200 OK", serde_json::json!({ "ok": true }))
                            } else {
                                ("404 Not Found", serde_json::json!({ "error": "not found" }))
                            };

                            let resp_bytes = serde_json::to_vec(&resp_body).unwrap();
                            let header = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                resp_bytes.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&resp_bytes).await;
                        });
                    }
                }
            }
        });

        Self {
            base_url,
            state,
            shutdown: Some(shutdown_tx),
        }
    }
}

impl Drop for MockPulseAgentsServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Clone, Debug)]
pub struct MockTriageCall {
    pub prompt: String,
}

#[derive(Clone, Default)]
pub struct MockTriageState {
    pub calls: Arc<Mutex<Vec<MockTriageCall>>>,
}

pub struct MockTriageServer {
    pub triage_url: String,
    pub state: MockTriageState,
    shutdown: Option<broadcast::Sender<()>>,
}

impl MockTriageServer {
    pub async fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let triage_url = format!("http://{addr}/v1/chat/completions");
        let state = MockTriageState::default();
        let (shutdown_tx, mut shutdown_rx) = broadcast::channel::<()>(1);

        let state_clone = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    accept_res = listener.accept() => {
                        let Ok((mut socket, _)) = accept_res else { continue; };
                        let state = state_clone.clone();
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 16384];
                            let n = match socket.read(&mut buf).await {
                                Ok(n) if n > 0 => n,
                                _ => return,
                            };
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let body_start = req.find("\r\n\r\n").map(|idx| idx + 4).unwrap_or(n);
                            let body_str = &req[body_start..];
                            let body_json: serde_json::Value = serde_json::from_str(body_str).unwrap_or_default();

                            let user_msg = body_json
                                .pointer("/messages/1/content")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");

                            state.calls.lock().unwrap().push(MockTriageCall {
                                prompt: user_msg.to_string(),
                            });

                            let content = if user_msg.contains("fix HRLV stalls") {
                                r#"{"action": "coordinator", "reason": "multi-step HRLV stalls require coordinator"}"#
                            } else if user_msg.contains("single role goal") {
                                r#"{"action": "single_role", "role": "infra", "reason": "infra task"}"#
                            } else if user_msg.contains("clarify goal") {
                                r#"{"action": "clarify", "question": "Which cluster are you seeing stalls on?"}"#
                            } else {
                                r#"{"action": "coordinator", "reason": "default coordinator"}"#
                            };

                            let resp_body = serde_json::json!({
                                "choices": [
                                    {
                                        "message": {
                                            "content": content
                                        }
                                    }
                                ]
                            });

                            let resp_bytes = serde_json::to_vec(&resp_body).unwrap();
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                resp_bytes.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&resp_bytes).await;
                        });
                    }
                }
            }
        });

        Self {
            triage_url,
            state,
            shutdown: Some(shutdown_tx),
        }
    }
}

impl Drop for MockTriageServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

fn make_agent_session(id: &str, nickname: &str) -> Session {
    Session {
        id: SessionId(Arc::from(id)),
        managed_presence: false,
        client_id: None,
        agent_id: Some(id.into()),
        pid: std::process::id(),
        cwd: "/repo".into(),
        git_branch: Some("main".into()),
        current_task: Some("working on tests".into()),
        session_name: Some(nickname.into()),
        activity: Some("idle".into()),
        kind: Some("interactive".into()),
        intake: Some(SessionIntake::Open),
        connected_at: chrono::Utc::now().timestamp_millis(),
        last_activity_at: None,
        last_tool: None,
        last_tool_at: None,
        operator: Some("operator@lucid.rocks".into()),
        host: None,
        project: Some("pulse".into()),
        channels_enabled: Some(true),
        acks_pushes: None,
        session_url: Some(format!("https://pulse.lucid.rocks/sessions/{id}")),
        levi_task: Some("T-42".into()),
    }
}

async fn wait_until<F>(timeout: Duration, mut condition: F) -> bool
where
    F: FnMut() -> bool,
{
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn test_bridge_e2e_full_lifecycle() {
    marshal_entities::link();
    daemon::link();

    let server_port = pick_free_port();
    let server_addr: SocketAddr = format!("127.0.0.1:{server_port}").parse().unwrap();
    let _server = spawn_server(server_addr);
    let marshal_server_url = format!("ws://{server_addr}");

    // 1. Spawn Mock Slack Socket Mode WS server and Mock Slack HTTP server
    let ws_server = MockSlackSocketModeWsServer::spawn().await;
    let http_server = MockSlackHttpServer::spawn(ws_server.ws_url.clone()).await;

    // 2. Connect Agent client
    let agent_client = Arc::new(MykoClient::new());
    agent_client.set_protocol(MykoProtocol::JSON);
    agent_client.set_address(Some(marshal_server_url.clone()));
    let agent_status = agent_client.connection_status();
    wait_until(Duration::from_secs(5), || {
        matches!(agent_status.get(), ConnectionStatus::Connected(_))
    })
    .await;

    let received_pushes: Arc<Mutex<Vec<NotifyChannel>>> = Arc::new(Mutex::new(Vec::new()));
    let pushes_clone = Arc::clone(&received_pushes);
    let notify_guard = agent_client.on_command::<NotifyChannel, _>(move |cmd, _responder| {
        pushes_clone.lock().unwrap().push(cmd);
    });
    Box::leak(Box::new(notify_guard));

    let agent_session = make_agent_session("sess-alpha", "alpha");
    let reg_cmd = RegisterSession {
        session: agent_session.clone(),
    };
    let cell = agent_client.send_command::<RegisterSession, ()>(&reg_cmd);
    marshal_slack::runner::await_command(cell, Duration::from_secs(5))
        .await
        .expect("agent registration succeeded");

    // 3. Start marshal-slack bridge
    let temp_dir = tempfile::tempdir().unwrap();
    let mut allowed_channels = HashSet::new();
    allowed_channels.insert("C_GENERAL".to_string());

    let config = Config {
        slack_app_token: "xapp-mock-token".into(),
        slack_bot_token: "xoxb-mock-token".into(),
        marshal_server_address: marshal_server_url.clone(),
        slack_api_base: http_server.base_url.clone(),
        allowed_channels,
        state_dir: temp_dir.path().to_path_buf(),
        room_prefix: "slack-".into(),
        session_id: "marshal-slack".into(),
        roles_file: None,
        pulse_agents_url: None,
        pulse_agents_auth_token: None,
        pulse_console_base_url: None,
        triage_url: None,
        triage_api_key: None,
        triage_model: "gpt-4o-mini".into(),
        launch_timeout_secs: 90,
        icon_url: None,
    };

    let runner = BridgeRunner::start(config)
        .await
        .expect("start bridge runner");

    // Wait until bridge runner sees sess-alpha in its session store
    wait_until(Duration::from_secs(5), || {
        runner
            .sessions_store
            .read()
            .map(|s| s.iter().any(|sess| sess.id.0.as_ref() == "sess-alpha"))
            .unwrap_or(false)
    })
    .await;

    let (shutdown_tx, _) = broadcast::channel::<()>(1);
    let shutdown_rx1 = shutdown_tx.subscribe();
    let shutdown_rx2 = shutdown_tx.subscribe();

    let runner_clone1 = Arc::clone(&runner);
    let ws_task = tokio::spawn(async move {
        let _ = runner_clone1.run_socket_mode_loop(shutdown_rx1).await;
    });

    let runner_clone2 = Arc::clone(&runner);
    let watcher_task = tokio::spawn(async move {
        let _ = runner_clone2.run_outbound_watcher_loop(shutdown_rx2).await;
    });

    // Wait for bridge socket mode to connect to mock WS
    tokio::time::sleep(Duration::from_millis(500)).await;

    // ─── Scenario A: Agent sends to_operator message ───────────────────────────
    // Agent alpha sends a message addressed to operator
    let op_message_cmd = SendMessage {
        to_session_id: SessionId(Arc::from("op:operator@lucid.rocks")),
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        body: "Please approve deployment to prod".into(),
        as_session: Some(SessionId(Arc::from("sess-alpha"))),
    };
    let cell = agent_client
        .send_command::<SendMessage, marshal_entities::SendMessageResult>(&op_message_cmd);
    marshal_slack::runner::await_command(cell, Duration::from_secs(5))
        .await
        .expect("send op message command succeeded");

    // Verify Slack mock HTTP server received chat.postMessage in channel D_OPERATOR
    let got_dm = wait_until(Duration::from_secs(5), || {
        let msgs = http_server.state.posted_messages.lock().unwrap();
        msgs.iter().any(|m| {
            m.channel == "D_OPERATOR"
                && m.text.contains("Please approve deployment to prod")
                && m.text.contains("open session")
        })
    })
    .await;
    assert!(got_dm, "Bridge must deliver to_operator DM to Slack");

    // Human operator replies in that DM thread over Slack Socket Mode
    let dm_reply_envelope = SocketEnvelope {
        envelope_id: Some("env-dm-reply".into()),
        envelope_type: "events_api".into(),
        payload: serde_json::json!({
            "event": {
                "type": "message",
                "channel": "D_OPERATOR",
                "channel_type": "im",
                "user": "U_OPERATOR",
                "text": "Deployment approved!",
                "ts": "1700000000.999999",
                "thread_ts": "1700000000.123456"
            }
        }),
        accepts_response_payload: None,
    };
    ws_server.event_tx.send(dm_reply_envelope).await.unwrap();

    // Verify Slack mock received envelope ack
    let got_ack = wait_until(Duration::from_secs(5), || {
        let acks = ws_server.received_acks.lock().unwrap();
        acks.contains(&"env-dm-reply".to_string())
    })
    .await;
    assert!(
        got_ack,
        "Bridge must acknowledge Slack Socket Mode envelope"
    );

    // Verify agent alpha received the pushed message routed to sess-alpha
    let got_agent_push = wait_until(Duration::from_secs(5), || {
        let pushes = received_pushes.lock().unwrap();
        pushes.iter().any(|p| {
            let body = p.meta.get("body").and_then(|v| v.as_str()).unwrap_or("");
            body.contains("Deployment approved!")
                && body.contains("from operator@lucid.rocks via Slack")
        })
    })
    .await;
    assert!(
        got_agent_push,
        "Agent must receive threaded DM reply from Slack human"
    );

    // ─── Scenario B: Slack mention in allowlisted channel ──────────────────────
    let mention_envelope = SocketEnvelope {
        envelope_id: Some("env-mention-1".into()),
        envelope_type: "events_api".into(),
        payload: serde_json::json!({
            "event": {
                "type": "app_mention",
                "channel": "C_GENERAL",
                "channel_type": "channel",
                "user": "U_OPERATOR",
                "text": "<@UBOT> @sess-alpha run benchmarks",
                "ts": "1700000001.000100",
                "thread_ts": null
            }
        }),
        accepts_response_payload: None,
    };
    ws_server.event_tx.send(mention_envelope).await.unwrap();

    // Verify bridge reacted with :eyes: on the message
    let got_reaction = wait_until(Duration::from_secs(5), || {
        let reactions = http_server.state.added_reactions.lock().unwrap();
        reactions.iter().any(|r| {
            r.channel == "C_GENERAL" && r.timestamp == "1700000001.000100" && r.name == "eyes"
        })
    })
    .await;
    assert!(
        got_reaction,
        "Bridge must react :eyes: to mention in allowlisted channel"
    );

    // Verify agent sess-alpha received the mention
    let got_mention_push = wait_until(Duration::from_secs(5), || {
        let pushes = received_pushes.lock().unwrap();
        pushes.iter().any(|p| {
            let body = p.meta.get("body").and_then(|v| v.as_str()).unwrap_or("");
            body.contains("run benchmarks") && body.contains("from operator@lucid.rocks via Slack")
        })
    })
    .await;
    assert!(got_mention_push, "Agent must receive mention dispatch");

    // Agent sess-alpha replies back into that Slack thread
    let reply_msg_cmd = SendMessage {
        to_session_id: SessionId(Arc::from("marshal-slack")),
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        thread_id: Some("slack:C_GENERAL:1700000001.000100".into()),
        reply_to: None,
        body: "Benchmarks finished in 42ms.".into(),
        as_session: Some(SessionId(Arc::from("sess-alpha"))),
    };
    let cell = agent_client
        .send_command::<SendMessage, marshal_entities::SendMessageResult>(&reply_msg_cmd);
    marshal_slack::runner::await_command(cell, Duration::from_secs(5))
        .await
        .expect("send reply command succeeded");

    // Verify bridge posted reply back to Slack channel C_GENERAL inside thread 1700000001.000100
    let got_slack_reply = wait_until(Duration::from_secs(5), || {
        let msgs = http_server.state.posted_messages.lock().unwrap();
        msgs.iter().any(|m| {
            m.channel == "C_GENERAL"
                && m.thread_ts.as_deref() == Some("1700000001.000100")
                && m.text.contains("Benchmarks finished in 42ms.")
        })
    })
    .await;
    assert!(
        got_slack_reply,
        "Bridge must post agent reply back to exact Slack thread"
    );

    // ─── Scenario C: Ignored non-allowlisted channel & Bot loop breaker ────────
    let before_msgs_count = http_server.state.posted_messages.lock().unwrap().len();

    // Event in non-allowlisted channel
    let forbidden_envelope = SocketEnvelope {
        envelope_id: Some("env-forbidden".into()),
        envelope_type: "events_api".into(),
        payload: serde_json::json!({
            "event": {
                "type": "app_mention",
                "channel": "C_FORBIDDEN",
                "channel_type": "channel",
                "user": "U_OPERATOR",
                "text": "<@UBOT> @sess-alpha do not process this",
                "ts": "1700000002.000100"
            }
        }),
        accepts_response_payload: None,
    };
    ws_server.event_tx.send(forbidden_envelope).await.unwrap();

    // Event sent by bot user itself (loop breaker)
    let bot_envelope = SocketEnvelope {
        envelope_id: Some("env-bot-self".into()),
        envelope_type: "events_api".into(),
        payload: serde_json::json!({
            "event": {
                "type": "message",
                "channel": "C_GENERAL",
                "channel_type": "channel",
                "user": "UBOT",
                "text": "I am the bot",
                "ts": "1700000003.000100"
            }
        }),
        accepts_response_payload: None,
    };
    ws_server.event_tx.send(bot_envelope).await.unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;

    let after_msgs_count = http_server.state.posted_messages.lock().unwrap().len();
    assert_eq!(
        before_msgs_count, after_msgs_count,
        "Forbidden channel and bot self events must be ignored"
    );

    // Cleanup
    let _ = shutdown_tx.send(());
    let _ = tokio::join!(ws_task, watcher_task);
}

#[tokio::test]
async fn test_bridge_e2e_roles_triage_managed_launch_and_personas() {
    marshal_entities::link();
    daemon::link();

    let server_port = pick_free_port();
    let server_addr: SocketAddr = format!("127.0.0.1:{server_port}").parse().unwrap();
    let _server = spawn_server(server_addr);
    let marshal_server_url = format!("ws://{server_addr}");

    // 1. Spawn Mock Slack, Mock Pulse Agents, and Mock Triage servers
    let ws_server = MockSlackSocketModeWsServer::spawn().await;
    let http_server = MockSlackHttpServer::spawn(ws_server.ws_url.clone()).await;
    let pulse_agents_server = MockPulseAgentsServer::spawn().await;
    let triage_server = MockTriageServer::spawn().await;

    // 2. Setup Role Catalog in temporary directory
    let temp_dir = tempfile::tempdir().unwrap();
    let roles_path = temp_dir.path().join("roles.json");
    let roles_json = serde_json::json!({
        "coordinator": {
            "name": "coordinator",
            "description": "Per-thread coordinator for multi-step tasks",
            "display_name": "Pulse Coordinator",
            "icon_emoji": ":brain:",
            "target": {
                "kind": "managed_preset",
                "environment_id": "env-prod",
                "preset_id": "coordinator-v1"
            }
        },
        "roles": {
            "infra": {
                "name": "infra",
                "description": "Infrastructure automation",
                "display_name": "Pulse · Infra",
                "icon_emoji": ":wrench:",
                "target": {
                    "kind": "managed_preset",
                    "environment_id": "env-prod",
                    "preset_id": "infra-v1"
                }
            }
        },
        "channel_defaults": {
            "C_INFRA": "infra"
        }
    });
    std::fs::write(&roles_path, serde_json::to_vec_pretty(&roles_json).unwrap()).unwrap();

    let mut allowed_channels = HashSet::new();
    allowed_channels.insert("C_GENERAL".to_string());
    allowed_channels.insert("C_INFRA".to_string());

    let config = Config {
        slack_app_token: "xapp-mock-token".into(),
        slack_bot_token: "xoxb-mock-token".into(),
        marshal_server_address: marshal_server_url.clone(),
        slack_api_base: http_server.base_url.clone(),
        allowed_channels,
        state_dir: temp_dir.path().to_path_buf(),
        room_prefix: "slack-".into(),
        session_id: "marshal-slack".into(),
        roles_file: Some(roles_path),
        pulse_agents_url: Some(pulse_agents_server.base_url.clone()),
        pulse_agents_auth_token: Some("mock-agents-token".into()),
        pulse_console_base_url: Some("https://console.pulse.lucid.rocks".into()),
        triage_url: Some(triage_server.triage_url.clone()),
        triage_api_key: Some("mock-triage-key".into()),
        triage_model: "gpt-4o-mini".into(),
        launch_timeout_secs: 5,
        icon_url: None,
    };

    let runner = BridgeRunner::start(config)
        .await
        .expect("start bridge runner");

    let (shutdown_tx, _) = broadcast::channel::<()>(1);
    let shutdown_rx1 = shutdown_tx.subscribe();
    let shutdown_rx2 = shutdown_tx.subscribe();

    let runner_clone1 = Arc::clone(&runner);
    let ws_task = tokio::spawn(async move {
        let _ = runner_clone1.run_socket_mode_loop(shutdown_rx1).await;
    });

    let runner_clone2 = Arc::clone(&runner);
    let watcher_task = tokio::spawn(async move {
        let _ = runner_clone2.run_outbound_watcher_loop(shutdown_rx2).await;
    });

    tokio::time::sleep(Duration::from_millis(500)).await;

    // ─── Scenario 1: Direct role call (@Pulse infra restart staging) ───────────
    let direct_role_env = SocketEnvelope {
        envelope_id: Some("env-direct-role".into()),
        envelope_type: "events_api".into(),
        payload: serde_json::json!({
            "event": {
                "type": "app_mention",
                "channel": "C_GENERAL",
                "channel_type": "channel",
                "user": "U_OPERATOR",
                "text": "<@UBOT> infra restart staging",
                "ts": "1000.000100",
                "thread_ts": null
            }
        }),
        accepts_response_payload: None,
    };
    ws_server.event_tx.send(direct_role_env).await.unwrap();

    // Verify envelope ack received
    assert!(
        wait_until(Duration::from_secs(5), || {
            let acks = ws_server.received_acks.lock().unwrap();
            acks.contains(&"env-direct-role".to_string())
        })
        .await,
        "Bridge must ack direct role envelope"
    );

    // Verify :eyes: reaction
    assert!(
        wait_until(Duration::from_secs(5), || {
            let rxns = http_server.state.added_reactions.lock().unwrap();
            rxns.iter().any(|r| {
                r.channel == "C_GENERAL" && r.timestamp == "1000.000100" && r.name == "eyes"
            })
        })
        .await,
        "Bridge must react :eyes: to direct role call"
    );

    // Verify triage server was NOT called (direct role call skips triage!)
    assert_eq!(
        triage_server.state.calls.lock().unwrap().len(),
        0,
        "Direct role call must skip triage"
    );

    // Verify pulse-agents received managed launch
    assert!(
        wait_until(Duration::from_secs(5), || {
            let launches = pulse_agents_server.state.launches.lock().unwrap();
            launches.iter().any(|l| {
                l.preset_id == "infra-v1"
                    && l.environment_id == "env-prod"
                    && l.operator_email.as_deref() == Some("operator@lucid.rocks")
            })
        })
        .await,
        "pulse-agents must receive managed launch for infra-v1"
    );

    // Verify first-task was submitted
    let (launch_id, first_task_body) = wait_until(Duration::from_secs(5), || {
        let tasks = pulse_agents_server.state.first_tasks.lock().unwrap();
        !tasks.is_empty()
    })
    .await
    .then(|| {
        let tasks = pulse_agents_server.state.first_tasks.lock().unwrap();
        (tasks[0].launch_id.clone(), tasks[0].task.clone())
    })
    .expect("first-task must be submitted");

    assert!(first_task_body.contains("restart staging"));
    assert!(first_task_body.contains("from operator@lucid.rocks via Slack"));

    // Verify Slack thread received confirmation with Persona and session URL
    assert!(
        wait_until(Duration::from_secs(5), || {
            let msgs = http_server.state.posted_messages.lock().unwrap();
            msgs.iter().any(|m| {
                m.channel == "C_GENERAL"
                    && m.thread_ts.as_deref() == Some("1000.000100")
                    && m.username.as_deref() == Some("Pulse · Infra")
                    && m.icon_emoji.as_deref() == Some(":wrench:")
                    && m.text.contains("Launched *infra*")
                    && m.text
                        .contains("<https://console.pulse.lucid.rocks/sessions/sess-launch-")
            })
        })
        .await,
        "Slack must receive launch confirmation under Pulse · Infra persona with clickable session_url"
    );

    // Connect the launched worker session to Marshal mesh
    let worker_session_id = format!("sess-{launch_id}");
    let worker_client = Arc::new(MykoClient::new());
    worker_client.set_protocol(MykoProtocol::JSON);
    worker_client.set_address(Some(marshal_server_url.clone()));
    let worker_status = worker_client.connection_status();
    wait_until(Duration::from_secs(5), || {
        matches!(worker_status.get(), ConnectionStatus::Connected(_))
    })
    .await;

    let worker_received_pushes: Arc<Mutex<Vec<NotifyChannel>>> = Arc::new(Mutex::new(Vec::new()));
    let worker_pushes_clone = Arc::clone(&worker_received_pushes);
    let worker_notify_guard =
        worker_client.on_command::<NotifyChannel, _>(move |cmd, _responder| {
            worker_pushes_clone.lock().unwrap().push(cmd);
        });
    Box::leak(Box::new(worker_notify_guard));

    let worker_session = make_agent_session(&worker_session_id, "infra-worker");
    let reg_worker_cmd = RegisterSession {
        session: worker_session.clone(),
    };
    let cell = worker_client.send_command::<RegisterSession, ()>(&reg_worker_cmd);
    marshal_slack::runner::await_command(cell, Duration::from_secs(5))
        .await
        .expect("worker session registration succeeded");

    // Human operator replies in the thread without mention
    let followup_env = SocketEnvelope {
        envelope_id: Some("env-followup-1".into()),
        envelope_type: "events_api".into(),
        payload: serde_json::json!({
            "event": {
                "type": "message",
                "channel": "C_GENERAL",
                "channel_type": "channel",
                "user": "U_OPERATOR",
                "text": "Are the containers restarting?",
                "ts": "1000.000200",
                "thread_ts": "1000.000100"
            }
        }),
        accepts_response_payload: None,
    };
    ws_server.event_tx.send(followup_env).await.unwrap();

    // Verify worker session received the follow-up push directly
    assert!(
        wait_until(Duration::from_secs(5), || {
            let pushes = worker_received_pushes.lock().unwrap();
            pushes.iter().any(|p| {
                let body = p.meta.get("body").and_then(|v| v.as_str()).unwrap_or("");
                body.contains("Are the containers restarting?")
            })
        })
        .await,
        "Worker session must receive follow-up thread reply"
    );

    // Worker replies back to Slack thread
    let worker_reply_cmd = SendMessage {
        to_session_id: SessionId(Arc::from("marshal-slack")),
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        thread_id: Some("slack:C_GENERAL:1000.000100".into()),
        reply_to: None,
        body: "Containers are recycling now.".into(),
        as_session: Some(SessionId(Arc::from(worker_session_id.clone()))),
    };
    let cell = worker_client
        .send_command::<SendMessage, marshal_entities::SendMessageResult>(&worker_reply_cmd);
    marshal_slack::runner::await_command(cell, Duration::from_secs(5))
        .await
        .expect("worker reply command succeeded");

    // Verify Slack receives outbound message posted with role persona
    assert!(
        wait_until(Duration::from_secs(5), || {
            let msgs = http_server.state.posted_messages.lock().unwrap();
            msgs.iter().any(|m| {
                m.channel == "C_GENERAL"
                    && m.thread_ts.as_deref() == Some("1000.000100")
                    && m.username.as_deref() == Some("Pulse · Infra")
                    && m.icon_emoji.as_deref() == Some(":wrench:")
                    && m.text.contains("Containers are recycling now.")
            })
        })
        .await,
        "Outbound reply in thread must use role persona (Pulse · Infra / :wrench:)"
    );

    // ─── Scenario 2: Open-ended goal triage -> Coordinator ────────────────────
    let triage_coordinator_env = SocketEnvelope {
        envelope_id: Some("env-triage-coord".into()),
        envelope_type: "events_api".into(),
        payload: serde_json::json!({
            "event": {
                "type": "app_mention",
                "channel": "C_GENERAL",
                "channel_type": "channel",
                "user": "U_OPERATOR",
                "text": "<@UBOT> fix HRLV stalls",
                "ts": "2000.000100",
                "thread_ts": null
            }
        }),
        accepts_response_payload: None,
    };
    ws_server
        .event_tx
        .send(triage_coordinator_env)
        .await
        .unwrap();

    // Verify triage server called
    assert!(
        wait_until(Duration::from_secs(5), || {
            let calls = triage_server.state.calls.lock().unwrap();
            calls.iter().any(|c| c.prompt.contains("fix HRLV stalls"))
        })
        .await,
        "Triage server must receive classification request for open-ended goal"
    );

    // Verify coordinator launched via pulse-agents
    assert!(
        wait_until(Duration::from_secs(5), || {
            let launches = pulse_agents_server.state.launches.lock().unwrap();
            launches.iter().any(|l| l.preset_id == "coordinator-v1")
        })
        .await,
        "pulse-agents must receive launch for coordinator-v1"
    );

    // Verify coordinator's first task contains specialist roles
    assert!(
        wait_until(Duration::from_secs(5), || {
            let tasks = pulse_agents_server.state.first_tasks.lock().unwrap();
            tasks.iter().any(|t| {
                t.task.contains("fix HRLV stalls")
                    && t.task
                        .contains("Available specialist roles you can coordinate with:")
                    && t.task.contains("infra: Infrastructure automation")
            })
        })
        .await,
        "Coordinator first task must include goal and list of specialist roles"
    );

    // Verify confirmation posted under Pulse Coordinator persona
    assert!(
        wait_until(Duration::from_secs(5), || {
            let msgs = http_server.state.posted_messages.lock().unwrap();
            msgs.iter().any(|m| {
                m.channel == "C_GENERAL"
                    && m.thread_ts.as_deref() == Some("2000.000100")
                    && m.username.as_deref() == Some("Pulse Coordinator")
                    && m.icon_emoji.as_deref() == Some(":brain:")
                    && m.text.contains("Launched *coordinator*")
            })
        })
        .await,
        "Confirmation posted with Pulse Coordinator persona"
    );

    // ─── Scenario 3: Open-ended goal triage -> Single role ────────────────────
    let triage_single_env = SocketEnvelope {
        envelope_id: Some("env-triage-single".into()),
        envelope_type: "events_api".into(),
        payload: serde_json::json!({
            "event": {
                "type": "app_mention",
                "channel": "C_GENERAL",
                "channel_type": "channel",
                "user": "U_OPERATOR",
                "text": "<@UBOT> single role goal",
                "ts": "3000.000100",
                "thread_ts": null
            }
        }),
        accepts_response_payload: None,
    };
    ws_server.event_tx.send(triage_single_env).await.unwrap();

    // Verify single role infra launched
    assert!(
        wait_until(Duration::from_secs(5), || {
            let msgs = http_server.state.posted_messages.lock().unwrap();
            msgs.iter().any(|m| {
                m.channel == "C_GENERAL"
                    && m.thread_ts.as_deref() == Some("3000.000100")
                    && m.username.as_deref() == Some("Pulse · Infra")
                    && m.icon_emoji.as_deref() == Some(":wrench:")
                    && m.text.contains("Launched *infra*")
            })
        })
        .await,
        "Confirmation posted with Pulse · Infra persona for triage single_role"
    );

    // ─── Scenario 4: Clarify triage (replies in thread without launch) ──────────
    let launches_before = pulse_agents_server.state.launches.lock().unwrap().len();

    let triage_clarify_env = SocketEnvelope {
        envelope_id: Some("env-triage-clarify".into()),
        envelope_type: "events_api".into(),
        payload: serde_json::json!({
            "event": {
                "type": "app_mention",
                "channel": "C_GENERAL",
                "channel_type": "channel",
                "user": "U_OPERATOR",
                "text": "<@UBOT> clarify goal",
                "ts": "4000.000100",
                "thread_ts": null
            }
        }),
        accepts_response_payload: None,
    };
    ws_server.event_tx.send(triage_clarify_env).await.unwrap();

    // Verify clarification question posted in Slack thread
    assert!(
        wait_until(Duration::from_secs(5), || {
            let msgs = http_server.state.posted_messages.lock().unwrap();
            msgs.iter().any(|m| {
                m.channel == "C_GENERAL"
                    && m.thread_ts.as_deref() == Some("4000.000100")
                    && m.text.contains("Which cluster are you seeing stalls on?")
            })
        })
        .await,
        "Clarifying question posted in thread"
    );

    // Verify NO new worker was launched
    let launches_after = pulse_agents_server.state.launches.lock().unwrap().len();
    assert_eq!(
        launches_before, launches_after,
        "Clarify triage must not launch any worker"
    );

    // Cleanup
    let _ = shutdown_tx.send(());
    let _ = tokio::join!(ws_task, watcher_task);
}
