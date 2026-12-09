use std::collections::{HashMap, VecDeque};
use std::io::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

pub const MAX_RELAYED_IDS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelBinding {
    pub room_id: String,
    pub room_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadBinding {
    pub marshal_thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_marshal_message_id: Option<String>,
    #[serde(default)]
    pub is_dm: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerState {
    #[serde(default)]
    pub channels: HashMap<String, ChannelBinding>,
    #[serde(default)]
    pub threads: HashMap<String, ThreadBinding>,
    #[serde(default)]
    pub marshal_thread_index: HashMap<String, (String, String)>,
    #[serde(default)]
    pub relayed_marshal_ids: VecDeque<String>,
}

impl LedgerState {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).with_context(|| {
                format!("failed to parse ledger state from {}", path.display())
            })?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error)
                .with_context(|| format!("failed to read ledger file at {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .with_context(|| format!("ledger path {} has no parent directory", path.display()))?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create ledger directory {}", parent.display()))?;

        let tmp = path.with_extension("tmp");
        let mut file = std::fs::File::create(&tmp)
            .with_context(|| format!("failed to create temporary file {}", tmp.display()))?;
        let bytes = serde_json::to_vec_pretty(self)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("failed to rename {} to {}", tmp.display(), path.display()))?;

        #[cfg(unix)]
        {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }

        Ok(())
    }

    pub fn bind_channel(&mut self, slack_channel_id: String, room_id: String, room_name: String) {
        self.channels
            .insert(slack_channel_id, ChannelBinding { room_id, room_name });
    }

    pub fn bind_thread(
        &mut self,
        slack_channel_id: String,
        slack_thread_ts: String,
        marshal_thread_id: String,
        owner_session_id: Option<String>,
        is_dm: bool,
        role: Option<String>,
    ) {
        let key = thread_key(&slack_channel_id, &slack_thread_ts);
        self.threads.insert(
            key,
            ThreadBinding {
                marshal_thread_id: marshal_thread_id.clone(),
                owner_session_id,
                last_marshal_message_id: None,
                is_dm,
                role,
            },
        );
        self.marshal_thread_index
            .insert(marshal_thread_id, (slack_channel_id, slack_thread_ts));
    }

    pub fn lookup_slack_thread(
        &self,
        slack_channel_id: &str,
        slack_thread_ts: &str,
    ) -> Option<&ThreadBinding> {
        let key = thread_key(slack_channel_id, slack_thread_ts);
        self.threads.get(&key)
    }

    pub fn lookup_slack_thread_mut(
        &mut self,
        slack_channel_id: &str,
        slack_thread_ts: &str,
    ) -> Option<&mut ThreadBinding> {
        let key = thread_key(slack_channel_id, slack_thread_ts);
        self.threads.get_mut(&key)
    }

    pub fn lookup_marshal_thread(&self, marshal_thread_id: &str) -> Option<(&str, &str)> {
        self.marshal_thread_index
            .get(marshal_thread_id)
            .map(|(c, t)| (c.as_str(), t.as_str()))
    }

    pub fn mark_relayed(&mut self, marshal_id: &str) -> bool {
        if self
            .relayed_marshal_ids
            .iter()
            .any(|id| id.as_str() == marshal_id)
        {
            return false;
        }

        self.relayed_marshal_ids.push_back(marshal_id.to_string());
        while self.relayed_marshal_ids.len() > MAX_RELAYED_IDS {
            self.relayed_marshal_ids.pop_front();
        }
        true
    }
}

pub fn thread_key(slack_channel_id: &str, slack_thread_ts: &str) -> String {
    format!("{slack_channel_id}:{slack_thread_ts}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_atomic_save_and_load() {
        let temp = tempfile::tempdir().unwrap();
        let ledger_path = temp.path().join("ledger.json");

        let mut state = LedgerState::load(&ledger_path).unwrap();
        assert_eq!(state, LedgerState::default());

        state.bind_channel("C123".into(), "room-slack".into(), "slack-general".into());
        state.bind_thread(
            "C123".into(),
            "1700000000.000100".into(),
            "slack:C123:1700000000.000100".into(),
            Some("sess-agent".into()),
            false,
            Some("infra".into()),
        );
        state.save(&ledger_path).unwrap();

        let reloaded = LedgerState::load(&ledger_path).unwrap();
        assert_eq!(reloaded.channels.len(), 1);
        assert_eq!(reloaded.threads.len(), 1);
        assert_eq!(
            reloaded.lookup_marshal_thread("slack:C123:1700000000.000100"),
            Some(("C123", "1700000000.000100"))
        );
        let binding = reloaded
            .lookup_slack_thread("C123", "1700000000.000100")
            .unwrap();
        assert_eq!(binding.owner_session_id.as_deref(), Some("sess-agent"));
        assert_eq!(binding.role.as_deref(), Some("infra"));
    }

    #[test]
    fn test_backward_compatibility_without_role() {
        let legacy_json = r#"{
            "threads": {
                "C123:1700000000.000100": {
                    "marshal_thread_id": "slack:C123:1700000000.000100",
                    "owner_session_id": "sess-old",
                    "is_dm": false
                }
            }
        }"#;

        let state: LedgerState = serde_json::from_str(legacy_json).unwrap();
        let binding = state
            .lookup_slack_thread("C123", "1700000000.000100")
            .unwrap();
        assert_eq!(binding.role, None);
        assert_eq!(binding.owner_session_id.as_deref(), Some("sess-old"));
    }

    #[test]
    fn test_mark_relayed_idempotency_and_cap() {
        let mut state = LedgerState::default();
        assert!(state.mark_relayed("msg-1"));
        assert!(!state.mark_relayed("msg-1"));

        for i in 2..=MAX_RELAYED_IDS + 10 {
            assert!(state.mark_relayed(&format!("msg-{i}")));
        }
        assert_eq!(state.relayed_marshal_ids.len(), MAX_RELAYED_IDS);
        // Earliest messages should have been evicted
        assert!(state.mark_relayed("msg-1"));
        assert_eq!(state.relayed_marshal_ids.len(), MAX_RELAYED_IDS);
    }
}
