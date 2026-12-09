// How a live push reaches the session. Kept free of pi and daemon imports so
// it can be tested with a fake inbox.

import type { NotifyChannelMeta } from "./entities.ts";
import type { MessageView } from "./generated/index.ts";
import type { InboxPull } from "./inbox-pull.ts";
import { livePushText } from "./inbound.ts";

export interface LivePushTarget {
  /** Inject `content` into the session as a steer message. */
  inject(content: string, metadata?: NotifyChannelMeta, messages?: readonly MessageView[]): Promise<void> | void;
  pullInbox(): Promise<InboxPull<MessageView> | null>;
  /** Mark one message read for this session. */
  ack(messageId: string): Promise<void>;
}

export async function deliverLivePush(meta: NotifyChannelMeta, who: string, target: LivePushTarget): Promise<void> {
  if (meta.delivery === "queue") return;
  const text = livePushText(meta, who);
  if (text) {
    // Don't drain here: that acks any other unread message without showing
    // it. Ack the pushed message alone: the daemon marks a direct push read
    // when it delivers it, but not a room @mention.
    await target.inject(text, meta);
    if (meta.message_id) await target.ack(meta.message_id).catch(() => {});
    return;
  }
  // Older daemons send no body: read it from the inbox instead.
  const pull = await target.pullInbox().catch(() => null);
  if (!pull) return;
  try {
    await target.inject(pull.text, undefined, pull.messages);
  } catch (error) {
    pull.release();
    throw error;
  }
  await pull.commit();
}
