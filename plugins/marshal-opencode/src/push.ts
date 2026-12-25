// Kept out of index.ts: opencode treats every function a plugin module
// exports as a plugin.

import type { NotifyChannelMeta, SessionIntake } from "./entities.js";
import { inboxDescription } from "./presentation.js";

export interface InboxEntry {
  body: string;
  sentAt?: number;
  messageId?: string;
  sender?: string;
  fromSession?: string;
  host?: string;
  operator?: string;
  toOperator?: string;
  room?: string;
  threadId?: string;
  replyTo?: string;
  responseRequired?: boolean;
  bodyTruncated?: boolean;
}

export interface DeliveredInbox {
  text: string;
  description: string;
  entries: InboxEntry[];
}

function escapeAttr(value: string): string {
  return value
    .replace(/[\r\n\t]/g, " ")
    .replace(/&/g, "&amp;")
    .replace(/"/g, "&quot;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;");
}

/** Escape closing marshal envelope tags in peer bodies so a message cannot
 *  break out of its own <marshal_message> / <marshal_inbox> block or spoof a
 *  second message header, while keeping markdown/code readable. */
function escapePeerBody(body: string): string {
  return body.replace(/<(\/?\s*marshal_(?:message|inbox)\b)/gi, "&lt;$1");
}

function formatSentAt(sentAt: number | undefined): string | undefined {
  if (typeof sentAt !== "number" || !Number.isFinite(sentAt) || sentAt <= 0) return undefined;
  const date = new Date(sentAt);
  return Number.isNaN(date.getTime()) ? undefined : date.toISOString();
}

export function renderMarshalMessage(entry: InboxEntry): string {
  const attrs: Array<[string, string]> = [];
  if (entry.messageId) attrs.push(["id", entry.messageId]);
  attrs.push(["from", entry.sender || "a sibling session"]);
  if (entry.fromSession) attrs.push(["from_session", entry.fromSession]);
  if (entry.host) attrs.push(["host", entry.host]);
  if (entry.operator) attrs.push(["operator", entry.operator]);
  if (entry.toOperator) attrs.push(["to_operator", entry.toOperator]);
  if (entry.room) attrs.push(["room", entry.room]);
  if (entry.threadId) attrs.push(["thread_id", entry.threadId]);
  if (entry.replyTo) attrs.push(["reply_to", entry.replyTo]);
  const iso = formatSentAt(entry.sentAt);
  if (iso) attrs.push(["sent_at", iso]);
  attrs.push(["response_required", String(entry.responseRequired ?? false)]);
  if (entry.bodyTruncated) attrs.push(["truncated", "true"]);

  const attrText = attrs.map(([k, v]) => `${k}="${escapeAttr(v)}"`).join(" ");
  let body = escapePeerBody(entry.body);
  if (entry.bodyTruncated) {
    const id = entry.messageId ? ` (message ${entry.messageId})` : "";
    body = `${body}\n[preview truncated; read the full message with marshal_messages${id}]`;
  }
  return `<marshal_message ${attrText}>\n${body}\n</marshal_message>`;
}

/** Merge unread daemon inbox entries and deferred live pushes into a single
 *  chronological (oldest-first) list, deduplicating by messageId when present. */
export function mergeInboxEntries(
  inbox: ReadonlyArray<InboxEntry>,
  deferred: ReadonlyArray<InboxEntry>,
): InboxEntry[] {
  interface TaggedEntry {
    entry: InboxEntry;
    hasTime: boolean;
    sentAt: number;
    sourceOrder: number;
    seq: number;
  }

  const seenIds = new Set<string>();
  const tagged: TaggedEntry[] = [];
  const push = (list: ReadonlyArray<InboxEntry>, sourceOrder: number) => {
    list.forEach((entry, seq) => {
      if (entry.messageId) {
        if (seenIds.has(entry.messageId)) return;
        seenIds.add(entry.messageId);
      }
      const hasTime = typeof entry.sentAt === "number" && Number.isFinite(entry.sentAt);
      tagged.push({
        entry,
        hasTime,
        sentAt: hasTime ? entry.sentAt! : 0,
        sourceOrder,
        seq,
      });
    });
  };

  push(inbox, 0);
  push(deferred, 1);

  tagged.sort((a, b) => {
    if (a.hasTime !== b.hasTime) return a.hasTime ? -1 : 1;
    if (a.hasTime && a.sentAt !== b.sentAt) return a.sentAt - b.sentAt;
    if (a.hasTime && a.entry.messageId && b.entry.messageId && a.entry.messageId !== b.entry.messageId) {
      return a.entry.messageId < b.entry.messageId ? -1 : 1;
    }
    if (a.sourceOrder !== b.sourceOrder) return a.sourceOrder - b.sourceOrder;
    return a.seq - b.seq;
  });

  return tagged.map((item) => item.entry);
}

export function formatInboxEntries(entries: ReadonlyArray<InboxEntry>): DeliveredInbox | null {
  if (entries.length === 0) return null;
  const rendered = entries.map(renderMarshalMessage);
  const text =
    rendered.length === 1
      ? rendered[0]
      : `<marshal_inbox count="${rendered.length}">\n${rendered.join("\n")}\n</marshal_inbox>`;
  return {
    text,
    description: inboxDescription(
      entries.map((entry) => entry.sender),
      entries.length,
    ),
    entries: [...entries],
  };
}

export function pushEntry(who: string, meta: NotifyChannelMeta): InboxEntry {
  const participant =
    meta.from_participant && meta.from_participant.sessionId === meta.from_session
      ? meta.from_participant
      : undefined;
  return {
    body: meta.body ?? "",
    sentAt: meta.sent_at,
    messageId: meta.message_id,
    sender: participant?.nickname ?? who,
    fromSession: meta.from_session ?? participant?.sessionId,
    host: participant?.host,
    operator: participant?.operator,
    toOperator: meta.to_operator ?? undefined,
    room: meta.room,
    threadId: meta.thread_id,
    replyTo: meta.reply_to,
    responseRequired: meta.response_required ?? false,
    bodyTruncated: meta.body_truncated ?? false,
  };
}

/** The turn text for a live push. `meta.body` is a bounded preview; when the
 *  daemon cut it, say so and name the message, so the agent reads the rest
 *  with marshal_messages instead of acting on half a message. */
export function pushText(who: string, meta: NotifyChannelMeta): string {
  return renderMarshalMessage(pushEntry(who, meta));
}

export interface PushDeliveryDeps {
  showToast: (meta: NotifyChannelMeta) => void;
  currentIntake: (sessionId: string) => SessionIntake;
  drainInbox: (sessionId: string) => Promise<InboxEntry[]>;
  prompt: (sessionId: string, delivery: DeliveredInbox) => Promise<void>;
  log?: (message: string) => void;
}

export class PushDeliveryController {
  readonly busySessions = new Set<string>();
  readonly deferredPushes = new Map<string, InboxEntry[]>();

  async handleNotify(meta: NotifyChannelMeta, deps: PushDeliveryDeps): Promise<void> {
    deps.showToast(meta);
    const sid = meta.to_session;
    if (!sid) return;
    if (meta.delivery === "queue" || deps.currentIntake(sid) === "inbox_only") {
      deps.log?.(`marshal: skipped auto-advance for ${sid} (delivery=${meta.delivery ?? "interrupt"}, intake=${deps.currentIntake(sid)})`);
      return;
    }
    const who = meta.from_nickname ?? meta.from_session ?? "a sibling session";
    const entries: InboxEntry[] = meta.body
      ? [pushEntry(who, meta)]
      : await deps.drainInbox(sid);
    if (entries.length === 0) {
      deps.log?.(`marshal: inbound push for ${sid} had no body and inbox was empty`);
      return;
    }
    if (this.busySessions.has(sid)) {
      const pending = this.deferredPushes.get(sid) ?? [];
      pending.push(...entries);
      this.deferredPushes.set(sid, pending);
      deps.log?.(`marshal: deferred inbound push for busy session ${sid} (${pending.length} pending)`);
      return;
    }
    const delivered = formatInboxEntries(mergeInboxEntries([], entries));
    if (!delivered) return;
    deps.log?.(`marshal: auto-advancing ${sid} (${delivered.text.length} chars)`);
    await deps.prompt(sid, delivered);
  }

  async handleSessionEvent(
    eventType: string,
    sid: string,
    statusType: string | undefined,
    deps: Pick<PushDeliveryDeps, "prompt" | "log">,
  ): Promise<void> {
    if (eventType === "session.deleted") {
      this.busySessions.delete(sid);
      this.deferredPushes.delete(sid);
      return;
    }
    if (eventType === "session.status") {
      if (statusType === "busy") {
        this.busySessions.add(sid);
        return;
      }
      if (statusType === "idle") {
        this.busySessions.delete(sid);
        await this.flushDeferred(sid, deps);
      }
      return;
    }
    if (eventType === "session.idle") {
      this.busySessions.delete(sid);
      await this.flushDeferred(sid, deps);
    }
  }

  drainDeferred(sid: string): InboxEntry[] {
    const pending = this.deferredPushes.get(sid);
    if (!pending || pending.length === 0) return [];
    this.deferredPushes.delete(sid);
    return mergeInboxEntries([], pending);
  }

  async drainForChatMessage(
    sid: string,
    deps: Pick<PushDeliveryDeps, "currentIntake" | "drainInbox">,
  ): Promise<DeliveredInbox | null> {
    const inbox = deps.currentIntake(sid) === "inbox_only" ? [] : await deps.drainInbox(sid);
    const deferred = this.drainDeferred(sid);
    return formatInboxEntries(mergeInboxEntries(inbox, deferred));
  }

  private async flushDeferred(
    sid: string,
    deps: Pick<PushDeliveryDeps, "prompt" | "log">,
  ): Promise<void> {
    const delivered = formatInboxEntries(this.drainDeferred(sid));
    if (!delivered) return;
    deps.log?.(`marshal: flushing deferred pushes for ${sid} (${delivered.text.length} chars)`);
    await deps.prompt(sid, delivered);
  }
}
