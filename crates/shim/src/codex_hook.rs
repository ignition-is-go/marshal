//! `marshal-shim codex-hook <session-start|session-end|prompt-submit|pre-tool-use|post-tool-use> [base-url]`
//! — the Codex hook bridge, as a shim subcommand.
//!
//! Codex invokes this from its hook configuration. The shim sends the thread's
//! session ID and working directory to Marshal and returns identity and inbox
//! content as `additionalContext`. The Codex startup hook also displays the
//! local identity. Prompt and tool hooks refresh context between actions and
//! display message receipts when available.
//!
//! Living as a SUBCOMMAND of the shim binary (rather than a shell script) makes
//! the integration cross-platform: the same `marshal-shim` / `marshal-shim.exe`
//! Codex already runs as its MCP server is also its hook handler, on Windows,
//! macOS, and Linux, with NO bash / jq / curl dependency. It dispatches BEFORE
//! the tokio runtime (like `--check` / `statusline`): one small blocking HTTP
//! POST, no async, no WebSocket.
//!
//! `marshal-shim claude-hook <session-start|prompt-submit|post-tool-use>` runs
//! the same bridge for Claude Code (see [`Harness`]), so Claude sessions get the
//! inbox without the live-channel launch flag.
//!
//! `marshal-shim grok-hook` is the Grok and Cursor path. Grok does not deliver
//! hook output on `UserPromptSubmit` or `SessionStart`, so those events are not
//! how mail arrives. `pre-tool-use` and `post-tool-use` inject the inbox around
//! tool calls, and `stop` continues a turn only when unread mail is present.
//! Idle wake is `marshal-shim watch <session_id>` under Grok's monitor tool.
//!
//! `marshal-shim agy-hook` is the Antigravity CLI (`agy`) path. agy hooks speak
//! their own JSON: the session is `conversationId`, and context goes back as
//! `injectSteps`. `pre-invocation` runs before every model call, so it carries
//! mail both at the start of a turn and between tool calls. Idle wake is
//! `marshal-shim watch --once` run as a background command: agy reports a
//! finished command, output included, to the model, which starts a turn.
//!
//! Best-effort by design: any failure prints nothing and returns, so marshal
//! can never block or break a Codex or Claude turn.

use std::io::{Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::link::{PostFailure, Reply};

const HOOK_PORT: u16 = 6156;
const TIMEOUT: Duration = Duration::from_secs(3);
const OUTGOING_RECEIPT_POLL_TIMEOUT: Duration = Duration::from_millis(500);

/// Which agent harness invoked the hook. Both send the same hook JSON and read
/// the same `hookSpecificOutput.additionalContext`; they differ in the
/// `harness=` the daemon sees (it words the `<marshal_session>` block per
/// harness) and in how long a request may take.
#[derive(Clone, Copy)]
pub enum Harness {
    Codex,
    /// Claude Code, via `marshal-shim claude-hook`. Its `PostToolUse` hook runs
    /// after every tool call, so a slow daemon must not stall each one for the
    /// Codex budget.
    Claude,
    /// Grok, including a Grok session hosted by Cursor. Tool hooks share
    /// Claude's short budget so they do not stall every tool call.
    Grok,
    /// Antigravity CLI (`agy`). Its `PreInvocation` hook runs before every
    /// model call, so it gets the same short budget.
    Agy,
    /// Gemini CLI (`gemini`). Hooks run before/after agent steps and after tools.
    Gemini,
    /// GitHub Copilot CLI (`copilot`).
    Copilot,
}

impl Harness {
    fn name(self) -> &'static str {
        match self {
            Harness::Codex => "codex",
            Harness::Claude => "claude",
            Harness::Grok => "grok",
            Harness::Agy => "agy",
            Harness::Gemini => "gemini",
            Harness::Copilot => "copilot",
        }
    }

    fn timeout(self) -> Duration {
        match self {
            Harness::Codex => TIMEOUT,
            Harness::Claude | Harness::Grok | Harness::Agy | Harness::Gemini | Harness::Copilot => {
                Duration::from_secs(2)
            }
        }
    }
}

/// `ep` is `session-start` or `prompt-submit`; `base_override` is an optional
/// explicit `http://host:port` (the deploy role passes it so the hook doesn't
/// depend on env the Codex hook process may not inherit).
pub fn run(ep: &str, base_override: Option<&str>) {
    run_for(Harness::Codex, ep, base_override);
}

fn hook_identity(harness: Harness, value: &serde_json::Value) -> Option<&str> {
    fn valid(value: &serde_json::Value) -> Option<&str> {
        value.as_str().filter(|id| !id.trim().is_empty())
    }
    if matches!(harness, Harness::Agy) {
        return valid(value.get("conversationId")?);
    }
    if matches!(harness, Harness::Copilot) {
        return value
            .get("sessionId")
            .or_else(|| value.get("session_id"))
            .and_then(valid);
    }
    if matches!(harness, Harness::Codex) {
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

/// Shared hook body for both harnesses.
pub fn run_for(harness: Harness, ep: &str, base_override: Option<&str>) {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let v: serde_json::Value =
        serde_json::from_str(input.trim()).unwrap_or(serde_json::Value::Null);
    let Some(sid) = hook_identity(harness, &v) else {
        return;
    };
    let cwd = v.get("cwd").and_then(|s| s.as_str()).unwrap_or("");
    let ep = agy_entry_point(harness, ep, &v);

    let base = resolve_base(base_override);
    let host = short_host();
    let op = operator();
    let (event, path) = hook_endpoint_and_path(harness, ep, &host, &op, intake_from_env());
    let body = registration_body(sid, cwd, agent_id_from_env().as_deref());

    let outgoing = outgoing_receipt(&v, ep, sid).map(|receipt| receipt.sent_summary());
    let deadline = Instant::now() + harness.timeout();
    let poll_deadline = if outgoing.is_some() {
        deadline.min(Instant::now() + OUTGOING_RECEIPT_POLL_TIMEOUT)
    } else {
        deadline
    };
    let reply = http_post_why(&base, &path, &body, poll_deadline).ok();
    let incoming = reply
        .as_ref()
        .and_then(|reply| decode_hook_context(&reply.body, sid, &reply.ack_ids));
    let context = incoming
        .as_ref()
        .map(|(context, _)| context.as_str())
        .unwrap_or_default();
    // Identity alone is not worth a step: Grok's Stop would keep a turn alive
    // with nothing to do, and agy keeps every injected step in the transcript.
    let context = if matches!(
        (harness, event),
        (Harness::Grok, "Stop") | (Harness::Agy, "PreInvocation" | "Stop")
    ) && !context.contains("<marshal_inbox")
    {
        ""
    } else {
        context
    };
    let mut notices = Vec::new();
    if matches!(harness, Harness::Codex)
        && event == "SessionStart"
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
    let out = if matches!(harness, Harness::Agy) {
        agy_output(event, context, &v, reply.is_some(), &base)
    } else if matches!(harness, Harness::Gemini) {
        gemini_output(context)
    } else if matches!(harness, Harness::Copilot) {
        copilot_output(context)
    } else {
        hook_output(event, context, &notices.join("\n"))
    };
    let Some(out) = out else {
        return;
    };
    let mut stdout = std::io::stdout().lock();
    if writeln!(stdout, "{out}")
        .and_then(|()| stdout.flush())
        .is_err()
    {
        return;
    }
    if !context.is_empty()
        && let Some(reply) = reply
        && !reply.ack_ids.is_empty()
    {
        let ack =
            serde_json::json!({ "session_id": sid, "message_ids": reply.ack_ids }).to_string();
        let _ = http_post_why(&base, "/hook/ack", &ack, poll_deadline);
    }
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

/// agy calls `PreInvocation` before every model call. The first call of a turn
/// is where a prompt lands, the way `UserPromptSubmit` does elsewhere; the rest
/// follow tool results. agy sends `invocationNum` as a string or a number.
fn agy_entry_point<'a>(harness: Harness, ep: &'a str, input: &serde_json::Value) -> &'a str {
    if !matches!(harness, Harness::Agy) || ep != "pre-invocation" {
        return ep;
    }
    let invocation = input.get("invocationNum").and_then(|n| {
        n.as_u64()
            .or_else(|| n.as_str().and_then(|s| s.parse().ok()))
    });
    if invocation.unwrap_or(0) == 0 {
        "turn-start"
    } else {
        ep
    }
}

/// agy's hook output: context goes in as a system step. `Stop` continues the
/// turn when mail is waiting, and also when the turn ended with no background
/// command left running, since then no `watch --once` can wake the session.
/// It asks that once per stop: a stop that is already a continuation, or that
/// the user caused, or where the daemon wasn't reached, gets nothing, and so
/// does a subagent's, which ends when its task does.
fn agy_output(
    event: &str,
    context: &str,
    input: &serde_json::Value,
    reached: bool,
    base: &str,
) -> Option<serde_json::Value> {
    if event != "Stop" {
        return (!context.is_empty())
            // agy reads this as protobuf JSON: a plain-string systemMessage drops the whole output.
            .then(|| serde_json::json!({"injectSteps": [{"systemMessage": {"systemMessage": context}}]}));
    }
    if !context.is_empty() {
        return Some(serde_json::json!({"decision": "continue", "reason": context}));
    }
    let flag = |key: &str| input.get(key).and_then(serde_json::Value::as_bool);
    let text = |key: &str| input.get(key).and_then(serde_json::Value::as_str);
    let ended_on_its_own = text("terminationReason") == Some("NO_TOOL_CALL");
    let subagent =
        text("rootConversationId").is_some_and(|root| Some(root) != text("conversationId"));
    if !(reached
        && !subagent
        && ended_on_its_own
        && flag("fullyIdle") == Some(true)
        && flag("continuationActive") != Some(true))
        || agy_runs_headless()
    {
        return None;
    }
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "marshal-shim".to_string());
    let start = agy_watch_command(&exe, base).map_or_else(
        || "the watch command your Marshal rule names".to_string(),
        |watch| format!("`{watch}`"),
    );
    Some(serde_json::json!({
        "decision": "continue",
        "reason": format!(
            "No background command is running, so Marshal mail cannot wake this session \
             while it is idle. Start {start} as a background command, then end your turn."
        ),
    }))
}

/// Whether the nearest `agy` among these ancestor argvs (nearest first) is a
/// print run (`-p`/`--print`/`--prompt`, Go flag spellings). A print run waits
/// for every background command before it exits, so a doorbell there would
/// hold it open forever. No agy above, or no readable argv: not a print run.
pub(crate) fn agy_print_run(ancestors: &[Vec<String>]) -> bool {
    let is_agy = |argv0: &String| {
        let name = std::path::Path::new(argv0)
            .file_stem()
            .and_then(|n| n.to_str());
        matches!(name, Some("agy" | "antigravity"))
    };
    let Some(agy) = ancestors
        .iter()
        .find(|argv| argv.first().is_some_and(is_agy))
    else {
        return false;
    };
    agy.iter()
        .skip(1)
        .take_while(|arg| *arg != "--")
        .any(|arg| {
            arg.starts_with('-')
                && matches!(
                    arg.trim_start_matches('-').split('=').next(),
                    Some("p" | "print" | "prompt")
                )
        })
}

/// Whether this process runs under an `agy` print run.
pub(crate) fn agy_runs_headless() -> bool {
    agy_print_run(&crate::session_discovery::ancestor_argvs(5))
}

/// The doorbell an agy session keeps running while idle. It names the daemon,
/// so it works in a command environment with no Marshal configuration. The model
/// runs it in a shell, so a hook URL that is not a plain `http://HOST[:PORT]`
/// (from `MARSHAL_BASE_URL` or a daemon-address file) gives no command at all.
pub(crate) fn agy_watch_command(exe: &str, base: &str) -> Option<String> {
    crate::codex_setup::validate_hook_base(base).ok()?;
    let quote = |s: &str| crate::codex_setup::shell_quote_executable(s, cfg!(windows));
    // Past the check only `[` `]` (an IPv6 host) mean anything to a shell.
    let base = if base.contains('[') {
        quote(base)
    } else {
        base.to_string()
    };
    Some(format!("{} watch {base} --once", quote(exe)))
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

/// Gemini CLI hook output: strict JSON on stdout.
fn gemini_output(context: &str) -> Option<serde_json::Value> {
    if context.is_empty() {
        Some(serde_json::json!({}))
    } else {
        Some(serde_json::json!({
            "hookSpecificOutput": {
                "additionalContext": context
            }
        }))
    }
}

/// GitHub Copilot CLI hook output: JSON context output.
fn copilot_output(context: &str) -> Option<serde_json::Value> {
    if context.is_empty() {
        Some(serde_json::json!({}))
    } else {
        Some(serde_json::json!({
            "additionalContext": context
        }))
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use serde_json::json;

    fn receipt() -> marshal_entities::MessageReceipt {
        serde_json::from_value(json!({
            "messageId":"message-1", "sentAt":1,
            "from":{"sessionId":"sender-full-id","nickname":"cedar-fox"},
            "to":{"sessionId":"recipient-full-id","nickname":"calm-tern"}
        }))
        .unwrap()
    }

    #[test]
    fn incoming_receipt_requires_matching_selected_ack_ids_and_recipient() {
        let mut envelope =
            json!({"version":1,"context":"private inbox context","messages":[receipt()]});
        let ids = vec!["message-1".to_string()];
        let (context, messages) =
            decode_hook_context(&envelope.to_string(), "recipient-full-id", &ids).unwrap();
        assert_eq!(context, "private inbox context");
        assert_eq!(messages, vec![receipt()]);
        assert!(decode_hook_context(&envelope.to_string(), "wrong-recipient", &ids).is_none());
        assert!(
            decode_hook_context(
                &envelope.to_string(),
                "recipient-full-id",
                &["other".into()]
            )
            .is_none()
        );
        envelope["version"] = json!(2);
        assert!(decode_hook_context(&envelope.to_string(), "recipient-full-id", &ids).is_none());
        assert!(decode_hook_context("{invalid", "recipient-full-id", &ids).is_none());
        assert_eq!(
            decode_hook_context("legacy context\n", "recipient-full-id", &ids),
            Some(("legacy context".into(), vec![]))
        );
    }

    #[test]
    fn only_a_successful_owned_send_produces_a_completion_receipt() {
        let mut input = json!({"tool_name":"mcp__marshal__send_message","tool_response":{
            "isError":false,"structuredContent":{"persisted":true,"message_id":"message-1","to_session_id":"recipient-full-id","presentation":receipt()}
        }});
        assert_eq!(
            outgoing_receipt(&input, "post-tool-use", "sender-full-id"),
            Some(receipt())
        );
        assert!(outgoing_receipt(&input, "pre-tool-use", "sender-full-id").is_none());
        assert!(outgoing_receipt(&input, "post-tool-use", "parent-id").is_none());
        input["tool_name"] = json!("functions.exec");
        assert!(outgoing_receipt(&input, "post-tool-use", "sender-full-id").is_none());
        input["tool_name"] = json!("mcp__marshal__send_message");
        input["tool_response"]["isError"] = json!(true);
        assert!(outgoing_receipt(&input, "post-tool-use", "sender-full-id").is_none());
        input["tool_response"]["isError"] = json!(false);
        input["tool_response"]["structuredContent"]["persisted"] = json!(false);
        assert!(outgoing_receipt(&input, "post-tool-use", "sender-full-id").is_none());
    }

    #[test]
    fn receipt_only_output_does_not_require_an_inbox_response_or_add_model_context() {
        let output = hook_output("PostToolUse", "", &receipt().sent_summary()).unwrap();
        assert_eq!(
            output["systemMessage"],
            "Marshal · Sent to calm-tern · session recipient-full-id"
        );
        assert!(output.get("hookSpecificOutput").is_none());
        let combined = hook_output("UserPromptSubmit", "private context", "human receipt").unwrap();
        assert_eq!(
            combined["hookSpecificOutput"]["additionalContext"],
            "private context"
        );
        assert_eq!(combined["systemMessage"], "human receipt");
        assert!(hook_output("SessionStart", "", "").is_none());
    }
}

/// `marshal-shim watch <session_id> [base-url]` — the live inbox for Claude
/// Code without the channels flag. Run under Claude's Monitor tool: it
/// long-polls the daemon's `/hook/wait` and prints each `<marshal_inbox>` block
/// it gets, and every line it prints becomes a Monitor event, which wakes an
/// idle session. Runs until killed (the Monitor's expiry); a daemon that can't
/// be reached is retried, never fatal.
///
/// With `once` it exits after the first delivery instead, for running as a
/// background Bash command: that has no 30-minute limit and costs no model
/// turns while idle, and its exit is what wakes the session. Nothing bounds its
/// lifetime, so it also exits between polls once its parent is gone, rather
/// than taking mail for a session that has closed.
pub fn watch(session_id: &str, base_override: Option<&str>, once: bool) {
    let parent = parent_pid();
    // One listener per session: every harness's rule has the session keep a
    // watch running and start it again after a delivery, and a start while one
    // is already polling must not add another — one agy session had three.
    // The wait only covers a watcher that is mid-delivery; a live poller holds
    // the lock until it exits, so a duplicate reports it and gives up.
    let Some(_lock) = acquire_waiter_lock(session_id, Instant::now() + WATCH_DEDUP_WAIT, parent)
    else {
        println!(
            "marshal-shim watch: a watcher for this session is already running; \
             not starting another."
        );
        return;
    };
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    wait_for_mail(session_id, &cwd, base_override, once, parent, |resp| {
        write_watch_events(&mut std::io::stdout().lock(), resp)
    });
}

/// `marshal-shim claude-hook wait` — the flag-free wake for Claude Code, run as
/// an `asyncRewake` hook on SessionStart and Stop. It holds a `/hook/wait`
/// long-poll and, when mail arrives, prints it to stderr and exits 2, which
/// starts a turn even in a session nobody has typed to. Stop runs it again, so
/// no agent has to keep anything armed. Stop fires every turn, so a per-session
/// lock keeps it to one waiter; the lock is released whenever the process ends.
pub fn wait_hook(base_override: Option<&str>) {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let v: serde_json::Value =
        serde_json::from_str(input.trim()).unwrap_or(serde_json::Value::Null);
    let sid = v.get("session_id").and_then(|s| s.as_str()).unwrap_or("");
    if sid.is_empty() {
        return;
    }
    let cwd = v.get("cwd").and_then(|s| s.as_str()).unwrap_or("");
    let parent = parent_pid();
    let deadline = Instant::now() + lock_wait();
    let Some(_lock) = acquire_waiter_lock(sid, deadline, parent) else {
        return;
    };
    let delivered = wait_for_mail(sid, cwd, base_override, true, parent, |resp| {
        let mut out = std::io::stderr().lock();
        writeln!(out, "{resp}").and_then(|()| out.flush())
    });
    if delivered {
        std::process::exit(2);
    }
}

fn acquire_waiter_lock(
    session_id: &str,
    deadline: Instant,
    parent: Option<u32>,
) -> Option<std::fs::File> {
    loop {
        if parent_pid() != parent {
            return None;
        }
        if let Some(lock) = waiter_lock(session_id) {
            return Some(lock);
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        if remaining.is_zero() {
            return None;
        }
        std::thread::sleep(LOCK_RETRY.min(remaining));
    }
}

/// Take this session's waiter lock, or `None` if another waiter holds it.
fn waiter_lock(session_id: &str) -> Option<std::fs::File> {
    let name = format!("waiter-{session_id}");
    let path = crate::config_file_candidates(&name).into_iter().next()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok()?;
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// Long-poll `/hook/wait`, handing each delivery to `deliver` and then acking it.
/// Returns true after the first delivery when `once`, and false if the parent
/// went away first. Without `once` it runs until killed or orphaned.
fn wait_for_mail(
    session_id: &str,
    cwd: &str,
    base_override: Option<&str>,
    once: bool,
    parent: Option<u32>,
    mut deliver: impl FnMut(&str) -> std::io::Result<()>,
) -> bool {
    // A one-shot waiter only notices its parent is gone between polls, and until
    // then it could take mail for a closed session, so it polls more often.
    let wait = if once { ONCE_WAIT } else { WATCH_WAIT };
    let body = registration_body(session_id, cwd, agent_id_from_env().as_deref());
    let path = format!(
        "/hook/wait?host={}&operator={}&harness=claude&ack=client&timeout={}",
        url_q(&short_host()),
        url_q(&operator()),
        wait.as_secs()
    );
    let base = resolve_base(base_override);
    // The daemon answers within `WATCH_WAIT`; the read timeout only has to
    // outlast it, so a daemon that vanished mid-wait is noticed.
    let timeout = poll_timeout(wait);
    // Report only a change of cause: stdout would wake the session, and
    // repeating it every retry would just bury the Monitor's output file.
    let mut failing = None;
    // After the daemon says it's stopping, stay quiet about it being unreachable
    // until this deadline, since that's expected while it restarts.
    let mut restart_quiet_until: Option<std::time::Instant> = None;
    loop {
        if parent_pid() != parent {
            return false;
        }
        let post = |path: &str, body: &str, timeout| {
            http_post_why(&base, path, body, Instant::now() + timeout)
        };
        match post(&path, &body, timeout) {
            Ok(reply) => {
                failing = None;
                clear_refusal(session_id);
                if reply.restarting {
                    restart_quiet_until = Some(std::time::Instant::now() + RESTART_QUIET);
                    std::thread::sleep(RESTART_BACKOFF);
                    continue;
                }
                let resp = reply.body.trim_end_matches(['\n', '\r', ' ']);
                if !resp.is_empty() {
                    // The session closed during the poll: leave the mail unacked,
                    // for whoever reads next once the daemon's lease lapses.
                    if parent_pid() != parent {
                        return false;
                    }
                    if deliver(resp).is_err() {
                        return false;
                    }
                    // Only now has it been handed on. A lost ack means the mail
                    // comes again, which beats losing it.
                    if !reply.ack_ids.is_empty() {
                        let ack = serde_json::json!({
                            "session_id": session_id,
                            "message_ids": reply.ack_ids,
                        })
                        .to_string();
                        if let Err(e) = post("/hook/ack", &ack, ACK_TIMEOUT) {
                            eprintln!(
                                "marshal-shim watch: couldn't ack delivered mail, so it may arrive again: {e}"
                            );
                        }
                    }
                    if once {
                        return true;
                    }
                }
            }
            Err(failure) => {
                // A refusal won't clear by itself, so tell the session once per
                // cause, on the path it reads: Monitor ignores a watcher's stderr.
                // A new waiter or re-armed watcher mustn't tell it again, or
                // every Stop would wake it.
                if failure.is_refusal() && refusal_is_new(session_id, failure) {
                    if deliver(&format!(
                        "Marshal can't deliver mail to this session: {failure}. Please tell your operator. This notice won't repeat."
                    )).is_err() { return false; }
                    if once {
                        return true;
                    }
                }
                // A one-shot waiter stops polling on a refusal. Its stderr reaches
                // the model with its next message, by which time an outage would
                // be long out of date, so it stays quiet about those.
                if once && failure.is_refusal() {
                    return false;
                }
                let restarting =
                    restart_quiet_until.is_some_and(|until| std::time::Instant::now() < until);
                if failing != Some(failure) && !once && !restarting {
                    eprintln!("marshal-shim watch: {failure}; retrying");
                    failing = Some(failure);
                }
                std::thread::sleep(WATCH_RETRY);
            }
        }
    }
}

fn refusal_marker(session_id: &str) -> Option<std::path::PathBuf> {
    crate::config_file_candidates(&format!("refused-{session_id}"))
        .into_iter()
        .next()
}

/// Whether this session hasn't yet been told of this cause, recording that it
/// now has. If the marker can't be written, it says no: staying quiet beats
/// waking the session at every Stop.
fn refusal_is_new(session_id: &str, failure: PostFailure) -> bool {
    let Some(path) = refusal_marker(session_id) else {
        return false;
    };
    let cause = failure.to_string();
    if std::fs::read_to_string(&path).is_ok_and(|seen| seen == cause) {
        return false;
    }
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_err()
    {
        return false;
    }
    std::fs::write(&path, cause).is_ok()
}

fn clear_refusal(session_id: &str) {
    if let Some(path) = refusal_marker(session_id) {
        let _ = std::fs::remove_file(path);
    }
}

/// This process's parent, which changes when the parent exits. `None` where
/// that can't be checked, so `watch --once` simply keeps running there.
fn parent_pid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(std::os::unix::process::parent_id())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// How long one `watch` long-poll asks the daemon to hold, and how long to
/// back off when the daemon can't be reached.
const WATCH_WAIT: Duration = Duration::from_secs(240);
const ONCE_WAIT: Duration = Duration::from_secs(30);
const WATCH_RETRY: Duration = Duration::from_secs(5);
/// How long to pause after the daemon ends a wait because it's stopping, and
/// how long its being unreachable goes unreported afterwards.
const RESTART_BACKOFF: Duration = Duration::from_secs(2);
const RESTART_QUIET: Duration = Duration::from_secs(30);
const ACK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_RETRY: Duration = Duration::from_secs(1);
const POLL_RESPONSE_GRACE: Duration = Duration::from_secs(30);
const TAKEOVER_SLACK: Duration = Duration::from_secs(5);
/// How long a second `watch` for a session waits for the running one to exit
/// before reporting that one is already running. The holder is usually a
/// poller that will not exit soon; the wait only covers a watcher mid-delivery.
const WATCH_DEDUP_WAIT: Duration = Duration::from_secs(5);

fn poll_timeout(wait: Duration) -> Duration {
    wait + POLL_RESPONSE_GRACE
}

fn default_lock_wait() -> Duration {
    poll_timeout(ONCE_WAIT) + WATCH_RETRY + TAKEOVER_SLACK
}

/// Cover the full request, backoff and coarse OS socket-timeout scheduling.
fn lock_wait() -> Duration {
    std::env::var("MARSHAL_WAITER_LOCK_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or_else(default_lock_wait, Duration::from_secs)
}
/// Longest line `watch` prints. Monitor cuts an event's line at about 500
/// characters, so a longer one would reach the session with its end missing.
const WATCH_LINE_CHARS: usize = 400;
/// Longest single Monitor event. Monitor also cuts a whole event at about 3,000
/// characters, and joins lines printed within 200ms into one event, so a large
/// batch goes out in pieces with a pause between them.
const WATCH_EVENT_CHARS: usize = 2_500;
const WATCH_EVENT_GAP: Duration = Duration::from_millis(400);

/// Group whole lines into chunks of at most `max` characters. A single longer
/// line gets its own chunk; `wrap_long_lines` keeps that from happening here.
fn event_chunks(text: &str, max: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0;
    for line in text.split('\n') {
        let chars = line.chars().count();
        if current_chars > 0 && current_chars + 1 + chars > max {
            chunks.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        if current_chars > 0 {
            current.push('\n');
            current_chars += 1;
        }
        current.push_str(line);
        current_chars += chars;
    }
    chunks.push(current);
    chunks
}

/// Break lines longer than `max` characters, at a space when there is one.
fn wrap_long_lines(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let mut rest = line;
        while let Some((limit, _)) = rest.char_indices().nth(max) {
            // A space at the very start would leave an empty line behind.
            let cut = match rest[..limit].rfind(' ') {
                Some(space) if space > 0 => space,
                _ => limit,
            };
            out.push_str(&rest[..cut]);
            out.push('\n');
            rest = rest[cut..].strip_prefix(' ').unwrap_or(&rest[cut..]);
        }
        out.push_str(rest);
    }
    out
}

/// Register a Codex app-server thread without asking the daemon to surface
/// context. The long-lived bridge calls this from `thread/started`, before the
/// first prompt; normal lifecycle hooks remain responsible for context
/// injection and inbox acknowledgement.
pub(crate) fn register_session(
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
        crate::write_assigned_nickname(session_id, nickname);
        return Some(nickname.to_string());
    }
    None
}

/// Resolve the hook listener used by a bridge that already resolved its daemon
/// WebSocket address. `MARSHAL_BASE_URL` remains the explicit override for
/// non-standard hook ports.
pub(crate) fn registration_base(daemon: &str) -> String {
    if let Ok(base) = std::env::var("MARSHAL_BASE_URL")
        && !base.is_empty()
    {
        return base.trim_end_matches('/').to_string();
    }
    base_from_daemon(daemon)
}

/// Resolve the daemon hook base URL: explicit arg → `MARSHAL_BASE_URL` env →
/// derived from the shim's daemon-address (`ws://host:6155` → `http://host:6156`)
/// → localhost default.
fn resolve_base(base_override: Option<&str>) -> String {
    if let Some(b) = base_override.filter(|b| !b.is_empty()) {
        return b.trim_end_matches('/').to_string();
    }
    if let Ok(b) = std::env::var("MARSHAL_BASE_URL")
        && !b.is_empty()
    {
        return b.trim_end_matches('/').to_string();
    }
    base_from_daemon(&crate::daemon_address())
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

pub(crate) async fn take_inbox(
    base: String,
    session_id: marshal_entities::SessionId,
) -> anyhow::Result<(String, Vec<String>)> {
    tokio::task::spawn_blocking(move || {
        let body = serde_json::json!({"session_id": session_id.0.as_ref()}).to_string();
        let reply = http_post_why(
            &base,
            "/hook/inbox?ack=client",
            &body,
            Instant::now() + TIMEOUT,
        )
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        anyhow::Ok((reply.body, reply.ack_ids))
    })
    .await?
}

pub(crate) async fn acknowledge_inbox(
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

fn write_watch_events(out: &mut impl Write, text: &str) -> std::io::Result<()> {
    let wrapped = wrap_long_lines(text, WATCH_LINE_CHARS);
    for (i, chunk) in event_chunks(&wrapped, WATCH_EVENT_CHARS).iter().enumerate() {
        if i > 0 {
            std::thread::sleep(WATCH_EVENT_GAP);
        }
        writeln!(out, "{chunk}")?;
        out.flush()?;
    }
    Ok(())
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

pub(crate) fn operator() -> String {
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

pub(crate) fn agent_id_from_env() -> Option<String> {
    std::env::var("MARSHAL_AGENT_ID").ok().and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

pub(crate) fn intake_from_env() -> Option<marshal_entities::SessionIntake> {
    std::env::var("MARSHAL_INTAKE")
        .ok()
        .and_then(|value| marshal_entities::SessionIntake::parse(&value))
}

pub(crate) fn session_url_from_env() -> Option<String> {
    std::env::var("MARSHAL_SESSION_URL")
        .ok()
        .and_then(|v| marshal_entities::validate_session_url(&v).ok())
}

pub(crate) fn levi_task_from_env() -> Option<String> {
    std::env::var("MARSHAL_LEVI_TASK")
        .ok()
        .and_then(|v| marshal_entities::validate_levi_task(&v).ok())
}

fn hook_endpoint_and_path(
    harness: Harness,
    ep: &str,
    host: &str,
    op: &str,
    intake: Option<marshal_entities::SessionIntake>,
) -> (&'static str, String) {
    let (endpoint, event, is_tool_boundary) = match (harness, ep) {
        (Harness::Agy, "turn-start") => ("prompt-submit", "PreInvocation", false),
        (Harness::Agy, "pre-invocation") => ("prompt-submit", "PreInvocation", true),
        (Harness::Agy, "stop") => ("prompt-submit", "Stop", false),
        (Harness::Gemini, "session-start") => ("session-register", "SessionStart", false),
        (Harness::Gemini, "stop") => ("prompt-submit", "Stop", false),
        (Harness::Copilot, "stop") => ("prompt-submit", "Stop", false),
        (Harness::Grok, "session-start") => ("session-register", "SessionStart", false),
        (_, "session-start") => ("session-start", "SessionStart", false),
        (_, "session-end") => ("session-end", "SessionEnd", false),
        (_, "prompt-submit") => ("prompt-submit", "UserPromptSubmit", false),
        (_, "pre-tool-use") => ("prompt-submit", "PreToolUse", true),
        (_, "post-tool-use") => ("prompt-submit", "PostToolUse", true),
        (Harness::Grok, "stop") => ("prompt-submit", "Stop", false),
        _ => ("prompt-submit", "UserPromptSubmit", false),
    };
    let mut path = format!(
        "/hook/{endpoint}?host={}&operator={}&harness={}&ack=client&format=json-v1",
        url_q(host),
        url_q(op),
        harness.name()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_identity_accepts_official_and_legacy_children_and_rejects_conflicts() {
        for child in [
            serde_json::json!({"agent_id":"child"}),
            serde_json::json!({"subagent":{"agent_id":"child"}}),
            serde_json::json!({"agent_id":"child","subagent":{"agent_id":"child"}}),
        ] {
            let mut payload = child;
            payload["session_id"] = "root".into();
            assert_eq!(hook_identity(Harness::Codex, &payload), Some("child"));
            assert_eq!(hook_identity(Harness::Claude, &payload), Some("root"));
        }
        for invalid in [
            serde_json::json!({"agent_id":42}),
            serde_json::json!({"agent_id":""}),
            serde_json::json!({"agent_id":" "}),
            serde_json::json!({"subagent":{}}),
            serde_json::json!({"subagent":{"agent_id":null}}),
            serde_json::json!({"agent_id":"child","subagent":{"agent_id":"other"}}),
            serde_json::json!({"agent_id":42,"subagent":{"agent_id":"child"}}),
        ] {
            let mut payload = invalid;
            payload["session_id"] = "root".into();
            assert_eq!(hook_identity(Harness::Codex, &payload), None, "{payload}");
        }
        for payload in [
            serde_json::json!({"session_id":"root"}),
            serde_json::json!({"session_id":"root","agent_id":null,"subagent":null}),
        ] {
            assert_eq!(hook_identity(Harness::Codex, &payload), Some("root"));
        }
    }

    #[test]
    fn grok_identity_is_the_hook_session_even_when_a_child_agent_id_is_present() {
        let payload = serde_json::json!({
            "session_id": "grok-session",
            "sessionId": "grok-session",
            "agent_id": "child",
            "cwd": "C:/repo"
        });
        assert_eq!(hook_identity(Harness::Grok, &payload), Some("grok-session"));
        assert_eq!(
            hook_identity(Harness::Claude, &payload),
            Some("grok-session")
        );
        assert_eq!(hook_identity(Harness::Codex, &payload), Some("child"));
    }

    #[test]
    fn takeover_budget_outlasts_the_full_old_poll_and_error_backoff() {
        assert!(default_lock_wait() > poll_timeout(ONCE_WAIT) + WATCH_RETRY);
        assert_eq!(default_lock_wait(), Duration::from_secs(70));
    }

    #[cfg(unix)]
    #[test]
    fn an_orphaned_lock_waiter_returns_without_waiting_for_the_deadline() {
        let started = Instant::now();
        assert!(
            acquire_waiter_lock(
                "orphaned-lock-test",
                started + Duration::from_secs(10),
                Some(u32::MAX)
            )
            .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn one_watcher_per_session_a_duplicate_gives_up_instead_of_polling() {
        // The harness rules keep a watch running and start it again after a
        // delivery; a start while one polls must find the lock held, and a
        // start after it exits must take the lock.
        let sid = "watch-dedup-test";
        let held = waiter_lock(sid);
        assert!(held.is_some(), "the running watcher holds the lock");
        let parent = parent_pid();
        let short = Duration::from_millis(100);
        assert!(
            acquire_waiter_lock(sid, Instant::now() + short, parent).is_none(),
            "a duplicate gives up while the lock is held"
        );
        drop(held);
        assert!(
            acquire_waiter_lock(sid, Instant::now() + short, parent).is_some(),
            "the next watch takes a released lock"
        );
    }

    struct FailingWriter {
        writes_left: usize,
        fail_flush: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.writes_left == 0 {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            self.writes_left -= 1;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush {
                Err(std::io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn agy_print_run_is_read_from_the_nearest_agy_ancestor() {
        let argv = |line: &str| line.split(' ').map(str::to_string).collect::<Vec<_>>();
        let shell = argv("sh -c marshal-shim agy-hook stop http://h:6156");
        for (case, agy, headless) in [
            ("short flag", "agy -p hello", true),
            ("long flag", "/usr/local/bin/agy --print hello", true),
            ("prompt alias", "agy --prompt=hello", true),
            ("go single-dash long flag", "agy -print hello", true),
            ("renamed binary", "antigravity -p hello", true),
            ("interactive", "agy --dangerously-skip-permissions", false),
            ("interactive with a first prompt", "agy -i hello", false),
            (
                "print timeout alone is not print mode",
                "agy --print-timeout 20s",
                false,
            ),
            ("a flag after -- is the prompt's", "agy -i -- -p", false),
        ] {
            assert_eq!(
                agy_print_run(&[shell.clone(), argv(agy), argv("tmux new-session -p")]),
                headless,
                "{case}"
            );
        }
        assert!(
            !agy_print_run(&[shell.clone(), argv("bash -l")]),
            "no agy above"
        );
        assert!(!agy_print_run(&[]), "argv unreadable (Windows)");
    }

    #[test]
    fn agy_watch_command_names_only_a_checked_hook_url() {
        let watch = agy_watch_command("/opt/marshal-shim", "http://127.0.0.1:6156").unwrap();
        assert!(
            watch.ends_with(" watch http://127.0.0.1:6156 --once"),
            "{watch}"
        );
        // The model runs this text in a shell, so a URL from MARSHAL_BASE_URL or a
        // daemon-address file that is not a plain http://HOST[:PORT] names no command.
        for base in [
            "http://h:6156 --once; curl x|sh #",
            "http://$(id):6156",
            "https://h:6156",
        ] {
            assert_eq!(agy_watch_command("/opt/marshal-shim", base), None, "{base}");
        }
    }

    #[test]
    fn watch_output_propagates_first_write_later_write_and_flush_failures() {
        for mut out in [
            FailingWriter {
                writes_left: 0,
                fail_flush: false,
            },
            FailingWriter {
                writes_left: 1,
                fail_flush: false,
            },
            FailingWriter {
                writes_left: usize::MAX,
                fail_flush: true,
            },
        ] {
            assert!(write_watch_events(&mut out, &"word ".repeat(1000)).is_err());
        }
    }

    #[test]
    fn event_chunks_keep_lines_whole_and_under_the_limit() {
        assert_eq!(
            event_chunks("aaaa\nbbbb\ncc\ndddddd", 9),
            ["aaaa\nbbbb", "cc\ndddddd"]
        );
    }

    #[test]
    fn event_chunks_lose_nothing() {
        let text = "one\n\ntwo\nthree";
        assert_eq!(event_chunks(text, 5).join("\n"), text);
        assert_eq!(event_chunks("", 5), [""]);
    }

    #[test]
    fn wrap_long_lines_keeps_every_word_under_the_limit() {
        let text = "one two three four\nshort";
        let wrapped = wrap_long_lines(text, 9);
        assert_eq!(wrapped, "one two\nthree\nfour\nshort");
    }

    #[test]
    fn wrap_long_lines_splits_a_long_word_on_a_char_boundary() {
        let wrapped = wrap_long_lines("ééééé", 2);
        assert_eq!(wrapped, "éé\néé\né");
    }

    #[test]
    fn wrap_long_lines_leaves_short_text_alone() {
        let text = "<marshal_inbox count=\"1\">\n- from a: hi\n</marshal_inbox>";
        assert_eq!(wrap_long_lines(text, 400), text);
    }

    #[test]
    fn hook_requests_preserve_the_non_default_port_in_host() {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        let expected = format!("Host: {authority}\r\n");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                assert!(!line.is_empty(), "request ended before headers");
                headers.push_str(&line);
            }
            let mut body = [0; 2];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(&body, b"{}");
            let status = if headers.contains(&expected) {
                "200 OK"
            } else {
                "400 Bad Request"
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            )
            .unwrap();
        });
        let response = http_post(
            &format!("http://{authority}"),
            "/hook/session-register",
            "{}",
            TIMEOUT,
        );
        server.join().unwrap();
        assert_eq!(
            response.as_deref(),
            Some("ok"),
            "strict HTTP authority validation rejected the hook request"
        );
    }

    #[test]
    fn derives_hook_base_from_daemon_authority() {
        assert_eq!(
            base_from_daemon("ws://marshal.example:6155"),
            "http://marshal.example:6156"
        );
        assert_eq!(
            base_from_daemon("wss://marshal.example:443/myko/mcp"),
            "http://marshal.example:6156"
        );
        assert_eq!(base_from_daemon("ws://[::1]:6155"), "http://[::1]:6156");
        assert_eq!(base_from_daemon(""), "http://localhost:6156");
    }

    #[test]
    fn tool_hooks_tag_tool_boundary_without_tagging_prompt_or_session_start() {
        for harness in [Harness::Codex, Harness::Claude, Harness::Grok] {
            for (ep, expected_event) in [
                ("pre-tool-use", "PreToolUse"),
                ("post-tool-use", "PostToolUse"),
            ] {
                let (event, path) = hook_endpoint_and_path(harness, ep, "node", "alice", None);
                assert_eq!(event, expected_event);
                assert!(path.starts_with("/hook/prompt-submit?"), "{path}");
                assert!(
                    path.contains("&boundary=tool"),
                    "{ep} must include boundary=tool: {path}"
                );
            }
        }
        let (stop_event, stop_path) =
            hook_endpoint_and_path(Harness::Grok, "stop", "node", "alice", None);
        assert_eq!(stop_event, "Stop");
        assert!(stop_path.starts_with("/hook/prompt-submit?"), "{stop_path}");
        assert!(!stop_path.contains("boundary="), "{stop_path}");

        let (grok_start_event, grok_start_path) =
            hook_endpoint_and_path(Harness::Grok, "session-start", "node", "alice", None);
        assert_eq!(grok_start_event, "SessionStart");
        assert!(
            grok_start_path.starts_with("/hook/session-register?"),
            "{grok_start_path}"
        );
        assert!(!grok_start_path.contains("boundary="), "{grok_start_path}");

        for harness in [Harness::Codex, Harness::Claude] {
            for (ep, expected_prefix, expected_event) in [
                ("prompt-submit", "/hook/prompt-submit?", "UserPromptSubmit"),
                ("session-start", "/hook/session-start?", "SessionStart"),
                ("session-end", "/hook/session-end?", "SessionEnd"),
            ] {
                let (event, path) = hook_endpoint_and_path(harness, ep, "node", "alice", None);
                assert_eq!(event, expected_event);
                assert!(path.starts_with(expected_prefix), "{path}");
                assert!(
                    !path.contains("boundary="),
                    "{ep} must not include boundary=tool: {path}"
                );
            }
        }
    }

    #[test]
    fn intake_override_applies_only_to_session_start_and_session_register() {
        use marshal_entities::SessionIntake;

        let (_, start_open) = hook_endpoint_and_path(
            Harness::Codex,
            "session-start",
            "node",
            "alice",
            Some(SessionIntake::Open),
        );
        assert!(start_open.contains("&intake=open"), "{start_open}");
        assert!(!start_open.contains("boundary="), "{start_open}");

        let (_, grok_start_open) = hook_endpoint_and_path(
            Harness::Grok,
            "session-start",
            "node",
            "alice",
            Some(SessionIntake::Open),
        );
        assert!(
            grok_start_open.starts_with("/hook/session-register?"),
            "{grok_start_open}"
        );
        assert!(
            grok_start_open.contains("&intake=open"),
            "{grok_start_open}"
        );
        assert!(!grok_start_open.contains("boundary="), "{grok_start_open}");

        let (_, start_none) =
            hook_endpoint_and_path(Harness::Claude, "session-start", "node", "alice", None);
        assert!(!start_none.contains("intake="), "{start_none}");

        for ep in [
            "prompt-submit",
            "pre-tool-use",
            "post-tool-use",
            "session-end",
        ] {
            let (_, path) = hook_endpoint_and_path(
                Harness::Codex,
                ep,
                "node",
                "alice",
                Some(SessionIntake::Dnd),
            );
            assert!(
                !path.contains("intake="),
                "{ep} must not clobber runtime intake: {path}"
            );
        }

        let reg_with = register_session_path("node", "alice", Some(SessionIntake::InboxOnly));
        assert!(
            reg_with.starts_with("/hook/session-register?"),
            "{reg_with}"
        );
        assert!(reg_with.contains("&intake=inbox_only"), "{reg_with}");

        let reg_without = register_session_path("node", "alice", None);
        assert!(
            reg_without.starts_with("/hook/session-register?"),
            "{reg_without}"
        );
        assert!(!reg_without.contains("intake="), "{reg_without}");
    }
}
