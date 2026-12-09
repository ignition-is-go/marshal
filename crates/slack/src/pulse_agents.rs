use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManagedLaunchState {
    #[serde(alias = "Pending", alias = "pending")]
    Pending,
    #[serde(alias = "Ready", alias = "ready")]
    Ready,
    #[serde(alias = "Failed", alias = "failed")]
    Failed,
    #[serde(alias = "Uncertain", alias = "uncertain")]
    Uncertain,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ManagedLaunchIdentity {
    pub session_id: String,
    pub host: String,
    pub cwd: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ManagedLaunchReceipt {
    pub launch_id: String,
    pub state: ManagedLaunchState,
    #[serde(default)]
    pub identity: Option<ManagedLaunchIdentity>,
    #[serde(default)]
    pub turn_submitted: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateManagedLaunchRequest<'a> {
    pub launch_id: &'a str,
    pub preset_id: &'a str,
    pub workspace: &'a serde_json::Value,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FirstTaskRequest<'a> {
    pub task: &'a str,
}

#[derive(Clone)]
pub struct PulseAgentsClient {
    client: reqwest::Client,
    base_url: String,
    auth_token: Option<String>,
    console_base_url: Option<String>,
    launch_timeout: Duration,
    poll_interval: Duration,
}

impl PulseAgentsClient {
    pub fn new(
        base_url: String,
        auth_token: Option<String>,
        console_base_url: Option<String>,
        launch_timeout: Duration,
    ) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
            auth_token,
            console_base_url: console_base_url.map(|u| u.trim_end_matches('/').to_string()),
            launch_timeout,
            poll_interval: Duration::from_millis(250),
        }
    }

    #[cfg(test)]
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    pub fn session_url_for(&self, session_id: &str) -> Option<String> {
        self.console_base_url
            .as_ref()
            .map(|base| format!("{base}/sessions/{session_id}"))
    }

    fn request_headers(&self, operator_email: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(ref token) = self.auth_token
            && let Ok(val) = HeaderValue::from_str(&format!("Bearer {token}"))
        {
            headers.insert(AUTHORIZATION, val);
        }
        if let Some(email) = operator_email
            && let Ok(val) = HeaderValue::from_str(email)
        {
            headers.insert(HeaderName::from_static("x-pulse-operator"), val);
        }
        headers
    }

    pub async fn create_managed_launch(
        &self,
        environment_id: &str,
        preset_id: &str,
        workspace: &serde_json::Value,
        operator_email: Option<&str>,
    ) -> Result<String> {
        let launch_id = format!("launch-{}", uuid::Uuid::new_v4().simple());
        let url = format!(
            "{}/api/v1/environments/{environment_id}/managed-launches",
            self.base_url
        );

        let req_body = CreateManagedLaunchRequest {
            launch_id: &launch_id,
            preset_id,
            workspace,
        };

        let resp = self
            .client
            .post(&url)
            .headers(self.request_headers(operator_email))
            .json(&req_body)
            .send()
            .await
            .with_context(|| format!("create managed launch request failed to {url}"))?;

        let status = resp.status();
        if !status.is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            bail!(
                "create managed launch failed with HTTP {status}: {}",
                body_text.trim()
            );
        }

        Ok(launch_id)
    }

    pub async fn poll_managed_launch(
        &self,
        environment_id: &str,
        launch_id: &str,
    ) -> Result<ManagedLaunchIdentity> {
        let url = format!(
            "{}/api/v1/environments/{environment_id}/managed-launches/{launch_id}",
            self.base_url
        );

        let start = std::time::Instant::now();
        loop {
            if start.elapsed() > self.launch_timeout {
                bail!(
                    "timed out after {}s waiting for managed launch {launch_id} to become ready",
                    self.launch_timeout.as_secs()
                );
            }

            let resp = self
                .client
                .get(&url)
                .headers(self.request_headers(None))
                .send()
                .await
                .with_context(|| format!("poll managed launch request failed to {url}"))?;

            let status = resp.status();
            if !status.is_success() {
                let body_text = resp.text().await.unwrap_or_default();
                bail!(
                    "poll managed launch failed with HTTP {status}: {}",
                    body_text.trim()
                );
            }

            let receipt: ManagedLaunchReceipt = resp
                .json()
                .await
                .context("failed to parse ManagedLaunchReceipt JSON")?;

            match receipt.state {
                ManagedLaunchState::Ready => {
                    if let Some(identity) = receipt.identity {
                        return Ok(identity);
                    }
                    bail!(
                        "managed launch {launch_id} reached Ready state but returned no identity"
                    );
                }
                ManagedLaunchState::Failed => {
                    bail!("managed launch {launch_id} failed during provisioning");
                }
                ManagedLaunchState::Uncertain => {
                    bail!("managed launch {launch_id} ended in uncertain state");
                }
                ManagedLaunchState::Pending => {
                    tokio::time::sleep(self.poll_interval).await;
                }
            }
        }
    }

    pub async fn submit_first_task(
        &self,
        environment_id: &str,
        launch_id: &str,
        task: &str,
        operator_email: Option<&str>,
    ) -> Result<()> {
        let url = format!(
            "{}/api/v1/environments/{environment_id}/managed-launches/{launch_id}/first-task",
            self.base_url
        );

        let req_body = FirstTaskRequest { task };

        let resp = self
            .client
            .post(&url)
            .headers(self.request_headers(operator_email))
            .json(&req_body)
            .send()
            .await
            .with_context(|| format!("first-task request failed to {url}"))?;

        let status = resp.status();
        if !status.is_success() && status.as_u16() != 202 {
            let body_text = resp.text().await.unwrap_or_default();
            bail!(
                "first-task submission failed with HTTP {status}: {}",
                body_text.trim()
            );
        }

        Ok(())
    }

    pub async fn launch_and_submit(
        &self,
        environment_id: &str,
        preset_id: &str,
        workspace: &serde_json::Value,
        task: &str,
        operator_email: Option<&str>,
    ) -> Result<ManagedLaunchIdentity> {
        let launch_id = self
            .create_managed_launch(environment_id, preset_id, workspace, operator_email)
            .await?;
        let identity = self.poll_managed_launch(environment_id, &launch_id).await?;
        self.submit_first_task(environment_id, &launch_id, task, operator_email)
            .await?;
        Ok(identity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn test_pulse_agents_client_lifecycle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let poll_count = Arc::new(AtomicUsize::new(0));
        let poll_count_clone = Arc::clone(&poll_count);

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let poll_cnt = Arc::clone(&poll_count_clone);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");

                    assert!(
                        req.contains("authorization: Bearer test-token")
                            || req.contains("Authorization: Bearer test-token")
                    );

                    let (status, resp_json) =
                        if method == "POST" && path.ends_with("/managed-launches") {
                            assert!(req.contains("x-pulse-operator: op@lucid.rocks"));
                            (
                                "201 Created",
                                serde_json::json!({
                                    "launchId": "launch-12345",
                                    "state": "pending"
                                }),
                            )
                        } else if method == "GET" && path.contains("/managed-launches/launch-") {
                            let c = poll_cnt.fetch_add(1, Ordering::SeqCst);
                            if c == 0 {
                                (
                                    "200 OK",
                                    serde_json::json!({
                                        "launchId": "launch-12345",
                                        "state": "pending"
                                    }),
                                )
                            } else {
                                (
                                    "200 OK",
                                    serde_json::json!({
                                        "launchId": "launch-12345",
                                        "state": "ready",
                                        "identity": {
                                            "sessionId": "sess-launched-1",
                                            "host": "host-agent-1",
                                            "cwd": "/repo"
                                        },
                                        "turnSubmitted": false
                                    }),
                                )
                            }
                        } else if method == "POST" && path.ends_with("/first-task") {
                            ("200 OK", serde_json::json!({ "ok": true }))
                        } else {
                            ("404 Not Found", serde_json::json!({ "error": "not found" }))
                        };

                    let body_bytes = serde_json::to_vec(&resp_json).unwrap();
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body_bytes.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body_bytes).await;
                });
            }
        });

        let client = PulseAgentsClient::new(
            base_url,
            Some("test-token".into()),
            Some("https://console.pulse.lucid.rocks".into()),
            Duration::from_secs(5),
        )
        .with_poll_interval(Duration::from_millis(20));

        assert_eq!(
            client.session_url_for("sess-abc"),
            Some("https://console.pulse.lucid.rocks/sessions/sess-abc".into())
        );

        let ws = serde_json::json!({ "provider": "session" });
        let identity = client
            .launch_and_submit(
                "env-prod",
                "preset-infra",
                &ws,
                "restart cluster",
                Some("op@lucid.rocks"),
            )
            .await
            .unwrap();

        assert_eq!(identity.session_id, "sess-launched-1");
        assert_eq!(identity.host, "host-agent-1");
        assert_eq!(identity.cwd, "/repo");
    }

    #[tokio::test]
    async fn test_pulse_agents_client_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let resp_json = serde_json::json!({
                        "launchId": "launch-999",
                        "state": "failed"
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

        let client = PulseAgentsClient::new(base_url, None, None, Duration::from_secs(2))
            .with_poll_interval(Duration::from_millis(10));

        let err = client
            .poll_managed_launch("env-prod", "launch-999")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("failed during provisioning"));
    }
}
