//! Codex live-delivery bridge.
//!
//! Codex hooks can add context only when a turn already starts. They cannot
//! wake an idle TUI. Codex's app-server protocol *can*: a second client may
//! issue `turn/start` for a thread, and every frontend attached to that server
//! receives the resulting turn events.
//!
//! `marshal-shim codex-run` opts into that topology:
//!
//! 1. start a local Codex app-server;
//! 2. subscribe this bridge to app-server lifecycle events;
//! 3. attach the TUI with `codex --remote`.
//!
//! A validated Linux native tmux launch owns a dedicated server and persistent
//! bridge. Its pane supervisor replaces exited frontends on the next raw tmux
//! attachment. The bridge retains real subscriptions to resumable threads until
//! explicit managed stop. Other Unix launches use Codex's managed daemon.
//! Windows reuses an explicitly configured shared server or starts an
//! authenticated server for this user and CODEX_HOME.
//!
//! The bridge watches marshal's durable message/read views. When a direct
//! unread message targets an idle thread on the local app-server, the bridge
//! claims its inbox and starts a turn with untrusted context. The bridge
//! acknowledges the batch after the matching turn completes successfully.
//! Room broadcasts remain ambient, and a failed wake leaves the message unread.
//! On Unix, per-TUI bridges attached to the shared app-server elect one
//! host-local wake leader; every bridge still observes lifecycle events.
//! A per-TUI loopback proxy observes that connection's authoritative
//! `thread/started` event or picker-issued `thread/resume` request, while the
//! bridge registers its root session id before the first prompt. `codex-run`
//! does not launch the TUI until both are ready.
//!
//! This is intentionally opt-in. A plain `codex` process owns an in-process
//! backend with no control socket, so there is nowhere safe for a peer process
//! to send `turn/start`; it retains hook-boundary inbox delivery.

mod adoption;
mod keeper;
#[cfg(target_os = "linux")]
mod managed;
mod presence;
#[cfg(windows)]
mod windows_server;
use keeper::ThreadKeepers;

use std::net::{TcpListener, TcpStream};
use std::{
    collections::{HashMap, HashSet},
    fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    str::FromStr,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{
    fs::OpenOptions,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{fs::PermissionsExt, net::UnixStream},
    },
};

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use hyphae::Gettable;
use marshal_entities::{
    GetAllMessageReads, GetAllMessages, GetAllSessions, Message, MessageRead, Session, SessionId,
    SetSessionSessionName,
};
use myko::client::{ConnectionStatus, MykoClient};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, handshake::client::Request};
use tokio_tungstenite::{
    WebSocketStream, connect_async_with_config,
    tungstenite::{Message as WebSocketMessage, protocol::WebSocketConfig},
};
#[cfg(unix)]
use tokio_tungstenite::{accept_async_with_config, client_async_with_config};

// Match Codex 0.163.0's REMOTE_APP_SERVER_MAX_WEBSOCKET_MESSAGE_SIZE:
// https://github.com/openai/codex/blob/rust-v0.163.0/codex-rs/app-server-client/src/remote.rs#L67
fn app_server_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_frame_size(Some(128 * 1024 * 1024))
        .max_message_size(Some(128 * 1024 * 1024))
}

const TUI_PROXY_TOKEN_ENV: &str = "MARSHAL_CODEX_TUI_PROXY_TOKEN";

const DEFAULT_POLL: Duration = Duration::from_millis(750);
const WAKE_COALESCE_WINDOW: Duration = Duration::from_secs(30);
const RETRY_COOLDOWN: Duration = Duration::from_secs(2);
const WAKE_LEADER_SETTLE: Duration = Duration::from_secs(2);
const RPC_TIMEOUT: Duration = Duration::from_secs(8);
const BRIDGE_START_TIMEOUT: Duration = Duration::from_secs(10);
const TUI_RECOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const REGISTRATION_RETRY: Duration = Duration::from_secs(2);
const APP_SERVER_START_TIMEOUT: Duration = Duration::from_secs(10);
const WAKE_COMPLETION_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const WAKE_CONTEXT: &str = "Marshal started this turn to deliver direct messages. Read the \
`marshal_inbox` tool output and handle it under the current task and authorization.";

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
/// Unix `codex-run` launchers share one managed app-server, so without this
/// lock every per-TUI bridge sees the same unread row and submits the same
/// `turn/start`. Windows uses an exclusive file handle for the same election.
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
                "[codex-bridge] acquired wake leadership via {}",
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
    ready_file: Option<PathBuf>,
    launcher_state_file: Option<PathBuf>,
    launcher_cwd: Option<PathBuf>,
    launcher_thread_id: Option<String>,
    tui_proxy: Option<AppServerEndpoint>,
    launcher_stdin: bool,
    keep_threads: bool,
    #[cfg(target_os = "linux")]
    owned_groups: Vec<managed::GroupIdentity>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct LauncherState {
    generation: u64,
    connected: bool,
    thread_id: Option<String>,
    #[serde(default)]
    active_thread_id: Option<String>,
    #[serde(default)]
    kept_threads: HashSet<String>,
    #[serde(default)]
    retained_thread_id: Option<String>,
}

impl LauncherState {
    fn recovery_thread_id(&self) -> Option<&str> {
        self.active_thread_id
            .as_deref()
            .or(self.thread_id.as_deref())
    }

    #[cfg(any(target_os = "linux", test))]
    fn managed_thread_id(&self) -> Option<&str> {
        self.recovery_thread_id()
            .filter(|id| self.kept_threads.contains(*id))
            .or(self.retained_thread_id.as_deref())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadRetention {
    DeferredTurn,
    Persistent,
    Ephemeral,
}

#[derive(Debug)]
struct LauncherStateWriter {
    path: PathBuf,
    state: LauncherState,
    launch_id: Option<String>,
    selection_sequence: u64,
    confirmed_sequence: u64,
    thread_retention: HashMap<String, ThreadRetention>,
    keepers: Option<Arc<ThreadKeepers>>,
}

#[derive(Debug, PartialEq, Eq)]
enum RegistrationBinding {
    Unscoped,
    Pending,
    Selected(String),
    Relevant,
    OtherThread,
}

type SharedLauncherState = Arc<tokio::sync::Mutex<LauncherStateWriter>>;

impl LauncherStateWriter {
    fn new(
        path: PathBuf,
        _cwd: PathBuf,
        thread_id: Option<String>,
        launch_id: Option<String>,
    ) -> Self {
        Self {
            path,
            launch_id,
            selection_sequence: 0,
            confirmed_sequence: 0,
            thread_retention: thread_id
                .iter()
                .cloned()
                .map(|id| (id, ThreadRetention::Persistent))
                .collect(),
            keepers: None,
            state: LauncherState {
                thread_id,
                ..LauncherState::default()
            },
        }
    }

    fn registration_binding(&self, thread_id: &str) -> RegistrationBinding {
        if self.thread_retention.get(thread_id) == Some(&ThreadRetention::Ephemeral) {
            return RegistrationBinding::OtherThread;
        }
        let Some(launch_id) = self.launch_id.as_ref() else {
            return RegistrationBinding::Unscoped;
        };
        match self.state.thread_id.as_deref() {
            None => RegistrationBinding::Pending,
            Some(selected) if selected == thread_id => {
                RegistrationBinding::Selected(launch_id.clone())
            }
            Some(_)
                if self.state.active_thread_id.as_deref() == Some(thread_id)
                    || self.state.retained_thread_id.as_deref() == Some(thread_id)
                    || self.state.kept_threads.contains(thread_id) =>
            {
                RegistrationBinding::Relevant
            }
            Some(_) => RegistrationBinding::OtherThread,
        }
    }

    fn connected(&mut self) -> Result<()> {
        self.state.generation = self.state.generation.saturating_add(1);
        self.state.connected = true;
        self.persist()
    }

    fn disconnected(&mut self) -> Result<()> {
        self.state.connected = false;
        self.persist()
    }

    fn selection_requested(&mut self) -> Result<u64> {
        let sequence = self
            .selection_sequence
            .checked_add(1)
            .context("Codex TUI selection request counter exhausted")?;
        self.selection_sequence = sequence;
        Ok(sequence)
    }

    fn confirmed_selection(&mut self, thread_id: &str, sequence: u64) -> Result<()> {
        if sequence <= self.confirmed_sequence {
            return Ok(());
        }
        self.state
            .thread_id
            .get_or_insert_with(|| thread_id.to_string());
        self.state.active_thread_id = Some(thread_id.to_string());
        if self.state.kept_threads.contains(thread_id) {
            self.state.retained_thread_id = Some(thread_id.to_owned());
        }
        self.confirmed_sequence = sequence;
        self.persist()
    }

    async fn resolve_lifetime(&mut self, thread_id: &str, ephemeral: bool) -> Result<()> {
        let previous = self.thread_retention.get(thread_id).copied();
        if previous == Some(ThreadRetention::Ephemeral) {
            return Ok(());
        }
        self.thread_retention.insert(
            thread_id.to_owned(),
            if ephemeral {
                ThreadRetention::Ephemeral
            } else {
                ThreadRetention::Persistent
            },
        );
        if previous == Some(ThreadRetention::DeferredTurn) && !ephemeral {
            self.retain_when_confirmed(thread_id).await?;
        }
        Ok(())
    }

    async fn retain_when_confirmed(&mut self, thread_id: &str) -> Result<()> {
        match self.thread_retention.get(thread_id) {
            Some(ThreadRetention::Ephemeral | ThreadRetention::DeferredTurn) => Ok(()),
            Some(ThreadRetention::Persistent) => {
                if let Some(keepers) = &self.keepers {
                    keepers.retain(thread_id).await?;
                    self.kept(thread_id)?;
                }
                Ok(())
            }
            None => {
                self.thread_retention
                    .insert(thread_id.to_owned(), ThreadRetention::DeferredTurn);
                Ok(())
            }
        }
    }

    fn kept(&mut self, thread_id: &str) -> Result<()> {
        self.state.kept_threads.insert(thread_id.to_owned());
        if self.state.recovery_thread_id() == Some(thread_id) {
            self.state.retained_thread_id = Some(thread_id.to_owned());
        }
        self.persist()
    }

    fn persist(&self) -> Result<()> {
        let encoded = serde_json::to_vec(&self.state).context("encoding codex-run state")?;
        let temporary = self.path.with_extension("tmp");
        fs::write(&temporary, encoded)
            .with_context(|| format!("writing codex-run state {}", self.path.display()))?;
        fs::rename(&temporary, &self.path)
            .with_context(|| format!("replacing codex-run state {}", self.path.display()))
    }
}

struct LaunchedAppServer {
    remote: String,
    bridge_args: Vec<String>,
    child: Option<Child>,
    proxy_path: Option<PathBuf>,
    #[cfg(windows)]
    windows_auth: Option<WindowsOwnedServerAuth>,
}

#[cfg(windows)]
struct WindowsOwnedServerAuth {
    connection_file: PathBuf,
    proxy_token: String,
}

/// Launch a normal interactive Codex TUI against a shared local app-server while
/// a local bridge watches for direct Marshal messages.
pub fn run_codex(args: &[String]) -> Result<()> {
    if matches!(
        args.first().map(String::as_str),
        Some("-h") | Some("--help")
    ) {
        println!(
            "usage: marshal-shim codex-run [CODEX_ARGS...]\n\
             \n\
             Starts a local Codex app-server plus the Marshal wake bridge, then\n\
             attaches the TUI to it. Direct Marshal messages can start an idle\n\
             turn; plain Codex remains inbox-at-next-boundary.\n\
             \n\
             Set MARSHAL_CODEX_BIN to override the `codex` executable.\n\
             Set MARSHAL_CODEX_APP_SERVER_CONNECTION_FILE to use an externally managed Windows server."
        );
        return Ok(());
    }

    let codex = std::env::var("MARSHAL_CODEX_BIN").unwrap_or_else(|_| "codex".to_string());
    run_codex_binary(&codex, args)
}

#[cfg(windows)]
pub fn run_server_command(args: &[String]) -> Result<()> {
    windows_server::command(args)
}

fn launch_id_from_env() -> Option<String> {
    std::env::var("MARSHAL_LAUNCH_ID")
        .ok()
        .filter(|id| !id.is_empty())
}

fn codex_child(codex: &str) -> Command {
    let mut command = Command::new(codex);
    if launch_id_from_env().is_some() {
        // The shared app-server may run later sessions unrelated to this launch.
        command
            .env_remove("MARSHAL_LAUNCH_ID")
            .env_remove("MARSHAL_OPERATOR");
    }
    command
}

fn run_codex_binary(codex: &str, args: &[String]) -> Result<()> {
    let managed_launch = launch_id_from_env().is_some();
    let daemon = if managed_launch {
        crate::daemon_address()
    } else {
        crate::codex_setup::configured_daemon()
            .context("reading the Marshal endpoint from Codex configuration")?
            .unwrap_or_else(crate::daemon_address)
    };
    if managed_launch {
        let hook_base = crate::codex_hook::registration_base(&daemon);
        crate::codex_setup::check_launch_wiring(&daemon, &hook_base)
            .context("Codex launch requires working Marshal inbox wiring")?;
    }
    #[cfg(target_os = "linux")]
    let managed = managed::ManagedContext::discover()?;
    #[cfg(not(target_os = "linux"))]
    let managed: Option<()> = None;
    let mut app_server = match if managed.is_some() {
        launch_isolated_app_server(codex, true)
    } else {
        launch_app_server(codex)
    } {
        Ok(app_server) => app_server,
        Err(error) => return run_native_codex(codex, args, &error),
    };
    #[cfg(target_os = "linux")]
    let server_guard = if managed.is_some() {
        Some(managed::OwnedGroup::capture(
            app_server
                .child
                .as_ref()
                .context("managed server is not owned")?
                .id(),
        )?)
    } else {
        None
    };
    let ready_file = std::env::temp_dir().join(format!(
        "marshal-codex-bridge-{}.ready",
        uuid::Uuid::new_v4()
    ));
    let launcher_state_file = std::env::temp_dir().join(format!(
        "marshal-codex-launcher-{}.json",
        uuid::Uuid::new_v4()
    ));
    let cwd = std::env::current_dir().context("getting codex-run cwd")?;
    let thread_cwd = codex_thread_cwd(args, &cwd);
    let mut bridge_args = app_server.bridge_args.clone();
    bridge_args.extend(["--daemon".to_owned(), daemon]);
    bridge_args.push("--ready-file".to_string());
    bridge_args.push(ready_file.to_string_lossy().into_owned());
    bridge_args.push("--launcher-state-file".to_string());
    bridge_args.push(launcher_state_file.to_string_lossy().into_owned());
    bridge_args.push("--launcher-cwd".to_string());
    bridge_args.push(thread_cwd.to_string_lossy().into_owned());
    if let Some(thread_id) = explicit_resume_thread_id(args) {
        bridge_args.push("--launcher-thread-id".to_string());
        bridge_args.push(thread_id);
    }

    #[cfg(target_os = "linux")]
    if let Some(server_guard) = server_guard.as_ref() {
        bridge_args.extend([
            "--keep-threads".to_owned(),
            "--owned-group".to_owned(),
            server_guard.argument(),
            "--owned-group".to_owned(),
            managed::OwnedGroup::identity(std::process::id())?,
        ]);
    }
    let this = std::env::current_exe().context("locating marshal-shim executable")?;
    let mut bridge_command = Command::new(this);
    bridge_command
        .arg("codex-bridge")
        .args(&bridge_args)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    if let Some(auth) = &app_server.windows_auth {
        bridge_command
            .env(
                "MARSHAL_CODEX_APP_SERVER_CONNECTION_FILE",
                &auth.connection_file,
            )
            .env(TUI_PROXY_TOKEN_ENV, &auth.proxy_token);
    }
    #[cfg(unix)]
    let (bridge_stdin, _launcher_liveness) =
        UnixStream::pair().context("creating launcher liveness pipe")?;
    #[cfg(unix)]
    bridge_command
        .arg("--launcher-stdin")
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(bridge_stdin)));
    #[cfg(not(unix))]
    bridge_command.stdin(Stdio::null());
    #[cfg(target_os = "linux")]
    if managed.is_some() {
        managed::process_group(&mut bridge_command);
        bridge_command.env_remove("MARSHAL_CODEX_APP_SERVER_CONNECTION_FILE");
    }
    let bridge = bridge_command
        .spawn()
        .context("starting Codex live-delivery bridge");
    let mut bridge = match bridge {
        Ok(bridge) => bridge,
        Err(error) => {
            cleanup_proxy(&app_server);
            stop_owned_app_server(&mut app_server);
            return run_native_codex(codex, args, &error);
        }
    };
    if let Err(error) = wait_for_bridge_ready(&mut bridge, &ready_file) {
        let _ = bridge.kill();
        let _ = bridge.wait();
        let _ = fs::remove_file(&ready_file);
        let _ = fs::remove_file(&launcher_state_file);
        cleanup_proxy(&app_server);
        stop_owned_app_server(&mut app_server);
        return run_native_codex(codex, args, &error);
    }

    let mut tui_args = args.to_vec();
    let result = (|| -> Result<std::process::ExitStatus> {
        let status = loop {
            let launch_generation = read_launcher_state(&launcher_state_file)
                .map(|state| state.generation)
                .unwrap_or_default();
            let mut command = codex_tui_command(codex, &app_server.remote, &tui_args, &cwd);
            #[cfg(windows)]
            if let Some(auth) = &app_server.windows_auth {
                let mut authenticated_args =
                    vec![format!("--remote-auth-token-env={TUI_PROXY_TOKEN_ENV}")];
                authenticated_args.extend(tui_args.iter().cloned());
                command = codex_tui_command(codex, &app_server.remote, &authenticated_args, &cwd);
                command.env(TUI_PROXY_TOKEN_ENV, &auth.proxy_token);
            }
            #[cfg(target_os = "linux")]
            let status = if managed.is_some() {
                let mut frontend = command.spawn().context("starting managed Codex frontend")?;
                managed::wait_frontend(
                    &mut frontend,
                    &mut bridge,
                    app_server
                        .child
                        .as_mut()
                        .context("managed server missing")?,
                )?
            } else {
                command
                    .status()
                    .with_context(|| format!("running `{codex} --remote {}`", app_server.remote))?
            };
            #[cfg(not(target_os = "linux"))]
            let status = command
                .status()
                .with_context(|| format!("running `{codex} --remote {}`", app_server.remote))?;
            #[cfg(target_os = "linux")]
            if let Some(context) = managed.as_ref() {
                context.detach()?;
                managed::wait_attachment(
                    context,
                    &mut bridge,
                    app_server
                        .child
                        .as_mut()
                        .context("managed server missing")?,
                )?;
                let state = read_launcher_state(&launcher_state_file)
                    .context("managed bridge state unavailable")?;
                tui_args = state
                    .managed_thread_id()
                    .map(|id| codex_managed_resume_args(args, id))
                    .unwrap_or_else(|| codex_fresh_args(args));
                continue;
            }

            let current = read_launcher_state(&launcher_state_file);
            let already_reconnected = current
                .as_ref()
                .is_some_and(|state| state.generation > launch_generation && state.connected);
            let recovered = if already_reconnected {
                current
            } else if status.success() {
                None
            } else {
                wait_for_app_server_recovery(&mut bridge, &launcher_state_file, launch_generation)?
            };

            let Some(thread_id) = recovered
                .as_ref()
                .and_then(LauncherState::recovery_thread_id)
            else {
                break status;
            };
            eprintln!(
                "Codex app-server restarted; reconnecting and resuming thread {thread_id} ..."
            );
            tui_args = codex_resume_args(args, thread_id);
        };

        Ok(status)
    })();

    let _ = bridge.kill();
    let _ = bridge.wait();
    let _ = fs::remove_file(&ready_file);
    let _ = fs::remove_file(&launcher_state_file);
    cleanup_proxy(&app_server);
    #[cfg(target_os = "linux")]
    drop(server_guard);
    stop_owned_app_server(&mut app_server);

    let status = result?;
    if !status.success() {
        anyhow::bail!("Codex exited with {status}");
    }
    Ok(())
}

fn cleanup_proxy(app_server: &LaunchedAppServer) {
    if let Some(path) = app_server.proxy_path.as_ref() {
        let _ = fs::remove_file(path);
    }
}

fn run_native_codex(codex: &str, args: &[String], bridge_error: &anyhow::Error) -> Result<()> {
    if launch_id_from_env().is_some() {
        anyhow::bail!("Codex launch requires the live-delivery bridge: {bridge_error:#}");
    }
    if cfg!(windows) || shared_connection_path().is_some() {
        anyhow::bail!(
            "shared Codex server unavailable: {bridge_error:#}; no isolated session was started"
        );
    }
    eprintln!(
        "warning: Codex live delivery is unavailable ({bridge_error:#}); starting native Codex"
    );
    let status = native_codex_command(codex, args)
        .status()
        .with_context(|| format!("running native `{codex}` after live-delivery fallback"))?;
    if !status.success() {
        anyhow::bail!("Codex exited with {status}");
    }
    Ok(())
}

fn native_codex_command(codex: &str, args: &[String]) -> Command {
    let mut command = codex_child(codex);
    command.args(args);
    command
}

fn codex_tui_command(codex: &str, remote: &str, args: &[String], cwd: &Path) -> Command {
    let mut command = codex_child(codex);
    command.args(["--remote", remote]);
    if !has_explicit_cwd(args) {
        // The managed app-server is shared across launchers and retains the
        // directory where it first started. Tell each attached TUI which
        // workspace this invocation came from so new threads do not inherit a
        // different launcher's stale cwd.
        command.arg("--cd").arg(cwd);
    }
    command.args(args);
    command
}

fn codex_resume_args(original: &[String], thread_id: &str) -> Vec<String> {
    let mut recovered = codex_fresh_args(original);
    recovered.push("resume".to_string());
    recovered.push(thread_id.to_string());
    recovered
}

#[cfg(any(target_os = "linux", test))]
fn codex_managed_resume_args(original: &[String], thread_id: &str) -> Vec<String> {
    let mut arguments = codex_fresh_args(original).into_iter();
    let mut resumed = Vec::new();
    while let Some(argument) = arguments.next() {
        if matches!(
            argument.as_str(),
            "-a" | "--ask-for-approval" | "-s" | "--sandbox" | "--add-dir"
        ) {
            arguments.next();
        } else if matches!(argument.as_str(), "-c" | "--config") {
            if let Some(value) = arguments.next()
                && !permission_config_override(&value)
            {
                resumed.extend([argument, value]);
            }
        } else if !matches!(
            argument.as_str(),
            "--yolo"
                | "--approve-for-me"
                | "--not-so-yolo"
                | "--dangerously-bypass-approvals-and-sandbox"
        ) && !argument.starts_with("--ask-for-approval=")
            && !argument.starts_with("--sandbox=")
            && !argument.starts_with("--add-dir=")
            && !argument
                .strip_prefix("--config=")
                .is_some_and(permission_config_override)
        {
            resumed.push(argument);
        }
    }
    resumed.extend(["resume".to_owned(), thread_id.to_owned()]);
    resumed
}

#[cfg(any(target_os = "linux", test))]
fn permission_config_override(value: &str) -> bool {
    let key = value.split('=').next().unwrap_or(value).trim();
    matches!(
        key.split('.')
            .next()
            .unwrap_or(key)
            .trim_matches(['\'', '"']),
        "approval_policy"
            | "approvals_reviewer"
            | "default_permissions"
            | "sandbox_mode"
            | "sandbox_workspace_write"
            | "permissions"
            | "network"
    )
}

fn codex_fresh_args(original: &[String]) -> Vec<String> {
    const VALUE_OPTIONS: &[&str] = &[
        "-c",
        "--config",
        "--enable",
        "--disable",
        "--remote-auth-token-env",
        "-m",
        "--model",
        "--local-provider",
        "-p",
        "--profile",
        "-s",
        "--sandbox",
        "-C",
        "--cd",
        "--add-dir",
        "-a",
        "--ask-for-approval",
    ];
    const FLAG_OPTIONS: &[&str] = &[
        "--oss",
        "--approve-for-me",
        "--not-so-yolo",
        "--dangerously-bypass-approvals-and-sandbox",
        "--dangerously-bypass-hook-trust",
        "--search",
        "--no-alt-screen",
        // Compatibility alias used by managed launchers even when omitted
        // from a Codex version's --help output.
        "--yolo",
    ];

    let mut recovered = Vec::new();
    let mut index = 0;
    while index < original.len() {
        let argument = &original[index];
        if argument == "--" {
            break;
        }
        if VALUE_OPTIONS.contains(&argument.as_str()) {
            if let Some(value) = original.get(index + 1) {
                recovered.push(argument.clone());
                recovered.push(value.clone());
                index += 2;
                continue;
            }
        } else if FLAG_OPTIONS.contains(&argument.as_str())
            || argument.starts_with("-C") && argument.len() > 2
            || VALUE_OPTIONS
                .iter()
                .filter(|option| option.starts_with("--"))
                .any(|option| argument.starts_with(&format!("{option}=")))
        {
            recovered.push(argument.clone());
        }
        index += 1;
    }
    recovered
}

fn explicit_resume_thread_id(args: &[String]) -> Option<String> {
    const VALUE_OPTIONS: &[&str] = &[
        "-c",
        "--config",
        "--enable",
        "--disable",
        "--remote-auth-token-env",
        "-m",
        "--model",
        "--local-provider",
        "-p",
        "--profile",
        "-s",
        "--sandbox",
        "-C",
        "--cd",
        "--add-dir",
        "-a",
        "--ask-for-approval",
        "-i",
        "--image",
    ];

    let mut arguments = args
        .iter()
        .skip_while(|argument| argument.as_str() != "resume");
    arguments.next()?;
    let mut skip_value = false;
    for argument in arguments {
        if skip_value {
            skip_value = false;
            continue;
        }
        if argument == "--last" {
            return None;
        }
        if VALUE_OPTIONS.contains(&argument.as_str()) {
            skip_value = true;
            continue;
        }
        if argument.starts_with('-') {
            continue;
        }
        return uuid::Uuid::parse_str(argument)
            .ok()
            .map(|_| argument.clone());
    }
    None
}

fn read_launcher_state(path: &Path) -> Option<LauncherState> {
    let encoded = fs::read(path).ok()?;
    serde_json::from_slice(&encoded).ok()
}

fn wait_for_app_server_recovery(
    bridge: &mut Child,
    state_file: &Path,
    launch_generation: u64,
) -> Result<Option<LauncherState>> {
    let deadline = Instant::now() + TUI_RECOVERY_TIMEOUT;
    let disconnect_detection_deadline = Instant::now() + Duration::from_secs(1);
    let mut saw_disconnect = false;
    loop {
        if let Some(status) = bridge
            .try_wait()
            .context("checking Codex live-delivery bridge during app-server recovery")?
        {
            anyhow::bail!("Codex live-delivery bridge exited during app-server recovery: {status}");
        }
        if let Some(state) = read_launcher_state(state_file) {
            saw_disconnect |= !state.connected;
            if state.generation > launch_generation
                && state.connected
                && state.recovery_thread_id().is_some()
            {
                return Ok(Some(state));
            }
        }
        if !saw_disconnect && Instant::now() >= disconnect_detection_deadline {
            // A non-transport TUI failure must retain its original behavior;
            // do not turn every command/config error into a 30-second pause.
            return Ok(None);
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
fn same_cwd(first: &Path, second: &Path) -> bool {
    #[cfg(windows)]
    {
        fn comparable(path: &Path) -> String {
            let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            let normalized = canonical.to_string_lossy().replace('\\', "/");
            if let Some(unc) = normalized.strip_prefix("//?/UNC/") {
                format!("//{unc}")
            } else {
                normalized
                    .strip_prefix("//?/")
                    .unwrap_or(&normalized)
                    .to_string()
            }
        }

        comparable(first).eq_ignore_ascii_case(&comparable(second))
    }
    #[cfg(not(windows))]
    {
        first == second
    }
}

fn has_explicit_cwd(args: &[String]) -> bool {
    explicit_codex_cwd(args).is_some()
}

fn codex_thread_cwd(args: &[String], launcher_cwd: &Path) -> PathBuf {
    let selected = explicit_codex_cwd(args).unwrap_or_else(|| launcher_cwd.to_path_buf());
    let absolute = if selected.is_absolute() {
        selected
    } else {
        launcher_cwd.join(selected)
    };
    absolute.canonicalize().unwrap_or(absolute)
}

fn explicit_codex_cwd(args: &[String]) -> Option<PathBuf> {
    let mut selected = None;
    let mut arguments = args.iter().take_while(|argument| argument.as_str() != "--");
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "-C" | "--cd" => {
                selected = arguments.next().map(PathBuf::from);
            }
            _ if argument.starts_with("--cd=") => {
                selected = Some(PathBuf::from(&argument[5..]));
            }
            _ if argument.starts_with("-C") && argument.len() > 2 => {
                selected = Some(PathBuf::from(&argument[2..]));
            }
            _ => {}
        }
    }
    selected
}

async fn spawn_tui_proxy(
    proxy: Option<AppServerEndpoint>,
    upstream: AppServerEndpoint,
    launcher: Option<SharedLauncherState>,
    proxy_token: Option<Arc<str>>,
) -> Result<tokio::task::JoinHandle<Result<()>>> {
    let Some(proxy) = proxy else {
        return Ok(tokio::spawn(std::future::pending::<Result<()>>()));
    };
    match (proxy, upstream) {
        #[cfg(unix)]
        (AppServerEndpoint::Unix(proxy), AppServerEndpoint::Unix(upstream)) => {
            let _ = fs::remove_file(&proxy);
            let listener = tokio::net::UnixListener::bind(&proxy)
                .with_context(|| format!("binding Codex TUI proxy {}", proxy.display()))?;
            fs::set_permissions(&proxy, fs::Permissions::from_mode(0o600))
                .with_context(|| format!("restricting Codex TUI proxy {}", proxy.display()))?;
            Ok(tokio::spawn(run_unix_tui_proxy(
                listener, upstream, launcher,
            )))
        }
        (AppServerEndpoint::WebSocket(proxy), AppServerEndpoint::WebSocket(upstream)) => {
            let address = loopback_address(&proxy)?;
            let listener = tokio::net::TcpListener::bind(address)
                .await
                .with_context(|| format!("binding Codex TUI proxy {proxy}"))?;
            Ok(tokio::spawn(run_tcp_tui_proxy(
                listener,
                upstream,
                launcher,
                proxy_token,
            )))
        }
        _ => anyhow::bail!("Codex TUI proxy and app-server transports must match"),
    }
}

#[cfg(unix)]
async fn run_unix_tui_proxy(
    listener: tokio::net::UnixListener,
    upstream: PathBuf,
    launcher: Option<SharedLauncherState>,
) -> Result<()> {
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .context("accepting Codex TUI proxy client")?;
        let upstream = upstream.clone();
        let launcher = launcher.clone();
        tokio::spawn(async move {
            let result = async {
                let downstream =
                    accept_async_with_config(stream, Some(app_server_websocket_config()))
                        .await
                        .context("accepting Codex TUI WebSocket")?;
                let stream = tokio::net::UnixStream::connect(&upstream)
                    .await
                    .with_context(|| format!("connecting TUI proxy to {}", upstream.display()))?;
                let request = "ws://localhost/"
                    .into_client_request()
                    .context("building TUI proxy upstream request")?;
                let (upstream, _) =
                    client_async_with_config(request, stream, Some(app_server_websocket_config()))
                        .await
                        .context("upgrading TUI proxy upstream WebSocket")?;
                relay_tui_websocket(downstream, upstream, launcher).await
            }
            .await;
            if let Err(error) = result {
                log::debug!("[codex-bridge] TUI proxy connection ended: {error:#}");
            }
        });
    }
}

async fn run_tcp_tui_proxy(
    listener: tokio::net::TcpListener,
    upstream: String,
    launcher: Option<SharedLauncherState>,
    proxy_token: Option<Arc<str>>,
) -> Result<()> {
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .context("accepting Codex TUI proxy client")?;
        let upstream = upstream.clone();
        let launcher = launcher.clone();
        let proxy_token = proxy_token.clone();
        tokio::spawn(async move {
            let result = async {
                use tokio_tungstenite::tungstenite::{
                    handshake::server::{ErrorResponse, Request, Response},
                    http::{StatusCode, header::AUTHORIZATION},
                };
                #[allow(clippy::result_large_err)] // Tungstenite requires this callback error type.
                let check = move |request: &Request, response: Response| {
                    let Some(expected) = proxy_token.as_deref() else {
                        return Ok(response);
                    };
                    let token = request
                        .headers()
                        .get(AUTHORIZATION)
                        .and_then(|header| header.to_str().ok())
                        .and_then(|value| value.strip_prefix("Bearer "));
                    if token.is_some_and(|token| valid_proxy_token(token, expected)) {
                        return Ok(response);
                    }
                    let mut error = ErrorResponse::new(None);
                    *error.status_mut() = StatusCode::UNAUTHORIZED;
                    Err(error)
                };
                let downstream = tokio_tungstenite::accept_hdr_async_with_config(
                    stream,
                    check,
                    Some(app_server_websocket_config()),
                )
                .await
                .context("accepting Codex TUI WebSocket")?;
                let (upstream, _) = connect_async_with_config(
                    app_server_request(&upstream)?,
                    Some(app_server_websocket_config()),
                    false,
                )
                .await
                .with_context(|| format!("connecting TUI proxy to {upstream}"))?;
                relay_tui_websocket(downstream, upstream, launcher).await
            }
            .await;
            if let Err(error) = result {
                log::debug!("[codex-bridge] TUI proxy connection ended: {error:#}");
            }
        });
    }
}

fn valid_proxy_token(supplied: &str, expected: &str) -> bool {
    supplied.len() == expected.len()
        && supplied
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

#[derive(Debug)]
enum SelectionKind {
    Start,
    Resume(String),
    Fork(String),
}

struct PendingSelection {
    request_id: Value,
    sequence: u64,
    kind: SelectionKind,
    ephemeral: bool,
}

impl SelectionKind {
    fn from_request(value: &Value) -> Option<Self> {
        let target = || {
            value
                .pointer("/params/threadId")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .map(str::to_owned)
        };
        match value.get("method")?.as_str()? {
            "thread/start" => Some(Self::Start),
            "thread/resume" => target().map(Self::Resume),
            "thread/fork" => target().map(Self::Fork),
            _ => None,
        }
    }

    fn accepts(&self, thread_id: &str) -> bool {
        match self {
            Self::Start => true,
            Self::Resume(expected) => expected == thread_id,
            Self::Fork(source) => source != thread_id,
        }
    }
}

async fn relay_tui_websocket<Downstream, Upstream>(
    mut downstream: WebSocketStream<Downstream>,
    mut upstream: WebSocketStream<Upstream>,
    launcher: Option<SharedLauncherState>,
) -> Result<()>
where
    Downstream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    Upstream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let keepers = if let Some(launcher) = &launcher {
        launcher.lock().await.keepers.clone()
    } else {
        None
    };
    let mut pending_selections: Vec<PendingSelection> = Vec::new();
    let mut pending_turns = Vec::new();
    loop {
        tokio::select! {
            message = downstream.next() => {
                let message = message.context("Codex TUI closed proxy connection")??;
                if let WebSocketMessage::Text(text) = &message
                    && let Ok(value) = serde_json::from_str::<Value>(text.as_ref())
                    && let Some(id) = value.get("id")
                {
                    let method = value.get("method").and_then(Value::as_str);
                    if method == Some("thread/resume") && let Some(keepers) = &keepers { keepers.check().await?; }
                    if method == Some("turn/start") && keepers.is_some()
                        && let Some(thread_id) = value.pointer("/params/threadId").and_then(Value::as_str)
                    {
                        pending_turns.push((id.clone(), thread_id.to_owned()));
                    }
                    if let Some(launcher) = launcher.as_ref()
                        && let Some(kind) = SelectionKind::from_request(&value)
                    {
                        let ephemeral = match value.pointer("/params/ephemeral") {
                            None | Some(Value::Null) => false,
                            Some(Value::Bool(ephemeral)) => *ephemeral,
                            _ => { upstream.send(message).await?; continue; }
                        };
                        let sequence = launcher.lock().await.selection_requested()?;
                        pending_selections.push(PendingSelection { request_id: id.clone(), sequence, kind, ephemeral });
                    }
                }
                let closed = matches!(message, WebSocketMessage::Close(_));
                upstream.send(message).await.context("forwarding TUI request to app-server")?;
                if closed { return Ok(()); }
            }
            message = upstream.next() => {
                let message = message.context("Codex app-server closed TUI proxy connection")??;
                if let WebSocketMessage::Text(text) = &message
                    && let Ok(value) = serde_json::from_str::<Value>(text.as_ref())
                {
                    if value.get("method").and_then(Value::as_str) == Some("thread/started")
                        && value.pointer("/params/thread/ephemeral").and_then(Value::as_bool) == Some(true)
                        && let Some(thread_id) = value.pointer("/params/thread/id").and_then(Value::as_str).filter(|id| !id.trim().is_empty())
                        && let Some(launcher) = &launcher
                    {
                        launcher.lock().await.resolve_lifetime(thread_id, true).await?;
                    }
                    if let Some(id) = value.get("id") {
                        if let Some(position) = pending_turns.iter().position(|(pending, _)| pending == id) {
                            let (_, thread_id) = pending_turns.swap_remove(position);
                            if value.get("error").is_none() && value.get("result").is_some()
                                && let Some(launcher) = &launcher
                            {
                                launcher.lock().await.retain_when_confirmed(&thread_id).await?;
                            }
                        }
                        if let Some(position) = pending_selections.iter().position(|pending| &pending.request_id == id) {
                            let pending = pending_selections.swap_remove(position);
                            if value.get("error").is_none()
                                && let Some(thread_id) = value.pointer("/result/thread/id").and_then(Value::as_str).filter(|id| !id.trim().is_empty())
                                && pending.kind.accepts(thread_id)
                                && let Some(launcher) = launcher.as_ref()
                            {
                                let ephemeral = match value.pointer("/result/thread/ephemeral") {
                                    Some(Value::Bool(ephemeral)) => pending.ephemeral || *ephemeral,
                                    None => pending.ephemeral,
                                    _ => { downstream.send(message).await?; continue; }
                                };
                                let mut writer = launcher.lock().await;
                                writer.resolve_lifetime(thread_id, ephemeral).await?;
                                if pending.sequence > writer.confirmed_sequence
                                    && writer.thread_retention.get(thread_id) == Some(&ThreadRetention::Persistent)
                                {
                                    if matches!(pending.kind, SelectionKind::Resume(_)) {
                                        writer.retain_when_confirmed(thread_id).await?;
                                    } else if let Some(keepers) = &keepers {
                                        keepers.pending(thread_id).await;
                                    }
                                    writer.confirmed_selection(thread_id, pending.sequence)?;
                                }
                            }
                        }
                    }
                }
                let closed = matches!(message, WebSocketMessage::Close(_));
                downstream.send(message).await.context("forwarding app-server event to TUI")?;
                if closed { return Ok(()); }
            }
        }
    }
}

fn wait_for_bridge_ready(bridge: &mut Child, ready_file: &Path) -> Result<()> {
    let deadline = Instant::now() + BRIDGE_START_TIMEOUT;
    loop {
        if let Some(status) = bridge
            .try_wait()
            .context("checking Codex live-delivery bridge")?
        {
            anyhow::bail!("Codex live-delivery bridge exited before it was ready: {status}");
        }
        if ready_file.is_file() {
            fs::remove_file(ready_file).with_context(|| {
                format!("removing bridge readiness file {}", ready_file.display())
            })?;
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "timed out waiting for Codex live-delivery bridge to subscribe to the app-server"
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn stop_owned_app_server(app_server: &mut LaunchedAppServer) {
    if let Some(child) = app_server.child.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(unix)]
fn launch_app_server(codex: &str) -> Result<LaunchedAppServer> {
    if managed_daemon_is_behind(codex) {
        eprintln!(
            "Codex app-server is behind the installed CLI; starting this session on an isolated current-generation app-server"
        );
        return launch_isolated_app_server(codex, false);
    }

    let daemon_status = codex_child(codex)
        .args(["app-server", "daemon", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .with_context(|| format!("starting managed Codex app-server via `{codex}`"))?;
    if !daemon_status.success() {
        anyhow::bail!(
            "`{codex} app-server daemon start` exited with {daemon_status}; \
             Codex live delivery was not started"
        );
    }
    let proxy_path =
        std::env::temp_dir().join(format!("marshal-codex-tui-{}.sock", uuid::Uuid::new_v4()));
    Ok(LaunchedAppServer {
        remote: format!("unix://{}", proxy_path.display()),
        bridge_args: vec![
            "--proxy-socket".to_string(),
            proxy_path.to_string_lossy().into_owned(),
        ],
        child: None,
        proxy_path: Some(proxy_path),
    })
}

#[cfg(windows)]
fn launch_app_server(codex: &str) -> Result<LaunchedAppServer> {
    if let Some(connection) = shared_connection()? {
        return shared_app_server(&connection.endpoint);
    }
    let (connection, path) = windows_server::connect_or_start(codex)?;
    let mut app_server = shared_app_server(&connection.endpoint)?;
    app_server.windows_auth = Some(WindowsOwnedServerAuth {
        connection_file: path,
        proxy_token: uuid::Uuid::new_v4().simple().to_string(),
    });
    Ok(app_server)
}

#[cfg(any(windows, test))]
fn shared_app_server(endpoint: &str) -> Result<LaunchedAppServer> {
    loopback_address(endpoint)?;
    let proxy = ephemeral_loopback_endpoint()?;
    Ok(LaunchedAppServer {
        remote: proxy.clone(),
        bridge_args: vec![
            "--endpoint".into(),
            endpoint.into(),
            "--proxy-endpoint".into(),
            proxy,
        ],
        child: None,
        proxy_path: None,
        #[cfg(windows)]
        windows_auth: None,
    })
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

#[cfg(any(windows, test))]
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
            "shared Codex server changed; relaunch the terminal client"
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

#[cfg(any(unix, test))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManagedDaemonVersion {
    status: String,
    cli_version: String,
    app_server_version: Option<String>,
}

#[cfg(unix)]
fn managed_daemon_is_behind(codex: &str) -> bool {
    let Ok(output) = Command::new(codex)
        .args(["app-server", "daemon", "version"])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    output.status.success() && managed_daemon_version_is_behind(&output.stdout)
}

#[cfg(any(unix, test))]
fn managed_daemon_version_is_behind(encoded: &[u8]) -> bool {
    serde_json::from_slice::<ManagedDaemonVersion>(encoded).is_ok_and(|version| {
        version.status == "running"
            && version.app_server_version.as_deref() != Some(version.cli_version.as_str())
    })
}

fn launch_isolated_app_server(codex: &str, owned_group: bool) -> Result<LaunchedAppServer> {
    #[cfg(not(target_os = "linux"))]
    let _ = owned_group;
    let endpoint = ephemeral_loopback_endpoint()?;
    let mut command = codex_child(codex);
    #[cfg(target_os = "linux")]
    if owned_group {
        managed::process_group(&mut command);
    }
    let mut child = command
        .args(["app-server", "--listen", &endpoint])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("starting local Codex app-server via `{codex}`"))?;
    if let Err(error) = wait_for_app_server(&mut child, &endpoint) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }

    let proxy_endpoint = ephemeral_loopback_endpoint()?;
    Ok(LaunchedAppServer {
        remote: proxy_endpoint.clone(),
        bridge_args: vec![
            "--endpoint".to_string(),
            endpoint,
            "--proxy-endpoint".to_string(),
            proxy_endpoint,
        ],
        child: Some(child),
        proxy_path: None,
        #[cfg(windows)]
        windows_auth: None,
    })
}

fn ephemeral_loopback_endpoint() -> Result<String> {
    let listener =
        TcpListener::bind(("127.0.0.1", 0)).context("reserving a local app-server port")?;
    let port = listener
        .local_addr()
        .context("reading reserved app-server port")?
        .port();
    drop(listener);
    Ok(format!("ws://127.0.0.1:{port}"))
}

fn wait_for_app_server(child: &mut Child, endpoint: &str) -> Result<()> {
    let address = loopback_address(endpoint)?;
    let deadline = Instant::now() + APP_SERVER_START_TIMEOUT;
    loop {
        if TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok() {
            return Ok(());
        }
        if let Some(status) = child
            .try_wait()
            .context("checking local Codex app-server")?
        {
            anyhow::bail!("local Codex app-server exited before it was ready: {status}");
        }
        if Instant::now() >= deadline {
            anyhow::bail!("timed out waiting for the local Codex app-server at {endpoint}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Run the long-lived bridge. Normally called by [`run_codex`].
pub async fn run(args: &[String]) -> Result<()> {
    let args = parse_args(args)?;
    crate::init_logging();
    #[cfg(target_os = "linux")]
    let _owned_groups = if args.keep_threads {
        anyhow::ensure!(
            args.launcher_stdin
                && args.launcher_state_file.is_some()
                && args.tui_proxy.is_some()
                && args.wake_thread.is_none(),
            "managed bridge requires launcher liveness, state and proxy"
        );
        managed::guard_runtime(&args.owned_groups)?
    } else {
        anyhow::ensure!(
            args.owned_groups.is_empty(),
            "owned process groups require managed keeper mode"
        );
        Vec::new()
    };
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
    let launcher = args
        .launcher_state_file
        .clone()
        .zip(args.launcher_cwd.clone())
        .map(|(path, cwd)| {
            Arc::new(tokio::sync::Mutex::new(LauncherStateWriter::new(
                path,
                cwd,
                args.launcher_thread_id.clone(),
                launch_id_from_env(),
            )))
        });
    let keepers = args
        .keep_threads
        .then(|| Arc::new(ThreadKeepers::new(args.app_server.clone())));
    if let (Some(launcher), Some(keepers)) = (&launcher, &keepers) {
        launcher.lock().await.keepers = Some(keepers.clone());
    }
    let mut proxy_task = spawn_tui_proxy(
        args.tui_proxy.clone(),
        args.app_server.clone(),
        launcher.clone(),
        std::env::var(TUI_PROXY_TOKEN_ENV).ok().map(Arc::from),
    )
    .await?;
    let (titles, observed_title) = tokio::sync::watch::channel(None);
    let mut registration_task = tokio::spawn(watch_app_server_registrations(
        args.app_server.clone(),
        hook_base.clone(),
        args.ready_file.clone(),
        launcher.clone(),
        titles,
    ));
    let _presence_task = launcher.clone().map(|launcher| {
        presence::ObserverTask(tokio::spawn(presence::run(
            args.app_server.clone(),
            args.daemon.clone(),
            launcher,
            None,
        )))
    });
    let client = Arc::new(MykoClient::new());
    let sessions = client.watch_query::<GetAllSessions>(GetAllSessions {});
    let messages = client.watch_query::<GetAllMessages>(GetAllMessages {});
    let reads = client.watch_query::<GetAllMessageReads>(GetAllMessageReads {});
    client.set_address(Some(args.daemon.clone()));

    log::info!(
        "[codex-bridge] watching host={local_host} daemon={} app_server={}",
        args.daemon,
        args.app_server
    );

    let mut wake_leadership = WakeLeadership::new(&args.app_server, &args.daemon);
    let mut cooldowns: HashMap<SessionId, Instant> = HashMap::new();
    let mut title_retry_at = Instant::now();
    let mut in_flight = HashSet::new();
    let mut deliveries = tokio::task::JoinSet::<(SessionId, Result<()>)>::new();
    let mut interval = tokio::time::interval(args.poll);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let launcher_exit = wait_for_launcher_exit(args.launcher_stdin);
    tokio::pin!(launcher_exit);

    loop {
        tokio::select! {
            _ = interval.tick() => {}
            Some(delivery) = deliveries.join_next(), if !deliveries.is_empty() => {
                let (session_id, result) = delivery.context("Codex delivery worker stopped")?;
                in_flight.remove(&session_id);
                if let Err(error) = result {
                    log::debug!("[codex-bridge] thread={} mail remains unread: {error:#}", session_id.0);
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
            result = &mut proxy_task => {
                return result
                    .context("Codex TUI proxy stopped")?;
            }
            _ = &mut launcher_exit => break,
        }

        if let Some(keepers) = &keepers {
            keepers.check().await?;
        }
        let session_snapshot = sessions.get();
        let now = Instant::now();
        if let Some(observed) = observed_title.borrow().as_ref()
            && observed.active
            && now >= title_retry_at
            && matches!(
                client.connection_status_sync(),
                ConnectionStatus::Connected(_)
            )
            && session_snapshot.iter().any(|session| {
                session.id == observed.id
                    && session.session_name.as_deref() != observed.title.as_deref()
            })
        {
            let response =
                client.send_command::<SetSessionSessionName, ()>(&SetSessionSessionName {
                    id: observed.id.clone(),
                    session_name: observed.title.clone(),
                });
            title_retry_at = now + REGISTRATION_RETRY;
            if let Some(Err(error)) = response.get() {
                log::debug!(
                    "[codex-bridge] could not project thread title for {}: {error}",
                    observed.id.0
                );
            }
        }
        match wake_leadership.ready(now) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                log::debug!("[codex-bridge] wake leadership unavailable: {error:#}");
                continue;
            }
        }

        let message_snapshot = messages.get();
        let read_snapshot = reads.get();
        let candidates = unread_local_codex_sessions(
            &session_snapshot,
            &message_snapshot,
            &read_snapshot,
            &local_host,
        );
        retain_active_cooldowns(&mut cooldowns, now);

        for session_id in candidates {
            if in_flight.contains(&session_id)
                || cooldowns.get(&session_id).is_some_and(|until| *until > now)
            {
                continue;
            }

            match start_thread(&args.app_server, &session_id, Some(&hook_base)).await {
                Ok(Some(Wake {
                    turn_id,
                    completion,
                    message_ids,
                    ephemeral,
                })) => {
                    if let Some(launcher) = &launcher {
                        let mut writer = launcher.lock().await;
                        if ephemeral == Some(true) {
                            writer.resolve_lifetime(session_id.0.as_ref(), true).await?;
                        }
                        writer.retain_when_confirmed(session_id.0.as_ref()).await?;
                    }
                    log::info!("[codex-bridge] woke thread={} turn={turn_id}", session_id.0);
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
                    log::debug!(
                        "[codex-bridge] thread={} not woken: {error:#}",
                        session_id.0
                    );
                    cooldowns.insert(session_id, now + RETRY_COOLDOWN);
                }
            }
        }
    }

    registration_task.abort();
    // Keep the client and watched cells live until the loop exits.
    drop((reads, messages, sessions, client));
    Ok(())
}

pub async fn observe_presence(args: &[String]) -> Result<()> {
    adoption::run(args).await
}

#[cfg(unix)]
async fn wait_for_launcher_exit(launcher_stdin: bool) {
    if !launcher_stdin {
        std::future::pending::<()>().await;
        return;
    }
    let stream = unsafe { UnixStream::from_raw_fd(libc::STDIN_FILENO) };
    if stream.set_nonblocking(true).is_err() {
        return;
    }
    let Ok(stream) = tokio::net::UnixStream::from_std(stream) else {
        return;
    };
    loop {
        if stream.readable().await.is_err() {
            return;
        }
        let mut byte = [0_u8; 1];
        match stream.try_read(&mut byte) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(_) => return,
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_launcher_exit(_launcher_stdin: bool) {
    std::future::pending::<()>().await;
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
    let mut ready_file = None;
    let mut launcher_state_file = None;
    let mut launcher_cwd = None;
    let mut launcher_thread_id = None;
    let mut proxy_socket = None;
    let mut proxy_endpoint = None;
    #[cfg(unix)]
    let mut launcher_stdin = false;
    #[cfg(not(unix))]
    let launcher_stdin = false;
    let mut keep_threads = false;
    #[cfg(target_os = "linux")]
    let mut owned_groups = Vec::new();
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
            "--wake-thread" => {
                wake_thread = Some(SessionId(Arc::from(
                    required_value(&mut it, "--wake-thread")?.as_str(),
                )));
            }
            "--ready-file" => {
                ready_file = Some(PathBuf::from(required_value(&mut it, "--ready-file")?));
            }
            "--launcher-state-file" => {
                launcher_state_file = Some(PathBuf::from(required_value(
                    &mut it,
                    "--launcher-state-file",
                )?));
            }
            "--launcher-cwd" => {
                launcher_cwd = Some(PathBuf::from(required_value(&mut it, "--launcher-cwd")?));
            }
            "--launcher-thread-id" => {
                launcher_thread_id = Some(required_value(&mut it, "--launcher-thread-id")?);
            }
            "--proxy-socket" => {
                proxy_socket = Some(PathBuf::from(required_value(&mut it, "--proxy-socket")?));
            }
            "--proxy-endpoint" => {
                proxy_endpoint = Some(required_value(&mut it, "--proxy-endpoint")?);
            }
            "--keep-threads" => keep_threads = true,
            #[cfg(target_os = "linux")]
            "--owned-group" => owned_groups.push(managed::GroupIdentity::parse(&required_value(
                &mut it,
                "--owned-group",
            )?)?),
            #[cfg(unix)]
            "--launcher-stdin" => launcher_stdin = true,
            "-h" | "--help" => {
                println!(
                    "usage: marshal-shim codex-bridge [--daemon WS_URL] \
                     [--socket PATH | --endpoint LOOPBACK_WS_URL] \
                     [--poll-ms N] [--wake-thread THREAD_ID] [--ready-file PATH]\n\
                     \n\
                     --wake-thread is a one-shot app-server connectivity diagnostic.\n\
                     --ready-file is an internal codex-run startup handshake."
                );
                std::process::exit(0);
            }
            other => anyhow::bail!("codex-bridge: unknown argument `{other}`"),
        }
    }

    let daemon = daemon
        .or_else(crate::read_address_from_config_file)
        .or_else(|| std::env::var(crate::ADDRESS_ENV).ok())
        .or_else(|| std::env::var(crate::ADDRESS_ENV_LEGACY).ok())
        .unwrap_or_else(|| crate::DEFAULT_DAEMON_ADDRESS.to_string());
    if socket.is_some() && endpoint.is_some() {
        anyhow::bail!("codex-bridge: --socket and --endpoint are mutually exclusive");
    }
    let endpoint = endpoint.or_else(|| {
        socket
            .is_none()
            .then(|| std::env::var("MARSHAL_CODEX_APP_SERVER_ENDPOINT").ok())
            .flatten()
    });
    let app_server = if let Some(url) = endpoint {
        loopback_address(&url)?;
        AppServerEndpoint::WebSocket(url)
    } else {
        let socket = socket
            .or_else(|| std::env::var_os("MARSHAL_CODEX_APP_SERVER_SOCKET").map(PathBuf::from))
            .unwrap_or_else(default_socket);
        AppServerEndpoint::Unix(socket)
    };
    if proxy_socket.is_some() && proxy_endpoint.is_some() {
        anyhow::bail!("codex-bridge: --proxy-socket and --proxy-endpoint are mutually exclusive");
    }
    let tui_proxy = if let Some(url) = proxy_endpoint {
        loopback_address(&url)?;
        Some(AppServerEndpoint::WebSocket(url))
    } else {
        proxy_socket.map(AppServerEndpoint::Unix)
    };
    if launcher_state_file.is_some() != launcher_cwd.is_some() {
        anyhow::bail!(
            "codex-bridge: --launcher-state-file and --launcher-cwd must be provided together"
        );
    }
    if launcher_thread_id.is_some() && launcher_state_file.is_none() {
        anyhow::bail!("codex-bridge: --launcher-thread-id requires --launcher-state-file");
    }

    Ok(BridgeArgs {
        daemon,
        app_server,
        poll: poll_ms.map(Duration::from_millis).unwrap_or(DEFAULT_POLL),
        wake_thread,
        ready_file,
        launcher_state_file,
        launcher_cwd,
        launcher_thread_id,
        tui_proxy,
        launcher_stdin,
        keep_threads,
        #[cfg(target_os = "linux")]
        owned_groups,
    })
}

fn required_value<'a>(it: &mut impl Iterator<Item = &'a String>, option: &str) -> Result<String> {
    it.next()
        .cloned()
        .with_context(|| format!("{option} requires a value"))
}

pub(crate) fn reload_mcp_for_home(home: &Path) -> Result<bool> {
    #[cfg(unix)]
    let socket = app_server_control_socket(home);
    #[cfg(windows)]
    let request = windows_server::owned_reload_request(home)?;
    #[cfg(unix)]
    if !socket.try_exists()? {
        return Ok(false);
    }
    #[cfg(windows)]
    let Some(request) = request else {
        return Ok(false);
    };

    let expected_home = home.canonicalize()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        tokio::time::timeout(RPC_TIMEOUT, async {
            #[cfg(unix)]
            let mut websocket = connect_unix_app_server(&socket).await?;
            #[cfg(windows)]
            let (mut websocket, _) =
                connect_async_with_config(request, Some(app_server_websocket_config()), false)
                    .await?;
            let initialized = initialize_app_server(&mut websocket).await?;
            let server_home = initialized["codexHome"]
                .as_str()
                .context("Codex app-server did not identify its home")?;
            anyhow::ensure!(
                Path::new(server_home).canonicalize()? == expected_home,
                "Codex app-server belongs to a different Codex home"
            );
            write_rpc(
                &mut websocket,
                &json!({
                    "id": 2, "method": "config/mcpServer/reload",
                }),
            )
            .await?;
            read_response(&mut websocket, 2).await?;
            Ok(true)
        })
        .await
        .context("timed out refreshing Codex MCP configuration")?
    })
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
    forked_from_id: Option<String>,
    cwd: String,
    name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ThreadNameDecoration {
    session_id: SessionId,
    forked_from_id: Option<String>,
    nickname: String,
    current_name: Option<String>,
    name_hydrated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ThreadNameUpdate {
    thread_id: String,
    name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ObservedTitle {
    id: SessionId,
    title: Option<Arc<str>>,
    active: bool,
}

fn invalidate_title_observation(titles: &TitleObservations) {
    titles.send_if_modified(|observed| {
        if let Some(observed) = observed.as_mut()
            && observed.active
        {
            observed.active = false;
            return true;
        }
        false
    });
}

type TitleObservations = tokio::sync::watch::Sender<Option<ObservedTitle>>;

/// Maintain a subscribed app-server connection for lifecycle discovery.
///
/// `codex-run` waits for this connection's readiness marker before it launches
/// the TUI, so the TUI's initial `thread/started` notification cannot fall into
/// a startup race. Failed daemon registrations remain pending and are retried;
/// a successful registration is left to the normal hooks for liveness refresh
/// and teardown.
async fn watch_app_server_registrations(
    app_server: AppServerEndpoint,
    hook_base: String,
    mut ready_file: Option<PathBuf>,
    launcher: Option<SharedLauncherState>,
    titles: TitleObservations,
) -> Result<()> {
    let mut pending = HashMap::new();
    let mut decorations = HashMap::new();
    loop {
        let result = match &app_server {
            AppServerEndpoint::WebSocket(endpoint) => {
                let connection = tokio::time::timeout(
                    RPC_TIMEOUT,
                    connect_async_with_config(
                        app_server_request(endpoint)?,
                        Some(app_server_websocket_config()),
                        false,
                    ),
                )
                .await;
                match connection {
                    Ok(Ok((mut websocket, _))) => {
                        monitor_registration_connection(
                            &mut websocket,
                            &hook_base,
                            &mut ready_file,
                            &mut pending,
                            &mut decorations,
                            &launcher,
                            &titles,
                        )
                        .await
                    }
                    Ok(Err(error)) => {
                        Err(error).with_context(|| format!("connecting to {endpoint}"))
                    }
                    Err(_) => anyhow::bail!("timed out connecting to Codex app-server"),
                }
            }
            AppServerEndpoint::Unix(socket) => {
                monitor_registrations_over_unix(
                    socket,
                    &hook_base,
                    &mut ready_file,
                    &mut pending,
                    &mut decorations,
                    &launcher,
                    &titles,
                )
                .await
            }
        };
        invalidate_title_observation(&titles);
        if let Err(error) = result {
            log::debug!("[codex-bridge] app-server lifecycle connection unavailable: {error:#}");
        }
        if let Some(launcher) = launcher.as_ref()
            && let Err(error) = launcher.lock().await.disconnected()
        {
            log::debug!("[codex-bridge] could not record app-server disconnect: {error:#}");
        }
        tokio::time::sleep(RETRY_COOLDOWN).await;
    }
}

#[cfg(unix)]
async fn monitor_registrations_over_unix(
    socket: &Path,
    hook_base: &str,
    ready_file: &mut Option<PathBuf>,
    pending: &mut HashMap<String, ThreadRegistration>,
    decorations: &mut HashMap<String, ThreadNameDecoration>,
    launcher: &Option<SharedLauncherState>,
    titles: &TitleObservations,
) -> Result<()> {
    let mut websocket = connect_unix_app_server(socket).await?;
    monitor_registration_connection(
        &mut websocket,
        hook_base,
        ready_file,
        pending,
        decorations,
        launcher,
        titles,
    )
    .await
}

#[cfg(not(unix))]
async fn monitor_registrations_over_unix(
    _socket: &Path,
    _hook_base: &str,
    _ready_file: &mut Option<PathBuf>,
    _pending: &mut HashMap<String, ThreadRegistration>,
    _decorations: &mut HashMap<String, ThreadNameDecoration>,
    _launcher: &Option<SharedLauncherState>,
    _titles: &TitleObservations,
) -> Result<()> {
    anyhow::bail!("Unix-domain-socket app-server endpoints are unavailable on this platform")
}

async fn monitor_registration_connection<S>(
    websocket: &mut WebSocketStream<S>,
    hook_base: &str,
    ready_file: &mut Option<PathBuf>,
    pending: &mut HashMap<String, ThreadRegistration>,
    decorations: &mut HashMap<String, ThreadNameDecoration>,
    launcher: &Option<SharedLauncherState>,
    titles: &TitleObservations,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    initialize_app_server(websocket).await?;
    let mut request_id = 100_i64;
    if let Some(launcher) = launcher.as_ref() {
        let mut launcher = launcher.lock().await;
        launcher.connected()?;
        if let Some(thread_id) = launcher.state.thread_id.as_deref() {
            decorations.remove(thread_id);
        }
    }
    if let Some(path) = ready_file.as_ref() {
        // codex-run deliberately starts its TUI only after this marker, so the
        // initial thread/started event cannot race us and no snapshot is needed.
        // Do not make launcher readiness depend on optional thread/list support.
        fs::write(path, b"ready")
            .with_context(|| format!("writing bridge readiness file {}", path.display()))?;
        ready_file.take();
    } else {
        if let Err(error) =
            snapshot_loaded_threads(websocket, pending, decorations, &mut request_id).await
        {
            // Thread discovery is an optimization over the authoritative lifecycle
            // notifications. Keep the subscription alive against older app-server
            // versions that do not implement thread/list or thread/read.
            log::warn!("[codex-bridge] could not snapshot loaded threads: {error:#}");
        }
        let session_ids: Vec<String> = pending.keys().cloned().collect();
        for session_id in session_ids {
            try_pending_registration(hook_base, pending, decorations, &session_id, launcher).await;
        }
    }

    let mut retry = tokio::time::interval(REGISTRATION_RETRY);
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the interval's immediate first tick; new notifications attempt
    // registration synchronously below.
    retry.tick().await;

    loop {
        tokio::select! {
            frame = websocket.next() => {
                let frame = frame
                    .context("Codex app-server closed the lifecycle connection")?
                    .context("reading Codex app-server lifecycle notification")?;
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
                        anyhow::bail!("Codex app-server closed the lifecycle connection")
                    }
                    _ => continue,
                };
                let message: Value = serde_json::from_str(text.as_ref())
                    .context("decoding app-server lifecycle notification")?;
                if let Some(registration) = thread_registration(&message) {
                    let session_id = registration.thread_id.clone();
                    pending.insert(session_id.clone(), registration);
                    try_pending_registration(
                        hook_base,
                        pending,
                        decorations,
                        &session_id,
                        launcher,
                    )
                    .await;
                } else if let Some(thread_id) = closed_thread_id(&message) {
                    pending.retain(|_, registration| registration.thread_id != thread_id);
                    decorations.remove(thread_id);
                } else if let Some(update) = thread_name_update(&message) {
                    apply_thread_name_update(pending, decorations, &update);
                } else {
                    continue;
                }
            }
            _ = retry.tick() => {
                let selected = if let Some(launcher) = launcher.as_ref() {
                    launcher.lock().await.state.recovery_thread_id().map(str::to_owned)
                } else {
                    None
                };
                if let Some(thread_id) = selected.as_deref()
                    && !decorations.contains_key(thread_id)
                    && !pending.values().any(|registration| registration.thread_id == thread_id)
                {
                    match read_thread_registration(websocket, thread_id, &mut request_id).await {
                        Ok((registration, notifications)) => {
                            if let Some(registration) = registration {
                                pending.insert(registration.thread_id.clone(), registration);
                            }
                            apply_lifecycle_notifications(pending, decorations, notifications);
                        }
                        Err(error) => log::debug!(
                            "[codex-bridge] could not discover selected thread={thread_id}: {error:#}"
                        ),
                    }
                }
                let session_ids: Vec<String> = pending.keys().cloned().collect();
                for session_id in session_ids {
                    try_pending_registration(
                        hook_base,
                        pending,
                        decorations,
                        &session_id,
                        launcher,
                    )
                    .await;
                }
            }
        }
        let selected = if let Some(launcher) = launcher {
            launcher
                .lock()
                .await
                .state
                .recovery_thread_id()
                .map(str::to_owned)
        } else {
            None
        };
        if let Some(thread_id) = selected
            && decorations.contains_key(&thread_id)
        {
            project_selected_thread_name(
                websocket,
                pending,
                decorations,
                &thread_id,
                &mut request_id,
                titles,
            )
            .await;
        } else {
            invalidate_title_observation(titles);
        }
    }
}

/// Discover threads that were already started before this lifecycle subscriber
/// connected. Omnigent starts the app-server and TUI independently, so relying
/// only on `thread/started` leaves a real startup race. Runtime status keeps us
/// from registering historical, unloaded threads from a shared CODEX_HOME.
async fn snapshot_loaded_threads<S>(
    websocket: &mut WebSocketStream<S>,
    pending: &mut HashMap<String, ThreadRegistration>,
    decorations: &mut HashMap<String, ThreadNameDecoration>,
    request_id: &mut i64,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut cursor: Option<String> = None;

    loop {
        let id = *request_id;
        *request_id += 1;
        write_rpc(
            websocket,
            &json!({
                "id": id,
                "method": "thread/list",
                "params": {
                    "cursor": cursor,
                    "limit": 100,
                    "sortKey": "updated_at",
                },
            }),
        )
        .await?;
        let (page, notifications) = read_response_collecting(websocket, id).await?;
        apply_lifecycle_notifications(pending, decorations, notifications);

        let loaded_ids: Vec<String> = page
            .get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|thread| {
                thread.pointer("/status/type").and_then(Value::as_str) != Some("notLoaded")
            })
            .filter_map(|thread| thread.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();

        for thread_id in loaded_ids {
            let id = *request_id;
            *request_id += 1;
            write_rpc(
                websocket,
                &json!({
                    "id": id,
                    "method": "thread/read",
                    "params": { "threadId": thread_id, "includeTurns": false },
                }),
            )
            .await?;
            let (result, notifications) = read_response_collecting(websocket, id).await?;
            if let Some(registration) = result.get("thread").and_then(thread_value_registration)
                && registration.thread_id == thread_id
            {
                pending.insert(registration.thread_id.clone(), registration);
            }
            apply_lifecycle_notifications(pending, decorations, notifications);
        }

        cursor = page
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(str::to_string);
        if cursor.is_none() {
            return Ok(());
        }
    }
}

fn apply_lifecycle_notifications(
    pending: &mut HashMap<String, ThreadRegistration>,
    decorations: &mut HashMap<String, ThreadNameDecoration>,
    notifications: Vec<Value>,
) {
    for message in notifications {
        if let Some(registration) = thread_registration(&message) {
            pending.insert(registration.thread_id.clone(), registration);
        } else if let Some(thread_id) = closed_thread_id(&message) {
            pending.retain(|_, registration| registration.thread_id != thread_id);
            decorations.remove(thread_id);
        } else if let Some(update) = thread_name_update(&message) {
            apply_thread_name_update(pending, decorations, &update);
        }
    }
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
        forked_from_id: thread
            .get("forkedFromId")
            .and_then(Value::as_str)
            .map(str::to_owned),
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

fn thread_name_update(message: &Value) -> Option<ThreadNameUpdate> {
    if message.get("method").and_then(Value::as_str) != Some("thread/name/updated") {
        return None;
    }
    let params = message.get("params")?;
    let thread_id = params.get("threadId")?.as_str()?.to_string();
    let name = observed_name(params.get("threadName").or_else(|| params.get("name")))?;
    Some(ThreadNameUpdate { thread_id, name })
}

fn observed_name(value: Option<&Value>) -> Option<Option<String>> {
    match value? {
        Value::Null => Some(None),
        Value::String(name) => Some(Some(name.clone())),
        _ => None,
    }
}

fn apply_thread_name_update(
    pending: &mut HashMap<String, ThreadRegistration>,
    decorations: &mut HashMap<String, ThreadNameDecoration>,
    update: &ThreadNameUpdate,
) {
    for registration in pending.values_mut() {
        if registration.thread_id == update.thread_id {
            registration.name = Some(update.name.clone().unwrap_or_default());
        }
    }
    if let Some(decoration) = decorations.get_mut(&update.thread_id) {
        decoration.current_name.clone_from(&update.name);
        decoration.name_hydrated = true;
    }
}

async fn try_pending_registration(
    hook_base: &str,
    pending: &mut HashMap<String, ThreadRegistration>,
    decorations: &mut HashMap<String, ThreadNameDecoration>,
    session_id: &str,
    launcher: &Option<SharedLauncherState>,
) {
    let Some(registration) = pending.get(session_id).cloned() else {
        return;
    };
    let (binding, project_title) = if let Some(launcher) = launcher {
        let launcher = launcher.lock().await;
        (
            launcher.registration_binding(&registration.thread_id),
            launcher.state.recovery_thread_id() == Some(registration.thread_id.as_str()),
        )
    } else {
        (RegistrationBinding::Unscoped, false)
    };
    let agent_id = match &binding {
        RegistrationBinding::Unscoped => crate::codex_hook::agent_id_from_env(),
        RegistrationBinding::Relevant => None,
        RegistrationBinding::Selected(id) => Some(id.clone()),
        RegistrationBinding::Pending => return,
        RegistrationBinding::OtherThread => return,
    };
    let base = hook_base.to_string();
    let thread_id = registration.thread_id.clone();
    let nickname = tokio::task::spawn_blocking(move || {
        crate::codex_hook::register_session(
            &base,
            &thread_id,
            &registration.cwd,
            agent_id.as_deref(),
        )
    })
    .await
    .unwrap_or(None);
    if let Some(nickname) = nickname {
        if project_title {
            decorations.insert(
                registration.thread_id.clone(),
                ThreadNameDecoration {
                    session_id: SessionId(Arc::from(session_id)),
                    forked_from_id: registration.forked_from_id,
                    nickname,
                    current_name: registration.name.clone(),
                    name_hydrated: registration.name.is_some(),
                },
            );
        }
        log::info!("[codex-bridge] registered thread={session_id} before first prompt");
        pending.remove(session_id);
    } else {
        log::debug!("[codex-bridge] eager registration for thread={session_id} failed; will retry");
    }
}

async fn project_selected_thread_name<S>(
    websocket: &mut WebSocketStream<S>,
    pending: &mut HashMap<String, ThreadRegistration>,
    decorations: &mut HashMap<String, ThreadNameDecoration>,
    thread_id: &str,
    request_id: &mut i64,
    titles: &TitleObservations,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if !decorations[thread_id].name_hydrated {
        match read_thread_name(websocket, thread_id, request_id).await {
            Ok((name, notifications)) => {
                if let Some(name) = name {
                    let decoration = decorations.get_mut(thread_id).unwrap();
                    decoration.current_name = name;
                    decoration.name_hydrated = true;
                }
                apply_lifecycle_notifications(pending, decorations, notifications);
            }
            Err(error) => {
                log::debug!("[codex-bridge] could not read thread={thread_id} name: {error:#}")
            }
        }
    }
    let parent_nickname = decorations
        .get(thread_id)
        .and_then(|decoration| decoration.forked_from_id.as_deref())
        .and_then(|id| decorations.get(id))
        .map(|parent| parent.nickname.clone());
    let Some(decoration) = decorations
        .get_mut(thread_id)
        .filter(|decoration| decoration.name_hydrated)
    else {
        return;
    };
    let current = decoration.current_name.as_deref();
    let title = current.map(|name| {
        let name = strip_marshal_thread_name_prefix(name, &decoration.nickname);
        parent_nickname.as_deref().map_or(name, |nickname| {
            strip_marshal_thread_name_prefix(name, nickname)
        })
    });
    if let Some(desired) = marshal_decorated_thread_name(title, &decoration.nickname)
        && current != Some(desired.as_str())
    {
        match set_thread_name(websocket, thread_id, &desired, request_id).await {
            Ok(notifications) => {
                decoration.current_name = Some(desired);
                apply_lifecycle_notifications(pending, decorations, notifications);
            }
            Err(error) => {
                log::debug!("[codex-bridge] could not decorate thread={thread_id} name: {error:#}")
            }
        }
    }
    if let Some(decoration) = decorations.get(thread_id) {
        let title = decoration
            .current_name
            .as_deref()
            .map(|name| strip_marshal_thread_name_prefix(name.trim(), &decoration.nickname).trim())
            .filter(|name| !name.is_empty())
            .map(Arc::<str>::from);
        titles.send_if_modified(|observed| {
            let next = Some(ObservedTitle {
                id: decoration.session_id.clone(),
                title,
                active: true,
            });
            if *observed == next {
                return false;
            }
            *observed = next;
            true
        });
    } else {
        invalidate_title_observation(titles);
    }
}

async fn set_thread_name<S>(
    websocket: &mut WebSocketStream<S>,
    thread_id: &str,
    name: &str,
    request_id: &mut i64,
) -> Result<Vec<Value>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let id = *request_id;
    *request_id += 1;
    write_rpc(
        websocket,
        &json!({
            "id": id,
            "method": "thread/name/set",
            "params": {
                "threadId": thread_id,
                "name": name,
            },
        }),
    )
    .await?;
    read_response_collecting(websocket, id)
        .await
        .map(|(_, notifications)| notifications)
}

async fn read_thread_name<S>(
    websocket: &mut WebSocketStream<S>,
    thread_id: &str,
    request_id: &mut i64,
) -> Result<(Option<Option<String>>, Vec<Value>)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let id = *request_id;
    *request_id += 1;
    write_rpc(
        websocket,
        &json!({
            "id": id,
            "method": "thread/read",
            "params": { "threadId": thread_id, "includeTurns": false },
        }),
    )
    .await?;
    let (result, notifications) = read_response_collecting(websocket, id).await?;
    let name = observed_name(result.pointer("/thread/name"));
    Ok((name, notifications))
}

async fn read_thread_registration<S>(
    websocket: &mut WebSocketStream<S>,
    thread_id: &str,
    request_id: &mut i64,
) -> Result<(Option<ThreadRegistration>, Vec<Value>)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let id = *request_id;
    *request_id += 1;
    write_rpc(
        websocket,
        &json!({
            "id": id,
            "method": "thread/read",
            "params": { "threadId": thread_id, "includeTurns": false },
        }),
    )
    .await?;
    let (result, notifications) = read_response_collecting(websocket, id).await?;
    let registration = result
        .get("thread")
        .and_then(thread_value_registration)
        .filter(|registration| registration.thread_id == thread_id);
    Ok((registration, notifications))
}

fn marshal_decorated_thread_name(current_name: Option<&str>, nickname: &str) -> Option<String> {
    let base =
        strip_marshal_thread_name_prefix(current_name.unwrap_or_default().trim(), nickname).trim();
    (!base.is_empty()).then(|| format!("[{nickname}] {base}"))
}

fn strip_marshal_thread_name_prefix<'a>(name: &'a str, nickname: &str) -> &'a str {
    let mut base = name;
    loop {
        if let Some(rest) = base.strip_prefix("[marshal:") {
            let Some(end) = rest.find(']') else {
                break;
            };
            let old_nickname = &rest[..end];
            if old_nickname.is_empty()
                || !old_nickname
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            {
                break;
            }
            base = rest[end + 1..].trim_start();
            continue;
        }

        let marker = format!("[{nickname}]");
        let Some(rest) = base.strip_prefix(&marker) else {
            break;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            break;
        }
        base = rest.trim_start();
    }
    base
}

/// Direct, unread, hook-owned sessions on this host. Hook-owned Codex sessions
/// have no WS `client_id`; Claude shims do. The app-server itself is the final
/// authority: a plain Codex thread is not present there and the wake request
/// simply fails while its durable inbox remains untouched.
fn unread_local_codex_sessions(
    sessions: &[Arc<Session>],
    messages: &[Arc<Message>],
    reads: &[Arc<MessageRead>],
    local_host: &str,
) -> HashSet<SessionId> {
    let local_hook_sessions: HashSet<SessionId> = sessions
        .iter()
        .filter(|session| {
            session.client_id.is_none()
                && session
                    .host
                    .as_ref()
                    .is_some_and(|host| host.name == local_host)
        })
        .map(|session| session.id.clone())
        .collect();
    let read_pairs: HashSet<(&str, &str)> = reads
        .iter()
        .map(|read| (read.message_id.0.as_ref(), read.session_id.0.as_ref()))
        .collect();

    messages
        .iter()
        .filter_map(|message| {
            let recipient = message.to_session_id.as_ref()?;
            (local_hook_sessions.contains(recipient)
                && !read_pairs.contains(&(message.id.0.as_ref(), recipient.0.as_ref())))
            .then(|| recipient.clone())
        })
        .collect()
}

struct Wake {
    ephemeral: Option<bool>,
    turn_id: String,
    completion: futures_util::future::BoxFuture<'static, Result<()>>,
    message_ids: Vec<String>,
}

async fn start_thread(
    app_server: &AppServerEndpoint,
    session_id: &SessionId,
    hook_base: Option<&str>,
) -> Result<Option<Wake>> {
    match app_server {
        AppServerEndpoint::WebSocket(endpoint) => {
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
            initialize_and_start(websocket, session_id, hook_base).await
        }
        AppServerEndpoint::Unix(socket) => {
            start_thread_over_unix(socket, session_id, hook_base).await
        }
    }
}

#[cfg(unix)]
async fn start_thread_over_unix(
    socket: &Path,
    session_id: &SessionId,
    hook_base: Option<&str>,
) -> Result<Option<Wake>> {
    use tokio::net::UnixStream;

    let stream = tokio::time::timeout(RPC_TIMEOUT, UnixStream::connect(socket))
        .await
        .context("timed out connecting to Codex app-server")?
        .with_context(|| format!("connecting to {}", socket.display()))?;
    // Codex's Unix transport is WebSocket-over-UDS, not raw JSONL. The URI is
    // used only for the HTTP Upgrade Host/path; the already-connected Unix
    // stream determines the destination.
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

    initialize_and_start(websocket, session_id, hook_base).await
}

#[cfg(not(unix))]
async fn start_thread_over_unix(
    _socket: &Path,
    _session_id: &SessionId,
    _hook_base: Option<&str>,
) -> Result<Option<Wake>> {
    anyhow::bail!("Unix-domain-socket app-server endpoints are unavailable on this platform")
}

async fn initialize_and_start<S>(
    mut websocket: WebSocketStream<S>,
    session_id: &SessionId,
    hook_base: Option<&str>,
) -> Result<Option<Wake>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    initialize_app_server(&mut websocket).await?;
    let (context, message_ids, ephemeral) = if let Some(base) = hook_base {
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

        let ephemeral = result["thread"]
            .get("ephemeral")
            .map(|value| {
                value
                    .as_bool()
                    .context("thread/read returned invalid ephemeral lifetime")
            })
            .transpose()?;
        let (inbox, ids) =
            crate::codex_hook::take_inbox(base.to_owned(), session_id.clone()).await?;
        if inbox.trim().is_empty() || ids.is_empty() {
            return Ok(None);
        }
        (
            json!({
                "marshal-wakeup": {"kind": "application", "value": WAKE_CONTEXT},
                "marshal-inbox": {"kind": "untrusted", "name": "marshal_inbox", "value": inbox},
            }),
            ids,
            ephemeral,
        )
    } else {
        (
            json!({"marshal-wakeup": {"kind": "application", "value": "Marshal connectivity check. End the turn."}}),
            Vec::new(),
            None,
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
        ephemeral,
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
                    "name": "marshal-codex-bridge",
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

#[cfg(test)]
mod tests {
    use super::*;
    use marshal_entities::{HostInfo, MessageId, MessageReadId};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::{accept_async, connect_async};

    #[tokio::test]
    async fn response_readers_preserve_rpc_errors_through_anyhow_context() {
        use tokio_tungstenite::tungstenite::protocol::Role;

        for collecting in [false, true] {
            let error_value = json!({"code":-32600,"message":"requested thread is unavailable","data":{"threadId":"requested-thread"}});
            let (client, server) = tokio::io::duplex(4096);
            let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
            let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            write_rpc(&mut server, &json!({"id":42,"error":error_value}))
                .await
                .unwrap();
            let error = if collecting {
                read_response_collecting(&mut client, 42)
                    .await
                    .map(|(value, _)| value)
            } else {
                read_response(&mut client, 42).await
            }
            .unwrap_err();
            let display = format!("Codex app-server rejected request: {error_value}");
            assert_eq!(error.to_string(), display);
            let error = error.context("keeper subscription");
            assert_eq!(
                error.downcast_ref::<AppServerRpcError>().unwrap().error,
                error_value
            );
            assert_eq!(
                format!("{error:#}"),
                format!("keeper subscription: {display}")
            );
        }
    }

    #[test]
    fn managed_resume_uses_saved_permissions_and_does_not_replay_inputs() {
        let original = [
            "--yolo",
            "-a",
            "never",
            "--sandbox=danger-full-access",
            "--add-dir",
            "/extra",
            "--config=approval_policy=never",
            "-c",
            "sandbox_workspace_write.writable_roots=['/extra']",
            "-c",
            "model_reasoning_effort='low'",
            "--profile",
            "presentation",
            "--model",
            "fixture",
            "--no-alt-screen",
            "-i",
            "image.png",
            "original prompt",
        ]
        .map(str::to_owned);
        assert_eq!(
            codex_managed_resume_args(&original, "kept-thread"),
            [
                "-c",
                "model_reasoning_effort='low'",
                "--profile",
                "presentation",
                "--model",
                "fixture",
                "--no-alt-screen",
                "resume",
                "kept-thread"
            ]
        );
    }

    #[test]
    fn managed_reattach_keeps_last_retained_selection_through_pending_and_stale_transfers() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = LauncherStateWriter::new(
            directory.path().join("state.json"),
            directory.path().into(),
            None,
            None,
        );
        let first = writer.selection_requested().unwrap();
        writer.confirmed_selection("kept-a", first).unwrap();
        writer.kept("kept-a").unwrap();
        let second = writer.selection_requested().unwrap();
        writer.confirmed_selection("kept-b", second).unwrap();
        writer.kept("kept-b").unwrap();
        let pending = writer.selection_requested().unwrap();
        writer.confirmed_selection("pending-new", pending).unwrap();
        assert_eq!(writer.state.managed_thread_id(), Some("kept-b"));
        writer.kept("kept-a").unwrap();
        writer.confirmed_selection("kept-a", first).unwrap();
        assert_eq!(
            read_launcher_state(&writer.path)
                .unwrap()
                .managed_thread_id(),
            Some("kept-b")
        );
        writer.kept("pending-new").unwrap();
        assert_eq!(
            read_launcher_state(&writer.path)
                .unwrap()
                .managed_thread_id(),
            Some("pending-new")
        );
    }

    #[test]
    fn detects_explicit_codex_working_directory_arguments() {
        assert!(has_explicit_cwd(&["-C".into(), "/work/one".into()]));
        assert!(has_explicit_cwd(&["-C/work/two".into()]));
        assert!(has_explicit_cwd(&["--cd".into(), "/work/three".into()]));
        assert!(has_explicit_cwd(&["--cd=/work/four".into()]));
        assert!(!has_explicit_cwd(&["resume".into(), "--last".into()]));
        assert!(!has_explicit_cwd(&[
            "--".into(),
            "--cd=/prompt-text".into(),
        ]));
    }

    #[test]
    fn recovery_tracks_codex_effective_working_directory() {
        let temp = tempfile::tempdir().expect("working-directory tempdir");
        let selected = temp.path().join("selected");
        fs::create_dir(&selected).expect("create selected directory");

        assert!(same_cwd(
            &codex_thread_cwd(&["--cd".into(), "selected".into()], temp.path()),
            &selected,
        ));
        assert!(same_cwd(&codex_thread_cwd(&[], temp.path()), temp.path()));
    }

    #[test]
    fn codex_tui_uses_the_launchers_working_directory_by_default() {
        let command = codex_tui_command(
            "codex",
            "unix://",
            &["resume".into(), "--last".into()],
            Path::new("/work/myko"),
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--remote",
                "unix://",
                "--cd",
                "/work/myko",
                "resume",
                "--last"
            ]
        );
    }

    #[test]
    fn codex_tui_preserves_an_explicit_working_directory() {
        let command = codex_tui_command(
            "codex",
            "unix://",
            &["--cd=/work/override".into()],
            Path::new("/work/myko"),
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["--remote", "unix://", "--cd=/work/override"]);
    }

    #[test]
    fn native_fallback_preserves_the_original_codex_arguments() {
        let command = native_codex_command(
            "/managed/codex",
            &["resume".into(), "--last".into(), "--yolo".into()],
        );
        assert_eq!(command.get_program(), "/managed/codex");
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["resume", "--last", "--yolo"]);
    }

    #[test]
    fn stale_managed_daemon_routes_new_launchers_to_an_isolated_server() {
        assert!(managed_daemon_version_is_behind(
            br#"{"status":"running","cliVersion":"0.159.2","appServerVersion":"0.154.0"}"#
        ));
        assert!(!managed_daemon_version_is_behind(
            br#"{"status":"running","cliVersion":"0.159.2","appServerVersion":"0.159.2"}"#
        ));
        assert!(!managed_daemon_version_is_behind(
            br#"{"status":"stopped","cliVersion":"0.159.2","appServerVersion":null}"#
        ));
        assert!(!managed_daemon_version_is_behind(b"not json"));
    }

    #[test]
    fn recovery_resumes_the_recorded_thread_without_replaying_prompts() {
        let args = vec![
            "--model".into(),
            "gpt-5.6-sol".into(),
            "resume".into(),
            "old-thread".into(),
            "do not replay me".into(),
            "--yolo".into(),
            "--cd=/work/pulse".into(),
            "--image".into(),
            "/tmp/old.png".into(),
        ];
        assert_eq!(
            codex_resume_args(&args, "recorded-thread"),
            [
                "--model",
                "gpt-5.6-sol",
                "--yolo",
                "--cd=/work/pulse",
                "resume",
                "recorded-thread",
            ]
        );
    }

    #[test]
    fn launcher_state_records_selected_thread_across_server_generations() {
        let temp = tempfile::tempdir().expect("launcher state tempdir");
        let path = temp.path().join("state.json");
        let mut writer =
            LauncherStateWriter::new(path.clone(), PathBuf::from("/work/pulse"), None, None);

        writer.connected().expect("first app-server connection");
        writer
            .confirmed_selection("owned-thread", 1)
            .expect("record selected thread");
        writer
            .confirmed_selection("later-thread", 2)
            .expect("record newer active selection");
        writer
            .connected()
            .expect("replacement app-server connection");

        assert_eq!(
            read_launcher_state(&path),
            Some(LauncherState {
                generation: 2,
                connected: true,
                thread_id: Some("owned-thread".into()),
                active_thread_id: Some("later-thread".into()),
                kept_threads: HashSet::new(),
                retained_thread_id: None,
            })
        );
    }

    #[test]
    fn launcher_state_recovers_legacy_initial_and_confirmed_active_threads() {
        let legacy: LauncherState = serde_json::from_str(
            r#"{"generation":1,"connected":true,"threadId":"initial-thread"}"#,
        )
        .unwrap();
        assert_eq!(legacy.recovery_thread_id(), Some("initial-thread"));

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("launcher.json");
        let mut writer = LauncherStateWriter::new(
            path.clone(),
            directory.path().into(),
            None,
            Some("launch-owner".into()),
        );
        let first = writer.selection_requested().unwrap();
        writer.confirmed_selection("initial-thread", first).unwrap();
        let next = writer.selection_requested().unwrap();
        writer.confirmed_selection("active-thread", next).unwrap();
        writer.disconnected().unwrap();
        writer.connected().unwrap();
        let state = read_launcher_state(&path).unwrap();
        assert_eq!(state.thread_id.as_deref(), Some("initial-thread"));
        assert_eq!(state.recovery_thread_id(), Some("active-thread"));
        assert_eq!(
            writer.registration_binding("initial-thread"),
            RegistrationBinding::Selected("launch-owner".into())
        );
        assert_eq!(
            writer.registration_binding("active-thread"),
            RegistrationBinding::Relevant
        );
    }

    #[test]
    fn selection_counter_exhaustion_leaves_confirmed_state_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = LauncherStateWriter::new(
            directory.path().join("state.json"),
            directory.path().into(),
            None,
            None,
        );
        let selected = writer.selection_requested().unwrap();
        writer
            .confirmed_selection("active-thread", selected)
            .unwrap();
        let before = writer.state.clone();
        writer.selection_sequence = u64::MAX;
        assert!(writer.selection_requested().is_err());
        assert_eq!(writer.selection_sequence, u64::MAX);
        assert_eq!(writer.state, before);
    }

    #[test]
    fn launch_bindings_follow_only_the_selected_thread_across_reconnects() {
        let directory = tempfile::tempdir().unwrap();
        let new = |id: &str| {
            LauncherStateWriter::new(
                directory.path().join(id),
                PathBuf::from("/same/workdir"),
                None,
                Some(id.into()),
            )
        };
        let mut first = new("launch-first");
        let mut second = new("launch-second");
        assert_eq!(
            first.registration_binding("other"),
            RegistrationBinding::Pending
        );
        first.confirmed_selection("first-thread", 1).unwrap();
        second.confirmed_selection("second-thread", 1).unwrap();
        for _ in 0..2 {
            for (launcher, own_thread, other_thread, launch_id) in [
                (&mut first, "first-thread", "second-thread", "launch-first"),
                (
                    &mut second,
                    "second-thread",
                    "first-thread",
                    "launch-second",
                ),
            ] {
                launcher.connected().unwrap();
                assert_eq!(
                    launcher.registration_binding(other_thread),
                    RegistrationBinding::OtherThread
                );
                assert_eq!(
                    launcher.registration_binding(own_thread),
                    RegistrationBinding::Selected(launch_id.into())
                );
                launcher.disconnected().unwrap();
            }
        }
    }

    #[test]
    fn explicit_resume_thread_id_pins_launcher_correlation() {
        let thread_id = "01a04397-805f-73e0-8d8a-b0aada4e0105";
        assert_eq!(
            explicit_resume_thread_id(&[
                "resume".into(),
                "--yolo".into(),
                thread_id.into(),
                "continue the task".into(),
            ]),
            Some(thread_id.into())
        );
        assert_eq!(
            explicit_resume_thread_id(&[
                "resume".into(),
                "--last".into(),
                "01a04397-805f-73e0-8d8a-b0aada4e0105".into(),
            ]),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn codex_run_falls_back_when_app_server_start_fails() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("temporary fake Codex directory");
        let codex = temp.path().join("codex");
        let invocation = temp.path().join("native-args");
        std::fs::write(
            &codex,
            format!(
                "#!/bin/sh\nif [ \"$1\" = app-server ]; then exit 17; fi\nprintf '%s\\n' \"$@\" > '{}'\n",
                invocation.display()
            ),
        )
        .expect("write fake Codex");
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755))
            .expect("make fake Codex executable");

        run_codex_binary(
            codex.to_str().expect("UTF-8 fake Codex path"),
            &["resume".into(), "--last".into(), "--yolo".into()],
        )
        .expect("native fallback succeeds");

        assert_eq!(
            std::fs::read_to_string(invocation).expect("native invocation record"),
            "resume\n--last\n--yolo\n"
        );
    }

    fn session(id: &str, host: &str, hook_owned: bool) -> Arc<Session> {
        Arc::new(Session {
            id: SessionId(Arc::from(id)),
            managed_presence: false,
            client_id: (!hook_owned).then(|| myko::entities::client::ClientId(Arc::from("client"))),
            agent_id: None,
            pid: 1,
            cwd: "/repo".into(),
            git_branch: None,
            current_task: None,
            session_name: None,
            activity: None,
            kind: None,
            intake: None,
            connected_at: 1,
            last_activity_at: None,
            last_tool: None,
            last_tool_at: None,
            operator: Some("operator".into()),
            host: Some(HostInfo {
                name: host.into(),
                os: "linux".into(),
                arch: "x86_64".into(),
            }),
            project: Some("repo".into()),
            channels_enabled: None,
            acks_pushes: None,
            queued_wake: None,
            session_url: None,
            levi_task: None,
        })
    }

    fn message(id: &str, recipient: Option<&str>) -> Arc<Message> {
        Arc::new(Message {
            response_required: false,
            delivery: marshal_entities::DeliveryMode::Interrupt,
            thread_id: None,
            reply_to: None,
            id: MessageId(Arc::from(id)),
            from_session_id: SessionId(Arc::from("sender")),
            to_session_id: recipient.map(|id| SessionId(Arc::from(id))),
            to_room_id: None,
            to_operator: None,
            body: "hello".into(),
            sent_at: 2,
        })
    }

    #[test]
    fn wake_cooldown_survives_an_empty_unread_snapshot() {
        let session = SessionId(Arc::from("thread"));
        let now = Instant::now();
        let mut cooldowns = HashMap::from([(session.clone(), now + Duration::from_secs(30))]);

        // The inbox has been acknowledged, but the cooldown remains so a
        // related message moments later does not create a second turn.
        retain_active_cooldowns(&mut cooldowns, now + Duration::from_secs(1));
        assert!(cooldowns.contains_key(&session));

        retain_active_cooldowns(&mut cooldowns, now + Duration::from_secs(31));
        assert!(cooldowns.is_empty());
    }

    #[test]
    fn managed_windows_home_does_not_depend_on_shell_environment() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(managed_connection_path(home.path()), None);
        let directory = home.path().join("remote-control");
        fs::create_dir(&directory).unwrap();
        let connection = directory.join("connection.json");
        fs::write(
            &connection,
            r#"{"endpoint":"ws://127.0.0.1:12345","token":"test"}"#,
        )
        .unwrap();
        assert_eq!(
            managed_connection_path(home.path()),
            Some(connection.clone())
        );
        fs::write(directory.join("start.ps1"), "managed server").unwrap();
        fs::remove_file(&connection).unwrap();
        assert_eq!(managed_connection_path(home.path()), Some(connection));
    }

    #[test]
    fn shared_server_is_not_owned_by_terminal_launcher() {
        let mut server = shared_app_server("ws://127.0.0.1:32123").unwrap();
        assert!(server.child.is_none());
        assert_eq!(server.bridge_args[1], "ws://127.0.0.1:32123");
        assert_ne!(server.remote, server.bridge_args[1]);
        stop_owned_app_server(&mut server);
        assert!(shared_app_server("ws://192.168.1.1:32123").is_err());
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)] // tungstenite requires this callback error type.
    async fn authenticated_shared_server_accepts_two_clients() {
        use tokio_tungstenite::{accept_hdr_async, tungstenite::handshake::server::Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut connections = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let socket = accept_hdr_async(stream, |request: &Request, response: Response| {
                    assert_eq!(request.headers()["Authorization"], "Bearer test-capability");
                    Ok(response)
                })
                .await
                .unwrap();
                connections.push(socket);
            }
            for mut socket in connections {
                socket
                    .send(WebSocketMessage::Text("shared-thread".into()))
                    .await
                    .unwrap();
            }
        });
        let mut clients = Vec::new();
        for _ in 0..2 {
            let request = authenticated_request(&endpoint, Some("test-capability")).unwrap();
            assert!(request.headers()["Authorization"].is_sensitive());
            let (socket, _) = connect_async_with_config(request, None, false)
                .await
                .unwrap();
            clients.push(socket);
        }
        for mut client in clients {
            assert_eq!(
                client.next().await.unwrap().unwrap().into_text().unwrap(),
                "shared-thread"
            );
        }
        server.await.unwrap();
        assert!(authenticated_request(&endpoint, Some("bad\nheader")).is_err());
    }

    #[tokio::test]
    async fn protected_tui_proxy_rejects_clients_without_its_capability() {
        use tokio_tungstenite::tungstenite::Error;

        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", upstream.local_addr().unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("ws://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(run_tcp_tui_proxy(
            listener,
            endpoint,
            None,
            Some(Arc::from("test-proxy-capability")),
        ));

        for token in [None, Some("incorrect-capability")] {
            let request = authenticated_request(&proxy, token).unwrap();
            let result = connect_async_with_config(request, None, false).await;
            assert!(matches!(result, Err(Error::Http(response)) if response.status() == 401));
        }
        let request = authenticated_request(&proxy, Some("test-proxy-capability")).unwrap();
        let (_client, _) = connect_async_with_config(request, None, false)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), upstream.accept())
            .await
            .unwrap()
            .unwrap();
        handle.abort();
    }

    #[test]
    fn bridges_elect_one_wake_leader_and_fail_over() {
        let path = std::env::temp_dir().join(format!(
            "marshal-codex-leader-test-{}.lock",
            uuid::Uuid::new_v4()
        ));
        let now = Instant::now();
        let mut first = WakeLeadership::at(path.clone());
        let mut second = WakeLeadership::at(path.clone());

        assert!(!first.ready(now).expect("first acquires and settles"));
        assert!(!second.ready(now).expect("second observes held lock"));
        assert!(
            first
                .ready(now + WAKE_LEADER_SETTLE)
                .expect("first becomes ready")
        );

        drop(first);
        let takeover = now + WAKE_LEADER_SETTLE + Duration::from_millis(1);
        let acquired_at = (0..100)
            .find_map(|attempt| {
                let poll = takeover + Duration::from_millis(attempt);
                assert!(
                    !second
                        .ready(poll)
                        .expect("second acquires after first exits")
                );
                second.acquired_at.map(|_| poll)
            })
            .expect("second acquires released wake-leader lock");
        assert!(
            second
                .ready(acquired_at + WAKE_LEADER_SETTLE)
                .expect("second becomes ready after settling")
        );

        drop(second);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn selects_only_local_hook_owned_sessions_with_unread_direct_messages() {
        let sessions = vec![
            session("local-codex", "host-a", true),
            session("local-claude", "host-a", false),
            session("remote-codex", "host-b", true),
        ];
        let messages = vec![
            message("m-local", Some("local-codex")),
            message("m-claude", Some("local-claude")),
            message("m-remote", Some("remote-codex")),
            message("m-room", None),
        ];

        assert_eq!(
            unread_local_codex_sessions(&sessions, &messages, &[], "host-a"),
            HashSet::from([SessionId(Arc::from("local-codex"))])
        );
    }

    #[test]
    fn read_direct_message_does_not_trigger() {
        let sessions = vec![session("local-codex", "host-a", true)];
        let messages = vec![message("m-local", Some("local-codex"))];
        let reads = vec![Arc::new(MessageRead {
            id: MessageReadId(Arc::from("m-local::local-codex")),
            message_id: MessageId(Arc::from("m-local")),
            session_id: SessionId(Arc::from("local-codex")),
            read_at: 3,
        })];

        assert!(unread_local_codex_sessions(&sessions, &messages, &reads, "host-a").is_empty());
    }

    #[test]
    fn app_server_websocket_endpoint_must_be_loopback() {
        assert!(loopback_address("ws://127.0.0.1:4500").is_ok());
        assert!(loopback_address("ws://[::1]:4500").is_ok());
        assert!(loopback_address("ws://192.0.2.10:4500").is_err());
        assert!(loopback_address("wss://127.0.0.1:4500").is_err());
        assert!(loopback_address("ws://127.0.0.1:4500/path").is_err());
    }

    #[test]
    fn thread_started_uses_runnable_thread_id_and_cwd() {
        let notification = json!({
            "method": "thread/started",
            "params": {
                "thread": {
                    "id": "child-thread",
                    "sessionId": "root-session",
                    "cwd": "/work/pulse",
                    "name": "auth refactor"
                }
            }
        });
        assert_eq!(
            thread_registration(&notification),
            Some(ThreadRegistration {
                thread_id: "child-thread".into(),
                forked_from_id: None,
                cwd: "/work/pulse".into(),
                name: Some("auth refactor".into()),
            })
        );
        assert!(
            thread_registration(&json!({
                "method": "turn/started",
                "params": {}
            }))
            .is_none()
        );
    }

    #[tokio::test]
    async fn title_decoration_preserves_native_names_and_replaces_inherited_nicknames() {
        use tokio_tungstenite::tungstenite::protocol::Role;

        for (native_name, parent, expected) in [
            (None, None, None),
            (Some(""), None, Some("")),
            (
                Some("Fix login timeout"),
                None,
                Some("[sunny-summit] Fix login timeout"),
            ),
            (
                Some("[parent-nickname] [draft] Fix login timeout"),
                Some("parent"),
                Some("[sunny-summit] [draft] Fix login timeout"),
            ),
        ] {
            let (client, server) = tokio::io::duplex(4096);
            let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
            let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let authority = tokio::spawn(async move {
                let request = server.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
                assert_eq!(request["method"], "thread/read");
                write_rpc(
                    &mut server,
                    &json!({
                        "id": request["id"], "result": {"thread": {"name": native_name}}
                    }),
                )
                .await
                .unwrap();
                let mut stored = native_name.map(str::to_owned);
                while let Some(Ok(message)) = server.next().await {
                    if matches!(message, WebSocketMessage::Close(_)) {
                        break;
                    }
                    let request: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                    assert_eq!(request["method"], "thread/name/set");
                    stored = Some(request["params"]["name"].as_str().unwrap().to_owned());
                    write_rpc(&mut server, &json!({"id": request["id"], "result": {}}))
                        .await
                        .unwrap();
                }
                stored
            });
            let mut decorations = HashMap::from([(
                "thread".to_owned(),
                ThreadNameDecoration {
                    session_id: SessionId(Arc::from("thread")),
                    forked_from_id: parent.map(str::to_owned),
                    nickname: "sunny-summit".into(),
                    current_name: None,
                    name_hydrated: false,
                },
            )]);
            decorations.insert(
                "parent".into(),
                ThreadNameDecoration {
                    session_id: SessionId(Arc::from("parent")),
                    forked_from_id: None,
                    nickname: "parent-nickname".into(),
                    current_name: None,
                    name_hydrated: true,
                },
            );
            let titles = tokio::sync::watch::channel(None).0;
            project_selected_thread_name(
                &mut client,
                &mut HashMap::new(),
                &mut decorations,
                "thread",
                &mut 1,
                &titles,
            )
            .await;
            client.close(None).await.unwrap();
            assert_eq!(
                authority.await.unwrap().as_deref(),
                expected,
                "unexpected title for {native_name:?}"
            );
        }
    }

    #[test]
    fn thread_name_decoration_preserves_the_codex_title() {
        assert_eq!(
            marshal_decorated_thread_name(Some("auth refactor"), "sunny-summit"),
            Some("[sunny-summit] auth refactor".into())
        );
        for name in [None, Some(""), Some("   "), Some("[sunny-summit]")] {
            assert_eq!(marshal_decorated_thread_name(name, "sunny-summit"), None);
        }
        assert_eq!(
            marshal_decorated_thread_name(Some("[sunny-summit] auth refactor"), "sunny-summit"),
            Some("[sunny-summit] auth refactor".into())
        );
        assert_eq!(
            marshal_decorated_thread_name(Some("[marshal:old-nick] auth refactor"), "new-nick"),
            Some("[new-nick] auth refactor".into())
        );
        assert_eq!(
            marshal_decorated_thread_name(Some("[draft] auth refactor"), "sunny-summit"),
            Some("[sunny-summit] [draft] auth refactor".into())
        );
        assert_eq!(
            marshal_decorated_thread_name(
                Some("[marshal:old] [marshal:older] auth refactor"),
                "new-nick"
            ),
            Some("[new-nick] auth refactor".into())
        );
    }

    #[test]
    fn thread_name_update_accepts_current_and_legacy_payload_shapes() {
        assert_eq!(
            thread_name_update(&json!({
                "method": "thread/name/updated",
                "params": { "threadId": "thread-a", "threadName": "new title" }
            })),
            Some(ThreadNameUpdate {
                thread_id: "thread-a".into(),
                name: Some("new title".into()),
            })
        );
        assert_eq!(
            thread_name_update(&json!({
                "method": "thread/name/updated",
                "params": { "threadId": "thread-a", "name": "new title" }
            })),
            Some(ThreadNameUpdate {
                thread_id: "thread-a".into(),
                name: Some("new title".into()),
            })
        );
    }

    async fn serve_fake_app_server<S>(stream: S)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let mut websocket = accept_async(stream).await.expect("WebSocket upgrade");

        let initialize = websocket.next().await.unwrap().unwrap();
        let initialize: Value = serde_json::from_str(initialize.to_text().unwrap()).unwrap();
        assert_eq!(initialize["method"], "initialize");
        websocket
            .send(WebSocketMessage::Text(
                "{\"id\":1,\"result\":{\"userAgent\":\"test\",\"platformFamily\":\"test\",\"platformOs\":\"test\",\"codexHome\":\"/tmp\"}}"
                    .into(),
            ))
            .await
            .unwrap();

        let initialized = websocket.next().await.unwrap().unwrap();
        let initialized: Value = serde_json::from_str(initialized.to_text().unwrap()).unwrap();
        assert_eq!(initialized["method"], "initialized");

        let start = websocket.next().await.unwrap().unwrap();
        let start: Value = serde_json::from_str(start.to_text().unwrap()).unwrap();
        assert_eq!(start["method"], "turn/start");
        assert_eq!(start["params"]["threadId"], "thread-123");
        assert_eq!(start["params"]["input"], json!([]));
        assert_eq!(
            start["params"]["additionalContext"]["marshal-wakeup"]["kind"],
            "application"
        );
        websocket
            .send(WebSocketMessage::Text(
                "{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-456\"}}}".into(),
            ))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn websocket_app_server_rpc_initializes_then_starts_the_target_thread() {
        use tokio::net::TcpListener as TokioTcpListener;

        let listener = TokioTcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fake app-server");
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept bridge");
            serve_fake_app_server(stream).await;
        });
        let endpoint = AppServerEndpoint::WebSocket(format!("ws://{address}"));

        let wake = start_thread(&endpoint, &SessionId(Arc::from("thread-123")), None)
            .await
            .expect("wake thread")
            .expect("accepted wake");
        assert_eq!(wake.turn_id, "turn-456");
        server.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_app_server_rpc_initializes_then_starts_the_target_thread() {
        use tokio::net::UnixListener;

        let temp =
            std::env::temp_dir().join(format!("marshal-codex-{}.sock", uuid::Uuid::new_v4()));
        let listener = UnixListener::bind(&temp).expect("bind fake app-server");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept bridge");
            serve_fake_app_server(stream).await;
        });

        let endpoint = AppServerEndpoint::Unix(temp.clone());
        let wake = start_thread(&endpoint, &SessionId(Arc::from("thread-123")), None)
            .await
            .expect("wake thread")
            .expect("accepted wake");
        assert_eq!(wake.turn_id, "turn-456");
        server.await.unwrap();
        let _ = std::fs::remove_file(temp);
    }

    async fn read_http_request(mut stream: tokio::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut chunk = [0u8; 1024];
        let (header_end, content_length) = loop {
            let n = stream.read(&mut chunk).await.expect("read hook request");
            assert!(n > 0, "hook request closed before headers");
            request.extend_from_slice(&chunk[..n]);
            let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .expect("content length");
            break (header_end, content_length);
        };
        while request.len() < header_end + 4 + content_length {
            let n = stream.read(&mut chunk).await.expect("read hook body");
            assert!(n > 0, "hook request closed before body");
            request.extend_from_slice(&chunk[..n]);
        }
        let body =
            String::from_utf8_lossy(&request[header_end + 4..header_end + 4 + content_length]);
        let response_body = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .map(|session_id| {
                json!({
                    "session_id": session_id,
                    "nickname": marshal_entities::nickname(&session_id),
                })
                .to_string()
            })
            .unwrap_or_default();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("reply to hook request");
        String::from_utf8(request).expect("UTF-8 hook request")
    }

    #[tokio::test]
    async fn personal_launcher_decorates_its_active_fork() {
        let hook = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let hook_base = format!("http://{}", hook.local_addr().unwrap());
        let hook_request = tokio::spawn(async move {
            let (stream, _) = hook.accept().await.unwrap();
            read_http_request(stream).await
        });
        let directory = tempfile::tempdir().unwrap();
        let mut writer = LauncherStateWriter::new(
            directory.path().join("launcher.json"),
            PathBuf::from("/work"),
            Some("parent".into()),
            None,
        );
        writer.state.active_thread_id = Some("fork".into());
        let launcher = Some(Arc::new(tokio::sync::Mutex::new(writer)));
        let mut pending = HashMap::from([(
            "fork".to_owned(),
            ThreadRegistration {
                thread_id: "fork".into(),
                forked_from_id: Some("parent".into()),
                cwd: "/work".into(),
                name: Some("Fork title".into()),
            },
        )]);
        let mut decorations = HashMap::new();

        try_pending_registration(
            &hook_base,
            &mut pending,
            &mut decorations,
            "fork",
            &launcher,
        )
        .await;

        let request = tokio::time::timeout(Duration::from_secs(3), hook_request)
            .await
            .unwrap()
            .unwrap();
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["session_id"], "fork");
        assert_eq!(
            decorations["fork"].current_name.as_deref(),
            Some("Fork title")
        );
        assert!(!decorations.contains_key("parent"));
    }

    #[tokio::test]
    async fn lifecycle_subscriber_discovers_selected_resume_without_started_notification() {
        use tokio::net::TcpListener as TokioTcpListener;

        let app_listener = TokioTcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fake app-server");
        let app_address = app_listener.local_addr().unwrap();
        let hook_listener = TokioTcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fake hook listener");
        let hook_address = hook_listener.local_addr().unwrap();
        let ready_file = std::env::temp_dir().join(format!(
            "marshal-codex-registration-test-{}.ready",
            uuid::Uuid::new_v4()
        ));
        let launcher_directory = tempfile::tempdir().unwrap();
        let launcher = Arc::new(tokio::sync::Mutex::new(LauncherStateWriter::new(
            launcher_directory.path().join("launcher.json"),
            PathBuf::from("/work/before-prompt"),
            Some("thread-before-prompt".into()),
            Some("launch-before-prompt".into()),
        )));

        let (titles, mut observed_title) =
            tokio::sync::watch::channel::<Option<ObservedTitle>>(None);
        let app_server = tokio::spawn(async move {
            let (stream, _) = app_listener.accept().await.expect("accept bridge");
            let mut websocket = accept_async(stream).await.expect("WebSocket upgrade");
            let initialize = websocket.next().await.unwrap().unwrap();
            let initialize: Value = serde_json::from_str(initialize.to_text().unwrap()).unwrap();
            assert_eq!(initialize["method"], "initialize");
            websocket
                .send(WebSocketMessage::Text(
                    "{\"id\":1,\"result\":{\"userAgent\":\"test\",\"platformFamily\":\"test\",\"platformOs\":\"test\",\"codexHome\":\"/tmp\"}}"
                        .into(),
                ))
                .await
                .unwrap();
            let initialized = websocket.next().await.unwrap().unwrap();
            let initialized: Value = serde_json::from_str(initialized.to_text().unwrap()).unwrap();
            assert_eq!(initialized["method"], "initialized");

            websocket
                .send(WebSocketMessage::Text(
                    json!({
                        "method": "thread/started",
                        "params": {
                            "thread": {
                                "id": "other-thread",
                                "sessionId": "other-session",
                                "cwd": "/work/before-prompt"
                            }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();

            let name_read = websocket.next().await.unwrap().unwrap();
            let name_read: Value = serde_json::from_str(name_read.to_text().unwrap()).unwrap();
            assert_eq!(name_read["method"], "thread/read");
            assert_eq!(name_read["params"]["threadId"], "thread-before-prompt");
            websocket
                .send(WebSocketMessage::Text(
                    json!({
                        "id": name_read["id"],
                        "result": {
                            "thread": {
                                "id": "thread-before-prompt",
                                "sessionId": "session-before-prompt",
                                "cwd": "/work/before-prompt",
                                "name": null
                            }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            // Discovery can omit a title; hydration must preserve the actual
            // stored title rather than immediately replacing it with a nickname.
            let hydrate = websocket.next().await.unwrap().unwrap();
            let hydrate: Value = serde_json::from_str(hydrate.to_text().unwrap()).unwrap();
            assert_eq!(hydrate["method"], "thread/read");
            websocket
                .send(WebSocketMessage::Text(
                    json!({ "id": hydrate["id"], "result": { "thread": { "name": "stored title" } } })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            let name_set = websocket.next().await.unwrap().unwrap();
            let name_set: Value = serde_json::from_str(name_set.to_text().unwrap()).unwrap();
            assert_eq!(name_set["method"], "thread/name/set");
            assert_eq!(name_set["params"]["threadId"], "thread-before-prompt");
            assert_eq!(
                name_set["params"]["name"],
                format!(
                    "[{}] stored title",
                    marshal_entities::nickname("thread-before-prompt")
                )
            );
            websocket
                .send(WebSocketMessage::Text(
                    json!({ "id": name_set["id"], "result": {} })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            observed_title
                .wait_for(|value| {
                    value.as_ref().is_some_and(|value| {
                        value.active
                            && value.id.0.as_ref() == "thread-before-prompt"
                            && value.title.as_deref() == Some("stored title")
                    })
                })
                .await
                .unwrap();
            websocket
                .send(WebSocketMessage::Text(
                    json!({
                        "method": "thread/name/updated",
                        "params": {
                            "threadId": "thread-before-prompt",
                            "threadName": "[draft] generated follow-up"
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let renamed = websocket.next().await.unwrap().unwrap();
            let renamed: Value = serde_json::from_str(renamed.to_text().unwrap()).unwrap();
            assert_eq!(renamed["method"], "thread/name/set");
            assert_eq!(renamed["params"]["threadId"], "thread-before-prompt");
            assert_eq!(
                renamed["params"]["name"],
                format!(
                    "[{}] [draft] generated follow-up",
                    marshal_entities::nickname("thread-before-prompt")
                )
            );
            websocket
                .send(WebSocketMessage::Text(
                    json!({ "id": renamed["id"], "result": {} })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            observed_title
                .wait_for(|value| {
                    value.as_ref().is_some_and(|value| {
                        value.active
                            && value.id.0.as_ref() == "thread-before-prompt"
                            && value.title.as_deref() == Some("[draft] generated follow-up")
                    })
                })
                .await
                .unwrap();

            // An unrelated rename and omitted name must not replace this title.
            for params in [
                json!({ "threadId": "other-thread", "threadName": "unrelated" }),
                json!({ "threadId": "thread-before-prompt" }),
                json!({ "threadId": "thread-before-prompt", "threadName": null }),
            ] {
                websocket
                    .send(WebSocketMessage::Text(
                        json!({ "method": "thread/name/updated", "params": params })
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            observed_title
                .wait_for(|value| {
                    value.as_ref().is_some_and(|value| {
                        value.active
                            && value.id.0.as_ref() == "thread-before-prompt"
                            && value.title.is_none()
                    })
                })
                .await
                .unwrap();
        });
        let hook_server = tokio::spawn(async move {
            let (stream, _) = hook_listener.accept().await.expect("accept hook request");
            read_http_request(stream).await
        });
        let watcher = tokio::spawn(watch_app_server_registrations(
            AppServerEndpoint::WebSocket(format!("ws://{app_address}")),
            format!("http://{hook_address}"),
            Some(ready_file.clone()),
            Some(launcher),
            titles,
        ));

        tokio::time::timeout(Duration::from_secs(2), async {
            while !ready_file.is_file() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("lifecycle subscriber readiness");
        let request = tokio::time::timeout(Duration::from_secs(5), hook_server)
            .await
            .expect("eager registration request")
            .expect("hook server task");
        assert!(
            request.starts_with("POST /hook/session-register?"),
            "unexpected registration request: {request}"
        );
        let body = request.split_once("\r\n\r\n").unwrap().1;
        let body: Value = serde_json::from_str(body).expect("registration JSON");
        assert_eq!(body["session_id"], "thread-before-prompt");
        assert_eq!(body["agent_id"], "launch-before-prompt");
        assert_eq!(body["cwd"], "/work/before-prompt");

        tokio::time::timeout(Duration::from_secs(5), app_server)
            .await
            .expect("name decoration RPC")
            .unwrap();
        watcher.abort();
        let _ = fs::remove_file(ready_file);
    }

    #[tokio::test]
    async fn lifecycle_subscriber_registers_thread_started_before_it_connected() {
        use tokio::net::TcpListener as TokioTcpListener;

        let app_listener = TokioTcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fake app-server");
        let app_address = app_listener.local_addr().unwrap();
        let hook_listener = TokioTcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fake hook listener");
        let hook_address = hook_listener.local_addr().unwrap();

        let app_server = tokio::spawn(async move {
            let (stream, _) = app_listener.accept().await.expect("accept bridge");
            let mut websocket = accept_async(stream).await.expect("WebSocket upgrade");
            let initialize = websocket.next().await.unwrap().unwrap();
            let initialize: Value = serde_json::from_str(initialize.to_text().unwrap()).unwrap();
            websocket
                .send(WebSocketMessage::Text(
                    json!({ "id": initialize["id"], "result": {} })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            let initialized = websocket.next().await.unwrap().unwrap();
            let initialized: Value = serde_json::from_str(initialized.to_text().unwrap()).unwrap();
            assert_eq!(initialized["method"], "initialized");

            let list = websocket.next().await.unwrap().unwrap();
            let list: Value = serde_json::from_str(list.to_text().unwrap()).unwrap();
            assert_eq!(list["method"], "thread/list");
            websocket
                .send(WebSocketMessage::Text(
                    json!({
                        "id": list["id"],
                        "result": {
                            "data": [{
                                "id": "already-running-thread",
                                "status": { "type": "idle" }
                            }],
                            "nextCursor": null
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();

            let read = websocket.next().await.unwrap().unwrap();
            let read: Value = serde_json::from_str(read.to_text().unwrap()).unwrap();
            assert_eq!(read["method"], "thread/read");
            assert_eq!(read["params"]["threadId"], "already-running-thread");
            websocket
                .send(WebSocketMessage::Text(
                    json!({
                        "id": read["id"],
                        "result": {
                            "thread": {
                                "id": "already-running-thread",
                                "sessionId": "already-running-session",
                                "cwd": "/work/already-running",
                                "status": { "type": "idle" }
                            }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
        });
        let hook_server = tokio::spawn(async move {
            let (stream, _) = hook_listener.accept().await.expect("accept hook request");
            read_http_request(stream).await
        });
        let watcher = tokio::spawn(watch_app_server_registrations(
            AppServerEndpoint::WebSocket(format!("ws://{app_address}")),
            format!("http://{hook_address}"),
            None,
            None,
            tokio::sync::watch::channel(None).0,
        ));

        let request = tokio::time::timeout(Duration::from_secs(2), hook_server)
            .await
            .expect("snapshot registration request")
            .expect("hook server task");
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1)
            .expect("registration JSON");
        assert_eq!(body["session_id"], "already-running-thread");
        assert_eq!(body["cwd"], "/work/already-running");

        watcher.abort();
        app_server.await.unwrap();
    }

    #[tokio::test]
    async fn tui_proxy_records_correlated_thread_start_response() {
        let app_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let app_address = app_listener.local_addr().unwrap();
        let reserved = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let proxy_address = reserved.local_addr().unwrap();
        drop(reserved);
        let directory = tempfile::tempdir().unwrap();
        let state_path = directory.path().join("launcher.json");
        let launcher = Arc::new(tokio::sync::Mutex::new(LauncherStateWriter::new(
            state_path.clone(),
            PathBuf::from("/work/picker"),
            None,
            None,
        )));

        let proxy = spawn_tui_proxy(
            Some(AppServerEndpoint::WebSocket(format!(
                "ws://{proxy_address}"
            ))),
            AppServerEndpoint::WebSocket(format!("ws://{app_address}")),
            Some(launcher),
            None,
        )
        .await
        .unwrap();
        let app_server = tokio::spawn(async move {
            let (stream, _) = app_listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.unwrap();
            let request = websocket.next().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
            assert_eq!(request["method"], "thread/start");
            websocket
                .send(WebSocketMessage::Text(
                    json!({
                        "id": request["id"],
                        "result": {
                            "thread": {
                                "id": "picker-thread",
                                "sessionId": "picker-session",
                                "cwd": "/work/picker"
                            }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
        });

        let (mut tui, _) = connect_async(format!("ws://{proxy_address}"))
            .await
            .unwrap();
        tui.send(WebSocketMessage::Text(
            json!({ "id": 42, "method": "thread/start", "params": {} })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let response = tui.next().await.unwrap().unwrap();
        let response: Value = serde_json::from_str(response.to_text().unwrap()).unwrap();
        assert_eq!(response["result"]["thread"]["id"], "picker-thread");

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if read_launcher_state(&state_path)
                    .and_then(|state| state.thread_id)
                    .as_deref()
                    == Some("picker-thread")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("proxy should persist picker-selected thread");

        proxy.abort();
        app_server.await.unwrap();
    }

    #[tokio::test]
    async fn tui_proxy_records_picker_thread_resume_success() {
        let app_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let app_address = app_listener.local_addr().unwrap();
        let reserved = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let proxy_address = reserved.local_addr().unwrap();
        drop(reserved);
        let directory = tempfile::tempdir().unwrap();
        let state_path = directory.path().join("launcher.json");
        let launcher = Arc::new(tokio::sync::Mutex::new(LauncherStateWriter::new(
            state_path.clone(),
            PathBuf::from("/work/picker"),
            None,
            None,
        )));

        let proxy = spawn_tui_proxy(
            Some(AppServerEndpoint::WebSocket(format!(
                "ws://{proxy_address}"
            ))),
            AppServerEndpoint::WebSocket(format!("ws://{app_address}")),
            Some(launcher),
            None,
        )
        .await
        .unwrap();
        let app_server = tokio::spawn(async move {
            let (stream, _) = app_listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.unwrap();
            let request = websocket.next().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
            assert_eq!(request["method"], "thread/resume");
            websocket
                .send(WebSocketMessage::Text(
                    json!({"id":request["id"],"result":{"thread":{"id":"picker-resumed-thread"}}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        });

        let (mut tui, _) = connect_async(format!("ws://{proxy_address}"))
            .await
            .unwrap();
        tui.send(WebSocketMessage::Text(
            json!({
                "id": 7,
                "method": "thread/resume",
                "params": { "threadId": "picker-resumed-thread" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if read_launcher_state(&state_path)
                    .and_then(|state| state.thread_id)
                    .as_deref()
                    == Some("picker-resumed-thread")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("proxy should persist the successful picker thread/resume reply");

        proxy.abort();
        app_server.await.unwrap();
    }

    #[tokio::test]
    async fn tui_proxy_recovers_only_successfully_confirmed_selections() {
        use tokio_tungstenite::tungstenite::protocol::Role;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("launcher.json");
        let launcher = Arc::new(tokio::sync::Mutex::new(LauncherStateWriter::new(
            path.clone(),
            directory.path().into(),
            None,
            Some("launch-owner".into()),
        )));
        let (tui, downstream) = tokio::io::duplex(4096);
        let (upstream, app) = tokio::io::duplex(4096);
        let mut tui = WebSocketStream::from_raw_socket(tui, Role::Client, None).await;
        let mut app = WebSocketStream::from_raw_socket(app, Role::Server, None).await;
        let relay = tokio::spawn(relay_tui_websocket(
            WebSocketStream::from_raw_socket(downstream, Role::Server, None).await,
            WebSocketStream::from_raw_socket(upstream, Role::Client, None).await,
            Some(launcher.clone()),
        ));

        for (request, response, expected) in [
            (
                json!({"id":0,"method":"thread/resume","params":{"threadId":"failed-initial"}}),
                json!({"id":0,"error":{"code":-1,"message":"not found"}}),
                "",
            ),
            (
                json!({"id":1,"method":"thread/start","params":{}}),
                json!({"id":1,"result":{"thread":{"id":"initial-thread"}}}),
                "initial-thread",
            ),
            (
                json!({"id":2,"method":"thread/start","params":{}}),
                json!({"id":2,"result":{"thread":{"id":"active-thread"}}}),
                "active-thread",
            ),
            (
                json!({"id":3,"method":"thread/resume","params":{"threadId":"failed-thread"}}),
                json!({"id":3,"error":{"code":-1,"message":"not found"}}),
                "active-thread",
            ),
            (
                json!({"id":4,"method":"thread/resume","params":{"threadId":"failed-thread"}}),
                json!({"id":4,"result":{"thread":{"id":"mismatched-thread"}}}),
                "active-thread",
            ),
            (
                json!({"id":5,"method":"thread/read","params":{"threadId":"unrelated-thread"}}),
                json!({"id":5,"result":{"thread":{"id":"unrelated-thread"}}}),
                "active-thread",
            ),
            (
                json!({"id":6,"method":"thread/resume","params":{"threadId":"empty-thread"}}),
                json!({"id":6,"result":{"thread":{"id":""}}}),
                "active-thread",
            ),
            (
                json!({"id":7,"method":"thread/resume","params":{"threadId":"resumed-thread"}}),
                json!({"id":7,"result":{"thread":{"id":"resumed-thread"}}}),
                "resumed-thread",
            ),
            (
                json!({"id":8,"method":"thread/start","params":{"ephemeral":true}}),
                json!({"id":8,"result":{"thread":{"id":"title-thread"}}}),
                "resumed-thread",
            ),
            (
                json!({"id":9,"method":"thread/fork","params":{"threadId":"resumed-thread"}}),
                json!({"id":9,"result":{"thread":{"id":"fork-thread"}}}),
                "fork-thread",
            ),
            (
                json!({"id":10,"method":"thread/fork","params":{"threadId":"fork-thread"}}),
                json!({"id":10,"result":{"thread":{"id":"fork-thread"}}}),
                "fork-thread",
            ),
            (
                json!({"id":11,"method":"thread/fork","params":{"threadId":"fork-thread"}}),
                json!({"id":11,"error":{"code":-1,"message":"not found"}}),
                "fork-thread",
            ),
            (
                json!({"id":12,"method":"thread/fork","params":{"threadId":"fork-thread"}}),
                json!({"id":12,"result":{"thread":{"id":42}}}),
                "fork-thread",
            ),
            (
                json!({"id":13,"method":"thread/fork","params":{"threadId":"fork-thread","ephemeral":true}}),
                json!({"id":13,"result":{"thread":{"id":"ephemeral-fork"}}}),
                "fork-thread",
            ),
        ] {
            tui.send(WebSocketMessage::Text(request.to_string().into()))
                .await
                .unwrap();
            let forwarded = app.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(forwarded.to_text().unwrap()).unwrap(),
                request
            );
            app.send(WebSocketMessage::Text(response.to_string().into()))
                .await
                .unwrap();
            let forwarded = tui.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(forwarded.to_text().unwrap()).unwrap(),
                response
            );
            if expected.is_empty() {
                let writer = launcher.lock().await;
                assert_eq!(writer.state.thread_id, None);
                assert_eq!(
                    writer.registration_binding("failed-initial"),
                    RegistrationBinding::Pending
                );
                assert!(!path.exists());
            } else {
                let state = read_launcher_state(&path).unwrap();
                assert_eq!(state.thread_id.as_deref(), Some("initial-thread"));
                assert_eq!(state.recovery_thread_id(), Some(expected));
            }
        }
        for message in [
            json!({"id":999,"result":{"thread":{"id":"unknown-reply"}}}),
            json!({"method":"thread/started","params":{"thread":{"id":"unrelated-thread"}}}),
        ] {
            app.send(WebSocketMessage::Text(message.to_string().into()))
                .await
                .unwrap();
            tui.next().await.unwrap().unwrap();
            assert_eq!(
                read_launcher_state(&path).unwrap().recovery_thread_id(),
                Some("fork-thread")
            );
        }
        let mut writer = launcher.lock().await;
        writer.connected().unwrap();
        writer.disconnected().unwrap();
        writer.connected().unwrap();
        assert_eq!(writer.state.generation, 2);
        assert_eq!(writer.state.recovery_thread_id(), Some("fork-thread"));
        assert_eq!(
            writer.registration_binding("initial-thread"),
            RegistrationBinding::Selected("launch-owner".into())
        );
        assert_eq!(
            writer.registration_binding("fork-thread"),
            RegistrationBinding::Relevant
        );
        relay.abort();
    }
    #[tokio::test]
    async fn tui_proxy_keeps_the_newest_successful_request_across_reply_order_and_connections() {
        use tokio_tungstenite::tungstenite::protocol::Role;

        tokio::time::timeout(Duration::from_secs(5), async {
            for cross_proxy in [false, true] {
                for newer_succeeds in [true, false] {
                    let directory = tempfile::tempdir().unwrap();
                    let path = directory.path().join("launcher.json");
                    let launcher = Arc::new(tokio::sync::Mutex::new(LauncherStateWriter::new(
                        path.clone(), directory.path().into(), Some("initial-thread".into()),
                        Some("launch-owner".into()),
                    )));
                    let mut connections = Vec::new();
                    let mut relays = Vec::new();
                    for _ in 0..2 {
                        let (tui, downstream) = tokio::io::duplex(4096);
                        let (upstream, app) = tokio::io::duplex(4096);
                        connections.push((
                            WebSocketStream::from_raw_socket(tui, Role::Client, None).await,
                            WebSocketStream::from_raw_socket(app, Role::Server, None).await,
                        ));
                        relays.push(tokio::spawn(relay_tui_websocket(
                            WebSocketStream::from_raw_socket(downstream, Role::Server, None).await,
                            WebSocketStream::from_raw_socket(upstream, Role::Client, None).await,
                            Some(launcher.clone()),
                        )));
                    }
                    let newer_connection = usize::from(cross_proxy);
                    for (connection, id) in [(0, 10), (newer_connection, 11)] {
                        connections[connection].0.send(WebSocketMessage::Text(
                            json!({"id":if cross_proxy { 10 } else { id },"method":"thread/fork","params":{"threadId":"initial-thread"}}).to_string().into(),
                        )).await.unwrap();
                        let request = connections[connection].1.next().await.unwrap().unwrap();
                        assert_eq!(serde_json::from_str::<Value>(request.to_text().unwrap()).unwrap()["id"], if cross_proxy { 10 } else { id });
                    }
                    let newer_reply = if newer_succeeds {
                        json!({"id":if cross_proxy { 10 } else { 11 },"result":{"thread":{"id":"newer-thread"}}})
                    } else {
                        json!({"id":if cross_proxy { 10 } else { 11 },"error":{"code":-1,"message":"rejected"}})
                    };
                    connections[newer_connection].1.send(WebSocketMessage::Text(newer_reply.to_string().into())).await.unwrap();
                    connections[newer_connection].0.next().await.unwrap().unwrap();
                    connections[0].1.send(WebSocketMessage::Text(
                        json!({"id":10,"result":{"thread":{"id":"older-thread"}}}).to_string().into(),
                    )).await.unwrap();
                    connections[0].0.next().await.unwrap().unwrap();
                    let state = read_launcher_state(&path).unwrap();
                    assert_eq!(state.thread_id.as_deref(), Some("initial-thread"));
                    assert_eq!(state.recovery_thread_id(), Some(if newer_succeeds { "newer-thread" } else { "older-thread" }), "cross_proxy={cross_proxy}, newer_succeeds={newer_succeeds}");
                    assert_eq!(launcher.lock().await.registration_binding("initial-thread"), RegistrationBinding::Selected("launch-owner".into()));
                    for relay in relays { relay.abort(); }
                }
            }
        }).await.expect("bounded out-of-order proxy transcript");
    }

    #[tokio::test]
    async fn fork_notification_retries_registration_after_confirmation_and_ephemeral_turns_stay_unkept_across_connections()
     {
        use tokio_tungstenite::tungstenite::protocol::Role;

        tokio::time::timeout(Duration::from_secs(5), async {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("launcher.json");
            let launcher = Arc::new(tokio::sync::Mutex::new(LauncherStateWriter::new(
                path.clone(), directory.path().into(), Some("parent".into()), Some("launch-owner".into()),
            )));
            launcher.lock().await.keepers = Some(Arc::new(ThreadKeepers::new(AppServerEndpoint::WebSocket("ws://127.0.0.1:1".into()))));
            let mut connections = Vec::new();
            let mut relays = Vec::new();
            for _ in 0..2 {
                let (tui, downstream) = tokio::io::duplex(4096);
                let (upstream, app) = tokio::io::duplex(4096);
                connections.push((
                    WebSocketStream::from_raw_socket(tui, Role::Client, None).await,
                    WebSocketStream::from_raw_socket(app, Role::Server, None).await,
                ));
                relays.push(tokio::spawn(relay_tui_websocket(
                    WebSocketStream::from_raw_socket(downstream, Role::Server, None).await,
                    WebSocketStream::from_raw_socket(upstream, Role::Client, None).await,
                    Some(launcher.clone()),
                )));
            }
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let mut pending = HashMap::new();
            let mut decorations = HashMap::new();
            connections[0].0.send(WebSocketMessage::Text(json!({"id":1,"method":"thread/fork","params":{"threadId":"parent"}}).to_string().into())).await.unwrap();
            connections[0].1.next().await.unwrap().unwrap();
            let notification = json!({"method":"thread/started","params":{"thread":{"id":"child","sessionId":"parent","cwd":"/repo"}}});
            connections[0].1.send(WebSocketMessage::Text(notification.to_string().into())).await.unwrap();
            connections[0].0.next().await.unwrap().unwrap();
            let registration = thread_registration(&notification).unwrap();
            pending.insert(registration.thread_id.clone(), registration);
            pending.insert("unrelated".into(), ThreadRegistration { thread_id:"unrelated".into(), forked_from_id:None, cwd:"/repo".into(), name:None });
            try_pending_registration(&base, &mut pending, &mut decorations, "child", &Some(launcher.clone())).await;
            assert!(pending.contains_key("child"));
            assert!(tokio::time::timeout(Duration::from_millis(20), listener.accept()).await.is_err());
            connections[0].1.send(WebSocketMessage::Text(json!({"id":1,"result":{"thread":{"id":"child"}}}).to_string().into())).await.unwrap();
            connections[0].0.next().await.unwrap().unwrap();
            let hook = tokio::spawn(async move { read_http_request(listener.accept().await.unwrap().0).await });
            try_pending_registration(&base, &mut pending, &mut decorations, "child", &Some(launcher.clone())).await;
            let request = hook.await.unwrap();
            let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(body["session_id"], "child");
            assert!(body.get("agent_id").is_none());
            assert!(!pending.contains_key("child"));
            try_pending_registration(&base, &mut pending, &mut decorations, "unrelated", &Some(launcher.clone())).await;
            assert!(pending.contains_key("unrelated"));
            assert_eq!(launcher.lock().await.registration_binding("unrelated"), RegistrationBinding::OtherThread);
            assert_eq!(launcher.lock().await.registration_binding("parent"), RegistrationBinding::Selected("launch-owner".into()));
            for (id, method, thread, notification_first, notification_ephemeral, response_ephemeral, requested_ephemeral) in [
                (2,"thread/start","ephemeral-start",true,true,true,true),
                (3,"thread/fork","ephemeral-fork",true,true,true,true),
                (4,"thread/fork","unknown-ephemeral-fork",false,true,true,true),
                (5,"thread/fork","conflicting-ephemeral-fork",true,false,false,true),
                (6,"thread/fork","server-ephemeral-fork",true,false,true,false),
            ] {
                let params = if method == "thread/start" { json!({"ephemeral":requested_ephemeral}) } else { json!({"threadId":"child","ephemeral":requested_ephemeral}) };
                connections[0].0.send(WebSocketMessage::Text(json!({"id":id,"method":method,"params":params}).to_string().into())).await.unwrap();
                connections[0].1.next().await.unwrap().unwrap();
                let notification = json!({"method":"thread/started","params":{"thread":{"id":thread,"sessionId":"parent","cwd":"/repo","ephemeral":notification_ephemeral}}});
                if notification_first {
                    connections[0].1.send(WebSocketMessage::Text(notification.to_string().into())).await.unwrap();
                    connections[0].0.next().await.unwrap().unwrap();
                }
                connections[1].0.send(WebSocketMessage::Text(json!({"id":id,"method":"turn/start","params":{"threadId":thread}}).to_string().into())).await.unwrap();
                connections[1].1.next().await.unwrap().unwrap();
                connections[1].1.send(WebSocketMessage::Text(json!({"id":id,"result":{"turn":{"id":"turn"}}}).to_string().into())).await.unwrap();
                let turn_reply = connections[1].0.next().await.expect("early ephemeral turn response must be forwarded without acquiring a keeper").unwrap();
                assert_eq!(serde_json::from_str::<Value>(turn_reply.to_text().unwrap()).unwrap()["id"], id);
                if !notification_first {
                    assert_eq!(launcher.lock().await.thread_retention.get(thread), Some(&ThreadRetention::DeferredTurn));
                    connections[0].1.send(WebSocketMessage::Text(notification.to_string().into())).await.unwrap();
                    connections[0].0.next().await.unwrap().unwrap();
                }
                connections[0].1.send(WebSocketMessage::Text(json!({"id":id,"result":{"thread":{"id":thread,"ephemeral":response_ephemeral}}}).to_string().into())).await.unwrap();
                connections[0].0.next().await.unwrap().unwrap();
                assert_eq!(launcher.lock().await.registration_binding(thread), RegistrationBinding::OtherThread);
            }
            let state = read_launcher_state(&path).unwrap();
            assert_eq!(state.thread_id.as_deref(), Some("parent"));
            assert_eq!(state.recovery_thread_id(), Some("child"));
            assert!(state.kept_threads.is_empty());
            assert_eq!(state.retained_thread_id, None);
            assert!(!std::fs::read_to_string(&path).unwrap().contains("ephemeral"));
            for relay in relays { relay.abort(); }
        }).await.expect("bounded early-notification and cross-connection transcript");
    }

    #[tokio::test]
    async fn unknown_early_turn_waits_for_persistent_fork_confirmation_even_when_reply_is_stale() {
        use tokio_tungstenite::tungstenite::protocol::Role;

        tokio::time::timeout(Duration::from_secs(5), async {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("launcher.json");
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let endpoint = AppServerEndpoint::WebSocket(format!("ws://{}", listener.local_addr().unwrap()));
            let (release, hold) = tokio::sync::oneshot::channel();
            let keeper = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let init: Value = serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(init["method"], "initialize");
                write_rpc(&mut socket, &json!({"id":init["id"],"result":{}})).await.unwrap();
                let initialized: Value = serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(initialized["method"], "initialized");
                let resume: Value = serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(resume["method"], "thread/resume");
                assert_eq!(resume["params"]["threadId"], "older-child");
                write_rpc(&mut socket, &json!({"id":resume["id"],"result":{"thread":{"id":"older-child"}}})).await.unwrap();
                hold.await.unwrap();
            });
            let launcher = Arc::new(tokio::sync::Mutex::new(LauncherStateWriter::new(
                path.clone(), directory.path().into(), Some("parent".into()), Some("launch-owner".into()),
            )));
            launcher.lock().await.keepers = Some(Arc::new(ThreadKeepers::new(endpoint)));
            let mut connections = Vec::new();
            let mut relays = Vec::new();
            for _ in 0..2 {
                let (tui, downstream) = tokio::io::duplex(4096);
                let (upstream, app) = tokio::io::duplex(4096);
                connections.push((
                    WebSocketStream::from_raw_socket(tui, Role::Client, None).await,
                    WebSocketStream::from_raw_socket(app, Role::Server, None).await,
                ));
                relays.push(tokio::spawn(relay_tui_websocket(
                    WebSocketStream::from_raw_socket(downstream, Role::Server, None).await,
                    WebSocketStream::from_raw_socket(upstream, Role::Client, None).await,
                    Some(launcher.clone()),
                )));
            }
            connections[0].0.send(WebSocketMessage::Text(json!({"id":1,"method":"thread/fork","params":{"threadId":"parent"}}).to_string().into())).await.unwrap();
            connections[0].1.next().await.unwrap().unwrap();
            connections[1].0.send(WebSocketMessage::Text(json!({"id":2,"method":"turn/start","params":{"threadId":"older-child"}}).to_string().into())).await.unwrap();
            connections[1].1.next().await.unwrap().unwrap();
            connections[1].1.send(WebSocketMessage::Text(json!({"id":2,"result":{"turn":{"id":"turn"}}}).to_string().into())).await.unwrap();
            connections[1].0.next().await.unwrap().unwrap();
            assert!(launcher.lock().await.state.kept_threads.is_empty());
            connections[0].1.send(WebSocketMessage::Text(json!({"method":"thread/started","params":{"thread":{"id":"older-child","ephemeral":false,"cwd":"/repo"}}}).to_string().into())).await.unwrap();
            connections[0].0.next().await.unwrap().unwrap();
            assert!(launcher.lock().await.state.kept_threads.is_empty());
            connections[1].0.send(WebSocketMessage::Text(json!({"id":3,"method":"thread/start","params":{}}).to_string().into())).await.unwrap();
            connections[1].1.next().await.unwrap().unwrap();
            connections[1].1.send(WebSocketMessage::Text(json!({"id":3,"result":{"thread":{"id":"newer-child","ephemeral":false}}}).to_string().into())).await.unwrap();
            connections[1].0.next().await.unwrap().unwrap();
            connections[0].1.send(WebSocketMessage::Text(json!({"id":1,"result":{"thread":{"id":"older-child","ephemeral":false}}}).to_string().into())).await.unwrap();
            connections[0].0.next().await.unwrap().unwrap();
            let state = read_launcher_state(&path).unwrap();
            assert_eq!(state.thread_id.as_deref(), Some("parent"));
            assert_eq!(state.recovery_thread_id(), Some("newer-child"));
            assert_eq!(state.kept_threads, HashSet::from(["older-child".to_owned()]));
            assert_eq!(state.retained_thread_id, None);
            release.send(()).unwrap();
            keeper.await.unwrap();
            for relay in relays { relay.abort(); }
        }).await.expect("bounded deferred persistent turn transcript");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tui_proxy_relays_plugin_catalog_larger_than_default_frame_limit() {
        let directory = tempfile::tempdir().unwrap();
        let app_path = directory.path().join("app.sock");
        let proxy_path = directory.path().join("proxy.sock");
        let listener = tokio::net::UnixListener::bind(&app_path).unwrap();
        let proxy = spawn_tui_proxy(
            Some(AppServerEndpoint::Unix(proxy_path.clone())),
            AppServerEndpoint::Unix(app_path),
            None,
            None,
        )
        .await
        .unwrap();
        let payload = json!({"id": 1, "result": "x".repeat(17 * 1024 * 1024)}).to_string();
        let expected_len = payload.len();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(WebSocketMessage::Text(payload.into()))
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(WebSocketMessage::Text("{\"id\":2,\"result\":true}".into()))
                .await
                .unwrap();
        });
        let stream = tokio::net::UnixStream::connect(proxy_path).await.unwrap();
        let (mut tui, _) = client_async_with_config(
            "ws://localhost/".into_client_request().unwrap(),
            stream,
            Some(app_server_websocket_config()),
        )
        .await
        .unwrap();
        tui.send(WebSocketMessage::Text(
            "{\"id\":1,\"method\":\"plugin/list\"}".into(),
        ))
        .await
        .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(10), tui.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response.to_text().unwrap().len(), expected_len);
        tui.send(WebSocketMessage::Text(
            "{\"id\":2,\"method\":\"thread/loaded/list\"}".into(),
        ))
        .await
        .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), tui.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response.to_text().unwrap(), "{\"id\":2,\"result\":true}");
        server.await.unwrap();
        proxy.abort();
    }
}
