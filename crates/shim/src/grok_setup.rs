//! `marshal-shim grok-setup` wires Marshal into Grok and into Cursor.
//!
//! Grok delivers hook `additionalContext` on tool and stop events, and drops
//! it on `UserPromptSubmit`. This command therefore installs:
//!
//! * a managed `[mcp_servers.marshal]` block in the Grok config, with
//!   `MARSHAL_HARNESS=grok` so tools address the hook session via `asSession`;
//! * `hooks/marshal.json` for `PreToolUse`, `PostToolUse`, and `Stop`;
//! * the same MCP server in Cursor's `mcp.json`;
//! * Cursor `hooks.json` matcher groups when that file is not already present.
//!   Grok loads those groups. An existing Cursor hooks file is left untouched.
//!
//! Idle mail does not arrive through a hook. The injected `<marshal_session>`
//! block tells the session to arm `marshal-shim watch <id>` under Grok's
//! monitor tool.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

const CFG_BEGIN: &str = "# >>> marshal (managed by marshal-shim grok-setup) >>>";
const CFG_END: &str = "# <<< marshal (managed by marshal-shim grok-setup) <<<";

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let mut daemon: Option<String> = None;
    let mut grok_home_override: Option<String> = None;
    let mut cursor_home_override: Option<String> = None;
    let mut no_install = false;
    let mut no_cursor = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--daemon" => daemon = it.next().cloned(),
            "--grok-home" => grok_home_override = it.next().cloned(),
            "--cursor-home" => cursor_home_override = it.next().cloned(),
            "--no-install" => no_install = true,
            "--no-cursor" => no_cursor = true,
            "-h" | "--help" => {
                println!(
                    "usage: marshal-shim grok-setup [--daemon ws://host:6155] [--grok-home DIR] [--cursor-home DIR] [--no-install] [--no-cursor]\n\
                     \n\
                     Writes Grok's MCP server and the tool/stop hooks that deliver Marshal mail.\n\
                     Also writes Cursor's MCP server, and Cursor hooks when hooks.json is absent.\n\
                     --no-install references this binary instead of copying it to a stable path.\n\
                     --no-cursor skips the Cursor files."
                );
                return Ok(());
            }
            other => anyhow::bail!("grok-setup: unknown argument '{other}'"),
        }
    }

    let ws = daemon
        .or_else(|| std::env::var(crate::ADDRESS_ENV).ok())
        .or_else(crate::read_address_from_config_file)
        .unwrap_or_else(|| "ws://localhost:6155".to_string());
    let hook_base = crate::codex_hook::registration_base(&ws);
    crate::codex_setup::validate_hook_base(&hook_base)?;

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
    let install_note = install.note;

    let grok_home = grok_home(grok_home_override)?;
    std::fs::create_dir_all(grok_home.join("hooks"))?;
    let config_path = grok_home.join("config.toml");
    crate::codex_setup::write_managed(
        &config_path,
        CFG_BEGIN,
        CFG_END,
        &config_block(&install.mcp, &ws),
    )?;
    let hooks_path = grok_home.join("hooks").join("marshal.json");
    std::fs::write(&hooks_path, hook_file(&exe, &hook_base)?)?;

    println!("marshal wired into Grok:");
    println!("  daemon      {ws}");
    println!("  shim        {exe}");
    if !install_note.is_empty() {
        print!("{install_note}");
    }
    println!("  config      {}", config_path.display());
    println!("  hooks       {}", hooks_path.display());

    if !no_cursor {
        match cursor_home(cursor_home_override) {
            Ok(cursor) => {
                std::fs::create_dir_all(&cursor)?;
                let mcp_path = cursor.join("mcp.json");
                write_cursor_mcp(&mcp_path, &install.mcp, &ws)?;
                println!("  cursor mcp  {}", mcp_path.display());
                let cursor_hooks = cursor.join("hooks.json");
                if cursor_hooks.exists() {
                    println!(
                        "  cursor hooks {} already exists; left unchanged",
                        cursor_hooks.display()
                    );
                } else {
                    std::fs::write(&cursor_hooks, hook_file(&exe, &hook_base)?)?;
                    println!("  cursor hooks {}", cursor_hooks.display());
                }
            }
            Err(error) => {
                println!("  cursor      skipped ({error})");
            }
        }
    }

    println!();
    println!("Restart Grok and Cursor so they load the MCP server and hooks.");
    println!(
        "Mail is injected around tool calls, and a Stop hook continues the turn when mail is waiting.\n\
         While idle, arm a persistent monitor on `marshal-shim watch <session id>`.\n\
         The session id is in the <marshal_session> block. Pass it as asSession on Marshal writes."
    );
    Ok(())
}

fn grok_home(override_dir: Option<String>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(PathBuf::from(dir));
    }
    if let Some(home) = std::env::var_os("GROK_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("cannot locate home dir (set HOME or --grok-home)"))?;
    Ok(PathBuf::from(home).join(".grok"))
}

fn cursor_home(override_dir: Option<String>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("cannot locate home dir (set HOME or --cursor-home)"))?;
    Ok(PathBuf::from(home).join(".cursor"))
}

fn config_block(exe: &str, ws: &str) -> String {
    format!(
        "[mcp_servers.marshal]\n\
         command = {exe}\n\
         env = {{ MARSHAL_HARNESS = \"grok\", MARSHAL_DAEMON_ADDRESS = {ws} }}\n",
        exe = crate::codex_setup::q(exe),
        ws = crate::codex_setup::q(ws),
    )
}

fn hook_command(exe: &str, event: &str, hook_base: &str) -> String {
    let exe = crate::codex_setup::shell_quote_executable(exe, cfg!(windows));
    let base = if hook_base.contains('[') {
        crate::codex_setup::shell_quote_executable(hook_base, cfg!(windows))
    } else {
        hook_base.to_string()
    };
    format!("{exe} grok-hook {event} {base}")
}

fn hook_file(exe: &str, hook_base: &str) -> anyhow::Result<String> {
    let event = |command_event: &str| {
        json!({
            "hooks": [{
                "type": "command",
                "command": hook_command(exe, command_event, hook_base),
                "timeout": 10
            }]
        })
    };
    let file = json!({
        "hooks": {
            "SessionStart": [event("session-start")],
            "PreToolUse": [event("pre-tool-use")],
            "PostToolUse": [event("post-tool-use")],
            "Stop": [event("stop")]
        }
    });
    Ok(serde_json::to_string_pretty(&file)? + "\n")
}

fn write_cursor_mcp(path: &Path, exe: &str, ws: &str) -> anyhow::Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let mut root: Value = if existing.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&existing).map_err(|error| {
            anyhow::anyhow!(
                "cursor MCP config {} is not JSON ({error}); left unchanged",
                path.display()
            )
        })?
    };
    if !root.is_object() {
        anyhow::bail!(
            "cursor MCP config {} is not a JSON object; left unchanged",
            path.display()
        );
    }
    let servers = root
        .as_object_mut()
        .unwrap()
        .entry("mcpServers")
        .or_insert_with(|| json!({}));
    if !servers.is_object() {
        anyhow::bail!(
            "cursor MCP config {} has a non-object mcpServers; left unchanged",
            path.display()
        );
    }
    servers.as_object_mut().unwrap().insert(
        "marshal".into(),
        json!({
            "command": exe,
            "env": {
                "MARSHAL_HARNESS": "grok",
                "MARSHAL_DAEMON_ADDRESS": ws
            }
        }),
    );
    std::fs::write(path, serde_json::to_string_pretty(&root)? + "\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_writes_grok_hooks_and_merges_cursor_mcp() {
        let root = std::env::temp_dir().join(format!(
            "marshal-grok-setup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let grok = root.join("grok");
        let cursor = root.join("cursor");
        std::fs::create_dir_all(&cursor).unwrap();
        std::fs::write(
            cursor.join("mcp.json"),
            "{\n  \"mcpServers\": {\n    \"other\": { \"command\": \"other\" }\n  }\n}\n",
        )
        .unwrap();
        let cursor_hooks = cursor.join("hooks.json");
        std::fs::write(&cursor_hooks, "{}\n").unwrap();

        run(&[
            "--daemon".into(),
            "ws://marshal.test:6155".into(),
            "--grok-home".into(),
            grok.display().to_string(),
            "--cursor-home".into(),
            cursor.display().to_string(),
            "--no-install".into(),
        ])
        .unwrap();

        let config = std::fs::read_to_string(grok.join("config.toml")).unwrap();
        assert!(config.contains("MARSHAL_HARNESS = \"grok\""));
        assert!(config.contains("ws://marshal.test:6155"));
        assert!(config.contains(CFG_BEGIN));
        let hook_base = crate::codex_hook::registration_base("ws://marshal.test:6155");

        let hooks: Value = serde_json::from_str(
            &std::fs::read_to_string(grok.join("hooks").join("marshal.json")).unwrap(),
        )
        .unwrap();
        for event in ["SessionStart", "PreToolUse", "PostToolUse", "Stop"] {
            let command = hooks["hooks"][event][0]["hooks"][0]["command"]
                .as_str()
                .unwrap();
            assert!(
                command.contains("grok-hook"),
                "{event} command missing grok-hook: {command}"
            );
            assert!(
                command.contains(&hook_base),
                "{event} command missing hook base {hook_base}: {command}"
            );
        }
        assert!(
            hooks["hooks"]["Stop"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("grok-hook stop")
        );
        assert!(hooks["hooks"].get("UserPromptSubmit").is_none());

        let mcp: Value =
            serde_json::from_str(&std::fs::read_to_string(cursor.join("mcp.json")).unwrap())
                .unwrap();
        assert_eq!(mcp["mcpServers"]["other"]["command"], "other");
        assert_eq!(
            mcp["mcpServers"]["marshal"]["env"]["MARSHAL_HARNESS"],
            "grok"
        );
        assert_eq!(
            mcp["mcpServers"]["marshal"]["env"]["MARSHAL_DAEMON_ADDRESS"],
            "ws://marshal.test:6155"
        );
        assert_eq!(std::fs::read_to_string(cursor_hooks).unwrap(), "{}\n");
        let _ = std::fs::remove_dir_all(root);
    }
}
