//! `marshal-shim copilot-setup` wires Marshal into GitHub Copilot CLI (`copilot`).
//!
//! Copilot CLI configuration lives in `~/.copilot/` (or `--copilot-home`).
//! This command:
//!
//! * merges a `marshal` server into `<copilot-home>/mcp-config.json`:
//!   `{ "type": "local", "command": <mcp_exe>, "args": [], "env": { "MARSHAL_DAEMON_ADDRESS": <ws>, "MARSHAL_HARNESS": "copilot" } }`,
//!   preserving any existing MCP servers;
//! * writes `<copilot-home>/hooks/marshal.json` with version 1 schema registering
//!   `sessionStart`, `userPromptSubmitted`, `postToolUse`, and `sessionEnd`.
//!
//! Non-object JSON in `mcp-config.json` is rejected and left unchanged.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let mut daemon: Option<String> = None;
    let mut copilot_home_override: Option<String> = None;
    let mut no_install = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--daemon" => daemon = it.next().cloned(),
            "--copilot-home" => copilot_home_override = it.next().cloned(),
            "--no-install" => no_install = true,
            "-h" | "--help" => {
                println!(
                    "usage: marshal-shim copilot-setup [--daemon ws://host:6155] [--copilot-home DIR] [--no-install]\n\
                     \n\
                     Writes GitHub Copilot CLI's Marshal MCP configuration and hooks that deliver\n\
                     Marshal mail.\n\
                     --copilot-home is Copilot's home (default ~/.copilot).\n\
                     --no-install references this binary instead of copying it to a stable path."
                );
                return Ok(());
            }
            other => anyhow::bail!("copilot-setup: unknown argument '{other}'"),
        }
    }

    let ws = daemon
        .or_else(|| std::env::var(crate::ADDRESS_ENV).ok())
        .or_else(crate::read_address_from_config_file)
        .unwrap_or_else(|| "ws://localhost:6155".to_string());
    let hook_base = crate::codex_hook::registration_base(&ws);
    crate::codex_setup::validate_hook_base(&hook_base)?;

    let home = copilot_home(copilot_home_override)?;
    let hooks_dir = home.join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;
    let mcp_path = home.join("mcp-config.json");
    let hooks_path = hooks_dir.join("marshal.json");

    // Check mcp-config.json before installing
    read_object(&mcp_path)?;

    let src_exe = std::env::current_exe()?;
    #[cfg(windows)]
    let _install_lock = if no_install {
        None
    } else {
        Some(crate::codex_setup::lock_windows_install(
            &crate::codex_setup::install_dir()?,
        )?)
    };
    let install = if no_install {
        crate::codex_setup::InstalledShim::at(&src_exe, String::new())
    } else {
        crate::codex_setup::install_self(&src_exe)?
    };
    let exe = install.launcher;

    merge_copilot_mcp(&mcp_path, &install.mcp, &ws)?;
    write_copilot_hooks(&hooks_path, &exe, &hook_base)?;

    println!("marshal wired into GitHub Copilot CLI:");
    println!("  daemon      {ws}");
    println!("  shim        {exe}");
    if !install.note.is_empty() {
        print!("{}", install.note);
    }
    println!("  mcp         {}", mcp_path.display());
    println!("  hooks       {}", hooks_path.display());
    println!();
    println!("Restart Copilot CLI so it loads the MCP server and hooks.");
    Ok(())
}

fn copilot_home(override_dir: Option<String>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(PathBuf::from(dir));
    }
    if let Some(home) = std::env::var_os("COPILOT_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("cannot locate home dir (set HOME or --copilot-home)"))?;
    Ok(PathBuf::from(home).join(".copilot"))
}

fn hook_command(exe: &str, event: &str, hook_base: &str) -> String {
    let exe = crate::codex_setup::shell_quote_executable(exe, cfg!(windows));
    let base = if hook_base.contains('[') {
        crate::codex_setup::shell_quote_executable(hook_base, cfg!(windows))
    } else {
        hook_base.to_string()
    };
    format!("{exe} copilot-hook {event} {base}")
}

fn read_object(path: &Path) -> anyhow::Result<serde_json::Map<String, Value>> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => anyhow::bail!(
            "copilot config {} could not be read ({error}); left unchanged",
            path.display()
        ),
    };
    if existing.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_str(&existing) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => anyhow::bail!(
            "copilot config {} is not a JSON object; left unchanged",
            path.display()
        ),
        Err(error) => anyhow::bail!(
            "copilot config {} is not JSON ({error}); left unchanged",
            path.display()
        ),
    }
}

fn merge_copilot_mcp(path: &Path, mcp_exe: &str, ws: &str) -> anyhow::Result<()> {
    let mut root = read_object(path)?;
    let servers = match root.entry("mcpServers").or_insert_with(|| json!({})) {
        Value::Object(obj) => obj,
        _ => anyhow::bail!(
            "copilot config {} has a non-object mcpServers; left unchanged",
            path.display()
        ),
    };
    servers.insert(
        "marshal".to_string(),
        json!({
            "type": "local",
            "command": mcp_exe,
            "args": [],
            "env": {
                "MARSHAL_DAEMON_ADDRESS": ws,
                "MARSHAL_HARNESS": "copilot"
            }
        }),
    );
    std::fs::write(
        path,
        serde_json::to_string_pretty(&Value::Object(root))? + "\n",
    )?;
    Ok(())
}

fn write_copilot_hooks(path: &Path, launcher_exe: &str, hook_base: &str) -> anyhow::Result<()> {
    let handler = |subcmd: &str| {
        json!([{
            "type": "command",
            "command": hook_command(launcher_exe, subcmd, hook_base),
            "timeout": 10000
        }])
    };
    let hooks = json!({
        "version": 1,
        "hooks": {
            "sessionStart": handler("session-start"),
            "userPromptSubmitted": handler("prompt-submit"),
            "postToolUse": handler("post-tool-use"),
            "sessionEnd": handler("stop")
        }
    });
    std::fs::write(path, serde_json::to_string_pretty(&hooks)? + "\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "marshal-copilot-setup-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn setup(home: &Path) -> anyhow::Result<()> {
        run(&[
            "--daemon".into(),
            "ws://marshal.test:6155".into(),
            "--copilot-home".into(),
            home.display().to_string(),
            "--no-install".into(),
        ])
    }

    fn json_at(path: PathBuf) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn setup_merges_mcp_config_and_writes_hooks() {
        let home = temp_home("merge");
        let mcp_path = home.join("mcp-config.json");
        std::fs::write(
            &mcp_path,
            r#"{
                "mcpServers": {
                    "existing": { "command": "my-tool" }
                }
            }"#,
        )
        .unwrap();

        setup(&home).unwrap();
        let before_mcp = std::fs::read_to_string(&mcp_path).unwrap();
        let hooks_path = home.join("hooks").join("marshal.json");
        let before_hooks = std::fs::read_to_string(&hooks_path).unwrap();

        // Idempotency: second run changes nothing
        setup(&home).unwrap();
        assert_eq!(std::fs::read_to_string(&mcp_path).unwrap(), before_mcp);
        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), before_hooks);

        let mcp_data = json_at(mcp_path);
        assert_eq!(mcp_data["mcpServers"]["existing"]["command"], "my-tool");
        assert_eq!(mcp_data["mcpServers"]["marshal"]["type"], "local");
        assert_eq!(
            mcp_data["mcpServers"]["marshal"]["env"]["MARSHAL_HARNESS"],
            "copilot"
        );
        assert_eq!(
            mcp_data["mcpServers"]["marshal"]["env"]["MARSHAL_DAEMON_ADDRESS"],
            "ws://marshal.test:6155"
        );

        let hooks_data = json_at(hooks_path);
        assert_eq!(hooks_data["version"], 1);
        assert!(
            hooks_data["hooks"]["sessionStart"][0]["command"]
                .as_str()
                .unwrap()
                .contains("copilot-hook session-start")
        );
        assert!(
            hooks_data["hooks"]["userPromptSubmitted"][0]["command"]
                .as_str()
                .unwrap()
                .contains("copilot-hook prompt-submit")
        );
        assert!(
            hooks_data["hooks"]["postToolUse"][0]["command"]
                .as_str()
                .unwrap()
                .contains("copilot-hook post-tool-use")
        );
        assert!(
            hooks_data["hooks"]["sessionEnd"][0]["command"]
                .as_str()
                .unwrap()
                .contains("copilot-hook stop")
        );

        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn setup_rejects_malformed_json_and_leaves_file_unchanged() {
        for bad in ["{ not json", "[]"] {
            let home = temp_home("refuse");
            let mcp_path = home.join("mcp-config.json");
            std::fs::write(&mcp_path, bad).unwrap();
            let error = setup(&home).unwrap_err().to_string();
            assert!(error.contains("left unchanged"), "{error}");
            assert_eq!(std::fs::read_to_string(&mcp_path).unwrap(), bad);
            assert!(!home.join("hooks").join("marshal.json").exists());
            let _ = std::fs::remove_dir_all(home);
        }
    }
}
