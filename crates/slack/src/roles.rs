use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use anyhow::{Context as _, Result, ensure};
use marshal_entities::{Session, SessionIntake};
use serde::{Deserialize, Serialize};

fn default_session_workspace() -> serde_json::Value {
    serde_json::json!({ "provider": "session" })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoleTarget {
    ManagedPreset {
        environment_id: String,
        preset_id: String,
        #[serde(default = "default_session_workspace")]
        workspace: serde_json::Value,
    },
    OpenSession {
        #[serde(default)]
        match_project: Option<String>,
        #[serde(default)]
        match_host: Option<String>,
        #[serde(default)]
        match_nickname: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSpec {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_emoji: Option<String>,
    pub target: RoleTarget,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleCatalog {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator: Option<RoleSpec>,
    #[serde(default)]
    pub roles: BTreeMap<String, RoleSpec>,
    #[serde(default)]
    pub channel_defaults: HashMap<String, String>,
}

impl RoleCatalog {
    pub fn from_json_file(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("failed to read role catalog at {}", path.display()))?;
        let catalog: Self = serde_json::from_slice(&bytes).with_context(|| {
            format!("failed to parse role catalog JSON from {}", path.display())
        })?;
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(ref coord) = self.coordinator {
            ensure!(
                !coord.name.trim().is_empty(),
                "coordinator role name cannot be empty"
            );
            Self::validate_target(&coord.target, "coordinator")?;
        }

        for (key, spec) in &self.roles {
            ensure!(!key.trim().is_empty(), "role key cannot be empty");
            ensure!(
                !spec.name.trim().is_empty(),
                "role name cannot be empty for key '{key}'"
            );
            Self::validate_target(&spec.target, key)?;
        }

        for (channel, role_key) in &self.channel_defaults {
            ensure!(
                self.get_role(role_key).is_some(),
                "channel_default for channel '{channel}' references unknown role '{role_key}'"
            );
        }

        Ok(())
    }

    fn validate_target(target: &RoleTarget, role_identifier: &str) -> Result<()> {
        match target {
            RoleTarget::ManagedPreset {
                environment_id,
                preset_id,
                ..
            } => {
                ensure!(
                    !environment_id.trim().is_empty(),
                    "environment_id cannot be empty in ManagedPreset for role '{role_identifier}'"
                );
                ensure!(
                    !preset_id.trim().is_empty(),
                    "preset_id cannot be empty in ManagedPreset for role '{role_identifier}'"
                );
            }
            RoleTarget::OpenSession { .. } => {}
        }
        Ok(())
    }

    pub fn get_role(&self, key: &str) -> Option<&RoleSpec> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return None;
        }

        if trimmed.eq_ignore_ascii_case("coordinator") {
            return self.coordinator.as_ref();
        }

        if let Some(spec) = self
            .roles
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(trimmed))
            .map(|(_, v)| v)
        {
            return Some(spec);
        }

        self.roles
            .values()
            .find(|spec| spec.name.eq_ignore_ascii_case(trimmed))
    }

    pub fn format_roles(&self) -> String {
        if self.coordinator.is_none() && self.roles.is_empty() {
            return "No roles currently configured.".to_string();
        }

        let mut lines = Vec::new();
        lines.push("*Available Roles:*".to_string());

        if let Some(ref coord) = self.coordinator {
            let label = match (&coord.icon_emoji, &coord.display_name) {
                (Some(emoji), Some(disp)) => format!("{emoji} {disp}"),
                (None, Some(disp)) => disp.clone(),
                (Some(emoji), None) => format!("{emoji} {}", coord.name),
                (None, None) => coord.name.clone(),
            };
            lines.push(format!("• *coordinator* ({label}) — {}", coord.description));
        }

        for (k, spec) in &self.roles {
            let label = match (&spec.icon_emoji, &spec.display_name) {
                (Some(emoji), Some(disp)) => format!("{emoji} {disp}"),
                (None, Some(disp)) => disp.clone(),
                (Some(emoji), None) => format!("{emoji} {}", spec.name),
                (None, None) => spec.name.clone(),
            };
            lines.push(format!("• *{k}* ({label}) — {}", spec.description));
        }

        lines.join("\n")
    }

    pub fn resolve_open_session<'a>(
        &self,
        target: &RoleTarget,
        sessions: &'a [Session],
        nicknames: &HashMap<String, String>,
    ) -> Option<&'a Session> {
        match target {
            RoleTarget::ManagedPreset { .. } => None,
            RoleTarget::OpenSession {
                match_project,
                match_host,
                match_nickname,
            } => sessions.iter().find(|s| {
                if s.effective_intake() != SessionIntake::Open {
                    return false;
                }
                if let Some(proj) = match_project
                    && s.project.as_deref() != Some(proj.as_str())
                {
                    return false;
                }
                if let Some(host) = match_host
                    && s.host.as_ref().map(|h| h.name.as_str()) != Some(host.as_str())
                {
                    return false;
                }
                if let Some(nick) = match_nickname {
                    let sess_nick = nicknames
                        .get(s.id.0.as_ref())
                        .map(|s| s.as_str())
                        .or(s.session_name.as_deref());
                    if sess_nick != Some(nick.as_str()) {
                        return false;
                    }
                }
                true
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use marshal_entities::{HostInfo, SessionId};
    use std::sync::Arc;

    #[test]
    fn test_deserialize_and_validate_ok() {
        let json = r#"{
            "coordinator": {
                "name": "coordinator",
                "description": "Per-thread coordinator",
                "display_name": "Pulse · Coordinator",
                "icon_emoji": ":brain:",
                "target": {
                    "kind": "managed_preset",
                    "environment_id": "env-prod",
                    "preset_id": "coordinator-v1"
                }
            },
            "roles": {
                "infra": {
                    "name": "infra",
                    "description": "Infra specialist",
                    "display_name": "Pulse · Infra",
                    "icon_emoji": ":wrench:",
                    "target": {
                        "kind": "managed_preset",
                        "environment_id": "env-prod",
                        "preset_id": "infra-v1"
                    }
                },
                "review": {
                    "name": "review",
                    "description": "Code review specialist",
                    "target": {
                        "kind": "open_session",
                        "match_project": "pulse"
                    }
                }
            },
            "channel_defaults": {
                "C_INFRA": "infra",
                "C_GENERAL": "coordinator"
            }
        }"#;

        let catalog: RoleCatalog = serde_json::from_str(json).unwrap();
        assert!(catalog.validate().is_ok());

        let infra = catalog.get_role("infra").unwrap();
        assert_eq!(infra.name, "infra");
        if let RoleTarget::ManagedPreset { workspace, .. } = &infra.target {
            assert_eq!(workspace, &serde_json::json!({ "provider": "session" }));
        } else {
            panic!("expected ManagedPreset");
        }

        assert!(catalog.get_role("INFRA").is_some());
        assert!(catalog.get_role("coordinator").is_some());
        assert!(catalog.get_role("COORDINATOR").is_some());
        assert!(catalog.get_role("unknown").is_none());

        let formatted = catalog.format_roles();
        assert!(formatted.contains("• *coordinator* (:brain: Pulse · Coordinator)"));
        assert!(formatted.contains("• *infra* (:wrench: Pulse · Infra)"));
        assert!(formatted.contains("• *review* (review)"));
    }

    #[test]
    fn test_validation_rejects_empty_names_and_unknown_channel_default() {
        let json_empty_role_name = r#"{
            "roles": {
                "infra": {
                    "name": "  ",
                    "description": "empty name",
                    "target": {
                        "kind": "open_session"
                    }
                }
            }
        }"#;
        let cat: RoleCatalog = serde_json::from_str(json_empty_role_name).unwrap();
        assert!(cat.validate().is_err());

        let json_empty_preset = r#"{
            "roles": {
                "infra": {
                    "name": "infra",
                    "description": "empty preset",
                    "target": {
                        "kind": "managed_preset",
                        "environment_id": "env-1",
                        "preset_id": ""
                    }
                }
            }
        }"#;
        let cat: RoleCatalog = serde_json::from_str(json_empty_preset).unwrap();
        assert!(cat.validate().is_err());

        let json_bad_channel_default = r#"{
            "roles": {
                "infra": {
                    "name": "infra",
                    "description": "ok",
                    "target": {
                        "kind": "open_session"
                    }
                }
            },
            "channel_defaults": {
                "C123": "nonexistent"
            }
        }"#;
        let cat: RoleCatalog = serde_json::from_str(json_bad_channel_default).unwrap();
        let err = cat.validate().unwrap_err();
        assert!(err.to_string().contains("references unknown role"));
    }

    #[test]
    fn test_resolve_open_session() {
        let catalog = RoleCatalog::default();
        let target = RoleTarget::OpenSession {
            match_project: Some("pulse".into()),
            match_host: Some("host-a".into()),
            match_nickname: Some("lead-agent".into()),
        };

        let mut session = Session {
            id: SessionId(Arc::from("sess-1")),
            managed_presence: false,
            client_id: None,
            agent_id: Some("agent-1".into()),
            pid: 1234,
            cwd: "/".into(),
            git_branch: None,
            current_task: None,
            session_name: Some("lead-agent".into()),
            activity: None,
            kind: None,
            intake: Some(SessionIntake::Open),
            connected_at: 0,
            last_activity_at: None,
            last_tool: None,
            last_tool_at: None,
            operator: None,
            host: Some(HostInfo {
                name: "host-a".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
            }),
            project: Some("pulse".into()),
            channels_enabled: None,
            acks_pushes: None,
            session_url: None,
            levi_task: None,
        };

        let nicknames = HashMap::new();
        let sessions = vec![session.clone()];

        let resolved = catalog.resolve_open_session(&target, &sessions, &nicknames);
        assert_eq!(resolved.map(|s| s.id.0.as_ref()), Some("sess-1"));

        // If intake is Dnd, resolution should fail
        session.intake = Some(SessionIntake::Dnd);
        let sessions_closed = vec![session.clone()];
        assert!(
            catalog
                .resolve_open_session(&target, &sessions_closed, &nicknames)
                .is_none()
        );
    }
}
