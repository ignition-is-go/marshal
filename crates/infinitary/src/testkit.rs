//! In-memory stand-ins for the unit tests: a Marshal that holds unread direct
//! messages for the first mate and honours acks, and an `infinitary-axi` that
//! prints the answer shapes the real command prints (`say` with `--json`, the
//! bare command's `tasks` line, and `error:`/`code:` lines for a refusal).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use marshal_entities::{
    AckMessages, AckMessagesResult, HostInfo, JoinRoom, JoinRoomResult, LeaveRoom, LeaveRoomResult,
    MessageView, ReadMessages, ReadMessagesResult, RoomId, SendMessage, SendMessageResult, Session,
    SessionIntake,
};
use tokio::sync::mpsc;

use crate::axi::{Exec, ExecResult};
use crate::config::Config;
use crate::link::{Link, LinkError, LinkEvent, LinkResult, message_id, session_id};
use crate::service::{Clock, Service, ServiceDeps, Timing};

pub const ME: &str = "first-mate-test";

pub fn test_config(dir: &std::path::Path) -> Config {
    Config {
        address: "ws://unused".into(),
        session_id: ME.into(),
        install_id: "install-test".into(),
        operator: "trevor".into(),
        intake: SessionIntake::Open,
        state_dir: dir.to_path_buf(),
        axi: "infinitary-axi".into(),
        host: HostInfo {
            name: "laptop".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
        },
    }
}

pub fn message(id: &str, from: &str) -> MessageView {
    MessageView {
        message_id: message_id(id),
        from_session_id: session_id(from),
        from_participant: None,
        to_session_id: Some(session_id(ME)),
        to_room_id: None,
        to_operator: None,
        response_required: false,
        delivery: Default::default(),
        thread_id: None,
        reply_to: None,
        body: "hello".into(),
        sent_at: 1_000,
        read_by_me: false,
    }
}

pub fn peer_row(id: &str, operator: &str) -> Session {
    Session {
        id: session_id(id),
        managed_presence: false,
        client_id: None,
        agent_id: None,
        pid: 1,
        cwd: "/work/api".into(),
        git_branch: Some("main".into()),
        current_task: None,
        session_name: None,
        activity: None,
        kind: Some("claude".into()),
        intake: None,
        connected_at: 1,
        last_activity_at: None,
        last_tool: None,
        last_tool_at: None,
        operator: Some(operator.into()),
        host: Some(HostInfo {
            name: "build-box".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
        }),
        project: Some("api".into()),
        channels_enabled: None,
        acks_pushes: None,
        session_url: None,
        levi_task: None,
    }
}

/// An in-memory Marshal: unread direct messages for the first mate, honouring acks.
pub struct FakeLink {
    pub connected: AtomicBool,
    pub inbox: Mutex<Vec<MessageView>>,
    pub acked: Mutex<HashSet<String>>,
    pub sent: Mutex<Vec<SendMessage>>,
    pub statuses: Mutex<Vec<String>>,
    pub reads: Mutex<Vec<ReadMessages>>,
    pub ack_fails: AtomicBool,
    /// Errors to raise for a command, once each time it is queued.
    pub fail_next: Mutex<HashMap<&'static str, VecDeque<LinkError>>>,
    pub rows: Mutex<HashMap<String, Session>>,
    tx: mpsc::UnboundedSender<LinkEvent>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<LinkEvent>>>,
}

impl Default for FakeLink {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            connected: AtomicBool::new(true),
            inbox: Mutex::default(),
            acked: Mutex::default(),
            sent: Mutex::default(),
            statuses: Mutex::default(),
            reads: Mutex::default(),
            ack_fails: AtomicBool::new(false),
            fail_next: Mutex::default(),
            rows: Mutex::default(),
            tx,
            rx: Mutex::new(Some(rx)),
        }
    }
}

impl FakeLink {
    pub fn push(&self) {
        let _ = self.tx.send(LinkEvent::Notify);
    }

    pub fn fail(&self, command: &'static str, error: LinkError) {
        self.fail_next
            .lock()
            .unwrap()
            .entry(command)
            .or_default()
            .push_back(error);
    }

    pub fn deliver(&self, m: MessageView) {
        self.inbox.lock().unwrap().push(m);
    }

    pub fn unread(&self) -> Vec<String> {
        let acked = self.acked.lock().unwrap();
        self.inbox
            .lock()
            .unwrap()
            .iter()
            .filter(|m| !acked.contains(m.message_id.0.as_ref()))
            .map(|m| m.message_id.0.to_string())
            .collect()
    }

    pub fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::SeqCst);
        let _ = self.tx.send(LinkEvent::Connection(connected));
    }

    fn pending_failure(&self, command: &'static str) -> LinkResult<()> {
        match self
            .fail_next
            .lock()
            .unwrap()
            .get_mut(command)
            .and_then(VecDeque::pop_front)
        {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Link for FakeLink {
    fn start(&self) {}
    fn stop(&self) {}
    fn events(&self) -> mpsc::UnboundedReceiver<LinkEvent> {
        self.rx.lock().unwrap().take().expect("events taken once")
    }
    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }
    fn set_session(&self, row: Session) {
        self.rows.lock().unwrap().insert(row.id.0.to_string(), row);
    }
    fn session_row(&self, id: &str) -> Option<Session> {
        self.rows.lock().unwrap().get(id).cloned()
    }
    fn roster(&self) -> Vec<Session> {
        self.rows.lock().unwrap().values().cloned().collect()
    }
    fn nickname_for(&self, id: &str) -> String {
        format!("nick-{id}")
    }

    async fn read_messages(&self, command: ReadMessages) -> LinkResult<ReadMessagesResult> {
        self.pending_failure("ReadMessages")?;
        let limit = command.limit.unwrap_or(50) as usize;
        let from = command.from.clone();
        self.reads.lock().unwrap().push(command);
        let acked = self.acked.lock().unwrap().clone();
        let mut matched: Vec<MessageView> = self
            .inbox
            .lock()
            .unwrap()
            .iter()
            .filter(|m| !acked.contains(m.message_id.0.as_ref()))
            .filter(|m| from.as_ref().is_none_or(|f| *f == m.from_session_id))
            .cloned()
            .collect();
        let total_matched = matched.len() as u32;
        // The real daemon answers with the newest `limit` of what matched.
        matched.sort_by_key(|m| std::cmp::Reverse(m.sent_at));
        matched.truncate(limit);
        Ok(ReadMessagesResult {
            messages: matched,
            total_matched,
        })
    }

    async fn ack(&self, command: AckMessages) -> LinkResult<AckMessagesResult> {
        self.pending_failure("AckMessages")?;
        if self.ack_fails.load(Ordering::SeqCst) {
            return Err(LinkError::Rejected("ack refused".into()));
        }
        self.acked
            .lock()
            .unwrap()
            .extend(command.message_ids.iter().map(|id| id.0.to_string()));
        Ok(AckMessagesResult {
            newly_acked: 1,
            already_acked: 0,
        })
    }

    async fn send_message(&self, command: SendMessage) -> LinkResult<SendMessageResult> {
        self.pending_failure("SendMessage")?;
        let to = command.to_session_id.clone();
        self.sent.lock().unwrap().push(command);
        Ok(SendMessageResult {
            message_id: message_id("out-1"),
            to_session_id: to,
            sent_at: 1,
            presentation: None,
            live_push: Default::default(),
            wake: Default::default(),
            delivered_live: false,
        })
    }

    async fn join_room(&self, command: JoinRoom) -> LinkResult<JoinRoomResult> {
        self.pending_failure("JoinRoom")?;
        Ok(JoinRoomResult {
            room_id: RoomId(Arc::from(command.name.as_str())),
            name: command.name,
            joined: true,
            created: true,
        })
    }

    async fn leave_room(&self, command: LeaveRoom) -> LinkResult<LeaveRoomResult> {
        self.pending_failure("LeaveRoom")?;
        Ok(LeaveRoomResult {
            room_id: RoomId(Arc::from(command.room.as_str())),
            left: true,
        })
    }

    async fn set_current_task(&self, _session: &str, task: Option<String>) -> LinkResult<()> {
        self.statuses.lock().unwrap().extend(task);
        Ok(())
    }

    async fn set_last_activity(&self, _session: &str, _at: i64) -> LinkResult<()> {
        Ok(())
    }
}

/// What a stand-in `infinitary-axi` answers for one call.
#[derive(Clone, Debug)]
pub enum Reply {
    /// Success; for a say, the reply line it prints.
    Ok,
    Said(String),
    Closed,
    Refused,
    /// An accepted turn whose answer never arrived.
    TimedOut,
    Unspawned,
    Raw {
        exit: Option<i32>,
        stdout: String,
    },
}

#[derive(Clone, Debug)]
pub struct AxiCall {
    pub verb: String,
    pub args: Vec<String>,
    /// The say or note text.
    pub text: String,
    /// For a say with an attachment: what the file held and its modes, read while the command ran.
    pub attachment: Option<Attachment>,
}

#[derive(Clone, Debug)]
pub struct Attachment {
    pub path: String,
    pub content: String,
    pub mode: u32,
    pub dir_mode: u32,
}

type Rule = Box<dyn Fn(&AxiCall) -> Reply + Send + Sync>;

/// An in-process `infinitary-axi`: records every call and answers by a rule the test sets.
pub struct FakeAxi {
    calls: Mutex<Vec<AxiCall>>,
    say: Mutex<Rule>,
    note: Mutex<Rule>,
    probe: Mutex<Rule>,
}

impl Default for FakeAxi {
    fn default() -> Self {
        Self {
            calls: Mutex::default(),
            say: Mutex::new(Box::new(|_| Reply::Ok)),
            note: Mutex::new(Box::new(|_| Reply::Ok)),
            probe: Mutex::new(Box::new(|_| Reply::Ok)),
        }
    }
}

impl FakeAxi {
    pub fn on_say(&self, reply: Reply) {
        *self.say.lock().unwrap() = Box::new(move |_| reply.clone());
    }
    pub fn on_say_with(&self, rule: impl Fn(&AxiCall) -> Reply + Send + Sync + 'static) {
        *self.say.lock().unwrap() = Box::new(rule);
    }
    pub fn on_note(&self, reply: Reply) {
        *self.note.lock().unwrap() = Box::new(move |_| reply.clone());
    }
    pub fn on_probe(&self, reply: Reply) {
        *self.probe.lock().unwrap() = Box::new(move |_| reply.clone());
    }
    /// Every verb answers `reply` (a closed app, say).
    pub fn on_all(&self, reply: Reply) {
        self.on_say(reply.clone());
        self.on_note(reply.clone());
        self.on_probe(reply);
    }
    pub fn calls(&self) -> Vec<AxiCall> {
        self.calls.lock().unwrap().clone()
    }
    pub fn verbs(&self, verb: &str) -> Vec<AxiCall> {
        self.calls()
            .into_iter()
            .filter(|c| c.verb == verb)
            .collect()
    }
}

fn shape(verb: &str, reply: Reply) -> ExecResult {
    let base = ExecResult {
        spawned: true,
        ..Default::default()
    };
    match reply {
        Reply::Closed => ExecResult {
            exit_code: Some(1),
            stdout: "error: Infinitary is not running\ncode: NO_CHANNEL".into(),
            ..base
        },
        Reply::Refused => ExecResult {
            exit_code: Some(1),
            stdout: "error: the command is switched off in Settings\ncode: REFUSED".into(),
            ..base
        },
        Reply::Unspawned => ExecResult {
            spawned: false,
            ..Default::default()
        },
        Reply::TimedOut => ExecResult {
            timed_out: true,
            ..base
        },
        Reply::Raw { exit, stdout } => ExecResult {
            exit_code: exit,
            stdout,
            ..base
        },
        Reply::Ok | Reply::Said(_) => {
            let stdout = match verb {
                "say" => {
                    let reply = if let Reply::Said(text) = &reply { text.clone() } else { "none yet after 50 s".to_string() };
                    serde_json::json!({ "sent": "yes", "reply": reply, "cards": "0 new cards" }).to_string()
                }
                "note" => serde_json::json!({ "id": "evt", "recorded": true }).to_string(),
                _ => serde_json::json!({
                    "cards": "0 open cards; nothing waits on you",
                    "tasks": "2 waiting on you · 3 working · 1 idle · 4 queued · 5 in the backlog · 6 done this week",
                    "working": [{ "key": "SECRET-1", "title": "A private task title", "activity": "thinking" }],
                })
                .to_string(),
            };
            ExecResult {
                exit_code: Some(0),
                stdout,
                ..base
            }
        }
    }
}

impl Exec for FakeAxi {
    async fn run(&self, _file: &str, args: &[String], _timeout: Duration) -> ExecResult {
        let verb = if args[0].starts_with("--") {
            "probe".to_string()
        } else {
            args[0].clone()
        };
        let text = match verb.as_str() {
            "say" => args[args.iter().position(|a| a == "--for").unwrap() + 2].clone(),
            "note" => args.last().cloned().unwrap_or_default(),
            _ => String::new(),
        };
        let mut call = AxiCall {
            verb: verb.clone(),
            args: args.to_vec(),
            text,
            attachment: None,
        };
        if let Some(i) = args.iter().position(|a| a == "--file") {
            let path = std::path::PathBuf::from(&args[i + 1]);
            let mode = |p: &std::path::Path| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::metadata(p)
                        .map(|m| m.permissions().mode() & 0o777)
                        .unwrap_or(0)
                }
                #[cfg(not(unix))]
                {
                    let _ = p;
                    0
                }
            };
            call.attachment = Some(Attachment {
                path: path.display().to_string(),
                content: std::fs::read_to_string(&path).unwrap_or_default(),
                mode: mode(&path),
                dir_mode: mode(path.parent().unwrap()),
            });
        }
        let reply = match verb.as_str() {
            "say" => (self.say.lock().unwrap())(&call),
            "note" => (self.note.lock().unwrap())(&call),
            _ => (self.probe.lock().unwrap())(&call),
        };
        self.calls.lock().unwrap().push(call);
        shape(&verb, reply)
    }
}

/// A clock a test moves by hand.
pub fn manual_clock(start: i64) -> (Clock, Arc<std::sync::atomic::AtomicI64>) {
    let cell = Arc::new(std::sync::atomic::AtomicI64::new(start));
    let reader = Arc::clone(&cell);
    (Arc::new(move || reader.load(Ordering::SeqCst)), cell)
}

pub const FAST: Timing = Timing {
    batch_ms: 20,
    poll_ms: 200,
    liveness_ms: 100,
    probe_ms: 500,
};

/// A service wired to the fakes, in a folder of its own.
pub struct Rig {
    pub dir: tempfile::TempDir,
    pub link: Arc<FakeLink>,
    pub axi: Arc<FakeAxi>,
    pub service: Service<FakeLink, FakeAxi>,
    pub clock: Arc<std::sync::atomic::AtomicI64>,
    pub log: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    pub fn new() -> Self {
        Self::with(|_| {})
    }

    pub fn with(tweak: impl FnOnce(&mut Config)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self::in_dir(dir, tweak)
    }

    pub fn in_dir(dir: tempfile::TempDir, tweak: impl FnOnce(&mut Config)) -> Self {
        let mut cfg = test_config(dir.path());
        tweak(&mut cfg);
        let (link, axi) = (Arc::new(FakeLink::default()), Arc::new(FakeAxi::default()));
        let (clock_fn, clock) = manual_clock(1_000_000);
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&log);
        let service = Service::new(ServiceDeps {
            cfg,
            link: Arc::clone(&link),
            exec: Arc::clone(&axi),
            timing: Some(FAST),
            now: Some(clock_fn),
            log: Some(Arc::new(move |line| {
                sink.lock().unwrap().push(line.to_string())
            })),
        })
        .unwrap();
        link.rows
            .lock()
            .unwrap()
            .insert("peer-a".into(), peer_row("peer-a", "trevor"));
        link.rows
            .lock()
            .unwrap()
            .insert("peer-b".into(), peer_row("peer-b", "someone-else"));
        Self {
            dir,
            link,
            axi,
            service,
            clock,
            log,
        }
    }

    pub fn advance(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }
}

/// Poll until `check` holds, so a test never sleeps a fixed time.
pub async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
