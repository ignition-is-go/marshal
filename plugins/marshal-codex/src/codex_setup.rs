use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::fs;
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
    let wiring: serde_json::Value = toml_edit::de::from_str(&config)?;
    Ok(
        wiring["mcp_servers"]["marshal"]["env"]["MARSHAL_DAEMON_ADDRESS"]
            .as_str()
            .filter(|address| !address.trim().is_empty())
            .map(str::to_owned),
    )
}

const SS_MATCHER: &str = "startup|resume|clear|compact";
pub(crate) fn q(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

/// The exact command string for each of the five wired hook events.
struct HookCmds {
    ss: String,
    end: String,
    ups: String,
    pre: String,
    post: String,
}

fn hook_commands(exe: &str) -> HookCmds {
    let exe = shell_quote_executable(exe, cfg!(windows));
    HookCmds {
        ss: format!("{exe} hook session-start"),
        end: format!("{exe} hook session-end"),
        ups: format!("{exe} hook prompt-submit"),
        pre: format!("{exe} hook pre-tool-use"),
        post: format!("{exe} hook post-tool-use"),
    }
}

pub(crate) fn shell_quote_executable(exe: &str, windows: bool) -> String {
    if windows {
        // Avoid quotes for simple paths. Codex delegates hooks to cmd.exe and
        // some Windows builds mishandle the nested outer+inner quote form even
        // though current Codex releases support it. Fleet installs therefore
        // use C:\ProgramData\marshal; keep quoting as the necessary fallback
        // for user paths containing whitespace or cmd metacharacters.
        let needs_quotes = exe
            .chars()
            .any(|c| c.is_whitespace() || "&()[]{}^=;!'+,`~".contains(c));
        if needs_quotes {
            // `"` is not legal in a Windows path, so no inner escaping is
            // necessary.
            format!("\"{exe}\"")
        } else {
            exe.to_string()
        }
    } else {
        // POSIX shell single-quote, including the standard close/escaped
        // quote/reopen sequence for the uncommon path containing `'`.
        format!("'{}'", exe.replace('\'', "'\"'\"'"))
    }
}

fn config_block(exe: &str, ws: &str, h: &HookCmds) -> String {
    // Windows runs the hook command through cmd.exe; the same argv form works,
    // but declare command_windows explicitly per Codex's Windows hook contract.
    // (command == command_windows keeps the trust hash platform-independent.)
    // PreToolUse/PostToolUse carry no matcher, so they fire on every tool call.
    format!(
        "[mcp_servers.marshal]\n\
         command = {exe_q}\nargs = [\"mcp\"]\n\
         env = {{ MARSHAL_DAEMON_ADDRESS = {ws_q}, MARSHAL_HARNESS = \"codex\" }}\n\
         \n\
         [[hooks.SessionStart]]\n\
         matcher = {matcher_q}\n\
         [[hooks.SessionStart.hooks]]\n\
         type = \"command\"\n\
         command = {ss_q}\n\
         command_windows = {ss_q}\n\
         \n\
         [[hooks.SessionEnd]]\n\
         [[hooks.SessionEnd.hooks]]\n\
         type = \"command\"\n\
         command = {end_q}\n\
         command_windows = {end_q}\n\
         timeout = 3\n\
         \n\
         [[hooks.UserPromptSubmit]]\n\
         [[hooks.UserPromptSubmit.hooks]]\n\
         type = \"command\"\n\
         command = {ups_q}\n\
         command_windows = {ups_q}\n\
         \n\
         [[hooks.PreToolUse]]\n\
         [[hooks.PreToolUse.hooks]]\n\
         type = \"command\"\n\
         command = {pre_q}\n\
         command_windows = {pre_q}\n\
         \n\
         [[hooks.PostToolUse]]\n\
         [[hooks.PostToolUse.hooks]]\n\
         type = \"command\"\n\
         command = {post_q}\n\
         command_windows = {post_q}\n",
        exe_q = q(exe),
        ws_q = q(ws),
        matcher_q = q(SS_MATCHER),
        ss_q = q(&h.ss),
        end_q = q(&h.end),
        ups_q = q(&h.ups),
        pre_q = q(&h.pre),
        post_q = q(&h.post),
    )
}

/// Pre-trust every hook so they fire in the ChatGPT desktop app, which has no
/// hook-trust bypass. Codex trusts a User-layer command hook when a stored
/// `trusted_hash` equals the hook's current identity hash; we compute that hash
/// (verified byte-identical to Codex's own) from the exact commands we just wrote,
/// and persist it under `[hooks.state."<key>"]` in this same config.toml.
fn trust_block(config_path: &Path, h: &HookCmds, prefix: &str) -> Result<String> {
    let prior: serde_json::Value = toml_edit::de::from_str(prefix)?;
    let cp = config_path.display().to_string();
    // (event_label, matcher, command, timeout) — labels are Codex's
    // hook_event_key_label;
    // only SessionStart carries a matcher (the others resolve to None).
    let entries = [
        ("session_start", Some(SS_MATCHER), &h.ss, 600),
        ("session_end", None, &h.end, 3),
        ("user_prompt_submit", None, &h.ups, 600),
        ("pre_tool_use", None, &h.pre, 600),
        ("post_tool_use", None, &h.post, 600),
    ];
    let mut out = String::from(
        "\n\
         # Pre-trusts the hooks above for THIS install so they fire in the ChatGPT\n\
         # desktop app (no trust bypass there). Computed from the commands above; if a\n\
         # future Codex changes the hook-trust hash these fall back to Untrusted (tools\n\
         # still work) — re-run marshal-codex setup or trust the hooks once in the app.\n",
    );
    for ((label, matcher, cmd, timeout), event) in entries.into_iter().zip([
        "SessionStart",
        "SessionEnd",
        "UserPromptSubmit",
        "PreToolUse",
        "PostToolUse",
    ]) {
        let index = prior["hooks"][event].as_array().map_or(0, Vec::len);
        let key = format!("{cp}:{label}:{index}:0");
        let hash = hook_hash(label, matcher, cmd, timeout);
        out.push_str(&format!(
            "[hooks.state.{}]\ntrusted_hash = {}\n",
            q(&key),
            q(&hash)
        ));
    }
    Ok(out)
}

/// Reproduce Codex's `command_hook_hash` (`hooks/src/engine/discovery.rs`) +
/// `version_for_toml` (`config/src/fingerprint.rs`): SHA256 over the canonical
/// (keys sorted, compact) JSON of the normalized hook identity
/// `{event_name, matcher?, hooks:[{type:"command", command, timeout:600, async:false}]}`.
/// `command_windows`/`statusMessage` are None (dropped); `timeout` defaults to 600.
/// Keys are emitted already sorted so the output matches serde_json's canonical form
/// regardless of the `preserve_order` feature.
fn hook_hash(event_label: &str, matcher: Option<&str>, command: &str, timeout: u64) -> String {
    let handler = format!(
        "{{\"async\":false,\"command\":{},\"timeout\":{timeout},\"type\":\"command\"}}",
        q(command),
    );
    let identity = match matcher {
        Some(m) => format!(
            "{{\"event_name\":\"{event_label}\",\"hooks\":[{handler}],\"matcher\":{}}}",
            q(m)
        ),
        None => format!("{{\"event_name\":\"{event_label}\",\"hooks\":[{handler}]}}"),
    };
    let digest = Sha256::digest(identity.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

const BEGIN: &str = "# >>> marshal-codex >>>";
const END: &str = "# <<< marshal-codex <<<";
const OLD_BEGIN: &str = "# >>> marshal (managed by marshal-shim codex-setup) >>>";
const OLD_END: &str = "# <<< marshal (managed by marshal-shim codex-setup) <<<";
const BACKUP: &str = "# previous-marshal = ";

fn block<'a>(text: &'a str, begin: &str, end: &str) -> Result<Option<(&'a str, &'a str, &'a str)>> {
    let mut start = None;
    let mut stop = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_end() == begin {
            ensure!(start.replace(offset).is_none(), "duplicate {begin}");
        }
        offset += line.len();
        if line.trim_end() == end {
            ensure!(stop.replace(offset).is_none(), "duplicate {end}");
        }
    }
    match (start, stop) {
        (None, None) => Ok(None),
        (Some(a), Some(b)) if a < b => Ok(Some((&text[..a], &text[a..b], &text[b..]))),
        _ => anyhow::bail!("incomplete managed block {begin}"),
    }
}

pub fn configure(args: &[String], uninstall: bool) -> Result<()> {
    let mut args = args.iter();
    let mut replace = false;
    let mut daemon = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--replace-shim" if !uninstall => replace = true,
            "--daemon" if !uninstall => {
                daemon = Some(args.next().context("missing daemon URL")?.clone())
            }
            _ => anyhow::bail!("unexpected argument {arg}"),
        }
    }
    let home = codex_home(None)?;
    fs::create_dir_all(&home)?;
    let path = home.join("config.toml");
    ensure!(
        !path.is_symlink(),
        "refusing to replace symlink {}",
        path.display()
    );
    let config = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let current = block(&config, BEGIN, END)?;
    let old = block(&config, OLD_BEGIN, OLD_END)?;
    ensure!(
        current.is_none() || old.is_none(),
        "both integrations configured"
    );
    let (prefix, previous, suffix) = if let Some((before, body, after)) = current {
        let backup = body
            .lines()
            .nth(1)
            .and_then(|s| s.strip_prefix(BACKUP))
            .context("missing rollback data")?;
        (before, serde_json::from_str::<String>(backup)?, after)
    } else if uninstall {
        return Ok(());
    } else if let Some((before, body, after)) = old {
        ensure!(
            replace,
            "legacy shim configured. Use setup --replace-shim to switch"
        );
        (before, body.to_owned(), after)
    } else {
        (config.as_str(), String::new(), "")
    };
    let candidate = if uninstall {
        format!("{prefix}{previous}{suffix}")
    } else {
        let ws = daemon
            .or(daemon_from_codex_config(&path)?)
            .unwrap_or_else(crate::daemon_address);
        ensure!(
            ws.starts_with("ws://") || ws.starts_with("wss://"),
            "expected a WebSocket daemon URL"
        );
        let exe = std::env::current_exe()?;
        let exe = exe.to_str().context("executable path must be UTF-8")?;
        let hooks = hook_commands(exe);
        let section = config_block(exe, &ws, &hooks);
        let trust = trust_block(&path, &hooks, prefix)?;
        let sep = if prefix.is_empty() || prefix.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        format!(
            "{prefix}{sep}{BEGIN}\n{BACKUP}{}\n{section}{trust}{END}\n{suffix}",
            q(&previous).replace('>', r"\u003e").replace('<', r"\u003c")
        )
    };
    let _: serde_json::Value = toml_edit::de::from_str(&candidate)
        .context("conflicting Codex config, leaving it unchanged")?;
    if candidate != config {
        use std::io::Write;
        let mut temp = tempfile::NamedTempFile::new_in(&home)?;
        temp.write_all(candidate.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(&path)?;
    }
    println!("Updated {}", path.display());
    Ok(())
}
