// MarshalDaemon — the opencode-side equivalent of the Rust marshal-shim's
// daemon wiring, built on the @myko/core TypeScript client.
//
// Responsibilities (1:1 with the shim's main.rs, minus the Claude-specific
// session-id archaeology and the MCP stdio transport):
//   - hold one autoreconnecting WS to the marshal daemon,
//   - SET a `Session` roster row per live opencode session and keep its
//     liveness fresh (5s cadence, like the shim's roster-publish loop),
//   - re-SET every tracked session on reconnect (the daemon's roster is
//     in-memory and lost on restart),
//   - run the write commands (send/broadcast/join/leave/status/ack) and the
//     per-turn inbox pull, all carrying `asSession` for caller identity,
//   - surface inbound `NotifyChannel` pushes to a callback (→ TUI toast).
//
// Unlike Claude Code, opencode hands the plugin the session id directly, so
// the entire parent-PID / ~/.claude / ctime discovery stack the shim needs
// simply doesn't exist here.

import { ConnectionStatus, MykoClient } from "@myko/core";
import { sessionDescription } from "./presentation.js";
import { formatInboxEntries, mergeInboxEntries, type InboxEntry } from "./push.js";
import type { MEvent } from "@myko/core";

import {
  ackMessages,
  addRoomMember,
  broadcastMessage,
  defaultIntake,
  getAllSessions,
  getAllSessionNicknames,
  joinRoom,
  leaveRoom,
  NOTIFY_CHANNEL_COMMAND_ID,
  parseSessionIntake,
  readMessages,
  removeRoomMember,
  sendMessage,
  setLastActivityAt,
  setLeviTask,
  setSessionIntake,
  setSessionStatus,
  setSessionUrl,
  type AddRoomMemberResult,
  type BroadcastMessageResult,
  type DeliveryMode,
  type JoinRoomResult,
  type LeaveRoomResult,
  type MarshalCommand,
  type MarshalQuery,
  type MessageView,
  type NotifyChannelMeta,
  type ReadMessagesResult,
  type RemoveRoomMemberResult,
  type SendMessageResult,
  type SessionIntake,
  type SessionItem,
  type SessionNicknameItem,
} from "./entities.js";
import type { Identity } from "./identity.js";

const LIVENESS_INTERVAL_MS = 5_000;
const INBOX_PULL_LIMIT = 20;
// Marshal context enriches a turn but must never gate the harness itself. A
// disconnected Myko client keeps sendCommand pending while it reconnects, so
// bound the optional per-turn inbox read and fail open.
const INBOX_COMMAND_TIMEOUT_MS = 1_500;
const SOURCE_ID = "marshal-opencode";

/** myko's CellServer serves its WebSocket at the `/myko` path. The fleet (and
 *  the Rust shim) configure the daemon address WITHOUT that path — bare
 *  `ws://host:6155` — and the Rust client appends it internally. The @myko/core
 *  TS client opens the address verbatim, so we append `/myko` ourselves when
 *  the configured address carries no path. Idempotent if it's already there. */
export function withMykoPath(addr: string): string {
  try {
    const u = new URL(addr);
    if (u.pathname === "" || u.pathname === "/") u.pathname = "/myko";
    return u.toString().replace(/\/$/, "");
  } catch {
    return /\/myko\/?$/.test(addr) ? addr : `${addr.replace(/\/+$/, "")}/myko`;
  }
}

export interface DaemonConfig {
  address: string;
  cwd: string;
  identity: Identity;
  log?: (msg: string) => void;
}

type NotifyHandler = (meta: NotifyChannelMeta) => void;

export class MarshalDaemon {
  private readonly client = new MykoClient();
  private readonly cfg: DaemonConfig;
  private readonly log: (msg: string) => void;
  private readonly initialIntake: SessionIntake;

  /** One roster row per live opencode session id. A single opencode process
   *  can host several sessions; they share this one WS (and thus one server
   *  client_id), and inbound pushes are routed by `meta.to_session`. */
  private readonly sessions = new Map<string, SessionItem>();
  private readonly communicated = new Map<string, Set<string>>();
  private lastSessionId: string | undefined;

  /** Latest roster snapshot, kept warm by a standing query subscription so
   *  inbox rendering can label senders without a per-turn fetch. */
  private roster: SessionItem[] = [];
  private rosterFingerprint = "";

  /** Daemon-assigned handles, kept warm the same way. Read instead of
   *  recomputing, so a wordlist change never desyncs us from the roster. */
  private nicknames: SessionNicknameItem[] = [];

  /** Per-session serialization for `drainInbox`. Two `onNotify` pushes for the
   *  same session would each read the unread set before either acks, then
   *  render + inject the same messages twice. Chain drains so read→ack is
   *  atomic per session. */
  private readonly draining = new Map<string, Promise<InboxEntry[]>>();
  private notifyHandler: NotifyHandler | null = null;
  private livenessTimer: ReturnType<typeof setInterval> | null = null;
  private started = false;
  private connected = false;
  private rosterChangedHandler: (() => void) | null = null;
  private connectionChangedHandler: ((connected: boolean) => void) | null = null;

  constructor(cfg: DaemonConfig) {
    this.cfg = cfg;
    this.log = cfg.log ?? (() => {});
    this.initialIntake =
      parseSessionIntake(process.env.MARSHAL_INTAKE) ?? defaultIntake(this.cfg.identity.agentId);
  }

  /** Open the connection and wire reconnect + push handling. Idempotent. */
  start(): void {
    if (this.started) return;
    this.started = true;

    // Re-SET every tracked session whenever a connection (re)establishes —
    // the daemon's roster is in-memory and a restart drops every row.
    this.client.connectionStatus$.subscribe((status) => {
      if (status === ConnectionStatus.Connected) {
        this.connected = true;
        this.connectionChangedHandler?.(true);
        this.log(`connected to ${this.cfg.address}; re-publishing ${this.sessions.size} session(s)`);
        for (const item of this.sessions.values()) this.emitSet(item);
      } else if (status === ConnectionStatus.Disconnected) {
        this.connected = false;
        this.connectionChangedHandler?.(false);
        this.log("disconnected from daemon");
      }
    });

    // Real-time inbound: the daemon pushes `NotifyChannel` at our WS when a
    // peer messages one of our sessions. opencode has no in-context push, so
    // we hand it to the toast callback; the authoritative in-context delivery
    // is the per-turn inbox pull (drainInbox).
    this.client.commandIncoming$.subscribe((msg) => {
      // Server-pushed command. The wire shape (verified on render-16) is
      // `{ event:"ws:m:command", data:{ commandId, command:{ content, meta } } }`.
      const data = (msg as { data?: { commandId?: string; command?: unknown } }).data;
      if (!data || data.commandId !== NOTIFY_CHANNEL_COMMAND_ID) return;
      const command = (data.command ?? {}) as { meta?: NotifyChannelMeta };
      this.notifyHandler?.(command.meta ?? {});
    });

    // Keep a warm roster snapshot for sender labelling.
    this.watch(getAllSessions()).subscribe((items) => {
      this.roster = items;
      const fingerprint = JSON.stringify(
        items.map((item) => ({
          id: item.id,
          cwd: item.cwd,
          project: item.project,
          operator: item.operator,
          host: item.host?.name,
          branch: item.gitBranch,
          task: item.currentTask,
          intake: item.intake,
        })),
      );
      if (fingerprint === this.rosterFingerprint) return;
      this.rosterFingerprint = fingerprint;
      this.rosterChangedHandler?.();
    });
    // …and the daemon-assigned handles, read wherever we show a nickname.
    this.watch(getAllSessionNicknames()).subscribe((items) => {
      this.nicknames = items;
      this.nicknamesChangedHandler?.();
    });

    this.client.setAddress(withMykoPath(this.cfg.address));
  }

  private nicknamesChangedHandler?: () => void;

  onNicknamesChanged(handler: () => void): void {
    this.nicknamesChangedHandler = handler;
  }

  assignedNickname(sessionId: string): string | undefined {
    return this.nicknames.find((item) => item.id === sessionId)?.nickname;
  }

  onNotify(handler: NotifyHandler): void {
    this.notifyHandler = handler;
  }

  onRosterChanged(handler: () => void): void {
    this.rosterChangedHandler = handler;
  }

  onConnectionChanged(handler: (connected: boolean) => void): void {
    this.connectionChangedHandler = handler;
  }

  /** Tear down: DEL every roster row, stop the heartbeat, and disconnect.
   *  Used on plugin dispose and in tests. */
  stop(): void {
    for (const item of this.sessions.values()) this.emitDel(item);
    this.sessions.clear();
    if (this.livenessTimer) {
      clearInterval(this.livenessTimer);
      this.livenessTimer = null;
    }
    this.client.disconnect();
    this.started = false;
  }

  /** SET (or refresh) the roster row for an opencode session. Idempotent —
   *  safe to call on every turn to self-heal a dropped row. */
  registerSession(sessionId: string): void {
    this.lastSessionId = sessionId;
    const existing = this.sessions.get(sessionId);
    const now = Date.now();
    const item: SessionItem = existing ?? {
      id: sessionId,
      pid: process.pid,
      cwd: this.cfg.cwd,
      connectedAt: now,
      agentId: this.cfg.identity.agentId,
      intake: this.initialIntake,
      sessionUrl: this.cfg.identity.sessionUrl,
      leviTask: this.cfg.identity.leviTask,
      operator: this.cfg.identity.operator,
      host: this.cfg.identity.host,
      gitBranch: this.cfg.identity.gitBranch,
      project: this.cfg.identity.project,
    };
    item.lastActivityAt = now;
    this.sessions.set(sessionId, item);
    this.emitSet(item);
    this.ensureLivenessTimer();
  }

  /** Bump liveness for a session without a full re-SET — cheap setter command. */
  bumpLiveness(sessionId: string): void {
    const item = this.sessions.get(sessionId);
    if (!item) return;
    item.lastActivityAt = Date.now();
    void this.send(setLastActivityAt(sessionId, item.lastActivityAt));
  }

  /** DEL the roster row when an opencode session ends. */
  deregisterSession(sessionId: string): void {
    const item = this.sessions.get(sessionId);
    if (!item) return;
    this.sessions.delete(sessionId);
    this.emitDel(item);
    if (this.sessions.size === 0 && this.livenessTimer) {
      clearInterval(this.livenessTimer);
      this.livenessTimer = null;
    }
  }

  // ── Write tools (each carries asSession = the acting session) ────────────

  sendMessage(
    asSession: string,
    to: string,
    body: string,
    responseRequired = false,
    delivery?: DeliveryMode,
    threadId?: string,
    replyTo?: string,
  ): Promise<SendMessageResult> {
    this.recordCommunication(asSession, to);
    return this.send(sendMessage(asSession, to, body, responseRequired, delivery, threadId, replyTo));
  }

  recordCommunication(sessionId: string, peerSessionId: string | undefined): void {
    if (!peerSessionId || peerSessionId === sessionId) return;
    const peers = this.communicated.get(sessionId) ?? new Set<string>();
    peers.add(peerSessionId);
    this.communicated.set(sessionId, peers);
  }

  broadcast(
    asSession: string,
    room: string,
    body: string,
    responseRequired = false,
    delivery?: DeliveryMode,
    threadId?: string,
    replyTo?: string,
  ): Promise<BroadcastMessageResult> {
    return this.send(broadcastMessage(asSession, room, body, responseRequired, delivery, threadId, replyTo));
  }

  joinRoom(asSession: string, name: string, description?: string): Promise<JoinRoomResult> {
    return this.send(joinRoom(asSession, name, description));
  }

  leaveRoom(asSession: string, room: string): Promise<LeaveRoomResult> {
    return this.send(leaveRoom(asSession, room));
  }

  addRoomMember(asSession: string, room: string, sessionId: string): Promise<AddRoomMemberResult> {
    return this.send(addRoomMember(asSession, room, sessionId));
  }

  removeRoomMember(asSession: string, room: string, sessionId: string): Promise<RemoveRoomMemberResult> {
    return this.send(removeRoomMember(asSession, room, sessionId));
  }

  setSessionUrl(sessionId: string, sessionUrl: string | null): Promise<void> {
    const item = this.sessions.get(sessionId);
    if (item) item.sessionUrl = sessionUrl ?? undefined;
    return this.send(setSessionUrl(sessionId, sessionUrl));
  }

  setLeviTask(sessionId: string, leviTask: string | null): Promise<void> {
    const item = this.sessions.get(sessionId);
    if (item) item.leviTask = leviTask ?? undefined;
    return this.send(setLeviTask(sessionId, leviTask));
  }

  setStatus(sessionId: string, text: string): Promise<void> {
    const item = this.sessions.get(sessionId);
    if (item) item.currentTask = text;
    return this.send(setSessionStatus(sessionId, text));
  }

  setIntake(sessionId: string, intake: SessionIntake): Promise<void> {
    const item = this.sessions.get(sessionId);
    if (item) item.intake = intake;
    return this.send(setSessionIntake(sessionId, intake));
  }

  currentIntake(sessionId?: string): SessionIntake {
    const sid = sessionId ?? this.lastSessionId ?? (this.sessions.keys().next().value as string | undefined);
    if (sid) {
      const local = this.sessions.get(sid)?.intake;
      if (local) return local;
      const remote = this.roster.find((item) => item.id === sid)?.intake;
      if (remote) return remote;
    }
    return this.initialIntake;
  }

  // ── Reads ────────────────────────────────────────────────────────────────

  async roster_snapshot(): Promise<SessionItem[]> {
    // Prefer the warm cache; fall back to a one-shot if it hasn't filled yet.
    if (this.roster.length > 0) return this.roster;
    return new Promise<SessionItem[]>((resolve) => {
      let done = false;
      const sub = this.watch(getAllSessions()).subscribe((items) => {
        if (done) return;
        done = true;
        resolve(items);
        queueMicrotask(() => sub.unsubscribe());
      });
    });
  }

  /** Sync read of the warm roster cache for UI getters (sidebar/statusline
   *  hooks) that must return immediately. May be empty or stale briefly after
   *  a reconnect. */
  rosterSync(): SessionItem[] {
    return this.roster;
  }

  /** Whether the daemon WS is currently connected — drives the statusline
   *  reachability segment. */
  isConnected(): boolean {
    return this.connected;
  }

  /** Pull unread inbox messages for a session, ack them, and return a rendered
   *  `<marshal_inbox>` block ready to inject — or null if the inbox is empty.
   *  This is the per-turn delivery path, byte-for-byte the same daemon
   *  semantics as Claude Code's UserPromptSubmit hook (ReadMessages →
   *  AckMessages), just driven from opencode's chat hook instead of curl. */
  /** Read message history — the caller's inbox (direct messages + the rooms
   *  they're in), or a specific room with `room`. Unlike `drainInbox` this
   *  returns ALL matching messages (read + unread) and does NOT ack, so an
   *  agent can catch up on ambient broadcasts (which are never auto-injected)
   *  and past DMs. This is what un-blinds broadcasts for opencode. */
  async readHistory(
    asSession: string,
    opts: { room?: string; since?: number; limit?: number; threadId?: string; thread_id?: string },
  ): Promise<MessageView[]> {
    const threadId = opts.threadId ?? opts.thread_id;
    const result = await this.send(
      readMessages({
        asSession,
        room: opts.room,
        // With a room, read that room; otherwise the full inbox (direct + rooms).
        inbox: opts.room ? false : true,
        sent: false,
        unread: false,
        threadId,
        since: opts.since,
        limit: opts.limit ?? 50,
      }),
    );
    const messages = result.messages ?? [];
    for (const message of messages) this.recordCommunication(asSession, message.fromSessionId);
    return messages;
  }

  /** Mark messages read so they stop surfacing in the inbox. */
  async ackMessages(asSession: string, messageIds: string[]): Promise<number> {
    await this.send(ackMessages(asSession, messageIds));
    return messageIds.length;
  }

  /** One-line render of a message for the read-history tool, with its id so the
   *  caller can ack it. */
  formatMessageLine(m: MessageView): string {
    return `- [${m.messageId}] ${this.senderLabel(m)} [response_required=${m.responseRequired ?? false}]: ${m.body}`;
  }

  async drainInbox(sessionId: string): Promise<string | null> {
    const entries = await this.drainInboxEntries(sessionId);
    return formatInboxEntries(entries)?.text ?? null;
  }

  drainInboxEntries(sessionId: string): Promise<InboxEntry[]> {
    if (!this.connected) return Promise.resolve([]);

    // Serialize concurrent drains of the SAME session (see `draining`): each
    // waits for the prior read→ack to finish, so two pushes can't both read the
    // same unread set and double-inject the same messages.
    const prev = this.draining.get(sessionId) ?? Promise.resolve<InboxEntry[]>([]);
    const next = prev.catch(() => []).then(() => this.drainInboxInner(sessionId));
    this.draining.set(sessionId, next);
    void next.finally(() => {
      if (this.draining.get(sessionId) === next) this.draining.delete(sessionId);
    });
    return next;
  }

  private async drainInboxInner(sessionId: string): Promise<InboxEntry[]> {
    let result: ReadMessagesResult | undefined;
    for (let attempt = 0; attempt < 3; attempt++) {
      try {
        // A NotifyChannel push can race the daemon's message projection. Retry
        // briefly so the live notification becomes an actual prompt turn.
        result = await this.sendForInbox(
          readMessages({
            asSession: sessionId,
            toSession: sessionId,
            inbox: false,
            sent: false,
            unread: true,
            limit: INBOX_PULL_LIMIT,
          }),
        );
      } catch (e) {
        this.log(`inbox pull failed: ${String(e)}`);
        return [];
      }
      if (result.messages && result.messages.length > 0) break;
      if (attempt < 2) await new Promise((resolve) => setTimeout(resolve, 100 * (attempt + 1)));
    }
    if (!result || !result.messages || result.messages.length === 0) return [];

    const entries = this.toInboxEntries(result.messages);

    try {
      await this.sendForInbox(ackMessages(sessionId, result.messages.map((m) => m.messageId)));
    } catch (e) {
      this.log(`inbox ack failed (will re-surface next turn): ${String(e)}`);
    }
    return entries;
  }

  // ── internals ──────────────────────────────────────────────────────────

  /** Structured inbound entries in chronological (oldest-first) order —
   *  `ReadMessages` returns newest-first for pagination, so we re-order here
   *  before rendering. */
  toInboxEntries(messages: ReadonlyArray<MessageView>): InboxEntry[] {
    const entries: InboxEntry[] = messages.map((m) => {
      const sender = this.senderParticipant(m);
      return {
        messageId: m.messageId,
        sentAt: m.sentAt,
        sender: sender.nickname,
        fromSession: sender.sessionId,
        host: sender.host,
        operator: sender.operator,
        toOperator: m.toOperator,
        room: m.toRoomId,
        threadId: m.threadId,
        replyTo: m.replyTo,
        responseRequired: m.responseRequired ?? false,
        body: m.body,
      };
    });
    return mergeInboxEntries(entries, []);
  }

  /** The sender's friendly handle: `nickname (operator@host)` — the nickname is
   *  how you address them back (send_message resolves it), so the raw session id
   *  is dropped. Falls back to just the nickname when the roster row isn't warm. */
  /** The session's daemon-assigned handle, from the warm cache. Falls back to
   *  the raw session id for the brief window before the daemon has assigned one
   *  (near-instant on a session's first SET). */
  nicknameFor(sessionId: string): string {
    return this.nicknames.find((n) => n.id === sessionId)?.nickname ?? sessionId;
  }

  currentNickname(): string | undefined {
    const sessionId = this.lastSessionId ?? (this.sessions.keys().next().value as string | undefined);
    if (!sessionId) return undefined;
    return this.nicknames.find((item) => item.id === sessionId)?.nickname;
  }

  nicknameForUi(sessionId: string): string {
    return this.nicknames.find((item) => item.id === sessionId)?.nickname ?? "(resolving)";
  }

  recentCollaborators(): SessionItem[] {
    if (!this.lastSessionId) return [];
    const peers = this.communicated.get(this.lastSessionId) ?? new Set<string>();
    return this.roster
      .filter((session) => peers.has(session.id))
      .sort((a, b) => (b.lastActivityAt ?? 0) - (a.lastActivityAt ?? 0));
  }

  private senderParticipant(message: MessageView): {
    sessionId: string;
    nickname: string;
    host?: string;
    operator?: string;
  } {
    const sessionId = message.fromSessionId;
    if (message.fromParticipant?.sessionId === sessionId) {
      return {
        sessionId,
        nickname: message.fromParticipant.nickname || this.nicknameFor(sessionId),
        host: message.fromParticipant.host,
        operator: message.fromParticipant.operator,
      };
    }
    const session = this.roster.find((row) => row.id === sessionId);
    return {
      sessionId,
      nickname: this.nicknameFor(sessionId),
      host: session?.host?.name,
      operator: session?.operator,
    };
  }

  private senderLabel(message: MessageView): string {
    return sessionDescription(this.senderParticipant(message));
  }

  private ensureLivenessTimer(): void {
    if (this.livenessTimer) return;
    this.livenessTimer = setInterval(() => {
      const now = Date.now();
      for (const [id, item] of this.sessions) {
        item.lastActivityAt = now;
        void this.send(setLastActivityAt(id, now));
      }
    }, LIVENESS_INTERVAL_MS);
    // Don't keep the opencode process alive solely for our heartbeat.
    if (typeof (this.livenessTimer as { unref?: () => void }).unref === "function") {
      (this.livenessTimer as { unref?: () => void }).unref!();
    }
  }

  private emitSet(item: SessionItem): void {
    this.client.sendEvent(this.event(item, "SET"));
  }

  private emitDel(item: SessionItem): void {
    this.client.sendEvent(this.event(item, "DEL"));
  }

  private event(item: SessionItem, changeType: "SET" | "DEL"): MEvent {
    // Matches Rust MEvent (camelCase): item / changeType / itemType / createdAt
    // / tx / sourceId (myko/core/src/wire/event/mod.rs).
    return {
      item: item as unknown as Record<string, unknown>,
      changeType,
      itemType: "Session",
      createdAt: new Date().toISOString(),
      tx: crypto.randomUUID(),
      sourceId: SOURCE_ID,
    } as unknown as MEvent;
  }

  private send<R>(command: MarshalCommand<R>): Promise<R> {
    return this.client.sendCommand(command as never) as Promise<R>;
  }

  private sendForInbox<R>(command: MarshalCommand<R>): Promise<R> {
    if (!this.connected) return Promise.reject(new Error("marshal is disconnected"));

    return new Promise<R>((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        reject(new Error(`marshal inbox command timed out after ${INBOX_COMMAND_TIMEOUT_MS}ms`));
      }, INBOX_COMMAND_TIMEOUT_MS);
      if (typeof (timer as { unref?: () => void }).unref === "function") {
        (timer as { unref?: () => void }).unref!();
      }

      void this.send(command).then(
        (value) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          resolve(value);
        },
        (error: unknown) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          reject(error);
        },
      );
    });
  }

  private watch<I>(query: MarshalQuery<I>) {
    return this.client.watchQuery(query as never) as unknown as import("rxjs").Observable<I[]>;
  }
}
