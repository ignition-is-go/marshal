use std::sync::Arc;

use myko::prelude::{EventPublishing as _, Querying as _, RequestScoped as _};
use myko::{
    command::{CommandContext, CommandError},
    entities::client::ClientId,
    myko_item,
};
use serde::{Deserialize, Serialize};

use crate::intake::{QueuedWake, SessionIntake, default_intake_for};

/// Per-session host environment summary the shim auto-populates at startup
/// so the roster can show "which machine is this session on" without
/// every consumer running its own probe. Optional — some shims (older
/// builds, the TUI in pure-observer mode) may leave it `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct HostInfo {
    /// `gethostname()` result. Anchors the auto-room `host:<name>`.
    pub name: String,
    /// `std::env::consts::OS` — `"linux"`, `"macos"`, `"windows"`, etc.
    pub os: String,
    /// `std::env::consts::ARCH` — `"x86_64"`, `"aarch64"`, etc.
    pub arch: String,
}

myko::impl_filterable_opaque!(HostInfo);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn session_old_payload_deserializes_with_default_liveness_fields() {
        // Pre-liveness sessions persisted to events.jsonl must keep
        // working — `serde(default)` on the new fields covers it.
        // This guards the daemon's persister-replay path against
        // failing to load older Session SETs.
        let payload = serde_json::json!({
            "id": "sess-001",
            "pid": 1234,
            "cwd": "/tmp",
            "connectedAt": 1_700_000_000_000_i64,
        });
        let s: Session = serde_json::from_value(payload).expect("deserialize");
        assert_eq!(s.last_activity_at, None);
        assert_eq!(s.last_tool, None);
        assert_eq!(s.last_tool_at, None);
        assert_eq!(s.operator, None);
        assert_eq!(s.host, None);
        assert_eq!(s.agent_id, None);
        assert!(serde_json::to_value(s).unwrap().get("agentId").is_none());
    }

    #[test]
    fn session_with_liveness_round_trips() {
        let s = Session {
            id: SessionId(Arc::from("sess-002")),
            managed_presence: false,
            client_id: None,
            agent_id: None,
            pid: 4321,
            cwd: "/home/x".into(),
            git_branch: None,
            current_task: None,
            session_name: None,
            activity: None,
            kind: None,
            intake: None,
            connected_at: 1_700_000_000_000_i64,
            last_activity_at: Some(1_700_000_005_000_i64),
            last_tool: Some("send_message".into()),
            last_tool_at: Some(1_700_000_004_500_i64),
            operator: None,
            host: None,
            project: None,
            channels_enabled: None,
            acks_pushes: None,
            queued_wake: None,
            session_url: None,
            levi_task: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        // camelCase on the wire (matches the rest of the codebase).
        assert_eq!(json["lastActivityAt"], 1_700_000_005_000_i64);
        assert_eq!(json["lastTool"], "send_message");
        let back: Session = serde_json::from_value(json).unwrap();
        assert_eq!(back.last_activity_at, Some(1_700_000_005_000_i64));
        assert_eq!(back.last_tool.as_deref(), Some("send_message"));
        assert_eq!(back.last_tool_at, Some(1_700_000_004_500_i64));
    }

    #[test]
    fn session_with_identity_round_trips() {
        let s = Session {
            id: SessionId(Arc::from("sess-003")),
            managed_presence: false,
            client_id: None,
            agent_id: Some("agent/\"x\nopaque".into()),
            pid: 1,
            cwd: "/repo".into(),
            git_branch: None,
            current_task: None,
            session_name: Some("auth refactor".into()),
            activity: Some("busy".into()),
            kind: Some("interactive".into()),
            intake: Some(SessionIntake::InboxOnly),
            connected_at: 1_700_000_000_000_i64,
            last_activity_at: None,
            last_tool: None,
            last_tool_at: None,
            operator: Some("trevor".into()),
            project: None,
            host: Some(HostInfo {
                name: "laptop".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
            }),
            channels_enabled: None,
            acks_pushes: None,
            queued_wake: None,
            session_url: Some("https://example.com/sessions/s3".into()),
            levi_task: Some("lv-1234".into()),
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["operator"], "trevor");
        assert_eq!(json["agentId"], "agent/\"x\nopaque");
        assert_eq!(json["host"]["name"], "laptop");
        assert_eq!(json["host"]["os"], "linux");
        assert_eq!(json["host"]["arch"], "x86_64");
        // Human session name + live activity/kind serialize camelCase.
        assert_eq!(json["sessionName"], "auth refactor");
        assert_eq!(json["activity"], "busy");
        assert_eq!(json["kind"], "interactive");
        assert_eq!(json["intake"], "inbox_only");
        assert_eq!(json["sessionUrl"], "https://example.com/sessions/s3");
        assert_eq!(json["leviTask"], "lv-1234");
        let back: Session = serde_json::from_value(json).unwrap();
        assert_eq!(back.operator.as_deref(), Some("trevor"));
        assert_eq!(back.host.as_ref().map(|h| h.name.as_str()), Some("laptop"));
        assert_eq!(back.session_name.as_deref(), Some("auth refactor"));
        assert_eq!(back.activity.as_deref(), Some("busy"));
        assert_eq!(back.kind.as_deref(), Some("interactive"));
        assert_eq!(back.intake, Some(SessionIntake::InboxOnly));
        assert_eq!(
            back.session_url.as_deref(),
            Some("https://example.com/sessions/s3")
        );
        assert_eq!(back.levi_task.as_deref(), Some("lv-1234"));
    }

    #[test]
    fn validate_session_url_rules() {
        assert_eq!(
            validate_session_url("  https://lucid.rocks/app?x=1  ").unwrap(),
            "https://lucid.rocks/app?x=1"
        );
        assert_eq!(
            validate_session_url("http://127.0.0.1:8080/foo").unwrap(),
            "http://127.0.0.1:8080/foo"
        );
        assert_eq!(
            validate_session_url("http://[::1]:8080/foo").unwrap(),
            "http://[::1]:8080/foo"
        );
        assert!(validate_session_url("").is_err());
        assert!(validate_session_url("   ").is_err());
        assert!(validate_session_url("ftp://example.com").is_err());
        assert!(validate_session_url("https://").is_err());
        assert!(validate_session_url("http:///path").is_err());
        assert!(validate_session_url("https://example .com").is_err());
        assert!(validate_session_url("https://example.com/foo\nbar").is_err());
        assert!(validate_session_url(&format!("https://example.com/{}", "a".repeat(500))).is_err());
    }

    #[test]
    fn validate_levi_task_rules() {
        assert_eq!(validate_levi_task("  lv-6789  ").unwrap(), "lv-6789");
        assert_eq!(
            validate_levi_task("task_123.abc-def").unwrap(),
            "task_123.abc-def"
        );
        assert!(validate_levi_task("").is_err());
        assert!(validate_levi_task("   ").is_err());
        assert!(validate_levi_task(&"a".repeat(65)).is_err());
        assert_eq!(validate_levi_task(&"a".repeat(64)).unwrap().len(), 64);
        assert!(validate_levi_task("task with spaces").is_err());
        assert!(validate_levi_task("task<bad>").is_err());
        assert!(validate_levi_task("task&bad").is_err());
        assert!(validate_levi_task("task\"bad").is_err());
        assert!(validate_levi_task("task`bad").is_err());
        assert!(validate_levi_task("task\nbad").is_err());
    }
}

#[myko_item]
#[myko_public_queries(all)]
#[myko::myko_external(SET, DEL)]
#[myko_public_events(set, delete)]
pub struct Session {
    /// Durable cleanup policy, never proof of current runtime presence.
    #[serde(default)]
    pub managed_presence: bool,
    /// WebSocket client this session is currently bound to. Auto-populated
    /// by the server from the WS connection — clients send the SET command
    /// without providing it. There is intentionally no `belongs_to(Client)`
    /// cascade: sessions are durable roster entries that survive
    /// disconnects (and daemon restarts, via the disk persister). Whether
    /// a session's shim is currently live is determined by looking up
    /// `client_id` in the Client store; absent there ⇒ disconnected.
    #[myko_client_id]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<ClientId>,

    /// Self-reported embedding-agent correlation metadata, never an address or credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,

    /// OS process id of the connecting client.
    pub pid: u32,

    /// Working directory the client launched from.
    pub cwd: String,

    /// Git branch in `cwd`, if it's a repo. Pushed by the shim's HEAD watcher
    /// on checkout/switch (event-driven, not sampled at startup) so peers see
    /// branch changes mid-session, matching the operator's own statusline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,

    /// Free-form short status text, settable via the `set_status` command.
    /// Surfaces on the roster so peers can see what this session is up to
    /// without needing a separate task system.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_task: Option<String>,

    /// Human-facing session name. For Claude Code this is the operator's
    /// `/rename` value (Claude's auto-generated title until they rename),
    /// read by the shim from Claude's per-PID manifest
    /// `~/.claude/sessions/<pid>.json` (`name`) and refreshed when it
    /// changes mid-session. Distinct from `nickname` — the daemon-assigned
    /// stable handle peers ADDRESS: this is what the human *called* the
    /// session, so the roster is legible for cross-repo targeting ("which
    /// agent is doing X"). `None` for harnesses with no such manifest
    /// (Codex) or Claude builds predating it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,

    /// Live activity / turn-state, from Claude's per-PID manifest `status`:
    /// `"busy"` (processing a turn), `"idle"` (awaiting input), or `"shell"`
    /// (in a shell command). A truer "is this agent working right now" signal
    /// than `last_activity_at`, which only moves on MCP tool calls — an agent
    /// can be `busy` for minutes without touching marshal. The shim pushes it
    /// event-driven (an fs-watch on the manifest), so the roster tracks
    /// turn-state in near real time. `None` for harnesses with no such
    /// manifest (Codex) or older Claude builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,

    /// Session kind, from the manifest `kind`: `"interactive"` (a human at a
    /// terminal) or `"bg"` (a background / headless agent). Set once at
    /// registration — it doesn't change over a session's life, so no setter.
    /// `None` when unknown (no manifest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,

    /// Server-enforced intake policy controlling which peers may send direct
    /// messages or `@mentions` to this session and whether they may live-push.
    /// `None` falls back to `default_intake_for(kind, agent_id)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intake: Option<SessionIntake>,

    /// Whether queued mail may wake this session once it goes idle. `None`
    /// means the default, `QueuedWake::WhenIdle`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_wake: Option<QueuedWake>,

    /// Wall-clock millis since unix epoch when the session connected.
    pub connected_at: i64,

    /// Wall-clock millis at the most recent shim-side activity (any
    /// MCP tool call). Bumped by the shim's `Activity` tracker (the
    /// same one that gates the self-update watcher's exec swap) and
    /// flushed upstream periodically — `None` until the first push,
    /// then a sliding timestamp the roster surfaces uses to compute
    /// "did this peer do anything in the last N seconds?". Stale =
    /// candidate for the stuck-session visualization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<i64>,

    /// Name of the most recent MCP tool the shim served (e.g.
    /// "send_message", "set_status"). Captures only the tool name —
    /// no arguments, no payloads — so the roster can show "this peer
    /// last called X 3s ago" without leaking message content. Pair
    /// with `last_tool_at` for staleness reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,

    /// Wall-clock millis when `last_tool` was served. Distinct from
    /// `last_activity_at` because activity covers all shim traffic
    /// (notifications, periodic heartbeats, anything the dispatcher
    /// touches) while this is the timestamp of the last *named* MCP
    /// tool call. They typically agree, but a session that only
    /// receives notifications and never calls a tool will have a
    /// fresh `last_activity_at` and a stale `last_tool_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool_at: Option<i64>,

    /// Which human this session belongs to. Resolved by the shim:
    /// `$MARSHAL_OPERATOR` → `$USER` → `"anonymous"`. Anchors the
    /// auto-room `op:<operator>`, so peers can see "all of trevor's
    /// sessions" regardless of cwd. `None` for legacy / observer
    /// shims that don't set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,

    /// Host environment summary the shim populates at startup.
    /// Anchors the auto-room `host:<name>`. See `HostInfo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostInfo>,

    /// Project basename — the basename of the git repo root containing
    /// this session's `cwd`. Resolved by the shim at startup (the
    /// daemon can't run `git` against a remote shim's filesystem).
    /// Anchors the auto-room `project:<basename>`. `None` when `cwd`
    /// isn't inside a git repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,

    /// Whether this session can receive LIVE channel pushes — i.e. its
    /// claude was launched with `--dangerously-load-development-channels
    /// …marshal`. The shim resolves it from the parent process at startup;
    /// the daemon can't see it (it's a recipient-host launch detail).
    /// `None` = unknown (legacy shim that doesn't report it). `SendMessage`
    /// uses it to report `delivered_live` HONESTLY: a live WS client with
    /// channels OFF still can't render a push, so the message is queued to
    /// the inbox (delivered_live = false) rather than claimed as live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels_enabled: Option<bool>,

    /// Whether this session's client acks each live push itself, once it has
    /// passed it on (the Claude shim: once it has flushed it to Claude's
    /// stdin). When set, `SendMessage` leaves a pushed message unread until
    /// that ack instead of marking it read as soon as the push is handed to
    /// the connection, so a push lost before the client gets it (a connection
    /// that stops being read and then dies) comes back in the next inbox
    /// pull. What happens after the client's ack is past the daemon's view.
    /// `None` = a client that doesn't ack pushes; the daemon marks them read
    /// for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acks_pushes: Option<bool>,

    /// Optional web URL for drilling down into this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_url: Option<String>,

    /// Optional Levi task ID associated with this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levi_task: Option<String>,
}

impl Session {
    pub fn effective_intake(&self) -> SessionIntake {
        self.intake
            .unwrap_or_else(|| default_intake_for(self.kind.as_deref(), self.agent_id.as_deref()))
    }
}

/// Resolve the session a write command is acting *as*.
///
/// Two caller-identity paths converge here:
///
/// 1. **Self-identify** (`as_session = Some`): the HTTP-MCP and hook
///    paths have no connection `client_id` — an agent invoking the
///    `SendMessage` command (via 4.24 `execute`) over stock myko's HTTP
///    transport, or the daemon's `/hook/*` handlers acting on a session's
///    behalf, name the acting session explicitly. The id is the one the agent learned
///    from its SessionStart hook output (its own `session_id`).
///    Trust note: this is self-asserted — a caller can name any session
///    id. On a trusted sibling-agent mesh that's acceptable (the WS shim
///    path is no stronger), but it is the reason the daemon must not be
///    exposed off the mesh.
///
/// 2. **Connection-bound** (`as_session = None`): the WS shim path. The
///    server populated `client_id` from the live connection; we map it
///    back to the session that SET itself with that client.
///
/// Errors with an actionable message if neither resolves to a roster
/// session.
pub fn resolve_caller(
    ctx: &CommandContext,
    sessions: &[Arc<Session>],
    as_session: Option<&SessionId>,
) -> Result<Arc<Session>, CommandError> {
    if let Some(id) = as_session {
        require_console_owner(ctx, id)?;
    }
    if let Some(sid) = as_session {
        return sessions
            .iter()
            .find(|s| &s.id == sid)
            .cloned()
            .ok_or_else(|| {
                caller_err(
                    ctx,
                    &format!("asSession '{}' is not on the roster", sid.0.as_ref()),
                )
            });
    }

    let client_id = ctx.client_id().ok_or_else(|| {
        caller_err(
            ctx,
            "command needs either an `asSession` id (HTTP/self-identify) or a connected client (WS shim)",
        )
    })?;
    sessions
        .iter()
        .find(|s| {
            s.client_id
                .as_ref()
                .is_some_and(|id| id.0.as_ref() == client_id)
        })
        .cloned()
        .ok_or_else(|| {
            caller_err(
                ctx,
                &format!(
                    "caller (client {}) has no session on the roster — re-SET your Session and retry",
                    client_id,
                ),
            )
        })
}

fn caller_err(ctx: &CommandContext, message: &str) -> CommandError {
    CommandError {
        tx: ctx.tx().to_string(),
        command_id: ctx.command_id.to_string(),
        message: message.to_string(),
    }
}

#[myko::myko_command]
#[myko_public]
pub struct RegisterSession {
    pub session: Session,
}

impl myko::command::CommandHandler for RegisterSession {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<(), CommandError> {
        unreachable!("RegisterSession is server-only")
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(mut self, ctx: CommandContext) -> Result<(), CommandError> {
        self.session.client_id = ctx.client_id().map(|id| ClientId(Arc::from(id)));
        let id = self.session.id.clone();
        update_registered_session(&ctx, &id, |_| self.session)
    }
}

pub fn session_project(cwd: &str) -> Option<String> {
    cwd.rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
}

pub fn validate_session_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("session_url cannot be empty".to_string());
    }
    if trimmed.chars().count() > 512 {
        return Err("session_url exceeds maximum length of 512 characters".to_string());
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("session_url contains whitespace or control characters".to_string());
    }
    let rest = if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else {
        return Err("session_url must start with http:// or https://".to_string());
    };
    let host_part = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if host_part.starts_with('[') {
        host_part
            .find(']')
            .map(|end| &host_part[1..end])
            .unwrap_or("")
    } else {
        host_part.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err("session_url must have a non-empty host".to_string());
    }
    Ok(trimmed.to_string())
}

pub fn validate_levi_task(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("levi_task cannot be empty".to_string());
    }
    if trimmed.chars().count() > 64 {
        return Err("levi_task exceeds maximum length of 64 characters".to_string());
    }
    for ch in trimmed.chars() {
        if ch.is_control() || ch.is_whitespace() || matches!(ch, '<' | '>' | '&' | '"' | '`') {
            return Err(format!("levi_task contains invalid character: {ch:?}"));
        }
    }
    Ok(trimmed.to_string())
}

pub fn new_hook_session(id: SessionId, cwd: String, connected_at: i64) -> Session {
    Session {
        id,
        managed_presence: false,
        client_id: None,
        agent_id: None,
        pid: 0,
        project: session_project(&cwd),
        cwd,
        connected_at,
        git_branch: None,
        current_task: None,
        session_name: None,
        activity: None,
        kind: None,
        intake: None,
        session_url: None,
        levi_task: None,
        last_activity_at: None,
        last_tool: None,
        last_tool_at: None,
        operator: None,
        host: None,
        channels_enabled: None,
        acks_pushes: None,
        queued_wake: None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn update_registered_session(
    ctx: &CommandContext,
    id: &SessionId,
    update: impl FnOnce(Option<&Session>) -> Session,
) -> Result<(), CommandError> {
    require_console_owner(ctx, id)?;
    let _guard = crate::session_lifecycle_guard();
    let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
    let prior = sessions.iter().find(|s| &s.id == id).map(Arc::as_ref);
    let mut session = update(prior);
    session.managed_presence |= prior.is_some_and(|s| s.managed_presence);
    session.agent_id = session
        .agent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| prior.and_then(|s| s.agent_id.clone()));
    if session.intake.is_none() {
        session.intake = prior.and_then(|s| s.intake);
    }
    if session.queued_wake.is_none() {
        session.queued_wake = prior.and_then(|s| s.queued_wake);
    }
    session.session_url = session
        .session_url
        .as_deref()
        .and_then(|url| validate_session_url(url).ok())
        .or_else(|| prior.and_then(|s| s.session_url.clone()));
    session.levi_task = session
        .levi_task
        .as_deref()
        .and_then(|task| validate_levi_task(task).ok())
        .or_else(|| prior.and_then(|s| s.levi_task.clone()));
    ctx.emit_set(&session)
}

/// Browser console IDs are scoped to the verified durable user, with a per-tab suffix.
pub fn operator_console_prefix(user_id: &str) -> String {
    format!("console-{user_id}:")
}

#[myko::myko_command]
pub struct CloseOperatorConsole {
    pub id: SessionId,
}

impl myko::command::CommandHandler for CloseOperatorConsole {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let user = ctx
            .req
            .auth
            .as_ref()
            .and_then(|auth| auth.identity())
            .and_then(|identity| identity.user_id.as_ref())
            .ok_or_else(|| {
                CommandError::new(
                    ctx.req.tx.to_string(),
                    ctx.command_id.to_string(),
                    "Verified user required",
                )
            })?;
        if !self
            .id
            .0
            .starts_with(&operator_console_prefix(user.as_ref()))
        {
            return Err(CommandError::new(
                ctx.req.tx.to_string(),
                ctx.command_id.to_string(),
                "Console belongs to another user",
            ));
        }
        let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
        if let Some(session) = sessions.iter().find(|session| session.id == self.id) {
            ctx.emit_del(session.as_ref())?;
        }
        Ok(())
    }
}

/// Identifies the reserved, verified operator namespace rather than legacy agents.
pub fn is_operator_console(id: &str) -> bool {
    id.starts_with("console-") && id.contains(':')
}

#[myko::myko_command]
pub struct RegisterOperatorConsole {
    pub session: Session,
}
impl myko::command::CommandHandler for RegisterOperatorConsole {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<(), CommandError> {
        unreachable!("operator registration is server-only")
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn execute(mut self, ctx: CommandContext) -> Result<(), CommandError> {
        if let Some(identity) = ctx.req.auth.as_ref().and_then(|auth| auth.identity()) {
            let user = identity.user_id.as_ref().ok_or_else(|| {
                CommandError::new(
                    ctx.req.tx.to_string(),
                    ctx.command_id.to_string(),
                    "Verified user required",
                )
            })?;
            if !self
                .session
                .id
                .0
                .starts_with(&operator_console_prefix(user.as_ref()))
            {
                return Err(CommandError::new(
                    ctx.req.tx.to_string(),
                    ctx.command_id.to_string(),
                    "Console belongs to another user",
                ));
            }
            self.session.operator = identity
                .claims
                .get("verified_email")
                .and_then(|email| email.as_str())
                .map(str::to_owned);
            self.session.pid = 0;
            self.session.host = Some(HostInfo {
                name: "web-console".into(),
                os: "browser".into(),
                arch: "wasm".into(),
            });
            self.session.agent_id = None;
            self.session.channels_enabled = Some(false);
        } else {
            return Err(caller_err(&ctx, "Verified user required"));
        }
        self.session.client_id = ctx.client_id().map(|id| ClientId(Arc::from(id)));
        let id = self.session.id.clone();
        update_registered_session(&ctx, &id, |_| self.session)
    }
}

macro_rules! session_field_command {
    ($command:ident, $field:ident, $value:ty, $convert:expr) => {
        #[myko::myko_command]
        #[myko_scope(Session, write)]
        pub struct $command {
            pub id: SessionId,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub $field: $value,
        }

        impl myko::command::CommandHandler for $command {
            #[cfg(target_arch = "wasm32")]
            fn execute(self, _ctx: CommandContext) -> Result<(), CommandError> {
                unreachable!("Session field updates are server-only")
            }

            #[cfg(not(target_arch = "wasm32"))]
            fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
                update_session_field(&ctx, &self.id, |session| {
                    session.$field = ($convert)(self.$field)
                })
            }
        }
    };
}

#[cfg(not(target_arch = "wasm32"))]
fn update_session_field(
    ctx: &CommandContext,
    id: &SessionId,
    update: impl FnOnce(&mut Session),
) -> Result<(), CommandError> {
    require_console_owner(ctx, id)?;
    let _guard = crate::session_lifecycle_guard();
    let mut session = ctx
        .exec_report(GetSessionById { id: id.clone() })?
        .map(|row| (*row).clone())
        .ok_or_else(|| caller_err(ctx, &format!("Session {id} not found")))?;
    update(&mut session);
    ctx.emit_set(&session)
}

session_field_command!(
    SetSessionGitBranch,
    git_branch,
    Option<Arc<str>>,
    |value: Option<Arc<str>>| value.map(|value| value.to_string())
);
session_field_command!(
    SetSessionCurrentTask,
    current_task,
    Option<Arc<str>>,
    |value: Option<Arc<str>>| value.map(|value| value.to_string())
);
session_field_command!(
    SetSessionSessionName,
    session_name,
    Option<Arc<str>>,
    |value: Option<Arc<str>>| value.map(|value| value.to_string())
);
session_field_command!(
    SetSessionActivity,
    activity,
    Option<Arc<str>>,
    |value: Option<Arc<str>>| value.map(|value| value.to_string())
);
session_field_command!(
    SetSessionLastActivityAt,
    last_activity_at,
    Option<i64>,
    std::convert::identity
);
session_field_command!(
    SetSessionLastTool,
    last_tool,
    Option<Arc<str>>,
    |value: Option<Arc<str>>| value.map(|value| value.to_string())
);
session_field_command!(
    SetSessionLastToolAt,
    last_tool_at,
    Option<i64>,
    std::convert::identity
);
session_field_command!(
    SetSessionIntake,
    intake,
    Option<SessionIntake>,
    std::convert::identity
);
session_field_command!(
    SetSessionQueuedWake,
    queued_wake,
    Option<QueuedWake>,
    std::convert::identity
);

#[myko::myko_command]
#[myko_scope(Session, write)]
pub struct SetSessionSessionUrl {
    pub id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_url: Option<String>,
}

impl myko::command::CommandHandler for SetSessionSessionUrl {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<(), CommandError> {
        unreachable!("Session field updates are server-only")
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let validated = match self.session_url.as_deref() {
            Some(raw) => Some(validate_session_url(raw).map_err(|e| {
                CommandError::new(ctx.req.tx.to_string(), ctx.command_id.to_string(), e)
            })?),
            None => None,
        };
        update_session_field(&ctx, &self.id, |session| {
            session.session_url = validated;
        })
    }
}

#[myko::myko_command]
#[myko_scope(Session, write)]
pub struct SetSessionLeviTask {
    pub id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levi_task: Option<String>,
}

impl myko::command::CommandHandler for SetSessionLeviTask {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<(), CommandError> {
        unreachable!("Session field updates are server-only")
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let validated = match self.levi_task.as_deref() {
            Some(raw) => Some(validate_levi_task(raw).map_err(|e| {
                CommandError::new(ctx.req.tx.to_string(), ctx.command_id.to_string(), e)
            })?),
            None => None,
        };
        update_session_field(&ctx, &self.id, |session| {
            session.levi_task = validated;
        })
    }
}

macro_rules! public_session_commands {
    ($($command:ty),* $(,)?) => { $(
        #[cfg(not(target_arch = "wasm32"))]
        myko::submit! { myko::auth::public_access::PublicOperationRegistration {
            kind: myko::auth::OperationKind::Command,
            operation: <$command as myko::command::CommandIdStatic>::COMMAND_ID,
        } }
    )* };
}
public_session_commands!(
    SetSessionCurrentTask,
    SetSessionGitBranch,
    SetSessionSessionName,
    SetSessionActivity,
    SetSessionLastActivityAt,
    SetSessionLastTool,
    SetSessionLastToolAt,
    SetSessionIntake,
    SetSessionQueuedWake,
    SetSessionSessionUrl,
    SetSessionLeviTask,
    DeleteSession
);

#[cfg(not(target_arch = "wasm32"))]
myko::submit! { myko::auth::public_access::PublicOperationRegistration {
    kind: myko::auth::OperationKind::Query,
    operation: "GetAllClients",
} }

pub(crate) fn require_console_owner(
    ctx: &CommandContext,
    id: &SessionId,
) -> Result<(), CommandError> {
    if !is_operator_console(id.0.as_ref()) {
        return Ok(());
    }
    let owns = ctx
        .req
        .auth
        .as_ref()
        .and_then(|session| session.identity())
        .and_then(|identity| identity.user_id.as_ref())
        .is_some_and(|user| id.0.starts_with(&operator_console_prefix(user.as_ref())));
    if owns {
        Ok(())
    } else {
        Err(caller_err(ctx, "Verified console belongs to another user"))
    }
}

// Myko clients subscribe automatically to discover peer-server addresses.
#[cfg(not(target_arch = "wasm32"))]
myko::submit! {
    myko::auth::public_access::PublicOperationRegistration {
        kind: myko::auth::OperationKind::Query,
        operation: "GetPeerServers",
    }
}
