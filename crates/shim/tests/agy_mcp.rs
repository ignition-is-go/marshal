//! The agy MCP server's instructions name the exact watch command.
use myko_server::{BlackholePersister, MykoServer};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_instructions_name_the_watch_for_the_daemon_this_server_uses() {
    marshal_entities::link();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let server = Arc::new(
        MykoServer::builder()
            .with_bind_addr(address)
            .with_default_persister(Arc::new(BlackholePersister))
            .build(),
    );
    let run = tokio::spawn(async move { server.run().await });
    // Installed address files take precedence over env; isolate from the live daemon.
    let config = tempfile::tempdir().unwrap();
    let hook_base = "http://127.0.0.1:9";
    let mut shim = Command::new(env!("CARGO_BIN_EXE_marshal-shim"))
        .env("XDG_CONFIG_HOME", config.path())
        .env("HOME", config.path())
        .env("APPDATA", config.path())
        .env("PROGRAMDATA", config.path())
        .env("MARSHAL_HARNESS", "agy")
        .env("MARSHAL_DAEMON_ADDRESS", format!("ws://{address}"))
        .env("MARSHAL_BASE_URL", hook_base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(
        shim.stdin.as_mut().unwrap(),
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "agy-instructions", "version": "1"},
        }})
    )
    .unwrap();
    let mut reader = BufReader::new(shim.stdout.take().unwrap());
    let instructions = loop {
        let mut line = String::new();
        assert_ne!(
            reader.read_line(&mut line).unwrap(),
            0,
            "shim closed stdout"
        );
        let response: Value = serde_json::from_str(&line).unwrap();
        if response.get("id").is_some() {
            break response["result"]["instructions"]
                .as_str()
                .unwrap()
                .to_string();
        }
    };
    let _ = shim.kill();
    let _ = shim.wait();
    run.abort();

    assert!(instructions.contains("Antigravity CLI"), "{instructions}");
    assert!(
        instructions.contains("$ANTIGRAVITY_CONVERSATION_ID"),
        "{instructions}"
    );
    // A bare `marshal-shim watch --once` resolves its own daemon, which in a
    // sandbox or with a custom address is not the one this session is on.
    assert!(
        instructions.contains(&format!(" watch {hook_base} --once`")),
        "{instructions}"
    );
    assert!(
        instructions.contains(env!("CARGO_BIN_EXE_marshal-shim")),
        "{instructions}"
    );
}
