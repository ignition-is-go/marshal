//! Integration tests for the `SendMessage` server command (pull model).
//!
//! Spins up a real `CellServer` (no WS listener), pre-populates the
//! Session store, then invokes `SendMessage::execute` directly through a
//! synthetic `CommandContext`. Under the pull model the handler should:
//!   - resolve the sender from the WS `client_id` OR an explicit
//!     `as_session` (self-identify, for connectionless HTTP-MCP callers),
//!   - reject an unknown recipient and an unresolvable sender with a clear
//!     `CommandError` (these are the only hard failures),
//!   - **persist the `Message` regardless of whether the recipient is
//!     online** — delivery is decoupled from acceptance; an offline
//!     recipient pulls it on its next hook turn,
//!   - report `delivered_live` = whether a best-effort live push to a
//!     connected recipient landed (always `false` in these fixtures, which
//!     have no live `client_registry`).

use std::sync::Arc;

use hyphae::{Gettable, Materialize};
use marshal_entities::{
    DeliveryMode, GetAllSessions, HostInfo, JoinRoom, LAUNCHER_SESSION_KIND, LivePushStatus,
    Message, RegisterSession, SendLaunchTask, SendMessage, SendMessageResult, Session, SessionId,
    SessionIntake, SetSessionIntake, WakeStatus, WakeWatcher, WakeWatcherId,
};
use myko::{
    command::{CommandContext, CommandHandler},
    core::item::Eventable,
    entities::client::ClientId,
    request::RequestContext,
    server::{MykoServerContext, Persister},
    wire::{MEvent, MEventType},
};
use myko_server::{BlackholePersister, MykoServer};
use uuid::Uuid;

fn setup() -> MykoServerContext {
    marshal_entities::link();
    daemon::link();

    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    let ctx = server.ctx();
    let server: &'static MykoServer = Box::leak(Box::new(server));
    let _ = server;
    ctx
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
    }
}

fn set_session(ctx: &MykoServerContext, s: &Session) {
    let event = MEvent::from_item(s, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![event])
        .expect("apply Session SET");
}

/// Build a CommandContext as if the WS server had just dispatched a
/// command from the given client connection (`None` = no connection
/// identity, the HTTP-MCP / hook path).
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

fn message_count(ctx: &MykoServerContext) -> usize {
    ctx.registry
        .get(Message::ENTITY_NAME_STATIC)
        .map(|store| store.entries().materialize().get().len())
        .unwrap_or(0)
}

fn only_message(ctx: &MykoServerContext) -> Message {
    let store = ctx
        .registry
        .get(Message::ENTITY_NAME_STATIC)
        .expect("Message store exists");
    let entries = store.entries().materialize().get();
    assert_eq!(entries.len(), 1, "expected exactly one Message");
    myko::utils::downcast_item::<Message>(&entries.into_iter().next().unwrap().1)
        .expect("entry is a Message")
}

#[test]
fn launch_task_requires_the_exact_bound_thread_and_persists_only_once() {
    let ctx = setup();
    let launch_id = format!("launch-{}", Uuid::new_v4().simple());
    let mut launcher = session("launcher", Some("c-launcher"));
    launcher.kind = Some(LAUNCHER_SESSION_KIND.into());
    set_session(&ctx, &launcher);
    let mut recipient = session("thread-with-longer-id", None);
    recipient.agent_id = Some(launch_id.clone());
    set_session(&ctx, &recipient);
    let send = |id: &str, text: &str| {
        SendLaunchTask {
            launch_id: launch_id.clone(),
            to_session_id: SessionId(Arc::from(id)),
            body: text.into(),
        }
        .execute(cmd_ctx(&ctx, Some("c-launcher")))
    };

    assert!(send("thread-with-longer", "first").is_err());
    assert_eq!(message_count(&ctx), 0);

    let start = std::sync::Barrier::new(2);
    let (first, retry) = std::thread::scope(|scope| {
        let left = scope.spawn(|| {
            start.wait();
            send("thread-with-longer-id", "first").unwrap()
        });
        start.wait();
        (
            send("thread-with-longer-id", "first").unwrap(),
            left.join().unwrap(),
        )
    });
    assert_eq!(first.message_id, retry.message_id);
    assert_eq!(first.sent_at, retry.sent_at);
    assert!(send("thread-with-longer-id", "different task").is_err());
    assert_eq!(only_message(&ctx).to_session_id, Some(recipient.id));
}

#[test]
fn launch_task_rejects_an_unbound_thread_and_non_launcher_sender() {
    let ctx = setup();
    let launch_id = format!("launch-{}", Uuid::new_v4().simple());
    let mut launcher = session("launcher", Some("c-launcher"));
    launcher.kind = Some(LAUNCHER_SESSION_KIND.into());
    set_session(&ctx, &launcher);
    let ordinary = session("ordinary", Some("c-ordinary"));
    set_session(&ctx, &ordinary);
    let mut recipient = session("recipient", None);
    let id = recipient.id.clone();
    let send = |client| {
        SendLaunchTask {
            launch_id: launch_id.clone(),
            to_session_id: id.clone(),
            body: "first".into(),
        }
        .execute(cmd_ctx(&ctx, Some(client)))
    };
    set_session(&ctx, &recipient);
    assert!(send("c-launcher").is_err());
    recipient.agent_id = Some(launch_id.clone());
    set_session(&ctx, &recipient);
    assert!(send("c-ordinary").is_err());
    assert_eq!(message_count(&ctx), 0);
}

#[test]
fn offline_recipient_succeeds_and_persists_for_pull() {
    // Pull model: an offline recipient (no live client) is NOT an error.
    // The message persists so the recipient pulls it on its next hook turn.
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));
    set_session(&ctx, &session("recipient", None));

    let cmd = SendMessage {
        response_required: true,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "hi".into(),
        as_session: None,
    };
    let result = cmd
        .execute(cmd_ctx(&ctx, Some("c-sender")))
        .expect("offline recipient is success under the pull model");

    assert!(
        !result.delivered_live,
        "no live client → not delivered live"
    );
    assert_eq!(result.live_push, LivePushStatus::Unavailable);
    assert_eq!(result.wake, WakeStatus::Unobserved);
    assert_eq!(message_count(&ctx), 1, "message must persist for pull");
    assert_eq!(only_message(&ctx).body, "hi");
    assert!(only_message(&ctx).response_required);
    let read = marshal_entities::ReadMessages {
        as_session: Some(SessionId(Arc::from("recipient"))),
        ..serde_json::from_value(serde_json::json!({})).unwrap()
    }
    .execute(cmd_ctx(&ctx, None))
    .expect("read persisted requirement");
    assert!(read.messages[0].response_required);
    assert_eq!(read.messages[0].body, "hi");
}

/// A waiter holding `/hook/wait` for `id`, as the hook listener records it.
fn set_waiter(ctx: &MykoServerContext, id: &str) {
    let watcher = WakeWatcher {
        id: WakeWatcherId(Arc::from(id)),
        until: chrono::Utc::now().timestamp_millis() + 60_000,
    };
    let ev = MEvent::from_item(&watcher, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![ev])
        .expect("apply WakeWatcher SET");
}

fn send_to_recipient(ctx: &MykoServerContext) -> SendMessageResult {
    SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "hi".into(),
        as_session: None,
    }
    .execute(cmd_ctx(ctx, Some("c-sender")))
    .expect("send")
}

#[test]
fn a_connected_channels_off_recipient_without_a_waiter_has_no_wake_path() {
    // A Claude session's MCP shim without the channels flag is connected but
    // can't wake the session, and the roster says `wake: none`.
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));
    let mut recipient = session("recipient", Some("c-recipient"));
    recipient.channels_enabled = Some(false);
    set_session(&ctx, &recipient);

    let result = send_to_recipient(&ctx);
    assert_eq!(result.live_push, LivePushStatus::Unavailable);
    assert_eq!(result.wake, WakeStatus::Unobserved);
    assert_eq!(message_count(&ctx), 1);
}

#[test]
fn a_recipient_with_a_waiter_expects_a_wake() {
    // Connected without channels, or a pull row: either way a waiter holding
    // `/hook/wait` will hand it the message.
    for client in [Some("c-recipient"), None] {
        let ctx = setup();
        set_session(&ctx, &session("sender", Some("c-sender")));
        let mut recipient = session("recipient", client);
        recipient.channels_enabled = Some(false);
        set_session(&ctx, &recipient);
        set_waiter(&ctx, "recipient");

        let result = send_to_recipient(&ctx);
        assert_eq!(result.wake, WakeStatus::Expected, "client {client:?}");
    }
}

#[test]
fn stale_binding_succeeds_and_persists() {
    // A recipient whose `client_id` points at a connection that is no
    // longer live (post-bounce). The best-effort push finds no live client
    // and reports `delivered_live = false`, but the message still persists.
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));
    set_session(&ctx, &session("recipient", Some("c-stale")));

    let cmd = SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "hi".into(),
        as_session: None,
    };
    let result = cmd
        .execute(cmd_ctx(&ctx, Some("c-sender")))
        .expect("stale binding is not a hard failure under the pull model");

    assert!(!result.delivered_live);
    assert_eq!(result.live_push, LivePushStatus::Failed);
    assert_eq!(result.wake, WakeStatus::Unobserved);
    assert_eq!(message_count(&ctx), 1);
}

#[test]
fn self_identified_sender_via_as_session_succeeds() {
    // The HTTP-MCP path: no connection `client_id`; the caller names itself
    // via `as_session`. Sender resolves from that, message persists, and
    // it's attributed to the self-identified session.
    let ctx = setup();
    set_session(&ctx, &session("sender", None));
    set_session(&ctx, &session("recipient", None));

    let cmd = SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "from http".into(),
        as_session: Some(SessionId(Arc::from("sender"))),
    };
    let result = cmd
        .execute(cmd_ctx(&ctx, None))
        .expect("self-identified send succeeds");

    assert!(!result.delivered_live);
    assert_eq!(result.live_push, LivePushStatus::Unavailable);
    assert_eq!(result.wake, WakeStatus::Unobserved);
    let msg = only_message(&ctx);
    assert_eq!(msg.from_session_id, SessionId(Arc::from("sender")));
    assert_eq!(msg.body, "from http");
}

#[test]
fn legacy_result_deserializes_with_explicit_unknown_status() {
    let result: SendMessageResult = serde_json::from_value(serde_json::json!({
        "messageId": "legacy-message",
        "toSessionId": "recipient",
        "sentAt": 123,
        "deliveredLive": false
    }))
    .expect("new client must read an older daemon result");

    assert_eq!(result.live_push, LivePushStatus::Unknown);
    assert_eq!(result.wake, WakeStatus::Unobserved);
    assert!(!result.delivered_live);
    assert_eq!(result.effective_live_push(), LivePushStatus::Unknown);
    assert_eq!(result.effective_wake(), WakeStatus::Unobserved);

    let live_result: SendMessageResult = serde_json::from_value(serde_json::json!({
        "messageId": "legacy-live-message",
        "toSessionId": "recipient",
        "sentAt": 124,
        "deliveredLive": true
    }))
    .expect("new client must normalize an older live result");
    assert_eq!(live_result.effective_live_push(), LivePushStatus::Delivered);
    assert_eq!(live_result.effective_wake(), WakeStatus::NotNeeded);
}

#[test]
fn unknown_recipient_errors_and_does_not_persist() {
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));

    let cmd = SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("does-not-exist")),
        body: "?".into(),
        as_session: None,
    };
    let err = cmd
        .execute(cmd_ctx(&ctx, Some("c-sender")))
        .expect_err("missing recipient should error");

    assert!(
        err.message.contains("does-not-exist"),
        "error should name the missing session id, got: {}",
        err.message,
    );
    assert_eq!(message_count(&ctx), 0, "no Message should be persisted");
}

#[test]
fn nickname_resolves_server_side() {
    // Resolution moved into the command (was shim-only) so EVERY harness —
    // opencode plugin, raw HTTP-MCP, shim — can address by nickname. No
    // SessionNickname is assigned here, so `nickname_for` falls back to the
    // deterministic handle; address by that and it must route to the session.
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));
    set_session(&ctx, &session("recipient-xyz", None));

    let nick = marshal_entities::nickname("recipient-xyz");
    let cmd = SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from(nick.as_str())),
        body: "hi".into(),
        as_session: None,
    };
    let result = cmd
        .execute(cmd_ctx(&ctx, Some("c-sender")))
        .expect("a unique nickname resolves");

    assert_eq!(
        result.to_session_id,
        SessionId(Arc::from("recipient-xyz")),
        "nickname `{nick}` should resolve to its session id",
    );
    assert_eq!(message_count(&ctx), 1);
    // Agent-addressed (id/nickname/prefix) mail must NOT be marked
    // human-addressed — otherwise the recipient would be told to relay ordinary
    // peer chatter to a human.
    assert_eq!(
        only_message(&ctx).to_operator,
        None,
        "nickname-addressed mail is agent-to-agent, not human-addressed",
    );
}

#[test]
fn direct_message_ids_are_uuid_v7() {
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));
    set_session(&ctx, &session("recipient", None));

    let result = SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "hi".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("send succeeds");

    let id = Uuid::parse_str(result.message_id.0.as_ref()).expect("message id is a UUID");
    assert_eq!(id.get_version_num(), 7);
}

#[test]
fn operator_token_routes_to_the_humans_most_recently_active_agent() {
    // Human-via-agent routing: address the PERSON by their operator identity
    // and the daemon picks which of their agents currently has the floor —
    // the most-recently-active one.
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));

    let mut idle = session("max-idle", Some("c-idle"));
    idle.operator = Some("max@lucid.rocks".into());
    idle.last_activity_at = Some(1_000);
    let mut active = session("max-active", Some("c-active"));
    active.operator = Some("max@lucid.rocks".into());
    active.last_activity_at = Some(9_000);
    set_session(&ctx, &idle);
    set_session(&ctx, &active);

    let cmd = SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("max@lucid.rocks")),
        body: "your call on the redeploy".into(),
        as_session: None,
    };
    let result = cmd
        .execute(cmd_ctx(&ctx, Some("c-sender")))
        .expect("operator identity resolves to the human's agent");

    assert_eq!(
        result.to_session_id,
        SessionId(Arc::from("max-active")),
        "should route to the most-recently-active of the operator's sessions",
    );
    let msg = only_message(&ctx);
    assert_eq!(msg.to_session_id, Some(SessionId(Arc::from("max-active"))));
    // ...and it's marked human-addressed so the receiving agent surfaces it to
    // its operator rather than treating it as ordinary peer chatter.
    assert_eq!(
        msg.to_operator.as_deref(),
        Some("max@lucid.rocks"),
        "operator-tier routing must stamp `to_operator` (human-addressed)",
    );
}

#[test]
fn operator_routing_prefers_a_live_agent_and_accepts_the_op_prefix() {
    // A disconnected session active more recently vs a live one active less
    // recently — the LIVE agent wins (that's where a push can land now). Also
    // exercises the explicit `op:` disambiguation prefix.
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));

    let mut disconnected = session("max-disc", None); // client_id None ⇒ not live
    disconnected.operator = Some("max@lucid.rocks".into());
    disconnected.last_activity_at = Some(9_000);
    let mut live = session("max-live", Some("c-live"));
    live.operator = Some("max@lucid.rocks".into());
    live.last_activity_at = Some(5_000);
    set_session(&ctx, &disconnected);
    set_session(&ctx, &live);

    let cmd = SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("op:max@lucid.rocks")),
        body: "ping".into(),
        as_session: None,
    };
    let result = cmd
        .execute(cmd_ctx(&ctx, Some("c-sender")))
        .expect("op:-prefixed operator identity resolves");

    assert_eq!(
        result.to_session_id,
        SessionId(Arc::from("max-live")),
        "a live agent outranks a more-recently-active disconnected one",
    );
}

#[test]
fn caller_without_session_errors() {
    // Caller's client_id maps to no session and no `as_session` was given.
    let ctx = setup();
    set_session(&ctx, &session("recipient", Some("c-recipient")));

    let cmd = SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "?".into(),
        as_session: None,
    };
    let err = cmd
        .execute(cmd_ctx(&ctx, Some("c-orphan")))
        .expect_err("orphan caller should error");

    assert!(
        err.message.contains("c-orphan"),
        "error should name the unbound client id, got: {}",
        err.message,
    );
    assert_eq!(message_count(&ctx), 0);
}

#[test]
fn unidentified_caller_errors() {
    // No client_id AND no as_session → cannot resolve a sender at all.
    let ctx = setup();
    set_session(&ctx, &session("recipient", None));

    let cmd = SendMessage {
        response_required: false,
        delivery: marshal_entities::DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "?".into(),
        as_session: None,
    };
    let err = cmd
        .execute(cmd_ctx(&ctx, None))
        .expect_err("no identity should error");

    assert!(
        err.message.to_lowercase().contains("assession")
            || err.message.to_lowercase().contains("connected client"),
        "error should explain the missing identity, got: {}",
        err.message,
    );
    assert_eq!(message_count(&ctx), 0);
}

#[test]
fn unrelated_cross_project_cold_dm_to_scoped_session_is_rejected_without_persisting() {
    let ctx = setup();
    let mut sender = session("sender", Some("c-sender"));
    sender.cwd = "/work/alpha".into();
    let mut recipient = session("recipient", None);
    recipient.cwd = "/work/beta".into();
    recipient.host = Some(HostInfo {
        name: "node-1".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
    });
    let mut host_worker = session("worker-on-node-1", None);
    host_worker.cwd = "/work/gamma".into();
    host_worker.kind = Some("worker".into());
    host_worker.intake = Some(SessionIntake::Open);
    host_worker.host = recipient.host.clone();
    set_session(&ctx, &sender);
    set_session(&ctx, &recipient);
    set_session(&ctx, &host_worker);

    let err = SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "cold task".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect_err("cross-project cold DM to scoped session must be rejected");

    assert!(err.message.contains("scoped"), "{}", err.message);
    assert!(err.message.contains("beta"), "{}", err.message);
    assert!(
        err.message
            .contains(&marshal_entities::nickname("worker-on-node-1")),
        "{}",
        err.message
    );
    assert_eq!(message_count(&ctx), 0);
}

#[test]
fn shared_adhoc_room_and_recipient_initiated_contact_unlock_cross_project_replies() {
    let ctx = setup();
    let mut alpha = session("alpha", Some("c-alpha"));
    alpha.cwd = "/work/alpha".into();
    let mut beta = session("beta", Some("c-beta"));
    beta.cwd = "/work/beta".into();
    let mut gamma = session("gamma", Some("c-gamma"));
    gamma.cwd = "/work/gamma".into();
    set_session(&ctx, &alpha);
    set_session(&ctx, &beta);
    set_session(&ctx, &gamma);

    for client in ["c-alpha", "c-beta"] {
        JoinRoom {
            name: "cross-repo-sync".into(),
            description: None,
            as_session: None,
        }
        .execute(cmd_ctx(&ctx, Some(client)))
        .expect("join ad-hoc room");
    }
    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("beta")),
        body: "in shared ad-hoc room".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-alpha")))
    .expect("shared ad-hoc room unlocks DM");

    assert!(
        SendMessage {
            response_required: false,
            delivery: DeliveryMode::Interrupt,
            to_session_id: SessionId(Arc::from("gamma")),
            body: "cold".into(),
            as_session: None,
        }
        .execute(cmd_ctx(&ctx, Some("c-alpha")))
        .is_err()
    );
    SetSessionIntake {
        id: SessionId(Arc::from("alpha")),
        intake: Some(SessionIntake::Open),
    }
    .execute(cmd_ctx(&ctx, Some("c-alpha")))
    .expect("open alpha");
    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("alpha")),
        body: "hey alpha".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-gamma")))
    .expect("gamma reaches open alpha");
    SetSessionIntake {
        id: SessionId(Arc::from("alpha")),
        intake: Some(SessionIntake::Scoped),
    }
    .execute(cmd_ctx(&ctx, Some("c-alpha")))
    .expect("rescope alpha");

    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("gamma")),
        body: "reply to gamma".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-alpha")))
    .expect("reply to recipient-initiated DM succeeds");
    assert_eq!(message_count(&ctx), 3);
}

#[test]
fn same_project_different_operator_cold_dm_to_scoped_session_is_rejected_until_room_or_open() {
    let ctx = setup();
    let mut sender = session("sender", Some("c-sender"));
    sender.cwd = "/work/shared".into();
    sender.operator = Some("nick@lucid.rocks".into());

    let mut recipient = session("recipient", Some("c-recipient"));
    recipient.cwd = "/work/shared".into();
    recipient.operator = Some("max@lucid.rocks".into());

    set_session(&ctx, &sender);
    set_session(&ctx, &recipient);

    let err = SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "cross-operator attempt".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect_err("same-project different-operator cold DM must be rejected under scoped");

    assert!(err.message.contains("scoped"), "{}", err.message);
    assert_eq!(message_count(&ctx), 0);

    SetSessionIntake {
        id: SessionId(Arc::from("recipient")),
        intake: Some(SessionIntake::Open),
    }
    .execute(cmd_ctx(&ctx, Some("c-recipient")))
    .expect("open recipient");

    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "now open".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("recipient is open");

    SetSessionIntake {
        id: SessionId(Arc::from("recipient")),
        intake: Some(SessionIntake::Scoped),
    }
    .execute(cmd_ctx(&ctx, Some("c-recipient")))
    .expect("rescope recipient");

    for client in ["c-sender", "c-recipient"] {
        JoinRoom {
            name: "collab-room".into(),
            description: None,
            as_session: None,
        }
        .execute(cmd_ctx(&ctx, Some(client)))
        .expect("join adhoc room");
    }

    SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "unlocked via shared room".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("shared ad-hoc room unlocks DM across operators");
}

#[test]
fn queue_delivery_and_inbox_only_defer_live_push_and_wake() {
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));
    let mut recipient = session("recipient", Some("c-recipient"));
    set_session(&ctx, &recipient);
    set_waiter(&ctx, "recipient");

    let queued = SendMessage {
        response_required: false,
        delivery: DeliveryMode::Queue,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "non-urgent note".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("queued send succeeds");
    assert_eq!(queued.live_push, LivePushStatus::Deferred);
    assert_eq!(queued.wake, WakeStatus::NotNeeded);
    assert_eq!(queued.effective_wake(), WakeStatus::NotNeeded);
    assert!(!queued.delivered_live);
    assert!(queued.presentation.is_some());

    recipient.intake = Some(SessionIntake::InboxOnly);
    set_session(&ctx, &recipient);
    let downgraded = SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("recipient")),
        body: "for inbox-only peer".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("in-scope send to inbox_only succeeds");
    assert_eq!(downgraded.live_push, LivePushStatus::Deferred);
    assert_eq!(downgraded.wake, WakeStatus::NotNeeded);
    assert!(!downgraded.delivered_live);
    assert!(downgraded.presentation.is_some());

    let read = marshal_entities::ReadMessages {
        as_session: Some(SessionId(Arc::from("recipient"))),
        ..serde_json::from_value(serde_json::json!({})).unwrap()
    }
    .execute(cmd_ctx(&ctx, None))
    .expect("read queued messages");
    assert_eq!(read.messages.len(), 2);
    assert!(
        read.messages
            .iter()
            .all(|m| m.delivery == DeliveryMode::Queue),
        "both messages must be persisted with DeliveryMode::Queue: {:?}",
        read.messages
    );
}

#[test]
fn dnd_rejects_peer_dms_and_operator_routing_prefers_non_dnd_sessions() {
    let ctx = setup();
    set_session(&ctx, &session("sender", Some("c-sender")));

    let mut dnd_session = session("max-dnd", Some("c-dnd"));
    dnd_session.operator = Some("max@lucid.rocks".into());
    dnd_session.last_activity_at = Some(9_000);
    dnd_session.intake = Some(SessionIntake::Dnd);
    set_session(&ctx, &dnd_session);

    let err = SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("max-dnd")),
        body: "direct ping".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect_err("dnd session must reject peer DMs");
    assert!(err.message.contains("dnd"), "{}", err.message);
    assert_eq!(message_count(&ctx), 0);

    let mut available = session("max-available", None);
    available.operator = Some("max@lucid.rocks".into());
    available.last_activity_at = Some(1_000);
    set_session(&ctx, &available);

    let result = SendMessage {
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        to_session_id: SessionId(Arc::from("op:max@lucid.rocks")),
        body: "for max".into(),
        as_session: None,
    }
    .execute(cmd_ctx(&ctx, Some("c-sender")))
    .expect("operator routing should pick the non-dnd session");
    assert_eq!(result.to_session_id, SessionId(Arc::from("max-available")));
    assert_eq!(message_count(&ctx), 1);
}

#[test]
fn set_session_intake_updates_session_and_survives_reregistration() {
    let ctx = setup();
    set_session(&ctx, &session("agent-1", Some("c-agent")));

    SetSessionIntake {
        id: SessionId(Arc::from("agent-1")),
        intake: Some(SessionIntake::InboxOnly),
    }
    .execute(cmd_ctx(&ctx, Some("c-agent")))
    .expect("set intake");

    let mut reconnect = session("agent-1", None);
    reconnect.intake = None;
    RegisterSession { session: reconnect }
        .execute(cmd_ctx(&ctx, Some("c-agent-2")))
        .expect("re-register session");

    let sessions: Vec<Arc<Session>> = cmd_ctx(&ctx, None)
        .exec_query(GetAllSessions {})
        .expect("query sessions");
    let row = sessions
        .iter()
        .find(|s| s.id.0.as_ref() == "agent-1")
        .expect("session row");
    assert_eq!(row.intake, Some(SessionIntake::InboxOnly));
    assert_eq!(row.effective_intake(), SessionIntake::InboxOnly);
}
