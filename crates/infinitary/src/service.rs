//! `marshal-infinitary run`: one Marshal session for the Infinitary first mate,
//! and the loop that turns each live direct message or @mention into an
//! `infinitary-axi say` (or a `note`, for a peer that is not the captain's).
//!
//! One drain loop serves every trigger (a live push, start, a reconnect, a
//! retry deadline, the poll): it reads the durable unread direct messages, so
//! a push body is never trusted and a missed push is still caught by the poll.
//! A message leaves the unread list only after Infinitary accepted it.
//!
//! Failure is kept to the smallest group that failed. Mail is grouped by peer
//! and thread; a group whose delivery failed waits for its own retry deadline
//! while every other group keeps flowing. Only "Infinitary is not running"
//! stops the whole pass, because nothing can be delivered then.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Result;
use marshal_entities::{
    AckMessages, DeliveryMode, MessageView, ReadMessages, SendMessage, Session,
};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::axi::{self, Exec, Failure, NoteResult, Probe, SayResult};
use crate::config::{Config, SESSION_KIND, create_private_dir, open_private};
use crate::envelope::{NoteReason, Peer, clean80, group_key, peer_of, plan_say, render_note};
use crate::ledger::{Attempt, Ledger, Outcome, OwedReply, Route};
use crate::limiter::backoff_ms;
use crate::link::{Link, LinkError, LinkEvent, message_id, session_id};
use crate::statusfile::{StatusFile, write_status};

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How long a live push waits for more messages before they go out as one say.
    pub batch_ms: i64,
    /// Safety net for a push that never arrived.
    pub poll_ms: i64,
    pub liveness_ms: i64,
    pub probe_ms: i64,
}

pub const DEFAULT_TIMING: Timing = Timing {
    batch_ms: 2_000,
    poll_ms: 15_000,
    liveness_ms: 5_000,
    probe_ms: 60_000,
};
const READ_LIMIT: u32 = 100;
/// At most this many says per peer in the window; the rest wait for the next allowed batch.
pub const SAYS_PER_WINDOW: usize = 6;
pub const SAY_WINDOW_MS: i64 = 10 * 60_000;
/// A session row whose service has not touched it for this long is not a live registration.
const ROW_STALE_MS: i64 = 30_000;
pub const UNREACHABLE_STATUS: &str = "Infinitary unreachable";

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

pub struct ServiceDeps<L, E> {
    pub cfg: Config,
    pub link: Arc<L>,
    pub exec: Arc<E>,
    pub timing: Option<Timing>,
    pub now: Option<Clock>,
    pub log: Option<Log>,
}

#[derive(Clone, Copy)]
struct Retry {
    failures: u32,
    at: i64,
}

#[derive(Default)]
struct State {
    infinitary_up: bool,
    failures: u32,
    blocked_until: i64,
    retry: HashMap<String, Retry>,
    detail: Option<String>,
    counts: String,
    mirrored: String,
    pending: usize,
    conflict_logged: bool,
    /// Messages acked in the running pass: a pass that read a full page loops again only if it freed room.
    freed: usize,
    again: bool,
    drain_at: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Ok,
    Failed,
    Blocked,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SayOutcome {
    Sent,
    Refused,
    Closed,
    Unknown,
}

/// The earliest time any group in a pass asked to be tried again.
#[derive(Default)]
struct Wake(Option<i64>);

impl Wake {
    fn at(&mut self, at: i64) {
        self.0 = Some(self.0.map_or(at, |cur| cur.min(at)));
    }
}

struct Inner<L, E> {
    cfg: Config,
    link: Arc<L>,
    exec: Arc<E>,
    timing: Timing,
    now: Clock,
    log: Log,
    ledger: Mutex<Ledger>,
    /// Names this run's registration: a row carrying anything else is not ours.
    token: String,
    bodies_dir: PathBuf,
    connected_at: AtomicI64,
    state: Mutex<State>,
    wake: Notify,
    stopped: AtomicBool,
    stop_tx: watch::Sender<bool>,
    drain_lock: tokio::sync::Mutex<()>,
}

pub struct Service<L: Link, E: Exec> {
    inner: Arc<Inner<L, E>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<L: Link, E: Exec> Service<L, E> {
    pub fn new(deps: ServiceDeps<L, E>) -> Result<Self> {
        let now: Clock = deps.now.unwrap_or_else(|| Arc::new(crate::now_ms));
        let log: Log = deps.log.unwrap_or_else(|| Arc::new(|_| {}));
        let cfg = deps.cfg;
        create_private_dir(&cfg.state_dir)?;
        let ledger = Ledger::open(&cfg.state_dir.join("ledger.jsonl"), SAY_WINDOW_MS, now())?;
        let bodies_dir = cfg.state_dir.join("bodies");
        // Files a crashed run left behind hold full peer messages; nothing else writes here.
        let _ = std::fs::remove_dir_all(&bodies_dir);
        create_private_dir(&bodies_dir)?;
        let (stop_tx, _) = watch::channel(false);
        let inner = Inner {
            token: format!(
                "marshal-infinitary:{}:{}",
                cfg.install_id,
                uuid::Uuid::new_v4()
            ),
            cfg,
            link: deps.link,
            exec: deps.exec,
            timing: deps.timing.unwrap_or(DEFAULT_TIMING),
            now,
            log,
            ledger: Mutex::new(ledger),
            bodies_dir,
            connected_at: AtomicI64::new(0),
            state: Mutex::new(State::default()),
            wake: Notify::new(),
            stopped: AtomicBool::new(true),
            stop_tx,
            drain_lock: tokio::sync::Mutex::new(()),
        };
        Ok(Self {
            inner: Arc::new(inner),
            tasks: Mutex::new(Vec::new()),
        })
    }

    /// Register the session, connect, and start the loops. Call from inside the runtime.
    pub fn start(&self) {
        let inner = &self.inner;
        if !inner.stopped.swap(false, Ordering::SeqCst) {
            return;
        }
        inner.connected_at.store((inner.now)(), Ordering::SeqCst);
        let events = inner.link.events();
        inner.link.set_session(inner.session_row());
        inner.link.start();
        let mut tasks = lock(&self.tasks);
        tasks.push(tokio::spawn(
            Arc::clone(inner).main_loop(events, inner.stop_tx.subscribe()),
        ));
        tasks.push(tokio::spawn(
            Arc::clone(inner).timer_loop(inner.stop_tx.subscribe()),
        ));
        tasks.push(tokio::spawn(
            Arc::clone(inner).probe_loop(inner.stop_tx.subscribe()),
        ));
        inner.write_status_file();
    }

    pub fn stop(&self) {
        let inner = &self.inner;
        inner.stopped.store(true, Ordering::SeqCst);
        let _ = inner.stop_tx.send(true);
        for task in lock(&self.tasks).drain(..) {
            task.abort();
        }
        inner.link.stop();
        // The status file outlives the process; mark it so a reader never mistakes it for a live service.
        let pending = lock(&inner.state).pending;
        let _ = write_status(
            &inner.cfg.state_dir,
            &StatusFile {
                pid: std::process::id(),
                updated_at: 0,
                marshal: false,
                infinitary: false,
                registered: false,
                pending,
                session_id: inner.cfg.session_id.clone(),
                detail: None,
            },
        );
    }

    /// For tests: run one drain now and resolve when it ends.
    pub async fn drain_now(&self) {
        self.inner.drain().await;
    }

    /// For tests: run one probe of Infinitary now.
    pub async fn probe_now(&self) {
        self.inner.run_probe().await;
    }
}

impl<L: Link, E: Exec> Inner<L, E> {
    fn now(&self) -> i64 {
        (self.now)()
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }

    fn st(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        lock(&self.ledger)
    }

    fn session_row(&self) -> Session {
        let mirrored = self.st().mirrored.clone();
        Session {
            id: session_id(&self.cfg.session_id),
            managed_presence: false,
            client_id: None,
            agent_id: Some(self.token.clone()),
            pid: std::process::id(),
            cwd: std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            git_branch: None,
            current_task: (!mirrored.is_empty()).then_some(mirrored),
            // Marshal assigns nicknames itself, so the readable handle is the session name.
            session_name: Some("first-mate".into()),
            activity: None,
            kind: Some(SESSION_KIND.into()),
            intake: Some(self.cfg.intake),
            connected_at: self.connected_at.load(Ordering::SeqCst),
            last_activity_at: Some(self.now()),
            last_tool: None,
            last_tool_at: None,
            operator: Some(self.cfg.operator.clone()),
            host: Some(self.cfg.host.clone()),
            project: Some("infinitary".into()),
            channels_enabled: Some(true),
            // The daemon marks a pushed message read unless the client acks it itself.
            acks_pushes: Some(true),
            queued_wake: None,
            session_url: None,
            levi_task: None,
        }
    }

    /// The roster row for our session, when this run is the one that wrote it.
    fn own_row(&self) -> Option<Session> {
        self.link
            .session_row(&self.cfg.session_id)
            .filter(|row| row.agent_id.as_deref() == Some(self.token.as_str()))
    }

    // ── loops ────────────────────────────────────────────────────────────

    async fn main_loop(
        self: Arc<Self>,
        mut events: mpsc::UnboundedReceiver<LinkEvent>,
        mut stop: watch::Receiver<bool>,
    ) {
        let mut events_open = true;
        loop {
            let due = self.st().drain_at;
            tokio::select! {
                _ = stop.changed() => break,
                event = events.recv(), if events_open => match event {
                    Some(LinkEvent::Notify) => self.schedule(self.timing.batch_ms),
                    Some(LinkEvent::Connection(connected)) => {
                        self.write_status_file();
                        if connected {
                            self.schedule(0);
                        }
                    }
                    None => events_open = false,
                },
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                    self.st().drain_at = None;
                    self.drain().await;
                }
            }
        }
    }

    async fn timer_loop(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        let every = |ms: i64| {
            let period = Duration::from_millis(ms.max(1) as u64);
            tokio::time::interval_at(Instant::now() + period, period)
        };
        let (mut liveness, mut poll) = (every(self.timing.liveness_ms), every(self.timing.poll_ms));
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = liveness.tick() => self.liveness(),
                _ = poll.tick() => self.schedule(0),
            }
        }
    }

    async fn probe_loop(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        let mut delay = 0;
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = tokio::time::sleep(Duration::from_millis(delay as u64)) => {}
            }
            self.run_probe().await;
            let (up, failures) = {
                let st = self.st();
                (st.infinitary_up, st.failures)
            };
            delay = if up {
                self.timing.probe_ms
            } else {
                backoff_ms(failures)
            };
        }
    }

    // ── registration, liveness, status ───────────────────────────────────

    /// Mail is consumed only while this run's registration is the current row.
    /// A row someone else wrote and is still keeping alive is another install
    /// using the same id: draining would hand its mail to the wrong Infinitary.
    async fn ensure_owned(&self) -> bool {
        // Real time: the wait is for the roster to catch up, whatever the injected clock says.
        let deadline = Instant::now() + Duration::from_secs(5);
        let prefix = format!("marshal-infinitary:{}:", self.cfg.install_id);
        loop {
            let row = self.link.session_row(&self.cfg.session_id);
            if row.as_ref().and_then(|r| r.agent_id.as_deref()) == Some(self.token.as_str()) {
                self.st().conflict_logged = false;
                return true;
            }
            let ours = row
                .as_ref()
                .and_then(|r| r.agent_id.as_deref())
                .is_some_and(|a| a.starts_with(&prefix));
            let age = row
                .as_ref()
                .map(|r| self.now() - r.last_activity_at.unwrap_or(0));
            if let Some(age) = age
                && !ours
                && age < ROW_STALE_MS
            {
                let first = !std::mem::replace(&mut self.st().conflict_logged, true);
                if first {
                    self.log(&format!(
                        "session {} is registered by another install; not consuming its mail",
                        self.cfg.session_id
                    ));
                }
                self.st().detail = Some("session id is registered by another install".into());
                return false;
            }
            // No row (a daemon restart lost it) or a dead one: take it.
            self.link.set_session(self.session_row());
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn liveness(&self) {
        // Keeping a foreign row fresh would make a conflicting install look alive.
        if self.own_row().is_some() {
            let (link, id, at) = (
                Arc::clone(&self.link),
                self.cfg.session_id.clone(),
                self.now(),
            );
            tokio::spawn(async move {
                let _ = link.set_last_activity(&id, at).await;
            });
        }
        self.write_status_file();
    }

    fn write_status_file(&self) {
        let (infinitary, pending, detail) = {
            let st = self.st();
            (st.infinitary_up, st.pending, st.detail.clone())
        };
        let connected = self.link.is_connected();
        let status = StatusFile {
            pid: std::process::id(),
            updated_at: self.now(),
            marshal: connected,
            infinitary,
            registered: connected && self.own_row().is_some(),
            pending,
            session_id: self.cfg.session_id.clone(),
            detail,
        };
        if let Err(error) = write_status(&self.cfg.state_dir, &status) {
            self.log(&format!("status file not written: {error}"));
        }
    }

    // ── Infinitary health, and the status peers read ─────────────────────

    fn mirror(&self, line: String) {
        {
            let mut st = self.st();
            if st.mirrored == line {
                return;
            }
            st.mirrored = line.clone();
        }
        // The stored row is what a reconnect republishes, so it carries the latest status too.
        self.link.set_session(self.session_row());
        let (link, id) = (Arc::clone(&self.link), self.cfg.session_id.clone());
        tokio::spawn(async move {
            let _ = link.set_current_task(&id, Some(line)).await;
        });
    }

    async fn run_probe(&self) {
        match axi::probe(&*self.exec, &self.cfg.axi).await {
            Probe::Connected { counts } => {
                self.st().counts = axi::status_line(counts);
                self.mark_up();
                if !self.stopped.load(Ordering::SeqCst) {
                    self.schedule(0);
                }
            }
            Probe::Down { detail, .. } => self.mark_down(&detail),
        }
    }

    fn mark_up(&self) {
        let (was_up, line) = {
            let mut st = self.st();
            let was_up = std::mem::replace(&mut st.infinitary_up, true);
            st.failures = 0;
            st.blocked_until = 0;
            st.detail = None;
            (
                was_up,
                if st.counts.is_empty() {
                    "Infinitary: connected".to_string()
                } else {
                    st.counts.clone()
                },
            )
        };
        if !was_up {
            self.log("infinitary reachable");
        }
        self.mirror(line);
        self.write_status_file();
    }

    fn mark_down(&self, detail: &str) {
        let (was_up, line) = {
            let mut st = self.st();
            let was_up = std::mem::replace(&mut st.infinitary_up, false);
            st.failures += 1;
            st.detail = Some(detail.to_string());
            let line = if st.pending > 0 {
                format!("{UNREACHABLE_STATUS} · {} waiting", st.pending)
            } else {
                UNREACHABLE_STATUS.to_string()
            };
            (was_up, line)
        };
        if was_up {
            self.log(&format!("infinitary not reachable: {detail}"));
        }
        self.mirror(line);
        self.write_status_file();
    }

    // ── The drain loop ───────────────────────────────────────────────────

    /// Ask for a pass `delay_ms` from now; an earlier request wins, a later one is already covered.
    fn schedule(&self, delay_ms: i64) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let at = Instant::now() + Duration::from_millis(delay_ms.max(0) as u64);
        {
            let mut st = self.st();
            if st.drain_at.is_some_and(|current| at >= current) {
                return;
            }
            st.drain_at = Some(at);
        }
        self.wake.notify_one();
    }

    async fn drain(&self) {
        let _serial = self.drain_lock.lock().await;
        loop {
            {
                let mut st = self.st();
                st.again = false;
                st.freed = 0;
            }
            if let Err(error) = self.drain_pass().await {
                self.log(&format!("drain failed: {error}"));
                let failures = {
                    let mut st = self.st();
                    st.failures += 1;
                    st.failures
                };
                self.schedule(backoff_ms(failures.max(1)));
                return;
            }
            if !(self.st().again && !self.stopped.load(Ordering::SeqCst)) {
                return;
            }
        }
    }

    /// Remember a failure for one group and make sure a pass runs again at its deadline.
    fn fail_group(&self, key: &str, wake: &mut Wake) {
        let at = {
            let mut st = self.st();
            let now = self.now();
            let entry = st
                .retry
                .entry(key.to_string())
                .or_insert(Retry { failures: 0, at: 0 });
            entry.failures += 1;
            entry.at = now + backoff_ms(entry.failures);
            entry.at
        };
        wake.at(at);
    }

    fn retry_at(&self, key: &str) -> Option<i64> {
        self.st()
            .retry
            .get(key)
            .map(|r| r.at)
            .filter(|at| *at > self.now())
    }

    async fn drain_pass(&self) -> Result<()> {
        if !self.link.is_connected() {
            return Ok(()); // the reconnect schedules a drain
        }
        let blocked_until = self.st().blocked_until;
        if self.now() < blocked_until {
            self.schedule(blocked_until - self.now());
            return Ok(());
        }
        if !self.ensure_owned().await {
            self.write_status_file();
            self.schedule(5_000);
            return Ok(());
        }

        let mut wake = Wake::default();
        self.send_owed_replies().await;
        let (unread, more) = self.read_unread().await?;

        let me = self.cfg.session_id.as_str();
        let (mut settled, mut live) = (Vec::new(), Vec::new());
        for m in unread {
            if m.from_session_id.0.as_ref() == me || self.ledger().is_done(m.message_id.0.as_ref())
            {
                settled.push(m.message_id.0.to_string());
            } else {
                live.push(m);
            }
        }
        self.ack(&settled).await;

        let uncertain = self.ledger().uncertain();
        let uncertain_ids: HashSet<&str> = uncertain
            .iter()
            .flat_map(|a| a.ids.iter().map(String::as_str))
            .collect();
        let fresh: Vec<MessageView> = live
            .iter()
            .filter(|m| !uncertain_ids.contains(m.message_id.0.as_ref()))
            .cloned()
            .collect();
        self.st().pending = live.len();

        // Says whose outcome is unknown are filed as notes, never said again.
        for attempt in &uncertain {
            if self.reconcile(attempt, &live, &mut wake).await? == Group::Blocked {
                return self.finish_pass(wake, more, &live);
            }
        }

        let mut order: Vec<String> = Vec::new();
        let mut groups: HashMap<String, Vec<MessageView>> = HashMap::new();
        for m in fresh {
            let key = group_key(&m);
            if !groups.contains_key(&key) {
                order.push(key.clone());
            }
            groups.entry(key).or_default().push(m);
        }
        for key in order {
            let messages = &groups[&key];
            if let Some(at) = self.retry_at(&key) {
                wake.at(at);
                continue;
            }
            let sender = messages[0].from_session_id.0.as_ref();
            let peer = peer_of(
                &messages[0],
                self.link.session_row(sender).as_ref(),
                &self.link.nickname_for(sender),
            );
            let outcome = if self.is_captain_operator(&peer) {
                self.say_group(&key, &peer, messages, &mut wake).await?
            } else {
                self.note_group(&key, &peer, messages, NoteReason::OtherOperator, &mut wake)
                    .await?
            };
            if outcome == Group::Blocked {
                break;
            }
        }
        self.finish_pass(wake, more, &live)
    }

    fn finish_pass(&self, wake: Wake, more: bool, live: &[MessageView]) -> Result<()> {
        let pending = {
            let ledger = self.ledger();
            live.iter()
                .filter(|m| !ledger.is_done(m.message_id.0.as_ref()))
                .count()
        };
        self.st().pending = pending;
        self.write_status_file();
        // A page that was full of mail that cannot go yet would otherwise be re-read forever.
        if more && self.st().freed > 0 {
            self.st().again = true;
        }
        if let Some(at) = wake.0 {
            self.schedule((at - self.now()).max(0));
        }
        Ok(())
    }

    fn read_command(&self, from: Option<&str>) -> ReadMessages {
        let me = session_id(&self.cfg.session_id);
        ReadMessages {
            room: None,
            from: from.map(session_id),
            to_session: Some(me.clone()),
            inbox: false,
            sent: false,
            unread: true,
            thread_id: None,
            since: None,
            limit: Some(READ_LIMIT),
            as_session: Some(me),
        }
    }

    /// The unread direct messages, oldest first. The daemon answers with the
    /// newest page only, so when more matched than came back, each known sender
    /// is read on its own: one peer's backlog cannot hide another's older mail.
    async fn read_unread(&self) -> Result<(Vec<MessageView>, bool)> {
        let me = self.cfg.session_id.as_str();
        let first = self.link.read_messages(self.read_command(None)).await?;
        let mut seen: HashSet<String> = HashSet::new();
        let mut all: Vec<MessageView> = Vec::new();
        let mut take = |page: Vec<MessageView>| {
            for m in page {
                if seen.insert(m.message_id.0.to_string()) {
                    all.push(m);
                }
            }
        };
        let mut more = false;
        let total = first.total_matched as usize;
        let page_len = first.messages.len();
        let mut senders: Vec<String> = Vec::new();
        for m in &first.messages {
            let id = m.from_session_id.0.to_string();
            if !senders.contains(&id) {
                senders.push(id);
            }
        }
        take(first.messages);
        if total > page_len {
            for row in self.link.roster() {
                let id = row.id.0.to_string();
                if !senders.contains(&id) {
                    senders.push(id);
                }
            }
            senders.retain(|s| s != me);
            for sender in senders {
                let page = self
                    .link
                    .read_messages(self.read_command(Some(&sender)))
                    .await?;
                if page.total_matched as usize > page.messages.len() {
                    more = true;
                }
                take(page.messages);
            }
        }
        all.sort_by_key(|m| m.sent_at);
        Ok((all, more))
    }

    fn is_captain_operator(&self, peer: &Peer) -> bool {
        let operator = peer
            .operator
            .as_deref()
            .map(|o| o.trim().to_lowercase())
            .unwrap_or_default();
        !operator.is_empty() && operator == self.cfg.operator.trim().to_lowercase()
    }

    // ── Says ─────────────────────────────────────────────────────────────

    async fn say_group(
        &self,
        key: &str,
        peer: &Peer,
        messages: &[MessageView],
        wake: &mut Wake,
    ) -> Result<Group> {
        let mut rest = messages;
        while !rest.is_empty() {
            let now = self.now();
            let allowed_at = self
                .ledger()
                .next_say_at(&peer.session_id, SAYS_PER_WINDOW, now);
            if let Some(allowed_at) = allowed_at {
                // Over the cap: the rest stay unread and pending, and go as one batch when a slot frees.
                self.log(&format!("peer {} is at {SAYS_PER_WINDOW} says in 10 minutes; {} wait for the next batch", clean80(&peer.nickname), rest.len()));
                wake.at(allowed_at);
                return Ok(Group::Ok);
            }
            let plan = plan_say(peer, rest);
            match self
                .say(peer, &plan.taken, &plan.text, plan.file.as_ref())
                .await?
            {
                SayOutcome::Sent => {
                    self.st().retry.remove(key);
                    rest = &rest[plan.taken.len()..];
                }
                SayOutcome::Unknown => return Ok(Group::Ok), // reconciled as notes by the next pass
                SayOutcome::Closed => return Ok(Group::Blocked),
                SayOutcome::Refused => {
                    self.fail_group(key, wake);
                    return Ok(Group::Failed);
                }
            }
        }
        Ok(Group::Ok)
    }

    /// A confirmed say, a known failure ("closed" stops everything, "refused" this group), or an unknown outcome.
    async fn say(
        &self,
        peer: &Peer,
        taken: &[MessageView],
        text: &str,
        file: Option<&(String, String)>,
    ) -> Result<SayOutcome> {
        let ids: Vec<String> = taken.iter().map(|m| m.message_id.0.to_string()).collect();
        let attempt = uuid::Uuid::new_v4().to_string();
        // Written before the command runs: a crash from here leaves an attempt with no outcome.
        self.ledger()
            .begin_attempt(&attempt, &peer.session_id, &ids, self.now())?;
        // The folder lives until the say returns, then removes the attachment with it.
        let mut folder = None;
        let mut files: Vec<String> = Vec::new();
        if let Some((name, content)) = file {
            let dir = tempfile::Builder::new()
                .prefix("b-")
                .tempdir_in(&self.bodies_dir)?;
            // tempfile's default follows the umask; the attachment is peer message text.
            create_private_dir(dir.path())?;
            let path = dir.path().join(name);
            std::io::Write::write_all(&mut open_private(&path, true)?, content.as_bytes())?;
            files.push(path.display().to_string());
            folder = Some(dir);
        }
        let result = axi::say(&*self.exec, &self.cfg.axi, text, &files).await;
        drop(folder);
        match result {
            SayResult::Sent { reply, problem } => {
                {
                    let mut ledger = self.ledger();
                    let now = self.now();
                    ledger.end_attempt(&attempt, Outcome::Sent, now)?;
                    ledger.record_say(&peer.session_id, now)?;
                    for id in &ids {
                        ledger.mark_done(id, Route::Say, now)?;
                    }
                }
                self.mark_up();
                self.ack(&ids).await;
                if let Some(reply) = reply
                    && !problem
                {
                    self.relay(peer, taken, reply).await?;
                }
                Ok(SayOutcome::Sent)
            }
            SayResult::Failed {
                failure,
                known,
                detail,
            } => {
                self.mark_down(&format!("{}: {detail}", failure_word(failure)));
                if !known {
                    // The turn may have been accepted already. It counts against the cap, and is filed
                    // by the reconcile step; saying it again could put it before the first mate twice.
                    self.ledger().record_say(&peer.session_id, self.now())?;
                    self.log(&format!("say to infinitary for {} has an unknown outcome ({detail}); it will be filed, not repeated", clean80(&peer.nickname)));
                    self.schedule(self.timing.batch_ms);
                    return Ok(SayOutcome::Unknown);
                }
                self.ledger()
                    .end_attempt(&attempt, Outcome::Refused, self.now())?;
                if matches!(failure, Failure::Closed | Failure::NotStarted) {
                    let until = self.block_for_backoff();
                    self.schedule(until - self.now());
                    return Ok(SayOutcome::Closed);
                }
                Ok(SayOutcome::Refused)
            }
        }
    }

    fn block_for_backoff(&self) -> i64 {
        let mut st = self.st();
        st.blocked_until = self.now() + backoff_ms(st.failures);
        st.blocked_until
    }

    // ── Notes ────────────────────────────────────────────────────────────

    async fn note_group(
        &self,
        key: &str,
        peer: &Peer,
        messages: &[MessageView],
        why: NoteReason,
        wake: &mut Wake,
    ) -> Result<Group> {
        for m in messages {
            let id = m.message_id.0.as_ref();
            let result = axi::note(
                &*self.exec,
                &self.cfg.axi,
                &render_note(peer, m, why),
                &format!("marshal:{id}"),
            )
            .await;
            match result {
                NoteResult::Recorded => {
                    self.mark_up();
                    self.ledger().mark_done(id, Route::Note, self.now())?;
                    self.ack(&[id.to_string()]).await;
                }
                NoteResult::Failed { failure, detail } => {
                    self.mark_down(&format!("{}: {detail}", failure_word(failure)));
                    if matches!(failure, Failure::Closed | Failure::NotStarted) {
                        let until = self.block_for_backoff();
                        wake.at(until);
                        return Ok(Group::Blocked);
                    }
                    self.fail_group(key, wake);
                    return Ok(Group::Failed);
                }
            }
        }
        self.st().retry.remove(key);
        Ok(Group::Ok)
    }

    /// The messages of an unconfirmed say, filed as idempotent notes (one request id each).
    async fn reconcile(
        &self,
        attempt: &Attempt,
        unread: &[MessageView],
        wake: &mut Wake,
    ) -> Result<Group> {
        let key = format!("reconcile:{}", attempt.id);
        if let Some(at) = self.retry_at(&key) {
            wake.at(at);
            return Ok(Group::Ok);
        }
        let messages: Vec<MessageView> = {
            let ledger = self.ledger();
            attempt
                .ids
                .iter()
                .filter_map(|id| unread.iter().find(|m| m.message_id.0.as_ref() == id))
                .filter(|m| !ledger.is_done(m.message_id.0.as_ref()))
                .cloned()
                .collect()
        };
        if !messages.is_empty() {
            let row = self.link.session_row(&attempt.peer);
            let peer = peer_of(
                &messages[0],
                row.as_ref(),
                &self.link.nickname_for(&attempt.peer),
            );
            let outcome = self
                .note_group(&key, &peer, &messages, NoteReason::Unconfirmed, wake)
                .await?;
            if outcome != Group::Ok {
                return Ok(outcome);
            }
        }
        // Everything it carried is filed, or was already read elsewhere.
        self.ledger()
            .end_attempt(&attempt.id, Outcome::Dropped, self.now())?;
        self.st().retry.remove(&key);
        Ok(Group::Ok)
    }

    // ── Acks and replies ─────────────────────────────────────────────────

    /// Marshal may refuse or lose the ack; the ledger keeps the next drain from repeating the say.
    async fn ack(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let command = AckMessages {
            message_ids: ids.iter().map(|id| message_id(id)).collect(),
            as_session: Some(session_id(&self.cfg.session_id)),
        };
        match self.link.ack(command).await {
            Ok(_) => self.st().freed += ids.len(),
            Err(error) => {
                self.log(&format!(
                    "ack failed, will repeat on the next drain: {error}"
                ));
                self.schedule(self.timing.batch_ms);
            }
        }
    }

    /// The reply is owed durably first, so a transient relay failure keeps it and the inbound ack is untouched.
    async fn relay(&self, peer: &Peer, messages: &[MessageView], reply: String) -> Result<()> {
        let parent = messages[messages.len() - 1].message_id.0.to_string();
        self.ledger().owe(OwedReply {
            parent,
            peer: peer.session_id.clone(),
            body: reply,
            at: self.now(),
        })?;
        self.send_owed_replies().await;
        Ok(())
    }

    async fn send_owed_replies(&self) {
        let owed = self.ledger().owed_replies();
        for reply in owed {
            // Marshal resolves a token by id, then nickname, operator, and prefix. A reply goes only
            // to the exact session that wrote the message, never to whoever the token falls to.
            if !self
                .link
                .roster()
                .iter()
                .any(|s| s.id.0.as_ref() == reply.peer)
            {
                self.log(&format!(
                    "peer {} left Marshal; its reply is dropped",
                    crate::envelope::clean(&reply.peer, 80)
                ));
                self.settle(&reply.parent);
                continue;
            }
            let command = SendMessage {
                to_session_id: session_id(&reply.peer),
                response_required: false,
                delivery: DeliveryMode::default(),
                thread_id: None,
                reply_to: Some(message_id(&reply.parent)),
                body: reply.body.clone(),
                as_session: Some(session_id(&self.cfg.session_id)),
            };
            match self.link.send_message(command).await {
                Ok(_) => self.settle(&reply.parent),
                // Not sent: keep it.
                Err(LinkError::Disconnected) => self.schedule(self.timing.poll_ms),
                // Timed out (it may have gone) or refused (it will be refused again): never replayed.
                Err(error) => {
                    self.log(&format!(
                        "reply to {} not delivered: {error}",
                        crate::envelope::clean(&reply.peer, 80)
                    ));
                    self.settle(&reply.parent);
                }
            }
        }
    }

    fn settle(&self, parent: &str) {
        if let Err(error) = self.ledger().settle_reply(parent, self.now()) {
            self.log(&format!("ledger write failed: {error}"));
        }
    }
}

fn failure_word(failure: Failure) -> &'static str {
    match failure {
        Failure::Closed => "closed",
        Failure::Refused => "refused",
        Failure::NotStarted => "not-started",
        Failure::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::CONSENT_LINE;
    use crate::testkit::{ME, Reply, Rig, eventually, message, peer_row};

    fn msg(id: &str, from: &str, body: &str, sent_at: i64) -> MessageView {
        let mut m = message(id, from);
        m.body = body.into();
        m.sent_at = sent_at;
        m
    }

    fn threaded(id: &str, from: &str, thread: &str, sent_at: i64) -> MessageView {
        let mut m = msg(id, from, "hello", sent_at);
        m.thread_id = Some(thread.to_string());
        m
    }

    #[tokio::test]
    async fn a_say_to_the_first_mate_is_acked_only_after_infinitary_confirms_it() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "ship it?", 1_000));
        rig.axi.on_say_with({
            let link = Arc::clone(&rig.link);
            move |_| {
                // The ack must not exist yet while the say is in flight.
                assert_eq!(link.unread(), vec!["m1"], "acked before the say returned");
                Reply::Ok
            }
        });
        rig.service.drain_now().await;
        let says = rig.axi.verbs("say");
        assert_eq!(says.len(), 1);
        assert!(says[0].text.contains("ship it?"));
        assert!(
            says[0].text.contains(CONSENT_LINE),
            "the guarded-consent line travels with every say"
        );
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn a_refused_say_stays_unread_and_is_retried_after_the_backoff_not_at_once() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        rig.axi.on_say(Reply::Refused);
        rig.service.drain_now().await;
        rig.service.drain_now().await;
        assert_eq!(
            rig.axi.verbs("say").len(),
            1,
            "no retry before the backoff has passed"
        );
        assert_eq!(rig.link.unread(), vec!["m1"]);

        rig.axi.on_say(Reply::Ok);
        rig.advance(5_001);
        rig.service.drain_now().await;
        assert_eq!(rig.axi.verbs("say").len(), 2);
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn one_peers_refusal_does_not_hold_back_another_peers_say() {
        let rig = Rig::new();
        rig.link
            .rows
            .lock()
            .unwrap()
            .insert("peer-c".into(), peer_row("peer-c", "trevor"));
        rig.link.deliver(msg("m1", "peer-a", "BODY-A", 1_000));
        rig.link.deliver(msg("m2", "peer-c", "BODY-C", 1_001));
        rig.axi.on_say_with(|call| {
            if call.text.contains("BODY-A") {
                Reply::Refused
            } else {
                Reply::Ok
            }
        });
        rig.service.drain_now().await;
        assert_eq!(rig.link.unread(), vec!["m1"]);
    }

    #[tokio::test]
    async fn a_closed_app_blocks_everything_and_nothing_is_acked_until_it_opens() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        rig.link.deliver(msg("m2", "peer-b", "hi", 1_001));
        rig.axi.on_all(Reply::Closed);
        rig.service.drain_now().await;
        rig.service.drain_now().await;
        assert_eq!(
            rig.axi.calls().len(),
            1,
            "a closed app is tried once, then left alone until the backoff ends"
        );
        assert_eq!(rig.link.unread().len(), 2);

        rig.axi.on_all(Reply::Ok);
        rig.advance(5_001);
        rig.service.drain_now().await;
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn a_command_that_never_started_is_treated_like_a_closed_app_and_retried() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        rig.axi.on_say(Reply::Unspawned);
        rig.service.drain_now().await;
        assert_eq!(rig.link.unread(), vec!["m1"]);
        rig.axi.on_say(Reply::Ok);
        rig.advance(5_001);
        rig.service.drain_now().await;
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn a_say_whose_outcome_is_unknown_is_filed_as_a_note_and_never_said_again() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        rig.axi.on_say(Reply::TimedOut);
        rig.service.drain_now().await;
        assert_eq!(
            rig.link.unread(),
            vec!["m1"],
            "not acked on an unknown outcome"
        );
        rig.service.drain_now().await;
        assert_eq!(rig.axi.verbs("say").len(), 1, "never repeated");
        let notes = rig.axi.verbs("note");
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].args.contains(&"marshal:m1".to_string()),
            "one idempotent request id per message"
        );
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn an_attempt_with_no_result_from_a_crashed_run_is_filed_not_said_again() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut ledger =
                Ledger::open(&dir.path().join("ledger.jsonl"), SAY_WINDOW_MS, 1_000_000).unwrap();
            ledger
                .begin_attempt("crashed", "peer-a", &["m1".to_string()], 999_000)
                .unwrap();
        }
        let rig = Rig::in_dir(dir, |_| {});
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        rig.service.drain_now().await;
        assert!(rig.axi.verbs("say").is_empty());
        assert_eq!(rig.axi.verbs("note").len(), 1);
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn a_confirmed_say_whose_ack_was_lost_is_acked_after_a_restart_without_saying_again() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        rig.link
            .ack_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
        rig.service.drain_now().await;
        assert_eq!(rig.axi.verbs("say").len(), 1);
        assert_eq!(rig.link.unread(), vec!["m1"]);

        let Rig { dir, .. } = rig;
        let restarted = Rig::in_dir(dir, |_| {});
        restarted.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        restarted.service.drain_now().await;
        assert!(
            restarted.axi.verbs("say").is_empty(),
            "the ledger remembers the confirmed say"
        );
        assert!(restarted.link.unread().is_empty());
    }

    #[tokio::test]
    async fn another_installs_live_row_blocks_draining_and_a_stale_one_is_taken_over() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        let mut foreign = peer_row(ME, "trevor");
        foreign.agent_id = Some("marshal-infinitary:other-install:x".into());
        foreign.last_activity_at = Some(1_000_000);
        rig.link
            .rows
            .lock()
            .unwrap()
            .insert(ME.into(), foreign.clone());
        rig.service.drain_now().await;
        assert!(
            rig.axi.calls().is_empty(),
            "a live foreign registration is never drained"
        );
        assert!(
            rig.log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("another install"))
        );
        assert_eq!(rig.link.unread(), vec!["m1"]);

        foreign.last_activity_at = Some(1_000_000 - 60_000);
        rig.link.rows.lock().unwrap().insert(ME.into(), foreign);
        rig.service.drain_now().await;
        assert!(rig.link.unread().is_empty());
        let row = rig.link.session_row(ME).unwrap();
        assert!(
            row.agent_id
                .unwrap()
                .starts_with("marshal-infinitary:install-test:")
        );
    }

    #[tokio::test]
    async fn a_row_left_by_an_earlier_run_of_this_install_is_taken_over_at_once() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        let mut earlier = peer_row(ME, "trevor");
        earlier.agent_id = Some("marshal-infinitary:install-test:older-run".into());
        earlier.last_activity_at = Some(1_000_000);
        rig.link.rows.lock().unwrap().insert(ME.into(), earlier);
        rig.service.drain_now().await;
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn the_registered_row_carries_what_marshal_and_the_mcp_need() {
        let rig = Rig::new();
        rig.service.drain_now().await;
        let row = rig.link.session_row(ME).unwrap();
        assert_eq!(row.kind.as_deref(), Some("infinitary"));
        assert_eq!(row.session_name.as_deref(), Some("first-mate"));
        assert_eq!(
            row.acks_pushes,
            Some(true),
            "the daemon would mark pushes read without it"
        );
        assert_eq!(row.channels_enabled, Some(true));
        assert_eq!(row.operator.as_deref(), Some("trevor"));
    }

    #[tokio::test]
    async fn only_peers_reporting_the_captains_operator_name_are_said_the_rest_are_filed_as_notes()
    {
        let rig = Rig::new();
        let mut loud = peer_row("peer-d", "TREVOR ");
        loud.operator = Some("TREVOR ".into());
        rig.link.rows.lock().unwrap().insert("peer-d".into(), loud);
        let mut nameless = peer_row("peer-e", "x");
        nameless.operator = None;
        rig.link
            .rows
            .lock()
            .unwrap()
            .insert("peer-e".into(), nameless);
        rig.link
            .deliver(msg("m-other", "peer-b", "from someone else", 1_000));
        rig.link
            .deliver(msg("m-none", "peer-e", "from nobody", 1_001));
        rig.link
            .deliver(msg("m-case", "peer-d", "from the captain", 1_002));
        rig.service.drain_now().await;
        let says = rig.axi.verbs("say");
        assert_eq!(says.len(), 1);
        assert!(says[0].text.contains("from the captain"));
        let notes = rig.axi.verbs("note");
        assert_eq!(notes.len(), 2);
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn a_burst_from_one_peer_in_one_thread_is_one_say_and_all_of_it_is_acked() {
        let rig = Rig::new();
        for i in 0..3 {
            rig.link.deliver(msg(
                &format!("m{i}"),
                "peer-a",
                &format!("part {i}"),
                1_000 + i,
            ));
        }
        rig.service.drain_now().await;
        let says = rig.axi.verbs("say");
        assert_eq!(says.len(), 1);
        assert!((0..3).all(|i| says[0].text.contains(&format!("part {i}"))));
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn separate_threads_from_one_peer_are_separate_says() {
        let rig = Rig::new();
        rig.link.deliver(threaded("m1", "peer-a", "t1", 1_000));
        rig.link.deliver(threaded("m2", "peer-a", "t2", 1_001));
        rig.service.drain_now().await;
        assert_eq!(rig.axi.verbs("say").len(), 2);
    }

    #[tokio::test]
    async fn a_peer_gets_six_says_in_ten_minutes_the_rest_wait_unread_and_the_cap_survives_a_restart()
     {
        let rig = Rig::new();
        for i in 0..7 {
            rig.link.deliver(threaded(
                &format!("m{i}"),
                "peer-a",
                &format!("t{i}"),
                1_000 + i,
            ));
        }
        rig.service.drain_now().await;
        assert_eq!(rig.axi.verbs("say").len(), 6);
        assert_eq!(rig.link.unread(), vec!["m6"]);

        let Rig { dir, link, .. } = rig;
        let leftover = link.inbox.lock().unwrap()[6].clone();
        let restarted = Rig::in_dir(dir, |_| {});
        restarted.link.deliver(leftover);
        restarted.service.drain_now().await;
        assert!(
            restarted.axi.verbs("say").is_empty(),
            "the window is kept in the ledger across a restart"
        );
        assert_eq!(restarted.link.unread(), vec!["m6"]);

        restarted.advance(SAY_WINDOW_MS + 1);
        restarted.service.drain_now().await;
        assert_eq!(restarted.axi.verbs("say").len(), 1);
        assert!(restarted.link.unread().is_empty());
    }

    #[tokio::test]
    async fn a_long_body_goes_as_a_private_attachment_that_is_removed_afterwards() {
        let rig = Rig::new();
        let long = "x".repeat(25_000);
        rig.link.deliver(msg("m1", "peer-a", &long, 1_000));
        rig.service.drain_now().await;
        let says = rig.axi.verbs("say");
        assert_eq!(says.len(), 1);
        assert!(
            says[0].text.len() < 18_000,
            "the command line carries a pointer, not the body"
        );
        let file = says[0].attachment.clone().expect("a --file was attached");
        assert!(file.content.contains(&long));
        #[cfg(unix)]
        assert_eq!((file.mode, file.dir_mode), (0o600, 0o700));
        assert!(
            !std::path::Path::new(&file.path).exists(),
            "removed once the say returned"
        );
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn two_attachments_never_share_a_path() {
        let rig = Rig::new();
        rig.link.deliver(threaded("m1", "peer-a", "t1", 1_000));
        rig.link.deliver(threaded("m2", "peer-a", "t2", 1_001));
        rig.link
            .inbox
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(|m| m.body = "y".repeat(20_000));
        rig.service.drain_now().await;
        let says = rig.axi.verbs("say");
        assert_eq!(says.len(), 2);
        assert_ne!(
            says[0].attachment.as_ref().unwrap().path,
            says[1].attachment.as_ref().unwrap().path
        );
    }

    #[tokio::test]
    async fn the_first_mates_answer_is_relayed_as_a_threaded_reply_to_the_last_message() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "one", 1_000));
        rig.link.deliver(msg("m2", "peer-a", "two", 1_001));
        rig.axi.on_say(Reply::Said("Go ahead.".into()));
        rig.service.drain_now().await;
        let sent = rig.link.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to_session_id.0.as_ref(), "peer-a");
        assert_eq!(sent[0].reply_to.as_ref().unwrap().0.as_ref(), "m2");
        assert_eq!(sent[0].body, "Go ahead.");
        assert_eq!(sent[0].as_session.as_ref().unwrap().0.as_ref(), ME);
        assert!(!sent[0].response_required);
    }

    #[tokio::test]
    async fn no_reply_line_means_no_message_back() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        rig.service.drain_now().await;
        assert!(rig.link.sent.lock().unwrap().is_empty());
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn a_reply_for_a_peer_that_left_marshal_is_dropped_not_sent_to_a_lookalike() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        let link = Arc::clone(&rig.link);
        rig.axi.on_say_with(move |_| {
            link.rows.lock().unwrap().remove("peer-a");
            Reply::Said("late".into())
        });
        rig.service.drain_now().await;
        assert!(rig.link.sent.lock().unwrap().is_empty());
        rig.service.drain_now().await;
        assert!(
            rig.link.sent.lock().unwrap().is_empty(),
            "dropped for good, not retried"
        );
    }

    #[tokio::test]
    async fn a_reply_that_could_not_be_sent_while_disconnected_is_kept_and_sent_later_without_a_second_say()
     {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        rig.axi.on_say(Reply::Said("answer".into()));
        rig.link.fail("SendMessage", LinkError::Disconnected);
        rig.service.drain_now().await;
        assert!(rig.link.sent.lock().unwrap().is_empty());
        assert!(
            rig.link.unread().is_empty(),
            "the inbound message is acked whatever happens to the reply"
        );

        rig.service.drain_now().await;
        assert_eq!(rig.link.sent.lock().unwrap().len(), 1);
        assert_eq!(rig.axi.verbs("say").len(), 1);
    }

    #[tokio::test]
    async fn a_reply_that_timed_out_may_have_gone_and_is_never_replayed() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        rig.axi.on_say(Reply::Said("answer".into()));
        rig.link
            .fail("SendMessage", LinkError::Timeout("SendMessage".into()));
        rig.service.drain_now().await;
        rig.service.drain_now().await;
        assert!(rig.link.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_first_mates_own_messages_are_acked_without_a_say() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", ME, "echo", 1_000));
        rig.service.drain_now().await;
        assert!(rig.axi.calls().is_empty());
        assert!(rig.link.unread().is_empty());
    }

    #[tokio::test]
    async fn another_peers_older_mail_is_found_when_a_newer_backlog_fills_the_page() {
        let rig = Rig::new();
        rig.link.deliver(msg("old", "peer-a", "ORIGINAL", 1));
        for i in 0..120 {
            rig.link
                .deliver(msg(&format!("n{i}"), "peer-b", "noise", 2_000 + i));
        }
        rig.service.drain_now().await;
        let says = rig.axi.verbs("say");
        assert_eq!(
            says.len(),
            1,
            "the captain's own peer is not starved by the other operator's backlog"
        );
        assert!(says[0].text.contains("ORIGINAL"));
    }

    #[tokio::test]
    async fn the_status_mirrored_to_marshal_carries_counts_and_never_task_titles() {
        let rig = Rig::new();
        rig.service.drain_now().await;
        rig.service.probe_now().await;
        let link = Arc::clone(&rig.link);
        eventually("a mirrored status", move || {
            !link.statuses.lock().unwrap().is_empty()
        })
        .await;
        let statuses = rig.link.statuses.lock().unwrap().clone();
        assert!(
            statuses.iter().any(|s| s.contains("working")),
            "{statuses:?}"
        );
        assert!(
            statuses
                .iter()
                .all(|s| !s.contains("private task title") && !s.contains("SECRET"))
        );
    }

    #[tokio::test]
    async fn a_started_service_drains_what_was_waiting_and_wakes_on_a_push() {
        let rig = Rig::new();
        rig.link
            .deliver(msg("m1", "peer-a", "waiting at start", 1_000));
        rig.service.start();
        let link = Arc::clone(&rig.link);
        eventually("the first drain", move || link.unread().is_empty()).await;

        rig.link.deliver(msg("m2", "peer-a", "after", 1_001));
        rig.link.push();
        let link = Arc::clone(&rig.link);
        eventually("the pushed message", move || link.unread().is_empty()).await;
        rig.service.stop();
        assert_eq!(rig.axi.verbs("say").len(), 2);
    }

    #[tokio::test]
    async fn nothing_is_drained_while_marshal_is_unreachable_and_the_reconnect_drains() {
        let rig = Rig::new();
        rig.link.deliver(msg("m1", "peer-a", "hi", 1_000));
        rig.link.set_connected(false);
        rig.service.start();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(rig.axi.verbs("say").is_empty());
        assert_eq!(rig.link.unread(), vec!["m1"]);

        rig.link.set_connected(true);
        let link = Arc::clone(&rig.link);
        eventually("the drain after reconnect", move || {
            link.unread().is_empty()
        })
        .await;
        rig.service.stop();
    }
}
