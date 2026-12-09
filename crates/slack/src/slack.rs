use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AuthTest {
    pub ok: bool,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub team: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SocketEnvelope {
    #[serde(default)]
    pub envelope_id: Option<String>,
    #[serde(rename = "type")]
    pub envelope_type: String,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub accepts_response_payload: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlackPersona {
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_emoji: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_url: Option<String>,
}

#[derive(Clone)]
pub struct SlackClient {
    client: reqwest::Client,
    api_base: String,
    bot_token: String,
    app_token: String,
    default_icon_url: Option<String>,
    user_emails: Arc<RwLock<HashMap<String, String>>>,
    email_to_users: Arc<RwLock<HashMap<String, String>>>,
    channel_names: Arc<RwLock<HashMap<String, String>>>,
}

impl SlackClient {
    pub fn new(api_base: String, bot_token: String, app_token: String) -> Self {
        Self {
            client: reqwest::Client::new(),
            api_base: api_base.trim_end_matches('/').to_string(),
            bot_token,
            app_token,
            default_icon_url: None,
            user_emails: Arc::new(RwLock::new(HashMap::new())),
            email_to_users: Arc::new(RwLock::new(HashMap::new())),
            channel_names: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn with_default_icon_url(mut self, icon_url: Option<String>) -> Self {
        self.default_icon_url = icon_url;
        self
    }

    pub async fn auth_test(&self) -> Result<AuthTest> {
        let url = format!("{}/auth.test", self.api_base);
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", self.bot_token))
            .send()
            .await
            .with_context(|| format!("auth.test request failed to {url}"))?;

        let status = resp.status();
        let body: serde_json::Value = resp
            .json()
            .await
            .context("failed to parse auth.test JSON")?;
        if !status.is_success() || body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            let error = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown_error");
            bail!("Slack auth.test error: {error}");
        }

        let auth: AuthTest = serde_json::from_value(body)?;
        Ok(auth)
    }

    pub async fn open_socket_mode_url(&self) -> Result<String> {
        let url = format!("{}/apps.connections.open", self.api_base);
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", self.app_token))
            .send()
            .await
            .with_context(|| format!("apps.connections.open request failed to {url}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .context("failed to parse apps.connections.open response")?;
        if body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            let error = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown_error");
            bail!("Slack apps.connections.open error: {error}");
        }

        let ws_url = body
            .get("url")
            .and_then(|v| v.as_str())
            .context("missing 'url' in apps.connections.open response")?
            .to_string();

        Ok(ws_url)
    }

    pub async fn user_email(&self, user_id: &str) -> Result<Option<String>> {
        {
            let cache = self.user_emails.read().await;
            if let Some(email) = cache.get(user_id) {
                return Ok(Some(email.clone()));
            }
        }

        let url = format!("{}/users.info?user={}", self.api_base, user_id);
        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {}", self.bot_token))
            .send()
            .await
            .with_context(|| format!("users.info request failed to {url}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .context("failed to parse users.info JSON")?;
        if body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            return Ok(None);
        }

        let email = body
            .pointer("/user/profile/email")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        if let Some(ref email) = email {
            let mut cache_emails = self.user_emails.write().await;
            cache_emails.insert(user_id.to_string(), email.clone());
            let mut cache_users = self.email_to_users.write().await;
            cache_users.insert(email.clone(), user_id.to_string());
        }

        Ok(email)
    }

    pub async fn user_id_by_email(&self, email: &str) -> Result<Option<String>> {
        let trimmed_email = email.trim();
        {
            let cache = self.email_to_users.read().await;
            if let Some(user_id) = cache.get(trimmed_email) {
                return Ok(Some(user_id.clone()));
            }
        }

        let encoded_email = urlencoding::encode(trimmed_email);
        let url = format!(
            "{}/users.lookupByEmail?email={}",
            self.api_base, encoded_email
        );
        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {}", self.bot_token))
            .send()
            .await
            .with_context(|| format!("users.lookupByEmail request failed to {url}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .context("failed to parse users.lookupByEmail JSON")?;
        if body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            return Ok(None);
        }

        let user_id = body
            .pointer("/user/id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        if let Some(ref uid) = user_id {
            let mut cache_users = self.email_to_users.write().await;
            cache_users.insert(trimmed_email.to_string(), uid.clone());
            let mut cache_emails = self.user_emails.write().await;
            cache_emails.insert(uid.clone(), trimmed_email.to_string());
        }

        Ok(user_id)
    }

    pub async fn open_dm(&self, user_id: &str) -> Result<String> {
        let url = format!("{}/conversations.open", self.api_base);
        let payload = serde_json::json!({
            "users": user_id,
        });

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", self.bot_token))
            .header(CONTENT_TYPE, "application/json; charset=utf-8")
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("conversations.open request failed to {url}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .context("failed to parse conversations.open JSON")?;
        if body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            let error = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown_error");
            bail!("Slack conversations.open error: {error}");
        }

        let channel_id = body
            .pointer("/channel/id")
            .and_then(|v| v.as_str())
            .context("missing channel.id in conversations.open response")?
            .to_string();

        Ok(channel_id)
    }

    pub async fn channel_name(&self, channel_id: &str) -> Result<Option<String>> {
        {
            let cache = self.channel_names.read().await;
            if let Some(name) = cache.get(channel_id) {
                return Ok(Some(name.clone()));
            }
        }

        let url = format!(
            "{}/conversations.info?channel={}",
            self.api_base, channel_id
        );
        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {}", self.bot_token))
            .send()
            .await
            .with_context(|| format!("conversations.info request failed to {url}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .context("failed to parse conversations.info JSON")?;
        if body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            return Ok(None);
        }

        let name = body
            .pointer("/channel/name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        if let Some(ref name) = name {
            let mut cache = self.channel_names.write().await;
            cache.insert(channel_id.to_string(), name.clone());
        }

        Ok(name)
    }

    pub async fn post_message(
        &self,
        channel: &str,
        thread_ts: Option<&str>,
        text: &str,
    ) -> Result<String> {
        self.post_message_with_persona(channel, thread_ts, text, None)
            .await
    }

    pub async fn post_message_with_persona(
        &self,
        channel: &str,
        thread_ts: Option<&str>,
        text: &str,
        persona: Option<&SlackPersona>,
    ) -> Result<String> {
        let url = format!("{}/chat.postMessage", self.api_base);
        let mut payload = serde_json::json!({
            "channel": channel,
            "text": text,
        });

        if let Some(ts) = thread_ts {
            payload["thread_ts"] = serde_json::Value::String(ts.to_string());
        }

        if let Some(p) = persona {
            payload["username"] = serde_json::Value::String(p.username.clone());
            if let Some(ref emoji) = p.icon_emoji {
                payload["icon_emoji"] = serde_json::Value::String(emoji.clone());
            } else if let Some(icon_url) = p.icon_url.as_ref().or(self.default_icon_url.as_ref()) {
                payload["icon_url"] = serde_json::Value::String(icon_url.clone());
            }
        } else if let Some(ref icon_url) = self.default_icon_url {
            payload["icon_url"] = serde_json::Value::String(icon_url.clone());
        }

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", self.bot_token))
            .header(CONTENT_TYPE, "application/json; charset=utf-8")
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("chat.postMessage request failed to {url}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .context("failed to parse chat.postMessage response")?;
        if body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            let error = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown_error");
            bail!("Slack chat.postMessage error: {error}");
        }

        let ts = body
            .get("ts")
            .and_then(|v| v.as_str())
            .context("missing 'ts' in chat.postMessage response")?
            .to_string();

        Ok(ts)
    }

    pub async fn add_reaction(&self, channel: &str, timestamp: &str, name: &str) -> Result<()> {
        let url = format!("{}/reactions.add", self.api_base);
        let payload = serde_json::json!({
            "channel": channel,
            "timestamp": timestamp,
            "name": name,
        });

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", self.bot_token))
            .header(CONTENT_TYPE, "application/json; charset=utf-8")
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("reactions.add request failed to {url}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .context("failed to parse reactions.add response")?;
        if body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            let error = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown_error");
            if error == "already_reacted" {
                return Ok(());
            }
            bail!("Slack reactions.add error: {error}");
        }

        Ok(())
    }
}

pub fn make_ack_payload(envelope_id: &str) -> String {
    serde_json::json!({
        "envelope_id": envelope_id,
    })
    .to_string()
}

mod urlencoding {
    pub fn encode(s: &str) -> String {
        let mut result = String::with_capacity(s.len());
        for byte in s.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                result.push(byte as char);
            } else {
                result.push_str(&format!("%{:02X}", byte));
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_make_ack_payload() {
        let ack = make_ack_payload("env-12345");
        let val: serde_json::Value = serde_json::from_str(&ack).unwrap();
        assert_eq!(val["envelope_id"], "env-12345");
    }

    #[test]
    fn test_url_encode() {
        assert_eq!(
            urlencoding::encode("user@example.com"),
            "user%40example.com"
        );
    }

    #[tokio::test]
    async fn test_post_message_with_persona() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);

            assert!(req.contains(r#""username":"Pulse · Infra""#));
            assert!(req.contains(r#""icon_emoji":":wrench:""#));
            assert!(req.contains(r#""text":"Starting build""#));

            let resp = serde_json::json!({
                "ok": true,
                "ts": "123456.789"
            });
            let bytes = serde_json::to_vec(&resp).unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&bytes).await.unwrap();
        });

        let client = SlackClient::new(
            format!("http://{addr}"),
            "xoxb-test".into(),
            "xapp-test".into(),
        );

        let persona = SlackPersona {
            username: "Pulse · Infra".into(),
            icon_emoji: Some(":wrench:".into()),
            icon_url: None,
        };

        let ts = client
            .post_message_with_persona("C123", Some("123.456"), "Starting build", Some(&persona))
            .await
            .unwrap();
        assert_eq!(ts, "123456.789");
    }
}
