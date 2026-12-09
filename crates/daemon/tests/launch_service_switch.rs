#![cfg(unix)]
//! `MARSHAL_LAUNCH_SERVICE=off` takes the launch service off the hook listener:
//! every `/launch/v1/*` path answers 404 and no backend runs, while the hooks
//! keep working. Unset (or `on`) keeps today's behaviour, and any other value
//! stops the daemon at startup instead of guessing.

use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::PermissionsExt as _;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use marshal_launch::api::{GET_LAUNCH_PATH, LAUNCH_PATH, LIST_LAUNCHES_PATH, STOP_LAUNCH_PATH};
use serde_json::json;

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_address() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

/// A daemon whose PATH holds a `marshal-launch-fixture` backend that records any call.
fn command(root: &std::path::Path, switch: Option<&str>, hooks: SocketAddr) -> Command {
    let backend = root.join("marshal-launch-fixture");
    std::fs::write(
        &backend,
        "#!/bin/sh\ntouch \"$FIXTURE/backend-ran\"\nexit 7\n",
    )
    .unwrap();
    std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(std::iter::once(root.to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_marshal-daemon"));
    command
        .env_clear()
        .env("PATH", path)
        .env("HOME", root)
        .env("FIXTURE", root)
        .env("MARSHAL_LAUNCH_STATE", root.join("state"))
        // Not loopback, so a launch would reach the fixture backend (a loopback launch
        // address is refused before any backend runs); TEST-NET-1, never dialled here.
        .env("MARSHAL_LAUNCH_ADDRESS", "ws://192.0.2.1:6155")
        .env("MARSHAL_BIND", free_address().to_string())
        .env("MARSHAL_HOOK_BIND", hooks.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(value) = switch {
        command.env("MARSHAL_LAUNCH_SERVICE", value);
    }
    command
}

async fn start(root: &std::path::Path, switch: Option<&str>) -> (Daemon, String) {
    let hooks = free_address();
    let daemon = Daemon(command(root, switch, hooks).spawn().unwrap());
    tokio::time::timeout(Duration::from_secs(8), async {
        while tokio::net::TcpStream::connect(hooks).await.is_err() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    (daemon, format!("http://{hooks}"))
}

fn start_request() -> serde_json::Value {
    json!({
        "launch_id": marshal_launch::new_agent_id(),
        "backend": "fixture",
        "name": "worker",
        "intent": {"kind": "process", "harness": "codex", "cwd": "/", "options": []},
        "check": true,
        "timeout_secs": 3,
        "first_task": "should never be delivered"
    })
}

#[tokio::test]
async fn off_answers_every_launch_path_with_404_and_runs_no_backend() {
    let root = tempfile::tempdir().unwrap();
    let (_daemon, base) = start(root.path(), Some("off")).await;
    let client = reqwest::Client::new();
    let key = json!({"launch_id": marshal_launch::new_agent_id()});
    for (path, body) in [
        (LAUNCH_PATH, start_request()),
        (GET_LAUNCH_PATH, key.clone()),
        (STOP_LAUNCH_PATH, key),
        (LIST_LAUNCHES_PATH, json!({})),
    ] {
        let response = client
            .post(format!("{base}{path}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            404,
            "{path} answered while the launch service is off"
        );
    }
    assert!(!root.path().join("backend-ran").exists(), "a backend ran");
    assert!(
        !root.path().join("state").exists(),
        "launch state was written"
    );

    // The hooks on the same listener are untouched.
    let hook = client
        .post(format!("{base}/hook/session-start"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_ne!(
        hook.status(),
        404,
        "the hook listener stopped serving hooks"
    );
}

#[tokio::test]
async fn unset_and_on_keep_the_launch_service() {
    for switch in [None, Some("on")] {
        let root = tempfile::tempdir().unwrap();
        let (_daemon, base) = start(root.path(), switch).await;
        let response = reqwest::Client::new()
            .post(format!("{base}{LIST_LAUNCHES_PATH}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "MARSHAL_LAUNCH_SERVICE={switch:?}");
        // The same start request the `off` test sends does reach the backend here,
        // so that test's "no backend ran" check can fail.
        reqwest::Client::new()
            .post(format!("{base}{LAUNCH_PATH}"))
            .json(&start_request())
            .send()
            .await
            .unwrap();
        assert!(
            root.path().join("backend-ran").exists(),
            "MARSHAL_LAUNCH_SERVICE={switch:?}: the start request never reached the backend"
        );
    }
}

#[test]
fn any_other_value_stops_the_daemon_at_startup() {
    for value in ["", "0", "false", "OFF", "disabled"] {
        let root = tempfile::tempdir().unwrap();
        let mut child = command(root.path(), Some(value), free_address())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() > Duration::from_secs(20) {
                let _ = child.kill();
                panic!("MARSHAL_LAUNCH_SERVICE={value:?} started the daemon");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            !output.status.success(),
            "MARSHAL_LAUNCH_SERVICE={value:?} exited 0"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("MARSHAL_LAUNCH_SERVICE"),
            "the error does not name the variable: {stderr}"
        );
    }
}
