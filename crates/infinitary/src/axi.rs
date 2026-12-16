//! The only three things this service asks of Infinitary: the bare command
//! (to read counts), `say`, and `note`. All go through the `infinitary-axi`
//! command, which acts as the captain and refuses any program Infinitary
//! itself started.

use std::future::Future;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;

#[derive(Clone, Debug, Default)]
pub struct ExecResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// False when the program never started (not installed, not executable).
    pub spawned: bool,
}

pub trait Exec: Send + Sync + 'static {
    fn run(
        &self,
        file: &str,
        args: &[String],
        timeout: Duration,
    ) -> impl Future<Output = ExecResult> + Send;
}

/// Seconds `say --wait` waits for the first mate's reply line; the command's own maximum.
pub const SAY_WAIT_SECONDS: u64 = 50;
const SAY_TIMEOUT: Duration = Duration::from_secs(SAY_WAIT_SECONDS + 20);
const QUICK_TIMEOUT: Duration = Duration::from_secs(20);

/// The key that marks a crewmate's shell. The command door would refuse a
/// child that carries it, so the service never passes it on.
pub const AXI_KEY: &str = "INFINITARY_AXI_KEY";

pub struct SpawnExec;

impl Exec for SpawnExec {
    async fn run(&self, file: &str, args: &[String], timeout: Duration) -> ExecResult {
        let mut command = Command::new(file);
        command
            .args(args)
            .env_remove(AXI_KEY)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return ExecResult {
                    stderr: error.to_string(),
                    spawned: false,
                    ..Default::default()
                };
            }
        };
        let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let work = async {
            let (mut stdout, mut stderr) = (String::new(), String::new());
            let read_out = async {
                let _ = out.read_to_string(&mut stdout).await;
            };
            let read_err = async {
                let _ = err.read_to_string(&mut stderr).await;
            };
            let (status, ..) = tokio::join!(child.wait(), read_out, read_err);
            (status.ok().and_then(|s| s.code()), stdout, stderr)
        };
        match tokio::time::timeout(timeout, work).await {
            Ok((exit_code, stdout, stderr)) => ExecResult {
                exit_code,
                stdout,
                stderr,
                timed_out: false,
                spawned: true,
            },
            // Dropping the future drops the child, and kill_on_drop ends it.
            Err(_) => ExecResult {
                timed_out: true,
                spawned: true,
                ..Default::default()
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Closed,
    Refused,
    NotStarted,
    Unknown,
}

/// `known` means Infinitary did not take the message, so it is safe to send
/// again. Unknown means it may have: the turn is accepted before the command
/// waits for a reply, so a timeout or an unreadable answer proves nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SayResult {
    Sent {
        reply: Option<String>,
        problem: bool,
    },
    Failed {
        failure: Failure,
        known: bool,
        detail: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoteResult {
    Recorded,
    Failed { failure: Failure, detail: String },
}

fn line_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':').map(str::trim))
}

/// `error: …` / `code: …` lines the command prints on stdout for a refusal.
pub fn classify_failure(result: &ExecResult) -> (Failure, String) {
    let code = line_value(&result.stdout, "code");
    let message = line_value(&result.stdout, "error").filter(|m| !m.is_empty());
    let detail = message.map(str::to_string).unwrap_or_else(|| {
        if result.timed_out {
            "infinitary-axi timed out".into()
        } else if !result.stderr.trim().is_empty() {
            result.stderr.trim().to_string()
        } else {
            format!(
                "exit {}",
                result.exit_code.map_or("none".into(), |c| c.to_string())
            )
        }
    });
    if !result.spawned {
        return (Failure::NotStarted, detail);
    }
    match code {
        Some("NO_CHANNEL") => (
            Failure::Closed,
            message.unwrap_or("Infinitary is not running").to_string(),
        ),
        Some("REFUSED") => (Failure::Refused, detail),
        _ => (Failure::Unknown, detail),
    }
}

fn parse_object(text: &str) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_str::<Value>(text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

/// The reply line `say --wait` prints is the string `none yet after N s` when the first mate has not answered.
pub fn reply_line(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    let waiting = text
        .strip_prefix("none yet after ")
        .and_then(|rest| rest.strip_suffix(" s"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    (!text.is_empty() && !waiting).then(|| text.to_string())
}

pub async fn say<E: Exec>(exec: &E, axi: &str, text: &str, files: &[String]) -> SayResult {
    let mut args: Vec<String> = ["say", "--json", "--wait", "--for"]
        .map(String::from)
        .into();
    args.push(SAY_WAIT_SECONDS.to_string());
    args.push(text.to_string());
    for file in files {
        args.push("--file".into());
        args.push(file.clone());
    }
    let result = exec.run(axi, &args, SAY_TIMEOUT).await;
    let answer = (result.exit_code == Some(0))
        .then(|| parse_object(&result.stdout))
        .flatten();
    // Acking waits on this exact word: a say that was not accepted must stay unread.
    if let Some(answer) = answer
        && answer.get("sent").and_then(Value::as_str) == Some("yes")
    {
        return SayResult::Sent {
            reply: reply_line(answer.get("reply")),
            problem: answer.get("problem") == Some(&Value::Bool(true)),
        };
    }
    let (failure, detail) = classify_failure(&result);
    SayResult::Failed {
        failure,
        known: failure != Failure::Unknown,
        detail,
    }
}

pub async fn note<E: Exec>(exec: &E, axi: &str, text: &str, request_id: &str) -> NoteResult {
    let args: Vec<String> = [
        "note",
        "--json",
        "--source",
        "marshal",
        "--request-id",
        request_id,
        text,
    ]
    .map(String::from)
    .into();
    let result = exec.run(axi, &args, QUICK_TIMEOUT).await;
    let refused = result.stdout.lines().any(|l| l.starts_with("error:"));
    if result.exit_code == Some(0) && !refused {
        return NoteResult::Recorded;
    }
    let (failure, detail) = classify_failure(&result);
    NoteResult::Failed { failure, detail }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskCounts {
    pub waiting: u32,
    pub working: u32,
    pub idle: u32,
    pub queued: u32,
}

/// The number written before `word` ("3 working"), as a whole word.
fn count_before(line: &str, word: &str) -> Option<u32> {
    let mut previous: Option<&str> = None;
    for token in line
        .split(|c: char| c.is_whitespace() || c == '·')
        .filter(|t| !t.is_empty())
    {
        if token == word
            && let Some(n) = previous.and_then(|p| p.parse::<u32>().ok())
        {
            return Some(n);
        }
        previous = Some(token);
    }
    None
}

/// The bare command's `tasks` line reads "N waiting on you · N working · N idle
/// · N queued · …". Only the numbers are kept: the line, and so the Marshal
/// status, never carries a task title.
pub fn parse_task_counts(line: Option<&Value>) -> Option<TaskCounts> {
    let line = line?.as_str()?;
    let waiting = line.split_whitespace().next()?.parse().ok()?;
    Some(TaskCounts {
        waiting,
        working: count_before(line, "working")?,
        idle: count_before(line, "idle")?,
        queued: count_before(line, "queued")?,
    })
}

pub fn status_line(counts: Option<TaskCounts>) -> String {
    match counts {
        None => "Infinitary: connected".into(),
        Some(c) => format!(
            "Infinitary: {} waiting · {} working · {} idle · {} queued",
            c.waiting, c.working, c.idle, c.queued
        ),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    Connected { counts: Option<TaskCounts> },
    Down { failure: Failure, detail: String },
}

/// The bare command takes no flags before a command (`infinitary-axi --json` is
/// refused), so it is run bare and its text read: exit 0 with no `error:` line
/// means the app answered, and the counts come from whichever line carries them.
pub async fn probe<E: Exec>(exec: &E, axi: &str) -> Probe {
    let result = exec.run(axi, &[], QUICK_TIMEOUT).await;
    let refused = result.stdout.lines().any(|l| l.starts_with("error:"));
    if result.exit_code == Some(0) && !refused {
        return Probe::Connected {
            counts: counts_in(&result.stdout),
        };
    }
    let (failure, detail) = classify_failure(&result);
    Probe::Down { failure, detail }
}

/// The first line that reads as the task counts, with or without a `tasks:` label.
fn counts_in(text: &str) -> Option<TaskCounts> {
    text.lines().find_map(|line| {
        let line = line.trim();
        let body = line.strip_prefix("tasks:").map_or(line, str::trim);
        parse_task_counts(Some(&Value::String(body.to_string())))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{FakeAxi, Reply};
    use serde_json::json;

    const AXI: &str = "infinitary-axi";

    #[tokio::test]
    async fn say_counts_only_sent_yes_as_sent_and_reads_the_reply_line() {
        let axi = FakeAxi::default();
        axi.on_say(Reply::Said("I will take it".into()));
        let got = say(&axi, AXI, "hello", &[]).await;
        assert_eq!(
            got,
            SayResult::Sent {
                reply: Some("I will take it".into()),
                problem: false
            }
        );
        let call = &axi.calls()[0];
        assert_eq!(call.args[..5], ["say", "--json", "--wait", "--for", "50"]);
        assert_eq!(call.args[5], "hello");
    }

    #[tokio::test]
    async fn a_reply_of_none_yet_after_50_s_is_no_reply() {
        assert_eq!(reply_line(Some(&json!("none yet after 50 s"))), None);
        assert_eq!(reply_line(Some(&json!("  "))), None);
        assert_eq!(
            reply_line(Some(&json!("none yet after fifty"))),
            Some("none yet after fifty".into())
        );
        let axi = FakeAxi::default();
        assert_eq!(
            say(&axi, AXI, "x", &[]).await,
            SayResult::Sent {
                reply: None,
                problem: false
            }
        );
    }

    #[tokio::test]
    async fn a_closed_app_and_a_switched_off_command_are_failures_not_sends() {
        let axi = FakeAxi::default();
        axi.on_say(Reply::Closed);
        assert_eq!(
            say(&axi, AXI, "x", &[]).await,
            SayResult::Failed {
                failure: Failure::Closed,
                known: true,
                detail: "Infinitary is not running".into()
            }
        );
        axi.on_say(Reply::Refused);
        match say(&axi, AXI, "x", &[]).await {
            SayResult::Failed {
                failure: Failure::Refused,
                known: true,
                detail,
            } => assert!(detail.contains("switched off")),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_answer_that_is_not_sent_yes_is_not_a_send_and_its_outcome_is_unknown() {
        let axi = FakeAxi::default();
        axi.on_say(Reply::Raw {
            exit: Some(0),
            stdout: json!({"sent": "no"}).to_string(),
        });
        assert!(matches!(
            say(&axi, AXI, "x", &[]).await,
            SayResult::Failed {
                failure: Failure::Unknown,
                known: false,
                ..
            }
        ));
        axi.on_say(Reply::Raw {
            exit: Some(0),
            stdout: "not json".into(),
        });
        assert!(matches!(
            say(&axi, AXI, "x", &[]).await,
            SayResult::Failed { known: false, .. }
        ));
        axi.on_say(Reply::TimedOut);
        match say(&axi, AXI, "x", &[]).await {
            SayResult::Failed {
                known: false,
                detail,
                ..
            } => assert_eq!(detail, "infinitary-axi timed out"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_program_that_never_started_is_known_not_to_have_sent() {
        let axi = FakeAxi::default();
        axi.on_say(Reply::Unspawned);
        assert!(matches!(
            say(&axi, AXI, "x", &[]).await,
            SayResult::Failed {
                failure: Failure::NotStarted,
                known: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn say_passes_each_attachment_as_file_and_never_a_task_key() {
        let axi = FakeAxi::default();
        say(&axi, AXI, "see file", &["/tmp/a.txt".into()]).await;
        let args = &axi.calls()[0].args;
        assert_eq!(args[6..], ["--file", "/tmp/a.txt"]);
        assert!(!args.iter().any(|a| a == "--task"));
    }

    #[tokio::test]
    async fn note_records_with_source_marshal_and_a_request_id() {
        let axi = FakeAxi::default();
        assert_eq!(
            note(&axi, AXI, "hi", "marshal:m1").await,
            NoteResult::Recorded
        );
        assert_eq!(
            axi.calls()[0].args[..6],
            [
                "note",
                "--json",
                "--source",
                "marshal",
                "--request-id",
                "marshal:m1"
            ]
        );
        axi.on_note(Reply::Closed);
        assert!(matches!(
            note(&axi, AXI, "hi", "marshal:m1").await,
            NoteResult::Failed {
                failure: Failure::Closed,
                ..
            }
        ));
    }

    #[test]
    fn the_real_bare_commands_tasks_line_parses_to_counts_only() {
        let line = json!(
            "2 waiting on you · 3 working · 1 idle · 4 queued · 5 in the backlog · 6 done this week"
        );
        assert_eq!(
            parse_task_counts(Some(&line)),
            Some(TaskCounts {
                waiting: 2,
                working: 3,
                idle: 1,
                queued: 4
            })
        );
        assert_eq!(parse_task_counts(Some(&json!("nothing here"))), None);
        assert_eq!(parse_task_counts(None), None);
        assert_eq!(
            status_line(parse_task_counts(Some(&line))),
            "Infinitary: 2 waiting · 3 working · 1 idle · 4 queued"
        );
    }

    #[tokio::test]
    async fn probe_reads_counts_from_the_bare_command_and_never_returns_a_title() {
        let axi = FakeAxi::default();
        let got = probe(&axi, AXI).await;
        assert_eq!(
            got,
            Probe::Connected {
                counts: Some(TaskCounts {
                    waiting: 2,
                    working: 3,
                    idle: 1,
                    queued: 4
                })
            }
        );
        assert!(!format!("{got:?}").contains("SECRET"));
        assert!(
            axi.calls()[0].args.is_empty(),
            "the bare command takes no flags"
        );
    }

    #[tokio::test]
    async fn probe_reports_a_closed_app() {
        let axi = FakeAxi::default();
        axi.on_probe(Reply::Closed);
        assert!(matches!(
            probe(&axi, AXI).await,
            Probe::Down {
                failure: Failure::Closed,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn the_spawned_command_never_receives_a_crewmate_key() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("axi.sh");
        std::fs::write(&script, "#!/bin/sh\nprintf '{\"sent\":\"yes\",\"reply\":\"%s\"}' \"${INFINITARY_AXI_KEY:-absent}\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Rust 2024: mutating the environment is unsafe because other threads may read it.
        unsafe { std::env::set_var(AXI_KEY, "secret") };
        let got = say(&SpawnExec, script.to_str().unwrap(), "x", &[]).await;
        unsafe { std::env::remove_var(AXI_KEY) };
        assert_eq!(
            got,
            SayResult::Sent {
                reply: Some("absent".into()),
                problem: false
            }
        );
    }

    #[tokio::test]
    async fn a_missing_program_is_not_started_and_a_slow_one_times_out() {
        let none = SpawnExec
            .run("/nonexistent/infinitary-axi", &[], Duration::from_secs(1))
            .await;
        assert!(!none.spawned);
        let slow = SpawnExec
            .run("sleep", &["5".into()], Duration::from_millis(100))
            .await;
        assert!(slow.timed_out && slow.spawned);
    }
}
