use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{
    LAUNCHER_SESSION_KIND, Message, MessageView, Room, RoomId, RoomKind, RoomMember, Session,
    SessionId, is_operator_console, session_project,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub enum SessionIntake {
    /// Accepts direct messages and `@mentions` from any session, with live push/wake.
    Open,
    /// Non-blocking default: in-scope peers deliver live (or queue if delivery=queue); out-of-scope peers queue to durable inbox without live push or mid-turn interruption.
    #[default]
    Auto,
    /// Same contact scope as Open, always persisted to durable inbox without live push/wake.
    InboxOnly,
    /// Strict opt-in mode: accepts direct messages and `@mentions` only from in-scope collaborators, rejecting out-of-scope peers.
    Scoped,
    /// Rejects all peer direct messages and `@mentions`; self-send and verified operator consoles still pass.
    Dnd,
}

myko::impl_filterable_opaque!(SessionIntake);

impl SessionIntake {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Auto => "auto",
            Self::Scoped => "scoped",
            Self::InboxOnly => "inbox_only",
            Self::Dnd => "dnd",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Self::Open),
            "auto" => Some(Self::Auto),
            "scoped" => Some(Self::Scoped),
            "inbox_only" | "inbox-only" => Some(Self::InboxOnly),
            "dnd" => Some(Self::Dnd),
            _ => None,
        }
    }
}

/// When mail sent with `delivery=queue` may start a turn in an idle session.
/// It never interrupts a turn in progress either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub enum QueuedWake {
    /// Queued mail wakes the session once its current turn has ended.
    #[default]
    WhenIdle,
    /// Queued mail waits for the next prompt the operator types.
    NextPrompt,
}

myko::impl_filterable_opaque!(QueuedWake);

impl QueuedWake {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WhenIdle => "when_idle",
            Self::NextPrompt => "next_prompt",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "when_idle" => Some(Self::WhenIdle),
            "next_prompt" => Some(Self::NextPrompt),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub enum DeliveryMode {
    /// Attempt live push / wake / mid-turn tool hook delivery when recipient intake permits it.
    #[default]
    Interrupt,
    /// Persist to durable inbox without live push or mid-turn tool-hook injection; it wakes an idle
    /// session only when the recipient's `QueuedWake` allows it.
    Queue,
}

myko::impl_filterable_opaque!(DeliveryMode);

impl DeliveryMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Interrupt => "interrupt",
            Self::Queue => "queue",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "interrupt" => Some(Self::Interrupt),
            "queue" => Some(Self::Queue),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntakeDecision {
    DeliverLive,
    Queue,
    Reject { reason: String },
}

pub fn default_intake_for(_kind: Option<&str>, _agent_id: Option<&str>) -> SessionIntake {
    SessionIntake::Auto
}

pub fn is_explicit_email_principal(principal: &str) -> bool {
    let trimmed = principal.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let mut parts = trimmed.split('@');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(local), Some(domain), None) => !local.is_empty() && !domain.is_empty(),
        _ => false,
    }
}

pub fn same_verified_principal(sender: &Session, recipient: &Session) -> bool {
    let s_op = sender
        .operator
        .as_deref()
        .map(str::trim)
        .filter(|s| is_explicit_email_principal(s));
    let r_op = recipient
        .operator
        .as_deref()
        .map(str::trim)
        .filter(|r| is_explicit_email_principal(r));
    match (s_op, r_op) {
        (Some(s), Some(r)) => s.eq_ignore_ascii_case(r),
        _ => false,
    }
}

pub fn same_operator_or_unset(sender: &Session, recipient: &Session) -> bool {
    let s_op = sender
        .operator
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let r_op = recipient
        .operator
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (s_op, r_op) {
        (Some(s), Some(r)) => s.eq_ignore_ascii_case(r),
        _ => true,
    }
}

pub fn effective_project(session: &Session) -> Option<String> {
    session
        .project
        .as_deref()
        .map(str::trim)
        .filter(|project| !project.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let trimmed = session.cwd.trim().trim_end_matches(['/', '\\']);
            if trimmed.is_empty() || trimmed.ends_with(':') {
                None
            } else {
                session_project(trimmed)
            }
        })
}

pub struct IntakeContext<'a> {
    pub sessions: &'a [Arc<Session>],
    pub rooms: &'a [Arc<Room>],
    pub memberships: &'a [Arc<RoomMember>],
    pub prior_dm_senders: HashSet<SessionId>,
}

impl<'a> IntakeContext<'a> {
    pub fn from_messages(
        sessions: &'a [Arc<Session>],
        rooms: &'a [Arc<Room>],
        memberships: &'a [Arc<RoomMember>],
        sender_id: &SessionId,
        messages: &[Arc<Message>],
    ) -> Self {
        let prior_dm_senders = messages
            .iter()
            .filter(|m| m.to_session_id.as_ref() == Some(sender_id))
            .map(|m| m.from_session_id.clone())
            .collect();
        Self {
            sessions,
            rooms,
            memberships,
            prior_dm_senders,
        }
    }

    pub fn from_views(
        sessions: &'a [Arc<Session>],
        rooms: &'a [Arc<Room>],
        memberships: &'a [Arc<RoomMember>],
        sender_id: &SessionId,
        views: &[MessageView],
    ) -> Self {
        let prior_dm_senders = views
            .iter()
            .filter(|m| m.to_session_id.as_ref() == Some(sender_id))
            .map(|m| m.from_session_id.clone())
            .collect();
        Self {
            sessions,
            rooms,
            memberships,
            prior_dm_senders,
        }
    }
}

pub fn in_scope(
    sender: &Session,
    recipient: &Session,
    to_operator: Option<&str>,
    ctx: &IntakeContext<'_>,
) -> bool {
    if to_operator.is_some() {
        return true;
    }

    let adhoc_rooms: HashSet<&RoomId> = ctx
        .rooms
        .iter()
        .filter(|room| matches!(room.kind, RoomKind::Adhoc))
        .map(|room| &room.id)
        .collect();
    if !adhoc_rooms.is_empty() {
        let sender_adhoc: HashSet<&RoomId> = ctx
            .memberships
            .iter()
            .filter(|m| m.session_id == sender.id && adhoc_rooms.contains(&m.room_id))
            .map(|m| &m.room_id)
            .collect();
        if ctx
            .memberships
            .iter()
            .any(|m| m.session_id == recipient.id && sender_adhoc.contains(&m.room_id))
        {
            return true;
        }
    }

    if let Some(sender_project) = effective_project(sender)
        && effective_project(recipient).as_deref() == Some(sender_project.as_str())
        && same_operator_or_unset(sender, recipient)
    {
        return true;
    }

    ctx.prior_dm_senders.contains(&recipient.id)
}

pub fn evaluate_intake(
    sender: &Session,
    recipient: &Session,
    delivery: DeliveryMode,
    to_operator: Option<&str>,
    ctx: &IntakeContext<'_>,
    nicknames: impl Fn(&SessionId) -> String,
) -> IntakeDecision {
    let allow = || match delivery {
        DeliveryMode::Queue => IntakeDecision::Queue,
        DeliveryMode::Interrupt => IntakeDecision::DeliverLive,
    };

    if sender.id == recipient.id || is_operator_console(sender.id.0.as_ref()) {
        return allow();
    }

    match recipient.effective_intake() {
        SessionIntake::Dnd => {
            let recipient_nickname = nicknames(&recipient.id);
            IntakeDecision::Reject {
                reason: format!(
                    "recipient '{recipient_nickname}' is in dnd mode and is not accepting peer messages"
                ),
            }
        }
        SessionIntake::Open => allow(),
        SessionIntake::Auto => {
            if (in_scope(sender, recipient, to_operator, ctx)
                || same_verified_principal(sender, recipient))
                && delivery == DeliveryMode::Interrupt
            {
                IntakeDecision::DeliverLive
            } else {
                IntakeDecision::Queue
            }
        }
        SessionIntake::InboxOnly => IntakeDecision::Queue,
        SessionIntake::Scoped => {
            if !in_scope(sender, recipient, to_operator, ctx) {
                let recipient_nickname = nicknames(&recipient.id);
                let scope_note = match effective_project(recipient) {
                    Some(project) => format!(" (project '{project}')"),
                    None => String::new(),
                };
                let host_hint = recipient
                    .host
                    .as_ref()
                    .filter(|host| !host.name.is_empty())
                    .map(|host| {
                        let mut workers: Vec<String> = ctx
                            .sessions
                            .iter()
                            .filter(|other| {
                                other.id != sender.id
                                    && other.id != recipient.id
                                    && other.effective_intake() == SessionIntake::Open
                                    && other.kind.as_deref() != Some(LAUNCHER_SESSION_KIND)
                                    && !is_operator_console(other.id.0.as_ref())
                                    && other.host.as_ref().is_some_and(|h| h.name == host.name)
                            })
                            .map(|other| nicknames(&other.id))
                            .collect();
                        workers.sort();
                        workers.dedup();
                        if workers.is_empty() {
                            String::new()
                        } else {
                            format!(
                                " Open workers on host '{}': {}.",
                                host.name,
                                workers.join(", ")
                            )
                        }
                    })
                    .unwrap_or_default();
                return IntakeDecision::Reject {
                    reason: format!(
                        "recipient '{recipient_nickname}' has intake=scoped and only accepts in-scope messages{scope_note}.{host_hint} Join a shared ad-hoc room or ask the recipient to set intake=open.",
                    ),
                };
            }

            allow()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AutoSource, HostInfo, MessageId, RoomMemberId};

    fn make_session(id: &str, cwd: &str) -> Session {
        Session {
            id: SessionId(Arc::from(id)),
            managed_presence: false,
            client_id: None,
            agent_id: None,
            pid: 0,
            cwd: cwd.into(),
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

    fn host(name: &str) -> HostInfo {
        HostInfo {
            name: name.into(),
            os: "linux".into(),
            arch: "x86_64".into(),
        }
    }

    fn make_room(id: &str, kind: RoomKind) -> Arc<Room> {
        Arc::new(Room {
            id: RoomId(Arc::from(id)),
            name: id.into(),
            description: None,
            kind,
            created_at: 0,
        })
    }

    fn make_member(room: &str, session: &str) -> Arc<RoomMember> {
        Arc::new(RoomMember {
            id: RoomMemberId(Arc::from(RoomMember::make_id(room, session))),
            room_id: RoomId(Arc::from(room)),
            session_id: SessionId(Arc::from(session)),
            joined_at: 0,
        })
    }

    fn make_dm(id: &str, from: &str, to: &str) -> Arc<Message> {
        Arc::new(Message {
            id: MessageId(Arc::from(id)),
            from_session_id: SessionId(Arc::from(from)),
            to_session_id: Some(SessionId(Arc::from(to))),
            to_room_id: None,
            to_operator: None,
            response_required: false,
            delivery: DeliveryMode::Interrupt,
            thread_id: None,
            reply_to: None,
            body: "hi".into(),
            sent_at: 1,
        })
    }

    #[test]
    fn parse_and_as_str_round_trip_case_insensitively() {
        for (variant, wire) in [
            (SessionIntake::Open, "open"),
            (SessionIntake::Auto, "auto"),
            (SessionIntake::Scoped, "scoped"),
            (SessionIntake::InboxOnly, "inbox_only"),
            (SessionIntake::Dnd, "dnd"),
        ] {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(SessionIntake::parse(wire), Some(variant));
            assert_eq!(
                SessionIntake::parse(&wire.to_ascii_uppercase()),
                Some(variant)
            );
        }
        assert_eq!(
            SessionIntake::parse("inbox-only"),
            Some(SessionIntake::InboxOnly)
        );
        assert_eq!(
            SessionIntake::parse("  INBOX-ONLY "),
            Some(SessionIntake::InboxOnly)
        );
        assert_eq!(SessionIntake::parse("unknown"), None);

        for (variant, wire) in [
            (DeliveryMode::Interrupt, "interrupt"),
            (DeliveryMode::Queue, "queue"),
        ] {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(DeliveryMode::parse(wire), Some(variant));
            assert_eq!(
                DeliveryMode::parse(&wire.to_ascii_uppercase()),
                Some(variant)
            );
        }
        assert_eq!(DeliveryMode::parse("invalid"), None);
    }

    #[test]
    fn default_intake_defaults_all_sessions_to_auto() {
        assert_eq!(default_intake_for(Some("bg"), None), SessionIntake::Auto);
        assert_eq!(
            default_intake_for(Some("worker"), None),
            SessionIntake::Auto
        );
        assert_eq!(
            default_intake_for(Some("launcher"), None),
            SessionIntake::Auto
        );
        assert_eq!(
            default_intake_for(Some("interactive"), Some("launch-abc123")),
            SessionIntake::Auto
        );
        assert_eq!(
            default_intake_for(None, Some("launch-abc123")),
            SessionIntake::Auto
        );
        assert_eq!(
            default_intake_for(Some("interactive"), None),
            SessionIntake::Auto
        );
        assert_eq!(default_intake_for(None, None), SessionIntake::Auto);
        assert_eq!(
            default_intake_for(None, Some("agent-1")),
            SessionIntake::Auto
        );
    }

    #[test]
    fn same_operator_or_unset_matches_case_insensitively_or_when_unset() {
        let mut s1 = make_session("s1", "/work");
        let mut s2 = make_session("s2", "/work");
        assert!(same_operator_or_unset(&s1, &s2));

        s1.operator = Some("nick@lucid.rocks".into());
        assert!(same_operator_or_unset(&s1, &s2));

        s2.operator = Some("   ".into());
        assert!(same_operator_or_unset(&s1, &s2));

        s2.operator = Some("NICK@lucid.rocks".into());
        assert!(same_operator_or_unset(&s1, &s2));

        s2.operator = Some("max@lucid.rocks".into());
        assert!(!same_operator_or_unset(&s1, &s2));
    }

    #[test]
    fn effective_project_prefers_explicit_project_and_ignores_root_or_empty() {
        let mut s = make_session("s", "/work/alpha");
        assert_eq!(effective_project(&s).as_deref(), Some("alpha"));

        s.project = Some("explicit".into());
        assert_eq!(effective_project(&s).as_deref(), Some("explicit"));

        s.project = Some("   ".into());
        assert_eq!(effective_project(&s).as_deref(), Some("alpha"));

        s.project = None;
        s.cwd = "/".into();
        assert_eq!(effective_project(&s), None);

        s.cwd = String::new();
        assert_eq!(effective_project(&s), None);

        s.cwd = "C:\\".into();
        assert_eq!(effective_project(&s), None);

        s.cwd = "/work/beta/".into();
        assert_eq!(effective_project(&s).as_deref(), Some("beta"));
    }

    #[test]
    fn open_recipient_accepts_unrelated_sender_and_respects_delivery_mode() {
        let sender = make_session("sender", "/work/alpha");
        let mut recipient = make_session("recipient", "/work/beta");
        recipient.intake = Some(SessionIntake::Open);
        let sessions = vec![Arc::new(sender.clone()), Arc::new(recipient.clone())];
        let ctx = IntakeContext::from_messages(&sessions, &[], &[], &sender.id, &[]);

        assert_eq!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &ctx,
                |id| { id.0.to_string() }
            ),
            IntakeDecision::DeliverLive
        );
        assert_eq!(
            evaluate_intake(&sender, &recipient, DeliveryMode::Queue, None, &ctx, |id| {
                id.0.to_string()
            }),
            IntakeDecision::Queue
        );
    }

    #[test]
    fn scoped_and_inbox_only_enforce_scope_and_delivery_matrix() {
        let sender = make_session("sender", "/work/alpha");
        let mut recipient = make_session("recipient", "/work/beta");
        recipient.host = Some(host("node-1"));

        let mut worker = make_session("worker-1", "/work/other");
        worker.kind = Some("worker".into());
        worker.host = Some(host("node-1"));
        worker.intake = Some(SessionIntake::Open);

        let mut other_host_worker = make_session("worker-2", "/work/other");
        other_host_worker.kind = Some("bg".into());
        other_host_worker.host = Some(host("node-2"));
        other_host_worker.intake = Some(SessionIntake::Open);

        let mut sender_as_worker = make_session("sender", "/work/alpha");
        sender_as_worker.kind = Some("worker".into());
        sender_as_worker.host = Some(host("node-1"));

        let sessions = vec![
            Arc::new(sender_as_worker.clone()),
            Arc::new(recipient.clone()),
            Arc::new(worker),
            Arc::new(other_host_worker),
        ];

        let auto_rooms = vec![make_room(
            "everyone",
            RoomKind::Auto {
                source: AutoSource::Everyone,
            },
        )];
        let auto_members = vec![
            make_member("everyone", "sender"),
            make_member("everyone", "recipient"),
        ];
        let auto_ctx = IntakeContext::from_messages(
            &sessions,
            &auto_rooms,
            &auto_members,
            &sender_as_worker.id,
            &[],
        );

        // Scoped mode explicitly rejects cold out-of-scope messages with a helpful hint
        recipient.intake = Some(SessionIntake::Scoped);
        let decision = evaluate_intake(
            &sender_as_worker,
            &recipient,
            DeliveryMode::Interrupt,
            None,
            &auto_ctx,
            |id| format!("nick-{}", id.0.as_ref()),
        );
        let IntakeDecision::Reject { reason } = decision else {
            panic!("expected cold message to Scoped to be rejected, got {decision:?}");
        };
        assert!(reason.contains("nick-recipient"), "{reason}");
        assert!(reason.contains("scoped"), "{reason}");
        assert!(reason.contains("beta"), "{reason}");
        assert!(reason.contains("nick-worker-1"), "{reason}");
        assert!(!reason.contains("nick-worker-2"), "{reason}");
        assert!(!reason.contains("nick-sender"), "{reason}");
        assert!(reason.contains("ad-hoc room"), "{reason}");
        assert!(!reason.contains("marshal launch"), "{reason}");
        assert!(
            reason.contains("ask the recipient to set intake=open"),
            "{reason}"
        );

        // Auto mode (and default intake) defers cold out-of-scope messages to Queue without rejection
        for mode in [None, Some(SessionIntake::Auto)] {
            recipient.intake = mode;
            assert_eq!(
                evaluate_intake(
                    &sender_as_worker,
                    &recipient,
                    DeliveryMode::Interrupt,
                    None,
                    &auto_ctx,
                    |id| format!("nick-{}", id.0.as_ref()),
                ),
                IntakeDecision::Queue
            );
            assert_eq!(
                evaluate_intake(
                    &sender_as_worker,
                    &recipient,
                    DeliveryMode::Queue,
                    None,
                    &auto_ctx,
                    |id| format!("nick-{}", id.0.as_ref()),
                ),
                IntakeDecision::Queue
            );
        }

        // InboxOnly accepts all peers and always queues
        recipient.intake = Some(SessionIntake::InboxOnly);
        assert_eq!(
            evaluate_intake(
                &sender_as_worker,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &auto_ctx,
                |id| format!("nick-{}", id.0.as_ref()),
            ),
            IntakeDecision::Queue
        );
        assert_eq!(
            evaluate_intake(
                &sender_as_worker,
                &recipient,
                DeliveryMode::Queue,
                None,
                &auto_ctx,
                |id| format!("nick-{}", id.0.as_ref()),
            ),
            IntakeDecision::Queue
        );

        let same_project_sender = make_session("sender", "/work/beta");
        let empty_ctx =
            IntakeContext::from_messages(&sessions, &[], &[], &same_project_sender.id, &[]);
        recipient.intake = Some(SessionIntake::Scoped);
        assert_eq!(
            evaluate_intake(
                &same_project_sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &empty_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::DeliverLive
        );
        assert_eq!(
            evaluate_intake(
                &same_project_sender,
                &recipient,
                DeliveryMode::Queue,
                None,
                &empty_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Queue
        );

        recipient.intake = Some(SessionIntake::InboxOnly);
        assert_eq!(
            evaluate_intake(
                &same_project_sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &empty_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Queue
        );

        // Same project but different operators => rejected under Scoped
        let mut same_proj_diff_op_sender = make_session("sender", "/work/beta");
        same_proj_diff_op_sender.operator = Some("nick@lucid.rocks".into());
        recipient.intake = Some(SessionIntake::Scoped);
        recipient.operator = Some("max@lucid.rocks".into());
        let diff_op_ctx =
            IntakeContext::from_messages(&sessions, &[], &[], &same_proj_diff_op_sender.id, &[]);
        let diff_decision = evaluate_intake(
            &same_proj_diff_op_sender,
            &recipient,
            DeliveryMode::Interrupt,
            None,
            &diff_op_ctx,
            |id| id.0.to_string(),
        );
        assert!(
            matches!(diff_decision, IntakeDecision::Reject { .. }),
            "different operators in same project must be rejected under scoped"
        );

        // Same project with matching operator (case-insensitively) => allowed
        same_proj_diff_op_sender.operator = Some("MAX@lucid.rocks".into());
        assert_eq!(
            evaluate_intake(
                &same_proj_diff_op_sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &diff_op_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::DeliverLive
        );
        recipient.operator = None;

        let adhoc_rooms = vec![make_room("sync-room", RoomKind::Adhoc)];
        let adhoc_members = vec![
            make_member("sync-room", "sender"),
            make_member("sync-room", "recipient"),
        ];
        let adhoc_ctx =
            IntakeContext::from_messages(&sessions, &adhoc_rooms, &adhoc_members, &sender.id, &[]);
        recipient.intake = Some(SessionIntake::Scoped);
        assert_eq!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &adhoc_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::DeliverLive
        );

        let prior_dm = vec![make_dm("m-1", "recipient", "sender")];
        let prior_ctx = IntakeContext::from_messages(&sessions, &[], &[], &sender.id, &prior_dm);
        assert_eq!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &prior_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::DeliverLive
        );

        assert_eq!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                Some("max@lucid.rocks"),
                &empty_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::DeliverLive
        );
        recipient.intake = Some(SessionIntake::InboxOnly);
        assert_eq!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                Some("max@lucid.rocks"),
                &empty_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Queue
        );
    }

    #[test]
    fn dnd_rejects_peers_but_allows_self_and_verified_operator_console() {
        let sender = make_session("sender", "/work/same");
        let console = make_session("console-user1:tab1", "/other");
        let mut recipient = make_session("recipient", "/work/same");
        recipient.intake = Some(SessionIntake::Dnd);
        let sessions = vec![
            Arc::new(sender.clone()),
            Arc::new(console.clone()),
            Arc::new(recipient.clone()),
        ];
        let sender_ctx = IntakeContext::from_messages(&sessions, &[], &[], &sender.id, &[]);

        let rejected = evaluate_intake(
            &sender,
            &recipient,
            DeliveryMode::Interrupt,
            None,
            &sender_ctx,
            |_| "calm-otter".into(),
        );
        assert_eq!(
            rejected,
            IntakeDecision::Reject {
                reason: "recipient 'calm-otter' is in dnd mode and is not accepting peer messages"
                    .into()
            }
        );

        assert!(matches!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                Some("max@lucid.rocks"),
                &sender_ctx,
                |_| "calm-otter".into(),
            ),
            IntakeDecision::Reject { .. }
        ));

        let self_ctx = IntakeContext::from_messages(&sessions, &[], &[], &recipient.id, &[]);
        assert_eq!(
            evaluate_intake(
                &recipient,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &self_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::DeliverLive
        );
        assert_eq!(
            evaluate_intake(
                &recipient,
                &recipient,
                DeliveryMode::Queue,
                None,
                &self_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Queue
        );

        let console_ctx = IntakeContext::from_messages(&sessions, &[], &[], &console.id, &[]);
        assert_eq!(
            evaluate_intake(
                &console,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &console_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::DeliverLive
        );
        assert_eq!(
            evaluate_intake(
                &console,
                &recipient,
                DeliveryMode::Queue,
                None,
                &console_ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Queue
        );
    }

    #[test]
    fn sessions_without_a_project_are_not_in_scope_by_default() {
        let sender = make_session("sender", "/");
        let mut recipient = make_session("recipient", "/");
        let sessions = vec![Arc::new(sender.clone()), Arc::new(recipient.clone())];
        let ctx = IntakeContext::from_messages(&sessions, &[], &[], &sender.id, &[]);
        // In-scope is false
        assert!(!in_scope(&sender, &recipient, None, &ctx));

        // Default Auto defers out-of-scope messages to Queue
        assert_eq!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Queue
        );

        // Explicit Scoped rejects out-of-scope messages
        recipient.intake = Some(SessionIntake::Scoped);
        assert!(matches!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Reject { .. }
        ));
    }

    #[test]
    fn same_verified_principal_validation() {
        let mut s1 = make_session("s1", "/work/alpha");
        let mut s2 = make_session("s2", "/work/beta");

        // Bare OS usernames or None
        assert!(!same_verified_principal(&s1, &s2));
        s1.operator = Some("root".into());
        s2.operator = Some("root".into());
        assert!(!same_verified_principal(&s1, &s2));

        s1.operator = Some("agent".into());
        s2.operator = Some("agent".into());
        assert!(!same_verified_principal(&s1, &s2));

        s1.operator = Some("Administrator".into());
        s2.operator = Some("Administrator".into());
        assert!(!same_verified_principal(&s1, &s2));

        // Invalid emails
        s1.operator = Some("@domain.com".into());
        s2.operator = Some("@domain.com".into());
        assert!(!same_verified_principal(&s1, &s2));

        s1.operator = Some("user@".into());
        s2.operator = Some("user@".into());
        assert!(!same_verified_principal(&s1, &s2));

        s1.operator = Some("user@dom@ain.com".into());
        s2.operator = Some("user@dom@ain.com".into());
        assert!(!same_verified_principal(&s1, &s2));

        s1.operator = Some("user @domain.com".into());
        s2.operator = Some("user @domain.com".into());
        assert!(!same_verified_principal(&s1, &s2));

        // Valid email, case insensitive
        s1.operator = Some("Max@Lucid.Rocks".into());
        s2.operator = Some("max@lucid.rocks".into());
        assert!(same_verified_principal(&s1, &s2));

        s2.operator = Some("trevor@lucid.rocks".into());
        assert!(!same_verified_principal(&s1, &s2));
    }

    #[test]
    fn auto_wake_for_same_verified_principal() {
        let mut sender = make_session("sender", "/work/alpha");
        sender.host = Some(host("host-a"));
        let mut recipient = make_session("recipient", "/work/beta");
        recipient.host = Some(host("host-b"));

        let sessions = vec![Arc::new(sender.clone()), Arc::new(recipient.clone())];
        let ctx = IntakeContext::from_messages(&sessions, &[], &[], &sender.id, &[]);

        // 1. Same email principal across different projects/hosts delivers live under Auto and None default when DeliveryMode::Interrupt
        sender.operator = Some("Max@Lucid.Rocks".into());
        recipient.operator = Some("max@lucid.rocks".into());

        for mode in [None, Some(SessionIntake::Auto)] {
            recipient.intake = mode;
            assert_eq!(
                evaluate_intake(
                    &sender,
                    &recipient,
                    DeliveryMode::Interrupt,
                    None,
                    &ctx,
                    |id| id.0.to_string(),
                ),
                IntakeDecision::DeliverLive
            );

            // 2. Same email principal with DeliveryMode::Queue still returns IntakeDecision::Queue
            assert_eq!(
                evaluate_intake(&sender, &recipient, DeliveryMode::Queue, None, &ctx, |id| {
                    id.0.to_string()
                },),
                IntakeDecision::Queue
            );
        }

        // 3. Same bare OS username across different projects still returns Queue under Auto (NOT live wake!)
        sender.operator = Some("root".into());
        recipient.operator = Some("root".into());
        recipient.intake = Some(SessionIntake::Auto);
        assert_eq!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Queue
        );

        sender.operator = None;
        recipient.operator = None;
        assert_eq!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Queue
        );

        // 4. Different email principals across different projects still return IntakeDecision::Queue under Auto
        sender.operator = Some("max@lucid.rocks".into());
        recipient.operator = Some("trevor@lucid.rocks".into());
        assert_eq!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Queue
        );

        // 5. Explicit SessionIntake::Scoped still rejects same email principal across different projects
        sender.operator = Some("max@lucid.rocks".into());
        recipient.operator = Some("max@lucid.rocks".into());
        recipient.intake = Some(SessionIntake::Scoped);
        assert!(matches!(
            evaluate_intake(
                &sender,
                &recipient,
                DeliveryMode::Interrupt,
                None,
                &ctx,
                |id| id.0.to_string(),
            ),
            IntakeDecision::Reject { .. }
        ));
    }
}
