//! The service's durable record of what it already did with each Marshal
//! message, one JSON line per fact. It answers four questions across a restart:
//!
//! - was this message handed to Infinitary (`done`), so only its ack is owed;
//! - was a say started and never confirmed (an `attempt` without a settled
//!   outcome), so it must be reconciled, never replayed;
//! - how many says did each peer have in the last window (`say`), so the cap
//!   holds across a restart;
//! - which relayed reply is still owed to a peer (`reply` / `replied`).
//!
//! The write-ahead order matters: an `attempt` line is on disk before the say
//! is spawned, so a crash mid-say leaves an attempt with no outcome.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::{create_private_dir, open_private};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Route {
    Say,
    Note,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Sent,
    Refused,
    Dropped,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub id: String,
    pub peer: String,
    pub ids: Vec<String>,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwedReply {
    /// The message the reply answers; Marshal derives the thread from it.
    pub parent: String,
    pub peer: String,
    pub body: String,
    pub at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "lowercase")]
enum Entry {
    Attempt {
        a: String,
        peer: String,
        ids: Vec<String>,
        at: i64,
    },
    Result {
        a: String,
        outcome: Outcome,
        at: i64,
    },
    Done {
        id: String,
        route: Route,
        at: i64,
    },
    Say {
        peer: String,
        at: i64,
    },
    Reply {
        parent: String,
        peer: String,
        body: String,
        at: i64,
    },
    Replied {
        parent: String,
        at: i64,
    },
}

const KEEP_DONE: usize = 5_000;
const COMPACT_AT: usize = 20_000;

pub struct Ledger {
    path: PathBuf,
    window_ms: i64,
    lines: usize,
    seq: u64,
    done: HashMap<String, (Route, u64)>,
    attempts: Vec<Attempt>,
    says: HashMap<String, Vec<i64>>,
    replies: Vec<OwedReply>,
}

impl Ledger {
    pub fn open(path: &Path, window_ms: i64, now: i64) -> Result<Self> {
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        let mut ledger = Self {
            path: path.to_path_buf(),
            window_ms,
            lines: 0,
            seq: 0,
            done: HashMap::new(),
            attempts: Vec::new(),
            says: HashMap::new(),
            replies: Vec::new(),
        };
        if path.exists() {
            ledger.load(now)?;
        }
        Ok(ledger)
    }

    fn load(&mut self, now: i64) -> Result<()> {
        let text = String::from_utf8_lossy(&fs::read(&self.path)?).into_owned();
        let mut chunks: Vec<&str> = text.split('\n').collect();
        // The text after the last newline is a line a crash cut short (or empty).
        let tail = chunks.pop().unwrap_or("");
        let mut damaged = !tail.is_empty();
        for line in chunks {
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Entry>(line) {
                Ok(entry) => {
                    self.apply(entry);
                    self.lines += 1;
                }
                Err(_) => damaged = true,
            }
        }
        // Appending after a torn tail would glue the next entry onto it and lose both.
        if damaged || self.lines > COMPACT_AT {
            self.rewrite(now)?;
        }
        Ok(())
    }

    fn apply(&mut self, entry: Entry) {
        match entry {
            Entry::Attempt { a, peer, ids, at } => {
                self.attempts.retain(|x| x.id != a);
                self.attempts.push(Attempt {
                    id: a,
                    peer,
                    ids,
                    at,
                });
            }
            // Only a settled outcome closes an attempt: sent, refused (Infinitary never
            // took it) or dropped (reconciled or moot). Unknown stays open.
            Entry::Result { a, outcome, .. } => {
                if outcome != Outcome::Unknown {
                    self.attempts.retain(|x| x.id != a);
                }
            }
            Entry::Done { id, route, .. } => {
                self.seq += 1;
                self.done.entry(id).or_insert((route, self.seq));
            }
            Entry::Say { peer, at } => self.says.entry(peer).or_default().push(at),
            Entry::Reply {
                parent,
                peer,
                body,
                at,
            } => {
                self.replies.retain(|r| r.parent != parent);
                self.replies.push(OwedReply {
                    parent,
                    peer,
                    body,
                    at,
                });
            }
            Entry::Replied { parent, .. } => self.replies.retain(|r| r.parent != parent),
        }
    }

    fn append(&mut self, entry: Entry) -> Result<()> {
        let mut file = open_private(&self.path, false)?;
        file.write_all(format!("{}\n", serde_json::to_string(&entry)?).as_bytes())?;
        file.sync_all()?;
        self.lines += 1;
        self.apply(entry);
        Ok(())
    }

    /// Replace the file with the facts still needed. Written aside and renamed, so a crash keeps one whole file.
    fn rewrite(&mut self, now: i64) -> Result<()> {
        let cutoff = now - self.window_ms;
        let mut entries: Vec<Entry> = Vec::new();
        for a in &self.attempts {
            entries.push(Entry::Attempt {
                a: a.id.clone(),
                peer: a.peer.clone(),
                ids: a.ids.clone(),
                at: a.at,
            });
        }
        let mut done: Vec<(&String, &(Route, u64))> = self.done.iter().collect();
        done.sort_by_key(|(_, (_, seq))| *seq);
        let skip = done.len().saturating_sub(KEEP_DONE);
        for (id, (route, _)) in done.into_iter().skip(skip) {
            entries.push(Entry::Done {
                id: id.clone(),
                route: *route,
                at: now,
            });
        }
        for (peer, times) in &self.says {
            for at in times.iter().filter(|t| **t > cutoff) {
                entries.push(Entry::Say {
                    peer: peer.clone(),
                    at: *at,
                });
            }
        }
        for r in &self.replies {
            entries.push(Entry::Reply {
                parent: r.parent.clone(),
                peer: r.peer.clone(),
                body: r.body.clone(),
                at: r.at,
            });
        }
        self.done.clear();
        self.attempts.clear();
        self.says.clear();
        self.replies.clear();
        self.seq = 0;
        let count = entries.len();
        let mut body = String::new();
        for entry in entries {
            body.push_str(&serde_json::to_string(&entry)?);
            body.push('\n');
            self.apply(entry);
        }
        let temp = self
            .path
            .with_extension(format!("{}.tmp", std::process::id()));
        let _ = fs::remove_file(&temp);
        let mut file = open_private(&temp, true)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, &self.path)?;
        self.lines = count;
        Ok(())
    }

    // ── messages handed to Infinitary ────────────────────────────────────

    pub fn is_done(&self, id: &str) -> bool {
        self.done.contains_key(id)
    }

    pub fn mark_done(&mut self, id: &str, route: Route, now: i64) -> Result<()> {
        if self.is_done(id) {
            return Ok(());
        }
        self.append(Entry::Done {
            id: id.to_string(),
            route,
            at: now,
        })
    }

    // ── says: write-ahead, then an outcome ───────────────────────────────

    pub fn begin_attempt(
        &mut self,
        attempt: &str,
        peer: &str,
        ids: &[String],
        now: i64,
    ) -> Result<()> {
        self.append(Entry::Attempt {
            a: attempt.to_string(),
            peer: peer.to_string(),
            ids: ids.to_vec(),
            at: now,
        })
    }

    pub fn end_attempt(&mut self, attempt: &str, outcome: Outcome, now: i64) -> Result<()> {
        self.append(Entry::Result {
            a: attempt.to_string(),
            outcome,
            at: now,
        })
    }

    /// Says whose outcome is not known: an interrupted run, a timeout, an unreadable answer.
    pub fn uncertain(&self) -> Vec<Attempt> {
        self.attempts.clone()
    }

    // ── the per-peer cap ─────────────────────────────────────────────────

    pub fn record_say(&mut self, peer: &str, now: i64) -> Result<()> {
        self.append(Entry::Say {
            peer: peer.to_string(),
            at: now,
        })
    }

    fn recent(&mut self, peer: &str, now: i64) -> Vec<i64> {
        let cutoff = now - self.window_ms;
        let kept: Vec<i64> = self
            .says
            .get(peer)
            .map(|t| t.iter().copied().filter(|t| *t > cutoff).collect())
            .unwrap_or_default();
        if kept.is_empty() {
            self.says.remove(peer);
        } else {
            self.says.insert(peer.to_string(), kept.clone());
        }
        kept
    }

    pub fn say_count(&mut self, peer: &str, now: i64) -> usize {
        self.recent(peer, now).len()
    }

    /// When the oldest say in a full window ages out; `None` while the peer is under the cap.
    pub fn next_say_at(&mut self, peer: &str, max: usize, now: i64) -> Option<i64> {
        let recent = self.recent(peer, now);
        if recent.len() < max {
            return None;
        }
        recent
            .into_iter()
            .min()
            .map(|oldest| oldest + self.window_ms)
    }

    // ── replies owed to peers ────────────────────────────────────────────

    pub fn owe(&mut self, reply: OwedReply) -> Result<()> {
        self.append(Entry::Reply {
            parent: reply.parent,
            peer: reply.peer,
            body: reply.body,
            at: reply.at,
        })
    }

    pub fn settle_reply(&mut self, parent: &str, now: i64) -> Result<()> {
        self.append(Entry::Replied {
            parent: parent.to_string(),
            at: now,
        })
    }

    pub fn owed_replies(&self) -> Vec<OwedReply> {
        self.replies.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: i64 = 600_000;

    fn open(dir: &Path, now: i64) -> Ledger {
        Ledger::open(&dir.join("ledger.jsonl"), WINDOW, now).unwrap()
    }

    #[test]
    fn an_attempt_with_no_result_is_uncertain_after_a_restart_a_settled_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = open(dir.path(), 0);
        ledger
            .begin_attempt("a1", "peer", &["m1".into()], 1)
            .unwrap();
        ledger
            .begin_attempt("a2", "peer", &["m2".into()], 2)
            .unwrap();
        ledger
            .begin_attempt("a3", "peer", &["m3".into()], 3)
            .unwrap();
        ledger.end_attempt("a2", Outcome::Sent, 4).unwrap();
        ledger.end_attempt("a3", Outcome::Unknown, 5).unwrap();
        let again = open(dir.path(), 10);
        let open_ids: Vec<String> = again.uncertain().into_iter().map(|a| a.id).collect();
        assert_eq!(open_ids, ["a1", "a3"]);
    }

    #[test]
    fn a_torn_last_line_is_repaired_so_the_next_entry_survives_a_second_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let mut ledger = open(dir.path(), 0);
        ledger.mark_done("m1", Route::Say, 1).unwrap();
        drop(ledger);
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str(r#"{"k":"done","id":"m2","rou"#);
        fs::write(&path, text).unwrap();
        let mut repaired = open(dir.path(), 5);
        assert!(repaired.is_done("m1") && !repaired.is_done("m2"));
        repaired.mark_done("m3", Route::Note, 6).unwrap();
        let third = open(dir.path(), 7);
        assert!(third.is_done("m1") && third.is_done("m3"));
    }

    #[test]
    fn a_corrupt_middle_line_is_skipped_and_the_rest_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        fs::write(&path, "{\"k\":\"done\",\"id\":\"m1\",\"route\":\"say\",\"at\":1}\nnot json\n{\"k\":\"done\",\"id\":\"m2\",\"route\":\"note\",\"at\":2}\n").unwrap();
        let ledger = open(dir.path(), 3);
        assert!(ledger.is_done("m1") && ledger.is_done("m2"));
    }

    #[test]
    fn the_cap_counts_says_inside_the_window_survives_a_restart_and_frees_a_slot_when_the_oldest_ages_out()
     {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = open(dir.path(), 0);
        for (i, at) in [1_000, 2_000, 3_000].into_iter().enumerate() {
            ledger.record_say("p", at).unwrap();
            assert_eq!(ledger.say_count("p", at), i + 1);
        }
        let mut again = open(dir.path(), 4_000);
        assert_eq!(again.say_count("p", 4_000), 3);
        assert_eq!(again.next_say_at("p", 4, 4_000), None);
        assert_eq!(again.next_say_at("p", 3, 4_000), Some(1_000 + WINDOW));
        assert_eq!(again.say_count("p", 1_000 + WINDOW), 2);
        assert_eq!(again.next_say_at("p", 3, 1_000 + WINDOW), None);
        assert_eq!(again.say_count("other", 4_000), 0);
    }

    #[test]
    fn an_owed_reply_is_kept_until_it_is_settled() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = open(dir.path(), 0);
        ledger
            .owe(OwedReply {
                parent: "m1".into(),
                peer: "p".into(),
                body: "ok".into(),
                at: 1,
            })
            .unwrap();
        assert_eq!(open(dir.path(), 2).owed_replies().len(), 1);
        ledger.settle_reply("m1", 3).unwrap();
        assert!(open(dir.path(), 4).owed_replies().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = open(dir.path(), 0);
        ledger.mark_done("m1", Route::Say, 1).unwrap();
        let mode = fs::metadata(dir.path().join("ledger.jsonl"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
