//! Server-handled `SendMessage` command.
//!
//! Persistence is primary; live push is a best-effort overlay. The pull
//! model decouples acceptance from delivery — the recipient reads on its
//! next turn via the hook, online or not. The handler:
//!   1. resolves the sender — `asSession` for connectionless HTTP-MCP
//!      callers, or the WS `client_id` for shim callers (`resolve_caller`),
//!   2. validates the recipient `Session` exists on the roster (it need
//!      NOT be online),
//!   3. persists the `Message` SET unconditionally,
//!   4. if the recipient has a live WS client, best-effort dispatches a
//!      `NotifyChannel` to surface it immediately (the Track-2 live path);
//!      otherwise the recipient pulls it next turn,
//!   5. returns separate status for the synchronous live-channel push and
//!      asynchronous wake boundary. The daemon cannot observe a later Codex
//!      bridge `turn/start`, so it never claims that wake succeeded.
//!
//! Only an unresolvable sender or unknown recipient returns a
//! `CommandError`; an offline recipient is success.

use std::sync::Arc;

use chrono::Utc;
use myko::prelude::{EventPublishing as _, RequestScoped as _};
use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    myko_command,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    intake::{DeliveryMode, IntakeContext, IntakeDecision, SessionIntake, evaluate_intake},
    message::{CONTEXT_BODY_MAX_CHARS, GetAllMessages, Message, MessageId, context_preview},
    message_read::{MessageRead, MessageReadId},
    notify::NotifyChannel,
    room::{GetAllRooms, Room},
    room_member::{GetAllRoomMembers, RoomMember},
    session::{GetAllSessions, Session, SessionId, resolve_caller},
    wake_watcher::{GetAllWakeWatchers, WakeWatcher},
};

#[myko_command(SendMessageResult)]
#[myko_public]
pub struct SendMessage {
    pub to_session_id: SessionId,
    #[serde(default)]
    pub response_required: bool,
    #[serde(default)]
    pub delivery: DeliveryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<MessageId>,

    pub body: String,

    /// Self-identified sender, for callers with no connection identity —
    /// an agent calling this tool over stock myko's HTTP-MCP transport
    /// (no WS `client_id`). The id is the agent's own `session_id`, which
    /// it learned from its SessionStart hook output. WS shim callers omit
    /// this; the server derives the sender from the live connection.
    #[serde(default, rename = "asSession", skip_serializing_if = "Option::is_none")]
    pub as_session: Option<SessionId>,
}

pub const LAUNCHER_SESSION_KIND: &str = "launcher";

#[myko_command(SendMessageResult)]
#[myko_public]
pub struct SendLaunchTask {
    pub launch_id: String,
    pub to_session_id: SessionId,
    pub body: String,
}

pub fn launch_task_message_id(launch_id: &str) -> Option<MessageId> {
    let id = Uuid::try_parse(launch_id.strip_prefix("launch-")?).ok()?;
    (id.get_version_num() == 4).then(|| MessageId(Arc::from(id.to_string())))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct SendMessageResult {
    pub message_id: MessageId,
    /// Recipient's session id, echoed back so callers can confirm what
    /// was actually addressed (the daemon's caller resolution can
    /// disambiguate by host+cwd in edge cases the client couldn't see).
    pub to_session_id: SessionId,
    pub sent_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub presentation: Option<crate::MessageReceipt>,
    /// Outcome of the synchronous `NotifyChannel` path. This says nothing
    /// about a later wake bridge attempt.
    #[serde(default)]
    pub live_push: LivePushStatus,
    /// Whether this synchronous response observed an asynchronous wake.
    ///
    /// A durable unread message may be noticed by a Codex bridge after this
    /// command returns. Marshal currently has no bridge acknowledgement path,
    /// so an inbox result is `Unobserved`, never a false claim of wake failure.
    #[serde(default)]
    pub wake: WakeStatus,
    /// Compatibility alias for clients predating `live_push`.
    ///
    /// This is `true` exactly when `live_push == Delivered`. It describes only
    /// the synchronous channel push; it does not describe asynchronous wake.
    #[serde(default)]
    pub delivered_live: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub enum LivePushStatus {
    /// Compatibility default when a newer client reads an older daemon result.
    #[default]
    Unknown,
    /// The recipient's live channel accepted the push.
    Delivered,
    /// Delivery was intentionally kept in durable inbox without live push.
    Deferred,
    /// The recipient had no render-capable live channel, so no push was tried.
    Unavailable,
    /// A render-capable live channel was advertised, but dispatch failed.
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub enum WakeStatus {
    /// The live push landed. The durable inbox copy is marked read then, or,
    /// for a recipient that acks its own pushes, when it acks.
    NotNeeded,
    /// No live push landed, but a waiter holds `/hook/wait` for the recipient,
    /// so the waiter will hand it the message and start a turn: the roster's
    /// `wake: waiting`. States that a path EXISTS, never that a wake happened.
    ///
    /// It exists because `live_push: unavailable` alone can't tell a sender
    /// whether the recipient will wake or will only see the message at its next
    /// turn. A live client alone doesn't count.
    Expected,
    /// Wake handling, if configured, happens after this response and is not
    /// observed by the sender.
    #[default]
    Unobserved,
}

impl SendMessageResult {
    /// Normalize a response from an older daemon that only populated
    /// `delivered_live`.
    pub fn effective_live_push(&self) -> LivePushStatus {
        match (self.live_push, self.delivered_live) {
            (LivePushStatus::Unknown, true) => LivePushStatus::Delivered,
            (status, _) => status,
        }
    }

    /// Normalize wake status across mixed daemon/client versions.
    pub fn effective_wake(&self) -> WakeStatus {
        if matches!(
            self.effective_live_push(),
            LivePushStatus::Delivered | LivePushStatus::Deferred
        ) {
            WakeStatus::NotNeeded
        } else {
            self.wake
        }
    }
}

impl CommandHandler for SendMessage {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<Self::Result, CommandError> {
        // SendMessage requires the live `client_registry`, which only the
        // server build has. Wasm clients never reach this — the macro skips
        // `register_command_handler!` on wasm — so the body is inert.
        unreachable!("SendMessage::execute is server-only");
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<Self::Result, CommandError> {
        let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;

        let sender = resolve_caller(&ctx, &sessions, self.as_session.as_ref())?;

        // Resolve the recipient token server-side so every harness (Claude via
        // the shim, the opencode plugin, raw HTTP-MCP) shares ONE resolution
        // policy — resolution used to live only in the shim, so plugin/HTTP
        // callers could address by exact id alone. Accepts id / nickname /
        // operator (human-via-agent) / id-prefix; see `resolve_recipient`.
        let (recipient, to_operator) =
            resolve_recipient(&ctx, &sessions, self.to_session_id.0.as_ref())?;

        let rooms: Vec<Arc<Room>> = ctx.exec_query(GetAllRooms {})?;
        let memberships: Vec<Arc<RoomMember>> = ctx.exec_query(GetAllRoomMembers {})?;
        let existing_messages: Vec<Arc<Message>> = ctx.exec_query(GetAllMessages {})?;
        let intake_ctx = IntakeContext::from_messages(
            &sessions,
            &rooms,
            &memberships,
            &sender.id,
            &existing_messages,
        );
        let decision = evaluate_intake(
            &sender,
            &recipient,
            self.delivery,
            to_operator.as_deref(),
            &intake_ctx,
            |id| {
                crate::nickname_for(&ctx, id.0.as_ref())
                    .unwrap_or_else(|_| crate::nickname(id.0.as_ref()))
            },
        );

        let effective_delivery = match decision {
            IntakeDecision::Reject { reason } => return Err(err(&ctx, &reason)),
            IntakeDecision::Queue => DeliveryMode::Queue,
            IntakeDecision::DeliverLive => DeliveryMode::Interrupt,
        };

        let my_rooms: std::collections::HashSet<crate::room::RoomId> = memberships
            .iter()
            .filter(|m| m.session_id == sender.id)
            .map(|m| m.room_id.clone())
            .collect();
        let visible_messages: Vec<Arc<Message>> = existing_messages
            .iter()
            .filter(|m| {
                m.from_session_id == sender.id
                    || m.to_session_id.as_ref() == Some(&sender.id)
                    || m.to_room_id.as_ref().is_some_and(|r| my_rooms.contains(r))
            })
            .cloned()
            .collect();
        let (resolved_thread_id, resolved_reply_to) = crate::message::resolve_thread(
            self.reply_to.as_ref(),
            self.thread_id.as_deref(),
            &visible_messages,
        )
        .map_err(|e| err(&ctx, &e))?;

        let now = Utc::now().timestamp_millis();
        let msg = Message {
            response_required: self.response_required,
            delivery: effective_delivery,
            id: MessageId(Arc::from(Uuid::now_v7().to_string())),
            from_session_id: sender.id.clone(),
            to_session_id: Some(recipient.id.clone()),
            to_room_id: None,
            to_operator,
            thread_id: resolved_thread_id,
            reply_to: resolved_reply_to,
            body: self.body,
            sent_at: now,
        };

        ctx.emit_set(&msg)?;
        if effective_delivery == DeliveryMode::Queue {
            let presentation = Self::build_presentation(&ctx, &sender, &recipient, &msg);
            return Ok(SendMessageResult {
                message_id: msg.id,
                to_session_id: recipient.id.clone(),
                sent_at: msg.sent_at,
                presentation: Some(presentation),
                live_push: LivePushStatus::Deferred,
                wake: WakeStatus::NotNeeded,
                delivered_live: false,
            });
        }
        Self::deliver_persisted(&ctx, &sender, &recipient, msg)
    }
}

impl SendMessage {
    #[cfg(not(target_arch = "wasm32"))]
    fn build_presentation(
        ctx: &CommandContext,
        sender: &Session,
        recipient: &Session,
        msg: &Message,
    ) -> crate::MessageReceipt {
        let from = crate::MessageParticipant::from_report(
            &msg.from_session_id,
            crate::nickname_for(ctx, msg.from_session_id.0.as_ref())
                .unwrap_or_else(|_| crate::nickname(msg.from_session_id.0.as_ref())),
            Some(sender),
        );
        Self::build_presentation_with_from(ctx, from, recipient, msg)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn build_presentation_with_from(
        ctx: &CommandContext,
        from: crate::MessageParticipant,
        recipient: &Session,
        msg: &Message,
    ) -> crate::MessageReceipt {
        crate::MessageReceipt {
            message_id: msg.id.0.to_string(),
            from,
            to: crate::MessageParticipant::from_report(
                &recipient.id,
                crate::nickname_for(ctx, recipient.id.0.as_ref())
                    .unwrap_or_else(|_| crate::nickname(recipient.id.0.as_ref())),
                Some(recipient),
            ),
            sent_at: msg.sent_at,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn deliver_persisted(
        ctx: &CommandContext,
        sender: &Session,
        recipient: &Session,
        msg: Message,
    ) -> Result<SendMessageResult, CommandError> {
        let now = msg.sent_at;
        // Best-effort live push: only when the recipient has a live WS client
        // AND its session can actually render channel pushes. A flag-off
        // recipient (channels_enabled == Some(false)) has a live client but
        // Claude silently drops `notifications/claude/channel`, so a push is a
        // no-op the daemon would otherwise mis-report as delivered_live=true.
        // Treat it as offline: skip the push, report delivered_live=false, and
        // let it pull from the inbox next turn. `None` (legacy shim that
        // doesn't report channel state) keeps prior best-effort behavior.
        let recipient_can_render = recipient.channels_enabled != Some(false);
        // Surface the sender by its memorable nickname so the recipient sees who
        // it's from at a glance. Read the daemon-assigned, frozen handle
        // (`SessionNickname`); fall back to the computed candidate for the brief
        // window before the assignment saga has run. The full id stays in `meta`
        // for exact reply routing; `from_nickname` lets an agent reply by name.
        let from_nickname = crate::nickname_for(ctx, msg.from_session_id.0.as_ref())?;
        let from = crate::MessageParticipant::from_report(
            &msg.from_session_id,
            from_nickname,
            Some(sender),
        );
        let (context_body, body_truncated) = context_preview(&msg.body, CONTEXT_BODY_MAX_CHARS);
        let live_push = match recipient.client_id.as_ref() {
            Some(cid) if recipient_can_render => {
                let mut meta = serde_json::json!({
                    "source": "marshal",
                    "kind": "new_message",
                    "message_id": msg.id.0.as_ref(),
                    "from_session": msg.from_session_id.0.as_ref(),
                    "from_nickname": from.nickname,
                    "from_participant": from,
                    "to_session": recipient.id.0.as_ref(),
                    // Present when addressed to a human via their operator
                    // identity: the receiving agent should surface it to that
                    // operator, not treat it as ordinary peer chatter.
                    "to_operator": msg.to_operator,
                    "response_required": msg.response_required,
                    "delivery": msg.delivery.as_str(),
                    "body": context_body,
                    "body_truncated": body_truncated,
                    "sent_at": now,
                });
                if let Some(tid) = &msg.thread_id {
                    meta["thread_id"] = serde_json::json!(tid);
                }
                if let Some(reply) = &msg.reply_to {
                    meta["reply_to"] = serde_json::json!(reply.0.as_ref());
                }
                if push_to_client(
                    cid.0.as_ref(),
                    // Concise origin ping only — no leading "marshal:" (Claude
                    // already prefixes the channel name, else it reads "marshal:
                    // marshal:") and no body (it would just be a truncated
                    // banner). `meta.body` is a bounded model-context preview;
                    // the persisted Message retains the complete body.
                    direct_push_content(
                        &from.nickname,
                        msg.to_operator.as_deref(),
                        body_truncated.then_some(msg.id.0.as_ref()),
                    ),
                    meta,
                ) {
                    LivePushStatus::Delivered
                } else {
                    LivePushStatus::Failed
                }
            }
            _ => LivePushStatus::Unavailable,
        };
        let delivered_live = live_push == LivePushStatus::Delivered;
        // Report a wake path only when one exists: the same rule as the
        // roster's `wake_state`. A live push that landed needs no wake.
        // Otherwise the message wakes the recipient only through a waiter
        // holding `/hook/wait` (a `WakeWatcher`).
        //
        // A live client alone isn't a wake path. A Claude session's MCP shim
        // without the channels flag is connected but can't wake it, and the
        // roster calls that session `none`; reporting `expected` there told
        // senders a session would wake when it wouldn't. Codex's MCP shim
        // registers no session, so its rows are hook-owned and its bridge's
        // wake leaves no trace here: those report `unobserved`, as the roster
        // reports `none`.
        let waiting = || {
            ctx.exec_query(GetAllWakeWatchers {})
                .unwrap_or_default()
                .iter()
                .any(|w: &Arc<WakeWatcher>| {
                    w.id.0.as_ref() == recipient.id.0.as_ref() && w.until > now
                })
        };
        let wake = match live_push {
            LivePushStatus::Delivered => WakeStatus::NotNeeded,
            _ if waiting() => WakeStatus::Expected,
            _ => WakeStatus::Unobserved,
        };

        // Dedup the pull inbox against a landed live push. A channels-ON
        // recipient already rendered this message via the NotifyChannel, so
        // mark it read for them — the per-turn `<marshal_inbox>` reads only
        // UNREAD direct messages, so it won't re-surface it. Without this the
        // recipient sees every direct message TWICE (once live, once in the
        // inbox). Best-effort: a failed write just falls back to that harmless
        // double-surface.
        //
        // "Delivered" here only means the push was queued on the connection,
        // so a connection that stops being read and then dies loses it, already
        // marked read. A recipient that acks its own pushes (`acks_pushes`)
        // is left unread until that ack instead.
        if delivered_live && recipient.acks_pushes != Some(true) {
            let read_id = MessageRead::make_id(msg.id.0.as_ref(), recipient.id.0.as_ref());
            if let Err(e) = ctx.emit_set(&MessageRead {
                id: MessageReadId(Arc::from(read_id.as_str())),
                message_id: msg.id.clone(),
                session_id: recipient.id.clone(),
                read_at: now,
            }) {
                log::warn!("[send_message] live-push inbox dedup write failed: {e:?}");
            }
        }

        let presentation = Self::build_presentation_with_from(ctx, from, recipient, &msg);
        Ok(SendMessageResult {
            message_id: msg.id,
            to_session_id: recipient.id.clone(),
            sent_at: msg.sent_at,
            presentation: Some(presentation),
            live_push,
            wake,
            delivered_live,
        })
    }
}

impl CommandHandler for SendLaunchTask {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<Self::Result, CommandError> {
        unreachable!("SendLaunchTask::execute is server-only");
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<Self::Result, CommandError> {
        let id = launch_task_message_id(&self.launch_id)
            .ok_or_else(|| err(&ctx, "invalid launch ID"))?;
        let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
        let sender = resolve_caller(&ctx, &sessions, None)?;
        if sender.kind.as_deref() != Some(LAUNCHER_SESSION_KIND) {
            return Err(err(
                &ctx,
                "first tasks require a connected launcher session",
            ));
        }

        static FIRST_TASKS: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = FIRST_TASKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let messages: Vec<Arc<Message>> = ctx.exec_query(crate::GetAllMessages {})?;
        if let Some(existing) = messages.iter().find(|message| message.id == id) {
            if existing.to_session_id.as_ref() != Some(&self.to_session_id)
                || existing.body != self.body
            {
                return Err(err(&ctx, "this launch already has a different first task"));
            }
            return Ok(SendMessageResult {
                message_id: id,
                to_session_id: self.to_session_id,
                sent_at: existing.sent_at,
                presentation: None,
                live_push: LivePushStatus::Unknown,
                wake: WakeStatus::Unobserved,
                delivered_live: false,
            });
        }

        let Some(recipient) = sessions.iter().find(|session| {
            session.id == self.to_session_id
                && session.agent_id.as_deref() == Some(self.launch_id.as_str())
        }) else {
            return Err(err(
                &ctx,
                "the exact session for this launch is no longer on the roster",
            ));
        };
        let message = Message {
            id,
            from_session_id: sender.id.clone(),
            to_session_id: Some(recipient.id.clone()),
            to_room_id: None,
            to_operator: None,
            response_required: false,
            delivery: DeliveryMode::Interrupt,
            thread_id: None,
            reply_to: None,
            body: self.body,
            sent_at: Utc::now().timestamp_millis(),
        };
        ctx.emit_set(&message)?;
        drop(guard);
        SendMessage::deliver_persisted(&ctx, &sender, recipient, message)
    }
}

fn err(ctx: &CommandContext, message: &str) -> CommandError {
    CommandError {
        tx: ctx.tx().to_string(),
        command_id: ctx.command_id.to_string(),
        message: message.to_string(),
    }
}

/// Resolve a caller-supplied recipient token against the live roster. Runs
/// server-side (inside the command) rather than in each client, so the shim,
/// the opencode plugin, and raw HTTP-MCP callers all share one policy.
///
/// Priority order:
///   1. exact session id;
///   2. a unique nickname (`swift-falcon`, what the statusline shows);
///   3. an OPERATOR identity — the human, addressed by their resolved operator
///      string (an email like `max@lucid.rocks`, optionally `op:`/`human:`
///      prefixed). This is human-via-agent routing: it delivers to that
///      operator's most-recently-active session, preferring one with a live,
///      render-capable client, so the sender addresses the *person* and the
///      daemon picks which of their agents currently has the floor. If none of
///      the operator's sessions is live the freshest still takes it and reads
///      from its inbox next turn — delivery is decoupled from liveness;
///   4. a unique session-id prefix.
///
/// Ambiguous or unknown tokens error with the candidates listed, so a caller
/// can never silently mis-route.
///
/// A resolved recipient session plus the operator identity it was addressed as:
/// `Some` only when resolution went through the operator (human-via-agent) tier,
/// which marks the message human-addressed (`Message::to_operator`); `None` for
/// id / nickname / prefix resolution (agent-to-agent).
#[cfg(not(target_arch = "wasm32"))]
type ResolvedRecipient = (Arc<Session>, Option<String>);

/// Returns the resolved session plus, when resolution went through the operator
/// tier (3), the operator identity that was addressed — so the caller can mark
/// the message human-addressed (`Message::to_operator`). `None` for the id /
/// nickname / prefix tiers (agent-addressed).
#[cfg(not(target_arch = "wasm32"))]
fn resolve_recipient(
    ctx: &CommandContext,
    sessions: &[Arc<Session>],
    token: &str,
) -> Result<ResolvedRecipient, CommandError> {
    // 1. Exact session id.
    if let Some(s) = sessions.iter().find(|s| s.id.0.as_ref() == token) {
        return Ok((s.clone(), None));
    }
    // 2. Unique nickname.
    let mut by_nick: Vec<Arc<Session>> = Vec::new();
    for s in sessions {
        if crate::nickname_for(ctx, s.id.0.as_ref())? == token {
            by_nick.push(s.clone());
        }
    }
    if by_nick.len() == 1 {
        return Ok((by_nick.remove(0), None));
    }
    if by_nick.len() > 1 {
        return Err(err(ctx, &ambiguous(ctx, "nickname", token, &by_nick)));
    }
    // 3. Operator identity — human-via-agent routing. Record the operator we
    // addressed (the resolved session's canonical operator string, falling back
    // to the bare token) so the message is marked human-addressed downstream.
    let op = token
        .strip_prefix("op:")
        .or_else(|| token.strip_prefix("human:"))
        .unwrap_or(token);
    if let Some(best) = pick_operator_session(sessions, op) {
        let addressed = best.operator.clone().unwrap_or_else(|| op.to_string());
        return Ok((best, Some(addressed)));
    }
    // 4. Unique session-id prefix.
    let by_prefix: Vec<Arc<Session>> = sessions
        .iter()
        .filter(|s| s.id.0.as_ref().starts_with(token))
        .cloned()
        .collect();
    match by_prefix.len() {
        1 => Ok((by_prefix.into_iter().next().unwrap(), None)),
        0 => Err(err(
            ctx,
            &format!(
                "no session matches '{token}' (by id, nickname, operator, or id-prefix) — check marshal://roster"
            ),
        )),
        _ => Err(err(ctx, &ambiguous(ctx, "id-prefix", token, &by_prefix))),
    }
}

/// Best-effort recipient resolution for `@mentions` in a broadcast body:
/// exact id, unique nickname, or operator identity (human-via-agent,
/// most-active). Returns `None` for unknown / ambiguous tokens — a mention is
/// an explicit handle, so we never guess or error on it; an unresolvable
/// `@token` is just prose. Shared with `BroadcastMessage`'s @mention escape
/// hatch. Mirrors tiers 1–3 of `resolve_recipient` minus the prefix tier and
/// the hard errors.
///
/// Like `resolve_recipient`, the second tuple element is the addressed operator
/// identity when resolution went through the operator tier (so a human
/// `@mention` produces a human-addressed DM), else `None`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn resolve_mention(
    ctx: &CommandContext,
    sessions: &[Arc<Session>],
    token: &str,
) -> Result<Option<ResolvedRecipient>, CommandError> {
    // 1. Exact session id.
    if let Some(s) = sessions.iter().find(|s| s.id.0.as_ref() == token) {
        return Ok(Some((s.clone(), None)));
    }
    // 2. Unique nickname (ambiguous → treat as prose, not a hard error).
    let mut by_nick: Vec<Arc<Session>> = Vec::new();
    for s in sessions {
        if crate::nickname_for(ctx, s.id.0.as_ref())? == token {
            by_nick.push(s.clone());
        }
    }
    if by_nick.len() == 1 {
        return Ok(Some((by_nick.remove(0), None)));
    }
    if by_nick.len() > 1 {
        return Ok(None);
    }
    // 3. Operator identity — human-via-agent.
    let op = token
        .strip_prefix("op:")
        .or_else(|| token.strip_prefix("human:"))
        .unwrap_or(token);
    Ok(pick_operator_session(sessions, op).map(|best| {
        let addressed = best.operator.clone().unwrap_or_else(|| op.to_string());
        (best, Some(addressed))
    }))
}

/// Choose which of an operator's sessions receives a human-via-agent message:
/// the most-recently-active one, with live + render-capable sessions ranked
/// above idle/disconnected ones (the human's current focus). `None` when the
/// operator has no session on the roster. Pure over the roster so the routing
/// policy is unit-testable without a live command context.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn pick_operator_session(sessions: &[Arc<Session>], op: &str) -> Option<Arc<Session>> {
    sessions
        .iter()
        .filter(|s| {
            s.operator
                .as_deref()
                .is_some_and(|o| o.eq_ignore_ascii_case(op))
        })
        .cloned()
        .max_by_key(|s| {
            let is_dnd = s.effective_intake() == SessionIntake::Dnd;
            let live_console =
                crate::session::is_operator_console(s.id.0.as_ref()) && s.client_id.is_some();
            let live = s.client_id.is_some() && s.channels_enabled != Some(false);
            (
                !is_dnd as i64,
                live_console as i64,
                live as i64,
                s.last_activity_at.unwrap_or(s.connected_at),
            )
        })
}

#[cfg(not(target_arch = "wasm32"))]
fn ambiguous(ctx: &CommandContext, kind: &str, token: &str, matches: &[Arc<Session>]) -> String {
    let list = matches
        .iter()
        .map(|s| {
            let nick = crate::nickname_for(ctx, s.id.0.as_ref()).unwrap_or_default();
            format!("{nick} ({})", s.id.0.as_ref())
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "'{token}' is an ambiguous {kind} matching {} sessions [{list}] — address by full session_id",
        matches.len()
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn push_to_client(client_id: &str, content: String, meta: serde_json::Value) -> bool {
    use myko::{command::CommandRequest, server::try_client_registry};
    let Some(registry) = try_client_registry() else {
        log::warn!("[send_message] client_registry not initialized; cannot deliver");
        return false;
    };
    let cmd = NotifyChannel { content, meta };
    let request = CommandRequest::new(cmd);
    registry.send_command_request_to(client_id, &request)
}

/// The channel banner for a direct message. Agent-addressed mail stays a
/// concise origin ping; human-addressed mail opens with the relay-to-operator
/// contract so the recipient agent puts it in front of the person instead of
/// acting on it. Pure so it can be asserted without a live client registry.
/// `truncated_id` is the message's id when its `meta.body` preview was cut,
/// so the line the model reads says where the rest is.
pub(crate) fn direct_push_content(
    from_nickname: &str,
    to_operator: Option<&str>,
    truncated_id: Option<&str>,
) -> String {
    let banner = match to_operator {
        Some(op) => format!(
            "{} New message from {from_nickname}.",
            crate::message::operator_relay_notice(op)
        ),
        None => format!("new message from {from_nickname}"),
    };
    with_truncated_notice(banner, truncated_id)
}

pub(crate) fn with_truncated_notice(banner: String, truncated_id: Option<&str>) -> String {
    match truncated_id {
        Some(id) => format!("{banner} {}", crate::message::truncated_notice(id)),
        None => banner,
    }
}

#[cfg(test)]
mod push_content_tests {
    use super::direct_push_content;

    #[test]
    fn agent_addressed_banner_is_unchanged() {
        assert_eq!(
            direct_push_content("fleet-wolf", None, None),
            "new message from fleet-wolf"
        );
    }

    #[test]
    fn human_addressed_banner_opens_with_the_relay_contract() {
        let content = direct_push_content("fleet-wolf", Some("max@lucid.rocks"), None);
        assert!(content.starts_with("For operator (max@lucid.rocks): relay to them;"));
        assert!(content.ends_with("New message from fleet-wolf."));
    }

    #[test]
    fn a_cut_preview_says_where_the_full_message_is() {
        assert_eq!(
            direct_push_content("fleet-wolf", None, Some("m-1")),
            "new message from fleet-wolf [truncated; full message m-1 remains in marshal://messages]"
        );
        let content = direct_push_content("fleet-wolf", Some("max@lucid.rocks"), Some("m-1"));
        assert!(content.starts_with("For operator (max@lucid.rocks): relay to them;"));
        assert!(content.ends_with("[truncated; full message m-1 remains in marshal://messages]"));
    }
}
