//! Shared Marshal client configuration and hook transport.
pub mod codex_config;
pub mod codex_hook;
mod link;
use hyphae::{Cell, CellImmutable, Gettable, Signal, Watchable};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
pub const DEFAULT_DAEMON_ADDRESS: &str = "ws://localhost:6155";

/// Env var that overrides the daemon WebSocket URL. Set this to point
/// the shim at a daemon other than the default `ws://localhost:6155` —
/// e.g. a daemon on another host or a non-default port. The plugin's
/// `.mcp.json` plumbs this through with `${MARSHAL_DAEMON_ADDRESS}`
/// substitution, so a user-shell `export` is enough to reach Claude
/// Code's spawned shim. The legacy `MYKO_ADDRESS` name is honored as
/// a fallback so existing setups don't break on upgrade.
pub const ADDRESS_ENV: &str = "MARSHAL_DAEMON_ADDRESS";
pub const ADDRESS_ENV_LEGACY: &str = "MYKO_ADDRESS";

/// Filename the shim reads from a per-user config dir when neither
/// `MARSHAL_DAEMON_ADDRESS` nor `MYKO_ADDRESS` is set in the
/// environment. The file contains a single line: the daemon URL.
///
/// Why: env-var propagation across shells (VS Code terminal, dev-channels
/// plugin spawn, Git Bash, cmd.exe) is fragile — a user-level env var set
/// after a parent process started isn't seen by that process or its
/// children. A file at a fixed path the operator owns is read fresh on
/// every shim startup, so it works regardless of how the shim was
/// invoked.
///
/// Search order, first match wins:
/// 1. Linux/macOS: `$XDG_CONFIG_HOME/marshal/daemon-address`, then
///    `$HOME/.config/marshal/daemon-address`.
/// 2. Windows: `%APPDATA%\marshal\daemon-address`, then
///    `%PROGRAMDATA%\marshal\daemon-address`.
pub const ADDRESS_FILE: &str = "daemon-address";

/// Try each well-known per-user config path in order; return the first
/// non-empty trimmed line from the first readable file. Trailing newlines
/// and surrounding whitespace are stripped so an operator can `echo URL >
/// daemon-address` without worrying about formatting.
/// The daemon this shim connects to, in the order described in `main`:
/// address file, then `MARSHAL_DAEMON_ADDRESS`, then `MYKO_ADDRESS`, then
/// localhost. The Claude/Codex hook bridge derives its hook URL from the same
/// answer.
pub fn daemon_address() -> String {
    first_daemon_address(
        read_address_from_config_file(),
        std::env::var(ADDRESS_ENV).ok(),
        std::env::var(ADDRESS_ENV_LEGACY).ok(),
    )
}

pub fn first_daemon_address(
    file: Option<String>,
    env: Option<String>,
    legacy_env: Option<String>,
) -> String {
    file.or(env)
        .or(legacy_env)
        .unwrap_or_else(|| DEFAULT_DAEMON_ADDRESS.to_string())
}

pub fn read_address_from_config_file() -> Option<String> {
    for path in config_file_candidates(ADDRESS_FILE) {
        if let Ok(contents) = std::fs::read_to_string(&path) {
            let line = contents.lines().next().unwrap_or("").trim();
            if !line.is_empty() {
                log::info!(
                    "[marshal-shim] daemon address from config file {}: {}",
                    path.display(),
                    line
                );
                return Some(line.to_string());
            }
        }
    }
    None
}

/// The per-session config filename the shim mirrors its daemon-ASSIGNED
/// nickname into.
fn nickname_file_name(session_id: &str) -> String {
    format!("nickname-{session_id}")
}

/// Read the daemon-assigned nickname the shim mirrored for `session_id` (first
/// existing config-dir candidate). `None` → the caller (statusline) falls back
/// to the deterministic `marshal_entities::nickname`. This is why the
/// statusline shows the SAME handle peers address even when the daemon salted
/// this session's nickname on a collision.
pub fn read_assigned_nickname(session_id: &str) -> Option<String> {
    for path in config_file_candidates(&nickname_file_name(session_id)) {
        if let Ok(contents) = std::fs::read_to_string(&path) {
            let line = contents.lines().next().unwrap_or("").trim();
            if !line.is_empty() {
                return Some(line.to_string());
            }
        }
    }
    None
}

/// Mirror `nickname` for `session_id` to the first writable config-dir
/// candidate. Best-effort: a failure just leaves the statusline on its
/// deterministic fallback.
pub fn write_assigned_nickname(session_id: &str, nickname: &str) {
    let Some(path) = config_file_candidates(&nickname_file_name(session_id))
        .into_iter()
        .next()
    else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, nickname);
}

#[cfg(unix)]
pub fn config_file_candidates(filename: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        out.push(std::path::PathBuf::from(xdg).join("marshal").join(filename));
    }
    if let Some(home) = std::env::var_os("HOME") {
        out.push(
            std::path::PathBuf::from(home)
                .join(".config")
                .join("marshal")
                .join(filename),
        );
    }
    out
}

#[cfg(windows)]
pub fn config_file_candidates(filename: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        out.push(
            std::path::PathBuf::from(appdata)
                .join("marshal")
                .join(filename),
        );
    }
    if let Some(pd) = std::env::var_os("PROGRAMDATA") {
        out.push(std::path::PathBuf::from(pd).join("marshal").join(filename));
    }
    out
}

#[cfg(not(any(unix, windows)))]
pub fn config_file_candidates(_filename: &str) -> Vec<std::path::PathBuf> {
    Vec::new()
}

pub fn init_logging() {
    let mut b = env_logger::Builder::from_default_env();
    if std::env::var("RUST_LOG").is_err() {
        b.filter_level(log::LevelFilter::Info);
    }
    b.target(env_logger::Target::Stderr).init();
}

/// Wait for a `send_command` Cell to settle.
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
