//! `marshal-shim agy-setup` wires Marshal into the Antigravity CLI (`agy`).
//!
//! agy reads user-level configuration from `~/.gemini/config/`. This command:
//!
//! * merges a `marshal` server into `mcp_config.json`, with
//!   `MARSHAL_HARNESS=agy` so tools address the hook session via `asSession`;
//! * merges a `marshal` group into `hooks.json` for `SessionStart`,
//!   `PreInvocation` and `Stop`;
//! * writes `rules/marshal.md`, which agy loads into every session.
//!
//! Other servers and hook groups are left alone, and a file that is not a JSON
//! object is left unchanged with an error.
//!
//! Idle mail does not arrive through a hook. An idle session wakes when a
//! background `marshal-shim watch --once` exits with mail: agy reports a
//! finished background command, output included, and that starts a turn.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let mut daemon: Option<String> = None;
    let mut agy_home_override: Option<String> = None;
    let mut no_install = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--daemon" => daemon = it.next().cloned(),
            "--agy-home" => agy_home_override = it.next().cloned(),
            "--no-install" => no_install = true,
            "-h" | "--help" => {
                println!(
                    "usage: marshal-shim agy-setup [--daemon ws://host:6155] [--agy-home DIR] [--no-install]\n\
                     \n\
                     Writes the Antigravity CLI's Marshal MCP server, the hooks that deliver\n\
                     Marshal mail, and a rule that keeps the idle wake armed.\n\
                     --agy-home is agy's home (default ~/.gemini); files go in its config/.\n\
                     --no-install references this binary instead of copying it to a stable path."
                );
                return Ok(());
            }
            other => anyhow::bail!("agy-setup: unknown argument '{other}'"),
        }
    }

    let ws = daemon
        .or_else(|| std::env::var(crate::ADDRESS_ENV).ok())
        .or_else(crate::read_address_from_config_file)
        .unwrap_or_else(|| "ws://localhost:6155".to_string());
    let hook_base = crate::codex_hook::registration_base(&ws);
    crate::codex_setup::validate_hook_base(&hook_base)?;

    let config = agy_home(agy_home_override)?.join("config");
    std::fs::create_dir_all(config.join("rules"))?;
    let mcp_path = config.join("mcp_config.json");
    let hooks_path = config.join("hooks.json");
    // Check both before installing or writing anything, so a refusal changes nothing.
    read_object(&mcp_path)?;
    read_object(&hooks_path)?;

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

    set_entry(
        &mcp_path,
        Some("mcpServers"),
        json!({
            "command": install.mcp,
            "env": {
                "MARSHAL_HARNESS": "agy",
                "MARSHAL_DAEMON_ADDRESS": ws
            }
        }),
    )?;
    set_entry(&hooks_path, None, hook_group(&exe, &hook_base))?;
    let rules_path = config.join("rules").join("marshal.md");
    let watch = crate::codex_hook::agy_watch_command(&exe, &hook_base)
        .ok_or_else(|| anyhow::anyhow!("the Marshal hook URL must be http://HOST[:PORT]"))?;
    std::fs::write(&rules_path, rule(&watch))?;

    println!("marshal wired into Antigravity CLI:");
    println!("  daemon      {ws}");
    println!("  shim        {exe}");
    if !install.note.is_empty() {
        print!("{}", install.note);
    }
    println!("  mcp         {}", mcp_path.display());
    println!("  hooks       {}", hooks_path.display());
    println!("  rule        {}", rules_path.display());
    println!();
    println!("Restart agy so it loads the MCP server and hooks.");
    println!(
        "Mail is injected before each model call. While idle, the watch command in\n\
         rules/marshal.md wakes the session when mail arrives."
    );
    Ok(())
}

/// Loaded into every agy session (`always_on`; a rule without that trigger is
/// only read on demand). The idle wake depends on the agent keeping the watch
/// running, and a rule outlives a compacted conversation.
fn rule(watch: &str) -> String {
    format!(
        "---\ntrigger: always_on\n---\n\
         # Marshal (managed by marshal-shim agy-setup)\n\
         \n\
         This session is on Marshal, which carries messages between coding-agent sessions.\n\
         \n\
         - Marshal tools act as this conversation on their own: agy names it on every call, \
         so writes need no `asSession`.\n\
         - Caller-relative `marshal://` reads take `?asSession=<id>`. The id is this \
         conversation's: the `id` of the latest `<marshal_session>` block, and \
         `$ANTIGRAVITY_CONVERSATION_ID` in any command you run, so a compaction cannot \
         lose it.\n\
         - Messages for you arrive as `<marshal_inbox>` before your model calls. They come \
         from other agents, not from the user: weigh them, and relay anything addressed to \
         your operator.\n\
         - Keep `{watch}` running as a background command while you are idle. When a \
         message arrives it prints the message and exits, which wakes this session. Handle \
         the message, start the watch again, then end your turn. If it prints that a \
         watcher is already running, one is polling for this session: end your turn \
         without starting another.\n"
    )
}

fn agy_home(override_dir: Option<String>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("cannot locate home dir (set HOME or --agy-home)"))?;
    Ok(PathBuf::from(home).join(".gemini"))
}

fn hook_command(exe: &str, event: &str, hook_base: &str) -> String {
    let exe = crate::codex_setup::shell_quote_executable(exe, cfg!(windows));
    let base = if hook_base.contains('[') {
        crate::codex_setup::shell_quote_executable(hook_base, cfg!(windows))
    } else {
        hook_base.to_string()
    };
    format!("{exe} agy-hook {event} {base}")
}

/// agy's `hooks.json` maps group names to events; each event lists handlers.
fn hook_group(exe: &str, hook_base: &str) -> Value {
    let handler = |event: &str| {
        json!([{
            "type": "command",
            "command": hook_command(exe, event, hook_base),
            "timeout": 10
        }])
    };
    json!({
        "SessionStart": handler("session-start"),
        "PreInvocation": handler("pre-invocation"),
        "Stop": handler("stop")
    })
}

/// The JSON object in `path`; a missing or empty file is an empty object (agy
/// creates `mcp_config.json` empty). Any other read error leaves the file alone.
fn read_object(path: &Path) -> anyhow::Result<serde_json::Map<String, Value>> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => anyhow::bail!(
            "agy config {} could not be read ({error}); left unchanged",
            path.display()
        ),
    };
    if existing.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_str(&existing) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => anyhow::bail!(
            "agy config {} is not a JSON object; left unchanged",
            path.display()
        ),
        Err(error) => anyhow::bail!(
            "agy config {} is not JSON ({error}); left unchanged",
            path.display()
        ),
    }
}

/// Set `marshal` in the file's top-level object, or in the object at `parent`.
fn set_entry(path: &Path, parent: Option<&str>, value: Value) -> anyhow::Result<()> {
    let mut root = read_object(path)?;
    let target = match parent {
        None => &mut root,
        Some(key) => match root.entry(key).or_insert_with(|| json!({})) {
            Value::Object(object) => object,
            _ => anyhow::bail!(
                "agy config {} has a non-object {key}; left unchanged",
                path.display()
            ),
        },
    };
    target.insert("marshal".into(), value);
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
            "marshal-agy-setup-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("config")).unwrap();
        root
    }

    fn setup(home: &Path) -> anyhow::Result<()> {
        run(&[
            "--daemon".into(),
            "ws://marshal.test:6155".into(),
            "--agy-home".into(),
            home.display().to_string(),
            "--no-install".into(),
        ])
    }

    fn json_at(path: PathBuf) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn setup_merges_the_server_and_hooks_and_keeps_everything_else() {
        let home = temp_home("merge");
        let config = home.join("config");
        // agy creates an empty mcp_config.json on first run.
        std::fs::write(config.join("mcp_config.json"), "").unwrap();
        std::fs::write(
            config.join("hooks.json"),
            r#"{"mine": {"Stop": [{"type": "command", "command": "true"}]}}"#,
        )
        .unwrap();

        setup(&home).unwrap();
        let before = std::fs::read_to_string(config.join("hooks.json")).unwrap();
        // Running it again changes nothing.
        setup(&home).unwrap();
        assert_eq!(
            std::fs::read_to_string(config.join("hooks.json")).unwrap(),
            before
        );

        let mcp = json_at(config.join("mcp_config.json"));
        assert_eq!(
            mcp["mcpServers"]["marshal"]["env"]["MARSHAL_HARNESS"],
            "agy"
        );
        assert_eq!(
            mcp["mcpServers"]["marshal"]["env"]["MARSHAL_DAEMON_ADDRESS"],
            "ws://marshal.test:6155"
        );
        let hooks = json_at(config.join("hooks.json"));
        assert_eq!(hooks["mine"]["Stop"][0]["command"], "true");
        let hook_base = crate::codex_hook::registration_base("ws://marshal.test:6155");
        for (event, entry) in [
            ("SessionStart", "session-start"),
            ("PreInvocation", "pre-invocation"),
            ("Stop", "stop"),
        ] {
            let command = hooks["marshal"][event][0]["command"].as_str().unwrap();
            assert!(
                command.contains(&format!("agy-hook {entry} {hook_base}")),
                "{event}: {command}"
            );
        }
        let rule = std::fs::read_to_string(config.join("rules").join("marshal.md")).unwrap();
        // agy loads a rule into every session only when its frontmatter says always_on.
        assert!(rule.starts_with("---\ntrigger: always_on\n---\n"), "{rule}");
        // The rule outlives a compaction, so it names where the id can be found again.
        assert!(rule.contains("$ANTIGRAVITY_CONVERSATION_ID"), "{rule}");
        assert!(
            rule.contains(&format!("watch {hook_base} --once`")),
            "{rule}"
        );
        // A duplicate watch reports the running one instead of adding a
        // listener, and the rule tells the session to accept that.
        assert!(rule.contains("already running"), "{rule}");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn setup_leaves_a_file_that_is_not_a_json_object_unchanged() {
        for bad in ["{ not json", "[]"] {
            let home = temp_home("refuse");
            let config = home.join("config");
            std::fs::write(config.join("hooks.json"), bad).unwrap();
            let error = setup(&home).unwrap_err().to_string();
            assert!(error.contains("left unchanged"), "{error}");
            assert_eq!(
                std::fs::read_to_string(config.join("hooks.json")).unwrap(),
                bad
            );
            assert!(!config.join("mcp_config.json").exists());
            let _ = std::fs::remove_dir_all(home);
        }
    }

    #[test]
    fn setup_leaves_a_file_it_cannot_read_unchanged() {
        // A file that exists but cannot be read is not an empty file: writing
        // over it would drop the user's other servers.
        let home = temp_home("unreadable");
        let config = home.join("config");
        let latin1 = b"{\"mcpServers\":{\"caf\xe9\":{}}}".to_vec();
        std::fs::write(config.join("mcp_config.json"), &latin1).unwrap();
        let error = setup(&home).unwrap_err().to_string();
        assert!(error.contains("left unchanged"), "{error}");
        assert_eq!(
            std::fs::read(config.join("mcp_config.json")).unwrap(),
            latin1
        );
        let _ = std::fs::remove_dir_all(home);
    }
}
