use std::sync::Arc;

use marshal_entities::{
    AddRoomMember, AutoSource, DeliveryMode, JoinRoom, RemoveRoomMember, Room, RoomId, RoomKind,
    SendMessage, Session, SessionId, SessionIntake,
};
use myko::{
    command::{CommandContext, CommandHandler},
    request::RequestContext,
    server::{MykoServerContext, Persister},
};
use myko_auth::{AuthSession, AuthenticatedIdentity, Principal, PrincipalKind};
use myko_server::{BlackholePersister, MykoServer};
use uuid::Uuid;

fn setup() -> MykoServerContext {
    marshal_entities::link();
    daemon::link();

    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    server.ctx()
}

fn set_session(ctx: &MykoServerContext, s: &Session) {
    marshal_entities::update_registered_session(
        &CommandContext::new(
            Arc::from("RegisterSession"),
            Arc::new(RequestContext::internal(
                Arc::from(Uuid::new_v4().to_string().as_str()),
                ctx.host_id,
                "test",
            )),
            Arc::new(ctx.clone()),
        ),
        &s.id,
        |_| s.clone(),
    )
    .expect("set session");
}

fn session(id: &str, client_id: Option<&str>) -> Session {
    let mut s =
        marshal_entities::new_hook_session(SessionId(Arc::from(id)), "/work/default".into(), 1_000);
    s.client_id = client_id.map(|c| myko::entities::client::ClientId(Arc::from(c)));
    s
}

struct AllowAllAuthorizer;
impl myko_auth::Authorizer for AllowAllAuthorizer {
    fn authorize(
        &self,
        _identity: &AuthenticatedIdentity,
        _request: myko_auth::AuthorizationRequest<'_>,
    ) -> Result<(), myko_auth::AuthError> {
        Ok(())
    }
}

fn operator_cmd_ctx(ctx: &MykoServerContext, command_name: &str) -> CommandContext {
    let mut req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        None,
        vec![Arc::<str>::from("test")],
        Uuid::new_v4(),
        chrono::Utc::now().to_rfc3339(),
    );
    let identity = AuthenticatedIdentity {
        user_id: Some("operator-user-123".into()),
        principal: Principal {
            issuer: "https://issuer.example".into(),
            subject: "operator".into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: vec!["mcp:full".into()],
        delegation: Vec::new(),
        claims: serde_json::Value::Null,
        expires_at: std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
    };
    req.auth = Some(AuthSession::new(identity, Arc::new(AllowAllAuthorizer)));
    CommandContext::new(
        Arc::from(command_name),
        Arc::new(req),
        Arc::new(ctx.clone()),
    )
}

fn unauthenticated_cmd_ctx(ctx: &MykoServerContext, command_name: &str) -> CommandContext {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        None,
        vec![Arc::<str>::from("test")],
        Uuid::new_v4(),
        chrono::Utc::now().to_rfc3339(),
    );
    CommandContext::new(
        Arc::from(command_name),
        Arc::new(req),
        Arc::new(ctx.clone()),
    )
}

fn agent_cmd_ctx(ctx: &MykoServerContext, client_id: &str) -> CommandContext {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        Some(Arc::from(client_id)),
        vec![Arc::<str>::from("test")],
        Uuid::new_v4(),
        chrono::Utc::now().to_rfc3339(),
    );
    CommandContext::new(
        Arc::from("SendMessage"),
        Arc::new(req),
        Arc::new(ctx.clone()),
    )
}

#[test]
fn unauthenticated_room_member_calls_fail_with_verified_user_required() {
    let ctx = setup();
    let unauth = unauthenticated_cmd_ctx(&ctx, "AddRoomMember");
    let cmd = AddRoomMember {
        room: "frontend".into(),
        session_id: SessionId(Arc::from("s1")),
    };
    let err = cmd.execute(unauth).unwrap_err();
    assert_eq!(err.message, "Verified user required");

    let unauth_del = unauthenticated_cmd_ctx(&ctx, "RemoveRoomMember");
    let del_cmd = RemoveRoomMember {
        room: "frontend".into(),
        session_id: SessionId(Arc::from("s1")),
    };
    let err = del_cmd.execute(unauth_del).unwrap_err();
    assert_eq!(err.message, "Verified user required");
}

#[test]
fn operator_can_add_and_remove_members_unlocking_and_relocking_scoped_dms() {
    let ctx = setup();

    // Alice on project A
    let mut alice = session("alice", Some("c-alice"));
    alice.cwd = "/work/project-a".into();
    alice.project = Some("project-a".into());
    alice.operator = Some("op-alice".into());
    set_session(&ctx, &alice);

    // Bob on project B (scoped intake by default)
    let mut bob = session("bob", Some("c-bob"));
    bob.cwd = "/work/project-b".into();
    bob.project = Some("project-b".into());
    bob.operator = Some("op-bob".into());
    bob.intake = Some(SessionIntake::Scoped);
    set_session(&ctx, &bob);

    // Alice joins ad-hoc room "Designers"
    let join_cmd = JoinRoom {
        name: "Designers".into(),
        description: None,
        as_session: Some(alice.id.clone()),
    };
    let join_res = join_cmd
        .execute(agent_cmd_ctx(&ctx, "c-alice"))
        .expect("alice joins room");
    assert_eq!(join_res.room_id.0.as_ref(), "designers");

    // Before bob is in the room, cold DM from Alice across projects is rejected
    let send_cmd = SendMessage {
        to_session_id: bob.id.clone(),
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        body: "cold ping".into(),
        as_session: Some(alice.id.clone()),
    };
    let err = send_cmd
        .clone()
        .execute(agent_cmd_ctx(&ctx, "c-alice"))
        .unwrap_err();
    assert!(
        err.message.contains("only accepts in-scope messages"),
        "{err:?}"
    );

    // Verified operator adds Bob to designers room
    let add_cmd = AddRoomMember {
        room: "designers".into(),
        session_id: bob.id.clone(),
    };
    let add_res = add_cmd
        .execute(operator_cmd_ctx(&ctx, "AddRoomMember"))
        .expect("add bob to room");
    assert!(add_res.added, "first add should report added: true");
    assert_eq!(add_res.room_id.0.as_ref(), "designers");

    // Idempotent add returns added: false
    let add_again = AddRoomMember {
        room: "designers".into(),
        session_id: bob.id.clone(),
    };
    let add_again_res = add_again
        .execute(operator_cmd_ctx(&ctx, "AddRoomMember"))
        .expect("idempotent add");
    assert!(
        !add_again_res.added,
        "second add should report added: false"
    );

    // Now Alice sending to Bob succeeds because they share ad-hoc room designers
    let send_ok = send_cmd
        .clone()
        .execute(agent_cmd_ctx(&ctx, "c-alice"))
        .expect("send succeeds after operator room add");
    assert_eq!(send_ok.to_session_id, bob.id);

    // Now create Charlie on project C to test re-locking after removal
    let mut charlie = session("charlie", Some("c-charlie"));
    charlie.cwd = "/work/project-c".into();
    charlie.project = Some("project-c".into());
    charlie.operator = Some("op-charlie".into());
    charlie.intake = Some(SessionIntake::Scoped);
    set_session(&ctx, &charlie);

    // Operator adds Charlie to designers
    AddRoomMember {
        room: "designers".into(),
        session_id: charlie.id.clone(),
    }
    .execute(operator_cmd_ctx(&ctx, "AddRoomMember"))
    .expect("add charlie");

    // Operator removes Charlie from designers
    let rem_res = RemoveRoomMember {
        room: "designers".into(),
        session_id: charlie.id.clone(),
    }
    .execute(operator_cmd_ctx(&ctx, "RemoveRoomMember"))
    .expect("remove charlie");
    assert!(rem_res.removed, "first remove should report removed: true");

    // Idempotent remove returns removed: false
    let rem_again = RemoveRoomMember {
        room: "designers".into(),
        session_id: charlie.id.clone(),
    }
    .execute(operator_cmd_ctx(&ctx, "RemoveRoomMember"))
    .expect("idempotent remove");
    assert!(
        !rem_again.removed,
        "second remove should report removed: false"
    );

    // Alice trying to message Charlie is rejected because Charlie is no longer in designers
    let send_charlie = SendMessage {
        to_session_id: charlie.id.clone(),
        response_required: false,
        delivery: DeliveryMode::Interrupt,
        thread_id: None,
        reply_to: None,
        body: "ping charlie".into(),
        as_session: Some(alice.id.clone()),
    };
    let err_charlie = send_charlie
        .execute(agent_cmd_ctx(&ctx, "c-alice"))
        .unwrap_err();
    assert!(
        err_charlie
            .message
            .contains("only accepts in-scope messages"),
        "{err_charlie:?}"
    );
}

#[test]
fn auto_rooms_and_unknown_sessions_rejected() {
    use myko::wire::{MEvent, MEventType};

    let ctx = setup();
    let alice = session("alice", Some("c-alice"));
    set_session(&ctx, &alice);

    // Set auto-room "everyone"
    let everyone_room = Room {
        id: RoomId(Arc::from("everyone")),
        name: "everyone".into(),
        description: None,
        kind: RoomKind::Auto {
            source: AutoSource::Everyone,
        },
        created_at: 0,
    };
    let ev = MEvent::from_item(&everyone_room, MEventType::SET, &Uuid::new_v4().to_string());
    ctx.apply_event_batch(vec![ev]).expect("apply Room SET");

    // 1. Unknown session
    let unknown_add = AddRoomMember {
        room: "adhoc-room".into(),
        session_id: SessionId(Arc::from("unknown-session")),
    };
    // First create the ad-hoc room
    JoinRoom {
        name: "Adhoc Room".into(),
        description: None,
        as_session: Some(alice.id.clone()),
    }
    .execute(agent_cmd_ctx(&ctx, "c-alice"))
    .expect("create room");

    let err = unknown_add
        .execute(operator_cmd_ctx(&ctx, "AddRoomMember"))
        .unwrap_err();
    assert_eq!(err.message, "session 'unknown-session' not found");

    // 2. Auto-room rejected for AddRoomMember
    // Auto room "everyone" exists
    let everyone_add = AddRoomMember {
        room: "everyone".into(),
        session_id: alice.id.clone(),
    };
    let err = everyone_add
        .execute(operator_cmd_ctx(&ctx, "AddRoomMember"))
        .unwrap_err();
    assert_eq!(
        err.message,
        "cannot modify membership of auto-room 'everyone'"
    );

    // 3. Auto-room rejected for RemoveRoomMember
    let everyone_remove = RemoveRoomMember {
        room: "everyone".into(),
        session_id: alice.id.clone(),
    };
    let err = everyone_remove
        .execute(operator_cmd_ctx(&ctx, "RemoveRoomMember"))
        .unwrap_err();
    assert_eq!(
        err.message,
        "cannot modify membership of auto-room 'everyone'"
    );
}
