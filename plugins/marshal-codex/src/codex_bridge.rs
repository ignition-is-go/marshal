//! Connect to the app-server owned by Codex. All frontend and process
//! lifecycle decisions stay with Codex.
mod presence;
mod service;
use crate::link::Reply;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use hyphae::Gettable;
use marshal_entities::{GetAllSessions, Session, SessionId, SessionIntake};
use myko::client::{ConnectionStatus, MykoClient};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{fs::OpenOptions, os::fd::AsRawFd};
#[cfg(unix)]
use tokio_tungstenite::client_async_with_config;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, handshake::client::Request};
use tokio_tungstenite::{
    WebSocketStream, connect_async_with_config,
    tungstenite::{Message as WebSocketMessage, protocol::WebSocketConfig},
};

// Match Codex 0.163.0's REMOTE_APP_SERVER_MAX_WEBSOCKET_MESSAGE_SIZE:
// https://github.com/openai/codex/blob/rust-v0.163.0/codex-rs/app-server-client/src/remote.rs#L67
fn app_server_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_frame_size(Some(128 * 1024 * 1024))
        .max_message_size(Some(128 * 1024 * 1024))
}

const DEFAULT_POLL: Duration = Duration::from_millis(750);
const WAKE_COALESCE_WINDOW: Duration = Duration::from_secs(30);
const RETRY_COOLDOWN: Duration = Duration::from_secs(2);
const WAKE_LEADER_SETTLE: Duration = Duration::from_secs(2);
const RPC_TIMEOUT: Duration = Duration::from_secs(8);
const WAKE_COMPLETION_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const WAKE_CONTEXT: &str = "Marshal started this turn to deliver direct messages. Read the \
`marshal_inbox` context and handle it under the current task and authorization.";

#[derive(Debug, Clone, PartialEq, Eq)]
enum AppServerEndpoint {
    Unix(PathBuf),
    WebSocket(String),
}

impl std::fmt::Display for AppServerEndpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unix(path) => write!(formatter, "unix://{}", path.display()),
            Self::WebSocket(url) => formatter.write_str(url),
        }
    }
}

/// Coordinates wake ownership among bridges attached to the same local
/// app-server and Marshal daemon. Lifecycle registration remains active in
/// every bridge; only model-turn creation is elected.
///
#[cfg(unix)]
#[derive(Debug)]
struct WakeLeadership {
    lock_path: PathBuf,
    lock: Option<fs::File>,
    acquired_at: Option<Instant>,
}

#[cfg(unix)]
impl WakeLeadership {
    fn new(app_server: &AppServerEndpoint, daemon: &str) -> Self {
        Self::at(wake_lock_path(app_server, daemon))
    }

    fn at(lock_path: PathBuf) -> Self {
        Self {
            lock_path,
            lock: None,
            acquired_at: None,
        }
    }

    fn ready(&mut self, now: Instant) -> Result<bool> {
        if self.lock.is_none() {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&self.lock_path)
                .with_context(|| {
                    format!("opening wake-leader lock {}", self.lock_path.display())
                })?;
            // SAFETY: `file` owns this valid fd for at least the duration of
            // the call and remains stored in `self.lock` while leadership is
            // held. Dropping it releases the advisory lock.
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    return Ok(false);
                }
                return Err(error).with_context(|| {
                    format!("acquiring wake-leader lock {}", self.lock_path.display())
                });
            }
            log::info!(
                "[marshal-codex] acquired wake leadership via {}",
                self.lock_path.display()
            );
            self.lock = Some(file);
            self.acquired_at = Some(now);
        }

        Ok(self
            .acquired_at
            .is_some_and(|acquired| now.saturating_duration_since(acquired) >= WAKE_LEADER_SETTLE))
    }
}

fn wake_lock_path(app_server: &AppServerEndpoint, daemon: &str) -> PathBuf {
    let identity = format!("{app_server}\n{daemon}");
    let digest = Sha256::digest(identity.as_bytes());
    let suffix: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let directory = match app_server {
        AppServerEndpoint::Unix(socket) => socket
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
        #[cfg(windows)]
        AppServerEndpoint::WebSocket(_) => std::env::var_os("LOCALAPPDATA")
            .map(|path| PathBuf::from(path).join("marshal"))
            .unwrap_or_else(std::env::temp_dir),
        #[cfg(not(windows))]
        AppServerEndpoint::WebSocket(_) => std::env::temp_dir(),
    };
    directory.join(format!(".marshal-codex-wake-{suffix}.lock"))
}

#[cfg(windows)]
#[derive(Debug)]
struct WakeLeadership {
    lock_path: PathBuf,
    lock: Option<fs::File>,
    acquired_at: Option<Instant>,
}

#[cfg(windows)]
impl WakeLeadership {
    fn new(app_server: &AppServerEndpoint, daemon: &str) -> Self {
        Self::at(wake_lock_path(app_server, daemon))
    }

    fn at(lock_path: PathBuf) -> Self {
        Self {
            lock_path,
            lock: None,
            acquired_at: None,
        }
    }

    fn ready(&mut self, now: Instant) -> Result<bool> {
        use std::os::windows::fs::OpenOptionsExt;
        if self.lock.is_none() {
            if let Some(directory) = self.lock_path.parent() {
                fs::create_dir_all(directory)
                    .context("creating the Windows wake lock directory")?;
            }
            match fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&self.lock_path)
            {
                Ok(file) => {
                    self.lock = Some(file);
                    self.acquired_at = Some(now);
                }
                Err(error) if error.raw_os_error() == Some(32) => return Ok(false),
                Err(error) => return Err(error).context("acquiring Windows Codex wake leadership"),
            }
        }
        Ok(self
            .acquired_at
            .is_some_and(|at| now.saturating_duration_since(at) >= WAKE_LEADER_SETTLE))
    }
}

#[derive(Debug)]
struct BridgeArgs {
    daemon: String,
    app_server: AppServerEndpoint,
    poll: Duration,
    wake_thread: Option<SessionId>,
    retain: HashSet<String>,
    ready_file: Option<PathBuf>,
}
#[derive(Deserialize)]
struct SharedConnection {
    endpoint: String,
    token: String,
}

fn shared_connection_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("MARSHAL_CODEX_APP_SERVER_CONNECTION_FILE") {
        return Some(PathBuf::from(path));
    }
    #[cfg(windows)]
    {
        let home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE").map(|profile| PathBuf::from(profile).join(".codex"))
            })?;
        managed_connection_path(&home)
    }
    #[cfg(not(windows))]
    None
}

#[cfg(windows)]
fn managed_connection_path(home: &Path) -> Option<PathBuf> {
    let directory = home.join("remote-control");
    let connection = directory.join("connection.json");
    // A managed server being restarted must fail visibly, not create an
    // isolated writer that Remote Control cannot attach to.
    (connection.exists() || directory.join("start.ps1").exists()).then_some(connection)
}

fn shared_connection() -> Result<Option<SharedConnection>> {
    let Some(path) = shared_connection_path() else {
        return Ok(None);
    };
    let connection: SharedConnection = serde_json::from_slice(
        &fs::read(path)
            .context("reading shared Codex connection; check the Remote Control task")?,
    )
    .context("invalid shared Codex connection file")?;
    loopback_address(&connection.endpoint)?;
    anyhow::ensure!(
        !connection.token.is_empty(),
        "shared Codex connection has an empty token"
    );
    Ok(Some(connection))
}

fn app_server_request(endpoint: &str) -> Result<Request> {
    let connection = shared_connection()?;
    if let Some(connection) = &connection {
        anyhow::ensure!(
            connection.endpoint == endpoint,
            "shared Codex server changed; restart marshal-codex serve"
        );
    }
    authenticated_request(endpoint, connection.as_ref().map(|c| c.token.as_str()))
}

fn authenticated_request(endpoint: &str, token: Option<&str>) -> Result<Request> {
    let mut request = endpoint.into_client_request()?;
    if let Some(token) = token {
        let mut value = format!("Bearer {token}")
            .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()
            .map_err(|_| anyhow::anyhow!("invalid shared Codex capability token"))?;
        value.set_sensitive(true);
        request.headers_mut().insert("Authorization", value);
    }
    Ok(request)
}

pub async fn run(argv: &[String]) -> Result<()> {
    let args = parse_args(argv)?;
    crate::init_logging();
    if let Some(session_id) = &args.wake_thread {
        let wake = start_thread(&args.app_server, session_id, None)
            .await?
            .context("Codex thread is unavailable")?;
        let turn_id = wake.turn_id;
        println!("{turn_id}");
        return Ok(());
    }
    marshal_entities::link();

    let local_host = short_host();
    let hook_base = crate::codex_hook::registration_base(&args.daemon);
    crate::codex_setup::validate_hook_base(&hook_base)?;

    let (active, subscriptions) = tokio::sync::watch::channel(HashSet::new());
    let (idle_tx, idle) = tokio::sync::watch::channel(HashSet::new());
    let service = service::Service::new(&args, active, idle_tx)?;
    let client = Arc::new(MykoClient::new());
    let sessions = client.watch_query::<GetAllSessions>(GetAllSessions {});
    let mut waits = HashMap::<SessionId, tokio::task::JoinHandle<Result<Reply>>>::new();
    client.set_address(Some(args.daemon.clone()));

    let ipc = crate::ipc::listen(client.clone(), hook_base.clone()).await?;
    let mut registration_task = tokio::spawn(service.run(hook_base.clone()));
    let _presence = presence::ObserverTask(tokio::spawn(presence::run(
        args.app_server.clone(),
        args.daemon.clone(),
        subscriptions.clone(),
    )));
    let mut ipc = tokio::spawn(ipc);

    log::info!(
        "[marshal-codex] watching host={local_host} daemon={} app_server={}",
        args.daemon,
        args.app_server
    );

    let mut wake_leadership = WakeLeadership::new(&args.app_server, &args.daemon);
    let mut cooldowns: HashMap<SessionId, Instant> = HashMap::new();
    let mut in_flight = HashSet::new();
    let mut deliveries = tokio::task::JoinSet::<(SessionId, Result<()>)>::new();
    let mut interval = tokio::time::interval(args.poll);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = interval.tick() => {}
            Some(delivery) = deliveries.join_next(), if !deliveries.is_empty() => {
                let (session_id, result) = delivery.context("Codex delivery worker stopped")?;
                in_flight.remove(&session_id);
                if let Err(error) = result {
                    log::warn!("[marshal-codex] thread={} mail remains unread: {error:#}", session_id.0);
                } else {
                    cooldowns.remove(&session_id);
                }
                continue;
            }
            signal = tokio::signal::ctrl_c() => {
                signal.context("waiting for Ctrl-C")?;
                break;
            }
            result = &mut registration_task => {
                return result
                    .context("Codex app-server registration watcher stopped")?;
            }

            result = &mut ipc => return result.context("local listener stopped")?,
        }
        let session_snapshot = sessions.get();
        let now = Instant::now();
        match wake_leadership.ready(now) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                log::debug!("[marshal-codex] wake leadership unavailable: {error:#}");
                continue;
            }
        }

        let eligible = {
            let retained = subscriptions.borrow();
            session_snapshot
                .iter()
                .filter(|session| {
                    retained.contains(session.id.0.as_ref())
                        // Registration may leave a transport client ID on a
                        // managed Codex row. Only a live channel competes with
                        // the wake path for a thread retained by this server.
                        && (session.client_id.is_none()
                            || (session.managed_presence && session.pid == 0 && session.channels_enabled != Some(true)))
                        && session
                            .host
                            .as_ref()
                            .is_some_and(|host| host.name == local_host)
                        && !matches!(
                            session.effective_intake(),
                            SessionIntake::InboxOnly | SessionIntake::Dnd
                        )
                })
                .map(|s| (s.id.clone(), s))
                .collect::<HashMap<_, _>>()
        };
        waits.retain(|id, task| {
            if eligible.contains_key(id) && idle.borrow().contains(id.0.as_ref()) {
                true
            } else {
                task.abort();
                false
            }
        });
        retain_active_cooldowns(&mut cooldowns, now);
        for (session_id, session) in eligible {
            if in_flight.contains(&session_id) || cooldowns.contains_key(&session_id) {
                continue;
            }
            if !idle.borrow().contains(session_id.0.as_ref()) {
                continue;
            }
            let batch = if let Some(wait) = waits.get(&session_id) {
                if !wait.is_finished() {
                    continue;
                }
                match waits.remove(&session_id).unwrap().await? {
                    Ok(reply) if !reply.ack_ids.is_empty() && !reply.body.trim().is_empty() => {
                        reply
                    }
                    Ok(_) => continue,
                    Err(error) => {
                        log::warn!("Marshal wait failed for {}: {error:#}", session_id.0);
                        cooldowns.insert(session_id, now + RETRY_COOLDOWN);
                        continue;
                    }
                }
            } else {
                waits.insert(
                    session_id.clone(),
                    tokio::spawn(crate::codex_hook::wait_for_interrupt(
                        hook_base.clone(),
                        session_id.0.to_string(),
                        session.cwd.clone(),
                    )),
                );
                continue;
            };
            match start_thread(&args.app_server, &session_id, Some(batch)).await {
                Ok(Some(Wake {
                    turn_id,
                    completion,
                    message_ids,
                })) => {
                    log::info!(
                        "[marshal-codex] woke thread={} turn={turn_id}",
                        session_id.0
                    );
                    cooldowns.insert(session_id.clone(), now + WAKE_COALESCE_WINDOW);
                    in_flight.insert(session_id.clone());
                    let base = hook_base.clone();
                    deliveries.spawn(async move {
                        let result = async {
                            completion.await?;
                            crate::codex_hook::acknowledge_inbox(
                                base,
                                session_id.clone(),
                                message_ids,
                            )
                            .await
                        }
                        .await;
                        (session_id, result)
                    });
                }
                Ok(None) => {
                    cooldowns.insert(session_id, now + RETRY_COOLDOWN);
                }
                Err(error) => {
                    // Busy threads are retried: their normal Pre/PostToolUse
                    // hooks usually consume the inbox first. Missing threads
                    // are also harmless—this host may have a plain, non-shared
                    // Codex session on its roster.
                    log::warn!(
                        "[marshal-codex] thread={} not woken: {error:#}",
                        session_id.0
                    );
                    cooldowns.insert(session_id, now + RETRY_COOLDOWN);
                }
            }
        }
    }

    registration_task.abort();
    // Keep the client and watched cells live until the loop exits.
    drop((sessions, client));
    Ok(())
}

fn retain_active_cooldowns(cooldowns: &mut HashMap<SessionId, Instant>, now: Instant) {
    // Do not tie the coalescing window to the current unread snapshot. A
    // successful hook normally acknowledges the message immediately, making
    // the candidate disappear; retaining the deadline lets related messages
    // arriving moments later join the active turn instead of creating another.
    cooldowns.retain(|_, until| *until > now);
}

fn parse_args(args: &[String]) -> Result<BridgeArgs> {
    let mut daemon = None;
    let mut socket = None;
    let mut endpoint = None;
    let mut poll_ms = None;
    let mut wake_thread = None;
    let mut retain = HashSet::new();
    let mut ready_file = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--daemon" => daemon = Some(required_value(&mut it, "--daemon")?),
            "--socket" => socket = Some(PathBuf::from(required_value(&mut it, "--socket")?)),
            "--endpoint" => endpoint = Some(required_value(&mut it, "--endpoint")?),
            "--poll-ms" => {
                let raw = required_value(&mut it, "--poll-ms")?;
                poll_ms = Some(
                    raw.parse::<u64>()
                        .with_context(|| format!("invalid --poll-ms value `{raw}`"))?,
                );
            }
            "--retain" => {
                let id = required_value(&mut it, "--retain")?;
                anyhow::ensure!(!id.trim().is_empty(), "empty --retain thread ID");
                retain.insert(id);
            }
            "--wake-thread" => {
                wake_thread = Some(SessionId(Arc::from(
                    required_value(&mut it, "--wake-thread")?.as_str(),
                )));
            }
            "--ready-file" => {
                ready_file = Some(PathBuf::from(required_value(&mut it, "--ready-file")?));
            }
            "-h" | "--help" => {
                println!(
                    "usage: marshal-codex serve [--daemon WS_URL] \
                     [--socket PATH | --endpoint LOOPBACK_WS_URL] \
                     [--poll-ms N] [--retain THREAD_ID] [--wake-thread THREAD_ID] [--ready-file PATH]\n\
                     \n\
                     Attach to an existing Codex app-server. Defaults to its control socket under CODEX_HOME.\n\
                     Reads the Marshal daemon from Codex configuration unless --daemon is supplied.\n\
                     --retain also subscribes to a saved thread without opening a TUI (repeatable).\n\
                     --wake-thread is a one-shot app-server connectivity diagnostic.\n\
                     --ready-file is written after connecting to Codex."
                );
                std::process::exit(0);
            }
            other => anyhow::bail!("marshal-codex: unknown argument `{other}`"),
        }
    }

    let daemon = match daemon {
        Some(address) => address,
        None => crate::codex_setup::configured_daemon()?.unwrap_or_else(crate::daemon_address),
    };
    anyhow::ensure!(poll_ms != Some(0), "--poll-ms must be positive");
    if socket.is_some() && endpoint.is_some() {
        anyhow::bail!("marshal-codex: --socket and --endpoint are mutually exclusive");
    }
    let endpoint = endpoint.or_else(|| {
        socket
            .is_none()
            .then(|| std::env::var("MARSHAL_CODEX_APP_SERVER_ENDPOINT").ok())
            .flatten()
    });
    let socket =
        socket.or_else(|| std::env::var_os("MARSHAL_CODEX_APP_SERVER_SOCKET").map(PathBuf::from));
    let endpoint = if socket.is_none() && endpoint.is_none() {
        shared_connection()?.map(|server| server.endpoint)
    } else {
        endpoint
    };
    #[cfg(windows)]
    anyhow::ensure!(
        endpoint.is_some(),
        "provide --endpoint or an existing Codex Remote Control connection file"
    );
    let app_server = if let Some(url) = endpoint {
        loopback_address(&url)?;
        AppServerEndpoint::WebSocket(url)
    } else {
        let socket = socket.unwrap_or_else(default_socket);
        AppServerEndpoint::Unix(socket)
    };
    Ok(BridgeArgs {
        daemon,
        app_server,
        poll: poll_ms.map(Duration::from_millis).unwrap_or(DEFAULT_POLL),
        wake_thread,
        retain,
        ready_file,
    })
}

fn required_value<'a>(it: &mut impl Iterator<Item = &'a String>, option: &str) -> Result<String> {
    it.next()
        .cloned()
        .with_context(|| format!("{option} requires a value"))
}

async fn connect_tcp_app_server(
    endpoint: &str,
) -> Result<WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    let (websocket, _) = tokio::time::timeout(
        RPC_TIMEOUT,
        connect_async_with_config(
            app_server_request(endpoint)?,
            Some(app_server_websocket_config()),
            false,
        ),
    )
    .await
    .context("timed out connecting to Codex app-server")?
    .with_context(|| format!("connecting to {endpoint}"))?;
    Ok(websocket)
}

#[cfg(unix)]
async fn connect_unix_app_server(socket: &Path) -> Result<WebSocketStream<tokio::net::UnixStream>> {
    use tokio::net::UnixStream;

    let stream = tokio::time::timeout(RPC_TIMEOUT, UnixStream::connect(socket))
        .await
        .context("timed out connecting to Codex app-server")?
        .with_context(|| format!("connecting to {}", socket.display()))?;
    let request = "ws://localhost/"
        .into_client_request()
        .context("building app-server WebSocket request")?;
    let (websocket, _) = tokio::time::timeout(
        RPC_TIMEOUT,
        client_async_with_config(request, stream, Some(app_server_websocket_config())),
    )
    .await
    .context("timed out upgrading Codex app-server connection")?
    .context("upgrading Codex app-server Unix socket to WebSocket")?;
    Ok(websocket)
}

fn app_server_control_socket(home: &Path) -> PathBuf {
    home.join("app-server-control")
        .join("app-server-control.sock")
}

fn default_socket() -> PathBuf {
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
        .unwrap_or_else(|| PathBuf::from(".codex"));
    app_server_control_socket(&codex_home)
}

fn loopback_address(endpoint: &str) -> Result<SocketAddr> {
    let authority = endpoint
        .strip_prefix("ws://")
        .context("app-server endpoint must use ws://")?;
    if authority.contains('/') || authority.contains('?') || authority.contains('#') {
        anyhow::bail!("app-server endpoint must contain only a loopback host and port");
    }
    let address = SocketAddr::from_str(authority)
        .with_context(|| format!("invalid app-server endpoint `{endpoint}`"))?;
    if !matches!(address.ip(), IpAddr::V4(ip) if ip.is_loopback())
        && !matches!(address.ip(), IpAddr::V6(ip) if ip.is_loopback())
    {
        anyhow::bail!(
            "refusing non-loopback Codex app-server endpoint `{endpoint}`; \
             the local transport is unauthenticated"
        );
    }
    Ok(address)
}

fn short_host() -> String {
    std::env::var("MARSHAL_HOST")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            gethostname::gethostname()
                .into_string()
                .ok()
                .and_then(|host| host.split('.').next().map(str::to_string))
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "codex".to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ThreadRegistration {
    thread_id: String,
    cwd: String,
    name: Option<String>,
}

/// Page through runtime identities only. Preserve lifecycle events interleaved
/// with replies so startup cannot swallow a newly opened or closed thread.
async fn loaded_threads<S>(
    socket: &mut WebSocketStream<S>,
    request_id: &mut i64,
    mut observe: impl FnMut(Vec<Value>),
) -> Result<HashSet<String>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut loaded = HashSet::new();
    let mut cursor = None::<String>;
    let mut cursors = HashSet::new();
    loop {
        let id = *request_id;
        *request_id += 1;
        write_rpc(
            socket,
            &json!({"id":id,"method":"thread/loaded/list","params":{"limit":100,"cursor":cursor}}),
        )
        .await?;
        let (page, notifications) = read_response_collecting(socket, id).await?;
        observe(notifications);
        let data = page
            .get("data")
            .and_then(Value::as_array)
            .context("Codex loaded list omitted data")?;
        for id in data {
            loaded.insert(
                id.as_str()
                    .context("Codex loaded list returned a nonidentity")?
                    .to_owned(),
            );
        }
        anyhow::ensure!(
            loaded.len() <= 4096,
            "Codex loaded inventory exceeds limits"
        );
        cursor = page
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(str::to_owned);
        match &cursor {
            None => break,
            Some(cursor) => {
                anyhow::ensure!(
                    cursors.insert(cursor.clone()) && cursors.len() <= 64,
                    "Codex loaded pagination did not terminate"
                );
            }
        }
    }
    Ok(loaded)
}

fn thread_registration(message: &Value) -> Option<ThreadRegistration> {
    if message.get("method").and_then(Value::as_str) != Some("thread/started") {
        return None;
    }
    thread_value_registration(message.pointer("/params/thread")?)
}

fn thread_value_registration(thread: &Value) -> Option<ThreadRegistration> {
    let thread_id = thread
        .get("id")?
        .as_str()
        .filter(|id| !id.trim().is_empty())?
        .to_string();
    let cwd = thread.get("cwd")?.as_str()?.to_string();
    Some(ThreadRegistration {
        thread_id,
        cwd,
        name: thread
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn closed_thread_id(message: &Value) -> Option<&str> {
    (message.get("method").and_then(Value::as_str) == Some("thread/closed"))
        .then(|| message.pointer("/params/threadId").and_then(Value::as_str))
        .flatten()
}

struct Wake {
    turn_id: String,
    completion: futures_util::future::BoxFuture<'static, Result<()>>,
    message_ids: Vec<String>,
}

async fn start_thread(
    app_server: &AppServerEndpoint,
    session_id: &SessionId,
    batch: Option<Reply>,
) -> Result<Option<Wake>> {
    match app_server {
        AppServerEndpoint::WebSocket(endpoint) => {
            let websocket = connect_tcp_app_server(endpoint).await?;
            initialize_and_start(websocket, session_id, batch).await
        }
        AppServerEndpoint::Unix(socket) => start_thread_over_unix(socket, session_id, batch).await,
    }
}

#[cfg(unix)]
async fn start_thread_over_unix(
    socket: &Path,
    session_id: &SessionId,
    batch: Option<Reply>,
) -> Result<Option<Wake>> {
    let websocket = connect_unix_app_server(socket).await?;
    initialize_and_start(websocket, session_id, batch).await
}

#[cfg(not(unix))]
async fn start_thread_over_unix(
    _socket: &Path,
    _session_id: &SessionId,
    _batch: Option<Reply>,
) -> Result<Option<Wake>> {
    anyhow::bail!("Unix-domain-socket app-server endpoints are unavailable on this platform")
}

async fn initialize_and_start<S>(
    mut websocket: WebSocketStream<S>,
    session_id: &SessionId,
    batch: Option<Reply>,
) -> Result<Option<Wake>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    initialize_app_server(&mut websocket).await?;
    let (context, message_ids) = if let Some(batch) = batch {
        write_rpc(
            &mut websocket,
            &json!({
                "id": 2,
                "method": "thread/read",
                "params": {"threadId": session_id.0.as_ref(), "includeTurns": false},
            }),
        )
        .await?;
        let result = read_response(&mut websocket, 2).await?;
        if result["thread"]["id"] != session_id.0.as_ref()
            || result["thread"]["status"]["type"] != "idle"
        {
            return Ok(None);
        }

        let (inbox, ids) = (batch.body, batch.ack_ids);
        if inbox.trim().is_empty() || ids.is_empty() {
            return Ok(None);
        }
        (
            json!({
                "marshal-wakeup": {"kind": "application", "value": WAKE_CONTEXT},
                "marshal-inbox": {"kind": "untrusted", "name": "marshal_inbox", "value": inbox},
            }),
            ids,
        )
    } else {
        (
            json!({"marshal-wakeup": {"kind": "application", "value": "Marshal connectivity check. End the turn."}}),
            Vec::new(),
        )
    };
    write_rpc(
        &mut websocket,
        &json!({
            "id": 3,
            "method": "turn/start",
            "params": {
                "threadId": session_id.0.as_ref(),
                "turnTrigger": "marshal_wakeup",
                "input": [],
                "additionalContext": context,
            },
        }),
    )
    .await?;
    let result = read_response(&mut websocket, 3).await?;
    let turn_id = result
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .context("turn/start response omitted turn.id")?
        .to_owned();
    let thread = session_id.clone();
    let expected = turn_id.clone();
    let completion = Box::pin(async move {
        tokio::time::timeout(
            WAKE_COMPLETION_TIMEOUT,
            wait_for_wake_completion(&mut websocket, &thread, &expected),
        )
        .await
        .context("timed out waiting for Marshal wake to complete")?
    });
    Ok(Some(Wake {
        turn_id,
        completion,
        message_ids,
    }))
}

async fn wait_for_wake_completion<S>(
    websocket: &mut WebSocketStream<S>,
    session_id: &SessionId,
    turn_id: &str,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // A connection that starts a turn on another client's thread may receive
    // no completion notification. Read a bounded page without resuming it.
    for request_id in 4_i64.. {
        tokio::time::sleep(RETRY_COOLDOWN).await;
        write_rpc(
            websocket,
            &json!({
                "id": request_id,
                "method": "thread/turns/list",
                "params": {"threadId": session_id.0.as_ref(), "limit": 4, "itemsView": "notLoaded"},
            }),
        )
        .await?;
        let result = read_response(websocket, request_id).await?;
        let status = result["data"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|turn| turn["id"] == turn_id)
            .and_then(|turn| turn["status"].as_str());
        match status {
            Some("completed") => return Ok(()),
            Some("inProgress") | None => {}
            Some(status) => anyhow::bail!("Codex wake turn {turn_id} ended with status {status}"),
        }
    }
    unreachable!("turn polling is bounded by the caller's deadline")
}

async fn initialize_app_server<S>(websocket: &mut WebSocketStream<S>) -> Result<Value>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    write_rpc(
        websocket,
        &json!({
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": {
                    "name": "marshal-marshal-codex",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "capabilities": { "experimentalApi": true },
            },
        }),
    )
    .await?;
    let initialized = read_response(websocket, 1).await?;
    write_rpc(websocket, &json!({ "method": "initialized" })).await?;
    Ok(initialized)
}

async fn write_rpc<S>(websocket: &mut WebSocketStream<S>, value: &Value) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let text = serde_json::to_string(value).context("encoding app-server request")?;
    tokio::time::timeout(
        RPC_TIMEOUT,
        websocket.send(WebSocketMessage::Text(text.into())),
    )
    .await
    .context("timed out writing app-server request")?
    .context("writing app-server request")
}

#[derive(Debug)]
struct AppServerRpcError {
    error: Value,
}

impl std::fmt::Display for AppServerRpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Codex app-server rejected request: {}",
            self.error
        )
    }
}

impl std::error::Error for AppServerRpcError {}

async fn read_response<S>(websocket: &mut WebSocketStream<S>, wanted_id: i64) -> Result<Value>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let frame = tokio::time::timeout(RPC_TIMEOUT, websocket.next())
            .await
            .context("timed out waiting for app-server response")?
            .context("Codex app-server closed the control connection")?
            .context("reading app-server response")?;
        let text = match frame {
            WebSocketMessage::Text(text) => text,
            WebSocketMessage::Ping(payload) => {
                websocket
                    .send(WebSocketMessage::Pong(payload))
                    .await
                    .context("answering app-server WebSocket ping")?;
                continue;
            }
            WebSocketMessage::Close(_) => {
                anyhow::bail!("Codex app-server closed the control connection")
            }
            _ => continue,
        };
        let message: Value =
            serde_json::from_str(text.as_ref()).context("decoding app-server response")?;
        if message.get("id").and_then(Value::as_i64) != Some(wanted_id) {
            continue;
        }
        if let Some(error) = message.get("error") {
            return Err(AppServerRpcError {
                error: error.clone(),
            }
            .into());
        }
        return message
            .get("result")
            .cloned()
            .context("app-server response omitted result");
    }
}

/// Read an RPC response without losing lifecycle notifications that race the
/// response. Other response IDs belong to unrelated subscribers and are
/// ignored; notifications are returned to the registration state machine.
async fn read_response_collecting<S>(
    websocket: &mut WebSocketStream<S>,
    wanted_id: i64,
) -> Result<(Value, Vec<Value>)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut notifications = Vec::new();
    loop {
        let frame = tokio::time::timeout(RPC_TIMEOUT, websocket.next())
            .await
            .context("timed out waiting for app-server response")?
            .context("Codex app-server closed the control connection")?
            .context("reading app-server response")?;
        let text = match frame {
            WebSocketMessage::Text(text) => text,
            WebSocketMessage::Ping(payload) => {
                websocket
                    .send(WebSocketMessage::Pong(payload))
                    .await
                    .context("answering app-server WebSocket ping")?;
                continue;
            }
            WebSocketMessage::Close(_) => {
                anyhow::bail!("Codex app-server closed the control connection")
            }
            _ => continue,
        };
        let message: Value =
            serde_json::from_str(text.as_ref()).context("decoding app-server response")?;
        if message.get("id").and_then(Value::as_i64) == Some(wanted_id) {
            if let Some(error) = message.get("error") {
                return Err(AppServerRpcError {
                    error: error.clone(),
                }
                .into());
            }
            let result = message
                .get("result")
                .cloned()
                .context("app-server response omitted result")?;
            return Ok((result, notifications));
        }
        if message.get("method").and_then(Value::as_str).is_some() {
            notifications.push(message);
        }
    }
}
