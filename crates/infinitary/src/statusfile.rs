use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// The service rewrites this at least every 5 s; `status` treats an older file as no service.
pub const STATUS_FRESH_MS: i64 = 20_000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusFile {
    pub pid: u32,
    pub updated_at: i64,
    pub marshal: bool,
    pub infinitary: bool,
    /// This run's own registration is the current row for the session on the Marshal server.
    pub registered: bool,
    /// Messages read but not yet handed to Infinitary.
    pub pending: usize,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

pub fn status_path(state_dir: &Path) -> PathBuf {
    state_dir.join("status.json")
}

pub fn write_status(state_dir: &Path, status: &StatusFile) -> Result<()> {
    fs::create_dir_all(state_dir)?;
    let target = status_path(state_dir);
    let temp = state_dir.join(format!("status.json.{}.tmp", std::process::id()));
    fs::write(&temp, serde_json::to_string(status)?)?;
    fs::rename(&temp, &target)?;
    Ok(())
}

#[derive(Clone, Debug)]
pub struct StatusRead {
    pub status: Option<StatusFile>,
    pub fresh: bool,
}

pub fn read_status(state_dir: &Path, now: i64) -> StatusRead {
    match fs::read_to_string(status_path(state_dir))
        .ok()
        .and_then(|t| serde_json::from_str::<StatusFile>(&t).ok())
    {
        Some(status) => {
            let fresh = now - status.updated_at <= STATUS_FRESH_MS;
            StatusRead {
                status: Some(status),
                fresh,
            }
        }
        None => StatusRead {
            status: None,
            fresh: false,
        },
    }
}

#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks whether the process exists.
    let result = unsafe { libc::kill(pid, 0) };
    // EPERM means the process exists under another user.
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
pub fn process_alive(_pid: u32) -> bool {
    true
}

/// Ready needs a service that is running now (a fresh file from an exited
/// process proves nothing) holding a current registration, with Marshal and
/// Infinitary both connected.
pub fn is_ready(read: &StatusRead, alive: impl Fn(u32) -> bool) -> bool {
    match &read.status {
        Some(s) => read.fresh && alive(s.pid) && s.marshal && s.infinitary && s.registered,
        None => false,
    }
}

/// Why the service is not ready, in the words `status` prints.
pub fn not_ready_reason(read: &StatusRead) -> String {
    match &read.status {
        Some(s) if read.fresh => format!(
            "not ready: marshal {}, session {}, infinitary {}",
            if s.marshal {
                "connected"
            } else {
                "not connected"
            },
            if s.registered {
                "registered"
            } else {
                "not registered"
            },
            if s.infinitary {
                "connected".to_string()
            } else {
                match &s.detail {
                    Some(d) => format!("not connected ({d})"),
                    None => "not connected".to_string(),
                }
            }
        ),
        _ => "not ready: the service is not running (no fresh status file)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_status(now: i64) -> StatusFile {
        StatusFile {
            pid: std::process::id(),
            updated_at: now,
            marshal: true,
            infinitary: true,
            registered: true,
            pending: 0,
            session_id: "first-mate-x".into(),
            detail: None,
        }
    }

    fn read_of(status: StatusFile, now: i64) -> StatusRead {
        let dir = tempfile::tempdir().unwrap();
        write_status(dir.path(), &status).unwrap();
        read_status(dir.path(), now)
    }

    #[test]
    fn both_connected_registered_and_fresh_from_a_live_process_is_ready() {
        assert!(is_ready(&read_of(ready_status(1_000), 1_500), |_| true));
        assert!(is_ready(
            &read_of(ready_status(1_000), 1_500),
            process_alive
        ));
    }

    #[test]
    fn infinitary_not_connected_is_not_ready_and_the_reason_names_it() {
        let mut s = ready_status(1_000);
        s.infinitary = false;
        s.detail = Some("closed: Infinitary is not running".into());
        let read = read_of(s, 1_500);
        assert!(!is_ready(&read, |_| true));
        assert_eq!(
            not_ready_reason(&read),
            "not ready: marshal connected, session registered, infinitary not connected (closed: Infinitary is not running)"
        );
    }

    #[test]
    fn marshal_not_connected_is_not_ready() {
        let mut s = ready_status(1_000);
        s.marshal = false;
        assert!(!is_ready(&read_of(s, 1_500), |_| true));
    }

    #[test]
    fn a_connected_socket_without_a_current_registration_is_not_ready() {
        let mut s = ready_status(1_000);
        s.registered = false;
        let read = read_of(s, 1_500);
        assert!(!is_ready(&read, |_| true));
        assert!(not_ready_reason(&read).contains("session not registered"));
    }

    #[test]
    fn a_recent_success_file_from_a_process_that_has_exited_is_not_ready() {
        assert!(!is_ready(&read_of(ready_status(1_000), 1_500), |_| false));
    }

    #[test]
    fn a_file_the_service_stopped_refreshing_is_no_service() {
        let read = read_of(ready_status(1_000), 1_000 + STATUS_FRESH_MS + 1);
        assert!(!read.fresh && !is_ready(&read, |_| true));
        assert!(not_ready_reason(&read).contains("not running"));
    }

    #[test]
    fn no_file_at_all_is_no_service() {
        let dir = tempfile::tempdir().unwrap();
        let read = read_status(dir.path(), 5);
        assert!(read.status.is_none() && !is_ready(&read, |_| true));
    }
}
