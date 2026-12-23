//! MCP tool + resource dispatch.
//!
//! Read paths are MCP resources (`marshal://whoami`, `marshal://roster`,
//! `marshal://rooms`, `marshal://messages?...`); they're idempotent
//! fetches with no side effects. Write paths are MCP tools
//! (`send_message`, `broadcast`, `join_room`, `leave_room`,
//! `set_status`, `set_intake`, `ack_messages`); they mutate.
//!
//! All write tools route through server-side commands so validation +
//! persistence happen in one place. Read resources also call server
//! commands (the `ReadMessages` family is server-side too) but expose
//! the result as a resource read instead of a tool call.

use crate::mcp::{
    Handler, METHOD_NOT_FOUND, Notifier, ResourceContent, ResourceDef, ResourceError,
    ResourceFuture, ToolDef, ToolError, ToolFuture, ToolOutcome,
};
use hyphae::{Cell, CellImmutable, Gettable, Signal, Watchable};
use marshal_entities::{
    AckMessages, AckMessagesResult, BroadcastMessage, BroadcastMessageResult, DeliveryMode,
    IntakeContext, IntakeDecision, JoinRoom, JoinRoomResult, LeaveRoom, LeaveRoomResult,
    LivePushStatus, MessageId, MessageView, QueuedWake, ReadMessages, ReadMessagesResult, Room,
    RoomId, RoomMember, SendMessage, SendMessageResult, Session, SessionId, SessionIntake,
    SetSessionCurrentTask, SetSessionIntake, SetSessionQueuedWake, evaluate_intake,
    render_room_description, render_room_name,
};
use myko::client::MykoClient;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct ToolHost {
    pub client: Arc<MykoClient>,
    pub pid: u32,
    pub cwd: String,
    /// True under the Codex harness. Codex gives the shim no connection
    /// identity and disk discovery is unreliable, so the shim owns no Session
    /// and request metadata binds each call to its active thread. Older clients
    /// without metadata use explicit `asSession` from the latest hook context.
    pub is_codex: bool,
    /// Roster label for an unbound session. `codex` or `grok`; both use
    /// `asSession` because the MCP process is not the mailbox.
    pub harness: &'static str,
    /// The shim's local copy of its Session entity. Mutations
    /// (set_status) update this and re-emit a SET event so the
    /// server's view stays in sync. A placeholder under Codex (never
    /// published — the SessionStart hook owns the real Session row).
    pub session: Arc<Mutex<Session>>,
    /// Long-lived watch_query subscriptions held warm so resources
    /// can read a primed cache without racing the server's first
    /// response.
    pub sessions_cell: Cell<Vec<Arc<Session>>, CellImmutable>,
    pub rooms_cell: Cell<Vec<Arc<Room>>, CellImmutable>,
    pub members_cell: Cell<Vec<Arc<RoomMember>>, CellImmutable>,
    /// Daemon-assigned handles, keyed by session id. Read instead of
    /// recomputing so a wordlist change never desyncs the shim from the roster.
    pub nicknames_cell: Cell<Vec<Arc<marshal_entities::SessionNickname>>, CellImmutable>,
    /// Which sessions the daemon sees holding a wait, for the roster's `wake`.
    pub wake_watchers_cell: Cell<Vec<Arc<marshal_entities::WakeWatcher>>, CellImmutable>,
}

/// The daemon-assigned handle for `session_id`, read from the SessionNickname
/// cell. Falls back to the computed candidate for the brief window before the
/// daemon has assigned one — they agree in the common case, and the assigned
/// value is authoritative once present.
fn handle_for(host: &ToolHost, session_id: &str) -> String {
    handle_from(&host.nicknames_cell.get(), session_id)
}

fn handle_from(nicknames: &[Arc<marshal_entities::SessionNickname>], session_id: &str) -> String {
    nicknames
        .iter()
        .find(|n| n.id.0.as_ref() == session_id)
        .map(|n| n.nickname.clone())
        .unwrap_or_else(|| marshal_entities::nickname(session_id))
}

/// Resolve a nickname against the exact session/nickname snapshot used by the
/// shim's roster resource. Returning the canonical id prevents a daemon with a
/// stale nickname view from silently routing the visible handle to another
/// session. Non-nickname tokens remain server-resolved (exact id, operator, or
/// id prefix).
fn resolve_visible_nickname(
    sessions: &[Arc<Session>],
    nicknames: &[Arc<marshal_entities::SessionNickname>],
    token: &str,
) -> Result<Option<SessionId>, String> {
    let matches: Vec<_> = sessions
        .iter()
        .filter(|session| handle_from(nicknames, session.id.0.as_ref()) == token)
        .collect();
    match matches.as_slice() {
        [] => Ok(None),
        [session] => Ok(Some(session.id.clone())),
        _ => Err(format!(
            "nickname `{token}` is ambiguous in the current roster; use an exact session id"
        )),
    }
}

pub struct CoordHandler {
    pub host: Arc<ToolHost>,
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

impl Handler for CoordHandler {
    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        args: &'a Value,
        _notifier: &'a Notifier,
    ) -> ToolFuture<'a> {
        let host = Arc::clone(&self.host);
        let args = args.clone();
        let name = name.to_string();
        Box::pin(async move {
            match name.as_str() {
                "set_status" => set_status(&host, &args).await,
                "set_intake" => set_intake(&host, &args).await,
                "set_queued_wake" => set_queued_wake(&host, &args).await,
                "send_message" => send_message(&host, &args).await,
                "broadcast" => broadcast(&host, &args).await,
                "join_room" => join_room(&host, &args).await,
                "leave_room" => leave_room(&host, &args).await,
                "ack_messages" => ack_messages(&host, &args).await,
                other => Err(ToolError {
                    code: METHOD_NOT_FOUND,
                    message: format!("unknown tool: {other}"),
                    data: None,
                }),
            }
        })
    }

    fn call_tool_with_meta<'a>(
        &'a self,
        name: &'a str,
        args: &'a Value,
        meta: &'a Value,
        notifier: &'a Notifier,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            let args = bind_codex_caller(self.host.is_codex, args, meta)?;
            self.call_tool(name, &args, notifier).await
        })
    }

    fn read_resource<'a>(&'a self, uri: &'a str) -> ResourceFuture<'a> {
        self.read_resource_with_meta(uri, &Value::Null)
    }

    fn read_resource_with_meta<'a>(&'a self, uri: &'a str, meta: &'a Value) -> ResourceFuture<'a> {
        let host = Arc::clone(&self.host);
        let uri = uri.to_string();
        Box::pin(async move {
            let mut parsed = ParsedUri::parse(&uri)?;
            if let Some(id) = codex_thread_id(host.is_codex, meta)
                .map_err(|e| ResourceError::invalid_params(e.message))?
            {
                parsed.query.remove("as_session");
                parsed.query.insert("asSession".into(), id.into());
            }
            match parsed.path.as_str() {
                "whoami" => Ok(read_whoami(&host, &uri, &parsed.query)),
                "roster" => Ok(read_roster(&host, &uri, &parsed.query).await),
                "rooms" => Ok(read_rooms(&host, &uri)),
                "messages" => read_messages(&host, &uri, &parsed.query).await,
                other => Err(ResourceError {
                    code: METHOD_NOT_FOUND,
                    message: format!("no resource at 'marshal://{other}'"),
                    data: None,
                }),
            }
        })
    }
}

// =============================================================================
// Resource implementations (read-only)
// =============================================================================

fn read_whoami(
    host: &ToolHost,
    uri: &str,
    query: &std::collections::HashMap<String, String>,
) -> ResourceContent {
    // Under Codex the shim holds no connection identity — `host.session` is a
    // placeholder id, so reporting it here would tell the agent the WRONG roster
    // nickname. The authoritative identity is the one the SessionStart hook
    // injected in the <marshal_session> block; the agent names it via ?asSession=,
    // exactly as it does on write tools. With the id we return the live roster row.
    if host.is_codex {
        let as_session = query
            .get("asSession")
            .or_else(|| query.get("as_session"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        return match as_session {
            Some(sid) => {
                let sessions = host.sessions_cell.get();
                match sessions.iter().find(|s| s.id.0.as_ref() == sid) {
                    Some(s) => json_resource(
                        uri,
                        json!({
                            "session_id": s.id.0.as_ref(),
                            "nickname": handle_for(host, s.id.0.as_ref()),
                            "session_name": s.session_name,
                            "activity": s.activity,
                            "kind": s.kind,
                            "intake": s.effective_intake().as_str(),
                            "pid": s.pid,
                            "cwd": s.cwd,
                            "operator": s.operator,
                            "agent_id": s.agent_id,
                            "session_url": s.session_url,
                            "levi_task": s.levi_task,
                            "host": s.host,
                            "harness": host.harness,
                        }),
                    ),
                    // Given, but not on the roster yet (SessionStart hook lag).
                    None => json_resource(
                        uri,
                        json!({
                            "session_id": sid,
                            "nickname": handle_for(host, sid),
                            "harness": host.harness,
                            "note": "This id isn't on the live roster yet (the SessionStart hook may not have registered it); identity is derived from the id.",
                        }),
                    ),
                }
            }
            None => json_resource(
                uri,
                json!({
                    "session_id": null,
                    "nickname": null,
                    "harness": host.harness,
                    "note": format!(
                        "Under {} this MCP server isn't told which session it serves. Your identity is the session_id in your <marshal_session> block — pass it as ?asSession=<id> here (marshal://whoami?asSession=<id>) and as asSession=<id> on every write tool.",
                        harness_product(host.harness)
                    ),
                }),
            ),
        };
    }
    let snapshot = host.session.lock().unwrap().clone();
    let intake = snapshot.effective_intake();
    let agent_id = host
        .sessions_cell
        .get()
        .iter()
        .find(|s| s.id == snapshot.id)
        .and_then(|s| s.agent_id.clone())
        .or(snapshot.agent_id);
    let session_url = host
        .sessions_cell
        .get()
        .iter()
        .find(|s| s.id == snapshot.id)
        .and_then(|s| s.session_url.clone())
        .or(snapshot.session_url);
    let levi_task = host
        .sessions_cell
        .get()
        .iter()
        .find(|s| s.id == snapshot.id)
        .and_then(|s| s.levi_task.clone())
        .or(snapshot.levi_task);
    json_resource(
        uri,
        json!({
            "session_id": snapshot.id.0.as_ref(),
            "nickname": handle_for(host, snapshot.id.0.as_ref()),
            "session_name": snapshot.session_name,
            "activity": snapshot.activity,
            "kind": snapshot.kind,
            "intake": intake.as_str(),
            "pid": host.pid,
            "cwd": host.cwd,
            "operator": snapshot.operator,
            "agent_id": agent_id,
            "session_url": session_url,
            "levi_task": levi_task,
            "host": snapshot.host,
        }),
    )
}

async fn read_roster(
    host: &ToolHost,
    uri: &str,
    query: &std::collections::HashMap<String, String>,
) -> ResourceContent {
    let caller_id = if host.is_codex {
        query
            .get("asSession")
            .or_else(|| query.get("as_session"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| SessionId(Arc::from(s)))
    } else {
        Some(host.session.lock().unwrap().id.clone())
    };
    let presence_fut = await_command(
        host.client.send_command::<
            marshal_entities::ReadManagedPresence,
            marshal_entities::ManagedPresenceSnapshot,
        >(&marshal_entities::ReadManagedPresence {}),
        Duration::from_secs(3),
    );
    let direct_msgs_fut = async {
        let sid = caller_id?;
        let cmd = ReadMessages {
            room: None,
            from: None,
            to_session: Some(sid.clone()),
            inbox: false,
            sent: false,
            unread: false,
            thread_id: None,
            since: None,
            limit: Some(500),
            as_session: host.is_codex.then_some(sid),
        };
        await_command(
            host.client
                .send_command::<ReadMessages, ReadMessagesResult>(&cmd),
            Duration::from_secs(3),
        )
        .await
        .ok()
        .map(|result| result.messages)
    };
    let (presence, direct_messages) = tokio::join!(presence_fut, direct_msgs_fut);
    let views = direct_messages.unwrap_or_default();
    json_resource(
        uri,
        build_roster_value(host, query, presence.as_ref().ok(), &views),
    )
}

fn build_roster_value(
    host: &ToolHost,
    query: &std::collections::HashMap<String, String>,
    presence: Option<&marshal_entities::ManagedPresenceSnapshot>,
    direct_messages: &[MessageView],
) -> Value {
    let sessions: Vec<Arc<Session>> = host.sessions_cell.get();
    let rooms: Vec<Arc<Room>> = host.rooms_cell.get();
    let members: Vec<Arc<RoomMember>> = host.members_cell.get();
    let nicknames = host.nicknames_cell.get();
    let watchers = host.wake_watchers_cell.get();
    let (me, caller_session) = if host.is_codex {
        let as_session = query
            .get("asSession")
            .or_else(|| query.get("as_session"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let found = as_session.and_then(|sid| {
            sessions
                .iter()
                .find(|s| s.id.0.as_ref() == sid)
                .map(|s| (**s).clone())
        });
        (as_session.map(str::to_string), found)
    } else {
        let local = host.session.lock().unwrap().clone();
        (Some(local.id.0.to_string()), Some(local))
    };
    let intake_ctx = caller_session.as_ref().map(|caller| {
        IntakeContext::from_views(&sessions, &rooms, &members, &caller.id, direct_messages)
    });
    let only_reachable = query
        .get("reachable")
        .map(|v| parse_bool(v))
        .unwrap_or(false);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let view: Vec<Value> = sessions
        .iter()
        .filter_map(|s| {
            let is_self = me.as_deref() == Some(s.id.0.as_ref());
            let reachable = caller_session
                .as_ref()
                .zip(intake_ctx.as_ref())
                .map(|(caller, ctx)| {
                    !matches!(
                        evaluate_intake(
                            caller,
                            s,
                            DeliveryMode::Interrupt,
                            None,
                            ctx,
                            |id| handle_from(&nicknames, id.0.as_ref()),
                        ),
                        IntakeDecision::Reject { .. }
                    )
                });
            if only_reachable && !is_self && reachable == Some(false) {
                return None;
            }
            let session_rooms: Vec<&str> = members
                .iter()
                .filter(|m| m.session_id == s.id)
                .map(|m| m.room_id.0.as_ref())
                .collect();
            let mut row = json!({
                "session_id": s.id.0.as_ref(),
                "nickname": handle_from(&nicknames, s.id.0.as_ref()),
                "is_self": is_self,
                "pid": s.pid,
                "cwd": s.cwd,
                "git_branch": s.git_branch,
                "current_task": s.current_task,
                "session_name": s.session_name,
                "activity": s.activity,
                "kind": s.kind,
                "intake": s.effective_intake().as_str(),
                "operator": s.operator,
                "agent_id": s.agent_id,
                "session_url": s.session_url,
                "levi_task": s.levi_task,
                "managed_presence": s.managed_presence,
                "runtime_present": presence.and_then(|snapshot| if snapshot.sessions.contains(&s.id) { Some(true) } else { s.managed_presence.then_some(false) }),
                "host": s.host,
                "project": s.project,
                "connected_at": s.connected_at,
                // Liveness — so an AGENT reading the roster (not just the human
                // UI) can tell an actively-working peer from an idle one or a
                // ghost pending sweep. Raw activity timestamps + a derived
                // "how long since last seen" (falls back to connected_at).
                "last_activity_at": s.last_activity_at,
                "last_activity_ms_ago": s.last_activity_at.map(|at| now_ms.saturating_sub(at)),
                "last_tool": s.last_tool,
                "last_tool_at": s.last_tool_at,
                "last_seen_ms_ago": now_ms - s.last_activity_at.unwrap_or(s.connected_at),
                // Would a message wake it? `waiting` is observed by the daemon; `channel`
                // and `busy` are declared by the session, which can claim anything.
                "wake": marshal_entities::wake_state(s, &watchers, now_ms).as_str(),
                "rooms": session_rooms,
            });
            if let Some(is_reachable) = reachable {
                row["reachable"] = json!(is_reachable);
            }
            Some(row)
        })
        .collect();
    json!({ "sessions": view })
}

fn read_rooms(host: &ToolHost, uri: &str) -> ResourceContent {
    let rooms: Vec<Arc<Room>> = host.rooms_cell.get();
    let members: Vec<Arc<RoomMember>> = host.members_cell.get();
    let sessions: Vec<Arc<Session>> = host.sessions_cell.get();
    let view: Vec<Value> = rooms
        .iter()
        .map(|r| {
            let room_members: Vec<Value> = members
                .iter()
                .filter(|m| m.room_id == r.id)
                .map(|m| {
                    let member = sessions.iter().find(|s| s.id == m.session_id);
                    json!({
                        "session_id": m.session_id.0.as_ref(),
                        "host": member.and_then(|s| s.host.as_ref().map(|h| h.name.clone())),
                        "cwd": member.map(|s| s.cwd.clone()),
                        "joined_at": m.joined_at,
                    })
                })
                .collect();
            json!({
                "room_id": r.id.0.as_ref(),
                "name": render_room_name(&r.name),
                "description": r.description.as_deref().map(render_room_description),
                "kind": r.kind,
                "created_at": r.created_at,
                "members": room_members,
            })
        })
        .collect();
    json_resource(uri, json!({ "rooms": view }))
}

async fn read_messages(
    host: &ToolHost,
    uri: &str,
    query: &std::collections::HashMap<String, String>,
) -> Result<ResourceContent, ResourceError> {
    // Under Codex the shim has no connection identity, so the daemon can't resolve
    // whose inbox/sent to read — the agent names itself via ?asSession= (the same id
    // it passes to write tools). Every other harness resolves the caller from the WS
    // connection, so this stays None.
    let as_session = if host.is_codex {
        match query
            .get("asSession")
            .or_else(|| query.get("as_session"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(sid) => Some(SessionId(Arc::from(sid))),
            None => {
                return Err(ResourceError::invalid_params(format!(
                    "Under {}, marshal://messages needs your session id: pass \
                         ?asSession=<the id from your <marshal_session> block>, e.g. \
                         marshal://messages?asSession=<id>&inbox=true. (This MCP server \
                         isn't told which session it serves.)",
                    harness_product(host.harness)
                )));
            }
        }
    } else {
        None // WS path: caller resolved from the connection
    };
    let cmd = ReadMessages {
        room: query
            .get("room")
            .cloned()
            .map(|s| RoomId(Arc::from(s.as_str()))),
        from: query
            .get("from")
            .cloned()
            .map(|s| SessionId(Arc::from(s.as_str()))),
        to_session: query
            .get("to_session")
            .cloned()
            .map(|s| SessionId(Arc::from(s.as_str()))),
        inbox: query.get("inbox").map(|v| parse_bool(v)).unwrap_or(false),
        sent: query.get("sent").map(|v| parse_bool(v)).unwrap_or(false),
        unread: query.get("unread").map(|v| parse_bool(v)).unwrap_or(false),
        thread_id: query
            .get("thread_id")
            .or_else(|| query.get("threadId"))
            .cloned(),
        since: query.get("since").and_then(|s| s.parse::<i64>().ok()),
        limit: query.get("limit").and_then(|s| s.parse::<u32>().ok()),
        as_session,
    };
    let cell = host
        .client
        .send_command::<ReadMessages, ReadMessagesResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(ResourceError::invalid_params)?;
    Ok(json_resource(uri, json!(result)))
}

// =============================================================================
// Tool implementations (writes)
// =============================================================================

/// Bind each request independently: a shared MCP process can serve a parent and
/// its forks concurrently. Never cache the last thread or trust arguments._meta.
/// Codex sets params._meta.threadId outside the model's tool arguments.
fn bind_codex_caller(is_codex: bool, args: &Value, meta: &Value) -> Result<Value, ToolError> {
    let mut args = args.clone();
    if let Some(thread_id) = codex_thread_id(is_codex, meta)? {
        let object = args
            .as_object_mut()
            .ok_or_else(|| ToolError::invalid_params("tool arguments must be an object"))?;
        object.remove("as_session");
        object.insert("asSession".into(), Value::String(thread_id.into()));
    }
    // Older Codex clients omit threadId; retain explicit identity compatibility.
    Ok(args)
}

fn codex_thread_id(is_codex: bool, meta: &Value) -> Result<Option<&str>, ToolError> {
    if !is_codex {
        return Ok(None);
    }
    meta.get("threadId")
        .map(|id| {
            id.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError::invalid_params("invalid Codex request metadata threadId"))
        })
        .transpose()
}

/// The session a write command acts AS. Request metadata has already replaced
/// model-supplied identity when the Codex client provides it. Other harnesses
/// resolve their caller from the WS connection.
fn caller(host: &ToolHost, args: &Value) -> Result<Option<SessionId>, ToolError> {
    if !host.is_codex {
        return Ok(None);
    }
    let s = args
        .get("asSession")
        .or_else(|| args.get("as_session"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ToolError::invalid_params(
                "missing `asSession`: pass your own marshal session id (shown in the \
                 <marshal_session> block at session start) so peers know who sent this",
            )
        })?;
    Ok(Some(SessionId(Arc::from(s))))
}

async fn set_status(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let text = arg_str(args, "text", "set_status: missing `text`")?;
    let new_task = if text.is_empty() {
        None
    } else {
        Some(Arc::<str>::from(text.as_str()))
    };
    // Codex: target the agent's own session (asSession); else our own row.
    let id = caller(host, args)?.unwrap_or_else(|| host.session.lock().unwrap().id.clone());
    let _ = host
        .client
        .send_command::<SetSessionCurrentTask, ()>(&SetSessionCurrentTask {
            id,
            current_task: new_task,
        });
    if !host.is_codex {
        let mut sess = host.session.lock().unwrap();
        sess.current_task = if text.is_empty() { None } else { Some(text) };
    }
    Ok(ToolOutcome::Json(json!({ "ok": true })))
}

fn parse_intake(args: &Value) -> Result<SessionIntake, ToolError> {
    let raw = arg_str(
        args,
        "intake",
        "set_intake: missing `intake` (expected auto, open, inbox_only, scoped, or dnd)",
    )?;
    SessionIntake::parse(&raw).ok_or_else(|| {
        ToolError::invalid_params(format!(
            "set_intake: invalid `intake` '{raw}' (expected auto, open, inbox_only, scoped, or dnd)"
        ))
    })
}

async fn set_intake(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let parsed = parse_intake(args)?;
    let id = caller(host, args)?.unwrap_or_else(|| host.session.lock().unwrap().id.clone());
    let cell = host
        .client
        .send_command::<SetSessionIntake, ()>(&SetSessionIntake {
            id,
            intake: Some(parsed),
        });
    await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(ToolError::invalid_params)?;
    if !host.is_codex {
        host.session.lock().unwrap().intake = Some(parsed);
    }
    Ok(ToolOutcome::Json(json!({
        "ok": true,
        "intake": parsed.as_str(),
    })))
}

fn parse_queued_wake(args: &Value) -> Result<QueuedWake, ToolError> {
    let raw = arg_str(
        args,
        "queued_wake",
        "set_queued_wake: missing `queued_wake` (expected when_idle or next_prompt)",
    )?;
    QueuedWake::parse(&raw).ok_or_else(|| {
        ToolError::invalid_params(format!(
            "set_queued_wake: invalid `queued_wake` '{raw}' (expected when_idle or next_prompt)"
        ))
    })
}

async fn set_queued_wake(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let parsed = parse_queued_wake(args)?;
    let id = caller(host, args)?.unwrap_or_else(|| host.session.lock().unwrap().id.clone());
    let cell = host
        .client
        .send_command::<SetSessionQueuedWake, ()>(&SetSessionQueuedWake {
            id,
            queued_wake: Some(parsed),
        });
    await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(ToolError::invalid_params)?;
    if !host.is_codex {
        host.session.lock().unwrap().queued_wake = Some(parsed);
    }
    Ok(ToolOutcome::Json(json!({
        "ok": true,
        "queued_wake": parsed.as_str(),
    })))
}

fn response_required(args: &Value) -> Result<bool, ToolError> {
    match args.get("response_required") {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ToolError::invalid_params(
            "response_required must be a boolean",
        )),
    }
}

fn delivery_mode(args: &Value) -> Result<DeliveryMode, ToolError> {
    match args.get("delivery") {
        None => Ok(DeliveryMode::Interrupt),
        Some(Value::String(raw)) => DeliveryMode::parse(raw).ok_or_else(|| {
            ToolError::invalid_params(format!(
                "delivery must be 'interrupt' or 'queue', got '{raw}'"
            ))
        }),
        Some(_) => Err(ToolError::invalid_params(
            "delivery must be a string ('interrupt' or 'queue')",
        )),
    }
}

async fn send_message(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let to = arg_str(
        args,
        "to",
        "send_message: missing `to` (session id or nickname)",
    )?;
    let body = arg_str(args, "body", "send_message: missing `body`")?;
    // Pin a visible nickname to the exact id from this shim's roster snapshot.
    // Other tokens stay server-resolved so operator/human routing and id-prefix
    // addressing retain their shared daemon policy.
    let sessions = host.sessions_cell.get();
    let nicknames = host.nicknames_cell.get();
    let to_session_id = resolve_visible_nickname(&sessions, &nicknames, &to)
        .map_err(ToolError::invalid_params)?
        .unwrap_or_else(|| SessionId(std::sync::Arc::from(to.as_str())));
    let thread_id =
        optional_arg_str(args, "thread_id").or_else(|| optional_arg_str(args, "threadId"));
    let reply_to = optional_arg_str(args, "reply_to")
        .or_else(|| optional_arg_str(args, "replyTo"))
        .map(|s| MessageId(std::sync::Arc::from(s.as_str())));
    let cmd = SendMessage {
        response_required: response_required(args)?,
        delivery: delivery_mode(args)?,
        thread_id,
        reply_to,
        to_session_id,
        body,
        as_session: caller(host, args)?,
    };
    let cell = host
        .client
        .send_command::<SendMessage, SendMessageResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(ToolError::invalid_params)?;
    Ok(ToolOutcome::Json(send_message_output(&result)))
}

fn send_message_output(result: &SendMessageResult) -> Value {
    // A successful command means the Message SET is durable. Keep the old
    // `delivery` / `delivered_live` fields for compatibility, but make their
    // narrow meaning explicit with `live_push`: they cover only the synchronous
    // NotifyChannel path. A Codex bridge may start a turn after this command
    // returns, so `wake=unobserved` is an observation boundary, not a failure.
    let live_push = result.effective_live_push();
    let wake = result.effective_wake();
    let delivery = if result.delivered_live {
        "live"
    } else if live_push == LivePushStatus::Deferred {
        "deferred"
    } else {
        "inbox"
    };
    let mut output = json!({
        "message_id": result.message_id.0.as_ref(),
        "to_session_id": result.to_session_id.0.as_ref(),
        "sent_at": result.sent_at,
        "persisted": true,
        "live_push": live_push,
        "wake": wake,
        "delivered": true,
        "delivery": delivery,
        "delivered_live": result.delivered_live,
    });
    if let Some(presentation) = &result.presentation {
        output["summary"] = json!(presentation.sent_summary());
        output["presentation"] = json!(presentation);
    }
    output
}

async fn broadcast(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let to_room = arg_str(args, "to_room", "broadcast: missing `to_room` (room id)")?;
    let body = arg_str(args, "body", "broadcast: missing `body`")?;
    let thread_id =
        optional_arg_str(args, "thread_id").or_else(|| optional_arg_str(args, "threadId"));
    let reply_to = optional_arg_str(args, "reply_to")
        .or_else(|| optional_arg_str(args, "replyTo"))
        .map(|s| MessageId(std::sync::Arc::from(s.as_str())));
    let cmd = BroadcastMessage {
        response_required: response_required(args)?,
        delivery: delivery_mode(args)?,
        thread_id,
        reply_to,
        to_room_id: RoomId(Arc::<str>::from(to_room.as_str())),
        body,
        as_session: caller(host, args)?,
    };
    let cell = host
        .client
        .send_command::<BroadcastMessage, BroadcastMessageResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(ToolError::invalid_params)?;
    Ok(ToolOutcome::Json(broadcast_message_output(&result)))
}

const TOOL_RESULT_LIST_MAX: usize = 10;

fn broadcast_message_output(result: &BroadcastMessageResult) -> Value {
    // Large rooms must not echo one recipient row per member into the sender's
    // model transcript. Keep totals plus bounded details for the exceptional
    // cases the caller may need to act on.
    let failed: Vec<Value> = result
        .failed
        .iter()
        .take(TOOL_RESULT_LIST_MAX)
        .map(|recipient| {
            json!({
                "session_id": recipient.session_id.0.as_ref(),
                "reason": recipient.reason,
            })
        })
        .collect();
    let mentioned: Vec<&str> = result
        .mentioned
        .iter()
        .take(TOOL_RESULT_LIST_MAX)
        .map(|session| session.0.as_ref())
        .collect();
    let failed_omitted = result.failed.len().saturating_sub(failed.len());
    let mentioned_omitted = result.mentioned.len().saturating_sub(mentioned.len());
    json!({
        "message_id": result.message_id.0.as_ref(),
        "to_room_id": result.to_room_id.0.as_ref(),
        "to_room_name": result.to_room_name,
        "sent_at": result.sent_at,
        "total": result.total,
        "delivered_count": result.delivered.len(),
        "failed_count": result.failed.len(),
        "failed": failed,
        "failed_omitted": failed_omitted,
        "mentioned_count": result.mentioned.len(),
        "mentioned": mentioned,
        "mentioned_omitted": mentioned_omitted,
    })
}

async fn join_room(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let name = arg_str(args, "name", "join_room: missing `name`")?;
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let cmd = JoinRoom {
        name,
        description,
        as_session: caller(host, args)?,
    };
    let cell = host.client.send_command::<JoinRoom, JoinRoomResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(ToolError::invalid_params)?;
    Ok(ToolOutcome::Json(json!(result)))
}

async fn leave_room(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let room = arg_str(args, "room", "leave_room: missing `room` (id or name)")?;
    let cmd = LeaveRoom {
        room,
        as_session: caller(host, args)?,
    };
    let cell = host.client.send_command::<LeaveRoom, LeaveRoomResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(ToolError::invalid_params)?;
    Ok(ToolOutcome::Json(json!(result)))
}

async fn ack_messages(host: &ToolHost, args: &Value) -> Result<ToolOutcome, ToolError> {
    let ids = args
        .get("message_ids")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            ToolError::invalid_params("ack_messages: missing `message_ids` (array of ids)")
        })?;
    let message_ids: Vec<MessageId> = ids
        .iter()
        .filter_map(|v| v.as_str())
        .map(|s| MessageId(Arc::<str>::from(s)))
        .collect();
    let cmd = AckMessages {
        message_ids,
        as_session: caller(host, args)?,
    };
    let cell = host
        .client
        .send_command::<AckMessages, AckMessagesResult>(&cmd);
    let result = await_command(cell, REQUEST_TIMEOUT)
        .await
        .map_err(ToolError::invalid_params)?;
    Ok(ToolOutcome::Json(json!(result)))
}

// =============================================================================
// Definitions advertised in the MCP `tools/list` and `resources/list` replies
// =============================================================================

fn schema_object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// Build a write-tool input schema, adding a required `asSession` argument
/// under the Codex harness (where the shim has no connection identity and the
/// agent must name its own session — the id the SessionStart hook injected).
fn write_schema(is_codex: bool, mut properties: Value, required: &[&str]) -> Value {
    let mut req: Vec<String> = required.iter().map(|s| (*s).to_string()).collect();
    if is_codex {
        if let Some(obj) = properties.as_object_mut() {
            obj.insert(
                "asSession".into(),
                json!({
                    "type": "string",
                    "description": "Your session id from the latest <marshal_session>; host thread metadata takes precedence."
                }),
            );
        }
        req.push("asSession".into());
    }
    let req_refs: Vec<&str> = req.iter().map(String::as_str).collect();
    schema_object(properties, &req_refs)
}

pub fn tools_def(is_codex: bool) -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "set_status".into(),
            description: "Set this session's free-form status text (the `current_task` field on the roster).".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "text": { "type": "string", "description": "Free-form status text. Empty string clears." }
                }),
                &["text"],
            ),
        },
        ToolDef {
            name: "set_intake".into(),
            description: "Set this session's server-enforced intake policy controlling which peer direct messages and @mentions are accepted and whether they may live-push or wake this session.".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "intake": {
                        "type": "string",
                        "enum": ["auto", "open", "inbox_only", "scoped", "dnd"],
                        "description": "Intake policy: `auto` (default) accepts all peers, delivering live for in-scope collaborators and deferring cold out-of-scope messages to the durable inbox like delivery='queue'; `open` accepts any peer with live push/wake; `inbox_only` accepts all peers and persists to durable inbox without live push, idle wake, or mid-turn interrupts; `scoped` rejects out-of-scope peers; `dnd` rejects all peer DMs/@mentions (self-send and verified operator consoles still pass)."
                    }
                }),
                &["intake"],
            ),
        },
        ToolDef {
            name: "set_queued_wake".into(),
            description: "Set whether mail sent to this session with delivery='queue' wakes it once its current turn ends (`when_idle`, the default) or waits for the next prompt the operator types (`next_prompt`). Queued mail never interrupts a turn in progress either way.".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "queued_wake": {
                        "type": "string",
                        "enum": ["when_idle", "next_prompt"],
                        "description": "`when_idle` (default) wakes an idle session for queued mail; `next_prompt` leaves it for the next prompt."
                    }
                }),
                &["queued_wake"],
            ),
        },
        ToolDef {
            name: "send_message".into(),
            description: "Direct messages consume transcript context and, with delivery='interrupt' (default), interrupt one recipient via live push, idle wake, or mid-turn tool hook. Use delivery='interrupt' for blockers or time-sensitive coordination; use delivery='queue' to persist to the recipient's durable inbox without live push or mid-turn interrupt; it reaches the recipient at its next prompt, or wakes it once its turn ends unless it set queued_wake=next_prompt. Scoped interactive sessions reject cold unrelated DMs (same project, shared ad-hoc room, prior DM from the recipient, or operator email required). Coordinate shared-resource access, dependencies, and interference within assigned scope. Send updates only when the recipient is waiting on the fact or must change their next action. Set response_required=true only for an unresolved question or agreement needing an answer. Keep that requirement out of the body. Answers and confirmations normally require no response. Stop once answered or agreed; reopen for changed conditions or conflicts. Batch necessary details. Address by nickname, session id/prefix, or operator email. `persisted` confirms storage; `live_push` covers synchronous delivery; `wake` may remain `unobserved` because wake happens asynchronously.".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "to":   { "type": "string", "description": "Nickname, session id/prefix, or operator email from the roster." },
                    "body": { "type": "string", "description": "Message body." },
                    "response_required": { "type": "boolean", "default": false, "description": "Whether this message needs an answer. Normally false for answers, results, and release notices." },
                    "delivery": {
                        "type": "string",
                        "enum": ["interrupt", "queue"],
                        "default": "interrupt",
                        "description": "Delivery mode: `interrupt` (default) attempts live push, idle wake, and mid-turn tool-hook delivery for blockers or time-sensitive coordination; `queue` persists to the recipient's durable inbox without live push, idle wake, or mid-turn tool-hook interrupt."
                    },
                    "thread_id": { "type": "string", "description": "Optional thread conversation ID (at most 128 chars)." },
                    "reply_to": { "type": "string", "description": "Optional message ID being replied to." }
                }),
                &["to", "body"],
            ),
        },
        ToolDef {
            name: "broadcast".into(),
            description: "Coordinate a shared resource or dependency with affected room members. Set response_required=true only when an answer is needed, and name the agents expected to answer. Keep that requirement out of the body. Request responses only for unresolved questions or agreements; completed notices normally require no response. Send updates only when recipients are waiting on the fact or must change their next action. An @mention also creates a direct ping (use delivery='queue' to leave @mention pings in the recipient's inbox without interrupting, or delivery='interrupt' only when that peer needs to act or reply now). Returns counts plus bounded failure and mention details.".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "to_room": { "type": "string", "description": "Room id from marshal://rooms — `everyone`, `op:*`, `project:*`, or any ad-hoc room id." },
                    "body":    { "type": "string", "description": "Message body." },
                    "response_required": { "type": "boolean", "default": false, "description": "Whether the named recipients need to answer. Defaults to false." },
                    "delivery": {
                        "type": "string",
                        "enum": ["interrupt", "queue"],
                        "default": "interrupt",
                        "description": "Delivery mode for @mention pings: `interrupt` (default) attempts live push, idle wake, and mid-turn tool-hook delivery; `queue` persists @mention pings to the recipient's durable inbox without interrupting."
                    },
                    "thread_id": { "type": "string", "description": "Optional thread conversation ID (at most 128 chars)." },
                    "reply_to": { "type": "string", "description": "Optional message ID being replied to." }
                }),
                &["to_room", "body"],
            ),
        },
        ToolDef {
            name: "join_room".into(),
            description: "Create or join an ad-hoc room. Reserved prefixes (everyone, host:, op:, project:) are blocked — those auto-rooms are managed by the daemon. Returns whether this call created the room and whether it added a new membership row.".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "name":        { "type": "string", "description": "Display name; slugified into the room id (e.g. \"Frontend Redesign\" -> frontend-redesign). At most 64 characters. Rejected: angle brackets and the listed lookalike angle brackets, ampersands, double quotes, backticks, control characters and line separators, bidi controls, and a blocklist of the invisible and formatting characters known to hide text (variation selector 16 is allowed)." },
                    "description": { "type": "string", "description": "Optional human-readable purpose. At most 256 characters; same character rule as name." }
                }),
                &["name"],
            ),
        },
        ToolDef {
            name: "leave_room".into(),
            description: "Leave an ad-hoc room. Errors on auto-rooms (their membership is derived from your session's identity).".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "room": { "type": "string", "description": "Room id (preferred) or original name." }
                }),
                &["room"],
            ),
        },
        ToolDef {
            name: "ack_messages".into(),
            description: "Mark message ids as read for this session. Idempotent. Returns counts of newly-acked vs already-acked.".into(),
            input_schema: write_schema(is_codex,
                json!({
                    "message_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Message ids returned by marshal://messages."
                    }
                }),
                &["message_ids"],
            ),
        },
    ]
}

fn harness_product(harness: &str) -> &'static str {
    match harness {
        "grok" => "Grok",
        _ => "Codex",
    }
}

pub fn resources_def(is_codex: bool) -> Vec<ResourceDef> {
    // Under Codex the shim isn't told which session it serves, so the two
    // caller-relative reads take the agent's own id as a `?asSession=` query
    // param (the id from the <marshal_session> block). Claude resolves the
    // caller from its WS connection, so this note is Codex-only. roster/rooms
    // need no caller and are unaffected.
    let codex_as = if is_codex {
        " Under Codex, add `?asSession=<id>` using <marshal_session>."
    } else {
        ""
    };
    let roster_codex_as = if is_codex {
        " Under Codex, add `?asSession=<id>` to compute `reachable`."
    } else {
        ""
    };
    vec![
        ResourceDef {
            uri: "marshal://whoami".into(),
            name: "whoami".into(),
            description: format!(
                "This session's id, pid, cwd, operator, host info, and intake policy.{codex_as}"
            ),
            mime_type: "application/json".into(),
        },
        ResourceDef {
            uri: "marshal://roster".into(),
            name: "roster".into(),
            description: format!(
                "Every live session with its id, cwd, git branch, status, operator, host, project, intake policy (`intake`), reachability (`reachable`), and room memberships. Pass `?reachable=true` to filter to reachable peers (plus self).{roster_codex_as}"
            ),
            mime_type: "application/json".into(),
        },
        ResourceDef {
            uri: "marshal://rooms".into(),
            name: "rooms".into(),
            description: "Every room (auto and ad-hoc) with its members.".into(),
            mime_type: "application/json".into(),
        },
        ResourceDef {
            uri: "marshal://messages".into(),
            name: "messages".into(),
            description: format!(
                "Message history. Query params: room=ID, from=SID, to_session=SID, inbox=true, sent=true, unread=true, thread_id=ID, since=MILLIS, limit=N. Default returns the 50 most recent messages visible to you (sent, direct-recipient, or via room membership).{codex_as}"
            ),
            mime_type: "application/json".into(),
        },
    ]
}

// =============================================================================
// Helpers
// =============================================================================

fn arg_str(args: &Value, key: &str, missing_msg: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| ToolError::invalid_params(missing_msg))
}

fn optional_arg_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_bool(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "y")
}

fn json_resource(uri: &str, value: Value) -> ResourceContent {
    ResourceContent {
        uri: uri.to_string(),
        mime_type: "application/json".to_string(),
        text: crate::mcp::model_json(&value),
    }
}

/// Parse an MCP resource URI like `marshal://messages?inbox=true&unread=true`
/// into its path + query components. Rejects URIs without the
/// `marshal://` scheme so we don't accidentally serve resources from
/// other schemes a future host might invent.
struct ParsedUri {
    path: String,
    query: std::collections::HashMap<String, String>,
}

impl ParsedUri {
    fn parse(uri: &str) -> Result<Self, ResourceError> {
        let rest = uri
            .strip_prefix("marshal://")
            .ok_or_else(|| ResourceError {
                code: 0,
                message: format!(
                    "unsupported resource scheme in '{uri}'; marshal serves marshal:// URIs only",
                ),
                data: None,
            })?;
        let (path, query_str) = match rest.split_once('?') {
            Some((p, q)) => (p, q),
            None => (rest, ""),
        };
        let mut query = std::collections::HashMap::new();
        if !query_str.is_empty() {
            for pair in query_str.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    query.insert(url_decode(k).into_owned(), url_decode(v).into_owned());
                } else if !pair.is_empty() {
                    query.insert(url_decode(pair).into_owned(), String::new());
                }
            }
        }
        Ok(Self {
            path: path.to_string(),
            query,
        })
    }
}

/// Decode a UTF-8 query value, preserving the input on malformed escapes.
fn url_decode(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('%') && !s.contains('+') {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        match b {
            b'+' => out.push(b' '),
            b'%' => {
                let h1 = bytes.next();
                let h2 = bytes.next();
                if let (Some(h1), Some(h2)) = (h1, h2)
                    && let (Some(d1), Some(d2)) =
                        ((h1 as char).to_digit(16), (h2 as char).to_digit(16))
                {
                    out.push((d1 * 16 + d2) as u8);
                } else {
                    return std::borrow::Cow::Borrowed(s);
                }
            }
            _ => out.push(b),
        }
    }
    String::from_utf8(out)
        .map(std::borrow::Cow::Owned)
        .unwrap_or(std::borrow::Cow::Borrowed(s))
}

/// Wait for a `send_command` Cell to settle.
pub(crate) async fn await_command<R>(
    cell: Cell<Option<Result<R, String>>, CellImmutable>,
    timeout: Duration,
) -> Result<R, String>
where
    R: Clone + std::fmt::Debug + PartialEq + Send + Sync + 'static,
{
    if let Some(result) = cell.get() {
        return result;
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<R, String>>();
    let tx_slot = Arc::new(Mutex::new(Some(tx)));
    let tx_for_sub = Arc::clone(&tx_slot);
    let guard = cell.subscribe(move |signal| {
        if let Signal::Value(opt) = signal
            && let Some(result) = (**opt).clone()
            && let Ok(mut slot) = tx_for_sub.lock()
            && let Some(tx) = slot.take()
        {
            let _ = tx.send(result);
        }
    });
    cell.own(guard);
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err("command response handler dropped".to_string()),
        Err(_) => Err(format!(
            "command timed out after {} ms (daemon unresponsive?)",
            timeout.as_millis()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_identity_metadata_comes_only_from_the_authoritative_row() {
        let mut row = (*session("canonical")).clone();
        row.agent_id = Some("agent/\"x\nopaque".into());
        let mut local = (*session("placeholder")).clone();
        local.agent_id = Some("unrelated-process".into());
        let host = ToolHost {
            client: Arc::new(MykoClient::new()),
            pid: 1,
            cwd: "/repo".into(),
            is_codex: true,
            harness: "codex",
            session: Arc::new(Mutex::new(local)),
            sessions_cell: Cell::new(vec![Arc::new(row)]).lock(),
            rooms_cell: Cell::new(vec![]).lock(),
            members_cell: Cell::new(vec![]).lock(),
            nicknames_cell: Cell::new(vec![]).lock(),
            wake_watchers_cell: Cell::new(vec![]).lock(),
        };
        for (query, expected) in [
            ("asSession=canonical", Some("agent/\"x\nopaque")),
            ("asSession=missing", None),
            ("", None),
        ] {
            let parsed = ParsedUri::parse(&format!("marshal://whoami?{query}")).unwrap();
            let resource = read_whoami(&host, "marshal://whoami", &parsed.query);
            let content: Value = serde_json::from_str(&resource.text).unwrap();
            assert_eq!(content["agent_id"].as_str(), expected);
        }
    }

    #[tokio::test]
    async fn codex_fork_metadata_overrides_inherited_sender_per_request() {
        let host = ToolHost {
            client: Arc::new(MykoClient::new()),
            pid: 1,
            cwd: "/repo".into(),
            is_codex: true,
            harness: "codex",
            session: Arc::new(Mutex::new((*session("placeholder")).clone())),
            sessions_cell: Cell::new(vec![session("parent"), session("fork")]).lock(),
            rooms_cell: Cell::new(vec![]).lock(),
            members_cell: Cell::new(vec![]).lock(),
            nicknames_cell: Cell::new(vec![]).lock(),
            wake_watchers_cell: Cell::new(vec![]).lock(),
        };
        let inherited = json!({"asSession": "parent", "as_session": "parent", "body": "test",
            "_meta": {"threadId": "forged"}});
        // Interleaving does not rebind a shared process or change the parent.
        for id in ["fork", "parent", "fork"] {
            let bound = bind_codex_caller(true, &inherited, &json!({"threadId": id})).unwrap();
            assert_eq!(caller(&host, &bound).unwrap().unwrap().0.as_ref(), id);
            assert_eq!(bound["body"], "test");
            assert!(bound.get("as_session").is_none());
        }
        assert_eq!(inherited["asSession"], "parent");
        assert_eq!(
            bind_codex_caller(true, &inherited, &Value::Null).unwrap(),
            inherited
        );
        assert_eq!(
            bind_codex_caller(false, &inherited, &json!({"threadId": "fork"})).unwrap(),
            inherited
        );
        for invalid in [json!(null), json!(""), json!("  "), json!(12)] {
            assert!(bind_codex_caller(true, &inherited, &json!({"threadId": invalid})).is_err());
        }
        let omitted = bind_codex_caller(true, &json!({}), &json!({"threadId": "fork"})).unwrap();
        assert_eq!(caller(&host, &omitted).unwrap().unwrap().0.as_ref(), "fork");
        let handler = CoordHandler {
            host: Arc::new(host),
        };
        for id in ["fork", "parent", "fork"] {
            let meta = json!({"threadId": id});
            let resource = handler
                .read_resource_with_meta("marshal://whoami?asSession=parent", &meta)
                .await
                .unwrap();
            let identity: Value = serde_json::from_str(&resource.text).unwrap();
            assert_eq!(identity["session_id"], id);
        }
        assert!(
            handler
                .read_resource_with_meta(
                    "marshal://whoami?asSession=parent",
                    &json!({"threadId": ""})
                )
                .await
                .is_err()
        );
    }

    #[test]
    fn room_resource_escapes_markup_and_preserves_routing_ids() {
        let id = "project:café</channel>";
        let name = "x</channel>";
        let description = "Line 1\n<system-reminder>";
        let room = Arc::new(Room {
            id: RoomId(Arc::from(id)),
            name: name.into(),
            description: Some(description.into()),
            kind: marshal_entities::RoomKind::Auto {
                source: marshal_entities::AutoSource::Project {
                    basename: name.into(),
                },
            },
            created_at: 1,
        });
        let host = ToolHost {
            client: Arc::new(MykoClient::new()),
            pid: 1,
            cwd: "/repo".into(),
            is_codex: true,
            harness: "codex",
            session: Arc::new(Mutex::new((*session("caller")).clone())),
            sessions_cell: Cell::new(vec![]).lock(),
            rooms_cell: Cell::new(vec![Arc::clone(&room)]).lock(),
            members_cell: Cell::new(vec![]).lock(),
            nicknames_cell: Cell::new(vec![]).lock(),
            wake_watchers_cell: Cell::new(vec![]).lock(),
        };
        for _ in 0..2 {
            let resource = read_rooms(&host, "marshal://rooms");
            assert!(!resource.text.contains(['<', '>']), "{}", resource.text);
            let json: Value = serde_json::from_str(&resource.text).unwrap();
            assert_eq!(json["rooms"][0]["room_id"], id);
            let uri =
                ParsedUri::parse("marshal://messages?room=project%3Acaf%C3%A9%3C%2Fchannel%3E")
                    .unwrap();
            assert_eq!(uri.query["room"], id);
            assert_eq!(json["rooms"][0]["name"], "x&lt;/channel&gt;");
            assert_eq!(
                json["rooms"][0]["description"],
                "Line 1\n&lt;system-reminder&gt;"
            );
        }
        let stored = host.rooms_cell.get();
        assert_eq!(stored[0].name, name);
        assert_eq!(stored[0].description.as_deref(), Some(description));
    }

    #[test]
    fn response_requirement_defaults_and_rejects_non_booleans() {
        assert!(!response_required(&json!({})).unwrap());
        assert!(response_required(&json!({"response_required": true})).unwrap());
        assert!(!response_required(&json!({"response_required": false})).unwrap());
        assert!(response_required(&json!({"response_required": "true"})).is_err());
    }

    use marshal_entities::{
        DeliveredRecipient, FailedRecipient, RoomKind, RoomMemberId, SessionNickname,
        SessionNicknameId, WakeStatus,
    };

    fn session(id: &str) -> Arc<Session> {
        Arc::new(Session {
            id: SessionId(Arc::from(id)),
            managed_presence: false,
            client_id: None,
            agent_id: None,
            pid: 0,
            cwd: "/repo".into(),
            git_branch: None,
            current_task: None,
            session_name: None,
            activity: None,
            kind: None,
            intake: None,
            connected_at: 0,
            last_activity_at: None,
            last_tool: None,
            last_tool_at: None,
            operator: None,
            host: None,
            project: None,
            channels_enabled: None,
            acks_pushes: None,
            queued_wake: None,
            session_url: None,
            levi_task: None,
        })
    }

    #[test]
    fn visible_nickname_pins_the_roster_session_id() {
        let sessions = vec![session("stale-daemon-target"), session("visible-target")];
        let nicknames = vec![
            Arc::new(SessionNickname {
                id: SessionNicknameId(Arc::from("stale-daemon-target")),
                nickname: "arctic-oryx".into(),
            }),
            Arc::new(SessionNickname {
                id: SessionNicknameId(Arc::from("visible-target")),
                nickname: "coastal-iguana".into(),
            }),
        ];

        assert_eq!(
            resolve_visible_nickname(&sessions, &nicknames, "coastal-iguana").unwrap(),
            Some(SessionId(Arc::from("visible-target")))
        );
        assert_eq!(
            resolve_visible_nickname(&sessions, &nicknames, "max@lucid.rocks").unwrap(),
            None,
            "operator tokens must remain server-resolved"
        );
    }

    #[test]
    fn ambiguous_visible_nickname_refuses_to_route() {
        let sessions = vec![session("one"), session("two")];
        let nicknames = vec![
            Arc::new(SessionNickname {
                id: SessionNicknameId(Arc::from("one")),
                nickname: "same-handle".into(),
            }),
            Arc::new(SessionNickname {
                id: SessionNicknameId(Arc::from("two")),
                nickname: "same-handle".into(),
            }),
        ];

        let error = resolve_visible_nickname(&sessions, &nicknames, "same-handle").unwrap_err();
        assert!(error.contains("ambiguous"));
    }

    fn result(
        live_push: LivePushStatus,
        wake: WakeStatus,
        delivered_live: bool,
    ) -> SendMessageResult {
        SendMessageResult {
            message_id: MessageId(Arc::from("message-1")),
            to_session_id: SessionId(Arc::from("recipient-1")),
            sent_at: 123,
            presentation: None,
            live_push,
            wake,
            delivered_live,
        }
    }

    #[test]
    fn inbox_send_does_not_claim_wake_failure_or_future_delivery() {
        let output = send_message_output(&result(
            LivePushStatus::Unavailable,
            WakeStatus::Unobserved,
            false,
        ));

        assert_eq!(output["persisted"], true);
        assert_eq!(output["live_push"], "unavailable");
        assert_eq!(output["wake"], "unobserved");
        assert_eq!(output["delivered_live"], false);
        assert!(output.get("note").is_none());
    }

    #[test]
    fn live_send_reports_wake_as_not_needed() {
        let output = send_message_output(&result(
            LivePushStatus::Delivered,
            WakeStatus::NotNeeded,
            true,
        ));

        assert_eq!(output["persisted"], true);
        assert_eq!(output["live_push"], "delivered");
        assert_eq!(output["wake"], "not_needed");
        assert_eq!(output["delivered_live"], true);
    }

    #[test]
    fn broadcast_output_bounds_recipient_details() {
        let delivered = (0..15)
            .map(|index| DeliveredRecipient {
                session_id: SessionId(Arc::from(format!("delivered-{index}"))),
            })
            .collect();
        let failed = (0..15)
            .map(|index| FailedRecipient {
                session_id: SessionId(Arc::from(format!("failed-{index}"))),
                reason: "gone".into(),
            })
            .collect();
        let mentioned = (0..15)
            .map(|index| SessionId(Arc::from(format!("mentioned-{index}"))))
            .collect();
        let output = broadcast_message_output(&BroadcastMessageResult {
            message_id: MessageId(Arc::from("message-1")),
            to_room_id: RoomId(Arc::from("everyone")),
            to_room_name: "Everyone".into(),
            sent_at: 123,
            total: 30,
            delivered,
            failed,
            mentioned,
        });

        assert_eq!(output["delivered_count"], 15);
        assert_eq!(output["failed_count"], 15);
        assert_eq!(output["failed"].as_array().unwrap().len(), 10);
        assert_eq!(output["failed_omitted"], 5);
        assert_eq!(output["mentioned_count"], 15);
        assert_eq!(output["mentioned"].as_array().unwrap().len(), 10);
        assert_eq!(output["mentioned_omitted"], 5);
        assert!(output.get("delivered").is_none());
    }

    #[test]
    fn delivery_mode_defaults_parses_and_rejects_invalid_values() {
        assert_eq!(delivery_mode(&json!({})).unwrap(), DeliveryMode::Interrupt);
        assert_eq!(
            delivery_mode(&json!({"delivery": "interrupt"})).unwrap(),
            DeliveryMode::Interrupt
        );
        assert_eq!(
            delivery_mode(&json!({"delivery": "queue"})).unwrap(),
            DeliveryMode::Queue
        );
        assert_eq!(
            delivery_mode(&json!({"delivery": "QUEUE"})).unwrap(),
            DeliveryMode::Queue
        );
        for bad in [
            json!({"delivery": "urgent"}),
            json!({"delivery": ""}),
            json!({"delivery": true}),
            json!({"delivery": 42}),
            json!({"delivery": null}),
        ] {
            let err = delivery_mode(&bad).unwrap_err();
            assert_eq!(err.code, crate::mcp::INVALID_PARAMS, "{bad}");
        }
    }

    #[test]
    fn set_queued_wake_accepts_only_the_server_modes() {
        let tools = tools_def(false);
        let def = tools
            .iter()
            .find(|t| t.name == "set_queued_wake")
            .expect("set_queued_wake tool present");
        assert_eq!(
            def.input_schema["properties"]["queued_wake"]["enum"],
            json!(["when_idle", "next_prompt"])
        );
        for (raw, expected) in [
            ("when_idle", QueuedWake::WhenIdle),
            ("next-prompt", QueuedWake::NextPrompt),
        ] {
            assert_eq!(
                parse_queued_wake(&json!({ "queued_wake": raw })).unwrap(),
                expected
            );
        }
        for bad in [json!({}), json!({ "queued_wake": "never" })] {
            let err = parse_queued_wake(&bad).unwrap_err();
            assert_eq!(err.code, crate::mcp::INVALID_PARAMS, "{bad}");
        }
    }

    #[test]
    fn set_intake_schema_and_validation_match_server_modes() {
        let claude_tools = tools_def(false);
        let set_intake_def = claude_tools
            .iter()
            .find(|t| t.name == "set_intake")
            .expect("set_intake tool present");
        assert_eq!(
            set_intake_def.input_schema["properties"]["intake"]["enum"],
            json!(["auto", "open", "inbox_only", "scoped", "dnd"])
        );
        assert_eq!(set_intake_def.input_schema["required"], json!(["intake"]));

        let codex_tools = tools_def(true);
        let codex_set_intake = codex_tools
            .iter()
            .find(|t| t.name == "set_intake")
            .expect("set_intake tool present for codex");
        assert_eq!(
            codex_set_intake.input_schema["required"],
            json!(["intake", "asSession"])
        );

        for tool_name in ["send_message", "broadcast"] {
            let def = claude_tools
                .iter()
                .find(|t| t.name == tool_name)
                .unwrap_or_else(|| panic!("{tool_name} tool present"));
            assert_eq!(
                def.input_schema["properties"]["delivery"]["enum"],
                json!(["interrupt", "queue"])
            );
            assert_eq!(
                def.input_schema["properties"]["delivery"]["default"],
                json!("interrupt")
            );
        }

        let resources = resources_def(true);
        let roster_def = resources
            .iter()
            .find(|r| r.name == "roster")
            .expect("roster resource present");
        assert!(roster_def.description.contains("intake"));
        assert!(roster_def.description.contains("reachable"));
        assert!(roster_def.description.contains("?reachable=true"));

        for (raw, expected) in [
            ("auto", SessionIntake::Auto),
            ("open", SessionIntake::Open),
            ("scoped", SessionIntake::Scoped),
            ("inbox_only", SessionIntake::InboxOnly),
            ("inbox-only", SessionIntake::InboxOnly),
            ("dnd", SessionIntake::Dnd),
            ("AUTO", SessionIntake::Auto),
            ("OPEN", SessionIntake::Open),
        ] {
            assert_eq!(parse_intake(&json!({"intake": raw})).unwrap(), expected);
        }
        for bad in [
            json!({}),
            json!({"intake": "muted"}),
            json!({"intake": ""}),
            json!({"intake": 123}),
            json!({"intake": null}),
        ] {
            let err = parse_intake(&bad).unwrap_err();
            assert_eq!(err.code, crate::mcp::INVALID_PARAMS, "{bad}");
        }
    }

    #[test]
    fn deferred_send_reports_deferred_live_push_and_not_needed_wake() {
        let output = send_message_output(&result(
            LivePushStatus::Deferred,
            WakeStatus::NotNeeded,
            false,
        ));

        assert_eq!(output["persisted"], true);
        assert_eq!(output["live_push"], "deferred");
        assert_eq!(output["wake"], "not_needed");
        assert_eq!(output["delivered_live"], false);
        assert_eq!(output["delivery"], "deferred");
    }

    #[test]
    fn whoami_outputs_effective_intake_for_codex_and_non_codex() {
        let mut codex_row = (*session("codex-1")).clone();
        codex_row.intake = Some(SessionIntake::InboxOnly);
        let codex_host = ToolHost {
            client: Arc::new(MykoClient::new()),
            pid: 1,
            cwd: "/repo".into(),
            is_codex: true,
            harness: "codex",
            session: Arc::new(Mutex::new((*session("placeholder")).clone())),
            sessions_cell: Cell::new(vec![Arc::new(codex_row)]).lock(),
            rooms_cell: Cell::new(vec![]).lock(),
            members_cell: Cell::new(vec![]).lock(),
            nicknames_cell: Cell::new(vec![]).lock(),
            wake_watchers_cell: Cell::new(vec![]).lock(),
        };
        let parsed = ParsedUri::parse("marshal://whoami?asSession=codex-1").unwrap();
        let codex_res = read_whoami(&codex_host, "marshal://whoami", &parsed.query);
        let codex_json: Value = serde_json::from_str(&codex_res.text).unwrap();
        assert_eq!(codex_json["intake"], "inbox_only");

        let mut local = (*session("claude-1")).clone();
        local.kind = Some("worker".into());
        let claude_host = ToolHost {
            client: Arc::new(MykoClient::new()),
            pid: 2,
            cwd: "/repo".into(),
            is_codex: false,
            harness: "claude",
            session: Arc::new(Mutex::new(local)),
            sessions_cell: Cell::new(vec![]).lock(),
            rooms_cell: Cell::new(vec![]).lock(),
            members_cell: Cell::new(vec![]).lock(),
            nicknames_cell: Cell::new(vec![]).lock(),
            wake_watchers_cell: Cell::new(vec![]).lock(),
        };
        let empty = std::collections::HashMap::new();
        let claude_res = read_whoami(&claude_host, "marshal://whoami", &empty);
        let claude_json: Value = serde_json::from_str(&claude_res.text).unwrap();
        // Default intake is Auto when intake is None
        assert_eq!(claude_json["intake"], "auto");

        claude_host.session.lock().unwrap().intake = Some(SessionIntake::Scoped);
        let scoped_res = read_whoami(&claude_host, "marshal://whoami", &empty);
        let scoped_json: Value = serde_json::from_str(&scoped_res.text).unwrap();
        assert_eq!(scoped_json["intake"], "scoped");

        claude_host.session.lock().unwrap().intake = Some(SessionIntake::Open);
        let open_res = read_whoami(&claude_host, "marshal://whoami", &empty);
        let open_json: Value = serde_json::from_str(&open_res.text).unwrap();
        assert_eq!(open_json["intake"], "open");

        claude_host.session.lock().unwrap().intake = Some(SessionIntake::Dnd);
        let dnd_res = read_whoami(&claude_host, "marshal://whoami", &empty);
        let dnd_json: Value = serde_json::from_str(&dnd_res.text).unwrap();
        assert_eq!(dnd_json["intake"], "dnd");
    }

    #[test]
    fn roster_reports_intake_and_reachability_and_filters_when_requested() {
        let make = |id: &str,
                    cwd: &str,
                    kind: Option<&str>,
                    intake: Option<SessionIntake>,
                    operator: Option<&str>| {
            let mut s = (*session(id)).clone();
            s.cwd = cwd.into();
            s.kind = kind.map(str::to_owned);
            s.intake = intake;
            s.operator = operator.map(str::to_owned);
            Arc::new(s)
        };

        let me = make(
            "self",
            "/work/alpha",
            Some("interactive"),
            None,
            Some("nick@lucid.rocks"),
        );
        let same_proj = make(
            "same-proj",
            "/work/alpha",
            Some("interactive"),
            None,
            Some("nick@lucid.rocks"),
        );
        let same_proj_inbox = make(
            "same-proj-inbox",
            "/work/alpha",
            Some("interactive"),
            Some(SessionIntake::InboxOnly),
            Some("nick@lucid.rocks"),
        );
        let diff_op = make(
            "diff-op",
            "/work/alpha",
            Some("interactive"),
            Some(SessionIntake::Scoped),
            Some("max@lucid.rocks"),
        );
        let other_proj_scoped = make(
            "other-proj",
            "/work/beta",
            Some("interactive"),
            Some(SessionIntake::Scoped),
            None,
        );
        let shared_room_peer = make(
            "shared-room",
            "/work/gamma",
            Some("interactive"),
            Some(SessionIntake::Scoped),
            None,
        );
        let open_worker = make(
            "open-worker",
            "/work/delta",
            Some("worker"),
            Some(SessionIntake::Open),
            None,
        );
        let scoped_worker = make(
            "scoped-worker",
            "/work/delta",
            Some("worker"),
            Some(SessionIntake::Scoped),
            None,
        );
        let dnd_peer = make(
            "dnd-peer",
            "/work/alpha",
            None,
            Some(SessionIntake::Dnd),
            None,
        );

        let adhoc_room = Arc::new(Room {
            id: RoomId(Arc::from("sync")),
            name: "Sync".into(),
            description: None,
            kind: RoomKind::Adhoc,
            created_at: 0,
        });
        let members = vec![
            Arc::new(RoomMember {
                id: RoomMemberId(Arc::from(RoomMember::make_id("sync", "self"))),
                room_id: RoomId(Arc::from("sync")),
                session_id: SessionId(Arc::from("self")),
                joined_at: 0,
            }),
            Arc::new(RoomMember {
                id: RoomMemberId(Arc::from(RoomMember::make_id("sync", "shared-room"))),
                room_id: RoomId(Arc::from("sync")),
                session_id: SessionId(Arc::from("shared-room")),
                joined_at: 0,
            }),
        ];
        let sessions = vec![
            Arc::clone(&me),
            same_proj,
            same_proj_inbox,
            diff_op,
            other_proj_scoped,
            shared_room_peer,
            open_worker,
            scoped_worker,
            dnd_peer,
        ];

        let host = ToolHost {
            client: Arc::new(MykoClient::new()),
            pid: 1,
            cwd: "/work/alpha".into(),
            is_codex: false,
            harness: "claude",
            session: Arc::new(Mutex::new((*me).clone())),
            sessions_cell: Cell::new(sessions.clone()).lock(),
            rooms_cell: Cell::new(vec![Arc::clone(&adhoc_room)]).lock(),
            members_cell: Cell::new(members.clone()).lock(),
            nicknames_cell: Cell::new(vec![]).lock(),
            wake_watchers_cell: Cell::new(vec![]).lock(),
        };

        let all = build_roster_value(&host, &std::collections::HashMap::new(), None, &[]);
        let rows = all["sessions"].as_array().unwrap();
        let row_for = |id: &str| {
            rows.iter()
                .find(|r| r["session_id"] == id)
                .unwrap_or_else(|| panic!("missing row for {id}"))
        };
        assert_eq!(row_for("self")["intake"], "auto");
        assert_eq!(row_for("self")["reachable"], true);
        assert_eq!(row_for("self")["is_self"], true);
        assert_eq!(row_for("same-proj")["intake"], "auto");
        assert_eq!(row_for("same-proj")["reachable"], true);
        assert_eq!(row_for("same-proj-inbox")["intake"], "inbox_only");
        assert_eq!(row_for("same-proj-inbox")["reachable"], true);
        assert_eq!(row_for("diff-op")["intake"], "scoped");
        assert_eq!(row_for("diff-op")["reachable"], false);
        assert_eq!(row_for("other-proj")["intake"], "scoped");
        assert_eq!(row_for("other-proj")["reachable"], false);
        assert_eq!(row_for("shared-room")["intake"], "scoped");
        assert_eq!(row_for("shared-room")["reachable"], true);
        assert_eq!(row_for("open-worker")["intake"], "open");
        assert_eq!(row_for("open-worker")["reachable"], true);
        assert_eq!(row_for("scoped-worker")["intake"], "scoped");
        assert_eq!(row_for("scoped-worker")["reachable"], false);
        assert_eq!(row_for("dnd-peer")["intake"], "dnd");
        assert_eq!(row_for("dnd-peer")["reachable"], false);

        let prior_dm = vec![MessageView {
            message_id: MessageId(Arc::from("m-1")),
            from_session_id: SessionId(Arc::from("other-proj")),
            from_participant: None,
            to_session_id: Some(SessionId(Arc::from("self"))),
            to_room_id: None,
            to_operator: None,
            response_required: false,
            delivery: DeliveryMode::Interrupt,
            thread_id: None,
            reply_to: None,
            body: "hi".into(),
            sent_at: 1,
            read_by_me: true,
        }];
        let with_prior_dm =
            build_roster_value(&host, &std::collections::HashMap::new(), None, &prior_dm);
        let prior_rows = with_prior_dm["sessions"].as_array().unwrap();
        let prior_other = prior_rows
            .iter()
            .find(|r| r["session_id"] == "other-proj")
            .unwrap();
        assert_eq!(prior_other["reachable"], true);

        let filtered_query = ParsedUri::parse("marshal://roster?reachable=true")
            .unwrap()
            .query;
        let filtered = build_roster_value(&host, &filtered_query, None, &[]);
        let filtered_ids: Vec<&str> = filtered["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            filtered_ids,
            vec![
                "self",
                "same-proj",
                "same-proj-inbox",
                "shared-room",
                "open-worker",
            ]
        );

        let codex_host = ToolHost {
            client: Arc::new(MykoClient::new()),
            pid: 1,
            cwd: "/work/alpha".into(),
            is_codex: true,
            harness: "codex",
            session: Arc::new(Mutex::new((*session("placeholder")).clone())),
            sessions_cell: Cell::new(sessions).lock(),
            rooms_cell: Cell::new(vec![adhoc_room]).lock(),
            members_cell: Cell::new(members).lock(),
            nicknames_cell: Cell::new(vec![]).lock(),
            wake_watchers_cell: Cell::new(vec![]).lock(),
        };
        let codex_anon =
            build_roster_value(&codex_host, &std::collections::HashMap::new(), None, &[]);
        for row in codex_anon["sessions"].as_array().unwrap() {
            assert!(row.get("intake").is_some());
            assert!(row.get("reachable").is_none());
            assert_eq!(row["is_self"], false);
        }

        let codex_query = ParsedUri::parse("marshal://roster?asSession=self&reachable=true")
            .unwrap()
            .query;
        let codex_filtered = build_roster_value(&codex_host, &codex_query, None, &[]);
        let codex_ids: Vec<&str> = codex_filtered["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            codex_ids,
            vec![
                "self",
                "same-proj",
                "same-proj-inbox",
                "shared-room",
                "open-worker",
            ]
        );
        assert_eq!(codex_filtered["sessions"][0]["is_self"], true);
        assert_eq!(codex_filtered["sessions"][0]["reachable"], true);
    }
}
