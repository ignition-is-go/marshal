//! `ReadMessages` — server-side history fetch with composable filters.
//!
//! After-the-fact only: backlog, history, recap, catch-up after
//! disconnect, bulk-ack flows. Live notifications still flow through
//! `notifications/claude/channel` as messages arrive; clients don't
//! poll this to listen.
//!
//! Filters AND together. Server applies visibility checks first so
//! crafted filters can't leak unauthorised content. `mark_read` writes
//! `MessageRead` rows for the fetched set in the same transaction;
//! idempotent if the row already exists.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    myko_command,
    prelude::RequestScoped as _,
};
use serde::{Deserialize, Serialize};

use crate::{
    GetSessionNicknamesByIds, MessageParticipant, SessionNickname, SessionNicknameId,
    intake::DeliveryMode,
    message::{GetAllMessages, Message, MessageId},
    message_read::{GetAllMessageReads, MessageRead},
    room::{GetAllRooms, Room, RoomId, RoomLookupError, resolve_room},
    room_member::{GetAllRoomMembers, RoomMember},
    session::{GetAllSessions, Session, SessionId, resolve_caller},
};

#[myko_command(ReadMessagesResult)]
#[myko_public]
pub struct ReadMessages {
    /// Filter to messages addressed to a room ID or unambiguous display label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<RoomId>,

    /// Filter to messages from this sender (`from_session_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<SessionId>,

    /// Filter to messages addressed to this session_id (direct only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_session: Option<SessionId>,

    /// Restrict to messages addressed to me (direct OR via room
    /// membership). Combine with `unread` for the classic inbox view.
    #[serde(default)]
    pub inbox: bool,

    /// Restrict to messages I sent.
    #[serde(default)]
    pub sent: bool,

    /// Restrict to messages I haven't acked yet (no `MessageRead` row
    /// for me).
    #[serde(default)]
    pub unread: bool,

    /// Filter messages by thread conversation ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,

    /// `sent_at >= since` (millis). Useful for incremental catch-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,

    /// Cap on returned messages (default 50, max 500).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,

    /// Self-identified caller — whose inbox/sent view this is — for
    /// connectionless paths (HTTP-MCP agents, the daemon's `/hook/*`
    /// handlers reading on a session's behalf). WS shim callers omit it
    /// and the caller is derived from the connection. See `resolve_caller`.
    #[serde(default, rename = "asSession", skip_serializing_if = "Option::is_none")]
    pub as_session: Option<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct ReadMessagesResult {
    pub messages: Vec<MessageView>,
    /// Number of messages that matched the filters before `limit`
    /// truncation — useful for "showing N of M" UX.
    pub total_matched: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct MessageView {
    pub message_id: MessageId,
    pub from_session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_participant: Option<MessageParticipant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_session_id: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_room_id: Option<RoomId>,
    /// Set when the message was addressed to a human via their operator
    /// identity (see `Message::to_operator`) — the recipient agent surfaces
    /// these to its operator rather than treating them as peer chatter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_operator: Option<String>,
    #[serde(default)]
    pub response_required: bool,
    #[serde(default)]
    pub delivery: DeliveryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<MessageId>,

    pub body: String,
    pub sent_at: i64,
    pub read_by_me: bool,
}

const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 500;

impl CommandHandler for ReadMessages {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<Self::Result, CommandError> {
        unreachable!("ReadMessages::execute is server-only");
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<Self::Result, CommandError> {
        let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
        let me = resolve_caller(&ctx, &sessions, self.as_session.as_ref())?;

        let room_filter = match self.room {
            Some(reference) => {
                let rooms: Vec<Arc<Room>> = ctx.exec_query(GetAllRooms {})?;
                let id = match resolve_room(&rooms, reference.0.as_ref()) {
                    Ok(room) => room.id.clone(),
                    // Keep the original ID filter when room lookup finds no match.
                    Err(RoomLookupError::Unknown) => reference,
                    Err(error @ RoomLookupError::Ambiguous) => {
                        return Err(CommandError {
                            tx: ctx.tx().to_string(),
                            command_id: ctx.command_id.to_string(),
                            message: error.message().to_string(),
                        });
                    }
                };
                Some(id)
            }
            None => None,
        };

        let messages: Vec<Arc<Message>> = ctx.exec_query(GetAllMessages {})?;
        let memberships: Vec<Arc<RoomMember>> = ctx.exec_query(GetAllRoomMembers {})?;
        let reads: Vec<Arc<MessageRead>> = ctx.exec_query(GetAllMessageReads {})?;

        // Fast lookups for membership + read state.
        let my_rooms: std::collections::HashSet<RoomId> = memberships
            .iter()
            .filter(|m| m.session_id == me.id)
            .map(|m| m.room_id.clone())
            .collect();
        let my_join_times: std::collections::HashMap<RoomId, i64> = memberships
            .iter()
            .filter(|m| m.session_id == me.id)
            .map(|m| (m.room_id.clone(), m.joined_at))
            .collect();
        let my_reads: std::collections::HashSet<MessageId> = reads
            .iter()
            .filter(|r| r.session_id == me.id)
            .map(|r| r.message_id.clone())
            .collect();

        let limit = self
            .limit
            .map(|n| n.min(MAX_LIMIT))
            .unwrap_or(DEFAULT_LIMIT);

        // Visibility + filter pipeline.
        let visible: Vec<&Arc<Message>> = messages
            .iter()
            .filter(|m| {
                // Visibility: I sent it OR I'm direct recipient OR
                // I'm a current member of the room and joined before
                // it was sent.
                let is_sender = m.from_session_id == me.id;
                let is_direct_recipient = m.to_session_id.as_ref() == Some(&me.id);
                let is_room_member = m
                    .to_room_id
                    .as_ref()
                    .map(|r| my_rooms.contains(r) && joined_before(my_join_times.get(r), m.sent_at))
                    .unwrap_or(false);
                is_sender || is_direct_recipient || is_room_member
            })
            // Apply user filters (AND).
            .filter(|m| match &room_filter {
                Some(rid) => m.to_room_id.as_ref() == Some(rid),
                None => true,
            })
            .filter(|m| match &self.from {
                Some(s) => &m.from_session_id == s,
                None => true,
            })
            .filter(|m| match &self.to_session {
                Some(s) => m.to_session_id.as_ref() == Some(s),
                None => true,
            })
            .filter(|m| !self.inbox || is_addressed_to_me(m, &me.id, &my_rooms))
            .filter(|m| !self.sent || m.from_session_id == me.id)
            .filter(|m| !self.unread || !my_reads.contains(&m.id))
            .filter(|m| match &self.thread_id {
                Some(tid) => m.thread_id.as_deref() == Some(tid.as_str()),
                None => true,
            })
            .filter(|m| match self.since {
                Some(since) => m.sent_at >= since,
                None => true,
            })
            .collect();

        let total_matched = visible.len() as u32;

        // Newest-first; truncate to `limit`.
        let mut sorted: Vec<&Arc<Message>> = visible.into_iter().collect();
        sorted.sort_by_key(|m| std::cmp::Reverse(m.sent_at));
        sorted.truncate(limit as usize);

        let mut sender_ids = HashSet::new();
        let nickname_ids = sorted
            .iter()
            .filter(|message| sender_ids.insert(message.from_session_id.0.as_ref()))
            .map(|message| SessionNicknameId(message.from_session_id.0.clone()))
            .collect::<Vec<_>>();
        let session_reports: HashMap<_, _> = sessions
            .iter()
            .filter(|session| sender_ids.contains(session.id.0.as_ref()))
            .map(|session| (session.id.0.as_ref(), session.as_ref()))
            .collect();
        let nicknames: Vec<Arc<SessionNickname>> = if nickname_ids.is_empty() {
            Vec::new()
        } else {
            ctx.exec_query(GetSessionNicknamesByIds { ids: nickname_ids })
                .unwrap_or_default()
        };
        let nicknames: HashMap<_, _> = nicknames
            .iter()
            .map(|nickname| (nickname.id.0.as_ref(), nickname.nickname.as_str()))
            .collect();
        let views: Vec<MessageView> = sorted
            .iter()
            .map(|m| MessageView {
                message_id: m.id.clone(),
                from_session_id: m.from_session_id.clone(),
                from_participant: Some(MessageParticipant::from_report(
                    &m.from_session_id,
                    nicknames
                        .get(m.from_session_id.0.as_ref())
                        .map(|nickname| (*nickname).to_owned())
                        .unwrap_or_else(|| crate::nickname(m.from_session_id.0.as_ref())),
                    session_reports.get(m.from_session_id.0.as_ref()).copied(),
                )),
                to_session_id: m.to_session_id.clone(),
                to_room_id: m.to_room_id.clone(),
                to_operator: m.to_operator.clone(),
                response_required: m.response_required,
                delivery: m.delivery,
                thread_id: m.thread_id.clone(),
                reply_to: m.reply_to.clone(),
                body: m.body.clone(),
                sent_at: m.sent_at,
                read_by_me: my_reads.contains(&m.id),
            })
            .collect();

        Ok(ReadMessagesResult {
            messages: views,
            total_matched,
        })
    }
}

fn joined_before(joined_at: Option<&i64>, sent_at: i64) -> bool {
    joined_at.map(|j| *j <= sent_at).unwrap_or(false)
}

fn is_addressed_to_me(
    message: &Message,
    me: &SessionId,
    my_rooms: &std::collections::HashSet<RoomId>,
) -> bool {
    if message.to_session_id.as_ref() == Some(me) {
        return true;
    }
    if let Some(room) = &message.to_room_id
        && my_rooms.contains(room)
    {
        return true;
    }
    false
}
