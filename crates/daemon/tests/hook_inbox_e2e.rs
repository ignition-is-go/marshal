//! End-to-end test of the `/hook/*` HTTP listener — registration plus the
//! flag-independent inbox-delivery path. Eager registration MUST create the
//! session without consuming context, and a stored message MUST subsequently
//! surface in the `<marshal_inbox>` block returned by
//! `POST /hook/prompt-submit`.
//!
//! This guards the daemon side of the path whose *deploy* misconfiguration
//! (hook listener on the wrong port / bound to loopback) silently broke
//! message receipt. The command-layer tests cover persistence; this one
//! drives the actual HTTP listener so a regression in `http_listener` /
//! `hooks::dispatch` / `surface_unread` fails CI.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use marshal_entities::{
    DeliveryMode, GetAllMessageReads, GetAllMessages, GetAllSessions, Message, MessageRead,
    SendMessage, Session, SessionId, SessionIntake,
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

fn pick_free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("pick free port");
    let p = l.local_addr().unwrap().port();
    drop(l);
    p
}

fn session(id: &str, client_id: Option<&str>) -> Session {
    Session {
        id: SessionId(Arc::from(id)),
        managed_presence: false,
        client_id: client_id.map(|c| ClientId(Arc::from(c))),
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

fn set_session(ctx: &MykoServerContext, s: &Session) {
    let event = MEvent::from_item(s, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![event])
        .expect("apply Session SET");
}

fn cmd_ctx(ctx: &MykoServerContext, caller_client_id: Option<&str>) -> CommandContext {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        caller_client_id.map(Arc::<str>::from),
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

/// Raw HTTP/1.1 POST (the listener replies `Connection: close`); returns the
/// response body.
fn http_post(addr: SocketAddr, target: &str, body: &str) -> String {
    let response = raw_http_post(addr, target, body);
    response.split_once("\r\n\r\n").unwrap().1.to_owned()
}

fn raw_http_post(addr: SocketAddr, target: &str, body: &str) -> String {
    let mut s = TcpStream::connect(addr).expect("connect hook listener");
    let req = format!(
        "POST {target} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).expect("write request");
    let mut resp = String::new();
    s.read_to_string(&mut resp).expect("read response");
    resp
}

fn wait_listening(addr: SocketAddr) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if TcpStream::connect(addr).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("hook listener never came up on {addr}");
}

#[test]
fn stored_message_surfaces_via_prompt_submit_hook() {
    marshal_entities::link();
    daemon::link();

    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    let ctx = server.ctx();
    let server: &'static MykoServer = Box::leak(Box::new(server));
    let _ = server;

    // Seed the sender; the recipient is created through the real eager
    // registration route below.
    set_session(&ctx, &session("sender", Some("c-sender")));

    // bring up the real /hook/* HTTP listener on a free port, sharing ctx.
    let port = pick_free_port();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let listener_ctx = ctx.clone();
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async move {
            let _ = daemon::http_listener::run(addr, Arc::new(listener_ctx)).await;
        });
    });
    wait_listening(addr);

    // App-server lifecycle discovery creates the hook-owned session before
    // any user prompt. Registration has no model turn to receive context, so
    // its response identifies the reserved session without surfacing inbox.
    let registration = http_post(
        addr,
        "/hook/session-register?host=test-host&operator=test-op&harness=codex",
        r#"{"session_id":"recipient","cwd":"/work/repo"}"#,
    );
    let registration: serde_json::Value =
        serde_json::from_str(&registration).expect("registration identity JSON");
    assert_eq!(registration["session_id"], "recipient");
    assert!(
        registration["nickname"]
            .as_str()
            .is_some_and(|n| !n.is_empty())
    );

    // Reproduce a still-running Codex TUI whose hook-owned row was removed by
    // an older daemon's idle-session backstop. Its next prompt must recreate
    // the same canonical row in place, without restarting the TUI or changing
    // its session id.
    let deleted = MEvent::from_item(
        &session("recipient", None),
        MEventType::DEL,
        &Uuid::new_v4().to_string(),
    );
    ctx.apply_event_batch(vec![deleted])
        .expect("delete recipient session");
    let repaired = http_post(
        addr,
        "/hook/prompt-submit?host=test-host&operator=test-op&harness=codex",
        r#"{"session_id":"recipient","cwd":"/work/repo"}"#,
    );
    assert!(
        repaired.contains("id=\"recipient\""),
        "repair refreshes thread identity"
    );
    assert!(!repaired.contains("<marshal_inbox"));
    let sessions: Vec<Arc<Session>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllSessions {})
        .expect("query repaired sessions");
    let recipient = sessions
        .iter()
        .find(|session| session.id.0.as_ref() == "recipient")
        .expect("prompt-submit must recreate a missing session row");
    assert_eq!(recipient.cwd, "/work/repo");
    assert_eq!(recipient.operator.as_deref(), Some("test-op"));
    assert_eq!(
        recipient.host.as_ref().map(|host| host.name.as_str()),
        Some("test-host")
    );

    // The successful send proves the registration route created a routable
    // Session row. Register it again after the message is stored to prove a
    // refresh cannot surface or acknowledge that unread message.
    SendMessage {
        response_required: true,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "HOOK-E2E-PROBE-marker".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("send persists to eagerly registered recipient");
    let refresh = http_post(
        addr,
        "/hook/session-register?host=test-host&operator=test-op&harness=codex",
        r#"{"session_id":"recipient","cwd":"/work/repo"}"#,
    );
    let refresh: serde_json::Value = serde_json::from_str(&refresh).expect("refresh identity JSON");
    assert_eq!(
        refresh, registration,
        "registration must keep its reserved identity"
    );

    // the recipient's prompt-submit hook must surface the stored message.
    let body = http_post(addr, "/hook/prompt-submit", r#"{"session_id":"recipient"}"#);
    assert!(
        body.contains("HOOK-E2E-PROBE-marker"),
        "message did not surface via /hook/prompt-submit; got: {body:?}"
    );
    assert!(
        body.contains("<marshal_inbox"),
        "expected a <marshal_inbox> block; got: {body:?}"
    );

    assert!(
        body.contains("response_required=true"),
        "missing envelope metadata: {body}"
    );

    // At-least-once contract: the listener acks the surfaced message only
    // AFTER successfully writing the response (not inside dispatch). Since the
    // first POST above completed its write, the message is now read — a second
    // prompt-submit must NOT re-surface it. (A dropped write would skip the
    // ack and this would still contain the marker — that's the at-least-once
    // guarantee, verified here by its positive consequence.)
    let body2 = http_post(addr, "/hook/prompt-submit", r#"{"session_id":"recipient"}"#);
    assert!(
        !body2.contains("HOOK-E2E-PROBE-marker"),
        "message re-surfaced after a successful hook write — the post-write ack didn't run; got: {body2:?}"
    );

    let stored: Vec<Arc<Message>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessages {})
        .expect("query acknowledged message");
    let acknowledged = stored
        .iter()
        .find(|message| message.body == "HOOK-E2E-PROBE-marker")
        .expect("acknowledged Message must remain stored")
        .clone();
    let reads: Vec<Arc<MessageRead>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessageReads {})
        .expect("query message reads");
    assert!(
        reads.iter().any(|read| {
            read.message_id == acknowledged.id
                && read.session_id == SessionId(Arc::from("recipient"))
        }),
        "successful hook write must persist its recipient read receipt"
    );

    SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "HOOK-E2E-QUEUED-marker".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("send persists unread message before session end");

    // Codex resumes a thread under the same session id after the terminal has
    // emitted SessionEnd. Messages and read receipts outlive that ephemeral
    // presence row, so ending the session must neither lose unread inbox nor
    // turn acknowledged history back into unread inbox.
    let ended = http_post(addr, "/hook/session-end", r#"{"session_id":"recipient"}"#);
    assert_eq!(ended, "");
    let after_end: Vec<Arc<Message>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessages {})
        .expect("query messages after session end");
    assert!(
        after_end
            .iter()
            .any(|message| message.id == acknowledged.id),
        "session end must retain acknowledged direct messages"
    );
    assert!(
        after_end
            .iter()
            .any(|message| message.body == "HOOK-E2E-QUEUED-marker"),
        "session end must retain unread direct messages"
    );
    let reads_after_end: Vec<Arc<MessageRead>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessageReads {})
        .expect("query message reads after session end");
    assert!(
        reads_after_end
            .iter()
            .any(|read| read.message_id == acknowledged.id),
        "session end must retain read receipts for durable messages"
    );
    let resumed = http_post(
        addr,
        "/hook/session-register?host=test-host&operator=test-op&harness=codex",
        r#"{"session_id":"recipient","cwd":"/work/repo"}"#,
    );
    let resumed: serde_json::Value =
        serde_json::from_str(&resumed).expect("resumed registration identity JSON");
    assert_eq!(resumed["session_id"], "recipient");
    let after_resume = http_post(
        addr,
        "/hook/prompt-submit",
        r#"{"session_id":"recipient","cwd":"/work/repo"}"#,
    );
    assert!(
        !after_resume.contains("HOOK-E2E-PROBE-marker"),
        "acknowledged message replayed after same-id session resume; got: {after_resume:?}"
    );
    assert!(
        after_resume.contains("HOOK-E2E-QUEUED-marker"),
        "unread message queued before session end did not surface after resume; got: {after_resume:?}"
    );

    SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "HOOK-E2E-NEW-marker".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("send persists new message after resume");
    let recipient = r#"{"session_id":"recipient"}"#;
    let recipient_row = || {
        let sessions: Vec<Arc<Session>> = cmd_ctx(&ctx, Some("c-sender"))
            .exec_query(GetAllSessions {})
            .unwrap();
        let session = sessions
            .iter()
            .find(|session| session.id.0.as_ref() == "recipient")
            .unwrap();
        serde_json::to_value(session.as_ref()).unwrap()
    };
    let before_claim = recipient_row();
    assert!(raw_http_post(addr, "/hook/inbox", recipient).starts_with("HTTP/1.1 404"));
    let delivery = raw_http_post(addr, "/hook/inbox?ack=client", recipient);
    let (headers, inbox) = delivery.split_once("\r\n\r\n").unwrap();
    assert!(inbox.contains("HOOK-E2E-NEW-marker"));
    let ids: Vec<String> = serde_json::from_str(
        headers
            .lines()
            .find_map(|line| line.strip_prefix("X-Marshal-Ack-V1: "))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(recipient_row(), before_claim);
    let reads: Vec<Arc<MessageRead>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessageReads {})
        .unwrap();
    assert!(
        reads
            .iter()
            .all(|read| read.message_id.0.as_ref() != ids[0])
    );
    assert!(!http_post(addr, "/hook/prompt-submit", recipient).contains("HOOK-E2E-NEW-marker"));
    let ack = serde_json::json!({"session_id":"recipient","message_ids":ids}).to_string();
    assert!(raw_http_post(addr, "/hook/ack", &ack).starts_with("HTTP/1.1 200"));
    let reads: Vec<Arc<MessageRead>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessageReads {})
        .unwrap();
    assert!(
        reads.iter().any(|read| read.message_id.0.as_ref() == ids[0]
            && read.session_id.0.as_ref() == "recipient")
    );

    let deleted = MEvent::from_item(
        acknowledged.as_ref(),
        MEventType::DEL,
        &Uuid::new_v4().to_string(),
    );
    ctx.apply_event_batch(vec![deleted])
        .expect("delete acknowledged Message");
    let reads: Vec<Arc<MessageRead>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessageReads {})
        .expect("query message reads after Message deletion");
    assert!(
        reads.iter().all(|read| read.message_id != acknowledged.id),
        "deleting a Message must cascade-delete its read receipts"
    );

    // Automatic delivery carries a bounded, UTF-8-safe preview. The complete
    // durable Message remains queryable even after the preview is acknowledged.
    let long_body = format!("LONG-{}-TAIL", "é".repeat(3_000));
    SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from("recipient")),
        body: long_body.clone(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("send persists long message");
    let stored: Vec<Arc<Message>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessages {})
        .expect("query durable messages");
    assert!(
        stored.iter().any(|message| message.body == long_body),
        "durable Message must retain the complete body"
    );

    let bounded = http_post(addr, "/hook/prompt-submit", r#"{"session_id":"recipient"}"#);
    assert!(bounded.contains("LONG-"));
    assert!(!bounded.contains("-TAIL"), "hook leaked the complete body");
    assert!(
        bounded.contains("[truncated; full message")
            && bounded.contains("marshal://messages?inbox=true&since="),
        "hook did not identify the bounded preview: {bounded:?}"
    );
    assert!(
        bounded.chars().count() < 3_000,
        "automatic inbox context exceeded its per-message bound"
    );
    let after_bounded = http_post(addr, "/hook/prompt-submit", r#"{"session_id":"recipient"}"#);
    assert!(
        !after_bounded.contains("LONG-"),
        "bounded preview re-surfaced after successful hook write"
    );

    // a wrong /hook path must 404 (the misroute that caused the outage).
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(
        b"POST /hook/does-not-exist HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    assert!(
        raw.starts_with("HTTP/1.1 404"),
        "unknown hook path must 404; got: {raw:?}"
    );
}

#[test]
fn registration_preserves_metadata_across_hook_and_shim_writers() {
    marshal_entities::link();
    daemon::link();
    let server = MykoServer::builder()
        .with_default_persister(Arc::new(BlackholePersister))
        .build();
    let ctx = Arc::new(server.ctx());
    let hook = |agent: Option<&str>| {
        let mut body = serde_json::json!({"session_id":"metadata", "cwd":"/repo"});
        if let Some(agent) = agent {
            body["agent_id"] = agent.into();
        }
        daemon::hooks::dispatch(
            "/hook/session-register",
            "harness=codex",
            body.to_string().as_bytes(),
            &ctx,
        )
        .unwrap();
    };
    let register = || {
        marshal_entities::RegisterSession {
            session: session("metadata", Some("spoofed")),
        }
        .execute(cmd_ctx(&ctx, Some("transport")))
        .unwrap();
    };
    let row = || {
        cmd_ctx(&ctx, None)
            .exec_query(GetAllSessions {})
            .unwrap()
            .into_iter()
            .find(|s| s.id.0.as_ref() == "metadata")
            .unwrap()
    };

    hook(Some("  agent/\"x\nopaque  "));
    register();
    assert_eq!(row().agent_id.as_deref(), Some("agent/\"x\nopaque"));
    assert_eq!(row().client_id.as_ref().unwrap().0.as_ref(), "transport");
    hook(None);
    hook(Some(" \t "));
    assert_eq!(row().agent_id.as_deref(), Some("agent/\"x\nopaque"));
    hook(Some("replacement"));
    assert_eq!(row().agent_id.as_deref(), Some("replacement"));
    assert_eq!(row().client_id.as_ref().unwrap().0.as_ref(), "transport");

    thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..100 {
                register();
            }
        });
        scope.spawn(|| {
            for _ in 0..100 {
                hook(Some("concurrent"));
            }
        });
    });
    assert_eq!(row().agent_id.as_deref(), Some("concurrent"));
    assert_eq!(row().client_id.as_ref().unwrap().0.as_ref(), "transport");

    daemon::hooks::dispatch(
        "/hook/session-end",
        "",
        br#"{"session_id":"metadata"}"#,
        &ctx,
    )
    .unwrap();
    register();
    assert_eq!(row().agent_id, None);
    hook(Some("recreated"));
    assert_eq!(row().agent_id.as_deref(), Some("recreated"));
}

#[test]
fn tool_boundary_skips_queued_mail_while_prompt_boundary_surfaces_it_and_inbox_only_emits_compact_notice()
 {
    marshal_entities::link();
    daemon::link();

    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    let ctx = server.ctx();
    let server: &'static MykoServer = Box::leak(Box::new(server));
    let _ = server;

    set_session(&ctx, &session("sender", Some("c-sender")));

    let port = pick_free_port();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let listener_ctx = ctx.clone();
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async move {
            let _ = daemon::http_listener::run(addr, Arc::new(listener_ctx)).await;
        });
    });
    wait_listening(addr);

    http_post(
        addr,
        "/hook/session-register?host=test-host&operator=test-op",
        r#"{"session_id":"scoped-peer","cwd":"/work/repo"}"#,
    );
    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Queue,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from("scoped-peer")),
        body: "QUEUED-ONLY-ON-PROMPT".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("send queued message");

    assert_eq!(
        http_post(
            addr,
            "/hook/prompt-submit?boundary=tool",
            r#"{"session_id":"scoped-peer"}"#,
        ),
        ""
    );
    assert_eq!(
        http_post(
            addr,
            "/hook/inbox?ack=client",
            r#"{"session_id":"scoped-peer"}"#,
        ),
        ""
    );

    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from("scoped-peer")),
        body: "URGENT-INTERRUPT-NOTE".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("send interrupt message");

    let tool_out = http_post(
        addr,
        "/hook/prompt-submit?boundary=tool",
        r#"{"session_id":"scoped-peer"}"#,
    );
    assert!(tool_out.contains("URGENT-INTERRUPT-NOTE"), "{tool_out:?}");
    assert!(!tool_out.contains("QUEUED-ONLY-ON-PROMPT"), "{tool_out:?}");

    let prompt_out = http_post(
        addr,
        "/hook/prompt-submit?boundary=prompt",
        r#"{"session_id":"scoped-peer"}"#,
    );
    assert!(
        prompt_out.contains("QUEUED-ONLY-ON-PROMPT"),
        "{prompt_out:?}"
    );
    assert!(
        !prompt_out.contains("URGENT-INTERRUPT-NOTE"),
        "{prompt_out:?}"
    );
    assert_eq!(
        http_post(
            addr,
            "/hook/prompt-submit?boundary=prompt",
            r#"{"session_id":"scoped-peer"}"#,
        ),
        ""
    );

    http_post(
        addr,
        "/hook/session-register?host=test-host&intake=inbox_only",
        r#"{"session_id":"inbox-only-peer","cwd":"/work/repo"}"#,
    );
    assert_eq!(
        http_post(
            addr,
            "/hook/prompt-submit?boundary=prompt",
            r#"{"session_id":"inbox-only-peer"}"#,
        ),
        ""
    );
    let sessions: Vec<Arc<Session>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllSessions {})
        .expect("query sessions");
    let row = sessions
        .iter()
        .find(|s| s.id.0.as_ref() == "inbox-only-peer")
        .expect("inbox-only session");
    assert_eq!(row.intake, Some(SessionIntake::InboxOnly));

    for body in ["SECRET-BODY-ONE", "SECRET-BODY-TWO"] {
        SendMessage {
            response_required: false,
            delivery: DeliveryMode::Interrupt,
            thread_id: None,
            reply_to: None,
            to_session_id: SessionId(Arc::from("inbox-only-peer")),
            body: body.into(),
            as_session: None,
        }
        .execute(cmd_ctx(&ctx, Some("c-sender")))
        .expect("send to inbox_only");
    }

    assert_eq!(
        http_post(
            addr,
            "/hook/prompt-submit?boundary=tool",
            r#"{"session_id":"inbox-only-peer"}"#,
        ),
        ""
    );
    assert_eq!(
        http_post(
            addr,
            "/hook/inbox?ack=client",
            r#"{"session_id":"inbox-only-peer"}"#,
        ),
        ""
    );

    let expected_notice = "<marshal_inbox unread=\"2\" mode=\"inbox_only\">Queued mail waiting; read with marshal://messages?inbox=true&amp;unread=true</marshal_inbox>\n";
    let first_notice = http_post(
        addr,
        "/hook/prompt-submit?boundary=prompt",
        r#"{"session_id":"inbox-only-peer"}"#,
    );
    assert_eq!(first_notice, expected_notice);
    assert!(!first_notice.contains("SECRET-BODY-ONE"));

    let second_notice = http_post(
        addr,
        "/hook/prompt-submit?boundary=prompt",
        r#"{"session_id":"inbox-only-peer"}"#,
    );
    assert_eq!(second_notice, expected_notice);

    let reads: Vec<Arc<MessageRead>> = cmd_ctx(&ctx, Some("c-sender"))
        .exec_query(GetAllMessageReads {})
        .expect("query reads");
    assert!(
        reads
            .iter()
            .all(|r| r.session_id.0.as_ref() != "inbox-only-peer"),
        "inbox_only prompt notice must not ack messages"
    );

    // Default Auto intake with out-of-scope sender defers to Queue:
    // does NOT surface on tool boundary, DOES surface on prompt boundary.
    http_post(
        addr,
        "/hook/session-register?host=test-host&operator=bob",
        r#"{"session_id":"auto-default-peer","cwd":"/work/other-project"}"#,
    );
    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        to_session_id: SessionId(Arc::from("auto-default-peer")),
        body: "AUTO-DEFERRED-MARKER".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("send out-of-scope DM to default auto session");

    // Boundary=tool skips DeliveryMode::Queue messages
    assert_eq!(
        http_post(
            addr,
            "/hook/prompt-submit?boundary=tool",
            r#"{"session_id":"auto-default-peer"}"#,
        ),
        ""
    );
    // /hook/inbox defaults to boundary=wake, which also skips DeliveryMode::Queue messages
    assert_eq!(
        http_post(
            addr,
            "/hook/inbox?ack=client",
            r#"{"session_id":"auto-default-peer"}"#,
        ),
        ""
    );
    // Boundary=prompt surfaces the queued message
    let auto_prompt = http_post(
        addr,
        "/hook/prompt-submit?boundary=prompt",
        r#"{"session_id":"auto-default-peer"}"#,
    );
    assert!(
        auto_prompt.contains("AUTO-DEFERRED-MARKER"),
        "{auto_prompt:?}"
    );
}
