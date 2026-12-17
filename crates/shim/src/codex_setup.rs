//! `marshal-shim codex-setup [--daemon ws://host:6155] [--codex-home DIR]` —
//! one-shot, cross-platform wiring of marshal into a Codex install (CLI, IDE
//! extension, or the ChatGPT **desktop app** — they all share `$CODEX_HOME`).
//!
//! Writes two managed blocks (idempotent, marker-delimited, re-runnable):
//!   1. `$CODEX_HOME/config.toml` — `[mcp_servers.marshal]` (this same binary as
//!      the MCP server) + lifecycle/inbox `[hooks]` that invoke `<this-binary>
//!      codex-hook ...` (with a `command_windows` variant so the hook runs
//!      natively under Windows' `cmd.exe`).
//!   2. `$CODEX_HOME/AGENTS.md` — how the agent uses marshal (pass `asSession`).
//!
//! Designed for the laptop/desktop case where there is no Ansible: download the
//! one binary, run `marshal-shim codex-setup --daemon ws://<daemon>:6155`, done.
//! (Fleet Linux hosts use the `marshal_codex` Ansible role instead.)

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const CFG_BEGIN: &str = "# >>> marshal (managed by marshal-shim codex-setup) >>>";
const CFG_END: &str = "# <<< marshal (managed by marshal-shim codex-setup) <<<";
const MD_BEGIN: &str = "<!-- >>> marshal (managed by marshal-shim codex-setup) >>> -->";
const MD_END: &str = "<!-- <<< marshal (managed by marshal-shim codex-setup) <<< -->";

/// SessionStart matcher — must match byte-for-byte between the `[[hooks.SessionStart]]`
/// block AND the trust-hash identity, or Codex computes a different hash and the
/// pre-trust misses.
const SS_MATCHER: &str = "startup|resume|clear|compact";

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let mut daemon: Option<String> = None;
    let mut home_override: Option<String> = None;
    let mut no_install = false;
    let mut reload_mcp = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--daemon" => daemon = it.next().cloned(),
            "--codex-home" => home_override = it.next().cloned(),
            "--no-install" => no_install = true,
            "--reload-mcp" => reload_mcp = true,
            "-h" | "--help" => {
                println!(
                    "usage: marshal-shim codex-setup [--daemon ws://host:6155] [--codex-home DIR] [--no-install] [--reload-mcp]\n\
                     \n\
                     Setup installs persistent per-user binaries and adds the launcher\n\
                     directory to PATH. --no-install wires up the binary at its current path.\n\
                     --reload-mcp refreshes the running app-server without changing configuration."
                );
                return Ok(());
            }
            other => anyhow::bail!("codex-setup: unknown argument '{other}'"),
        }
    }

    let home = codex_home(home_override)?;
    if reload_mcp {
        anyhow::ensure!(
            daemon.is_none() && !no_install,
            "--reload-mcp only accepts --codex-home"
        );
        if crate::codex_bridge::reload_mcp_for_home(&home)? {
            println!("Requested MCP refresh on the running Codex app-server.");
        } else {
            println!("No supported shared Codex app-server is running for this home.");
        }
        return Ok(());
    }
    let config_path = home.join("config.toml");
    let previous = match std::fs::read_to_string(&config_path) {
        Ok(config) => config,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let previous_wiring = parse_wiring(&previous).ok();
    let previous_mcp = previous_wiring
        .as_ref()
        .map(|wiring| &wiring.mcp_servers["marshal"]);

    let ws = daemon
        .or_else(|| std::env::var(crate::ADDRESS_ENV).ok())
        .or_else(crate::read_address_from_config_file)
        .unwrap_or_else(|| "ws://localhost:6155".to_string());
    let hook_base = crate::codex_hook::registration_base(&ws);
    validate_hook_base(&hook_base)?;
    std::fs::create_dir_all(&home)?;

    // Install to a stable per-user location so the config references a durable
    // path (not wherever the download landed) and `marshal-shim` is on PATH.
    let src_exe = std::env::current_exe()?;
    #[cfg(windows)]
    let _install_lock = if no_install {
        None
    } else {
        Some(lock_windows_install(&install_dir()?)?)
    };
    let install = if no_install {
        InstalledShim::at(&src_exe, String::new())
    } else {
        install_self(&src_exe)?
    };
    let exe = &install.launcher;
    let install_note = &install.note;

    let agents_path = home.join("AGENTS.md");

    // The exact command strings Codex will run (and hash). Quote the executable
    // at the command-shell layer only when its path requires it. An unquoted
    // Windows path containing spaces is truncated before marshal-shim starts,
    // while avoiding unnecessary cmd.exe quote parsing makes a space-free
    // managed path maximally portable across Codex Windows builds.
    // command == command_windows, so the trust hash is derived from the exact
    // command Codex executes. SessionStart injects identity;
    // SessionEnd removes the roster row; the other three surface the inbox —
    // UserPromptSubmit on a user prompt, and
    // the two tool-use hooks between tool calls so an actively-working agent picks
    // up peer messages mid-task. `codex-run` adds true idle-turn wakeups through
    // the shared app-server; these hooks remain the durable injection/ack path.
    let hooks = hook_commands(exe, &hook_base, cfg!(windows));
    let block =
        config_block(&install.mcp, &ws, &hooks) + trust_block(&config_path, &hooks).as_str();
    let next_wiring = parse_wiring(&block)?;
    let mcp_changed = previous_mcp != Some(&next_wiring.mcp_servers["marshal"]);
    write_managed(&config_path, CFG_BEGIN, CFG_END, &block)?;
    let agents_block = format!(
        "{AGENTS_BLOCK}\n{}\n",
        marshal_entities::COORDINATION_GUIDANCE
    );
    write_managed(&agents_path, MD_BEGIN, MD_END, &agents_block)?;

    println!("marshal wired into Codex:");
    println!("  server      {ws}");
    println!("  client      {exe}");
    if !install_note.is_empty() {
        print!("{install_note}");
    }
    println!("  config      {}", config_path.display());
    println!("  agents      {}", agents_path.display());
    println!();
    if mcp_changed {
        use anyhow::Context;
        if crate::codex_bridge::reload_mcp_for_home(&home).context(
            "Codex configuration was saved, but MCP reload failed. Retry with codex-setup --reload-mcp",
        )? {
            println!("Requested MCP refresh on the running Codex app-server.");
        }
    }
    #[cfg(windows)]
    if !no_install {
        println!("Open a new PowerShell window to pick up the updated PATH.");
    }
    let launcher = if cfg!(windows) {
        format!("& '{}'", exe.replace('\'', "''"))
    } else {
        format!("'{}'", exe.replace('\'', "'\\''"))
    };
    println!("Launch Codex through Marshal to receive messages while idle.");
    println!("  {launcher} codex-run");
    println!(
        "To resume your most recent conversation, exit its current TUI and run the following command."
    );
    println!("  {launcher} codex-run resume --last");
    println!();
    println!("Plain `codex` receives messages at prompt and tool boundaries.");
    println!(
        "Setup pre-trusts the Marshal hooks. If Codex reports them as untrusted,\n\
         rerun codex-setup or trust the Marshal hooks in Codex's hook settings."
    );
    Ok(())
}

/// `$CODEX_HOME`, else the platform default (`~/.codex`, `%USERPROFILE%\.codex`).
pub(crate) fn codex_home(override_: Option<String>) -> anyhow::Result<PathBuf> {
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

pub(crate) fn validate_hook_base(base: &str) -> anyhow::Result<()> {
    let valid = base.strip_prefix("http://").is_some_and(|authority| {
        !authority.is_empty()
            && authority
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-_:[]".contains(&byte))
    });
    anyhow::ensure!(valid, "the Marshal hook URL must be http://HOST[:PORT]");
    Ok(())
}

pub(crate) fn configured_daemon() -> anyhow::Result<Option<String>> {
    daemon_from_codex_config(&codex_home(None)?.join("config.toml"))
}

fn daemon_from_codex_config(path: &Path) -> anyhow::Result<Option<String>> {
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

pub(crate) fn check_launch_wiring(daemon: &str, hook_base: &str) -> anyhow::Result<()> {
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
struct Wiring {
    #[serde(default)]
    mcp_servers: serde_json::Value,
    #[serde(default)]
    hooks: serde_json::Value,
}

fn parse_wiring(config: &str) -> anyhow::Result<Wiring> {
    toml_edit::de::from_str(config)
        .map_err(|error| anyhow::anyhow!("invalid Codex configuration: {error}"))
}

fn check_managed_wiring(config: &str, daemon: &str, hook_base: &str) -> anyhow::Result<()> {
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

pub(crate) struct InstalledShim {
    pub(crate) launcher: String,
    pub(crate) mcp: String,
    pub(crate) note: String,
}

impl InstalledShim {
    pub(crate) fn at(path: &Path, note: String) -> Self {
        let path = path.display().to_string();
        Self {
            launcher: path.clone(),
            mcp: path,
            note,
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn install_self(src: &Path) -> anyhow::Result<InstalledShim> {
    let dir = match install_dir() {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("warning: no install dir ({error}); leaving the shim at its current path");
            return Ok(InstalledShim::at(src, String::new()));
        }
    };
    let dest = dir.join(format!(
        "{}{}",
        env!("CARGO_BIN_NAME"),
        std::env::consts::EXE_SUFFIX
    ));
    // Skip the copy when we're already running the installed copy (can't copy onto
    // self); still refresh PATH.
    let is_self =
        dest.exists() && std::fs::canonicalize(src).ok() == std::fs::canonicalize(&dest).ok();
    if !is_self {
        if let Err(error) =
            std::fs::create_dir_all(&dir).and_then(|_| std::fs::copy(src, &dest).map(|_| ()))
        {
            eprintln!(
                "warning: could not install to {} ({error}); leaving the shim at its current path",
                dir.display()
            );
            return Ok(InstalledShim::at(src, String::new()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755));
        }
    }
    if env!("CARGO_BIN_NAME") == "marshal-client" {
        let legacy = dir.join(format!("marshal-shim{}", std::env::consts::EXE_SUFFIX));
        if let Err(error) = install_legacy_entry(&dest, &legacy) {
            eprintln!(
                "warning: could not install compatibility entry {} ({error})",
                legacy.display()
            );
        }
    }
    Ok(InstalledShim::at(&dest, ensure_on_path(&dir)))
}

#[cfg(windows)]
pub(crate) fn lock_windows_install(bin: &Path) -> anyhow::Result<std::fs::File> {
    use anyhow::Context;
    use std::os::windows::fs::OpenOptionsExt;

    std::fs::create_dir_all(bin)?;
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(0)
        .open(bin.join("codex-setup.lock"))
        .context("locking the Windows Marshal installation")
}

#[cfg(windows)]
pub(crate) fn install_self(src: &Path) -> anyhow::Result<InstalledShim> {
    let bin = install_dir()?;
    let root = bin
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing Marshal install root"))?;
    let mut install = install_windows_images(src, &bin, &root.join("mcp"))?;
    install.note = ensure_on_path(&bin);
    Ok(install)
}

#[cfg(any(windows, test))]
fn install_windows_images(src: &Path, bin: &Path, mcp: &Path) -> anyhow::Result<InstalledShim> {
    use anyhow::{Context, ensure};

    std::fs::create_dir_all(mcp).context("creating the Windows Marshal MCP install directory")?;
    let (mcp_exe, digest) = with_staged_exe(src, mcp, |staged| {
        let digest = file_digest(staged)?;
        let destination = mcp.join(format!("{}-{digest}.exe", env!("CARGO_BIN_NAME")));
        match std::fs::hard_link(staged, &destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                ensure!(
                    file_digest(&destination)? == digest,
                    "existing Windows Marshal MCP binary has an unexpected checksum"
                );
            }
            Err(error) => return Err(error).context("publishing the Windows Marshal MCP binary"),
        }
        Ok((destination, digest))
    })?;

    std::fs::create_dir_all(bin).context("creating the Windows Marshal bin directory")?;
    let launcher = bin.join(format!("{}.exe", env!("CARGO_BIN_NAME")));
    let current_digest = match file_digest(&launcher) {
        Ok(digest) => Some(digest),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading the installed Windows Marshal launcher"),
    };
    if current_digest.as_deref() != Some(digest.as_str()) {
        with_staged_exe(&mcp_exe, bin, |staged| {
            std::fs::rename(staged, &launcher).context("replacing the Windows Marshal launcher")
        })?;
    }
    if env!("CARGO_BIN_NAME") == "marshal-client" {
        let legacy = bin.join("marshal-shim.exe");
        if let Err(error) = install_legacy_entry(&launcher, &legacy) {
            eprintln!(
                "warning: could not install compatibility entry {} ({error})",
                legacy.display()
            );
        }
    }
    Ok(InstalledShim {
        launcher: launcher.display().to_string(),
        mcp: mcp_exe.display().to_string(),
        note: String::new(),
    })
}

#[cfg(any(windows, test))]
fn with_staged_exe<T>(
    source: &Path,
    directory: &Path,
    publish: impl FnOnce(&Path) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    use anyhow::Context;

    let staged = directory.join(format!(".marshal-shim-{}.tmp", uuid::Uuid::new_v4()));
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .context("creating a temporary Windows Marshal binary")?;
    let copied = (|| -> std::io::Result<()> {
        let mut source = std::fs::File::open(source)?;
        std::io::copy(&mut source, &mut target)?;
        target.sync_all()
    })();
    drop(target);
    let result = copied
        .context("staging the Windows Marshal binary")
        .and_then(|()| publish(&staged));
    let _ = std::fs::remove_file(staged);
    result
}

#[cfg(any(windows, test))]
fn file_digest(path: &Path) -> std::io::Result<String> {
    let mut source = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut source, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn install_legacy_entry(client: &Path, legacy: &Path) -> std::io::Result<()> {
    let directory = legacy.parent().unwrap_or_else(|| Path::new("."));
    if legacy.symlink_metadata().is_ok() {
        return Ok(());
    }
    let mut source = std::fs::File::open(client)?;
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    std::io::copy(&mut source, &mut staged)?;
    staged
        .as_file()
        .set_permissions(source.metadata()?.permissions())?;
    match staged.persist_noclobber(legacy) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.error),
    }
}

/// Stable per-user bin dir: `%LOCALAPPDATA%\marshal\bin` on Windows, `~/.local/bin`
/// elsewhere.
pub(crate) fn install_dir() -> anyhow::Result<PathBuf> {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|u| PathBuf::from(u).join("AppData").join("Local"))
            })
            .ok_or_else(|| anyhow::anyhow!("LOCALAPPDATA/USERPROFILE unset"))?;
        Ok(base.join("marshal").join("bin"))
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("HOME unset"))?;
        Ok(PathBuf::from(home).join(".local").join("bin"))
    }
}

/// Best-effort put `dir` on PATH for future shells; returns a one-line summary.
/// Windows adds it to the User environment (idempotent, User scope only); other
/// platforms print the line to add to a shell profile — auto-editing rc files
/// across shells is too invasive. Never fails setup.
fn ensure_on_path(dir: &Path) -> String {
    let dir_s = dir.display().to_string();
    let binary = env!("CARGO_BIN_NAME");
    let sep = if cfg!(windows) { ';' } else { ':' };
    let already = std::env::var_os("PATH")
        .map(|p| p.to_string_lossy().split(sep).any(|e| e == dir_s))
        .unwrap_or(false);
    if already {
        return format!("  path        {dir_s} (already on PATH)\n");
    }
    #[cfg(windows)]
    {
        // Append to the User Path only if absent, preserving every existing entry.
        let script = "$d = $env:MARSHAL_BIN_DIR; \
             $p = [Environment]::GetEnvironmentVariable('Path','User'); \
             if (-not $p) { $p = '' }; \
             $parts = @($p -split ';' | Where-Object { $_ -ne '' }); \
             if ($parts -notcontains $d) { \
               [Environment]::SetEnvironmentVariable('Path', (($parts + $d) -join ';'), 'User') }";
        let ok = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("MARSHAL_BIN_DIR", &dir_s)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            format!("  path        {dir_s} (added to your user PATH; restart your shell)\n")
        } else {
            format!("  path        {dir_s} (add this to PATH to run `{binary}` by name)\n")
        }
    }
    #[cfg(not(windows))]
    {
        format!(
            "  path        {dir_s} — add to PATH (export PATH=\"{dir_s}:$PATH\" in ~/.profile) to run `{binary}` by name\n"
        )
    }
}

/// TOML basic-string quote+escape (backslashes in Windows paths must be escaped).
/// JSON string escaping is a valid TOML basic-string escape, so borrow serde_json's.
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

fn hook_commands(exe: &str, hook_base: &str, windows: bool) -> HookCmds {
    let exe = shell_quote_executable(exe, windows);
    let bracketed_url;
    let hook_base = if hook_base.contains('[') {
        bracketed_url = shell_quote_executable(hook_base, windows);
        bracketed_url.as_str()
    } else {
        hook_base
    };
    HookCmds {
        ss: format!("{exe} codex-hook session-start {hook_base}"),
        end: format!("{exe} codex-hook session-end {hook_base}"),
        ups: format!("{exe} codex-hook prompt-submit {hook_base}"),
        pre: format!("{exe} codex-hook pre-tool-use {hook_base}"),
        post: format!("{exe} codex-hook post-tool-use {hook_base}"),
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
         command = {exe_q}\n\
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
fn trust_block(config_path: &Path, h: &HookCmds) -> String {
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
         # still work) — re-run codex-setup or trust the hooks once in the app.\n",
    );
    for (label, matcher, cmd, timeout) in entries {
        let key = format!("{cp}:{label}:0:0");
        let hash = hook_hash(label, matcher, cmd, timeout);
        out.push_str(&format!(
            "[hooks.state.{}]\ntrusted_hash = {}\n",
            q(&key),
            q(&hash)
        ));
    }
    out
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

/// Replace (or append) the marker-delimited managed block in `path`.
pub(crate) fn write_managed(
    path: &PathBuf,
    begin: &str,
    end: &str,
    body: &str,
) -> anyhow::Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let stripped = strip_block(&existing, begin, end);
    let mut out = stripped.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(begin);
    out.push('\n');
    out.push_str(body.trim_end());
    out.push('\n');
    out.push_str(end);
    out.push('\n');
    std::fs::write(path, out)?;
    Ok(())
}

fn strip_block(s: &str, begin: &str, end: &str) -> String {
    let (Some(b), Some(e)) = (s.find(begin), s.find(end)) else {
        return s.to_string();
    };
    if e < b {
        return s.to_string();
    }
    let after = e + end.len();
    let mut out = String::new();
    out.push_str(&s[..b]);
    // drop a trailing newline right after the block if present
    out.push_str(s[after..].strip_prefix('\n').unwrap_or(&s[after..]));
    out
}

const AGENTS_BLOCK: &str = "## Marshal — sibling-agent coordination\n\
\n\
You are connected to **marshal**, which lets you exchange messages with sibling\n\
coding-agent sessions (Claude Code, Codex, Pi, Prime Agent, opencode). Its tools\n\
are exposed by\n\
the `marshal` MCP server as `marshal__send_message`, `marshal__broadcast`,\n\
`marshal__join_room`, `marshal__leave_room`, `marshal__set_status`,\n\
`marshal__set_intake`, `marshal__set_queued_wake`, `marshal__ack_messages`; read\n\
the roster/history via\n\
`marshal://roster` / `marshal://messages`.\n\
\n\
- Your own marshal **session id** is refreshed at prompt/tool boundaries in a\n\
  `<marshal_session>` block. On EVERY marshal write tool pass it as the\n\
  `asSession` argument so messages carry the correct sender identity.\n\
  (Use the latest block, which supersedes inherited parent context. MCP thread\n\
  metadata takes precedence over explicit identity arguments when available.)\n\
- Reading your own identity or inbox needs that id too — append it as a query\n\
  param: `marshal://whoami?asSession=<id>` and `marshal://messages?asSession=<id>&inbox=true`.\n\
  (`marshal://roster` and `marshal://rooms` need no id; add `?asSession=<id>` to\n\
  `marshal://roster` to compute per-peer `reachable` status, and `?reachable=true`\n\
  to filter.) Without it, `whoami` can't tell you your nickname and `messages`\n\
  is rejected.\n\
- Pass `delivery=\"queue\"` on `marshal__send_message` / `marshal__broadcast` for\n\
  non-urgent updates that should wait in the peer's inbox without interrupting;\n\
  use `marshal__set_intake` to change your intake mode (`auto` default, `open`,\n\
  `inbox_only`, `scoped`, `dnd`).\n\
- Inbound peer messages arrive automatically in a `<marshal_inbox>` block.\n\
- To reach a HUMAN, address their operator identity (the email on their roster\n\
  row, e.g. `max@lucid.rocks`).\n";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_installs_publish_one_complete_compatibility_entry() {
        let directory = tempfile::tempdir().unwrap();
        let client = directory.path().join("marshal-client");
        let shim = directory.path().join("marshal-shim");
        let image = vec![0x5a; 1024 * 1024];
        std::fs::write(&client, &image).unwrap();

        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    install_legacy_entry(&client, &shim).unwrap();
                    assert_eq!(std::fs::read(&shim).unwrap(), image);
                });
            }
        });
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn canonical_install_supplies_the_legacy_entry_without_replacing_an_old_install() {
        let directory = tempfile::tempdir().unwrap();
        let client = directory.path().join("marshal-client");
        let shim = directory.path().join("marshal-shim");
        std::fs::write(&client, "candidate").unwrap();
        install_legacy_entry(&client, &shim).unwrap();
        assert_eq!(std::fs::read_to_string(&shim).unwrap(), "candidate");

        std::fs::write(&shim, "existing shim").unwrap();
        install_legacy_entry(&client, &shim).unwrap();
        assert_eq!(std::fs::read_to_string(&shim).unwrap(), "existing shim");
        assert_eq!(std::fs::read_to_string(&client).unwrap(), "candidate");
    }

    #[test]
    fn setup_keeps_user_delegation_policy_and_emits_shared_approval_guidance() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("AGENTS.md");
        let user_policy = "## Operator-approved delegation\nDo not request duplicate approval.\n";
        std::fs::write(
            &path,
            format!("{MD_BEGIN}\nold managed guidance\n{MD_END}\n\n{user_policy}"),
        )
        .unwrap();
        let block = format!(
            "{AGENTS_BLOCK}\n{}\n",
            marshal_entities::COORDINATION_GUIDANCE
        );
        write_managed(&path, MD_BEGIN, MD_END, &block).unwrap();
        let regenerated = std::fs::read_to_string(path).unwrap();
        assert!(regenerated.contains("Authorization follows the task"));
        assert!(regenerated.contains("Do not require a second operator approval"));
        assert!(regenerated.contains(user_policy));
        assert!(!regenerated.contains("old managed guidance"));
    }

    fn test_hook_commands() -> HookCmds {
        HookCmds {
            ss: "shim codex-hook session-start http://host:6156".into(),
            end: "shim codex-hook session-end http://host:6156".into(),
            ups: "shim codex-hook prompt-submit http://host:6156".into(),
            pre: "shim codex-hook pre-tool-use http://host:6156".into(),
            post: "shim codex-hook post-tool-use http://host:6156".into(),
        }
    }

    #[test]
    fn managed_launch_wiring_requires_mcp_and_lifecycle_endpoints_to_agree() {
        let daemon = "ws://host:6155";
        let hook_base = "http://host:26156";
        let hooks = hook_commands("/usr/bin/marshal-shim", hook_base, false);
        let config = format!(
            "{CFG_BEGIN}\n{}{CFG_END}",
            config_block("shim", daemon, &hooks)
        );
        assert!(check_managed_wiring(&config, daemon, hook_base).is_ok());
        assert!(check_managed_wiring(&config, "ws://host:6155/wrong", hook_base).is_err());
        let old = config.replace(
            "codex-hook prompt-submit http://host:26156",
            "codex-hook prompt-submit http://host:6156",
        );
        assert!(
            check_managed_wiring(&old, daemon, hook_base)
                .unwrap_err()
                .to_string()
                .contains("prompt-submit")
        );
        assert!(validate_hook_base("https://host:26156").is_err());
        assert!(validate_hook_base("http://host;false").is_err());
    }

    #[test]
    fn codex_run_reads_the_endpoint_written_by_setup() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        assert_eq!(daemon_from_codex_config(&path).unwrap(), None);

        let daemon = "ws://fixture:26155";
        let hooks = hook_commands("marshal-shim", "http://fixture:26156", cfg!(windows));
        write_managed(
            &path,
            CFG_BEGIN,
            CFG_END,
            &config_block("marshal-shim", daemon, &hooks),
        )
        .unwrap();
        assert_eq!(
            daemon_from_codex_config(&path).unwrap().as_deref(),
            Some(daemon)
        );
    }

    #[test]
    fn normal_windows_install_versions_mcp_and_keeps_the_hook_launcher_stable() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("download.exe");
        let bin = root.path().join("bin");
        let mcp = root.path().join("mcp");
        std::fs::write(&source, b"first build").unwrap();
        let first = install_windows_images(&source, &bin, &mcp).unwrap();
        assert_eq!(
            Path::new(&first.launcher).file_name().unwrap(),
            format!("{}.exe", env!("CARGO_BIN_NAME")).as_str()
        );
        assert_eq!(
            Path::new(&first.mcp).file_name().unwrap(),
            format!(
                "{}-{}.exe",
                env!("CARGO_BIN_NAME"),
                file_digest(&source).unwrap()
            )
            .as_str()
        );
        #[cfg(windows)]
        let _locked_mcp = {
            use std::os::windows::fs::OpenOptionsExt;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&first.mcp)
                .unwrap();
            assert!(std::fs::write(&first.mcp, b"cannot replace active MCP").is_err());
            file
        };
        let repeated = install_windows_images(&source, &bin, &mcp).unwrap();
        assert_eq!(first.launcher, repeated.launcher);
        assert_eq!(first.mcp, repeated.mcp);

        std::fs::write(&source, b"second build").unwrap();
        let second = install_windows_images(&source, &bin, &mcp).unwrap();
        assert_eq!(second.launcher, first.launcher);
        assert_ne!(second.mcp, first.mcp);
        assert_eq!(std::fs::read(&first.mcp).unwrap(), b"first build");
        assert_eq!(std::fs::read(&second.mcp).unwrap(), b"second build");
        assert_eq!(std::fs::read(&second.launcher).unwrap(), b"second build");
        if env!("CARGO_BIN_NAME") == "marshal-client" {
            assert_eq!(
                std::fs::read(bin.join("marshal-shim.exe")).unwrap(),
                b"first build"
            );
        }

        let hooks = hook_commands(&second.launcher, "http://fixture:6156", true);
        let config = config_block(&second.mcp, "ws://fixture:6155", &hooks);
        let wiring = parse_wiring(&config).unwrap();
        assert_eq!(wiring.mcp_servers["marshal"]["command"], second.mcp);
        assert_eq!(
            wiring.hooks["SessionStart"][0]["hooks"][0]["command_windows"],
            hooks.ss
        );
        assert!(
            hooks
                .ss
                .starts_with(&shell_quote_executable(&second.launcher, true))
        );
    }

    #[test]
    fn managed_launch_wiring_survives_comment_removal_and_env_table_reformatting() {
        let daemon = "ws://fixture:6155";
        let hook_base = "http://fixture:6156";
        let hooks = hook_commands("/usr/bin/marshal-shim", hook_base, false);
        let config = config_block("/usr/bin/marshal-shim", daemon, &hooks);
        assert!(check_managed_wiring(&config, daemon, hook_base).is_ok());
        let reformatted = config.replace(
            "env = { MARSHAL_DAEMON_ADDRESS = \"ws://fixture:6155\", MARSHAL_HARNESS = \"codex\" }",
            "[mcp_servers.marshal.env]\nMARSHAL_HARNESS = 'codex'\nMARSHAL_DAEMON_ADDRESS = 'ws://fixture:6155'",
        );
        assert_ne!(config, reformatted);
        assert!(check_managed_wiring(&reformatted, daemon, hook_base).is_ok());
    }

    #[test]
    fn managed_launch_wiring_rejects_disabled_mcp_misplaced_hooks_and_invalid_toml() {
        let daemon = "ws://fixture:6155";
        let hook_base = "http://fixture:6156";
        let hooks = hook_commands("/usr/bin/marshal-shim", hook_base, false);
        let config = config_block("/usr/bin/marshal-shim", daemon, &hooks);
        let disabled = config.replace(
            "[mcp_servers.marshal]",
            "[mcp_servers.marshal]\nenabled = false",
        );
        assert!(check_managed_wiring(&disabled, daemon, hook_base).is_err());
        let misplaced = config.replace("codex-hook session-start ", "codex-hook session-end ");
        assert!(check_managed_wiring(&misplaced, daemon, hook_base).is_err());
        let invalid = format!("{CFG_BEGIN}\n{config}{CFG_END}\nthis is not TOML\n");
        assert!(check_managed_wiring(&invalid, daemon, hook_base).is_err());
        assert!(check_managed_wiring("", daemon, hook_base).is_err());
    }

    #[test]
    fn managed_launch_wiring_checks_the_platforms_effective_hook_command() {
        let daemon = "ws://fixture:6155";
        let hook_base = "http://fixture:6156";
        let hooks = hook_commands("shim", hook_base, false);
        let config = config_block("shim", daemon, &hooks);
        for windows_override in [false, true] {
            let changed = config
                .lines()
                .map(|line| {
                    let key = if windows_override {
                        "command_windows ="
                    } else {
                        "command ="
                    };
                    if line.trim_start().starts_with(key) {
                        line.replace("http://fixture:6156", "http://other:6156")
                    } else {
                        line.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                check_managed_wiring(&changed, daemon, hook_base).is_err(),
                windows_override == cfg!(windows)
            );
        }
    }

    #[test]
    fn generated_config_wires_and_pretrusts_session_end() {
        let hooks = test_hook_commands();
        let config = config_block("shim", "ws://host:6155", &hooks);
        assert!(config.contains("[[hooks.SessionEnd]]"));
        assert!(config.contains("command = \"shim codex-hook session-end http://host:6156\""));
        assert!(config.contains("timeout = 3"));

        let trust = trust_block(Path::new("/tmp/codex/config.toml"), &hooks);
        assert!(trust.contains(":session_end:0:0"));
        assert_eq!(trust.matches("trusted_hash = ").count(), 5);
        assert_ne!(
            hook_hash("session_end", None, &hooks.end, 3),
            hook_hash("session_end", None, &hooks.end, 600)
        );
    }

    #[test]
    fn windows_hook_commands_quote_program_files_executable_and_hash_that_identity() {
        let exe = r"C:\Program Files\marshal\marshal-shim.exe";
        let hooks = hook_commands(exe, "http://host:6156", true);
        assert_eq!(
            hooks.pre,
            r#""C:\Program Files\marshal\marshal-shim.exe" codex-hook pre-tool-use http://host:6156"#
        );

        let config = config_block(exe, "ws://host:6155", &hooks);
        assert!(config.contains(&format!("command_windows = {}", q(&hooks.pre))));
        let quoted_hash = hook_hash("pre_tool_use", None, &hooks.pre, 600);
        let unquoted_hash = hook_hash(
            "pre_tool_use",
            None,
            r"C:\Program Files\marshal\marshal-shim.exe codex-hook pre-tool-use http://host:6156",
            600,
        );
        assert_ne!(quoted_hash, unquoted_hash);
        assert!(
            trust_block(Path::new(r"C:\Users\test\.codex\config.toml"), &hooks)
                .contains(&q(&quoted_hash))
        );
    }

    #[test]
    fn windows_hook_commands_leave_space_free_executable_unquoted() {
        let exe = r"C:\ProgramData\marshal\marshal-shim.exe";
        let hooks = hook_commands(exe, "http://host:6156", true);
        assert_eq!(
            hooks.pre,
            r"C:\ProgramData\marshal\marshal-shim.exe codex-hook pre-tool-use http://host:6156"
        );

        let config = config_block(exe, "ws://host:6155", &hooks);
        assert!(config.contains(&format!("command_windows = {}", q(&hooks.pre))));
        assert!(
            trust_block(Path::new(r"C:\Users\test\.codex\config.toml"), &hooks)
                .contains(&q(&hook_hash("pre_tool_use", None, &hooks.pre, 600)))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_quoted_hook_command_survives_cmd_exe_parsing() {
        use std::os::windows::process::CommandExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let spaced_dir = temp.path().join("Program Files").join("marshal");
        std::fs::create_dir_all(&spaced_dir).expect("create spaced path");
        let executable = spaced_dir.join("marshal-shim.cmd");
        std::fs::write(&executable, "@exit /b 0\r\n").expect("write command fixture");

        let hooks = hook_commands(
            &executable.display().to_string(),
            "http://127.0.0.1:1",
            true,
        );
        let mut command = std::process::Command::new("cmd.exe");
        command
            .arg("/C")
            // Mirror Codex's Windows hook runner: cmd.exe parses a raw,
            // outer-quoted command tail itself. The outer pair survives cmd's
            // command-string parsing; the inner pair protects the executable.
            .raw_arg(format!(r#""{}""#, hooks.pre));
        let status = command
            .status()
            .expect("run quoted command through cmd.exe");
        assert!(status.success());
    }

    #[cfg(windows)]
    #[test]
    fn windows_space_free_hook_command_survives_cmd_exe_parsing() {
        use std::os::windows::process::CommandExt;

        // Exercise the exact space-free root used by the managed Windows
        // install. Windows' default temp path may use a short-name component
        // containing `~`, which is intentionally treated as shell-sensitive.
        let temp = tempfile::Builder::new()
            .prefix("marshal-hook-")
            .tempdir_in(r"C:\ProgramData")
            .expect("tempdir under managed install root");
        let executable = temp.path().join("marshal-shim.cmd");
        let executable = executable.display().to_string();
        assert!(
            !executable.chars().any(char::is_whitespace),
            "Windows CI temp path must be space-free for this regression test"
        );
        std::fs::write(&executable, "@exit /b 0\r\n").expect("write command fixture");

        let hooks = hook_commands(&executable, "http://127.0.0.1:1", true);
        assert!(!hooks.pre.starts_with('"'));

        let mut command = std::process::Command::new("cmd.exe");
        command
            .arg("/C")
            // Mirror Codex's Windows hook runner. The command tail needs no
            // nested executable quotes when the installed path has no spaces.
            .raw_arg(format!(r#""{}""#, hooks.pre));
        let status = command
            .status()
            .expect("run space-free command through cmd.exe");
        assert!(status.success());
    }
}
