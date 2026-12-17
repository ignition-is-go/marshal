//! Native Codex integration. Only the service connects to Marshal and Codex.
mod codex_bridge;
mod codex_hook;
mod codex_setup;
mod ipc;

// Reuse protocol definitions and request handlers directly from the workspace.
// Neither the shim binary nor its launcher is part of this process.
#[allow(dead_code)]
#[path = "../../../crates/shim/src/activity.rs"]
mod activity;
#[allow(dead_code)]
#[path = "../../../crates/shim/src/link.rs"]
mod link;
#[allow(dead_code)]
#[path = "../../../crates/shim/src/mcp.rs"]
mod mcp;
#[path = "../../../crates/shim/src/tools.rs"]
mod tools;

use anyhow::{Context, Result};

fn init_logging() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
}

fn daemon_address() -> String {
    std::env::var("MARSHAL_DAEMON_ADDRESS").unwrap_or_else(|_| "ws://localhost:6155".into())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    match command {
        Some("--version" | "-V") => {
            println!("marshal-codex {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("marshal-codex serve [--daemon WS_URL] [--socket PATH | --endpoint WS_URL] [--retain THREAD_ID]...
marshal-codex setup [--daemon WS_URL] [--replace-shim]
marshal-codex uninstall
marshal-codex doctor
marshal-codex mcp
marshal-codex hook EVENT");
            return Ok(());
        }
        Some("setup") => return codex_setup::configure(&args[1..], false),
        Some("uninstall") => return codex_setup::configure(&args[1..], true),
        Some("serve") | None => {
            return tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(codex_bridge::run(args.get(1..).unwrap_or_default()));
        }
        _ => {}
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = match command {
        Some("mcp") => runtime.block_on(ipc::mcp()),
        Some("hook") => runtime.block_on(ipc::hook(args.get(1).context("missing hook event")?)),
        Some("doctor") => runtime.block_on(ipc::doctor()),
        _ => anyhow::bail!("Unknown command. Try marshal-codex --help"),
    };
    // A pending stdio read must not prevent exit after a service disconnect.
    runtime.shutdown_background();
    result
}
