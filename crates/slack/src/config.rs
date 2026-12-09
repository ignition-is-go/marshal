use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;

use anyhow::{Result, bail, ensure};

#[derive(Clone)]
pub struct Config {
    pub slack_app_token: String,
    pub slack_bot_token: String,
    pub marshal_server_address: String,
    pub slack_api_base: String,
    pub allowed_channels: HashSet<String>,
    pub state_dir: PathBuf,
    pub room_prefix: String,
    pub session_id: String,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from_env_lookup(&mut |key| std::env::var(key).ok())
    }

    pub fn from_env_lookup<F>(lookup: &mut F) -> Result<Self>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let slack_app_token = match lookup("SLACK_APP_TOKEN") {
            Some(token) if !token.trim().is_empty() => token.trim().to_string(),
            _ => bail!("missing required SLACK_APP_TOKEN environment variable"),
        };
        ensure!(
            slack_app_token.starts_with("xapp-"),
            "SLACK_APP_TOKEN must start with 'xapp-'"
        );

        let slack_bot_token = match lookup("SLACK_BOT_TOKEN") {
            Some(token) if !token.trim().is_empty() => token.trim().to_string(),
            _ => bail!("missing required SLACK_BOT_TOKEN environment variable"),
        };
        ensure!(
            slack_bot_token.starts_with("xoxb-"),
            "SLACK_BOT_TOKEN must start with 'xoxb-'"
        );

        let marshal_server_address = lookup("MARSHAL_SERVER_ADDRESS")
            .or_else(|| lookup("MARSHAL_DAEMON_ADDRESS"))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "ws://127.0.0.1:6155".to_string());

        let slack_api_base = lookup("SLACK_API_BASE")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "https://slack.com/api".to_string());
        let slack_api_base = slack_api_base.trim_end_matches('/').to_string();

        let allowed_channels = lookup("SLACK_ALLOWED_CHANNELS")
            .map(|raw| {
                raw.split(',')
                    .map(|entry| entry.trim().to_string())
                    .filter(|entry| !entry.is_empty())
                    .collect::<HashSet<String>>()
            })
            .unwrap_or_default();

        let state_dir = lookup("MARSHAL_SLACK_STATE_DIR")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                lookup("XDG_STATE_HOME")
                    .filter(|s| !s.trim().is_empty())
                    .map(|p| PathBuf::from(p).join("marshal-slack"))
            })
            .or_else(|| {
                lookup("HOME")
                    .filter(|s| !s.trim().is_empty())
                    .map(|p| PathBuf::from(p).join(".local/state/marshal-slack"))
            })
            .unwrap_or_else(|| PathBuf::from("/tmp/marshal-slack"));

        let room_prefix = lookup("MARSHAL_SLACK_ROOM_PREFIX")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "slack-".to_string());

        let session_id = lookup("MARSHAL_SLACK_SESSION_ID")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "marshal-slack".to_string());

        Ok(Self {
            slack_app_token,
            slack_bot_token,
            marshal_server_address,
            slack_api_base,
            allowed_channels,
            state_dir,
            room_prefix,
            session_id,
        })
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("slack_app_token", &"[REDACTED]")
            .field("slack_bot_token", &"[REDACTED]")
            .field("marshal_server_address", &self.marshal_server_address)
            .field("slack_api_base", &self.slack_api_base)
            .field("allowed_channels", &self.allowed_channels)
            .field("state_dir", &self.state_dir)
            .field("room_prefix", &self.room_prefix)
            .field("session_id", &self.session_id)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_valid_config() {
        let mut env: HashMap<String, String> = HashMap::new();
        env.insert("SLACK_APP_TOKEN".into(), "xapp-12345".into());
        env.insert("SLACK_BOT_TOKEN".into(), "xoxb-67890".into());
        env.insert("SLACK_ALLOWED_CHANNELS".into(), "C001, C002 , C003".into());
        env.insert("MARSHAL_SERVER_ADDRESS".into(), "ws://10.0.0.1:6155".into());

        let cfg = Config::from_env_lookup(&mut |key| env.get(key).cloned()).unwrap();
        assert_eq!(cfg.slack_app_token, "xapp-12345");
        assert_eq!(cfg.slack_bot_token, "xoxb-67890");
        assert_eq!(cfg.marshal_server_address, "ws://10.0.0.1:6155");
        assert_eq!(cfg.allowed_channels.len(), 3);
        assert!(cfg.allowed_channels.contains("C001"));
        assert!(cfg.allowed_channels.contains("C002"));
        assert!(cfg.allowed_channels.contains("C003"));
        assert_eq!(cfg.room_prefix, "slack-");
        assert_eq!(cfg.session_id, "marshal-slack");
    }

    #[test]
    fn test_missing_app_token() {
        let mut env: HashMap<String, String> = HashMap::new();
        env.insert("SLACK_BOT_TOKEN".into(), "xoxb-67890".into());
        let err = Config::from_env_lookup(&mut |key| env.get(key).cloned()).unwrap_err();
        assert!(err.to_string().contains("SLACK_APP_TOKEN"));
    }

    #[test]
    fn test_invalid_prefix() {
        let mut env: HashMap<String, String> = HashMap::new();
        env.insert("SLACK_APP_TOKEN".into(), "bad-app-token".into());
        env.insert("SLACK_BOT_TOKEN".into(), "xoxb-67890".into());
        let err = Config::from_env_lookup(&mut |key| env.get(key).cloned()).unwrap_err();
        assert!(err.to_string().contains("xapp-"));

        env.insert("SLACK_APP_TOKEN".into(), "xapp-12345".into());
        env.insert("SLACK_BOT_TOKEN".into(), "bad-bot-token".into());
        let err = Config::from_env_lookup(&mut |key| env.get(key).cloned()).unwrap_err();
        assert!(err.to_string().contains("xoxb-"));
    }

    #[test]
    fn test_debug_redaction() {
        let mut env: HashMap<String, String> = HashMap::new();
        env.insert("SLACK_APP_TOKEN".into(), "xapp-secret-app".into());
        env.insert("SLACK_BOT_TOKEN".into(), "xoxb-secret-bot".into());
        let cfg = Config::from_env_lookup(&mut |key| env.get(key).cloned()).unwrap();
        let debug_str = format!("{cfg:?}");
        assert!(!debug_str.contains("secret-app"));
        assert!(!debug_str.contains("secret-bot"));
        assert!(debug_str.contains("[REDACTED]"));
    }
}
