use anyhow::{Context as _, Result, bail};
use log::warn;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};

use crate::roles::RoleCatalog;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TriageDecision {
    SingleRole { role: String, reason: String },
    Coordinator { reason: String },
    Clarify { question: String },
}

pub fn parse_triage_decision(raw: &str, catalog: &RoleCatalog) -> Result<TriageDecision> {
    let trimmed = raw.trim();
    let unquoted = strip_markdown_code_fence(trimmed);

    let decision: TriageDecision = serde_json::from_str(unquoted)
        .with_context(|| format!("failed to parse triage decision JSON from:\n{unquoted}"))?;

    match decision {
        TriageDecision::SingleRole { role, reason } => {
            let Some(spec) = catalog.get_role(&role) else {
                bail!("triage returned unknown role '{role}' not in role catalog");
            };
            if role.eq_ignore_ascii_case("coordinator") {
                bail!("role 'coordinator' must be returned as coordinator action, not single_role");
            }
            Ok(TriageDecision::SingleRole {
                role: spec.name.clone(),
                reason,
            })
        }
        TriageDecision::Coordinator { reason } => {
            if catalog.coordinator.is_none() {
                bail!(
                    "triage returned coordinator action, but no coordinator is configured in role catalog"
                );
            }
            Ok(TriageDecision::Coordinator { reason })
        }
        TriageDecision::Clarify { question } => Ok(TriageDecision::Clarify { question }),
    }
}

fn strip_markdown_code_fence(s: &str) -> &str {
    let mut text = s.trim();
    if text.starts_with("```") {
        if let Some(first_nl) = text.find('\n') {
            text = &text[first_nl + 1..];
        } else {
            text = text.trim_start_matches('`');
        }
        if let Some(last_fence) = text.rfind("```") {
            text = &text[..last_fence];
        }
    }
    text.trim()
}

pub fn fallback_triage(catalog: &RoleCatalog) -> Option<TriageDecision> {
    if catalog.coordinator.is_some() {
        return Some(TriageDecision::Coordinator {
            reason: "default per-thread coordinator".to_string(),
        });
    }

    if catalog.roles.len() == 1 {
        let (key, spec) = catalog.roles.iter().next().unwrap();
        return Some(TriageDecision::SingleRole {
            role: spec.name.clone().trim().to_string().if_empty_then(key),
            reason: "sole configured role".to_string(),
        });
    }

    None
}

trait StringFallback {
    fn if_empty_then(self, fallback: &str) -> String;
}

impl StringFallback for String {
    fn if_empty_then(self, fallback: &str) -> String {
        if self.trim().is_empty() {
            fallback.to_string()
        } else {
            self
        }
    }
}

pub fn build_system_prompt(catalog: &RoleCatalog) -> String {
    let mut prompt = String::new();
    prompt.push_str("You are the Pulse triage agent. Your job is to classify inbound user requests in Slack into the appropriate execution strategy.\n\n");
    prompt.push_str("Available roles:\n");

    if let Some(ref coord) = catalog.coordinator {
        prompt.push_str(&format!(
            "- coordinator: {} (Use this for multi-step, open-ended, cross-domain, or exploratory tasks)\n",
            coord.description
        ));
    }

    for (k, spec) in &catalog.roles {
        prompt.push_str(&format!("- {}: {}\n", k, spec.description));
    }

    prompt.push_str(
        "\nRespond ONLY with a JSON object matching one of these shapes:\n\
        1. Single specific role:\n\
        {\"action\": \"single_role\", \"role\": \"<role_name>\", \"reason\": \"<explanation>\"}\n\
        2. Multi-step or coordinator needed:\n\
        {\"action\": \"coordinator\", \"reason\": \"<explanation>\"}\n\
        3. Missing critical information to determine how to proceed:\n\
        {\"action\": \"clarify\", \"question\": \"<question to operator>\"}\n\n\
        Do not include markdown fences or extraneous text outside the JSON object.",
    );

    prompt
}

#[derive(Clone)]
pub struct TriageClient {
    client: reqwest::Client,
    triage_url: String,
    api_key: Option<String>,
    model: String,
}

impl TriageClient {
    pub fn new(triage_url: String, api_key: Option<String>, model: String) -> Self {
        Self {
            client: reqwest::Client::new(),
            triage_url,
            api_key,
            model,
        }
    }

    pub async fn classify(
        &self,
        goal: &str,
        channel: &str,
        catalog: &RoleCatalog,
    ) -> Option<TriageDecision> {
        let system_prompt = build_system_prompt(catalog);
        let user_prompt = format!("Channel: {channel}\nGoal: {goal}");

        let request_body = serde_json::json!({
            "model": self.model,
            "temperature": 0.0,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_prompt }
            ]
        });

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(ref key) = self.api_key
            && let Ok(val) = HeaderValue::from_str(&format!("Bearer {key}"))
        {
            headers.insert(AUTHORIZATION, val);
        }

        let resp_res = self
            .client
            .post(&self.triage_url)
            .headers(headers)
            .json(&request_body)
            .send()
            .await;

        let resp = match resp_res {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                warn!("triage LLM request failed with HTTP {status}: {body}");
                return fallback_triage(catalog);
            }
            Err(e) => {
                warn!("triage LLM network request failed: {e}");
                return fallback_triage(catalog);
            }
        };

        let body_json: serde_json::Value = match resp.json().await {
            Ok(j) => j,
            Err(e) => {
                warn!("failed to parse triage LLM response JSON: {e}");
                return fallback_triage(catalog);
            }
        };

        let content = body_json
            .pointer("/choices/0/message/content")
            .and_then(|v| v.as_str());

        let Some(raw_content) = content else {
            warn!("triage LLM response missing choices[0].message.content: {body_json:?}");
            return fallback_triage(catalog);
        };

        match parse_triage_decision(raw_content, catalog) {
            Ok(decision) => Some(decision),
            Err(err) => {
                warn!("failed to parse triage decision from content '{raw_content}': {err}");
                fallback_triage(catalog)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roles::{RoleSpec, RoleTarget};
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    fn make_test_catalog() -> RoleCatalog {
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
        roles.insert(
            "review".into(),
            RoleSpec {
                name: "review".into(),
                description: "PR and code review".into(),
                display_name: None,
                icon_emoji: None,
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

        RoleCatalog {
            coordinator,
            roles,
            channel_defaults: Default::default(),
        }
    }

    #[test]
    fn test_parse_triage_decisions() {
        let catalog = make_test_catalog();

        let raw_single = r#"{"action": "single_role", "role": "infra", "reason": "infra task"}"#;
        assert_eq!(
            parse_triage_decision(raw_single, &catalog).unwrap(),
            TriageDecision::SingleRole {
                role: "infra".into(),
                reason: "infra task".into()
            }
        );

        let raw_fenced =
            "```json\n{\n  \"action\": \"coordinator\",\n  \"reason\": \"multi-step goal\"\n}\n```";
        assert_eq!(
            parse_triage_decision(raw_fenced, &catalog).unwrap(),
            TriageDecision::Coordinator {
                reason: "multi-step goal".into()
            }
        );

        let raw_clarify = r#"{"action": "clarify", "question": "Which repo?"}"#;
        assert_eq!(
            parse_triage_decision(raw_clarify, &catalog).unwrap(),
            TriageDecision::Clarify {
                question: "Which repo?".into()
            }
        );

        // Unknown role rejected
        let raw_unknown = r#"{"action": "single_role", "role": "database", "reason": "db issue"}"#;
        assert!(parse_triage_decision(raw_unknown, &catalog).is_err());

        // Coordinator rejected when catalog has no coordinator
        let mut no_coord = catalog.clone();
        no_coord.coordinator = None;
        let raw_coord = r#"{"action": "coordinator", "reason": "need help"}"#;
        assert!(parse_triage_decision(raw_coord, &no_coord).is_err());
    }

    #[test]
    fn test_fallback_triage() {
        let catalog = make_test_catalog();
        assert_eq!(
            fallback_triage(&catalog),
            Some(TriageDecision::Coordinator {
                reason: "default per-thread coordinator".into()
            })
        );

        let mut no_coord = catalog.clone();
        no_coord.coordinator = None;
        no_coord.roles.remove("review");
        assert_eq!(
            fallback_triage(&no_coord),
            Some(TriageDecision::SingleRole {
                role: "infra".into(),
                reason: "sole configured role".into()
            })
        );

        no_coord.roles.clear();
        assert_eq!(fallback_triage(&no_coord), None);
    }

    #[tokio::test]
    async fn test_triage_client_success_and_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let triage_url = format!("http://{addr}/v1/chat/completions");

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);

                    let resp_content = if req.contains("restart staging") {
                        r#"{"action": "single_role", "role": "infra", "reason": "restart is infra"}"#
                    } else if req.contains("cause 500 error") {
                        "bad-json"
                    } else {
                        r#"{"action": "coordinator", "reason": "open-ended goal"}"#
                    };

                    let resp_json = serde_json::json!({
                        "choices": [
                            {
                                "message": {
                                    "content": resp_content
                                }
                            }
                        ]
                    });

                    let body_bytes = serde_json::to_vec(&resp_json).unwrap();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body_bytes.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body_bytes).await;
                });
            }
        });

        let catalog = make_test_catalog();
        let client = TriageClient::new(triage_url, Some("key-123".into()), "gpt-4o-mini".into());

        let res = client
            .classify("restart staging", "C100", &catalog)
            .await
            .unwrap();
        assert_eq!(
            res,
            TriageDecision::SingleRole {
                role: "infra".into(),
                reason: "restart is infra".into()
            }
        );

        // When response content is bad JSON, fallback_triage runs
        let res_fallback = client
            .classify("cause 500 error", "C100", &catalog)
            .await
            .unwrap();
        assert_eq!(
            res_fallback,
            TriageDecision::Coordinator {
                reason: "default per-thread coordinator".into()
            }
        );
    }
}
