use serde::{Deserialize, Serialize};

use crate::{Session, SessionId};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct MessageParticipant {
    pub session_id: String,
    pub nickname: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
}

impl MessageParticipant {
    pub fn from_report(id: &SessionId, nickname: String, report: Option<&Session>) -> Self {
        let report = report.filter(|report| &report.id == id);
        Self {
            session_id: id.0.to_string(),
            nickname,
            host: report
                .and_then(|session| session.host.as_ref())
                .and_then(|host| display_label(&host.name, "unknown")),
            operator: report
                .and_then(|session| session.operator.as_deref())
                .and_then(|operator| display_label(operator, "anonymous")),
        }
    }

    pub fn details(&self) -> String {
        let mut details = Vec::with_capacity(3);
        if let Some(host) = self
            .host
            .as_deref()
            .and_then(|s| display_label(s, "unknown"))
        {
            details.push(format!("host {host}"));
        }
        if let Some(operator) = self
            .operator
            .as_deref()
            .and_then(|s| display_label(s, "anonymous"))
        {
            details.push(format!("operator {operator}"));
        }
        details.push(format!("session {}", display_session_id(&self.session_id)));
        details.join(" · ")
    }
}

fn display_label(value: &str, unknown: &str) -> Option<String> {
    let label: String = value
        .chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(ch, '·' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(128)
        .collect();
    let label = label.trim();
    (!label.is_empty() && !label.eq_ignore_ascii_case(unknown)).then(|| label.to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct MessageReceipt {
    pub message_id: String,
    pub from: MessageParticipant,
    pub to: MessageParticipant,
    pub sent_at: i64,
}

impl MessageReceipt {
    pub fn sent_summary(&self) -> String {
        format!(
            "Marshal · Sent to {} · {}",
            display_name(&self.to.nickname),
            self.to.details()
        )
    }
}

pub fn received_summary(receipts: &[MessageReceipt]) -> String {
    let mut groups: Vec<(&MessageParticipant, usize)> = Vec::new();
    for receipt in receipts {
        if let Some((_, count)) = groups
            .iter_mut()
            .find(|(party, _)| party.session_id == receipt.from.session_id)
        {
            *count += 1;
        } else {
            groups.push((&receipt.from, 1));
        }
    }
    groups
        .into_iter()
        .map(|(party, count)| {
            let message = if count == 1 {
                "Received".to_string()
            } else {
                format!("Received {count} messages")
            };
            format!(
                "Marshal · {message} from {} · {}",
                display_name(&party.nickname),
                party.details()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn display_name(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(128)
        .collect()
}

fn display_session_id(value: &str) -> String {
    value.chars().filter(|ch| !ch.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(sender: &str) -> MessageReceipt {
        MessageReceipt {
            message_id: "message".into(),
            from: MessageParticipant {
                session_id: sender.into(),
                nickname: "cedar-fox".into(),
                host: None,
                operator: None,
            },
            to: MessageParticipant {
                session_id: "recipient-full-id".into(),
                nickname: "calm-tern".into(),
                host: None,
                operator: None,
            },
            sent_at: 1,
        }
    }

    #[test]
    fn receipts_keep_full_identity_and_group_only_the_same_sender() {
        let first = receipt("sender-one-full-id");
        let second = receipt("sender-two-full-id");
        assert_eq!(
            received_summary(&[first.clone(), first.clone(), second]),
            "Marshal · Received 2 messages from cedar-fox · session sender-one-full-id\nMarshal · Received from cedar-fox · session sender-two-full-id"
        );
        assert_eq!(first.from.session_id, "sender-one-full-id");
        assert_eq!(
            first.sent_summary(),
            "Marshal · Sent to calm-tern · session recipient-full-id"
        );
        assert_eq!(received_summary(&[]), "");
    }

    #[test]
    fn provenance_is_optional_and_belongs_to_the_exact_session() {
        let session: Session = serde_json::from_value(serde_json::json!({
            "id": "full-sender-id",
            "cwd": "/workspace",
            "pid": 0,
            "connectedAt": 1,
            "host": {"name": "  peer-host  ", "os": "linux", "arch": "x64"},
            "operator": "  worker@example.invalid "
        }))
        .unwrap();
        let sender =
            MessageParticipant::from_report(&session.id, "cedar-fox".into(), Some(&session));
        assert_eq!(
            sender.details(),
            "host peer-host · operator worker@example.invalid · session full-sender-id"
        );
        let recipient = MessageParticipant::from_report(
            &SessionId("another-full-id".into()),
            "calm-tern".into(),
            Some(&session),
        );
        let legacy: MessageParticipant = serde_json::from_value(serde_json::json!({
            "sessionId": "another-full-id",
            "nickname": "calm-tern"
        }))
        .unwrap();
        assert_eq!(recipient, legacy);
        assert_eq!(
            serde_json::to_value(recipient).unwrap(),
            serde_json::json!({"sessionId": "another-full-id", "nickname": "calm-tern"})
        );
    }

    #[test]
    fn display_metadata_cannot_inject_another_line() {
        let mut value = receipt("a\nb");
        value.from.nickname = "cedar\nfox\u{1b}".into();
        value.from.host = Some("unknown".into());
        value.from.operator = Some("anonymous".into());
        assert_eq!(
            received_summary(&[value]),
            "Marshal · Received from cedarfox · session ab"
        );
    }
}
