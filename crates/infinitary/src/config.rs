use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use marshal_entities::{HostInfo, SessionIntake};
use serde::{Deserialize, Serialize};

pub const SESSION_KIND: &str = "infinitary";

/// A snapshot of the environment, so nothing below reads process state.
pub type Env = BTreeMap<String, String>;

pub fn process_env() -> Env {
    std::env::vars().collect()
}

fn var<'a>(env: &'a Env, key: &str) -> Option<&'a str> {
    env.get(key).map(|v| v.trim()).filter(|v| !v.is_empty())
}

#[derive(Clone, Debug)]
pub struct Config {
    pub address: String,
    pub session_id: String,
    /// Stable for this install; tells this install's registration from any other writer of the same row.
    pub install_id: String,
    pub operator: String,
    pub intake: SessionIntake,
    pub state_dir: PathBuf,
    pub axi: String,
    pub host: HostInfo,
}

pub fn parse_intake(value: Option<&str>) -> Option<SessionIntake> {
    match value?.trim().to_ascii_lowercase().as_str() {
        "open" => Some(SessionIntake::Open),
        "auto" => Some(SessionIntake::Auto),
        "scoped" => Some(SessionIntake::Scoped),
        "inbox_only" | "inbox-only" => Some(SessionIntake::InboxOnly),
        "dnd" => Some(SessionIntake::Dnd),
        _ => None,
    }
}

pub fn default_state_dir(env: &Env) -> PathBuf {
    let base = var(env, "XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir(env).join(".local").join("state"));
    base.join("marshal-infinitary")
}

pub fn home_dir(env: &Env) -> PathBuf {
    var(env, "HOME")
        .or_else(|| var(env, "USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn resolve_state_dir(env: &Env) -> PathBuf {
    var(env, "MARSHAL_INFINITARY_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_state_dir(env))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub session_id: String,
    pub install_id: String,
}

fn random_hex(bytes: usize) -> String {
    let mut out = String::new();
    while out.len() < bytes * 2 {
        out.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    out.truncate(bytes * 2);
    out
}

/// The session id this install registers, kept in the state directory so the
/// service and the MCP process (and every restart) resolve the same one. It is
/// named for the computer (`first-mate-<hostname>`), so the roster says where
/// the first mate runs. Two installs on one computer share that name; the
/// install id in the registration keeps the second from consuming the first's
/// mail. `MARSHAL_INFINITARY_SESSION_ID` overrides it for an operator who wants
/// to choose.
pub fn resolve_identity(state_dir: &Path, env: &Env, create: bool) -> Result<Identity> {
    let file = state_dir.join("identity.json");
    let over = var(env, "MARSHAL_INFINITARY_SESSION_ID").map(str::to_string);
    if let Some(stored) = fs::read_to_string(&file)
        .ok()
        .and_then(|text| serde_json::from_str::<Identity>(&text).ok())
    {
        return Ok(Identity {
            session_id: over.unwrap_or(stored.session_id),
            install_id: stored.install_id,
        });
    }
    if !create {
        bail!(
            "no identity in {}: start the service once (marshal-infinitary install-service, or run) so the first mate's session id exists",
            state_dir.display()
        );
    }
    let fresh = Identity {
        session_id: over.unwrap_or_else(|| default_session_id(&detect_host().name)),
        install_id: random_hex(12),
    };
    create_private_dir(state_dir)?;
    // create_new, so two first starts cannot each write a different identity; the loser reads the winner's.
    match open_private(&file, true) {
        Ok(mut handle) => {
            handle.write_all(serde_json::to_string(&fresh)?.as_bytes())?;
            Ok(fresh)
        }
        Err(_) => resolve_identity(state_dir, env, false),
    }
}

/// `first-mate-<host>`, the host lowercased with anything but letters and digits turned into a hyphen.
pub fn default_session_id(host: &str) -> String {
    let slug: String = host
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-');
    let slug: String = slug.chars().take(40).collect();
    if slug.is_empty() || slug == "unknown" {
        format!("first-mate-{}", random_hex(3))
    } else {
        format!("first-mate-{slug}")
    }
}

pub fn create_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// A file only its owner can read: the state folder holds peer message text.
pub fn open_private(path: &Path, exclusive: bool) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true);
    if exclusive {
        options.create_new(true);
    } else {
        options.create(true).append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

pub fn load_config(env: &Env, address: Option<&str>, create_identity: bool) -> Result<Config> {
    let addr = address
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .or_else(|| var(env, "MARSHAL_DAEMON_ADDRESS"))
        .context("no Marshal address: set MARSHAL_DAEMON_ADDRESS (for example ws://marshal.example:6155)")?
        .to_string();
    let operator = [
        "MARSHAL_INFINITARY_OPERATOR",
        "MARSHAL_OPERATOR",
        "USER",
        "USERNAME",
    ]
    .iter()
    .find_map(|k| var(env, k))
    .unwrap_or("anonymous")
    .to_string();
    let state_dir = resolve_state_dir(env);
    let identity = resolve_identity(&state_dir, env, create_identity)?;
    Ok(Config {
        address: addr,
        session_id: identity.session_id,
        install_id: identity.install_id,
        operator,
        intake: parse_intake(var(env, "MARSHAL_INTAKE")).unwrap_or(SessionIntake::Open),
        state_dir,
        axi: var(env, "MARSHAL_INFINITARY_AXI")
            .unwrap_or("infinitary-axi")
            .to_string(),
        host: detect_host(),
    })
}

pub fn detect_host() -> HostInfo {
    let full = gethostname::gethostname().to_string_lossy().into_owned();
    let name = full
        .split('.')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or("unknown")
        .to_string();
    HostInfo {
        name,
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_in(dir: &Path) -> Env {
        Env::from([(
            "MARSHAL_INFINITARY_STATE_DIR".to_string(),
            dir.display().to_string(),
        )])
    }

    #[test]
    fn the_id_is_created_once_and_every_later_read_returns_the_same_one() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_in(dir.path());
        let first = resolve_identity(dir.path(), &env, true).unwrap();
        assert!(first.session_id.starts_with("first-mate-"));
        assert_eq!(resolve_identity(dir.path(), &env, true).unwrap(), first);
        assert_eq!(resolve_identity(dir.path(), &env, false).unwrap(), first);
    }

    #[test]
    fn the_id_names_the_computer_while_two_installs_still_differ_by_install_id() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ia = resolve_identity(a.path(), &env_in(a.path()), true).unwrap();
        let ib = resolve_identity(b.path(), &env_in(b.path()), true).unwrap();
        assert_eq!(
            ia.session_id,
            default_session_id(&detect_host().name),
            "a readable name, not a random one"
        );
        assert_eq!(ia.session_id, ib.session_id);
        assert_ne!(
            ia.install_id, ib.install_id,
            "the install id is what keeps one install from consuming another's mail"
        );
    }

    #[test]
    fn the_default_id_is_first_mate_and_the_lowercased_host_with_odd_characters_turned_into_hyphens()
     {
        assert_eq!(default_session_id("malcolm"), "first-mate-malcolm");
        assert_eq!(default_session_id("Build_Box 7"), "first-mate-build-box-7");
        assert!(default_session_id("unknown").starts_with("first-mate-"));
        assert_ne!(default_session_id("unknown"), "first-mate-unknown");
        assert_eq!(
            default_session_id(&"x".repeat(80)).len(),
            "first-mate-".len() + 40
        );
    }

    #[test]
    fn the_mcp_process_cannot_invent_an_id_before_the_service_has_made_one() {
        let dir = tempfile::tempdir().unwrap();
        let error = resolve_identity(dir.path(), &env_in(dir.path()), false).unwrap_err();
        assert!(error.to_string().contains("no identity"));
    }

    #[test]
    fn the_session_id_env_chooses_the_id_and_the_install_keeps_its_own_identity() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = env_in(dir.path());
        let base = resolve_identity(dir.path(), &env, true).unwrap();
        env.insert("MARSHAL_INFINITARY_SESSION_ID".into(), "chosen-id".into());
        let chosen = resolve_identity(dir.path(), &env, false).unwrap();
        assert_eq!(chosen.session_id, "chosen-id");
        assert_eq!(chosen.install_id, base.install_id);
    }

    #[test]
    fn the_operator_falls_back_from_the_service_name_to_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = env_in(dir.path());
        env.insert("MARSHAL_DAEMON_ADDRESS".into(), "ws://x:1".into());
        env.insert("USER".into(), "pat".into());
        assert_eq!(load_config(&env, None, true).unwrap().operator, "pat");
        env.insert("MARSHAL_OPERATOR".into(), "team".into());
        assert_eq!(load_config(&env, None, true).unwrap().operator, "team");
        env.insert("MARSHAL_INFINITARY_OPERATOR".into(), "first".into());
        assert_eq!(load_config(&env, None, true).unwrap().operator, "first");
    }

    #[test]
    fn a_missing_address_is_refused_and_intake_defaults_to_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = env_in(dir.path());
        assert!(load_config(&env, None, true).is_err());
        let cfg = load_config(&env, Some("ws://h:6155"), true).unwrap();
        assert_eq!(cfg.intake, SessionIntake::Open);
        env.insert("MARSHAL_INTAKE".into(), "inbox-only".into());
        assert_eq!(
            load_config(&env, Some("ws://h:6155"), true).unwrap().intake,
            SessionIntake::InboxOnly
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_identity_file_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        resolve_identity(dir.path(), &env_in(dir.path()), true).unwrap();
        let mode = fs::metadata(dir.path().join("identity.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
