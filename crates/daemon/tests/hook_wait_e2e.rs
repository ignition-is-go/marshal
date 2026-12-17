//! End-to-end test of `/hook/wait`, the long-poll `marshal-shim watch` holds
//! open under Claude Code's Monitor tool so an idle session hears a direct
//! message without the live-channel flag.
//!
//! The contract: a message sent while the wait is held is returned promptly
//! and acked; a waiter that went away never has a message acked on its
//! behalf; and an idle wait ends empty at its timeout.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use marshal_entities::{
    DeliveryMode, GetAllWakeWatchers, QueuedWake, SendMessage, Session, SessionId,
    SetSessionQueuedWake, WakeWatcher,
};
use myko::{
    command::{CommandContext, CommandHandler},
    entities::client::ClientId,
    request::RequestContext,
    server::{MykoServerContext, Persister},
    wire::{MEvent, MEventType},
};
use myko_server::{BlackholePersister, MykoServer};
use uuid::Uuid;

const RECIPIENT: &str = r#"{"session_id":"recipient","cwd":"/work/repo"}"#;

fn pick_free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("pick free port");
    let p = l.local_addr().unwrap().port();
    drop(l);
    p
}

fn sender() -> Session {
    Session {
        id: SessionId(Arc::from("sender")),
        managed_presence: false,
        client_id: Some(ClientId(Arc::from("c-sender"))),
        agent_id: None,
        pid: 0,
        cwd: "/repo".into(),
        git_branch: None,
        current_task: None,
        session_name: None,
        activity: None,
        kind: None,
        intake: None,
        connected_at: 100,
        last_activity_at: None,
        last_tool: None,
        last_tool_at: None,
        operator: None,
        host: None,
        project: None,
        channels_enabled: None,
        acks_pushes: None,
        queued_wake: None,
        session_url: None,
        levi_task: None,
    }
}

fn cmd_ctx(ctx: &MykoServerContext) -> CommandContext {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        Some(Arc::<str>::from("c-sender")),
        vec![Arc::<str>::from("test")],
        Uuid::new_v4(),
        chrono::Utc::now().to_rfc3339(),
    );
    CommandContext::new(
        Arc::<str>::from("SendMessage"),
        Arc::new(req),
        Arc::new(ctx.clone()),
    )
}

fn send(ctx: &MykoServerContext, body: &str) {
    SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from("recipient")),
        body: body.into(),
        as_session: None,
    }
    .execute(cmd_ctx(ctx))
    .expect("send to recipient");
}

fn request(target: &str, body: &str) -> String {
    format!(
        "POST {target} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn http_post(addr: SocketAddr, target: &str, body: &str) -> String {
    let mut s = TcpStream::connect(addr).expect("connect hook listener");
    s.write_all(request(target, body).as_bytes())
        .expect("write request");
    let mut resp = String::new();
    s.read_to_string(&mut resp).expect("read response");
    resp.split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or("")
        .to_string()
}

/// The whole response, status line and headers included.
fn http_post_raw(addr: SocketAddr, target: &str, body: &str) -> String {
    let mut s = TcpStream::connect(addr).expect("connect hook listener");
    s.write_all(request(target, body).as_bytes())
        .expect("write request");
    let mut resp = String::new();
    s.read_to_string(&mut resp).expect("read response");
    resp
}

/// Bring up a daemon context with the real hook listener and a seeded sender.
fn start() -> (MykoServerContext, SocketAddr) {
    let (ctx, addr, stop) = start_stoppable();
    // Never stopped: leak the sender so the listener keeps running.
    Box::leak(Box::new(stop));
    (ctx, addr)
}

fn start_stoppable() -> (
    MykoServerContext,
    SocketAddr,
    tokio::sync::watch::Sender<bool>,
) {
    marshal_entities::link();
    daemon::link();
    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    let ctx = server.ctx();
    Box::leak(Box::new(server));
    let event = MEvent::from_item(&sender(), MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![event]).expect("seed sender");

    let addr: SocketAddr = format!("127.0.0.1:{}", pick_free_port()).parse().unwrap();
    let listener_ctx = ctx.clone();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async move {
            let _ = daemon::http_listener::run_until(addr, Arc::new(listener_ctx), stop_rx).await;
        });
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while TcpStream::connect(addr).is_err() {
        assert!(Instant::now() < deadline, "hook listener never came up");
        thread::sleep(Duration::from_millis(25));
    }
    // Register the recipient so sends to it are routable.
    http_post(addr, "/hook/session-register?harness=claude", RECIPIENT);
    (ctx, addr, stop)
}

#[test]
fn held_wait_returns_a_message_sent_during_it_and_acks_it() {
    let (ctx, addr) = start();

    let waiter = thread::spawn(move || {
        let started = Instant::now();
        let body = http_post(addr, "/hook/wait?harness=claude&timeout=30", RECIPIENT);
        (body, started.elapsed())
    });
    thread::sleep(Duration::from_millis(300));
    send(&ctx, "WAIT-E2E-live-marker");

    let (body, elapsed) = waiter.join().expect("waiter thread");
    assert!(
        body.contains("WAIT-E2E-live-marker") && body.contains("<marshal_inbox"),
        "held wait did not return the message; got: {body:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "wait returned only after {elapsed:?}; it must return when the message lands"
    );

    let again = http_post(addr, "/hook/prompt-submit", RECIPIENT);
    assert!(
        !again.contains("WAIT-E2E-live-marker"),
        "a message the wait delivered must be acked; got: {again:?}"
    );
}

#[test]
fn abandoned_wait_does_not_ack_a_later_message() {
    let (ctx, addr) = start();

    // A watcher killed mid-wait (the Monitor expiring) closes its socket.
    let mut s = TcpStream::connect(addr).expect("connect hook listener");
    s.write_all(request("/hook/wait?harness=claude&timeout=30", RECIPIENT).as_bytes())
        .expect("write request");
    thread::sleep(Duration::from_millis(300));
    drop(s);
    thread::sleep(Duration::from_millis(300));

    send(&ctx, "WAIT-E2E-orphan-marker");
    thread::sleep(Duration::from_millis(1500));

    let body = http_post(addr, "/hook/prompt-submit", RECIPIENT);
    assert!(
        body.contains("WAIT-E2E-orphan-marker"),
        "a wait whose caller left must not consume the message; got: {body:?}"
    );
}

fn watching(ctx: &MykoServerContext) -> bool {
    let watchers: Vec<Arc<WakeWatcher>> = cmd_ctx(ctx)
        .exec_query(GetAllWakeWatchers {})
        .unwrap_or_default();
    watchers
        .iter()
        .any(|w| w.id.0.as_ref() == "recipient" && w.until > chrono::Utc::now().timestamp_millis())
}

fn eventually(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn a_held_wait_is_reported_until_its_connection_drops() {
    let (ctx, addr) = start();
    assert!(!watching(&ctx));
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .write_all(request("/hook/wait?timeout=30", RECIPIENT).as_bytes())
        .unwrap();
    assert!(eventually(|| watching(&ctx)), "a held wait is reported");
    drop(stream);
    assert!(eventually(|| !watching(&ctx)), "a dropped wait is not");
}

#[test]
fn a_wait_that_delivered_mail_is_no_longer_reported() {
    let (ctx, addr) = start();
    send(&ctx, "wake up");
    let response = http_post(addr, "/hook/wait?timeout=5", RECIPIENT);
    assert!(response.contains("wake up"));
    assert!(
        !watching(&ctx),
        "nothing is held once the mail is handed out"
    );
}

#[test]
fn an_old_waiter_dropping_does_not_hide_the_new_one() {
    let (ctx, addr) = start();
    let hold = || {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .write_all(request("/hook/wait?timeout=30", RECIPIENT).as_bytes())
            .unwrap();
        stream
    };
    let old = hold();
    assert!(eventually(|| watching(&ctx)));
    let _new = hold();
    thread::sleep(Duration::from_millis(100));
    drop(old);
    // Past the old waiter's removal and one of the new waiter's inbox checks.
    thread::sleep(Duration::from_millis(1200));
    assert!(watching(&ctx), "the new waiter is still reported");
}

#[test]
fn a_stopping_daemon_ends_held_waits_cleanly() {
    let (_ctx, addr, stop) = start_stoppable();
    let held = thread::spawn(move || {
        let started = Instant::now();
        let response = http_post_raw(addr, "/hook/wait?timeout=30", RECIPIENT);
        (response, started.elapsed())
    });
    thread::sleep(Duration::from_millis(300));
    stop.send(true).unwrap();
    let (response, took) = held.join().unwrap();
    assert!(
        took < Duration::from_secs(5),
        "the wait ended promptly, not at its timeout"
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{response:?}");
    assert!(response.contains("X-Marshal-Restarting: 1"), "{response:?}");
    assert!(
        response.ends_with("\r\n\r\n"),
        "with an empty body: {response:?}"
    );

    // A wait that starts while the daemon is stopping is answered at once.
    let started = Instant::now();
    let late = http_post_raw(addr, "/hook/wait?timeout=30", RECIPIENT);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(late.contains("X-Marshal-Restarting: 1"), "{late:?}");
}

#[test]
fn idle_wait_ends_empty_at_its_timeout() {
    let (_ctx, addr) = start();

    let started = Instant::now();
    let body = http_post(addr, "/hook/wait?harness=claude&timeout=1", RECIPIENT);
    assert_eq!(body, "", "an idle wait must end with no context");
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "wait ended early"
    );
}

fn recipient_last_activity(ctx: &MykoServerContext) -> Option<i64> {
    let sessions: Vec<Arc<Session>> = cmd_ctx(ctx)
        .exec_query(marshal_entities::GetAllSessions {})
        .unwrap_or_default();
    sessions
        .iter()
        .find(|s| s.id.0.as_ref() == "recipient")
        .expect("recipient registered")
        .last_activity_at
}

#[test]
fn an_idle_waiter_does_not_look_active() {
    let (ctx, addr) = start();
    let registered = recipient_last_activity(&ctx);
    assert!(registered.is_some(), "registering is activity");
    thread::sleep(Duration::from_millis(20));
    // Two waits back to back, as a waiter asks again each time one ends.
    for _ in 0..2 {
        http_post(addr, "/hook/wait?harness=claude&timeout=1", RECIPIENT);
    }
    assert_eq!(
        recipient_last_activity(&ctx),
        registered,
        "a wait must not move last_activity_at"
    );
}

#[test]
fn a_wait_that_registers_a_session_does_not_mark_it_active() {
    let (ctx, addr) = start();
    let newcomer = r#"{"session_id":"newcomer","cwd":"/work/repo"}"#;
    http_post(addr, "/hook/wait?harness=claude&timeout=1", newcomer);
    let sessions: Vec<Arc<Session>> = cmd_ctx(&ctx)
        .exec_query(marshal_entities::GetAllSessions {})
        .unwrap_or_default();
    let row = sessions
        .iter()
        .find(|s| s.id.0.as_ref() == "newcomer")
        .expect("a wait still registers a missing session");
    assert_eq!(row.last_activity_at, None);
}

fn send_queued(ctx: &MykoServerContext, to: &str, body: &str) {
    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Queue,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from(to)),
        body: body.into(),
        as_session: None,
    }
    .execute(cmd_ctx(ctx))
    .expect("send queued message");
}

/// A Claude session with its own id, started and so at its first prompt.
fn idle_session(addr: SocketAddr, sid: &str) -> String {
    let body = format!(r#"{{"session_id":"{sid}","cwd":"/work/repo"}}"#);
    http_post(addr, "/hook/session-start?harness=claude", &body);
    body
}

#[test]
fn queued_mail_waits_while_a_turn_is_in_progress() {
    let (ctx, addr) = start();
    let busy = idle_session(addr, "queued-busy");
    http_post(addr, "/hook/prompt-submit", &busy);

    send_queued(&ctx, "queued-busy", "QUEUED-BUSY-MARKER");
    let wait = http_post(addr, "/hook/wait?harness=claude&timeout=1", &busy);
    assert_eq!(
        wait, "",
        "queued mail must not interrupt a turn; got: {wait:?}"
    );

    let tool = http_post(addr, "/hook/prompt-submit?boundary=tool", &busy);
    assert!(
        !tool.contains("QUEUED-BUSY-MARKER"),
        "queued mail must not land mid-turn; got: {tool:?}"
    );
}

#[test]
fn queued_mail_wakes_a_held_wait_once_the_turn_ends() {
    let (ctx, addr) = start();
    let session = idle_session(addr, "queued-stop");
    http_post(addr, "/hook/prompt-submit", &session);
    send_queued(&ctx, "queued-stop", "QUEUED-STOP-MARKER");

    let waiting = session.clone();
    let waiter =
        thread::spawn(move || http_post(addr, "/hook/wait?harness=claude&timeout=10", &waiting));
    thread::sleep(Duration::from_millis(700));
    http_post(addr, "/hook/stop?harness=claude", &session);

    let body = waiter.join().expect("waiter thread");
    assert!(
        body.contains("QUEUED-STOP-MARKER"),
        "the held wait must deliver queued mail once the turn ends; got: {body:?}"
    );
}

#[test]
fn queued_mail_wakes_a_session_that_is_already_idle() {
    let (ctx, addr) = start();
    let session = idle_session(addr, "queued-idle");

    let waiting = session.clone();
    let waiter = thread::spawn(move || {
        let started = Instant::now();
        let body = http_post(addr, "/hook/wait?harness=claude&timeout=10", &waiting);
        (body, started.elapsed())
    });
    thread::sleep(Duration::from_millis(300));
    send_queued(&ctx, "queued-idle", "QUEUED-IDLE-MARKER");

    let (body, elapsed) = waiter.join().expect("waiter thread");
    assert!(body.contains("QUEUED-IDLE-MARKER"), "got: {body:?}");
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
}

#[test]
fn next_prompt_sessions_keep_queued_mail_for_the_operator() {
    let (ctx, addr) = start();
    let session = idle_session(addr, "queued-next-prompt");
    SetSessionQueuedWake {
        id: SessionId(Arc::from("queued-next-prompt")),
        queued_wake: Some(QueuedWake::NextPrompt),
    }
    .execute(cmd_ctx(&ctx))
    .expect("set queued_wake");

    send_queued(&ctx, "queued-next-prompt", "QUEUED-NEXT-PROMPT-MARKER");
    let wait = http_post(addr, "/hook/wait?harness=claude&timeout=1", &session);
    assert_eq!(wait, "", "next_prompt must not wake; got: {wait:?}");

    let prompt = http_post(addr, "/hook/prompt-submit", &session);
    assert!(
        prompt.contains("QUEUED-NEXT-PROMPT-MARKER"),
        "queued mail must reach the next prompt; got: {prompt:?}"
    );
}

#[test]
fn wait_skips_inbox_only_sessions_and_sessions_of_unknown_turn() {
    let (ctx, addr) = start();

    let inbox_only = r#"{"session_id":"inbox-only-waiter","cwd":"/work/repo"}"#;
    http_post(
        addr,
        "/hook/session-start?harness=claude&intake=inbox_only",
        inbox_only,
    );
    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from("inbox-only-waiter")),
        body: "WAIT-INBOX-ONLY-MARKER".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx))
    .expect("send to inbox_only");

    let wait_inbox_only = http_post(addr, "/hook/wait?harness=claude&timeout=1", inbox_only);
    assert_eq!(
        wait_inbox_only, "",
        "inbox_only session must never wake on /hook/wait; got: {wait_inbox_only:?}"
    );
    let notice = http_post(addr, "/hook/prompt-submit", inbox_only);
    assert!(
        notice.contains("unread=\"1\" mode=\"inbox_only\""),
        "inbox_only mail must remain unread for prompt notice; got: {notice:?}"
    );

    // An out-of-scope DM to an Auto session is queued. This session never
    // reported a turn boundary, so it counts as busy and is not woken.
    let auto_waiter = r#"{"session_id":"auto-waiter","cwd":"/work/other-project"}"#;
    http_post(addr, "/hook/session-register?harness=claude", auto_waiter);
    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from("auto-waiter")),
        body: "WAIT-AUTO-MARKER".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx))
    .expect("send out-of-scope DM to default auto session");

    let wait_auto = http_post(addr, "/hook/wait?harness=claude&timeout=1", auto_waiter);
    assert_eq!(
        wait_auto, "",
        "cold out-of-scope message to auto session must not wake /hook/wait; got: {wait_auto:?}"
    );
    let auto_prompt = http_post(addr, "/hook/prompt-submit", auto_waiter);
    assert!(
        auto_prompt.contains("WAIT-AUTO-MARKER"),
        "cold message must surface on prompt-submit for auto session; got: {auto_prompt:?}"
    );
}
