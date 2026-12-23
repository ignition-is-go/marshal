//! End to end against a loopback Marshal cell built from this checkout, with the
//! real `marshal-infinitary run`, `status` and `mcp` processes and a stand-in
//! `infinitary-axi`. It registers nothing on any shared Marshal server and sends
//! no broadcast to anyone but its own loopback peers.
//!
//! The scenarios share one cell and one running service and run in order inside
//! a single test, because each builds on the state the one before left.

#![cfg(unix)]

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    thread,
    time::Duration,
};

use marshal_entities::{
    BroadcastMessage, DeliveryMode, JoinRoom, MessageView, ReadMessages, RoomId, SendMessage,
    Session, SessionId,
};
use marshal_infinitary::{
    config::resolve_identity,
    link::{Link, MykoLink},
};
use myko::{
    command::{CommandContext, CommandHandler},
    request::RequestContext,
    server::{MykoServerContext, Persister},
};
use myko_server::{BlackholePersister, MykoServer};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, Command},
};

const BIN: &str = env!("CARGO_BIN_EXE_marshal-infinitary");
const WAIT: Duration = Duration::from_secs(30);

struct Cell {
    address: String,
    ctx: Arc<MykoServerContext>,
    shutdown: Option<std::sync::mpsc::Sender<()>>,
    join: Option<thread::JoinHandle<()>>,
}

impl Cell {
    fn spawn() -> Self {
        marshal_entities::link();
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let bind: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel::<()>();
        let join = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
                let server = Arc::new(
                    MykoServer::builder()
                        .with_bind_addr(bind)
                        .with_default_persister(blackhole)
                        .build(),
                );
                ready_tx.send(server.ctx()).unwrap();
                tokio::select! {
                    result = server.run() => result.expect("run test cell"),
                    _ = tokio::task::spawn_blocking(move || shutdown_rx.recv()) => {}
                }
            });
        });
        let ctx = Arc::new(ready_rx.recv_timeout(WAIT).expect("cell context"));
        Self {
            address: format!("ws://{bind}"),
            ctx,
            shutdown: Some(shutdown_tx),
            join: Some(join),
        }
    }

    fn context(&self) -> CommandContext {
        let request = RequestContext::internal(
            uuid::Uuid::new_v4().to_string().into(),
            self.ctx.host_id,
            "infinitary-e2e",
        );
        CommandContext::new(
            Arc::from("infinitary-e2e"),
            Arc::new(request),
            Arc::clone(&self.ctx),
        )
    }
}

impl Drop for Cell {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Poll until `check` holds; never a fixed sleep.
async fn until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + WAIT;
    while !check().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn peer_row(id: &str, operator: &str) -> Session {
    Session {
        id: SessionId(Arc::from(id)),
        managed_presence: false,
        client_id: None,
        agent_id: None,
        pid: std::process::id(),
        cwd: "/work/api".into(),
        git_branch: None,
        current_task: None,
        session_name: None,
        activity: None,
        kind: Some("claude".into()),
        intake: Some(marshal_entities::SessionIntake::Open),
        connected_at: 1,
        last_activity_at: None,
        last_tool: None,
        last_tool_at: None,
        operator: Some(operator.into()),
        host: Some(marshal_entities::HostInfo {
            name: "build-box".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
        }),
        project: Some("api".into()),
        channels_enabled: Some(true),
        acks_pushes: None,
        queued_wake: None,
        session_url: None,
        levi_task: None,
    }
}

async fn connect_peer(address: &str, id: &str, operator: &str) -> Arc<MykoLink> {
    let link = Arc::new(MykoLink::new(address));
    link.set_session(peer_row(id, operator));
    link.start();
    let probe = Arc::clone(&link);
    let id = id.to_string();
    until(&format!("{id} on the roster"), move || {
        let (probe, id) = (Arc::clone(&probe), id.clone());
        async move { probe.is_connected() && probe.session_row(&id).is_some() }
    })
    .await;
    link
}

fn sid(id: &str) -> SessionId {
    SessionId(Arc::from(id))
}

fn read(who: &str, unread: bool, inbox: bool) -> ReadMessages {
    ReadMessages {
        room: None,
        from: None,
        to_session: unread.then(|| sid(who)),
        inbox,
        sent: false,
        unread,
        thread_id: None,
        since: None,
        limit: Some(100),
        as_session: Some(sid(who)),
    }
}

async fn unread_of(link: &MykoLink, who: &str) -> Vec<MessageView> {
    link.read_messages(read(who, true, false))
        .await
        .map(|r| r.messages)
        .unwrap_or_default()
}

/// A peer's inbox history: the daemon marks a live push read for a peer that does not ack pushes.
async fn inbox_of(link: &MykoLink, who: &str) -> Vec<MessageView> {
    link.read_messages(read(who, false, true))
        .await
        .map(|r| r.messages)
        .unwrap_or_default()
}

async fn send(link: &MykoLink, from: &str, to: &str, body: &str) -> String {
    let result = link
        .send_message(SendMessage {
            to_session_id: sid(to),
            response_required: false,
            delivery: DeliveryMode::default(),
            thread_id: None,
            reply_to: None,
            body: body.into(),
            as_session: Some(sid(from)),
        })
        .await
        .expect("send");
    result.message_id.0.to_string()
}

struct StandIn {
    dir: PathBuf,
}

#[derive(Debug)]
struct Call {
    args: Vec<String>,
}

impl StandIn {
    fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }
    fn mode(&self, mode: &str) {
        std::fs::write(self.dir.join("mode"), mode).unwrap();
    }
    fn reply(&self, reply: &str) {
        std::fs::write(self.dir.join("reply"), reply).unwrap();
    }
    fn calls(&self) -> Vec<Call> {
        let mut files: Vec<_> = std::fs::read_dir(self.dir.join("calls"))
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        files.sort();
        files
            .into_iter()
            .map(|p| {
                let raw = std::fs::read(p).unwrap();
                let mut args: Vec<String> = raw
                    .split(|b| *b == 0)
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect();
                args.pop(); // the trailing NUL
                Call { args }
            })
            .collect()
    }
    fn verbs(&self, verb: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|c| c.args.first().map(String::as_str) == Some(verb))
            .collect()
    }
    fn says(&self) -> usize {
        self.verbs("say").len()
    }
}

struct Env {
    vars: BTreeMap<&'static str, String>,
}

impl Env {
    fn command(&self, subcommand: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(subcommand)
            .env_remove("INFINITARY_AXI_KEY")
            .env_remove("MARSHAL_INFINITARY_SESSION_ID")
            .kill_on_drop(true);
        for (k, v) in &self.vars {
            command.env(k, v);
        }
        command
    }

    fn start_service(&self) -> Child {
        self.command(&["run"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start the service")
    }

    async fn status(&self, wait: Option<&str>) -> (i32, String) {
        let mut args = vec!["status"];
        if let Some(wait) = wait {
            args.extend(["--wait", wait]);
        }
        let out = self.command(&args).output().await.expect("status");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }
}

async fn stop(child: &mut Child) {
    let _ = child.start_kill();
    let _ = child.wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_service_and_mcp_work_against_a_loopback_marshal() {
    let cell = Cell::spawn();
    let work = tempfile::tempdir().unwrap();
    let state = work.path().join("state");
    let standin_dir = work.path().join("standin");
    std::fs::create_dir_all(&standin_dir).unwrap();
    let script = work.path().join("infinitary-axi");
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/standin-infinitary-axi.sh"
        ),
        &script,
    )
    .unwrap();
    let standin = StandIn::new(&standin_dir);
    standin.reply("I will take it");

    let env = Env {
        vars: BTreeMap::from([
            ("MARSHAL_DAEMON_ADDRESS", cell.address.clone()),
            ("MARSHAL_INFINITARY_STATE_DIR", state.display().to_string()),
            ("MARSHAL_INFINITARY_AXI", script.display().to_string()),
            ("MARSHAL_INFINITARY_OPERATOR", "trevor".into()),
            ("STANDIN_DIR", standin_dir.display().to_string()),
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("HOME", work.path().display().to_string()),
        ]),
    };
    // The identity install-service would have written, so peers can address the session before it starts.
    let fm = resolve_identity(
        &state,
        &env.vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        true,
    )
    .unwrap()
    .session_id;

    let peer_a = connect_peer(&cell.address, "peer-a", "trevor").await;
    let peer_b = connect_peer(&cell.address, "peer-b", "someone-else").await;
    let mut service = env.start_service();

    // 1. Registers, and status --wait exits 0 once both sides are connected.
    let (code, out) = env.status(Some("30")).await;
    assert_eq!(
        (code, out.as_str()),
        (
            0,
            "ok: marshal connected, session registered, infinitary connected\n"
        )
    );
    let row = peer_a
        .roster()
        .into_iter()
        .find(|s| s.id.0.as_ref() == fm)
        .expect("first mate on the roster");
    assert_eq!(row.kind.as_deref(), Some("infinitary"));
    assert_eq!(row.session_name.as_deref(), Some("first-mate"));
    assert_eq!(row.operator.as_deref(), Some("trevor"));
    assert_eq!(row.acks_pushes, Some(true));
    {
        let peer = Arc::clone(&peer_a);
        let fm = fm.clone();
        until("task counts in the Marshal status", move || {
            let (peer, fm) = (Arc::clone(&peer), fm.clone());
            async move {
                peer.session_row(&fm)
                    .and_then(|r| r.current_task)
                    .is_some_and(|t| t.contains("3 working"))
            }
        })
        .await;
    }
    assert!(
        !format!("{:?}", peer_a.roster()).contains("private"),
        "task titles never reach the roster"
    );

    // 2. A direct message from the captain's operator becomes a say, is acked, and the reply returns threaded.
    let sent = send(
        &peer_a,
        "peer-a",
        &fm,
        "can you take the deploy to staging?",
    )
    .await;
    until("the say", || async { standin.says() == 1 }).await;
    let text = standin.verbs("say")[0].args[5].clone();
    assert!(
        text.contains("can you take the deploy to staging?"),
        "{text}"
    );
    assert!(text.contains("build-box"), "{text}");
    until("the ack", || async {
        unread_of(&peer_a, &fm).await.is_empty()
    })
    .await;
    until("the relayed reply", || async {
        inbox_of(&peer_a, "peer-a")
            .await
            .iter()
            .any(|m| m.body == "I will take it")
    })
    .await;
    let reply = inbox_of(&peer_a, "peer-a")
        .await
        .into_iter()
        .find(|m| m.body == "I will take it")
        .unwrap();
    assert_eq!(reply.from_session_id.0.as_ref(), fm);
    assert_eq!(
        reply.reply_to.as_ref().map(|r| r.0.to_string()),
        Some(sent.clone())
    );
    // The first message of a conversation has no thread; Marshal threads the reply on its id.
    assert_eq!(reply.thread_id.as_deref(), Some(sent.as_str()));

    // 3. A peer reporting another operator goes through note, not say.
    let before = standin.says();
    let other = send(&peer_b, "peer-b", &fm, "hello from another operator").await;
    until("the note", || async { standin.verbs("note").len() == 1 }).await;
    let note = &standin.verbs("note")[0];
    assert_eq!(
        note.args[1..6],
        [
            "--json",
            "--source",
            "marshal",
            "--request-id",
            &format!("marshal:{other}")
        ]
    );
    assert_eq!(standin.says(), before);

    // 4. An @mention in a room is a say; a plain room broadcast is not.
    for who in ["peer-a", fm.as_str()] {
        peer_a
            .join_room(JoinRoom {
                name: "ops".into(),
                description: None,
                as_session: Some(sid(who)),
            })
            .await
            .expect("join ops");
    }
    let before = standin.says();
    let broadcast = |body: String| {
        let ctx = cell.context();
        BroadcastMessage {
            response_required: false,
            delivery: DeliveryMode::default(),
            thread_id: None,
            reply_to: None,
            to_room_id: RoomId(Arc::from("ops")),
            body,
            as_session: Some(sid("peer-a")),
        }
        .execute(ctx)
        .expect("broadcast")
    };
    broadcast("ambient chatter".into());
    broadcast(format!(
        "@{} please look at the queue",
        marshal_entities::nickname(&fm)
    ));
    until("the mention say", || async { standin.says() == before + 1 }).await;
    let text = standin.verbs("say").last().unwrap().args[5].clone();
    assert!(text.contains("[@mention in"), "{text}");
    assert!(text.contains("please look at the queue"));
    assert!(
        !format!("{:?}", standin.calls()).contains("ambient chatter"),
        "plain room chatter never reaches Infinitary"
    );

    // 5. Mail that arrives while the service is down is drained on start, once.
    stop(&mut service).await;
    let before = standin.says();
    send(&peer_a, "peer-a", &fm, "while you were down").await;
    service = env.start_service();
    until("the drained say", || async { standin.says() == before + 1 }).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(standin.says(), before + 1);
    assert!(standin.verbs("say").last().unwrap().args[5].contains("while you were down"));

    // 6. A message the ledger says was handed over, but whose ack was lost, is acked and never said again.
    stop(&mut service).await;
    let before = standin.says();
    let handed = send(&peer_a, "peer-a", &fm, "said before the crash, ack lost").await;
    let line =
        json!({ "k": "done", "id": handed, "route": "say", "at": marshal_infinitary::now_ms() });
    let mut ledger = std::fs::OpenOptions::new()
        .append(true)
        .open(state.join("ledger.jsonl"))
        .unwrap();
    std::io::Write::write_all(&mut ledger, format!("{line}\n").as_bytes()).unwrap();
    service = env.start_service();
    until("the ack of the journaled message", || async {
        unread_of(&peer_a, &fm).await.is_empty()
    })
    .await;
    assert_eq!(standin.says(), before);

    // 7. With Infinitary closed the message stays unread and status fails; it is said once the app is back.
    standin.mode("closed");
    send(&peer_a, "peer-a", &fm, "anyone there?").await;
    until("status to report Infinitary down", || async {
        env.status(None).await.0 == 1
    })
    .await;
    assert!(
        unread_of(&peer_a, &fm)
            .await
            .iter()
            .any(|m| m.body == "anyone there?")
    );
    let before = standin.says();
    standin.mode("ok");
    until("the retried say", || async { standin.says() == before + 1 }).await;
    until("status to report both connected", || async {
        env.status(None).await.0 == 0
    })
    .await;
    until("the ack after the retry", || async {
        unread_of(&peer_a, &fm).await.is_empty()
    })
    .await;

    // 8. The mcp subcommand acts as the same session and has no broadcast tool.
    let mut mcp = env
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start mcp");
    let mut stdin = mcp.stdin.take().unwrap();
    let mut lines = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let mut next_id = 0;
    let mut rpc = |method: &str, params: Value| {
        next_id += 1;
        (
            next_id,
            format!(
                "{}\n",
                json!({ "jsonrpc": "2.0", "id": next_id, "method": method, "params": params })
            ),
        )
    };
    async fn ask(
        stdin: &mut tokio::process::ChildStdin,
        lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        id_line: (i32, String),
    ) -> Value {
        stdin.write_all(id_line.1.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
        let line = tokio::time::timeout(WAIT, lines.next_line())
            .await
            .expect("mcp answered")
            .unwrap()
            .expect("mcp output");
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], id_line.0, "{line}");
        answer
    }
    let init = rpc(
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "e2e", "version": "1" } }),
    );
    ask(&mut stdin, &mut lines, init).await;
    let tools = ask(&mut stdin, &mut lines, rpc("tools/list", json!({}))).await;
    let mut names: Vec<String> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "join_room",
            "leave_room",
            "messages",
            "roster",
            "send_message",
            "whoami"
        ]
    );

    let mut call = async |name: &str, args: Value| -> (bool, Value) {
        let answer = ask(
            &mut stdin,
            &mut lines,
            rpc("tools/call", json!({ "name": name, "arguments": args })),
        )
        .await;
        let result = &answer["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let is_error = result["isError"] == true;
        (
            is_error,
            if is_error {
                Value::String(text)
            } else {
                serde_json::from_str(&text).unwrap_or(Value::String(text))
            },
        )
    };
    let (_, who) = call("whoami", json!({})).await;
    assert_eq!(who["sessionId"], fm.as_str());
    assert_eq!(who["servicePresent"], true);
    assert_eq!(who["socketConnected"], true);
    let (_, roster) = call("roster", json!({})).await;
    let mut ids: Vec<String> = roster
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sessionId"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    let mut expected = vec![fm.clone(), "peer-a".to_string(), "peer-b".to_string()];
    expected.sort();
    assert_eq!(ids, expected);
    let (_, sent) = call(
        "send_message",
        json!({ "to": "peer-a", "body": "status from the first mate" }),
    )
    .await;
    assert_eq!(sent["sent"], true);
    until("the mcp message in peer-a's inbox", || async {
        inbox_of(&peer_a, "peer-a")
            .await
            .iter()
            .any(|m| m.body == "status from the first mate" && m.from_session_id.0.as_ref() == fm)
    })
    .await;
    assert!(
        call("send_message", json!({ "to": fm, "body": "me" }))
            .await
            .0,
        "writing to its own session is refused"
    );
    let (_, joined) = call("join_room", json!({ "name": "ops2" })).await;
    assert_eq!(joined["name"], "ops2");
    let (_, left) = call("leave_room", json!({ "room": "ops2" })).await;
    assert_eq!(left["left"], true);
    let (_, history) = call("messages", json!({ "limit": 10 })).await;
    assert!(
        history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["body"] == "while you were down")
    );
    drop(stdin);
    let _ = mcp.wait().await;

    assert!(
        !standin_dir.join("saw-key").exists(),
        "the service never hands its environment key to infinitary-axi"
    );

    stop(&mut service).await;
    peer_a.stop();
    peer_b.stop();
    drop(cell);
}
