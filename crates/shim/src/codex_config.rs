use std::path::{Path, PathBuf};
/// `$CODEX_HOME`, else the platform default (`~/.codex`, `%USERPROFILE%\.codex`).
pub fn codex_home(override_: Option<String>) -> anyhow::Result<PathBuf> {
    if let Some(h) = override_ {
        return Ok(PathBuf::from(h));
    }
    if let Some(h) = std::env::var_os("CODEX_HOME").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(h));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("cannot locate home dir (set HOME or --codex-home)"))?;
    Ok(PathBuf::from(home).join(".codex"))
}

pub fn validate_hook_base(base: &str) -> anyhow::Result<()> {
    let valid = base.strip_prefix("http://").is_some_and(|authority| {
        !authority.is_empty()
            && authority
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-_:[]".contains(&byte))
    });
    anyhow::ensure!(valid, "the Marshal hook URL must be http://HOST[:PORT]");
    Ok(())
}

pub fn configured_daemon() -> anyhow::Result<Option<String>> {
    daemon_from_codex_config(&codex_home(None)?.join("config.toml"))
}

pub fn daemon_from_codex_config(path: &Path) -> anyhow::Result<Option<String>> {
    let config = match std::fs::read_to_string(path) {
        Ok(config) => config,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let wiring = parse_wiring(&config)?;
    Ok(wiring.mcp_servers["marshal"]["env"][crate::ADDRESS_ENV]
        .as_str()
        .filter(|address| !address.trim().is_empty())
        .map(str::to_owned))
}

pub fn check_launch_wiring(daemon: &str, hook_base: &str) -> anyhow::Result<()> {
    validate_hook_base(hook_base)?;
    let path = codex_home(None)?.join("config.toml");
    let config = std::fs::read_to_string(&path)?;
    check_managed_wiring(&config, daemon, hook_base).map_err(|error| {
        anyhow::anyhow!(
            "{error} in {}; rerun marshal-shim codex-setup for this daemon before launching Codex",
            path.display()
        )
    })
}

#[derive(serde::Deserialize)]
pub struct Wiring {
    #[serde(default)]
    pub mcp_servers: serde_json::Value,
    #[serde(default)]
    pub hooks: serde_json::Value,
}

pub fn parse_wiring(config: &str) -> anyhow::Result<Wiring> {
    toml_edit::de::from_str(config)
        .map_err(|error| anyhow::anyhow!("invalid Codex configuration: {error}"))
}

pub fn check_managed_wiring(config: &str, daemon: &str, hook_base: &str) -> anyhow::Result<()> {
    let wiring = parse_wiring(config)?;
    let mcp = &wiring.mcp_servers["marshal"];
    anyhow::ensure!(
        mcp["command"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
            && mcp["enabled"].as_bool() != Some(false),
        "missing or disabled Marshal MCP server"
    );
    let configured_daemon = mcp["env"]["MARSHAL_DAEMON_ADDRESS"].as_str();
    anyhow::ensure!(
        configured_daemon.map(|address| address.trim_end_matches('/'))
            == Some(daemon.trim_end_matches('/')),
        "the Marshal MCP server is configured for a different WebSocket endpoint"
    );

    let events = [
        ("SessionStart", "session-start"),
        ("SessionEnd", "session-end"),
        ("UserPromptSubmit", "prompt-submit"),
        ("PreToolUse", "pre-tool-use"),
        ("PostToolUse", "post-tool-use"),
    ];
    for (section, event) in events {
        let mut present = false;
        for rule in wiring.hooks[section].as_array().into_iter().flatten() {
            for hook in rule["hooks"].as_array().into_iter().flatten() {
                if hook["type"].as_str() != Some("command") {
                    continue;
                }
                let command = if cfg!(windows) {
                    hook["command_windows"]
                        .as_str()
                        .or(hook["command"].as_str())
                } else {
                    hook["command"].as_str()
                };
                let Some((_, invocation)) = command.and_then(|s| s.rsplit_once(" codex-hook "))
                else {
                    continue;
                };
                let (configured_event, endpoint) =
                    invocation.split_once(' ').unwrap_or((invocation, ""));
                if configured_event != event {
                    continue;
                }
                let endpoint = endpoint.trim_matches(['\'', '"']).trim_end_matches('/');
                anyhow::ensure!(
                    endpoint == hook_base.trim_end_matches('/'),
                    "the Codex {event} hook is configured for a different endpoint"
                );
                present = true;
            }
        }
        anyhow::ensure!(present, "missing the Codex {event} hook");
    }
    Ok(())
}
