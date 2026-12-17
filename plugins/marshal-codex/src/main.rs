//! Attach to Codex by default. Only the explicit managed launcher owns processes.
mod codex_bridge;
use anyhow::{Context, Result};
use marshal_shim::{codex_config as codex_setup, codex_hook, daemon_address, init_logging};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    match command {
        Some("--version" | "-V") => {
            println!("marshal-codex {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("managed-run") => return codex_bridge::run_codex(&args[1..]),
        #[cfg(windows)]
        Some("codex-server") => return codex_bridge::run_server_command(&args[1..]),
        Some("reload-mcp") => {
            let home = args.get(1).context("missing Codex home")?;
            if codex_bridge::reload_mcp_for_home(home.as_ref())? {
                println!("reloaded");
            }
            return Ok(());
        }
        _ => {}
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    match command {
        Some("codex-presence-observer") => {
            runtime.block_on(codex_bridge::observe_presence(&args[1..]))
        }
        Some("codex-bridge") => runtime.block_on(codex_bridge::run(&args[1..], false)),
        _ => runtime.block_on(codex_bridge::run(&args, true)),
    }
}
