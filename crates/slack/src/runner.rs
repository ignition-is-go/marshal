use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures_util::{SinkExt as _, StreamExt as _};
use hyphae::cell::{Cell, CellImmutable};
use hyphae::{Gettable, Signal, Watchable};
use log::{info, warn};
use marshal_entities::{
    BroadcastMessage, BroadcastMessageResult, DeliveryMode, GetAllMessages, GetAllRoomMembers,
    GetAllRooms, GetAllSessionNicknames, GetAllSessions, JoinRoom, JoinRoomResult, Message,
    MessageId, RegisterSession, RoomId, Session, SessionId, SessionIntake, SessionNickname,
};
use myko::client::{ConnectionStatus, MykoClient, MykoProtocol};
use myko::prelude::{MEvent, MEventType};
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::config::Config;
use crate::ledger::LedgerState;
use crate::pulse_agents::PulseAgentsClient;
use crate::roles::RoleCatalog;
use crate::router::{
    self, InboundSlackAction, OutboundSlackAction, SlackIncomingEvent, format_help,
    format_human_sender, format_roster,
};
use crate::slack::{SlackClient, SlackPersona, SocketEnvelope, make_ack_payload};
use crate::triage::TriageClient;

#[derive(Clone, Debug)]
pub struct RoleDispatchRequest {
    pub channel: String,
    pub ts: String,
    pub thread_ts: String,
    pub role: String,
    pub body: String,
    pub sender_label: String,
    pub operator_email: Option<String>,
    pub is_dm: bool,
}

#[derive(Clone, Debug)]
pub struct TriageGoalRequest {
    pub channel: String,
    pub ts: String,
    pub thread_ts: String,
    pub body: String,
    pub sender_label: String,
    pub operator_email: Option<String>,
    pub is_dm: bool,
}

pub struct BridgeRunner {
    pub config: Config,
    pub slack_client: SlackClient,
    pub myko_client: Arc<MykoClient>,
    pub ledger: Arc<Mutex<LedgerState>>,
    pub ledger_path: PathBuf,
    pub sessions_store: Arc<RwLock<Vec<Session>>>,
    pub nicknames_store: Arc<RwLock<HashMap<String, String>>>,
    pub started_at: i64,
    pub catalog: Arc<RoleCatalog>,
    pub pulse_agents_client: Option<PulseAgentsClient>,
    pub triage_client: Option<TriageClient>,
}

impl BridgeRunner {
    pub async fn start(config: Config) -> Result<Arc<Self>> {
        let started_at = chrono::Utc::now().timestamp_millis();
        let ledger_path = config.state_dir.join("ledger.json");
        let ledger_state = LedgerState::load(&ledger_path)?;
        let ledger = Arc::new(Mutex::new(ledger_state));

        let catalog = if let Some(ref path) = config.roles_file {
            RoleCatalog::from_json_file(path)?
        } else {
            RoleCatalog::default()
        };
        let catalog = Arc::new(catalog);

        let pulse_agents_client = config.pulse_agents_url.as_ref().map(|url| {
            PulseAgentsClient::new(
                url.clone(),
                config.pulse_agents_auth_token.clone(),
                config.pulse_console_base_url.clone(),
                Duration::from_secs(config.launch_timeout_secs),
            )
        });

        let triage_client = config.triage_url.as_ref().map(|url| {
            TriageClient::new(
                url.clone(),
                config.triage_api_key.clone(),
                config.triage_model.clone(),
            )
        });

        let slack_client = SlackClient::new(
            config.slack_api_base.clone(),
            config.slack_bot_token.clone(),
            config.slack_app_token.clone(),
        )
        .with_default_icon_url(config.icon_url.clone());

        let myko_client = Arc::new(MykoClient::new());
        myko_client.set_protocol(MykoProtocol::JSON);
        myko_client.set_address(Some(config.marshal_server_address.clone()));

        info!(
            "connecting to marshal-server at {}",
            config.marshal_server_address
        );
        let status_cell = myko_client.connection_status();
        let connected = wait_for_connection(&status_cell, Duration::from_secs(10)).await;
        if !connected {
            warn!(
                "initial connection to {} timed out; continuing to connect in background",
                config.marshal_server_address
            );
        }

        let bridge_session = Session {
            id: SessionId(Arc::from(config.session_id.clone())),
            managed_presence: false,
            client_id: None,
            agent_id: Some("marshal-slack".into()),
            pid: std::process::id(),
            cwd: "/".into(),
            git_branch: None,
            current_task: Some("Slack Socket Mode bridge".into()),
            session_name: Some("marshal-slack".into()),
            activity: Some("idle".into()),
            kind: Some("bridge".into()),
            intake: Some(SessionIntake::Open),
            connected_at: started_at,
            last_activity_at: Some(started_at),
            last_tool: None,
            last_tool_at: None,
            operator: Some("bridge".into()),
            host: None,
            project: None,
            channels_enabled: Some(true),
            acks_pushes: None,
            session_url: None,
            levi_task: None,
        };

        let reg_cmd = RegisterSession {
            session: bridge_session.clone(),
        };
        let cell = myko_client.send_command::<RegisterSession, ()>(&reg_cmd);
        match await_command(cell, Duration::from_secs(3)).await {
            Ok(()) => {}
            Err(_) => {
                let event = MEvent::from_item(
                    &bridge_session,
                    MEventType::SET,
                    &uuid::Uuid::new_v4().to_string(),
                );
                let _ = myko_client.send_event(event);
            }
        }

        let sessions_store = Arc::new(RwLock::new(Vec::new()));
        let nicknames_store = Arc::new(RwLock::new(HashMap::new()));

        let sessions_cell = myko_client.watch_query::<GetAllSessions>(GetAllSessions {});
        let sessions_store_clone = Arc::clone(&sessions_store);
        let guard_sessions = sessions_cell.subscribe(move |signal| {
            if let Signal::Value(value) = signal {
                let list: Vec<Session> = (**value).iter().map(|s| (**s).clone()).collect();
                if let Ok(mut store) = sessions_store_clone.write() {
                    *store = list;
                }
            }
        });
        sessions_cell.own(guard_sessions);
        Box::leak(Box::new(sessions_cell));

        let nicknames_cell =
            myko_client.watch_query::<GetAllSessionNicknames>(GetAllSessionNicknames {});
        let nicknames_store_clone = Arc::clone(&nicknames_store);
        let guard_nicknames = nicknames_cell.subscribe(move |signal| {
            if let Signal::Value(value) = signal {
                let map: HashMap<String, String> = (**value)
                    .iter()
                    .map(|n: &Arc<SessionNickname>| {
                        (n.id.0.as_ref().to_string(), n.nickname.clone())
                    })
                    .collect();
                if let Ok(mut store) = nicknames_store_clone.write() {
                    *store = map;
                }
            }
        });
        nicknames_cell.own(guard_nicknames);
        Box::leak(Box::new(nicknames_cell));

        let rooms_cell = myko_client.watch_query::<GetAllRooms>(GetAllRooms {});
        Box::leak(Box::new(rooms_cell));
        let members_cell = myko_client.watch_query::<GetAllRoomMembers>(GetAllRoomMembers {});
        Box::leak(Box::new(members_cell));

        let runner = Arc::new(Self {
            config,
            slack_client,
            myko_client,
            ledger,
            ledger_path,
            sessions_store,
            nicknames_store,
            started_at,
            catalog,
            pulse_agents_client,
            triage_client,
        });

        runner.join_configured_channels().await;

        Ok(runner)
    }

    async fn join_configured_channels(&self) {
        for ch in &self.config.allowed_channels {
            let channel_name = self
                .slack_client
                .channel_name(ch)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| ch.clone());
            let room_display_name = format!("{}{}", self.config.room_prefix, channel_name);

            let join_cmd = JoinRoom {
                name: room_display_name.clone(),
                description: Some(format!("Slack bridge room for channel {ch}")),
                as_session: Some(SessionId(Arc::from(self.config.session_id.clone()))),
            };
            let cell = self
                .myko_client
                .send_command::<JoinRoom, JoinRoomResult>(&join_cmd);
            match await_command(cell, Duration::from_secs(5)).await {
                Ok(res) => {
                    let mut ledger = self.ledger.lock().await;
                    ledger.bind_channel(ch.clone(), res.room_id.0.to_string(), res.name);
                    let _ = ledger.save(&self.ledger_path);
                    info!("joined room {} for channel {}", res.room_id.0, ch);
                }
                Err(err) => {
                    warn!("failed to join room for channel {ch}: {err}");
                }
            }
        }
    }

    pub async fn resolve_target(&self, target_str: &str) -> Option<String> {
        let cleaned = target_str.trim().trim_start_matches('@');
        if cleaned.is_empty() {
            return None;
        }

        {
            if let Ok(nicks) = self.nicknames_store.read() {
                for (sess_id, nick) in nicks.iter() {
                    if nick.eq_ignore_ascii_case(cleaned) {
                        return Some(sess_id.clone());
                    }
                }
            }
        }

        {
            if let Ok(sessions) = self.sessions_store.read() {
                for s in sessions.iter() {
                    if s.id.0.as_ref() == cleaned {
                        return Some(s.id.0.to_string());
                    }
                }
                let prefix_matches: Vec<_> = sessions
                    .iter()
                    .filter(|s| s.id.0.starts_with(cleaned))
                    .collect();
                if prefix_matches.len() == 1 {
                    return Some(prefix_matches[0].id.0.to_string());
                }
                for s in sessions.iter() {
                    if let Some(ref name) = s.session_name
                        && name.eq_ignore_ascii_case(cleaned)
                    {
                        return Some(s.id.0.to_string());
                    }
                }
            }
        }

        None
    }

    pub async fn run_socket_mode_loop(
        self: Arc<Self>,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> Result<()> {
        let auth = self
            .slack_client
            .auth_test()
            .await
            .context("Slack auth_test failed during socket mode init")?;
        let bot_user_id = auth
            .user_id
            .context("missing bot user_id in auth_test response")?;
        info!("Slack bot authenticated as user_id: {bot_user_id}");

        loop {
            let mut shutdown = false;
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    info!("Socket Mode loop received shutdown signal");
                    break;
                }
                res = self.slack_client.open_socket_mode_url() => {
                    match res {
                        Ok(ws_url) => {
                            info!("connecting to Slack Socket Mode WebSocket");
                            match connect_async(&ws_url).await {
                                Ok((ws_stream, _)) => {
                                    info!("Slack Socket Mode connected");
                                    match self.handle_socket_stream(ws_stream, &bot_user_id, &mut shutdown_rx).await {
                                        Ok(true) => {
                                            shutdown = true;
                                        }
                                        Ok(false) => {}
                                        Err(e) => {
                                            warn!("Socket Mode stream ended with: {e}");
                                        }
                                    }
                                }
                                Err(err) => {
                                    warn!("failed to connect to Socket Mode WS: {err}");
                                }
                            }
                        }
                        Err(err) => {
                            warn!("failed to open Socket Mode URL: {err}");
                        }
                    }
                }
            }

            if shutdown {
                break;
            }

            tokio::select! {
                _ = shutdown_rx.recv() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            }
        }

        Ok(())
    }

    async fn handle_socket_stream<S>(
        self: &Arc<Self>,
        stream: S,
        bot_user_id: &str,
        shutdown_rx: &mut broadcast::Receiver<()>,
    ) -> Result<bool>
    where
        S: futures_util::Stream<
                Item = std::result::Result<WsMessage, tokio_tungstenite::tungstenite::Error>,
            > + futures_util::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error>
            + Unpin,
    {
        let (mut write, mut read) = stream.split();

        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    return Ok(true);
                }
                msg = read.next() => {
                    let Some(frame) = msg else {
                        break;
                    };
                    let frame = frame?;
                    match frame {
                        WsMessage::Text(text) => {
                            let text_str = text.as_str();
                            let envelope: SocketEnvelope = match serde_json::from_str(text_str) {
                                Ok(env) => env,
                                Err(e) => {
                                    warn!("failed to parse SocketEnvelope: {e} in {text_str}");
                                    continue;
                                }
                            };

                            if envelope.envelope_type == "hello" {
                                info!("Slack Socket Mode hello received");
                                continue;
                            }
                            if envelope.envelope_type == "disconnect" {
                                info!("Slack Socket Mode requested disconnect; reconnecting");
                                break;
                            }

                            if let Some(ref envelope_id) = envelope.envelope_id {
                                let ack = make_ack_payload(envelope_id);
                                if let Err(e) = write.send(WsMessage::Text(ack.into())).await {
                                    warn!("failed to send envelope ack: {e}");
                                    break;
                                }
                            }

                            self.process_envelope(envelope, bot_user_id).await;
                        }
                        WsMessage::Ping(data) => {
                            let _ = write.send(WsMessage::Pong(data)).await;
                        }
                        WsMessage::Close(_) => {
                            info!("Socket Mode received Close frame");
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

        Ok(false)
    }

    async fn process_envelope(self: &Arc<Self>, envelope: SocketEnvelope, bot_user_id: &str) {
        match envelope.envelope_type.as_str() {
            "events_api" => {
                let event = &envelope.payload["event"];
                if event.is_null() {
                    return;
                }

                let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let user = event.get("user").and_then(|v| v.as_str());
                let bot_id = event.get("bot_id").and_then(|v| v.as_str());
                let subtype = event.get("subtype").and_then(|v| v.as_str());
                let text = event.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let channel = event.get("channel").and_then(|v| v.as_str()).unwrap_or("");
                let channel_type = event.get("channel_type").and_then(|v| v.as_str());
                let ts = event.get("ts").and_then(|v| v.as_str()).unwrap_or("");
                let thread_ts = event.get("thread_ts").and_then(|v| v.as_str());

                let is_mention = event_type == "app_mention";
                let (sender_label, operator_email) = if let Some(uid) = user {
                    let email = self.slack_client.user_email(uid).await.ok().flatten();
                    let label = email.clone().unwrap_or_else(|| uid.to_string());
                    (label, email)
                } else {
                    ("unknown".to_string(), None)
                };

                let incoming = SlackIncomingEvent {
                    bot_user_id,
                    event_type,
                    user,
                    bot_id,
                    subtype,
                    text,
                    channel,
                    channel_type,
                    ts,
                    thread_ts,
                    is_mention,
                };

                let action = {
                    let ledger = self.ledger.lock().await;
                    router::route_inbound_slack(
                        &incoming,
                        &sender_label,
                        operator_email.as_deref(),
                        &self.config.allowed_channels,
                        &ledger,
                        &self.config.room_prefix,
                        &self.catalog,
                    )
                };

                self.execute_inbound_action(
                    action,
                    channel_type == Some("im") || channel.starts_with('D'),
                )
                .await;
            }
            "slash_commands" => {
                let text = envelope
                    .payload
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let channel = envelope
                    .payload
                    .get("channel_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let user_id = envelope
                    .payload
                    .get("user_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                let operator_email = self.slack_client.user_email(user_id).await.ok().flatten();
                let sender_label = operator_email
                    .clone()
                    .unwrap_or_else(|| user_id.to_string());

                if text.eq_ignore_ascii_case("roster") {
                    let sessions = self
                        .sessions_store
                        .read()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    let nicks = self
                        .nicknames_store
                        .read()
                        .map(|n| n.clone())
                        .unwrap_or_default();
                    let roster_text = format_roster(&sessions, &nicks);
                    let _ = self
                        .slack_client
                        .post_message(channel, None, &roster_text)
                        .await;
                } else if text.eq_ignore_ascii_case("roles") {
                    let _ = self
                        .slack_client
                        .post_message(channel, None, &self.catalog.format_roles())
                        .await;
                } else if text.eq_ignore_ascii_case("help") || text.is_empty() {
                    let _ = self
                        .slack_client
                        .post_message(channel, None, &format_help(&self.catalog))
                        .await;
                } else if text.starts_with('@')
                    && let Some((target, body)) = router::parse_target_and_body(text)
                {
                    let now_ts = chrono::Utc::now().timestamp_millis().to_string();
                    let thread_id = format!("slack:{channel}:{now_ts}");
                    let action = InboundSlackAction::DirectMessage {
                        target: target.to_string(),
                        sender_label,
                        body: body.to_string(),
                        thread_id,
                        reply_to: None,
                        channel: channel.to_string(),
                        message_ts: now_ts.clone(),
                        thread_ts: now_ts,
                        bind_owner: true,
                    };
                    self.execute_inbound_action(action, false).await;
                } else if let Some((_, spec, body)) =
                    router::parse_role_and_body(text, &self.catalog)
                {
                    let now_ts = chrono::Utc::now().timestamp_millis().to_string();
                    let action = InboundSlackAction::DispatchRole {
                        slack_channel: channel.to_string(),
                        slack_ts: now_ts.clone(),
                        slack_thread_ts: now_ts,
                        role: spec.name.clone(),
                        body: body.to_string(),
                        sender_label,
                        operator_email,
                    };
                    self.execute_inbound_action(action, false).await;
                } else {
                    let now_ts = chrono::Utc::now().timestamp_millis().to_string();
                    if let Some(default_role_key) = self.catalog.channel_defaults.get(channel)
                        && let Some(spec) = self.catalog.get_role(default_role_key)
                    {
                        let action = InboundSlackAction::DispatchRole {
                            slack_channel: channel.to_string(),
                            slack_ts: now_ts.clone(),
                            slack_thread_ts: now_ts,
                            role: spec.name.clone(),
                            body: text.to_string(),
                            sender_label,
                            operator_email,
                        };
                        self.execute_inbound_action(action, false).await;
                    } else if self.catalog.coordinator.is_some() || !self.catalog.roles.is_empty() {
                        let action = InboundSlackAction::TriageGoal {
                            slack_channel: channel.to_string(),
                            slack_ts: now_ts.clone(),
                            slack_thread_ts: now_ts,
                            body: text.to_string(),
                            sender_label,
                            operator_email,
                        };
                        self.execute_inbound_action(action, false).await;
                    } else {
                        let _ = self
                            .slack_client
                            .post_message(channel, None, &format_help(&self.catalog))
                            .await;
                    }
                }
            }
            "disconnect" => {
                info!("Socket Mode received disconnect request from Slack");
            }
            _ => {}
        }
    }

    async fn execute_inbound_action(self: &Arc<Self>, action: InboundSlackAction, is_dm: bool) {
        match action {
            InboundSlackAction::Ignore => {}
            InboundSlackAction::ReplyHelp { channel, thread_ts } => {
                let _ = self
                    .slack_client
                    .post_message(&channel, thread_ts.as_deref(), &format_help(&self.catalog))
                    .await;
            }
            InboundSlackAction::ReplyRoster { channel, thread_ts } => {
                let sessions = self
                    .sessions_store
                    .read()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                let nicks = self
                    .nicknames_store
                    .read()
                    .map(|n| n.clone())
                    .unwrap_or_default();
                let text = format_roster(&sessions, &nicks);
                let _ = self
                    .slack_client
                    .post_message(&channel, thread_ts.as_deref(), &text)
                    .await;
            }
            InboundSlackAction::PostSlackReply {
                channel,
                thread_ts,
                text,
            } => {
                let _ = self
                    .slack_client
                    .post_message(&channel, thread_ts.as_deref(), &text)
                    .await;
            }
            InboundSlackAction::DirectMessage {
                target,
                sender_label,
                body,
                thread_id,
                reply_to,
                channel,
                message_ts,
                thread_ts,
                bind_owner,
            } => {
                let _ = self
                    .slack_client
                    .add_reaction(&channel, &message_ts, "eyes")
                    .await;

                let target_session_id = self.resolve_target(&target).await;
                let Some(resolved_id) = target_session_id else {
                    let err_msg = format!("Target agent `@{target}` not found in active roster.");
                    let _ = self
                        .slack_client
                        .post_message(&channel, Some(&thread_ts), &err_msg)
                        .await;
                    return;
                };

                let mut send_cmd = marshal_entities::SendMessage {
                    to_session_id: SessionId(Arc::from(resolved_id.clone())),
                    response_required: false,
                    delivery: DeliveryMode::Interrupt,
                    thread_id: Some(thread_id.clone()),
                    reply_to: reply_to.map(|id| MessageId(Arc::from(id))),
                    body: format_human_sender(&sender_label, &body),
                    as_session: Some(SessionId(Arc::from(self.config.session_id.clone()))),
                };

                let cell = self
                    .myko_client
                    .send_command::<marshal_entities::SendMessage, marshal_entities::SendMessageResult>(
                        &send_cmd,
                    );
                let res = match await_command(cell, Duration::from_secs(5)).await {
                    Err(err) if err.contains("reply_to message") => {
                        send_cmd.reply_to = None;
                        let retry_cell = self
                            .myko_client
                            .send_command::<marshal_entities::SendMessage, marshal_entities::SendMessageResult>(
                                &send_cmd,
                            );
                        await_command(retry_cell, Duration::from_secs(5)).await
                    }
                    other => other,
                };
                match res {
                    Ok(_) => {
                        if bind_owner {
                            let mut ledger = self.ledger.lock().await;
                            ledger.bind_thread(
                                channel,
                                thread_ts,
                                thread_id,
                                Some(resolved_id),
                                is_dm,
                                None,
                            );
                            let _ = ledger.save(&self.ledger_path);
                        }
                    }
                    Err(err) => {
                        let err_text = format!("Failed to deliver message to `@{target}`: {err}");
                        let _ = self
                            .slack_client
                            .post_message(&channel, Some(&thread_ts), &err_text)
                            .await;
                    }
                }
            }
            InboundSlackAction::DispatchRole {
                slack_channel,
                slack_ts,
                slack_thread_ts,
                role,
                body,
                sender_label,
                operator_email,
            } => {
                let runner = Arc::clone(self);
                let req = RoleDispatchRequest {
                    channel: slack_channel,
                    ts: slack_ts,
                    thread_ts: slack_thread_ts,
                    role,
                    body,
                    sender_label,
                    operator_email,
                    is_dm,
                };
                tokio::spawn(async move {
                    runner.handle_dispatch_role(req).await;
                });
            }
            InboundSlackAction::TriageGoal {
                slack_channel,
                slack_ts,
                slack_thread_ts,
                body,
                sender_label,
                operator_email,
            } => {
                let runner = Arc::clone(self);
                let req = TriageGoalRequest {
                    channel: slack_channel,
                    ts: slack_ts,
                    thread_ts: slack_thread_ts,
                    body,
                    sender_label,
                    operator_email,
                    is_dm,
                };
                tokio::spawn(async move {
                    runner.handle_triage_goal(req).await;
                });
            }
            InboundSlackAction::BroadcastRoom {
                room_name,
                sender_label,
                body,
                thread_id,
                channel,
                message_ts,
                thread_ts,
            } => {
                let _ = self
                    .slack_client
                    .add_reaction(&channel, &message_ts, "eyes")
                    .await;

                let room_id = {
                    let ledger = self.ledger.lock().await;
                    ledger
                        .channels
                        .get(&channel)
                        .map(|c| c.room_id.clone())
                        .unwrap_or_else(|| {
                            // Slugify display name
                            room_name.to_lowercase().replace(' ', "-")
                        })
                };

                let bcast_cmd = BroadcastMessage {
                    to_room_id: RoomId(Arc::from(room_id)),
                    response_required: false,
                    delivery: DeliveryMode::Interrupt,
                    thread_id: Some(thread_id),
                    reply_to: None,
                    body: format_human_sender(&sender_label, &body),
                    as_session: Some(SessionId(Arc::from(self.config.session_id.clone()))),
                };

                let cell = self
                    .myko_client
                    .send_command::<BroadcastMessage, BroadcastMessageResult>(&bcast_cmd);
                if let Err(err) = await_command(cell, Duration::from_secs(5)).await {
                    let err_text = format!("Failed to broadcast to room `{room_name}`: {err}");
                    let _ = self
                        .slack_client
                        .post_message(&channel, Some(&thread_ts), &err_text)
                        .await;
                }
            }
        }
    }

    async fn handle_triage_goal(self: Arc<Self>, req: TriageGoalRequest) {
        let decision = if let Some(ref triage) = self.triage_client {
            triage
                .classify(&req.body, &req.channel, &self.catalog)
                .await
        } else {
            crate::triage::fallback_triage(&self.catalog)
        };

        match decision {
            Some(crate::triage::TriageDecision::Clarify { question }) => {
                let _ = self
                    .slack_client
                    .post_message(&req.channel, Some(&req.thread_ts), &question)
                    .await;
            }
            Some(crate::triage::TriageDecision::SingleRole { role, .. }) => {
                self.handle_dispatch_role(RoleDispatchRequest {
                    channel: req.channel,
                    ts: req.ts,
                    thread_ts: req.thread_ts,
                    role,
                    body: req.body,
                    sender_label: req.sender_label,
                    operator_email: req.operator_email,
                    is_dm: req.is_dm,
                })
                .await;
            }
            Some(crate::triage::TriageDecision::Coordinator { .. }) => {
                let mut coordinator_body = req.body.clone();
                if !self.catalog.roles.is_empty() {
                    coordinator_body
                        .push_str("\n\nAvailable specialist roles you can coordinate with:\n");
                    for spec in self.catalog.roles.values() {
                        coordinator_body
                            .push_str(&format!("- {}: {}\n", spec.name, spec.description));
                    }
                }
                self.handle_dispatch_role(RoleDispatchRequest {
                    channel: req.channel,
                    ts: req.ts,
                    thread_ts: req.thread_ts,
                    role: "coordinator".to_string(),
                    body: coordinator_body,
                    sender_label: req.sender_label,
                    operator_email: req.operator_email,
                    is_dm: req.is_dm,
                })
                .await;
            }
            None => {
                let help = crate::router::format_help(&self.catalog);
                let _ = self
                    .slack_client
                    .post_message(&req.channel, Some(&req.thread_ts), &help)
                    .await;
            }
        }
    }

    async fn handle_dispatch_role(self: Arc<Self>, req: RoleDispatchRequest) {
        let _ = self
            .slack_client
            .add_reaction(&req.channel, &req.ts, "eyes")
            .await;

        let Some(spec) = self.catalog.get_role(&req.role).cloned() else {
            let err_text = format!("Role `{}` is not configured in the role catalog.", req.role);
            let _ = self
                .slack_client
                .post_message(&req.channel, Some(&req.thread_ts), &err_text)
                .await;
            return;
        };

        let thread_id = format!("slack:{}:{}", req.channel, req.thread_ts);

        match spec.target {
            crate::roles::RoleTarget::OpenSession { .. } => {
                let sessions = self
                    .sessions_store
                    .read()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                let nicknames = self
                    .nicknames_store
                    .read()
                    .map(|n| n.clone())
                    .unwrap_or_default();

                let matched_session =
                    self.catalog
                        .resolve_open_session(&spec.target, &sessions, &nicknames);

                let Some(sess) = matched_session else {
                    let err_text = format!(
                        "No active open session found matching role `{}`.",
                        spec.name
                    );
                    let _ = self
                        .slack_client
                        .post_message(&req.channel, Some(&req.thread_ts), &err_text)
                        .await;
                    return;
                };

                let session_id = sess.id.0.to_string();

                let send_cmd = marshal_entities::SendMessage {
                    to_session_id: sess.id.clone(),
                    response_required: false,
                    delivery: DeliveryMode::Interrupt,
                    thread_id: Some(thread_id.clone()),
                    reply_to: None,
                    body: format_human_sender(&req.sender_label, &req.body),
                    as_session: Some(SessionId(Arc::from(self.config.session_id.clone()))),
                };

                let cell = self
                    .myko_client
                    .send_command::<marshal_entities::SendMessage, marshal_entities::SendMessageResult>(
                        &send_cmd,
                    );

                match await_command(cell, Duration::from_secs(5)).await {
                    Ok(_) => {
                        let mut ledger = self.ledger.lock().await;
                        ledger.bind_thread(
                            req.channel,
                            req.thread_ts,
                            thread_id,
                            Some(session_id),
                            req.is_dm,
                            Some(spec.name),
                        );
                        let _ = ledger.save(&self.ledger_path);
                    }
                    Err(err) => {
                        let err_text =
                            format!("Failed to deliver message to role `{}`: {err}", spec.name);
                        let _ = self
                            .slack_client
                            .post_message(&req.channel, Some(&req.thread_ts), &err_text)
                            .await;
                    }
                }
            }
            crate::roles::RoleTarget::ManagedPreset {
                ref environment_id,
                ref preset_id,
                ref workspace,
            } => {
                let Some(ref pulse_agents) = self.pulse_agents_client else {
                    let err_text =
                        "Pulse Agents managed launch is not configured (missing PULSE_AGENTS_URL).";
                    let _ = self
                        .slack_client
                        .post_message(&req.channel, Some(&req.thread_ts), err_text)
                        .await;
                    return;
                };

                let first_task = format_human_sender(&req.sender_label, &req.body);
                match pulse_agents
                    .launch_and_submit(
                        environment_id,
                        preset_id,
                        workspace,
                        &first_task,
                        req.operator_email.as_deref(),
                    )
                    .await
                {
                    Ok(identity) => {
                        {
                            let mut ledger = self.ledger.lock().await;
                            ledger.bind_thread(
                                req.channel.clone(),
                                req.thread_ts.clone(),
                                thread_id,
                                Some(identity.session_id.clone()),
                                req.is_dm,
                                Some(spec.name.clone()),
                            );
                            let _ = ledger.save(&self.ledger_path);
                        }

                        let persona = SlackPersona {
                            username: spec
                                .display_name
                                .clone()
                                .unwrap_or_else(|| spec.name.clone()),
                            icon_emoji: spec.icon_emoji.clone(),
                            icon_url: None,
                        };

                        let session_url_mrkdwn = pulse_agents
                            .session_url_for(&identity.session_id)
                            .map(|url| format!(" (<{url}|open session>)"))
                            .unwrap_or_default();

                        let confirmation = format!(
                            "Launched *{}* (`{}`) on `{}`{}",
                            spec.name, identity.session_id, identity.host, session_url_mrkdwn
                        );

                        let _ = self
                            .slack_client
                            .post_message_with_persona(
                                &req.channel,
                                Some(&req.thread_ts),
                                &confirmation,
                                Some(&persona),
                            )
                            .await;
                    }
                    Err(err) => {
                        let err_text = format!(
                            "Failed to launch managed agent for role `{}`: {err}",
                            spec.name
                        );
                        let _ = self
                            .slack_client
                            .post_message(&req.channel, Some(&req.thread_ts), &err_text)
                            .await;
                    }
                }
            }
        }
    }

    pub async fn run_outbound_watcher_loop(
        self: Arc<Self>,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> Result<()> {
        let (tx, mut rx) = mpsc::channel::<()>(16);
        let messages_cell = self
            .myko_client
            .watch_query::<GetAllMessages>(GetAllMessages {});

        let guard = messages_cell.subscribe(move |signal| {
            if let Signal::Value(_) = signal {
                let _ = tx.try_send(());
            }
        });
        messages_cell.own(guard);
        Box::leak(Box::new(messages_cell));

        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    info!("Outbound watcher loop received shutdown signal");
                    break;
                }
                _ = rx.recv() => {
                    self.flush_outbound_messages().await;
                }
                _ = tokio::time::sleep(Duration::from_millis(500)) => {
                    self.flush_outbound_messages().await;
                }
            }
        }

        Ok(())
    }

    pub async fn flush_outbound_messages(&self) {
        let messages_cell = self
            .myko_client
            .watch_query::<GetAllMessages>(GetAllMessages {});
        let mut messages: Vec<Message> =
            messages_cell.get().iter().map(|m| (**m).clone()).collect();
        messages.sort_by_key(|m| m.sent_at);

        let sessions = self
            .sessions_store
            .read()
            .map(|s| s.clone())
            .unwrap_or_default();
        let nicknames = self
            .nicknames_store
            .read()
            .map(|n| n.clone())
            .unwrap_or_default();

        for msg in messages {
            let from_id = msg.from_session_id.0.as_ref();
            let sender_sess = sessions.iter().find(|s| s.id.0.as_ref() == from_id);
            let sender_nick = nicknames
                .get(from_id)
                .map(|s| s.as_str())
                .unwrap_or(from_id);

            let action = {
                let mut ledger = self.ledger.lock().await;
                router::route_outbound_marshal(
                    &msg,
                    &self.config.session_id,
                    self.started_at,
                    &mut ledger,
                    sender_sess,
                    sender_nick,
                )
            };

            match action {
                OutboundSlackAction::Skip => {}
                OutboundSlackAction::SendOperatorDm {
                    operator_email,
                    thread_id,
                    formatted_text,
                    from_session_id,
                    marshal_message_id,
                } => match self.slack_client.user_id_by_email(&operator_email).await {
                    Ok(Some(user_id)) => match self.slack_client.open_dm(&user_id).await {
                        Ok(dm_channel) => {
                            let ledger = self.ledger.lock().await;
                            let existing_slack_thread = thread_id
                                .as_deref()
                                .and_then(|tid| ledger.lookup_marshal_thread(tid))
                                .map(|(c, t)| (c.to_string(), t.to_string()));

                            let persona = if let Some((ref c, ref t)) = existing_slack_thread {
                                ledger
                                    .lookup_slack_thread(c, t)
                                    .and_then(|tb| tb.role.as_ref())
                                    .and_then(|r| self.catalog.get_role(r))
                                    .map(|spec| SlackPersona {
                                        username: spec
                                            .display_name
                                            .clone()
                                            .unwrap_or_else(|| spec.name.clone()),
                                        icon_emoji: spec.icon_emoji.clone(),
                                        icon_url: None,
                                    })
                            } else {
                                None
                            };

                            if let Some((c, t)) = existing_slack_thread {
                                drop(ledger);
                                if let Ok(_ts) = self
                                    .slack_client
                                    .post_message_with_persona(
                                        &c,
                                        Some(&t),
                                        &formatted_text,
                                        persona.as_ref(),
                                    )
                                    .await
                                {
                                    let mut ledger = self.ledger.lock().await;
                                    if let Some(tb) = ledger.lookup_slack_thread_mut(&c, &t) {
                                        tb.last_marshal_message_id =
                                            Some(marshal_message_id.clone());
                                    }
                                    let _ = ledger.save(&self.ledger_path);
                                }
                            } else {
                                drop(ledger);
                                match self
                                    .slack_client
                                    .post_message_with_persona(
                                        &dm_channel,
                                        None,
                                        &formatted_text,
                                        persona.as_ref(),
                                    )
                                    .await
                                {
                                    Ok(posted_ts) => {
                                        let mut ledger = self.ledger.lock().await;
                                        let effective_tid = thread_id.unwrap_or_else(|| {
                                            format!("slack:{dm_channel}:{posted_ts}")
                                        });
                                        ledger.bind_thread(
                                            dm_channel.clone(),
                                            posted_ts.clone(),
                                            effective_tid,
                                            Some(from_session_id),
                                            true,
                                            None,
                                        );
                                        if let Some(tb) =
                                            ledger.lookup_slack_thread_mut(&dm_channel, &posted_ts)
                                        {
                                            tb.last_marshal_message_id = Some(marshal_message_id);
                                        }
                                        let _ = ledger.save(&self.ledger_path);
                                    }
                                    Err(err) => {
                                        warn!(
                                            "failed to post DM to {dm_channel} for {operator_email}: {err}"
                                        );
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            warn!("failed to open DM for Slack user {user_id}: {err}");
                        }
                    },
                    Ok(None) => {
                        warn!("Slack user not found for operator email: {operator_email}");
                    }
                    Err(err) => {
                        warn!("failed to lookup Slack user for {operator_email}: {err}");
                    }
                },
                OutboundSlackAction::ReplyTrackedThread {
                    slack_channel,
                    slack_thread_ts,
                    formatted_text,
                    marshal_message_id,
                } => {
                    let persona = {
                        let ledger = self.ledger.lock().await;
                        ledger
                            .lookup_slack_thread(&slack_channel, &slack_thread_ts)
                            .and_then(|tb| tb.role.as_ref())
                            .and_then(|r| self.catalog.get_role(r))
                            .map(|spec| SlackPersona {
                                username: spec
                                    .display_name
                                    .clone()
                                    .unwrap_or_else(|| spec.name.clone()),
                                icon_emoji: spec.icon_emoji.clone(),
                                icon_url: None,
                            })
                    };

                    match self
                        .slack_client
                        .post_message_with_persona(
                            &slack_channel,
                            Some(&slack_thread_ts),
                            &formatted_text,
                            persona.as_ref(),
                        )
                        .await
                    {
                        Ok(_) => {
                            let mut ledger = self.ledger.lock().await;
                            if let Some(tb) =
                                ledger.lookup_slack_thread_mut(&slack_channel, &slack_thread_ts)
                            {
                                tb.last_marshal_message_id = Some(marshal_message_id);
                            }
                            let _ = ledger.save(&self.ledger_path);
                        }
                        Err(err) => {
                            warn!(
                                "failed to post message into thread {slack_channel}:{slack_thread_ts}: {err}"
                            );
                        }
                    }
                }
                OutboundSlackAction::PostChannelRoom {
                    slack_channel,
                    formatted_text,
                    ..
                } => {
                    if let Err(err) = self
                        .slack_client
                        .post_message(&slack_channel, None, &formatted_text)
                        .await
                    {
                        warn!("failed to post message into channel {slack_channel}: {err}");
                    }
                }
            }
        }
    }
}

async fn wait_for_connection(
    cell: &Cell<ConnectionStatus, CellImmutable>,
    timeout: Duration,
) -> bool {
    if matches!(cell.get(), ConnectionStatus::Connected(_)) {
        return true;
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let tx_slot = Arc::new(std::sync::Mutex::new(Some(tx)));
    let guard = cell.subscribe(move |signal| {
        if let Signal::Value(val) = signal
            && matches!(**val, ConnectionStatus::Connected(_))
            && let Ok(mut slot) = tx_slot.lock()
            && let Some(tx) = slot.take()
        {
            let _ = tx.send(());
        }
    });
    cell.own(guard);
    tokio::time::timeout(timeout, rx).await.is_ok()
}

pub async fn await_command<R>(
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
    let tx_slot = Arc::new(std::sync::Mutex::new(Some(tx)));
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
            "command timed out after {} ms",
            timeout.as_millis()
        )),
    }
}
