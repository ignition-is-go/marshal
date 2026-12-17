//! Hook protocol and client-ack delivery. The local adapter confirms stdout
//! was flushed before the service acknowledges the batch to Marshal.
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::link::{PostFailure, Reply};

const HOOK_PORT: u16 = 6156;
const TIMEOUT: Duration = Duration::from_secs(3);
const OUTGOING_RECEIPT_POLL_TIMEOUT: Duration = Duration::from_millis(500);
fn hook_identity(value: &serde_json::Value) -> Option<&str> {
    fn valid(value: &serde_json::Value) -> Option<&str> {
        value.as_str().filter(|id| !id.trim().is_empty())
    }
    {
        let top = value.get("agent_id").filter(|value| !value.is_null());
        let legacy = value.get("subagent").filter(|value| !value.is_null());
        let top = match top {
            Some(value) => Some(valid(value)?),
            None => None,
        };
        let legacy = match legacy {
            Some(value) => Some(valid(value.get("agent_id")?)?),
            None => None,
        };
        if let Some(id) = top.or(legacy) {
            if top.zip(legacy).is_some_and(|(top, legacy)| top != legacy) {
                return None;
            }
            return Some(id);
        }
    }
    valid(value.get("session_id")?)
}

pub struct Delivery {
    pub output: serde_json::Value,
    pub session: String,
    pub ids: Vec<String>,
}

pub fn prepare(base: &str, ep: &str, v: serde_json::Value) -> Option<Delivery> {
    let sid = hook_identity(&v)?;
    let cwd = v.get("cwd").and_then(|s| s.as_str()).unwrap_or("");

    let host = short_host();
    let op = operator();
    let (event, path) = hook_endpoint_and_path(ep, &host, &op, intake_from_env());
    let body = registration_body(sid, cwd, agent_id_from_env().as_deref());

    let outgoing = outgoing_receipt(&v, ep, sid).map(|receipt| receipt.sent_summary());
    let deadline = Instant::now() + TIMEOUT;
    let poll_deadline = if outgoing.is_some() {
        deadline.min(Instant::now() + OUTGOING_RECEIPT_POLL_TIMEOUT)
    } else {
        deadline
    };
    let reply = http_post_why(base, &path, &body, poll_deadline).ok();
    let incoming = reply
        .as_ref()
        .and_then(|reply| decode_hook_context(&reply.body, sid, &reply.ack_ids));
    let context = incoming
        .as_ref()
        .map(|(context, _)| context.as_str())
        .unwrap_or_default();
    let mut notices = Vec::new();
    if event == "SessionStart"
        && let Some(nickname) = context_nickname(context, sid)
    {
        let display_id: String = sid.chars().filter(|ch| !ch.is_control()).collect();
        notices.push(format!("Marshal · {nickname} · session {display_id}"));
    }
    if let Some((_, receipts)) = &incoming {
        let notice = marshal_entities::received_summary(receipts);
        if !notice.is_empty() {
            notices.push(notice);
        }
    }
    if let Some(outgoing) = outgoing {
        notices.push(outgoing);
    }

    let output = hook_output(event, context, &notices.join("\n"))?;
    let ids = if context.is_empty() {
        Vec::new()
    } else {
        reply?.ack_ids
    };
    Some(Delivery {
        output,
        session: sid.to_owned(),
        ids,
    })
}
#[derive(serde::Deserialize)]
struct HookEnvelope {
    version: u8,
    context: String,
    messages: Vec<marshal_entities::MessageReceipt>,
}

fn decode_hook_context(
    body: &str,
    session_id: &str,
    ack_ids: &[String],
) -> Option<(String, Vec<marshal_entities::MessageReceipt>)> {
    let body = body.trim_end_matches(['\n', '\r', ' ']);
    if !body.trim_start().starts_with('{') {
        return Some((body.to_string(), Vec::new()));
    }
    let envelope: HookEnvelope = serde_json::from_str(body).ok()?;
    if envelope.version != 1
        || envelope.messages.len() != ack_ids.len()
        || envelope
            .messages
            .iter()
            .map(|receipt| &receipt.message_id)
            .collect::<std::collections::HashSet<_>>()
            .len()
            != envelope.messages.len()
        || envelope.messages.iter().any(|receipt| {
            receipt.to.session_id != session_id
                || receipt.from.session_id.is_empty()
                || !ack_ids.contains(&receipt.message_id)
        })
    {
        return None;
    }
    Some((envelope.context, envelope.messages))
}

fn outgoing_receipt(
    input: &serde_json::Value,
    ep: &str,
    session_id: &str,
) -> Option<marshal_entities::MessageReceipt> {
    if ep != "post-tool-use" || input.get("tool_name")?.as_str()? != "mcp__marshal__send_message" {
        return None;
    }
    let response = input.get("tool_response")?;
    if response.get("isError").is_some_and(|value| value != false) {
        return None;
    }
    let fallback;
    let result = if let Some(value) = response.get("structuredContent") {
        value
    } else {
        let text = response
            .get("content")?
            .as_array()?
            .first()?
            .get("text")?
            .as_str()?;
        fallback = serde_json::from_str::<serde_json::Value>(text).ok()?;
        &fallback
    };
    if result.get("persisted")? != true {
        return None;
    }
    let receipt: marshal_entities::MessageReceipt =
        serde_json::from_value(result.get("presentation")?.clone()).ok()?;
    if receipt.from.session_id != session_id
        || receipt.to.session_id.is_empty()
        || result.get("message_id")?.as_str()? != receipt.message_id
        || result.get("to_session_id")?.as_str()? != receipt.to.session_id
    {
        return None;
    }
    Some(receipt)
}

// The daemon puts the authoritative identity before any peer-provided context.
fn context_nickname<'a>(context: &'a str, session_id: &str) -> Option<&'a str> {
    let (nickname, rest) = context
        .strip_prefix("<marshal_session nickname=\"")?
        .split_once("\" id=\"")?;
    let id = rest.split_once("\">")?.0;
    (id == session_id
        && !nickname.is_empty()
        && nickname.len() <= 128
        && nickname
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
    .then_some(nickname)
}

fn hook_output(event: &str, context: &str, notice: &str) -> Option<serde_json::Value> {
    if context.is_empty() && notice.is_empty() {
        return None;
    }
    let mut output = serde_json::json!({});
    if !context.is_empty() {
        output["hookSpecificOutput"] =
            serde_json::json!({"hookEventName": event, "additionalContext": context});
    }
    if !notice.is_empty() {
        output["systemMessage"] = serde_json::json!(notice);
    }
    Some(output)
}

/// Register a Codex app-server thread without asking the daemon to surface
/// context. The long-lived bridge calls this from `thread/started`, before the
/// first prompt; normal lifecycle hooks remain responsible for context
/// injection and inbox acknowledgement.
pub fn register_session(
    base: &str,
    session_id: &str,
    cwd: &str,
    agent_id: Option<&str>,
) -> Option<String> {
    let body = registration_body(session_id, cwd, agent_id);
    let path = register_session_path(&short_host(), &operator(), intake_from_env());
    let response = http_post(base, &path, &body, TIMEOUT)?;
    if let Ok(identity) = serde_json::from_str::<serde_json::Value>(&response)
        && identity.get("session_id").and_then(|v| v.as_str()) == Some(session_id)
        && let Some(nickname) = identity
            .get("nickname")
            .and_then(|v| v.as_str())
            .filter(|nickname| !nickname.is_empty())
    {
        return Some(nickname.to_string());
    }
    None
}

/// Resolve the hook listener used by a bridge that already resolved its daemon
/// WebSocket address. `MARSHAL_BASE_URL` remains the explicit override for
/// non-standard hook ports.
pub fn registration_base(daemon: &str) -> String {
    if let Ok(base) = std::env::var("MARSHAL_BASE_URL")
        && !base.is_empty()
    {
        return base.trim_end_matches('/').to_string();
    }
    base_from_daemon(daemon)
}
fn base_from_daemon(daemon: &str) -> String {
    let authority = daemon
        .strip_prefix("ws://")
        .or_else(|| daemon.strip_prefix("wss://"))
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("");
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.find(']')
            .map(|end| &authority[..=end + 1])
            .unwrap_or(authority)
    } else {
        authority
            .rsplit_once(':')
            .filter(|(_, port)| port.parse::<u16>().is_ok())
            .map(|(host, _)| host)
            .unwrap_or(authority)
    };
    let host = if host.is_empty() { "localhost" } else { host };
    format!("http://{host}:{HOOK_PORT}")
}

/// Blocking HTTP/1.1 POST with a complete Content-Length response.
/// One deadline covers resolution, connection, writes and framed reads.
fn http_post(base: &str, path: &str, body: &str, timeout: Duration) -> Option<String> {
    http_post_why(base, path, body, Instant::now() + timeout)
        .ok()
        .map(|reply| reply.body)
}

pub async fn acknowledge_inbox(
    base: String,
    session_id: marshal_entities::SessionId,
    message_ids: Vec<String>,
) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || {
        let body =
            serde_json::json!({"session_id": session_id.0.as_ref(), "message_ids": message_ids})
                .to_string();
        http_post_why(&base, "/hook/ack", &body, Instant::now() + TIMEOUT)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        anyhow::Ok(())
    })
    .await?
}

/// [`http_post`], saying why it failed.
fn http_post_why(
    base: &str,
    path: &str,
    body: &str,
    deadline: Instant,
) -> Result<Reply, PostFailure> {
    let left = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(PostFailure::Unreachable)
    };
    let hostport = base
        .strip_prefix("http://")
        .ok_or(PostFailure::Unreachable)?
        .trim_end_matches('/');
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| PostFailure::Unreachable)?),
        None => (hostport, 80),
    };
    let addrs =
        resolve_within(format!("{host}:{port}"), left()?).ok_or(PostFailure::Unreachable)?;
    let mut stream =
        crate::link::connect_any(addrs.as_slice(), deadline).ok_or(PostFailure::Unreachable)?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut bytes = req.as_bytes();
    while !bytes.is_empty() {
        stream
            .set_write_timeout(Some(left()?))
            .map_err(|_| PostFailure::Unreachable)?;
        let written = stream.write(bytes).map_err(|_| PostFailure::Unreachable)?;
        if written == 0 {
            return Err(PostFailure::Unreachable);
        }
        bytes = &bytes[written..];
    }
    crate::link::read_reply(&mut stream, deadline)
}

fn resolve_within(hostport: String, limit: Duration) -> Option<Vec<SocketAddr>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(hostport.to_socket_addrs().map(Iterator::collect));
    });
    rx.recv_timeout(limit).ok()?.ok()
}

fn short_host() -> String {
    std::env::var("MARSHAL_HOST")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            gethostname::gethostname()
                .into_string()
                .ok()
                .and_then(|h| h.split('.').next().map(str::to_string))
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "codex".to_string())
}

pub fn operator() -> String {
    std::env::var("MARSHAL_OPERATOR")
        .or_else(|_| std::env::var("USER"))
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "codex".to_string())
}

/// Minimal percent-encoding for a query-parameter value (host / operator).
/// Emails (`@`) and hostnames are safe; we only need to neutralise the few
/// characters that would break the query string.
fn url_q(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'@' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn agent_id_from_env() -> Option<String> {
    std::env::var("MARSHAL_AGENT_ID").ok().and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

pub fn intake_from_env() -> Option<marshal_entities::SessionIntake> {
    std::env::var("MARSHAL_INTAKE")
        .ok()
        .and_then(|value| marshal_entities::SessionIntake::parse(&value))
}

pub fn session_url_from_env() -> Option<String> {
    std::env::var("MARSHAL_SESSION_URL")
        .ok()
        .and_then(|v| marshal_entities::validate_session_url(&v).ok())
}

pub fn levi_task_from_env() -> Option<String> {
    std::env::var("MARSHAL_LEVI_TASK")
        .ok()
        .and_then(|v| marshal_entities::validate_levi_task(&v).ok())
}

fn hook_endpoint_and_path(
    ep: &str,
    host: &str,
    op: &str,
    intake: Option<marshal_entities::SessionIntake>,
) -> (&'static str, String) {
    let (endpoint, event, is_tool_boundary) = match ep {
        "session-start" => ("session-start", "SessionStart", false),
        "session-end" => ("session-end", "SessionEnd", false),
        "prompt-submit" => ("prompt-submit", "UserPromptSubmit", false),
        "pre-tool-use" => ("prompt-submit", "PreToolUse", true),
        "post-tool-use" => ("prompt-submit", "PostToolUse", true),
        _ => ("prompt-submit", "UserPromptSubmit", false),
    };
    let mut path = format!(
        "/hook/{endpoint}?host={}&operator={}&harness={}&ack=client&format=json-v1",
        url_q(host),
        url_q(op),
        "codex"
    );
    if is_tool_boundary {
        path.push_str("&boundary=tool");
    }
    if matches!(endpoint, "session-start" | "session-register")
        && let Some(mode) = intake
    {
        path.push_str("&intake=");
        path.push_str(mode.as_str());
    }
    (event, path)
}

fn register_session_path(
    host: &str,
    op: &str,
    intake: Option<marshal_entities::SessionIntake>,
) -> String {
    let mut path = format!(
        "/hook/session-register?host={}&operator={}&harness=codex",
        url_q(host),
        url_q(op)
    );
    if let Some(mode) = intake {
        path.push_str("&intake=");
        path.push_str(mode.as_str());
    }
    path
}

fn registration_body(session_id: &str, cwd: &str, agent_id: Option<&str>) -> String {
    let mut body = serde_json::json!({ "session_id": session_id, "cwd": cwd });
    if let Some(agent_id) = agent_id {
        body["agent_id"] = agent_id.into();
    }
    if let Some(session_url) = session_url_from_env() {
        body["session_url"] = session_url.into();
    }
    if let Some(levi_task) = levi_task_from_env() {
        body["levi_task"] = levi_task.into();
    }
    body.to_string()
}

/// A real held wait makes the daemon report wake=waiting to other agents.
/// The daemon leases this batch until acknowledgement. Forward the batch
/// directly to Codex, since a second inbox read would skip the leased IDs.
/// Dropping this future closes the wait socket.
pub async fn wait_for_interrupt(base: String, sid: String, cwd: String) -> anyhow::Result<Reply> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let authority = base
        .strip_prefix("http://")
        .ok_or_else(|| anyhow::anyhow!("invalid hook base"))?;
    let path = format!(
        "/hook/wait?ack=client&timeout=45&harness=codex&host={}&operator={}",
        url_q(&short_host()),
        url_q(&operator())
    );
    let body = serde_json::json!({"session_id":sid,"cwd":cwd}).to_string();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = tokio::time::timeout(TIMEOUT, async {
        let addr = if authority.contains("]:")
            || (!authority.starts_with('[') && authority.contains(':'))
        {
            authority.to_owned()
        } else {
            format!("{authority}:80")
        };
        let mut socket = tokio::net::TcpStream::connect(addr).await?;
        socket.write_all(request.as_bytes()).await?;
        std::io::Result::Ok(socket.take(crate::link::MAX_RESPONSE_BYTES as u64 + 1))
    })
    .await??;
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(52), stream.read_to_end(&mut bytes)).await??;
    let reply = crate::link::parse_response(&bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(reply)
}
