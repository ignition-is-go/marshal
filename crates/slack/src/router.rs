use std::collections::HashSet;

use marshal_entities::{Message, Session};

use crate::ledger::LedgerState;
use crate::roles::{RoleCatalog, RoleSpec};

pub const SLACK_BODY_MAX_CHARS: usize = 3_800;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboundSlackAction {
    Ignore,
    ReplyHelp {
        channel: String,
        thread_ts: Option<String>,
    },
    ReplyRoster {
        channel: String,
        thread_ts: Option<String>,
    },
    PostSlackReply {
        channel: String,
        thread_ts: Option<String>,
        text: String,
    },
    DirectMessage {
        target: String,
        sender_label: String,
        body: String,
        thread_id: String,
        reply_to: Option<String>,
        channel: String,
        message_ts: String,
        thread_ts: String,
        bind_owner: bool,
    },
    DispatchRole {
        slack_channel: String,
        slack_ts: String,
        slack_thread_ts: String,
        role: String,
        body: String,
        sender_label: String,
        operator_email: Option<String>,
    },
    TriageGoal {
        slack_channel: String,
        slack_ts: String,
        slack_thread_ts: String,
        body: String,
        sender_label: String,
        operator_email: Option<String>,
    },
    BroadcastRoom {
        room_name: String,
        sender_label: String,
        body: String,
        thread_id: String,
        channel: String,
        message_ts: String,
        thread_ts: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutboundSlackAction {
    Skip,
    SendOperatorDm {
        operator_email: String,
        thread_id: Option<String>,
        formatted_text: String,
        from_session_id: String,
        marshal_message_id: String,
    },
    ReplyTrackedThread {
        slack_channel: String,
        slack_thread_ts: String,
        formatted_text: String,
        marshal_message_id: String,
    },
    PostChannelRoom {
        slack_channel: String,
        formatted_text: String,
        marshal_message_id: String,
    },
}

pub struct SlackIncomingEvent<'a> {
    pub bot_user_id: &'a str,
    pub event_type: &'a str,
    pub user: Option<&'a str>,
    pub bot_id: Option<&'a str>,
    pub subtype: Option<&'a str>,
    pub text: &'a str,
    pub channel: &'a str,
    pub channel_type: Option<&'a str>,
    pub ts: &'a str,
    pub thread_ts: Option<&'a str>,
    pub is_mention: bool,
}

pub fn strip_bot_mention<'a>(text: &'a str, bot_user_id: &str) -> &'a str {
    let mention = format!("<@{}>", bot_user_id);
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix(&mention) {
        rest.trim_start_matches(':').trim()
    } else {
        trimmed
    }
}

pub fn parse_target_and_body(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim();
    if !trimmed.starts_with('@') {
        return None;
    }
    let rest = &trimmed[1..];
    let mut parts = rest.splitn(2, |c: char| c.is_whitespace());
    let target = parts.next()?.trim();
    let body = parts.next()?.trim();
    if target.is_empty() || body.is_empty() {
        return None;
    }
    Some((target, body))
}

pub fn parse_role_and_body<'a>(
    text: &'a str,
    catalog: &'a RoleCatalog,
) -> Option<(&'a str, &'a RoleSpec, &'a str)> {
    let trimmed = text.trim();
    let mut parts = trimmed.splitn(2, |c: char| c.is_whitespace());
    let first = parts.next()?.trim();
    let rest = parts.next().map(|s| s.trim()).unwrap_or("");
    if let Some(spec) = catalog.get_role(first) {
        Some((first, spec, rest))
    } else {
        None
    }
}

pub fn route_inbound_slack(
    event: &SlackIncomingEvent<'_>,
    sender_label: &str,
    operator_email: Option<&str>,
    allowed_channels: &HashSet<String>,
    ledger: &LedgerState,
    room_prefix: &str,
    catalog: &RoleCatalog,
) -> InboundSlackAction {
    if event.bot_id.is_some() || event.subtype.is_some() {
        return InboundSlackAction::Ignore;
    }
    if let Some(user) = event.user
        && user == event.bot_user_id
    {
        return InboundSlackAction::Ignore;
    }

    let is_dm = event.channel_type == Some("im") || event.channel.starts_with('D');
    if !is_dm && !allowed_channels.contains(event.channel) {
        return InboundSlackAction::Ignore;
    }

    let raw_text = event.text.trim();
    let stripped = strip_bot_mention(raw_text, event.bot_user_id);
    let had_mention =
        event.is_mention || raw_text.starts_with(&format!("<@{}>", event.bot_user_id));

    let effective_thread_ts = event.thread_ts.unwrap_or(event.ts);
    let thread_id = format!("slack:{}:{}", event.channel, effective_thread_ts);

    let existing_thread = ledger.lookup_slack_thread(event.channel, effective_thread_ts);

    // Owned thread follow-ups bypass triage and route directly via ledger lookup!
    if let Some(thread) = existing_thread
        && let Some(ref owner) = thread.owner_session_id
    {
        if stripped.eq_ignore_ascii_case("roster") {
            return InboundSlackAction::ReplyRoster {
                channel: event.channel.to_string(),
                thread_ts: Some(effective_thread_ts.to_string()),
            };
        }
        if stripped.eq_ignore_ascii_case("roles") {
            return InboundSlackAction::PostSlackReply {
                channel: event.channel.to_string(),
                thread_ts: Some(effective_thread_ts.to_string()),
                text: catalog.format_roles(),
            };
        }
        if stripped.eq_ignore_ascii_case("help") {
            return InboundSlackAction::ReplyHelp {
                channel: event.channel.to_string(),
                thread_ts: Some(effective_thread_ts.to_string()),
            };
        }
        if let Some((target, body)) = parse_target_and_body(stripped) {
            return InboundSlackAction::DirectMessage {
                target: target.to_string(),
                sender_label: sender_label.to_string(),
                body: body.to_string(),
                thread_id,
                reply_to: thread.last_marshal_message_id.clone(),
                channel: event.channel.to_string(),
                message_ts: event.ts.to_string(),
                thread_ts: effective_thread_ts.to_string(),
                bind_owner: true,
            };
        }
        return InboundSlackAction::DirectMessage {
            target: owner.clone(),
            sender_label: sender_label.to_string(),
            body: stripped.to_string(),
            thread_id,
            reply_to: thread.last_marshal_message_id.clone(),
            channel: event.channel.to_string(),
            message_ts: event.ts.to_string(),
            thread_ts: effective_thread_ts.to_string(),
            bind_owner: false,
        };
    }

    if is_dm || had_mention {
        if stripped.eq_ignore_ascii_case("roster") {
            return InboundSlackAction::ReplyRoster {
                channel: event.channel.to_string(),
                thread_ts: Some(effective_thread_ts.to_string()),
            };
        }
        if stripped.eq_ignore_ascii_case("roles") {
            return InboundSlackAction::PostSlackReply {
                channel: event.channel.to_string(),
                thread_ts: Some(effective_thread_ts.to_string()),
                text: catalog.format_roles(),
            };
        }
        if stripped.eq_ignore_ascii_case("help") || stripped.is_empty() {
            return InboundSlackAction::ReplyHelp {
                channel: event.channel.to_string(),
                thread_ts: Some(effective_thread_ts.to_string()),
            };
        }
        if let Some((target, body)) = parse_target_and_body(stripped) {
            return InboundSlackAction::DirectMessage {
                target: target.to_string(),
                sender_label: sender_label.to_string(),
                body: body.to_string(),
                thread_id,
                reply_to: existing_thread.and_then(|t| t.last_marshal_message_id.clone()),
                channel: event.channel.to_string(),
                message_ts: event.ts.to_string(),
                thread_ts: effective_thread_ts.to_string(),
                bind_owner: true,
            };
        }

        // Direct role entry point: <role> <body>
        if let Some((_, spec, body)) = parse_role_and_body(stripped, catalog) {
            return InboundSlackAction::DispatchRole {
                slack_channel: event.channel.to_string(),
                slack_ts: event.ts.to_string(),
                slack_thread_ts: effective_thread_ts.to_string(),
                role: spec.name.clone(),
                body: body.to_string(),
                sender_label: sender_label.to_string(),
                operator_email: operator_email.map(|s| s.to_string()),
            };
        }

        // Bare @Pulse <body> (or bare DM in unowned thread):
        // 1. Channel default role
        if let Some(default_role_key) = catalog.channel_defaults.get(event.channel)
            && let Some(spec) = catalog.get_role(default_role_key)
        {
            return InboundSlackAction::DispatchRole {
                slack_channel: event.channel.to_string(),
                slack_ts: event.ts.to_string(),
                slack_thread_ts: effective_thread_ts.to_string(),
                role: spec.name.clone(),
                body: stripped.to_string(),
                sender_label: sender_label.to_string(),
                operator_email: operator_email.map(|s| s.to_string()),
            };
        }

        // 2. Triage goal
        if catalog.coordinator.is_some() || !catalog.roles.is_empty() {
            return InboundSlackAction::TriageGoal {
                slack_channel: event.channel.to_string(),
                slack_ts: event.ts.to_string(),
                slack_thread_ts: effective_thread_ts.to_string(),
                body: stripped.to_string(),
                sender_label: sender_label.to_string(),
                operator_email: operator_email.map(|s| s.to_string()),
            };
        }

        if is_dm {
            return InboundSlackAction::ReplyHelp {
                channel: event.channel.to_string(),
                thread_ts: Some(effective_thread_ts.to_string()),
            };
        }

        let room_name = ledger
            .channels
            .get(event.channel)
            .map(|c| c.room_name.clone())
            .unwrap_or_else(|| format!("{}{}", room_prefix, event.channel));

        return InboundSlackAction::BroadcastRoom {
            room_name,
            sender_label: sender_label.to_string(),
            body: stripped.to_string(),
            thread_id,
            channel: event.channel.to_string(),
            message_ts: event.ts.to_string(),
            thread_ts: effective_thread_ts.to_string(),
        };
    }

    InboundSlackAction::Ignore
}

pub fn route_outbound_marshal(
    message: &Message,
    bridge_session_id: &str,
    started_at: i64,
    ledger: &mut LedgerState,
    sender_session: Option<&Session>,
    sender_nickname: &str,
) -> OutboundSlackAction {
    let msg_id = message.id.0.as_ref();
    let from_id = message.from_session_id.0.as_ref();

    if from_id == bridge_session_id {
        return OutboundSlackAction::Skip;
    }

    let is_direct_to_bridge = message
        .to_session_id
        .as_ref()
        .map(|s| s.0.as_ref() == bridge_session_id)
        .unwrap_or(false);

    if message.sent_at < started_at && !is_direct_to_bridge {
        return OutboundSlackAction::Skip;
    }

    if !ledger.mark_relayed(msg_id) {
        return OutboundSlackAction::Skip;
    }

    let formatted_text = format_outbound_text(sender_nickname, sender_session, &message.body);

    if let Some(ref op_email) = message.to_operator {
        return OutboundSlackAction::SendOperatorDm {
            operator_email: op_email.clone(),
            thread_id: message.thread_id.clone(),
            formatted_text,
            from_session_id: from_id.to_string(),
            marshal_message_id: msg_id.to_string(),
        };
    }

    if let Some(ref tid) = message.thread_id
        && let Some((slack_channel, slack_thread_ts)) = ledger.lookup_marshal_thread(tid)
    {
        let ch = slack_channel.to_string();
        let ts = slack_thread_ts.to_string();
        if let Some(tb) = ledger.lookup_slack_thread_mut(&ch, &ts) {
            tb.last_marshal_message_id = Some(msg_id.to_string());
        }
        return OutboundSlackAction::ReplyTrackedThread {
            slack_channel: ch,
            slack_thread_ts: ts,
            formatted_text,
            marshal_message_id: msg_id.to_string(),
        };
    }

    if let Some(ref room_id) = message.to_room_id {
        for (ch, binding) in &ledger.channels {
            if binding.room_id == room_id.0.as_ref() {
                return OutboundSlackAction::PostChannelRoom {
                    slack_channel: ch.clone(),
                    formatted_text,
                    marshal_message_id: msg_id.to_string(),
                };
            }
        }
    }

    if is_direct_to_bridge {
        for (key, thread) in &ledger.threads {
            if thread.owner_session_id.as_deref() == Some(from_id)
                && let Some((ch, ts)) = key.split_once(':')
            {
                return OutboundSlackAction::ReplyTrackedThread {
                    slack_channel: ch.to_string(),
                    slack_thread_ts: ts.to_string(),
                    formatted_text,
                    marshal_message_id: msg_id.to_string(),
                };
            }
        }
    }

    OutboundSlackAction::Skip
}

pub fn format_human_sender(sender_label: &str, body: &str) -> String {
    format!("[from {sender_label} via Slack] {body}")
}

pub fn format_outbound_text(nickname: &str, session: Option<&Session>, raw_body: &str) -> String {
    let mut header = format!("*{nickname}*");

    if let Some(sess) = session {
        let host_name = sess.host.as_ref().map(|h| h.name.as_str());
        let project_name = sess.project.as_deref();

        match (host_name, project_name) {
            (Some(h), Some(p)) => header.push_str(&format!(" ({h}/{p})")),
            (Some(h), None) => header.push_str(&format!(" ({h})")),
            (None, Some(p)) => header.push_str(&format!(" ({p})")),
            (None, None) => {}
        }

        if let Some(ref url) = sess.session_url {
            header.push_str(&format!(" <{url}|open session>"));
        }

        if let Some(ref levi) = sess.levi_task {
            header.push_str(&format!(" [levi:{levi}]"));
        }
    }

    let truncated_body = if raw_body.chars().count() > SLACK_BODY_MAX_CHARS {
        let preview: String = raw_body.chars().take(SLACK_BODY_MAX_CHARS).collect();
        format!("{preview}\n\n[truncated; full message in marshal://messages]")
    } else {
        raw_body.to_string()
    };

    format!("{header}\n{truncated_body}")
}

pub fn format_roster(
    sessions: &[Session],
    nicknames: &std::collections::HashMap<String, String>,
) -> String {
    if sessions.is_empty() {
        return "No active Marshal sessions found.".to_string();
    }

    let mut lines = Vec::new();
    lines.push("*Active Marshal Sessions:*".to_string());

    for s in sessions {
        let id_str = s.id.0.as_ref();
        let nick = nicknames.get(id_str).map(|s| s.as_str()).unwrap_or(id_str);

        let mut line = format!("• *{nick}* (`{id_str}`)");
        if let Some(ref kind) = s.kind {
            line.push_str(&format!(" [{kind}]"));
        }
        if let Some(ref host) = s.host {
            line.push_str(&format!(" host:{}", host.name));
        }
        if let Some(ref proj) = s.project {
            line.push_str(&format!(" proj:{proj}"));
        }
        line.push_str(&format!(" intake:{}", s.effective_intake().as_str()));

        if let Some(ref task) = s.current_task {
            line.push_str(&format!(" — _{task}_"));
        }
        if let Some(ref levi) = s.levi_task {
            line.push_str(&format!(" [levi:{levi}]"));
        }
        if let Some(ref url) = s.session_url {
            line.push_str(&format!(" <{url}|session>"));
        }

        lines.push(line);
    }

    lines.join("\n")
}

pub fn format_help(catalog: &RoleCatalog) -> String {
    let mut help = "*Pulse (Marshal Slack Bridge)*\n\
    • `@Pulse roster` or `/pulse roster`: List live active sessions\n\
    • `@Pulse roles` or `/pulse roles`: List configured specialist and coordinator roles\n\
    • `@Pulse help` or `/pulse help`: Show this help message\n\
    • `@Pulse <role> <task>` or `/pulse <role> <task>`: Dispatch work directly to a specialist role\n\
    • `@Pulse @<target> <message>`: Send a direct message to a session by nickname or ID\n\
    • Reply in an active agent thread to continue the conversation."
        .to_string();

    if catalog.coordinator.is_some() || !catalog.roles.is_empty() {
        help.push_str("\n\n");
        help.push_str(&catalog.format_roles());
    }

    help
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use marshal_entities::{DeliveryMode, MessageId, RoomId, SessionId};

    #[test]
    fn test_strip_bot_mention() {
        assert_eq!(strip_bot_mention("<@U123> roster", "U123"), "roster");
        assert_eq!(strip_bot_mention("<@U123>: help", "U123"), "help");
        assert_eq!(strip_bot_mention("<@U123> @alpha hi", "U123"), "@alpha hi");
        assert_eq!(strip_bot_mention("plain text", "U123"), "plain text");
    }

    #[test]
    fn test_parse_target_and_body() {
        assert_eq!(
            parse_target_and_body("@alpha hello there"),
            Some(("alpha", "hello there"))
        );
        assert_eq!(
            parse_target_and_body("@sess-1234 check this out"),
            Some(("sess-1234", "check this out"))
        );
        assert_eq!(parse_target_and_body("plain text"), None);
        assert_eq!(parse_target_and_body("@alone"), None);
    }

    #[test]
    fn test_inbound_ignore_bot_and_subtypes() {
        let allowed: HashSet<String> = ["C100".into()].into_iter().collect();
        let ledger = LedgerState::default();
        let catalog = RoleCatalog::default();

        let event = SlackIncomingEvent {
            bot_user_id: "UBOT",
            event_type: "message",
            user: Some("UBOT"),
            bot_id: None,
            subtype: None,
            text: "hello",
            channel: "C100",
            channel_type: Some("channel"),
            ts: "100.1",
            thread_ts: None,
            is_mention: false,
        };
        assert_eq!(
            route_inbound_slack(
                &event,
                "user@test.com",
                None,
                &allowed,
                &ledger,
                "slack-",
                &catalog
            ),
            InboundSlackAction::Ignore
        );

        let event_bot = SlackIncomingEvent {
            bot_user_id: "UBOT",
            event_type: "message",
            user: Some("UOTHER"),
            bot_id: Some("B123"),
            subtype: None,
            text: "hello",
            channel: "C100",
            channel_type: Some("channel"),
            ts: "100.1",
            thread_ts: None,
            is_mention: false,
        };
        assert_eq!(
            route_inbound_slack(
                &event_bot,
                "user@test.com",
                None,
                &allowed,
                &ledger,
                "slack-",
                &catalog
            ),
            InboundSlackAction::Ignore
        );
    }

    #[test]
    fn test_inbound_unmentioned_public_channel_ignored() {
        let allowed: HashSet<String> = ["C100".into()].into_iter().collect();
        let ledger = LedgerState::default();
        let catalog = RoleCatalog::default();

        let event = SlackIncomingEvent {
            bot_user_id: "UBOT",
            event_type: "message",
            user: Some("UUSER"),
            bot_id: None,
            subtype: None,
            text: "normal chatter between humans",
            channel: "C100",
            channel_type: Some("channel"),
            ts: "100.1",
            thread_ts: None,
            is_mention: false,
        };
        assert_eq!(
            route_inbound_slack(
                &event,
                "user@test.com",
                None,
                &allowed,
                &ledger,
                "slack-",
                &catalog
            ),
            InboundSlackAction::Ignore
        );
    }

    #[test]
    fn test_inbound_mention_roster_and_direct() {
        let allowed: HashSet<String> = ["C100".into()].into_iter().collect();
        let ledger = LedgerState::default();
        let catalog = RoleCatalog::default();

        let event_roster = SlackIncomingEvent {
            bot_user_id: "UBOT",
            event_type: "app_mention",
            user: Some("UUSER"),
            bot_id: None,
            subtype: None,
            text: "<@UBOT> roster",
            channel: "C100",
            channel_type: Some("channel"),
            ts: "100.1",
            thread_ts: None,
            is_mention: true,
        };
        assert_eq!(
            route_inbound_slack(
                &event_roster,
                "user@test.com",
                None,
                &allowed,
                &ledger,
                "slack-",
                &catalog
            ),
            InboundSlackAction::ReplyRoster {
                channel: "C100".into(),
                thread_ts: Some("100.1".into()),
            }
        );

        let event_direct = SlackIncomingEvent {
            bot_user_id: "UBOT",
            event_type: "app_mention",
            user: Some("UUSER"),
            bot_id: None,
            subtype: None,
            text: "<@UBOT> @alpha please run tests",
            channel: "C100",
            channel_type: Some("channel"),
            ts: "100.2",
            thread_ts: None,
            is_mention: true,
        };
        assert_eq!(
            route_inbound_slack(
                &event_direct,
                "user@test.com",
                None,
                &allowed,
                &ledger,
                "slack-",
                &catalog
            ),
            InboundSlackAction::DirectMessage {
                target: "alpha".into(),
                sender_label: "user@test.com".into(),
                body: "please run tests".into(),
                thread_id: "slack:C100:100.2".into(),
                reply_to: None,
                channel: "C100".into(),
                message_ts: "100.2".into(),
                thread_ts: "100.2".into(),
                bind_owner: true,
            }
        );
    }

    #[test]
    fn test_inbound_owned_thread_followup() {
        let allowed: HashSet<String> = ["C100".into()].into_iter().collect();
        let mut ledger = LedgerState::default();
        let catalog = RoleCatalog::default();
        ledger.bind_thread(
            "C100".into(),
            "100.2".into(),
            "slack:C100:100.2".into(),
            Some("sess-alpha".into()),
            false,
            None,
        );

        let event_followup = SlackIncomingEvent {
            bot_user_id: "UBOT",
            event_type: "message",
            user: Some("UUSER"),
            bot_id: None,
            subtype: None,
            text: "here is more detail",
            channel: "C100",
            channel_type: Some("channel"),
            ts: "100.3",
            thread_ts: Some("100.2"),
            is_mention: false,
        };
        assert_eq!(
            route_inbound_slack(
                &event_followup,
                "user@test.com",
                None,
                &allowed,
                &ledger,
                "slack-",
                &catalog
            ),
            InboundSlackAction::DirectMessage {
                target: "sess-alpha".into(),
                sender_label: "user@test.com".into(),
                body: "here is more detail".into(),
                thread_id: "slack:C100:100.2".into(),
                reply_to: None,
                channel: "C100".into(),
                message_ts: "100.3".into(),
                thread_ts: "100.2".into(),
                bind_owner: false,
            }
        );
    }

    #[test]
    fn test_inbound_roles_and_dispatch() {
        use crate::roles::RoleTarget;
        use std::collections::BTreeMap;

        let allowed: HashSet<String> = ["C100".into(), "C_DEV".into()].into_iter().collect();
        let ledger = LedgerState::default();

        let mut roles = BTreeMap::new();
        roles.insert(
            "infra".into(),
            RoleSpec {
                name: "infra".into(),
                description: "Infrastructure automation".into(),
                display_name: Some("Pulse · Infra".into()),
                icon_emoji: Some(":wrench:".into()),
                target: RoleTarget::OpenSession {
                    match_project: None,
                    match_host: None,
                    match_nickname: None,
                },
            },
        );

        let coordinator = Some(RoleSpec {
            name: "coordinator".into(),
            description: "Thread coordinator".into(),
            display_name: Some("Pulse Coordinator".into()),
            icon_emoji: Some(":brain:".into()),
            target: RoleTarget::OpenSession {
                match_project: None,
                match_host: None,
                match_nickname: None,
            },
        });

        let mut channel_defaults = std::collections::HashMap::new();
        channel_defaults.insert("C_DEV".into(), "infra".into());

        let catalog = RoleCatalog {
            coordinator,
            roles,
            channel_defaults,
        };

        // 1. "@Pulse roles"
        let event_roles = SlackIncomingEvent {
            bot_user_id: "UBOT",
            event_type: "app_mention",
            user: Some("UUSER"),
            bot_id: None,
            subtype: None,
            text: "<@UBOT> roles",
            channel: "C100",
            channel_type: Some("channel"),
            ts: "100.1",
            thread_ts: None,
            is_mention: true,
        };
        assert_eq!(
            route_inbound_slack(
                &event_roles,
                "user@test.com",
                None,
                &allowed,
                &ledger,
                "slack-",
                &catalog
            ),
            InboundSlackAction::PostSlackReply {
                channel: "C100".into(),
                thread_ts: Some("100.1".into()),
                text: catalog.format_roles(),
            }
        );

        // 2. Direct role call: "@Pulse infra restart staging"
        let event_role_call = SlackIncomingEvent {
            bot_user_id: "UBOT",
            event_type: "app_mention",
            user: Some("UUSER"),
            bot_id: None,
            subtype: None,
            text: "<@UBOT> infra restart staging",
            channel: "C100",
            channel_type: Some("channel"),
            ts: "100.2",
            thread_ts: None,
            is_mention: true,
        };
        assert_eq!(
            route_inbound_slack(
                &event_role_call,
                "user@test.com",
                Some("operator@test.com"),
                &allowed,
                &ledger,
                "slack-",
                &catalog
            ),
            InboundSlackAction::DispatchRole {
                slack_channel: "C100".into(),
                slack_ts: "100.2".into(),
                slack_thread_ts: "100.2".into(),
                role: "infra".into(),
                body: "restart staging".into(),
                sender_label: "user@test.com".into(),
                operator_email: Some("operator@test.com".into()),
            }
        );

        // 3. Channel default role in C_DEV: "@Pulse please help"
        let event_channel_default = SlackIncomingEvent {
            bot_user_id: "UBOT",
            event_type: "app_mention",
            user: Some("UUSER"),
            bot_id: None,
            subtype: None,
            text: "<@UBOT> please help",
            channel: "C_DEV",
            channel_type: Some("channel"),
            ts: "100.3",
            thread_ts: None,
            is_mention: true,
        };
        assert_eq!(
            route_inbound_slack(
                &event_channel_default,
                "user@test.com",
                Some("operator@test.com"),
                &allowed,
                &ledger,
                "slack-",
                &catalog
            ),
            InboundSlackAction::DispatchRole {
                slack_channel: "C_DEV".into(),
                slack_ts: "100.3".into(),
                slack_thread_ts: "100.3".into(),
                role: "infra".into(),
                body: "please help".into(),
                sender_label: "user@test.com".into(),
                operator_email: Some("operator@test.com".into()),
            }
        );

        // 4. Open-ended goal in C100 (no channel default): "@Pulse fix HRLV stalls" -> TriageGoal
        let event_triage = SlackIncomingEvent {
            bot_user_id: "UBOT",
            event_type: "app_mention",
            user: Some("UUSER"),
            bot_id: None,
            subtype: None,
            text: "<@UBOT> fix HRLV stalls",
            channel: "C100",
            channel_type: Some("channel"),
            ts: "100.4",
            thread_ts: None,
            is_mention: true,
        };
        assert_eq!(
            route_inbound_slack(
                &event_triage,
                "user@test.com",
                Some("operator@test.com"),
                &allowed,
                &ledger,
                "slack-",
                &catalog
            ),
            InboundSlackAction::TriageGoal {
                slack_channel: "C100".into(),
                slack_ts: "100.4".into(),
                slack_thread_ts: "100.4".into(),
                body: "fix HRLV stalls".into(),
                sender_label: "user@test.com".into(),
                operator_email: Some("operator@test.com".into()),
            }
        );

        // 5. Help formatting includes catalog
        let help_text = format_help(&catalog);
        assert!(help_text.contains("roles"));
        assert!(help_text.contains("<role> <task>"));
        assert!(help_text.contains("Pulse · Infra"));
    }

    #[test]
    fn test_outbound_routing() {
        let mut ledger = LedgerState::default();
        ledger.bind_channel("C100".into(), "room-slack-c100".into(), "slack-c100".into());
        ledger.bind_thread(
            "C100".into(),
            "100.2".into(),
            "slack:C100:100.2".into(),
            Some("sess-alpha".into()),
            false,
            None,
        );

        let msg_operator = Message {
            id: MessageId(Arc::from("msg-1")),
            from_session_id: SessionId(Arc::from("sess-alpha")),
            to_session_id: None,
            to_room_id: None,
            to_operator: Some("operator@test.com".into()),
            response_required: false,
            delivery: DeliveryMode::Interrupt,
            thread_id: None,
            reply_to: None,
            body: "Attention needed".into(),
            sent_at: 1000,
        };

        let action = route_outbound_marshal(
            &msg_operator,
            "marshal-slack",
            500,
            &mut ledger,
            None,
            "alpha",
        );
        match action {
            OutboundSlackAction::SendOperatorDm {
                operator_email,
                from_session_id,
                ..
            } => {
                assert_eq!(operator_email, "operator@test.com");
                assert_eq!(from_session_id, "sess-alpha");
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // Deduplication test: same message again should Skip
        let dup = route_outbound_marshal(
            &msg_operator,
            "marshal-slack",
            500,
            &mut ledger,
            None,
            "alpha",
        );
        assert_eq!(dup, OutboundSlackAction::Skip);

        // Thread reply
        let msg_thread = Message {
            id: MessageId(Arc::from("msg-2")),
            from_session_id: SessionId(Arc::from("sess-alpha")),
            to_session_id: None,
            to_room_id: None,
            to_operator: None,
            response_required: false,
            delivery: DeliveryMode::Interrupt,
            thread_id: Some("slack:C100:100.2".into()),
            reply_to: None,
            body: "Work complete".into(),
            sent_at: 1100,
        };
        let action = route_outbound_marshal(
            &msg_thread,
            "marshal-slack",
            500,
            &mut ledger,
            None,
            "alpha",
        );
        match action {
            OutboundSlackAction::ReplyTrackedThread {
                slack_channel,
                slack_thread_ts,
                ..
            } => {
                assert_eq!(slack_channel, "C100");
                assert_eq!(slack_thread_ts, "100.2");
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // Channel broadcast
        let msg_room = Message {
            id: MessageId(Arc::from("msg-3")),
            from_session_id: SessionId(Arc::from("sess-alpha")),
            to_session_id: None,
            to_room_id: Some(RoomId(Arc::from("room-slack-c100"))),
            to_operator: None,
            response_required: false,
            delivery: DeliveryMode::Interrupt,
            thread_id: None,
            reply_to: None,
            body: "Broadcast announcement".into(),
            sent_at: 1200,
        };
        let action =
            route_outbound_marshal(&msg_room, "marshal-slack", 500, &mut ledger, None, "alpha");
        match action {
            OutboundSlackAction::PostChannelRoom { slack_channel, .. } => {
                assert_eq!(slack_channel, "C100");
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn test_format_outbound_text_truncation() {
        let long_body = "x".repeat(4000);
        let formatted = format_outbound_text("bot", None, &long_body);
        assert!(formatted.contains("[truncated; full message in marshal://messages]"));
        assert!(formatted.len() < 4200);
    }
}
