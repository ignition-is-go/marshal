use std::env;
use std::process;

use anyhow::Result;
use log::{error, info};
use tokio::sync::broadcast;

use marshal_slack::config::Config;
use marshal_slack::runner::BridgeRunner;

const HELP_TEXT: &str = "\
marshal-slack — Slack Socket Mode bridge for marshal-server

USAGE:
    marshal-slack [OPTIONS]

OPTIONS:
    -h, --help       Print help information
    -V, --version    Print version information

ENVIRONMENT VARIABLES:
    SLACK_APP_TOKEN          Slack App-level token (xapp-...) [required]
    SLACK_BOT_TOKEN          Slack Bot User OAuth token (xoxb-...) [required]
    MARSHAL_SERVER_ADDRESS   Address of marshal-server (default: ws://127.0.0.1:6155)
    SLACK_API_BASE           Slack Web API base URL (default: https://slack.com/api)
    SLACK_ALLOWED_CHANNELS   Comma-separated list of allowed Slack channel IDs
    MARSHAL_SLACK_STATE_DIR  Directory for persistent ledger state
    MARSHAL_SLACK_ROOM_PREFIX Prefix for Slack channel rooms (default: slack-)
    MARSHAL_SLACK_SESSION_ID Bridge session ID in Marshal mesh (default: marshal-slack)
";

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();

    if let Some(arg) = env::args().nth(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{HELP_TEXT}");
                process::exit(0);
            }
            "-V" | "--version" => {
                println!("marshal-slack {}", env!("CARGO_PKG_VERSION"));
                process::exit(0);
            }
            unknown => {
                eprintln!("error: unrecognized argument '{unknown}'\n\n{HELP_TEXT}");
                process::exit(1);
            }
        }
    }

    let config = match Config::from_env() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("configuration error: {err}");
            process::exit(1);
        }
    };

    info!("starting marshal-slack with config: {:?}", config);

    let runner = match BridgeRunner::start(config).await {
        Ok(r) => r,
        Err(err) => {
            error!("failed to start bridge runner: {err}");
            process::exit(1);
        }
    };

    let (shutdown_tx, _) = broadcast::channel::<()>(1);
    let shutdown_rx1 = shutdown_tx.subscribe();
    let shutdown_rx2 = shutdown_tx.subscribe();

    let socket_mode_task = {
        let runner = Arc::clone(&runner);
        tokio::spawn(async move {
            if let Err(err) = runner.run_socket_mode_loop(shutdown_rx1).await {
                error!("socket mode loop error: {err}");
            }
        })
    };

    let outbound_task = {
        let runner = Arc::clone(&runner);
        tokio::spawn(async move {
            if let Err(err) = runner.run_outbound_watcher_loop(shutdown_rx2).await {
                error!("outbound watcher loop error: {err}");
            }
        })
    };

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("received SIGINT (Ctrl-C), shutting down");
        }
        _ = wait_sigterm() => {
            info!("received SIGTERM, shutting down");
        }
    }

    let _ = shutdown_tx.send(());
    let _ = tokio::join!(socket_mode_task, outbound_task);

    info!("marshal-slack bridge stopped cleanly");
    Ok(())
}

use std::sync::Arc;

async fn wait_sigterm() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut sig) = signal(SignalKind::terminate()) {
            sig.recv().await;
            return;
        }
    }
    std::future::pending::<()>().await;
}
