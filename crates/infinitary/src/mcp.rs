//! `marshal-infinitary mcp`: the first mate's hands on Marshal. It registers no
//! roster session of its own; every call acts as the service's session through
//! `asSession`, so peers see one first mate. There is deliberately no broadcast
//! tool: the first mate speaks to a peer or joins a room, never to everyone.
//!
//! A small newline-delimited JSON-RPC server over stdio, the transport MCP
//! clients spawn, like Marshal's own shim.

use std::sync::Arc;
use std::time::Duration;

use marshal_entities::{JoinRoom, LeaveRoom, ReadMessages, SendMessage, Session};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::envelope::clean;
use crate::link::{Link, message_id, session_id};

pub const TOOL_NAMES: [&str; 6] = [
    "whoami",
    "roster",
    "messages",
    "send_message",
    "join_room",
    "leave_room",
];
const PROTOCOL_VERSION: &str = "2025-06-18";
/// A row this install's service wrote and is still keeping alive.
const PRESENT_MS: i64 = 30_000;

pub struct McpServer<L> {
    link: Arc<L>,
    session_id: String,
    install_id: String,
    /// Re-reads the identity the service holds; see `with_identity_source`.
    identity_source: Option<IdentitySource>,
}

type IdentitySource = Box<dyn Fn() -> Option<(String, String)> + Send + Sync>;

fn text_result(value: &Value) -> Value {
    json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(value).unwrap_or_default() }] })
}

fn error_result(message: impl std::fmt::Display) -> Value {
    json!({ "isError": true, "content": [{ "type": "text", "text": message.to_string() }] })
}

/// A tool-call argument problem, reported as a tool error the model can read.
fn arg_str(args: &Value, key: &str, required: bool) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) if !required => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        _ => Err(format!("`{key}` must be a non-empty string")),
    }
}

fn arg_opt_str(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err(format!("`{key}` must be a string")),
    }
}

fn arg_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        _ => Err(format!("`{key}` must be true or false")),
    }
}

fn arg_int(args: &Value, key: &str) -> Result<Option<i64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be an integer")),
    }
}

pub fn tool_definitions() -> Value {
    let read = json!({ "readOnlyHint": true, "openWorldHint": false });
    let change = json!({ "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true });
    let object = |props: Value, required: Value| json!({ "type": "object", "properties": props, "required": required, "additionalProperties": false });
    json!([
        {
            "name": "whoami",
            "description": "Say which Marshal session you act as, whether this connection reached Marshal, and whether the service that holds the session is registered and alive.",
            "annotations": read, "inputSchema": object(json!({}), json!([])),
        },
        {
            "name": "roster",
            "description": "List the Marshal peers: agents that may own work on another machine, or channels to workers in the shared environment.",
            "annotations": read, "inputSchema": object(json!({}), json!([])),
        },
        {
            "name": "messages",
            "description": "Read Marshal messages you were sent or can see in a room. Reading does not mark anything read: the service does that once Infinitary has the message.",
            "annotations": read,
            "inputSchema": object(json!({
                "room": { "type": "string", "description": "Room id or name; omit for your direct inbox." },
                "unread": { "type": "boolean", "description": "Only messages the service has not yet handed to Infinitary." },
                "thread_id": { "type": "string" },
                "from": { "type": "string", "description": "Only messages from this session id." },
                "since": { "type": "number", "description": "Only messages sent at or after this time, in milliseconds since the epoch." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
            }), json!([])),
        },
        {
            "name": "send_message",
            "description": "Send a direct Marshal message to one peer, as the first mate. There is no broadcast: name the peer.",
            "annotations": change,
            "inputSchema": object(json!({
                "to": { "type": "string", "minLength": 1, "description": "The peer's session id or nickname." },
                "body": { "type": "string", "minLength": 1 },
                "response_required": { "type": "boolean" },
                "thread_id": { "type": "string" },
                "reply_to": { "type": "string" },
                "delivery": { "type": "string", "enum": ["interrupt", "queue"] },
            }), json!(["to", "body"])),
        },
        {
            "name": "join_room",
            "description": "Join (or create) a Marshal room, as the first mate.",
            "annotations": change,
            "inputSchema": object(json!({ "name": { "type": "string", "minLength": 1 }, "description": { "type": "string" } }), json!(["name"])),
        },
        {
            "name": "leave_room",
            "description": "Leave a Marshal room, as the first mate.",
            "annotations": change,
            "inputSchema": object(json!({ "room": { "type": "string", "minLength": 1 } }), json!(["room"])),
        },
    ])
}

impl<L: Link> McpServer<L> {
    pub fn new(link: Arc<L>, session_id: String, install_id: String) -> Self {
        Self {
            link,
            session_id,
            install_id,
            identity_source: None,
        }
    }

    /// An MCP process outlives service reinstalls, and a reinstall can change the session id. Reading the
    /// identity on every call keeps `asSession` on the row the service actually registers; the startup
    /// value is only the fallback when the file cannot be read.
    pub fn with_identity_source(mut self, source: IdentitySource) -> Self {
        self.identity_source = Some(source);
        self
    }

    fn identity(&self) -> (String, String) {
        self.identity_source
            .as_ref()
            .and_then(|read| read())
            .unwrap_or_else(|| (self.session_id.clone(), self.install_id.clone()))
    }

    fn describe(&self, s: &Session) -> Value {
        json!({
            "sessionId": s.id.0.as_ref(),
            "nickname": self.link.nickname_for(s.id.0.as_ref()),
            "sessionName": s.session_name,
            "harness": s.kind,
            "operator": s.operator,
            "host": s.host.as_ref().map(|h| h.name.clone()),
            "project": s.project,
            "branch": s.git_branch,
            "status": s.current_task,
            "intake": s.intake,
            "lastActivityAt": s.last_activity_at,
        })
    }

    fn service_present(install_id: &str, row: Option<&Session>) -> bool {
        let prefix = format!("marshal-infinitary:{install_id}:");
        row.is_some_and(|r| {
            r.agent_id
                .as_deref()
                .is_some_and(|a| a.starts_with(&prefix))
                && crate::now_ms() - r.last_activity_at.unwrap_or(0) < PRESENT_MS
        })
    }

    /// The roster fills in after the connection opens; wait for it, bounded.
    async fn wait_for_roster(&self) -> Vec<Session> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let roster = self.link.roster();
            if (self.link.is_connected() && !roster.is_empty())
                || tokio::time::Instant::now() >= deadline
            {
                return roster;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn call_tool(&self, name: &str, args: &Value) -> Value {
        match self.run_tool(name, args).await {
            Ok(value) => text_result(&value),
            Err(message) => error_result(message),
        }
    }

    async fn run_tool(&self, name: &str, args: &Value) -> Result<Value, String> {
        let (me_owned, install_id) = self.identity();
        let me = me_owned.as_str();
        match name {
            "whoami" => {
                self.wait_for_roster().await;
                let row = self.link.session_row(me);
                let present = Self::service_present(&install_id, row.as_ref());
                Ok(json!({
                    "sessionId": me,
                    // Two separate facts: this process's own socket, and the service's registration on the roster.
                    "socketConnected": self.link.is_connected(),
                    "servicePresent": present,
                    "self": row.as_ref().map(|r| self.describe(r)),
                    "hint": (!present).then_some("The marshal-infinitary service has no live registration on this Marshal server; run marshal-infinitary status."),
                }))
            }
            "roster" => {
                let rows = self.wait_for_roster().await;
                Ok(Value::Array(
                    rows.iter()
                        .map(|s| {
                            let mut v = self.describe(s);
                            v["you"] = json!(s.id.0.as_ref() == me);
                            v
                        })
                        .collect(),
                ))
            }
            "messages" => {
                let room = arg_str(args, "room", false)?;
                let limit = arg_int(args, "limit")?.unwrap_or(50);
                if !(1..=200).contains(&limit) {
                    return Err("`limit` must be between 1 and 200".into());
                }
                let command = ReadMessages {
                    room: room
                        .as_deref()
                        .map(|r| marshal_entities::RoomId(Arc::from(r))),
                    from: arg_str(args, "from", false)?.map(|f| session_id(&f)),
                    to_session: None,
                    inbox: room.is_none(),
                    sent: false,
                    unread: arg_bool(args, "unread")?.unwrap_or(false),
                    thread_id: arg_str(args, "thread_id", false)?,
                    since: arg_int(args, "since")?,
                    limit: Some(limit as u32),
                    as_session: Some(session_id(me)),
                };
                let result = self
                    .link
                    .read_messages(command)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(json!({
                    "totalMatched": result.total_matched,
                    "messages": result.messages.iter().map(|m| json!({
                        "messageId": m.message_id.0.as_ref(),
                        "from": self.link.nickname_for(m.from_session_id.0.as_ref()),
                        "fromSessionId": m.from_session_id.0.as_ref(),
                        "to": m.to_session_id.as_ref().map(|s| s.0.to_string()).or_else(|| m.to_room_id.as_ref().map(|r| r.0.to_string())),
                        "threadId": m.thread_id,
                        "replyTo": m.reply_to.as_ref().map(|r| r.0.to_string()),
                        "responseRequired": m.response_required,
                        "sentAt": m.sent_at,
                        "body": m.body,
                    })).collect::<Vec<_>>(),
                }))
            }
            "send_message" => {
                let to = arg_str(args, "to", true)?.unwrap_or_default();
                let body = arg_str(args, "body", true)?.unwrap_or_default();
                if to == me {
                    return Err("that is your own session".into());
                }
                let delivery = match arg_opt_str(args, "delivery")?.as_deref() {
                    None | Some("interrupt") => marshal_entities::DeliveryMode::Interrupt,
                    Some("queue") => marshal_entities::DeliveryMode::Queue,
                    Some(_) => return Err("`delivery` must be interrupt or queue".into()),
                };
                let command = SendMessage {
                    to_session_id: session_id(&to),
                    response_required: arg_bool(args, "response_required")?.unwrap_or(false),
                    delivery,
                    thread_id: arg_opt_str(args, "thread_id")?,
                    reply_to: arg_opt_str(args, "reply_to")?.map(|r| message_id(&r)),
                    body,
                    as_session: Some(session_id(me)),
                };
                let result = self
                    .link
                    .send_message(command)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(json!({
                    "sent": true,
                    "messageId": result.message_id.0.as_ref(),
                    "to": clean(result.to_session_id.0.as_ref(), 128),
                    "livePush": serde_json::to_value(result.live_push).ok(),
                }))
            }
            "join_room" => {
                let command = JoinRoom {
                    name: arg_str(args, "name", true)?.unwrap_or_default(),
                    description: arg_opt_str(args, "description")?,
                    as_session: Some(session_id(me)),
                };
                let result = self
                    .link
                    .join_room(command)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
            "leave_room" => {
                let command = LeaveRoom {
                    room: arg_str(args, "room", true)?.unwrap_or_default(),
                    as_session: Some(session_id(me)),
                };
                let result = self
                    .link
                    .leave_room(command)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
            other => Err(format!("unknown tool {other}")),
        }
    }

    /// One JSON-RPC message in, the response out (none for a notification).
    pub async fn handle(&self, message: Value) -> Option<Value> {
        let id = message.get("id").cloned();
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let reply = |result: Value| {
            id.clone()
                .map(|id| json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        };
        let failure = |code: i64, text: &str| {
            id.clone().map(|id| json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": text } }))
        };
        match method {
            "initialize" => {
                let requested = message
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(PROTOCOL_VERSION);
                reply(json!({
                    "protocolVersion": requested,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "marshal-infinitary", "version": env!("CARGO_PKG_VERSION") },
                }))
            }
            "ping" => reply(json!({})),
            "tools/list" => reply(json!({ "tools": tool_definitions() })),
            "tools/call" => {
                let name = message
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args = message
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if !TOOL_NAMES.contains(&name) {
                    return failure(-32602, &format!("unknown tool {name}"));
                }
                reply(self.call_tool(name, &args).await)
            }
            m if m.starts_with("notifications/") => None,
            _ if id.is_none() => None,
            _ => failure(-32601, "method not found"),
        }
    }

    /// Serve until stdin closes.
    pub async fn serve_stdio(&self) -> std::io::Result<()> {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        let mut out = tokio::io::stdout();
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let response = match serde_json::from_str::<Value>(&line) {
                Ok(message) => self.handle(message).await,
                Err(error) => Some(
                    json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": error.to_string() } }),
                ),
            };
            if let Some(response) = response {
                out.write_all(format!("{response}\n").as_bytes()).await?;
                out.flush().await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{FakeLink, peer_row};

    fn server() -> (Arc<FakeLink>, McpServer<FakeLink>) {
        let link = Arc::new(FakeLink::default());
        (
            Arc::clone(&link),
            McpServer::new(link, "first-mate-test".into(), "install-test".into()),
        )
    }

    #[tokio::test]
    async fn it_follows_an_identity_that_changes_while_the_process_runs() {
        let link = Arc::new(FakeLink::default());
        let current = Arc::new(std::sync::Mutex::new((
            "first-mate-old".to_string(),
            "install-test".to_string(),
        )));
        let source = Arc::clone(&current);
        let s = McpServer::new(link, "first-mate-old".into(), "install-test".into())
            .with_identity_source(Box::new(move || Some(source.lock().unwrap().clone())));
        assert_eq!(
            data(&call(&s, "whoami", json!({})).await)["sessionId"],
            "first-mate-old"
        );
        current.lock().unwrap().0 = "first-mate-new".to_string();
        assert_eq!(
            data(&call(&s, "whoami", json!({})).await)["sessionId"],
            "first-mate-new"
        );
    }

    async fn call(s: &McpServer<FakeLink>, name: &str, args: Value) -> Value {
        let response = s.handle(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } })).await.unwrap();
        response["result"].clone()
    }

    fn data(result: &Value) -> Value {
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn it_lists_exactly_the_six_tools_with_reads_marked_read_only_and_no_broadcast() {
        let (_, s) = server();
        let response = s
            .handle(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
            .await
            .unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "join_room",
                "leave_room",
                "messages",
                "roster",
                "send_message",
                "whoami"
            ]
        );
        let read_only: Vec<(&str, bool)> = tools
            .iter()
            .map(|t| {
                (
                    t["name"].as_str().unwrap(),
                    t["annotations"]["readOnlyHint"].as_bool().unwrap(),
                )
            })
            .collect();
        for (name, hint) in read_only {
            assert_eq!(
                hint,
                ["whoami", "roster", "messages"].contains(&name),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn initialize_answers_with_tools_capability_and_echoes_the_clients_protocol_version() {
        let (_, s) = server();
        let response = s.handle(json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": "2024-11-05" } })).await.unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
        assert!(response["result"]["capabilities"]["tools"].is_object());
        assert!(
            s.handle(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn send_message_acts_as_the_services_session_and_refuses_the_own_session() {
        let (link, s) = server();
        let result = call(
            &s,
            "send_message",
            json!({ "to": "peer-a", "body": "hi", "reply_to": "m1" }),
        )
        .await;
        assert_eq!(data(&result)["sent"], true);
        let sent = link.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            (sent[0].to_session_id.0.as_ref(), sent[0].body.as_str()),
            ("peer-a", "hi")
        );
        assert_eq!(
            sent[0].as_session.as_ref().unwrap().0.as_ref(),
            "first-mate-test"
        );
        assert_eq!(sent[0].reply_to.as_ref().unwrap().0.as_ref(), "m1");
        let own = call(
            &s,
            "send_message",
            json!({ "to": "first-mate-test", "body": "me" }),
        )
        .await;
        assert_eq!(own["isError"], true);
        assert_eq!(link.sent.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_missing_or_malformed_argument_is_a_tool_error_not_a_send() {
        let (link, s) = server();
        assert_eq!(
            call(&s, "send_message", json!({ "to": "peer-a" })).await["isError"],
            true
        );
        assert_eq!(
            call(&s, "send_message", json!({ "to": "", "body": "x" })).await["isError"],
            true
        );
        assert_eq!(
            call(
                &s,
                "send_message",
                json!({ "to": "p", "body": "x", "delivery": "later" })
            )
            .await["isError"],
            true
        );
        assert_eq!(
            call(&s, "messages", json!({ "limit": 500 })).await["isError"],
            true
        );
        assert!(link.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unknown_tool_is_a_protocol_error() {
        let (_, s) = server();
        let response = s.handle(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "broadcast", "arguments": {} } })).await.unwrap();
        assert_eq!(response["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn whoami_reports_the_socket_and_the_services_registration_as_separate_facts() {
        let (link, s) = server();
        let none = data(&call(&s, "whoami", json!({})).await);
        assert_eq!(
            (
                none["socketConnected"].clone(),
                none["servicePresent"].clone()
            ),
            (json!(true), json!(false))
        );
        assert!(none["hint"].is_string());
        let mut row = peer_row("first-mate-test", "trevor");
        row.agent_id = Some("marshal-infinitary:install-test:abc".into());
        row.last_activity_at = Some(crate::now_ms());
        link.rows
            .lock()
            .unwrap()
            .insert("first-mate-test".into(), row);
        let present = data(&call(&s, "whoami", json!({})).await);
        assert_eq!(present["servicePresent"], true);
        assert!(present["hint"].is_null());
    }

    #[tokio::test]
    async fn another_installs_row_does_not_count_as_this_services_registration() {
        let (link, s) = server();
        let mut row = peer_row("first-mate-test", "trevor");
        row.agent_id = Some("marshal-infinitary:someone-else:abc".into());
        row.last_activity_at = Some(crate::now_ms());
        link.rows
            .lock()
            .unwrap()
            .insert("first-mate-test".into(), row);
        assert_eq!(
            data(&call(&s, "whoami", json!({})).await)["servicePresent"],
            false
        );
    }

    #[tokio::test]
    async fn roster_marks_the_callers_own_row() {
        let (link, s) = server();
        link.rows.lock().unwrap().insert(
            "first-mate-test".into(),
            peer_row("first-mate-test", "trevor"),
        );
        link.rows
            .lock()
            .unwrap()
            .insert("peer-a".into(), peer_row("peer-a", "trevor"));
        let roster = data(&call(&s, "roster", json!({})).await);
        let you: Vec<(&str, bool)> = roster
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["sessionId"].as_str().unwrap(),
                    r["you"].as_bool().unwrap(),
                )
            })
            .collect();
        assert!(you.contains(&("first-mate-test", true)) && you.contains(&("peer-a", false)));
    }

    #[tokio::test]
    async fn messages_reads_the_inbox_as_the_service_session_without_acking() {
        let (link, s) = server();
        link.inbox
            .lock()
            .unwrap()
            .push(crate::testkit::message("m1", "peer-a"));
        let result = data(&call(&s, "messages", json!({ "limit": 10 })).await);
        assert_eq!(result["messages"][0]["body"], "hello");
        assert_eq!(result["messages"][0]["fromSessionId"], "peer-a");
        assert!(link.acked.lock().unwrap().is_empty());
        let seen = link.reads.lock().unwrap().clone();
        assert_eq!(
            seen[0].as_session.as_ref().unwrap().0.as_ref(),
            "first-mate-test"
        );
        assert!(seen[0].inbox);
    }
}
