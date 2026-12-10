// Kept out of index.ts: opencode treats every function a plugin module
// exports as a plugin.

import type { NotifyChannelMeta, SessionIntake } from "./entities.js";

/** The turn text for a live push. `meta.body` is a bounded preview; when the
 *  daemon cut it, say so and name the message, so the agent reads the rest
 *  with marshal_messages instead of acting on half a message. */
export function pushText(who: string, meta: NotifyChannelMeta): string {
  const text = `new message from ${who} [response_required=${meta.response_required ?? false}]: ${meta.body ?? ""}`;
  if (!meta.body_truncated) return text;
  const id = meta.message_id ? ` (message ${meta.message_id})` : "";
  return `${text}\n[preview truncated; read the full message with marshal_messages${id}]`;
}

export interface PushDeliveryDeps {
  showToast: (meta: NotifyChannelMeta) => void;
  currentIntake: (sessionId: string) => SessionIntake;
  drainInbox: (sessionId: string) => Promise<string | null>;
  prompt: (sessionId: string, text: string) => Promise<void>;
  log?: (message: string) => void;
}

export class PushDeliveryController {
  readonly busySessions = new Set<string>();
  readonly deferredPushes = new Map<string, string[]>();

  async handleNotify(meta: NotifyChannelMeta, deps: PushDeliveryDeps): Promise<void> {
    deps.showToast(meta);
    const sid = meta.to_session;
    if (!sid) return;
    if (meta.delivery === "queue" || deps.currentIntake(sid) === "inbox_only") {
      deps.log?.(`marshal: skipped auto-advance for ${sid} (delivery=${meta.delivery ?? "interrupt"}, intake=${deps.currentIntake(sid)})`);
      return;
    }
    const who = meta.from_nickname ?? meta.from_session ?? "a sibling session";
    const text = meta.body ? pushText(who, meta) : await deps.drainInbox(sid);
    if (!text) {
      deps.log?.(`marshal: inbound push for ${sid} had no body and inbox was empty`);
      return;
    }
    if (this.busySessions.has(sid)) {
      const pending = this.deferredPushes.get(sid) ?? [];
      pending.push(text);
      this.deferredPushes.set(sid, pending);
      deps.log?.(`marshal: deferred inbound push for busy session ${sid} (${pending.length} pending)`);
      return;
    }
    deps.log?.(`marshal: auto-advancing ${sid} (${text.length} chars)`);
    await deps.prompt(sid, text);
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

  drainDeferred(sid: string): string | null {
    const pending = this.deferredPushes.get(sid);
    if (!pending || pending.length === 0) return null;
    this.deferredPushes.delete(sid);
    return pending.join("\n\n");
  }

  async drainForChatMessage(
    sid: string,
    deps: Pick<PushDeliveryDeps, "currentIntake" | "drainInbox">,
  ): Promise<string | null> {
    const deferred = this.drainDeferred(sid);
    const inbox = deps.currentIntake(sid) === "inbox_only" ? null : await deps.drainInbox(sid);
    const chunks = [deferred, inbox].filter((chunk): chunk is string => Boolean(chunk));
    return chunks.length > 0 ? chunks.join("\n\n") : null;
  }

  private async flushDeferred(
    sid: string,
    deps: Pick<PushDeliveryDeps, "prompt" | "log">,
  ): Promise<void> {
    const combined = this.drainDeferred(sid);
    if (!combined) return;
    deps.log?.(`marshal: flushing deferred pushes for ${sid} (${combined.length} chars)`);
    await deps.prompt(sid, combined);
  }
}
