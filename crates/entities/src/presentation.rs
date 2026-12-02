use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct MessageParticipant {
    pub session_id: String,
    pub nickname: String,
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
            "Marshal · Sent to {} · session {}",
            display_name(&self.to.nickname),
            short_session_id(&self.to.session_id)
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
                "Message".to_string()
            } else {
                format!("{count} messages")
            };
            format!(
                "Marshal · {message} from {} · session {}",
                display_name(&party.nickname),
                short_session_id(&party.session_id)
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

fn short_session_id(value: &str) -> String {
    let mut chars = value.chars().filter(|ch| !ch.is_control());
    let mut short: String = chars.by_ref().take(8).collect();
    if chars.next().is_some() {
        short.push('…');
    }
    short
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
            },
            to: MessageParticipant {
                session_id: "recipient-full-id".into(),
                nickname: "calm-tern".into(),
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
            "Marshal · 2 messages from cedar-fox · session sender-o…\nMarshal · Message from cedar-fox · session sender-t…"
        );
        assert_eq!(first.from.session_id, "sender-one-full-id");
        assert_eq!(
            first.sent_summary(),
            "Marshal · Sent to calm-tern · session recipien…"
        );
        assert_eq!(received_summary(&[]), "");
    }

    #[test]
    fn display_metadata_cannot_inject_another_line() {
        let mut value = receipt("a\nb");
        value.from.nickname = "cedar\nfox\u{1b}".into();
        assert_eq!(
            received_summary(&[value]),
            "Marshal · Message from cedarfox · session ab"
        );
    }
}
