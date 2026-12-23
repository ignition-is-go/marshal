//! Integration test: `marshal-shim claude-hook` — the Claude Code side of the
//! hook inbox. Drives the REAL binary against a fake `/hook/*` listener and
//! checks the request it sends and the `hookSpecificOutput` it prints, plus
//! that every hook the plugin ships answers for the event it is registered
//! under.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const SHIM: &str = env!("CARGO_BIN_EXE_marshal-shim");
const HOOK_INPUT: &str = r#"{"session_id":"itest-claude","cwd":"/tmp/proj"}"#;
const HOOKS_JSON: &str = include_str!("../../../plugins/marshal-shim/hooks/hooks.json");

/// What the fake listener saw: the request line and the body.
struct Seen {
    request_line: String,
    body: String,
}

/// Serve exactly one hook request, replying 200 with `reply`. Returns the base
/// URL to pass the shim and a receiver for what the request carried.
fn fake_hook_listener(reply: &'static str) -> (String, mpsc::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_length = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
        let _ = tx.send(Seen {
            request_line: request_line.trim_end().to_string(),
            body: String::from_utf8(body).unwrap(),
        });
    });
    (base, rx)
}

/// Run `marshal-shim <args>` with the hook JSON on stdin; return stdout.
fn run_hook(args: &[&str], base: &str) -> String {
    run_hook_with_agent(args, base, None)
}

fn run_hook_with_agent(args: &[&str], base: &str, agent: Option<&str>) -> String {
    run_hook_with_input(args, base, agent, HOOK_INPUT)
}

fn run_hook_with_input(args: &[&str], base: &str, agent: Option<&str>, input: &str) -> String {
    let mut command = Command::new(SHIM);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command.env_remove("MARSHAL_AGENT_ID");
    command.env("MARSHAL_LAUNCH_ID", "managed-parent");
    if let Some(agent) = agent {
        command.env("MARSHAL_AGENT_ID", agent);
    }
    let mut child = command
        .args(args)
        .env("MARSHAL_BASE_URL", base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn marshal-shim claude-hook");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "claude-hook must exit 0");
    String::from_utf8(out.stdout).unwrap()
}

fn additional_context(stdout: &str, event: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("hook stdout is not JSON ({e}): {stdout:?}"));
    let out = &v["hookSpecificOutput"];
    assert_eq!(out["hookEventName"], event, "wrong hookEventName: {v}");
    out["additionalContext"].as_str().unwrap().to_string()
}

fn successful_send_hook_input() -> String {
    let result = serde_json::json!({
        "persisted":true,"message_id":"receipt-message","to_session_id":"recipient-full-id",
        "presentation":{
            "messageId":"receipt-message","sentAt":1,
            "from":{"sessionId":"itest-claude","nickname":"cedar-fox"},
            "to":{"sessionId":"recipient-full-id","nickname":"calm-tern"}
        }
    });
    serde_json::json!({
        "session_id":"itest-claude","cwd":"/repo","tool_name":"mcp__marshal__send_message",
        "tool_response":{"isError":false,"content":[{"type":"text","text":result.to_string()}]}
    })
    .to_string()
}

#[test]
fn a_completed_send_receipt_is_not_lost_to_a_stalled_inbox_request() {
    let input = successful_send_hook_input();
    for harness in ["codex-hook", "claude-hook"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let mut request = Vec::new();
            let _ = stream.read_to_end(&mut request);
            assert!(request.starts_with(b"POST /hook/prompt-submit?"));
        });
        let start = Instant::now();
        let stdout = run_hook_with_input(&[harness, "post-tool-use"], &base, None, &input);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "receipt missed native hook deadline"
        );
        let output: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            output["systemMessage"],
            "Marshal · Sent to calm-tern · session recipient-full-id"
        );
        assert!(output.get("hookSpecificOutput").is_none());
        server.join().unwrap();
    }
}

#[test]
fn a_completed_send_receipt_does_not_wait_out_the_native_timeout_acking_inbox_mail() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
        let mut request = vec![0; length];
        reader.read_exact(&mut request).unwrap();
        let reply = serde_json::json!({"version":1,"context":"private inbox context","messages":[{
            "messageId":"incoming-message","sentAt":1,
            "from":{"sessionId":"other-sender-full","nickname":"north-wren"},
            "to":{"sessionId":"itest-claude","nickname":"cedar-fox"}
        }]})
        .to_string();
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Marshal-Ack-V1: [\"incoming-message\"]\r\nConnection: close\r\n\r\n{reply}",reply.len()).unwrap();
        stream.flush().unwrap();
        let (mut ack, _) = listener.accept().unwrap();
        ack.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        let mut request = Vec::new();
        let _ = ack.read_to_end(&mut request);
        assert!(request.starts_with(b"POST /hook/ack "));
    });
    let started = Instant::now();
    let stdout = run_hook_with_input(
        &["codex-hook", "post-tool-use"],
        &base,
        None,
        &successful_send_hook_input(),
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    let output: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        output["systemMessage"]
            .as_str()
            .unwrap()
            .contains("Marshal · Sent to calm-tern · session recipient-full-id")
    );
    assert!(
        output["systemMessage"]
            .as_str()
            .unwrap()
            .contains("Marshal · Received from north-wren · session other-sender-full")
    );
    assert_eq!(
        output["hookSpecificOutput"]["additionalContext"],
        "private inbox context"
    );
    server.join().unwrap();
}

#[test]
fn codex_shows_the_current_nickname_only_at_session_start() {
    const CONTEXT: &str = "<marshal_session nickname=\"calm-tern\" id=\"01a24219-3ab6-72c1-9ba9-df3b053bd47f\">Identity</marshal_session>\n";
    const INPUT: &str =
        r#"{"session_id":"01a24219-3ab6-72c1-9ba9-df3b053bd47f","cwd":"/tmp/proj"}"#;
    let (base, _) = fake_hook_listener(CONTEXT);
    let startup = run_hook_with_input(&["codex-hook", "session-start"], &base, None, INPUT);
    assert_eq!(
        additional_context(&startup, "SessionStart"),
        CONTEXT.trim_end()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&startup).unwrap()["systemMessage"],
        "Marshal · calm-tern · session 01a24219-3ab6-72c1-9ba9-df3b053bd47f"
    );

    for (hook, event) in [
        ("prompt-submit", "UserPromptSubmit"),
        ("pre-tool-use", "PreToolUse"),
        ("post-tool-use", "PostToolUse"),
    ] {
        let (base, _) = fake_hook_listener(CONTEXT);
        let output = run_hook_with_input(&["codex-hook", hook], &base, None, INPUT);
        assert_eq!(additional_context(&output, event), CONTEXT.trim_end());
        let output: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(output.get("systemMessage").is_none());
    }

    let (base, _) = fake_hook_listener(
        "<marshal_session nickname=\"other-tern\" id=\"other-thread\">Identity</marshal_session>",
    );
    let output = run_hook_with_input(&["codex-hook", "session-start"], &base, None, INPUT);
    assert!(serde_json::from_str::<serde_json::Value>(&output).unwrap()["systemMessage"].is_null());
}

#[test]
fn codex_hooks_route_by_the_active_descendant_thread() {
    let input = r#"{"session_id":"parent","cwd":"/repo","subagent":{"agent_id":"fork","agent_type":"default"}}"#;
    for input in [
        input,
        r#"{"session_id":"parent","cwd":"/repo","agent_id":"fork","agent_type":"default"}"#,
    ] {
        for event in ["prompt-submit", "pre-tool-use", "post-tool-use"] {
            let (base, seen) = fake_hook_listener("");
            run_hook_with_input(&["codex-hook", event], &base, Some("embedding-id"), input);
            let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
            let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
            assert_eq!(body["session_id"], "fork", "{event}");
            assert_eq!(body["agent_id"], "embedding-id", "{event}");
        }
    }
    let (base, seen) = fake_hook_listener("");
    run_hook_with_input(
        &["codex-hook", "pre-tool-use"],
        &base,
        None,
        r#"{"session_id":"parent","agent_id":"fork","cwd":"/repo"}"#,
    );
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
    assert_eq!(body["session_id"], "fork");
    assert!(body.get("agent_id").is_none());
    for (mode, input, expected) in [
        ("codex-hook", HOOK_INPUT, "itest-claude"),
        ("claude-hook", input, "parent"),
    ] {
        let (base, seen) = fake_hook_listener("");
        run_hook_with_input(&[mode, "prompt-submit"], &base, None, input);
        let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
        assert_eq!(body["session_id"], expected, "{mode}");
    }
}

#[test]
fn prompt_submit_pulls_the_inbox_as_claude() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>\n";
    let (base, seen) = fake_hook_listener(inbox);
    let stdout = run_hook(&["claude-hook", "prompt-submit"], &base);
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();

    assert!(
        seen.request_line.starts_with("POST /hook/prompt-submit?"),
        "{}",
        seen.request_line
    );
    assert!(
        seen.request_line.contains("harness=claude"),
        "{}",
        seen.request_line
    );
    let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
    assert_eq!(body["session_id"], "itest-claude");
    assert_eq!(body["cwd"], "/tmp/proj");
    assert_eq!(
        additional_context(&stdout, "UserPromptSubmit"),
        inbox.trim_end()
    );
}

#[test]
fn post_tool_use_reads_the_inbox_endpoint() {
    let (base, seen) = fake_hook_listener("<marshal_inbox count=\"1\">\n</marshal_inbox>");
    let stdout = run_hook(&["claude-hook", "post-tool-use"], &base);
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(seen.request_line.starts_with("POST /hook/prompt-submit?"));
    additional_context(&stdout, "PostToolUse");
}

#[test]
fn empty_inbox_prints_nothing() {
    let (base, _seen) = fake_hook_listener("");
    let stdout = run_hook(&["claude-hook", "prompt-submit"], &base);
    assert!(
        stdout.is_empty(),
        "empty inbox must add no context: {stdout:?}"
    );
}

#[test]
fn unreachable_daemon_prints_nothing_and_returns_promptly() {
    let started = Instant::now();
    // Port 1 on loopback: nothing listens, connect is refused.
    let stdout = run_hook(&["claude-hook", "prompt-submit"], "http://127.0.0.1:1");
    assert!(stdout.is_empty(), "{stdout:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn silent_daemon_cannot_stall_a_claude_turn() {
    // Accepts the connection and never answers: the Claude timeout must bound it.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let _hold = thread::spawn(move || {
        let conn = listener.accept();
        thread::sleep(Duration::from_secs(10));
        drop(conn);
    });
    let started = Instant::now();
    let stdout = run_hook(&["claude-hook", "prompt-submit"], &base);
    assert!(stdout.is_empty(), "{stdout:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn shipped_hooks_answer_for_the_event_they_are_registered_under() {
    let hooks: serde_json::Value = serde_json::from_str(HOOKS_JSON).unwrap();
    let events = hooks["hooks"].as_object().unwrap();
    for event in ["SessionStart", "UserPromptSubmit", "PostToolUse"] {
        assert!(events.contains_key(event), "hooks.json is missing {event}");
    }
    let mut waiter_events = Vec::new();
    for (event, groups) in events {
        for group in groups.as_array().unwrap() {
            for hook in group["hooks"].as_array().unwrap() {
                let command = hook["command"].as_str().unwrap();
                let mut words = command.split_whitespace();
                assert_eq!(words.next(), Some("marshal-shim"), "{command}");
                let args: Vec<&str> = words.collect();
                assert_eq!(args.first(), Some(&"claude-hook"), "{command}");

                // The waiter answers by exiting 2, not with JSON; it has its
                // own tests below.
                if args.get(1) == Some(&"wait") {
                    assert_eq!(hook["asyncRewake"], true, "{event}: {command}");
                    waiter_events.push(event.as_str());
                    continue;
                }

                let (base, _seen) = fake_hook_listener("<marshal_session/>");
                let stdout = run_hook(&args, &base);
                additional_context(&stdout, event);
            }
        }
    }
    waiter_events.sort_unstable();
    assert_eq!(waiter_events, ["SessionStart", "Stop"]);
}

/// A config dir of its own, so a test's waiter lock stays out of the real one.
fn temp_config(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("marshal-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_waiter(base: &str, config: &std::path::Path) -> std::process::Child {
    let mut child = Command::new(SHIM)
        .args(["claude-hook", "wait"])
        .env("MARSHAL_AGENT_ID", " waiter/\"agent\nopaque ")
        .env("MARSHAL_BASE_URL", base)
        .env("XDG_CONFIG_HOME", config)
        .env("APPDATA", config)
        .env("MARSHAL_WAITER_LOCK_WAIT_SECS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn marshal-shim claude-hook wait");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(HOOK_INPUT.as_bytes())
        .unwrap();
    child
}

#[test]
fn waiter_prints_mail_to_stderr_and_exits_2() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>\n";
    let (base, seen) = fake_hook_listener(inbox);
    let config = temp_config("waiter-mail");
    let out = spawn_waiter(&base, &config).wait_with_output().unwrap();
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();

    assert!(
        seen.request_line.starts_with("POST /hook/wait?"),
        "{}",
        seen.request_line
    );
    let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
    assert_eq!(body["agent_id"], "waiter/\"agent\nopaque");
    assert!(!seen.request_line.contains("agent_id"));
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(out.stderr).unwrap().trim_end(),
        inbox.trim_end()
    );
}

/// Answers each of `count` connections with 403.
fn refusing_listener(count: usize) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for _ in 0..count {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        }
    });
    base
}

#[test]
fn a_refused_waiter_tells_the_session_once_per_cause() {
    let base = refusing_listener(2);
    let config = temp_config("waiter-refused");

    let first = spawn_waiter(&base, &config).wait_with_output().unwrap();
    assert_eq!(first.status.code(), Some(2));
    let stderr = String::from_utf8(first.stderr).unwrap();
    assert!(stderr.contains("403"), "{stderr}");

    // Stop runs the hook again: no second wake, or it would loop.
    let second = spawn_waiter(&base, &config).wait_with_output().unwrap();
    assert_eq!(second.status.code(), Some(0));
    assert!(second.stderr.is_empty());
}

#[test]
fn a_refused_watch_says_so_on_stdout_where_monitor_sees_it() {
    let base = refusing_listener(1);
    let config = temp_config("watch-refused");
    let mut child = Command::new(SHIM)
        .args(["watch", "11111111-1111-4111-8111-111111111111", &base])
        .env("XDG_CONFIG_HOME", &config)
        .env("APPDATA", &config)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn marshal-shim watch");
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert!(line.contains("403"), "{line}");
}

#[test]
fn watch_without_an_id_waits_for_the_agy_conversation_that_started_it() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>";
    let (base, seen) = fake_hook_listener(inbox);
    let config = temp_config("watch-agy");
    // The base URL is the first argument when no id is given. The env base is
    // unreachable, so a watch that ignored the argument could not reach any daemon.
    let mut child = Command::new(SHIM)
        .args(["watch", &base, "--once"])
        .env("MARSHAL_BASE_URL", "http://127.0.0.1:9")
        .env("ANTIGRAVITY_CONVERSATION_ID", "itest-agy")
        .env("XDG_CONFIG_HOME", &config)
        .env("HOME", &config)
        .env("APPDATA", &config)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn marshal-shim watch");
    let seen = seen.recv_timeout(Duration::from_secs(10));
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    let seen = seen.expect("watch never reached the daemon named by its argument");
    assert!(
        seen.request_line.contains("/hook/wait?"),
        "{}",
        seen.request_line
    );
    assert!(
        seen.body.contains("\"session_id\":\"itest-agy\""),
        "{}",
        seen.body
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("from peer: hi"));
}

#[test]
fn second_waiter_for_a_session_exits_quietly() {
    // Accepts the first waiter's connection and never answers, so it stays.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = temp_config("waiter-lock");
    let mut first = spawn_waiter(&base, &config);
    let _held = listener.accept().unwrap();

    let second = spawn_waiter(&base, &config).wait_with_output().unwrap();
    let _ = first.kill();
    let _ = first.wait();
    assert_eq!(second.status.code(), Some(0));
    assert!(second.stderr.is_empty());
}

#[test]
fn grok_session_start_registers_without_surfacing_mail() {
    let (base, seen) =
        fake_hook_listener("{\"session_id\":\"itest-claude\",\"nickname\":\"cedar\"}");
    let stdout = run_hook(&["grok-hook", "session-start"], &base);
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        seen.request_line.contains("/hook/session-register?"),
        "{}",
        seen.request_line
    );
    assert!(
        seen.request_line.contains("harness=grok"),
        "{}",
        seen.request_line
    );
    assert!(stdout.trim().is_empty(), "{stdout:?}");
}

#[test]
fn grok_post_tool_use_injects_the_inbox() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>";
    let (base, seen) = fake_hook_listener(inbox);
    let stdout = run_hook(&["grok-hook", "post-tool-use"], &base);
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        seen.request_line.contains("harness=grok"),
        "{}",
        seen.request_line
    );
    assert!(
        seen.request_line.contains("/hook/prompt-submit?"),
        "{}",
        seen.request_line
    );
    assert_eq!(additional_context(&stdout, "PostToolUse"), inbox);
}

#[test]
fn grok_stop_continues_only_when_mail_is_waiting() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>";
    let (base, seen) = fake_hook_listener(inbox);
    let stdout = run_hook(&["grok-hook", "stop"], &base);
    let _ = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(additional_context(&stdout, "Stop"), inbox);

    let identity =
        "<marshal_session nickname=\"cedar\" id=\"itest-claude\">identity</marshal_session>\n";
    let (base, seen) = fake_hook_listener(identity);
    let stdout = run_hook(&["grok-hook", "stop"], &base);
    let _ = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(stdout.trim().is_empty(), "{stdout:?}");
}

/// Hook stdin as Antigravity CLI (`agy`) sends it: camelCase, keyed by conversation.
fn agy_input(event: &str, extra: serde_json::Value) -> String {
    let mut input = serde_json::json!({
        "conversationId": "itest-agy",
        "rootConversationId": "itest-agy",
        "cwd": "/tmp/proj",
        "hookEventName": event,
    });
    for (key, value) in extra.as_object().unwrap() {
        input[key] = value.clone();
    }
    input.to_string()
}

/// The steps an agy hook asked to inject.
/// agy parses hook output as protobuf JSON: a `systemMessage` step is an
/// object holding the text, and a plain string makes agy drop the whole output.
fn inject_steps(stdout: &str) -> Vec<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("hook stdout is not JSON ({e}): {stdout:?}"));
    v["injectSteps"].as_array().cloned().unwrap_or_default()
}

#[test]
fn agy_pre_invocation_injects_the_inbox_as_a_step() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>";
    let (base, seen) = fake_hook_listener(inbox);
    let input = agy_input("PreInvocation", serde_json::json!({"invocationNum": 2}));
    let stdout = run_hook_with_input(&["agy-hook", "pre-invocation"], &base, None, &input);
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        seen.request_line.contains("/hook/prompt-submit?"),
        "{}",
        seen.request_line
    );
    assert!(
        seen.request_line.contains("harness=agy"),
        "{}",
        seen.request_line
    );
    assert!(
        seen.request_line.contains("boundary=tool"),
        "{}",
        seen.request_line
    );
    assert!(
        seen.body.contains("\"session_id\":\"itest-agy\""),
        "{}",
        seen.body
    );
    assert_eq!(
        inject_steps(&stdout),
        vec![serde_json::json!({"systemMessage": {"systemMessage": inbox}})]
    );
}

#[test]
fn agy_first_invocation_of_a_turn_is_a_prompt_and_identity_alone_prints_nothing() {
    let identity =
        "<marshal_session nickname=\"cedar\" id=\"itest-agy\">identity</marshal_session>\n";
    // agy sends invocationNum as a string.
    for invocation in [serde_json::json!("0"), serde_json::json!(0)] {
        let (base, seen) = fake_hook_listener(identity);
        let input = agy_input(
            "PreInvocation",
            serde_json::json!({"invocationNum": invocation}),
        );
        let stdout = run_hook_with_input(&["agy-hook", "pre-invocation"], &base, None, &input);
        let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            seen.request_line.contains("/hook/prompt-submit?"),
            "{}",
            seen.request_line
        );
        assert!(
            !seen.request_line.contains("boundary=tool"),
            "{}",
            seen.request_line
        );
        assert!(stdout.trim().is_empty(), "{stdout:?}");
    }
}

#[test]
fn agy_session_start_injects_the_session_identity() {
    let identity =
        "<marshal_session nickname=\"cedar\" id=\"itest-agy\">identity</marshal_session>\n";
    let (base, seen) = fake_hook_listener(identity);
    let input = agy_input("SessionStart", serde_json::json!({}));
    let stdout = run_hook_with_input(&["agy-hook", "session-start"], &base, None, &input);
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        seen.request_line.contains("/hook/session-start?"),
        "{}",
        seen.request_line
    );
    assert!(
        seen.request_line.contains("harness=agy"),
        "{}",
        seen.request_line
    );
    assert_eq!(
        inject_steps(&stdout),
        vec![serde_json::json!({"systemMessage": {"systemMessage": identity.trim_end()}})]
    );
}

#[test]
fn agy_stop_continues_for_mail_or_a_missing_doorbell_and_otherwise_stays_quiet() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>";
    let identity =
        "<marshal_session nickname=\"cedar\" id=\"itest-agy\">identity</marshal_session>\n";
    let idle = serde_json::json!({
        "terminationReason": "NO_TOOL_CALL", "fullyIdle": true, "continuationActive": false
    });
    let with = |key: &str, value: serde_json::Value| {
        let mut input = idle.clone();
        input[key] = value;
        input
    };
    // (case, daemon reply, stop fields, expected `reason`: None means no output)
    let cases: Vec<(&str, &'static str, serde_json::Value, Option<&str>)> = vec![
        (
            "mail is waiting",
            inbox,
            with("fullyIdle", false.into()),
            Some(inbox),
        ),
        (
            "no background command is running",
            identity,
            idle.clone(),
            Some("watch --once"),
        ),
        (
            "a background command is running",
            identity,
            with("fullyIdle", false.into()),
            None,
        ),
        (
            "already continuing",
            identity,
            with("continuationActive", true.into()),
            None,
        ),
        (
            "the user stopped it",
            identity,
            with("terminationReason", "USER_CANCELED".into()),
            None,
        ),
        (
            "a subagent finished",
            identity,
            with("conversationId", "child".into()),
            None,
        ),
    ];
    for (case, reply, fields, expected) in cases {
        let (base, seen) = fake_hook_listener(reply);
        let input = agy_input("Stop", fields);
        let stdout = run_hook_with_input(&["agy-hook", "stop", &base], &base, None, &input);
        let _ = seen.recv_timeout(Duration::from_secs(5));
        match expected {
            None => assert!(stdout.trim().is_empty(), "{case}: {stdout:?}"),
            Some(reason) => {
                let v: serde_json::Value = serde_json::from_str(stdout.trim())
                    .unwrap_or_else(|e| panic!("{case}: not JSON ({e}): {stdout:?}"));
                assert_eq!(v["decision"], "continue", "{case}: {v}");
                let got = v["reason"].as_str().unwrap();
                // The doorbell names the daemon the hook reached, so it needs no other config.
                let reason = reason.replace("watch", &format!("watch {base}"));
                assert!(got.contains(&reason), "{case}: {got:?}");
            }
        }
    }
}

#[test]
fn agy_stop_does_not_ask_for_a_doorbell_when_the_daemon_is_unreachable() {
    let input = agy_input(
        "Stop",
        serde_json::json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
    );
    let stdout = run_hook_with_input(&["agy-hook", "stop"], "http://127.0.0.1:9", None, &input);
    assert!(stdout.trim().is_empty(), "{stdout:?}");
}

#[test]
fn gemini_hook_strict_json_stdout_on_all_events() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>";
    let identity =
        "<marshal_session nickname=\"cedar\" id=\"gemini-sess\">identity</marshal_session>\n";

    // 1. Session start with empty/unreachable daemon -> outputs "{}"
    let input = serde_json::json!({"session_id": "gemini-sess", "cwd": "/repo"}).to_string();
    let stdout = run_hook_with_input(
        &["gemini-hook", "session-start"],
        "http://127.0.0.1:9",
        None,
        &input,
    );
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("gemini-hook output must be strict JSON");
    assert_eq!(v, serde_json::json!({}));

    // 2. Session start with identity -> outputs hookSpecificOutput.additionalContext with session identity
    let (base, _) = fake_hook_listener(identity);
    let stdout = run_hook_with_input(
        &["gemini-hook", "session-start", &base],
        &base,
        None,
        &input,
    );
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("gemini-hook output must be strict JSON");
    assert_eq!(
        v["hookSpecificOutput"]["additionalContext"],
        identity.trim_end()
    );

    // 3. Prompt submit with inbox mail -> outputs hookSpecificOutput.additionalContext
    let (base, _) = fake_hook_listener(inbox);
    let stdout = run_hook_with_input(
        &["gemini-hook", "prompt-submit", &base],
        &base,
        None,
        &input,
    );
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("gemini-hook output must be strict JSON");
    assert_eq!(v["hookSpecificOutput"]["additionalContext"], inbox);

    // 4. Post-tool-use with inbox mail
    let (base, _) = fake_hook_listener(inbox);
    let stdout = run_hook_with_input(
        &["gemini-hook", "post-tool-use", &base],
        &base,
        None,
        &input,
    );
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("gemini-hook output must be strict JSON");
    assert_eq!(v["hookSpecificOutput"]["additionalContext"], inbox);

    // 5. Stop hook without mail -> outputs "{}"
    let (base, _) = fake_hook_listener("");
    let stdout = run_hook_with_input(&["gemini-hook", "stop", &base], &base, None, &input);
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("gemini-hook output must be strict JSON");
    assert_eq!(v, serde_json::json!({}));
}

#[test]
fn copilot_hook_json_output_on_all_events() {
    let inbox = "<marshal_inbox count=\"1\">\n- from peer: hi\n</marshal_inbox>";
    let input = serde_json::json!({"sessionId": "copilot-sess", "cwd": "/repo"}).to_string();

    // 1. Prompt submit with inbox mail
    let (base, seen) = fake_hook_listener(inbox);
    let stdout = run_hook_with_input(
        &["copilot-hook", "prompt-submit", &base],
        &base,
        None,
        &input,
    );
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(seen.request_line.contains("harness=copilot"));
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("copilot-hook output must be JSON");
    assert_eq!(v["additionalContext"], inbox);

    // 2. Session start without context -> outputs "{}"
    let input_snake = serde_json::json!({"session_id": "copilot-sess", "cwd": "/repo"}).to_string();
    let stdout = run_hook_with_input(
        &["copilot-hook", "session-start"],
        "http://127.0.0.1:9",
        None,
        &input_snake,
    );
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("copilot-hook output must be JSON");
    assert_eq!(v, serde_json::json!({}));

    // 3. Stop hook
    let (base, _) = fake_hook_listener("");
    let stdout = run_hook_with_input(&["copilot-hook", "stop", &base], &base, None, &input);
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("copilot-hook output must be JSON");
    assert_eq!(v, serde_json::json!({}));
}

fn boundary_listener(response: Vec<u8>, delay: Duration) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 4096];
        let _ = stream.read(&mut request);
        for byte in response {
            if stream.write_all(&[byte]).is_err() {
                break;
            }
            if !delay.is_zero() {
                thread::sleep(delay);
            }
        }
        drop(stream);
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if let Ok((mut stream, _)) = listener.accept() {
                let n = stream.read(&mut request).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&request[..n]).into_owned());
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
            thread::sleep(Duration::from_millis(5));
        }
    });
    (base, rx)
}

#[test]
fn an_incomplete_reply_never_surfaces_or_acknowledges_mail() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nX-Marshal-Ack-V1: [\"m1\",\"m2\"]\r\n\r\npartial";
    let (base, requests) = boundary_listener(raw.to_vec(), Duration::ZERO);
    assert_eq!(run_hook(&["claude-hook", "prompt-submit"], &base), "");
    assert!(requests.recv_timeout(Duration::from_millis(500)).is_err());
}

#[test]
fn a_trickled_reply_cannot_extend_the_whole_hook_deadline() {
    let raw =
        b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nX-Marshal-Ack-V1: [\"m1\"]\r\n\r\npartial";
    let (base, requests) = boundary_listener(raw.to_vec(), Duration::from_millis(80));
    let started = Instant::now();
    assert_eq!(run_hook(&["claude-hook", "prompt-submit"], &base), "");
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(requests.recv_timeout(Duration::from_millis(500)).is_err());
}

#[test]
fn a_closed_monitor_pipe_leaves_delivered_mail_unacknowledged() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Marshal-Ack-V1: [\"m1\"]\r\n\r\nhello";
    let (base, requests) = boundary_listener(raw.to_vec(), Duration::ZERO);
    let mut child = Command::new(SHIM)
        .args(["watch", "boundary-test", &base, "--once"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    assert!(child.wait().unwrap().success());
    assert!(requests.recv_timeout(Duration::from_millis(500)).is_err());
}

#[test]
fn an_oversized_response_is_rejected_before_reading_its_body() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 262145\r\nX-Marshal-Ack-V1: [\"m1\"]\r\n\r\n";
    let (base, requests) = boundary_listener(raw.to_vec(), Duration::ZERO);
    assert_eq!(run_hook(&["claude-hook", "prompt-submit"], &base), "");
    assert!(requests.recv_timeout(Duration::from_millis(500)).is_err());
}

#[test]
fn a_replacement_waiter_takes_over_after_the_old_process_releases_its_lock() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = temp_config("waiter-takeover");
    let mut old = spawn_waiter(&base, &config);
    let (held, _) = listener.accept().unwrap();
    let mut replacement = Command::new(SHIM)
        .args(["claude-hook", "wait"])
        .env("MARSHAL_BASE_URL", &base)
        .env("XDG_CONFIG_HOME", &config)
        .env("APPDATA", &config)
        .env("MARSHAL_WAITER_LOCK_WAIT_SECS", "3")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    replacement
        .stdin
        .take()
        .unwrap()
        .write_all(HOOK_INPUT.as_bytes())
        .unwrap();
    thread::sleep(Duration::from_millis(200));
    assert!(replacement.try_wait().unwrap().is_none());
    old.kill().unwrap();
    old.wait().unwrap();
    drop(held);
    listener.set_nonblocking(true).unwrap();
    let until = Instant::now() + Duration::from_secs(3);
    let (mut stream, _) = loop {
        if let Ok(pair) = listener.accept() {
            break pair;
        }
        assert!(
            Instant::now() < until,
            "replacement never acquired the released waiter lock"
        );
        thread::sleep(Duration::from_millis(10));
    };
    let mut request = [0; 4096];
    assert!(stream.read(&mut request).unwrap() > 0);
    let reply = "<marshal_inbox/>";
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}",
        reply.len()
    )
    .unwrap();
    let out = replacement.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(String::from_utf8(out.stderr).unwrap().trim(), reply);
}

#[test]
fn both_harness_hooks_transport_normalized_metadata_only_in_json_body() {
    for harness in ["codex-hook", "claude-hook"] {
        for value in [None, Some(""), Some(" \t "), Some(" agent/\"x\nopaque ")] {
            let (base, seen) = fake_hook_listener("");
            run_hook_with_agent(&[harness, "session-start"], &base, value);
            let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
            let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
            let expected = value.map(str::trim).filter(|s| !s.is_empty());
            assert_eq!(body["agent_id"].as_str(), expected);
            assert_eq!(body["session_id"], "itest-claude");
            assert_eq!(body["cwd"], "/tmp/proj");
            assert!(!seen.request_line.contains("agent_id"));
            assert!(!seen.request_line.contains("opaque"));
        }
    }
}

#[test]
fn hooks_tag_tool_boundary_and_forward_marshal_intake_only_on_session_start() {
    let run_with_intake = |args: &[&str], base: &str, intake: Option<&str>| {
        let mut command = Command::new(SHIM);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        command.env_remove("MARSHAL_INTAKE");
        if let Some(intake) = intake {
            command.env("MARSHAL_INTAKE", intake);
        }
        let mut child = command
            .args(args)
            .env("MARSHAL_BASE_URL", base)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn marshal-shim hook");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(HOOK_INPUT.as_bytes())
            .unwrap();
        assert!(child.wait_with_output().unwrap().status.success());
    };

    for harness in ["codex-hook", "claude-hook"] {
        let (base, seen) = fake_hook_listener("");
        run_with_intake(&[harness, "session-start"], &base, Some("inbox_only"));
        let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            seen.request_line.contains("&intake=inbox_only"),
            "{}",
            seen.request_line
        );
        assert!(
            !seen.request_line.contains("boundary="),
            "{}",
            seen.request_line
        );

        let (base, seen) = fake_hook_listener("");
        run_with_intake(&[harness, "prompt-submit"], &base, Some("open"));
        let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            !seen.request_line.contains("intake="),
            "{}",
            seen.request_line
        );
        assert!(
            !seen.request_line.contains("boundary="),
            "{}",
            seen.request_line
        );

        for ep in ["pre-tool-use", "post-tool-use"] {
            let (base, seen) = fake_hook_listener("");
            run_with_intake(&[harness, ep], &base, Some("open"));
            let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                seen.request_line.contains("&boundary=tool"),
                "{ep}: {}",
                seen.request_line
            );
            assert!(
                !seen.request_line.contains("intake="),
                "{ep}: {}",
                seen.request_line
            );
        }
    }
}
