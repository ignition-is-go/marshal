//! `marshal-infinitary install-service`: writes the per-user unit (systemd on
//! Linux, launchd on a Mac) that runs `marshal-infinitary run`, and starts it.
//! It must be run by the person, never from a crewmate's shell: Infinitary's
//! command door refuses any program Infinitary started, so a service started
//! from a crew shell could never reach `infinitary-axi`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::axi::AXI_KEY;
use crate::config::{Env, home_dir};

pub const UNIT_NAME: &str = "marshal-infinitary.service";
pub const LAUNCHD_LABEL: &str = "rocks.lucid.marshal-infinitary";

/// Runs a program and returns its exit code and combined output.
pub type RunCommand<'a> = &'a dyn Fn(&str, &[String]) -> (Option<i32>, String);

pub struct InstallOptions<'a> {
    pub daemon: String,
    /// `std::env::consts::OS` spelling: "linux", "macos", ...
    pub platform: String,
    pub uid: u32,
    pub exe: PathBuf,
    pub env: Env,
    pub exec: RunCommand<'a>,
}

#[derive(Debug)]
pub struct InstallResult {
    pub unit_path: PathBuf,
    pub steps: Vec<String>,
    pub warnings: Vec<String>,
}

/// The environment the service is given: only what it reads, never a key.
pub fn service_environment(daemon: &str, env: &Env, axi: &str) -> BTreeMap<String, String> {
    let value = |key: &str| {
        env.get(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let mut out = BTreeMap::from([
        ("MARSHAL_DAEMON_ADDRESS".to_string(), daemon.to_string()),
        ("MARSHAL_INFINITARY_AXI".to_string(), axi.to_string()),
        (
            "PATH".to_string(),
            env.get("PATH")
                .cloned()
                .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into()),
        ),
    ]);
    for key in [
        "MARSHAL_INFINITARY_OPERATOR",
        "MARSHAL_OPERATOR",
        "MARSHAL_INTAKE",
        "MARSHAL_INFINITARY_SESSION_ID",
        "MARSHAL_INFINITARY_STATE_DIR",
        "INFINITARY_DATA",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
    ] {
        if let Some(v) = value(key) {
            out.insert(key.to_string(), v);
        }
    }
    if !out.contains_key("MARSHAL_INFINITARY_OPERATOR")
        && !out.contains_key("MARSHAL_OPERATOR")
        && let Some(user) = value("USER").or_else(|| value("USERNAME"))
    {
        out.insert("MARSHAL_INFINITARY_OPERATOR".into(), user);
    }
    out
}

pub fn find_on_path(name: &str, path: Option<&str>) -> Option<PathBuf> {
    std::env::split_paths(path.unwrap_or(""))
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.join(name))
        .find(|c| is_executable(c))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn systemd_quote(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$")
    )
}

pub fn render_systemd_unit(exe: &Path, env: &BTreeMap<String, String>) -> String {
    let mut lines = vec![
        "[Unit]".to_string(),
        "Description=Marshal session for the Infinitary first mate".into(),
        "After=network-online.target".into(),
        String::new(),
        "[Service]".into(),
        "Type=simple".into(),
        format!(
            "ExecStart={} run",
            systemd_quote(&exe.display().to_string())
        ),
    ];
    lines.extend(
        env.iter()
            .map(|(k, v)| format!("Environment={}", systemd_quote(&format!("{k}={v}")))),
    );
    lines.extend(
        [
            "Restart=always",
            "RestartSec=5",
            "",
            "[Install]",
            "WantedBy=default.target",
            "",
        ]
        .map(String::from),
    );
    lines.join("\n")
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn render_launchd_plist(exe: &Path, env: &BTreeMap<String, String>, log_path: &Path) -> String {
    let mut lines = vec![
        r#"<?xml version="1.0" encoding="UTF-8"?>"#.to_string(),
        r#"<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">"#.into(),
        r#"<plist version="1.0">"#.into(),
        "<dict>".into(),
        format!("  <key>Label</key><string>{LAUNCHD_LABEL}</string>"),
        "  <key>ProgramArguments</key>".into(),
        format!("  <array><string>{}</string><string>run</string></array>", xml(&exe.display().to_string())),
        "  <key>EnvironmentVariables</key>".into(),
        "  <dict>".into(),
    ];
    lines.extend(
        env.iter()
            .map(|(k, v)| format!("    <key>{}</key><string>{}</string>", xml(k), xml(v))),
    );
    lines.extend([
        "  </dict>".to_string(),
        "  <key>RunAtLoad</key><true/>".into(),
        "  <key>KeepAlive</key><true/>".into(),
        "  <key>ThrottleInterval</key><integer>5</integer>".into(),
        format!(
            "  <key>StandardOutPath</key><string>{}</string>",
            xml(&log_path.display().to_string())
        ),
        format!(
            "  <key>StandardErrorPath</key><string>{}</string>",
            xml(&log_path.display().to_string())
        ),
        "</dict>".into(),
        "</plist>".into(),
        String::new(),
    ]);
    lines.join("\n")
}

pub fn install_service(opts: &InstallOptions) -> Result<InstallResult> {
    if opts.env.get(AXI_KEY).is_some_and(|v| !v.is_empty()) {
        bail!(
            "this shell carries {AXI_KEY}, so it is a crewmate's shell; Infinitary's command door refuses a service started from it. Run install-service from your own terminal."
        );
    }
    let daemon = opts.daemon.trim();
    if daemon.is_empty() {
        bail!("install-service needs --daemon <address>, for example ws://marshal.example:6155");
    }
    if !(daemon.starts_with("ws://") || daemon.starts_with("wss://")) {
        bail!("--daemon must be a ws:// or wss:// address, got {daemon}");
    }

    let mut warnings = Vec::new();
    let axi_path = find_on_path("infinitary-axi", opts.env.get("PATH").map(String::as_str));
    if axi_path.is_none() {
        warnings.push("infinitary-axi was not found on PATH; the service will report Infinitary as not connected until it is.".to_string());
    }
    let axi = axi_path.map_or("infinitary-axi".to_string(), |p| p.display().to_string());
    let env = service_environment(daemon, &opts.env, &axi);
    let exe =
        fs::canonicalize(&opts.exe).with_context(|| format!("resolving {}", opts.exe.display()))?;
    let home = home_dir(&opts.env);
    let mut steps = Vec::new();
    let mut run = |file: &str, args: &[&str], required: bool| -> Result<()> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let (status, output) = (opts.exec)(file, &args);
        steps.push(format!("{file} {}", args.join(" ")));
        if required && status != Some(0) {
            bail!(
                "{file} {} failed (exit {}): {}",
                args.join(" "),
                status.map_or("none".into(), |s| s.to_string()),
                output.trim()
            );
        }
        Ok(())
    };

    match opts.platform.as_str() {
        "linux" => {
            let config = opts
                .env
                .get("XDG_CONFIG_HOME")
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));
            let dir = config.join("systemd").join("user");
            fs::create_dir_all(&dir)?;
            let unit_path = dir.join(UNIT_NAME);
            fs::write(&unit_path, render_systemd_unit(&exe, &env))?;
            run("systemctl", &["--user", "daemon-reload"], true)?;
            run("systemctl", &["--user", "enable", UNIT_NAME], true)?;
            run("systemctl", &["--user", "restart", UNIT_NAME], true)?;
            Ok(InstallResult {
                unit_path,
                steps,
                warnings,
            })
        }
        "macos" => {
            let dir = home.join("Library").join("LaunchAgents");
            fs::create_dir_all(&dir)?;
            let unit_path = dir.join(format!("{LAUNCHD_LABEL}.plist"));
            let log_dir = home.join("Library").join("Logs");
            fs::create_dir_all(&log_dir)?;
            fs::write(
                &unit_path,
                render_launchd_plist(&exe, &env, &log_dir.join("marshal-infinitary.log")),
            )?;
            let domain = format!("gui/{}", opts.uid);
            run(
                "launchctl",
                &["bootout", &format!("{domain}/{LAUNCHD_LABEL}")],
                false,
            )?;
            run(
                "launchctl",
                &["bootstrap", &domain, &unit_path.display().to_string()],
                true,
            )?;
            run(
                "launchctl",
                &["kickstart", "-k", &format!("{domain}/{LAUNCHD_LABEL}")],
                true,
            )?;
            Ok(InstallResult {
                unit_path,
                steps,
                warnings,
            })
        }
        other => bail!("install-service supports Linux (systemd) and macOS (launchd), not {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Rig {
        home: tempfile::TempDir,
        bin: tempfile::TempDir,
        exe: PathBuf,
    }

    fn rig(with_axi: bool) -> Rig {
        let (home, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let exe = bin.path().join("marshal-infinitary");
        fs::write(&exe, "#!/bin/sh\n").unwrap();
        if with_axi {
            fs::write(bin.path().join("infinitary-axi"), "#!/bin/sh\n").unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for name in ["marshal-infinitary", "infinitary-axi"] {
                let p = bin.path().join(name);
                if p.exists() {
                    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
                }
            }
        }
        Rig { home, bin, exe }
    }

    fn env_of(rig: &Rig, extra: &[(&str, &str)]) -> Env {
        let mut env = Env::from([
            ("HOME".to_string(), rig.home.path().display().to_string()),
            ("PATH".to_string(), rig.bin.path().display().to_string()),
            ("USER".to_string(), "trevor".to_string()),
        ]);
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        env
    }

    fn options<'a>(
        rig: &Rig,
        platform: &str,
        env: Env,
        exec: RunCommand<'a>,
    ) -> InstallOptions<'a> {
        InstallOptions {
            daemon: "ws://marshal.example:6155".into(),
            platform: platform.into(),
            uid: 501,
            exe: rig.exe.clone(),
            env,
            exec,
        }
    }

    #[test]
    fn on_linux_it_writes_a_user_unit_with_the_daemon_address_and_absolute_paths_then_enables_and_restarts_it()
     {
        let rig = rig(true);
        let calls = RefCell::new(Vec::<String>::new());
        let exec = |f: &str, a: &[String]| {
            calls.borrow_mut().push(format!("{f} {}", a.join(" ")));
            (Some(0), String::new())
        };
        let result = install_service(&options(&rig, "linux", env_of(&rig, &[]), &exec)).unwrap();
        let unit = fs::read_to_string(&result.unit_path).unwrap();
        let exe = fs::canonicalize(&rig.exe).unwrap();
        assert!(
            result
                .unit_path
                .ends_with(".config/systemd/user/marshal-infinitary.service")
        );
        assert!(unit.contains(&format!("ExecStart=\"{}\" run", exe.display())));
        assert!(unit.contains("Environment=\"MARSHAL_DAEMON_ADDRESS=ws://marshal.example:6155\""));
        assert!(unit.contains(&format!(
            "Environment=\"MARSHAL_INFINITARY_AXI={}\"",
            rig.bin.path().join("infinitary-axi").display()
        )));
        assert!(unit.contains("Environment=\"MARSHAL_INFINITARY_OPERATOR=trevor\""));
        assert!(unit.contains("Restart=always"));
        assert_eq!(
            *calls.borrow(),
            [
                "systemctl --user daemon-reload",
                "systemctl --user enable marshal-infinitary.service",
                "systemctl --user restart marshal-infinitary.service"
            ]
        );
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn the_state_folder_the_shell_would_use_is_carried_into_the_unit_so_status_reads_the_file_the_service_writes()
     {
        let rig = rig(true);
        let env = env_of(
            &rig,
            &[
                ("MARSHAL_INFINITARY_STATE_DIR", "/srv/mi-state"),
                ("MARSHAL_INTAKE", "auto"),
            ],
        );
        let exec = |_: &str, _: &[String]| (Some(0), String::new());
        let unit = fs::read_to_string(
            install_service(&options(&rig, "linux", env, &exec))
                .unwrap()
                .unit_path,
        )
        .unwrap();
        assert!(unit.contains("Environment=\"MARSHAL_INFINITARY_STATE_DIR=/srv/mi-state\""));
        assert!(unit.contains("Environment=\"MARSHAL_INTAKE=auto\""));
    }

    #[test]
    fn a_shell_carrying_the_crewmate_key_is_refused_before_anything_is_written() {
        let rig = rig(true);
        let ran = RefCell::new(0);
        let exec = |_: &str, _: &[String]| {
            *ran.borrow_mut() += 1;
            (Some(0), String::new())
        };
        let env = env_of(&rig, &[(AXI_KEY, "secret")]);
        let error = install_service(&options(&rig, "linux", env, &exec)).unwrap_err();
        assert!(error.to_string().contains("crewmate's shell"));
        assert_eq!(*ran.borrow(), 0);
        assert!(!rig.home.path().join(".config").exists());
    }

    #[test]
    fn an_address_that_is_not_a_ws_url_or_none_is_refused() {
        let rig = rig(true);
        let exec = |_: &str, _: &[String]| (Some(0), String::new());
        for bad in ["", "  ", "http://x:1", "marshal.example:6155"] {
            let mut opts = options(&rig, "linux", env_of(&rig, &[]), &exec);
            opts.daemon = bad.into();
            assert!(install_service(&opts).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_failing_systemctl_call_fails_the_install_with_its_output() {
        let rig = rig(true);
        let exec = |_: &str, a: &[String]| {
            if a.contains(&"enable".to_string()) {
                (Some(1), "Failed to connect to bus".to_string())
            } else {
                (Some(0), String::new())
            }
        };
        let error = install_service(&options(&rig, "linux", env_of(&rig, &[]), &exec))
            .unwrap_err()
            .to_string();
        assert!(error.contains("enable") && error.contains("Failed to connect to bus"));
    }

    #[test]
    fn without_infinitary_axi_on_path_it_installs_and_warns() {
        let rig = rig(false);
        let exec = |_: &str, _: &[String]| (Some(0), String::new());
        let result = install_service(&options(&rig, "linux", env_of(&rig, &[]), &exec)).unwrap();
        assert_eq!(result.warnings.len(), 1);
        assert!(
            fs::read_to_string(result.unit_path)
                .unwrap()
                .contains("MARSHAL_INFINITARY_AXI=infinitary-axi\"")
        );
    }

    #[test]
    fn on_a_mac_it_writes_a_launchd_agent_and_bootstraps_it() {
        let rig = rig(true);
        let calls = RefCell::new(Vec::<String>::new());
        let exec = |f: &str, a: &[String]| {
            calls.borrow_mut().push(format!("{f} {}", a.join(" ")));
            (Some(0), String::new())
        };
        let result = install_service(&options(&rig, "macos", env_of(&rig, &[]), &exec)).unwrap();
        let plist = fs::read_to_string(&result.unit_path).unwrap();
        assert!(
            result
                .unit_path
                .ends_with("Library/LaunchAgents/rocks.lucid.marshal-infinitary.plist")
        );
        assert!(plist.contains("<key>Label</key><string>rocks.lucid.marshal-infinitary</string>"));
        assert!(
            plist.contains("<string>run</string>") && plist.contains("<key>KeepAlive</key><true/>")
        );
        assert!(plist.contains(
            "<key>MARSHAL_DAEMON_ADDRESS</key><string>ws://marshal.example:6155</string>"
        ));
        let calls = calls.borrow();
        assert_eq!(
            calls[0],
            "launchctl bootout gui/501/rocks.lucid.marshal-infinitary"
        );
        assert!(
            calls[1].starts_with("launchctl bootstrap gui/501 ") && calls[1].ends_with(".plist")
        );
        assert_eq!(
            calls[2],
            "launchctl kickstart -k gui/501/rocks.lucid.marshal-infinitary"
        );
    }

    #[test]
    fn a_value_with_a_quote_a_percent_or_a_dollar_sign_cannot_break_out_of_the_unit_line() {
        let env = BTreeMap::from([(
            "MARSHAL_INFINITARY_OPERATOR".to_string(),
            "a\"b%h$HOME\\".to_string(),
        )]);
        let unit = render_systemd_unit(Path::new("/bin/mi"), &env);
        assert!(unit.contains(r#"Environment="MARSHAL_INFINITARY_OPERATOR=a\"b%%h$$HOME\\""#));
    }

    #[test]
    fn other_platforms_are_refused() {
        let rig = rig(true);
        let exec = |_: &str, _: &[String]| (Some(0), String::new());
        assert!(
            install_service(&options(&rig, "windows", env_of(&rig, &[]), &exec))
                .unwrap_err()
                .to_string()
                .contains("not windows")
        );
    }
}
