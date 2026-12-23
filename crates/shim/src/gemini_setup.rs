//! `marshal-shim gemini-setup` wires Marshal into the Gemini CLI (`gemini`).
//!
//! Gemini CLI reads configuration from `~/.gemini/settings.json` (or `$GEMINI_CLI_HOME/.gemini/settings.json`).
//! This command:
//!
//! * merges a `marshal` server into `mcpServers`, with `MARSHAL_HARNESS=gemini`
//!   and `MARSHAL_DAEMON_ADDRESS=<ws>`;
//! * merges managed Marshal hook entries into `hooks` for:
//!   - `SessionStart` (matcher: "") -> `marshal-shim gemini-hook session-start`
//!   - `BeforeAgent` (matcher: "") -> `marshal-shim gemini-hook prompt-submit`
//!   - `AfterTool` (matcher: "*") -> `marshal-shim gemini-hook post-tool-use`
//!   - `AfterAgent` (matcher: "") -> `marshal-shim gemini-hook stop`
//!
//! Any existing user settings, other MCP servers, and non-Marshal hook groups are preserved.
//! Malformed or non-object JSON is left untouched with an error.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let mut daemon: Option<String> = None;
    let mut gemini_home_override: Option<String> = None;
    let mut no_install = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--daemon" => daemon = it.next().cloned(),
            "--gemini-home" => gemini_home_override = it.next().cloned(),
            "--no-install" => no_install = true,
            "-h" | "--help" => {
                println!(
                    "usage: marshal-shim gemini-setup [--daemon ws://host:6155] [--gemini-home DIR] [--no-install]\n\
                     \n\
                     Writes the Gemini CLI's Marshal MCP server and hooks that deliver\n\
                     Marshal mail.\n\
                     --gemini-home is Gemini's home (default ~/.gemini); settings go in settings.json.\n\
                     --no-install references this binary instead of copying it to a stable path."
                );
                return Ok(());
            }
            other => anyhow::bail!("gemini-setup: unknown argument '{other}'"),
        }
    }

    let ws = daemon
        .or_else(|| std::env::var(crate::ADDRESS_ENV).ok())
        .or_else(crate::read_address_from_config_file)
        .unwrap_or_else(|| "ws://localhost:6155".to_string());
    let hook_base = crate::codex_hook::registration_base(&ws);
    crate::codex_setup::validate_hook_base(&hook_base)?;

    let home = gemini_home(gemini_home_override)?;
    std::fs::create_dir_all(&home)?;
    let settings_path = home.join("settings.json");
    // Verify file can be read and is an object before installing or writing anything.
    read_object(&settings_path)?;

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

    merge_gemini_settings(&settings_path, &install.mcp, &exe, &ws, &hook_base)?;

    println!("marshal wired into Gemini CLI:");
    println!("  daemon      {ws}");
    println!("  shim        {exe}");
    if !install.note.is_empty() {
        print!("{}", install.note);
    }
    println!("  settings    {}", settings_path.display());
    println!();
    println!("Restart Gemini CLI so it loads the MCP server and hooks.");
    Ok(())
}

fn gemini_home(override_dir: Option<String>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(PathBuf::from(dir));
    }
    if let Some(home) = std::env::var_os("GEMINI_CLI_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home).join(".gemini"));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("cannot locate home dir (set HOME or --gemini-home)"))?;
    Ok(PathBuf::from(home).join(".gemini"))
}

fn hook_command(exe: &str, event: &str, hook_base: &str) -> String {
    let exe = crate::codex_setup::shell_quote_executable(exe, cfg!(windows));
    let base = if hook_base.contains('[') {
        crate::codex_setup::shell_quote_executable(hook_base, cfg!(windows))
    } else {
        hook_base.to_string()
    };
    format!("{exe} gemini-hook {event} {base}")
}

/// The JSON object in `path`; a missing or empty file is an empty object.
/// Any other read error leaves the file alone.
fn read_object(path: &Path) -> anyhow::Result<serde_json::Map<String, Value>> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => anyhow::bail!(
            "gemini settings {} could not be read ({error}); left unchanged",
            path.display()
        ),
    };
    if existing.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_str(&existing) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => anyhow::bail!(
            "gemini settings {} is not a JSON object; left unchanged",
            path.display()
        ),
        Err(error) => anyhow::bail!(
            "gemini settings {} is not JSON ({error}); left unchanged",
            path.display()
        ),
    }
}

fn merge_gemini_settings(
    path: &Path,
    mcp_exe: &str,
    launcher_exe: &str,
    ws: &str,
    hook_base: &str,
) -> anyhow::Result<()> {
    let mut root = read_object(path)?;

    // 1. Update mcpServers.marshal
    let mcp_servers = match root.entry("mcpServers").or_insert_with(|| json!({})) {
        Value::Object(obj) => obj,
        _ => anyhow::bail!(
            "gemini settings {} has a non-object mcpServers; left unchanged",
            path.display()
        ),
    };
    mcp_servers.insert(
        "marshal".to_string(),
        json!({
            "command": mcp_exe,
            "args": [],
            "env": {
                "MARSHAL_DAEMON_ADDRESS": ws,
                "MARSHAL_HARNESS": "gemini"
            }
        }),
    );

    // 2. Update hooks
    let hooks_obj = match root.entry("hooks").or_insert_with(|| json!({})) {
        Value::Object(obj) => obj,
        _ => anyhow::bail!(
            "gemini settings {} has a non-object hooks; left unchanged",
            path.display()
        ),
    };

    let managed_events = [
        ("SessionStart", "", "session-start"),
        ("BeforeAgent", "", "prompt-submit"),
        ("AfterTool", "*", "post-tool-use"),
        ("AfterAgent", "", "stop"),
    ];

    for (event_key, matcher, hook_subcmd) in managed_events {
        let cmd = hook_command(launcher_exe, hook_subcmd, hook_base);
        let marshal_hook_entry = json!({
            "matcher": matcher,
            "hooks": [{
                "name": format!("marshal-{hook_subcmd}"),
                "type": "command",
                "command": cmd,
                "timeout": 10000
            }]
        });

        let event_list = match hooks_obj.entry(event_key).or_insert_with(|| json!([])) {
            Value::Array(arr) => arr,
            _ => anyhow::bail!(
                "gemini settings {} hooks.{} is not an array; left unchanged",
                path.display(),
                event_key
            ),
        };

        // Remove any prior managed Marshal hook entries in this event list
        event_list.retain(|entry| {
            if let Some(hooks_arr) = entry.get("hooks").and_then(Value::as_array) {
                !hooks_arr.iter().any(|h| {
                    h.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| name.starts_with("marshal-"))
                })
            } else {
                true
            }
        });

        // Append our managed hook entry
        event_list.push(marshal_hook_entry);
    }

    std::fs::write(
        path,
        serde_json::to_string_pretty(&Value::Object(root))? + "\n",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "marshal-gemini-setup-{name}-{}-{}",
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
            "--gemini-home".into(),
            home.display().to_string(),
            "--no-install".into(),
        ])
    }

    fn json_at(path: PathBuf) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn setup_merges_settings_and_preserves_existing() {
        let home = temp_home("merge");
        let settings = home.join("settings.json");
        std::fs::write(
            &settings,
            r#"{
                "theme": "dark",
                "mcpServers": {
                    "other": { "command": "other-cmd" }
                },
                "hooks": {
                    "SessionStart": [
                        { "matcher": "custom", "hooks": [{ "name": "user-hook", "type": "command", "command": "echo 1" }] }
                    ]
                }
            }"#,
        )
        .unwrap();

        setup(&home).unwrap();
        let before = std::fs::read_to_string(&settings).unwrap();

        // Idempotency: running it again changes nothing
        setup(&home).unwrap();
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), before);

        let data = json_at(settings);
        assert_eq!(data["theme"], "dark");
        assert_eq!(data["mcpServers"]["other"]["command"], "other-cmd");
        assert_eq!(
            data["mcpServers"]["marshal"]["env"]["MARSHAL_HARNESS"],
            "gemini"
        );
        assert_eq!(
            data["mcpServers"]["marshal"]["env"]["MARSHAL_DAEMON_ADDRESS"],
            "ws://marshal.test:6155"
        );

        // Check user hook preserved
        let ss = data["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(ss.len(), 2);
        assert_eq!(ss[0]["hooks"][0]["name"], "user-hook");
        assert_eq!(ss[1]["hooks"][0]["name"], "marshal-session-start");
        assert_eq!(ss[1]["matcher"], "");

        let before_agent = data["hooks"]["BeforeAgent"].as_array().unwrap();
        assert_eq!(before_agent.len(), 1);
        assert_eq!(before_agent[0]["hooks"][0]["name"], "marshal-prompt-submit");
        assert_eq!(before_agent[0]["matcher"], "");

        let after_tool = data["hooks"]["AfterTool"].as_array().unwrap();
        assert_eq!(after_tool.len(), 1);
        assert_eq!(after_tool[0]["hooks"][0]["name"], "marshal-post-tool-use");
        assert_eq!(after_tool[0]["matcher"], "*");

        let after_agent = data["hooks"]["AfterAgent"].as_array().unwrap();
        assert_eq!(after_agent.len(), 1);
        assert_eq!(after_agent[0]["hooks"][0]["name"], "marshal-stop");
        assert_eq!(after_agent[0]["matcher"], "");

        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn setup_rejects_malformed_json_and_leaves_file_unchanged() {
        for bad in ["{ not json", "[]"] {
            let home = temp_home("refuse");
            let settings = home.join("settings.json");
            std::fs::write(&settings, bad).unwrap();
            let error = setup(&home).unwrap_err().to_string();
            assert!(error.contains("left unchanged"), "{error}");
            assert_eq!(std::fs::read_to_string(&settings).unwrap(), bad);
            let _ = std::fs::remove_dir_all(home);
        }
    }
}
