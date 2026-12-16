use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::axi::{AXI_KEY, SpawnExec};
use crate::config::{Env, load_config, process_env, resolve_identity, resolve_state_dir};
use crate::install::{InstallOptions, install_service};
use crate::link::{Link, MykoLink};
use crate::mcp::McpServer;
use crate::service::{Service, ServiceDeps};
use crate::statusfile::{is_ready, not_ready_reason, process_alive, read_status};

const USAGE: &str = "marshal-infinitary: the Infinitary first mate as a Marshal session

  marshal-infinitary run                          run the service (what the unit starts)
  marshal-infinitary mcp                          stdio MCP server for the first mate
  marshal-infinitary install-service --daemon <ws://host:port>
                                                  write and start the systemd user unit or launchd agent
  marshal-infinitary status [--wait <seconds>]    exit 0 only when Marshal and Infinitary are both connected

Settings are environment variables (MARSHAL_DAEMON_ADDRESS, MARSHAL_INFINITARY_OPERATOR,
MARSHAL_INFINITARY_SESSION_ID, MARSHAL_INFINITARY_STATE_DIR, MARSHAL_INTAKE).
";

#[derive(Clone)]
pub struct Io {
    pub out: Arc<dyn Fn(&str) + Send + Sync>,
    pub err: Arc<dyn Fn(&str) + Send + Sync>,
    pub env: Env,
}

pub fn process_io() -> Io {
    Io {
        out: Arc::new(|text| {
            use std::io::Write as _;
            let _ = std::io::stdout().write_all(text.as_bytes());
            let _ = std::io::stdout().flush();
        }),
        err: Arc::new(|text| eprint!("{text}")),
        env: process_env(),
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    if let Some(i) = args.iter().position(|a| a == name) {
        return args.get(i + 1).cloned();
    }
    args.iter()
        .find_map(|a| a.strip_prefix(&format!("{name}=")).map(str::to_string))
}

pub async fn main(argv: Vec<String>, io: Io) -> i32 {
    let (command, rest) = match argv.split_first() {
        Some((command, rest)) => (Some(command.as_str()), rest),
        None => (None, &[][..]),
    };
    let outcome = match command {
        Some("run") => run_service(rest, &io).await,
        Some("mcp") => run_mcp(rest, &io).await,
        Some("install-service") => install_command(rest, &io),
        Some("status") => status_command(rest, &io).await,
        Some("--version" | "-V" | "-v") => {
            (io.out)(&format!(
                "marshal-infinitary {}\n",
                env!("CARGO_PKG_VERSION")
            ));
            Ok(0)
        }
        Some("--help" | "-h" | "help") => {
            (io.out)(USAGE);
            Ok(0)
        }
        None => {
            (io.out)(USAGE);
            Ok(2)
        }
        Some(other) => {
            (io.err)(&format!("unknown command {other}\n\n{USAGE}"));
            Ok(2)
        }
    };
    match outcome {
        Ok(code) => code,
        Err(error) => {
            (io.err)(&format!("marshal-infinitary: {error:#}\n"));
            1
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            return std::future::pending().await;
        };
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn run_service(args: &[String], io: &Io) -> Result<i32> {
    if io.env.get(AXI_KEY).is_some_and(|v| !v.is_empty()) {
        bail!(
            "{AXI_KEY} is set: this is a crewmate's shell, and Infinitary's command door would refuse the service. Start it from the unit install-service writes."
        );
    }
    let cfg = load_config(&io.env, flag(args, "--daemon").as_deref(), true)?;
    let announce = format!(
        "marshal-infinitary: session {} for operator {} on {}\n",
        cfg.session_id, cfg.operator, cfg.address
    );
    let err = Arc::clone(&io.err);
    let service = Service::new(ServiceDeps {
        link: Arc::new(MykoLink::new(&cfg.address)),
        exec: Arc::new(SpawnExec),
        timing: None,
        now: None,
        log: Some(Arc::new(move |line| err(&format!("{line}\n")))),
        cfg,
    })?;
    service.start();
    (io.err)(&announce);
    shutdown_signal().await;
    service.stop();
    Ok(0)
}

async fn run_mcp(args: &[String], io: &Io) -> Result<i32> {
    let cfg = load_config(&io.env, flag(args, "--daemon").as_deref(), false)?;
    let link = Arc::new(MykoLink::new(&cfg.address));
    link.start();
    let state_dir = resolve_state_dir(&io.env);
    let env = io.env.clone();
    let server = McpServer::new(Arc::clone(&link), cfg.session_id, cfg.install_id)
        .with_identity_source(Box::new(move || {
            resolve_identity(&state_dir, &env, false)
                .ok()
                .map(|i| (i.session_id, i.install_id))
        }));
    tokio::select! {
        served = server.serve_stdio() => served.context("serving MCP on stdio")?,
        _ = shutdown_signal() => {}
    }
    link.stop();
    Ok(0)
}

fn install_command(args: &[String], io: &Io) -> Result<i32> {
    let daemon = flag(args, "--daemon")
        .or_else(|| io.env.get("MARSHAL_DAEMON_ADDRESS").cloned())
        .unwrap_or_default();
    // Created here too, so the MCP process can resolve the same session id before the service's first start.
    let identity = resolve_identity(&resolve_state_dir(&io.env), &io.env, true)?;
    let env = io.env.clone();
    let run = |file: &str, args: &[String]| match std::process::Command::new(file)
        .args(args)
        .envs(&env)
        .output()
    {
        Ok(o) => (
            o.status.code(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        ),
        Err(error) => (None, error.to_string()),
    };
    #[cfg(unix)]
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid = 0;
    let result = install_service(&InstallOptions {
        daemon,
        platform: std::env::consts::OS.to_string(),
        uid,
        exe: std::env::current_exe().context("finding this program's own path")?,
        env: io.env.clone(),
        exec: &run,
    })?;
    for warning in &result.warnings {
        (io.err)(&format!("warning: {warning}\n"));
    }
    (io.out)(&format!(
        "installed {} (session {})\n",
        result.unit_path.display(),
        identity.session_id
    ));
    (io.out)("started; check it with: marshal-infinitary status --wait 30\n");
    Ok(0)
}

async fn status_command(args: &[String], io: &Io) -> Result<i32> {
    let seconds = match flag(args, "--wait") {
        None => 0.0,
        Some(raw) => raw
            .parse::<f64>()
            .ok()
            .filter(|s| s.is_finite() && *s >= 0.0)
            .context("--wait takes a number of seconds")?,
    };
    let state_dir = resolve_state_dir(&io.env);
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(seconds);
    loop {
        let read = read_status(&state_dir, crate::now_ms());
        if is_ready(&read, process_alive) {
            (io.out)("ok: marshal connected, session registered, infinitary connected\n");
            return Ok(0);
        }
        if tokio::time::Instant::now() >= deadline {
            (io.out)(&format!("{}\n", not_ready_reason(&read)));
            return Ok(1);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::statusfile::{StatusFile, write_status};
    use std::sync::Mutex;

    fn io_with(env: &[(&str, &str)]) -> (Io, Arc<Mutex<String>>, Arc<Mutex<String>>) {
        let (out, err) = (
            Arc::new(Mutex::new(String::new())),
            Arc::new(Mutex::new(String::new())),
        );
        let (o, e) = (Arc::clone(&out), Arc::clone(&err));
        let io = Io {
            out: Arc::new(move |t| o.lock().unwrap().push_str(t)),
            err: Arc::new(move |t| e.lock().unwrap().push_str(t)),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };
        (io, out, err)
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn run_and_install_service_refuse_a_crewmates_shell() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_str().unwrap();
        for command in ["run", "install-service"] {
            let (io, _, err) = io_with(&[
                (AXI_KEY, "k"),
                ("MARSHAL_DAEMON_ADDRESS", "ws://x:1"),
                ("MARSHAL_INFINITARY_STATE_DIR", state),
                ("HOME", state),
            ]);
            assert_eq!(main(args(&[command]), io).await, 1, "{command}");
            assert!(
                err.lock().unwrap().contains("crewmate's shell"),
                "{command}"
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_subcommand_exits_2_and_no_subcommand_prints_usage() {
        let (io, _, err) = io_with(&[]);
        assert_eq!(main(args(&["frobnicate"]), io).await, 2);
        assert!(err.lock().unwrap().contains("unknown command frobnicate"));
        let (io, out, _) = io_with(&[]);
        assert_eq!(main(vec![], io).await, 2);
        assert!(out.lock().unwrap().contains("marshal-infinitary run"));
        let (io, out, _) = io_with(&[]);
        assert_eq!(main(args(&["--version"]), io).await, 0);
        assert!(out.lock().unwrap().starts_with("marshal-infinitary "));
    }

    #[tokio::test]
    async fn status_wait_exits_0_once_a_live_service_reports_both_sides_connected_and_1_otherwise()
    {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_str().unwrap();
        let (io, out, _) = io_with(&[("MARSHAL_INFINITARY_STATE_DIR", state)]);
        assert_eq!(main(args(&["status"]), io.clone()).await, 1);
        assert!(out.lock().unwrap().contains("not running"));

        let status = StatusFile {
            pid: std::process::id(),
            updated_at: crate::now_ms(),
            marshal: true,
            infinitary: true,
            registered: true,
            session_id: "s".into(),
            ..Default::default()
        };
        write_status(dir.path(), &status).unwrap();
        assert_eq!(main(args(&["status", "--wait", "5"]), io.clone()).await, 0);

        write_status(
            dir.path(),
            &StatusFile {
                infinitary: false,
                detail: Some("closed: Infinitary is not running".into()),
                ..status
            },
        )
        .unwrap();
        assert_eq!(main(args(&["status"]), io.clone()).await, 1);
        assert!(
            out.lock()
                .unwrap()
                .contains("infinitary not connected (closed: Infinitary is not running)")
        );
        assert_eq!(main(args(&["status", "--wait", "soon"]), io).await, 1);
    }

    #[tokio::test]
    async fn status_wait_picks_up_a_service_that_comes_up_during_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_path_buf();
        let (io, _, _) = io_with(&[("MARSHAL_INFINITARY_STATE_DIR", state.to_str().unwrap())]);
        let writer = tokio::spawn({
            let state = state.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(700)).await;
                let status = StatusFile {
                    pid: std::process::id(),
                    updated_at: crate::now_ms(),
                    marshal: true,
                    infinitary: true,
                    registered: true,
                    session_id: "s".into(),
                    ..Default::default()
                };
                write_status(&state, &status).unwrap();
            }
        });
        assert_eq!(main(args(&["status", "--wait", "10"]), io).await, 0);
        writer.await.unwrap();
    }

    #[test]
    fn flags_take_a_space_or_an_equals() {
        assert_eq!(
            flag(&args(&["--daemon", "ws://a:1"]), "--daemon").as_deref(),
            Some("ws://a:1")
        );
        assert_eq!(
            flag(&args(&["--daemon=ws://b:2"]), "--daemon").as_deref(),
            Some("ws://b:2")
        );
        assert_eq!(flag(&args(&["--other", "x"]), "--daemon"), None);
    }
}
