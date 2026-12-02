import { Text } from "@earendil-works/pi-tui";
import type { AgentToolResult, MessageRenderer } from "@earendil-works/pi-coding-agent";
import type { MessageReceipt, MessageView } from "./generated/index.ts";
import type { NotifyChannelMeta } from "./entities.ts";

interface Peer {
  sessionId?: string;
  nickname?: string;
}

export interface IncomingMessage {
  messageId?: string;
  from: Peer;
  to?: Peer;
  sentAt?: number;
  body: string;
  preview: boolean;
}

export interface IncomingDetails {
  messages: readonly IncomingMessage[];
}

export interface SendDetails {
  accepted: boolean;
  presentation?: MessageReceipt | null;
  recipientSessionId?: string;
  body: string;
  livePush: string;
  wake: string;
}

function oneLine(value: string): string {
  return value.replace(/[\u0000-\u001f\u007f-\u009f\u2028\u2029]/g, " ").trim();
}

function shortSession(sessionId: string): string {
  const characters = [...oneLine(sessionId)];
  return characters.length > 8 ? characters.slice(0, 8).join("") + "…" : characters.join("");
}

function peerLabel(peer: Peer): string {
  return peer.nickname ? oneLine(peer.nickname) : "agent";
}

function sessionLabel(peer: Peer): string {
  return peer.sessionId ? `session ${shortSession(peer.sessionId)}` : "session unavailable";
}

export function incomingSummary(details: IncomingDetails): string {
  const groups = new Map<string, { peer: Peer; count: number }>();
  details.messages.forEach((message, index) => {
    const key = message.from.sessionId ?? `unknown-${index}`;
    const group = groups.get(key);
    if (group) group.count++;
    else groups.set(key, { peer: message.from, count: 1 });
  });
  return [...groups.values()].map(({ peer, count }) =>
    `Marshal · ${count === 1 ? "Message" : `${count} messages`} from ${peerLabel(peer)} · ${sessionLabel(peer)}`,
  ).join("\n") || "Marshal · Message received · session unavailable";
}

export function incomingFromPush(meta: NotifyChannelMeta): IncomingDetails {
  return { messages: [{
    messageId: meta.message_id,
    from: { sessionId: meta.from_session, nickname: meta.from_nickname },
    to: meta.to_session ? { sessionId: meta.to_session } : undefined,
    sentAt: meta.sent_at,
    body: meta.body ?? "",
    preview: meta.body_truncated ?? false,
  }] };
}

export function incomingFromMessages(messages: readonly MessageView[], nickname: (id: string) => string): IncomingDetails {
  const peer = (sessionId: string): Peer => {
    const name = nickname(sessionId);
    return { sessionId, nickname: name === sessionId ? undefined : name };
  };
  return { messages: messages.map((message) => ({
    messageId: message.messageId,
    from: peer(message.fromSessionId),
    to: message.toSessionId ? peer(message.toSessionId) : undefined,
    sentAt: Number(message.sentAt),
    body: message.body,
    preview: false,
  })) };
}

function timestamp(value: number | bigint | undefined): string | undefined {
  if (value === undefined) return undefined;
  const date = new Date(Number(value));
  return Number.isFinite(date.getTime()) ? date.toISOString() : undefined;
}

function expandedMessage(message: IncomingMessage): string {
  const lines = [
    `From: ${peerLabel(message.from)}`,
    `Session: ${message.from.sessionId ?? "unavailable"}`,
  ];
  if (message.to) lines.push(`To: ${peerLabel(message.to)}`, `Session: ${message.to.sessionId ?? "unavailable"}`);
  const time = timestamp(message.sentAt);
  if (time) lines.push(`Time: ${time}`);
  if (message.messageId) lines.push(`Message: ${message.messageId}`);
  if (message.preview) lines.push("Preview · read the full message with marshal_messages");
  return [...lines, "", message.body].join("\n");
}

export const incomingRenderer: MessageRenderer<IncomingDetails> = (message, options) => {
  const details = message.details;
  if (!Array.isArray(details?.messages) || !details.messages.length) {
    const summary = "Marshal · Message received · session unavailable";
    const original = typeof message.content === "string" ? message.content : message.content.filter((part) => part.type === "text").map((part) => part.text).join("\n");
    return new Text(options.expanded && original ? `${summary}\n\n${original}` : summary, 0, 0);
  }
  const text = incomingSummary(details);
  return new Text(options.expanded ? `${text}\n\n${details.messages.map(expandedMessage).join("\n\n")}` : text, 0, 0);
};

export function pendingSendSummary(address?: string): string {
  return address ? `Marshal · Sending to ${oneLine(address)}` : "Marshal · Sending message";
}

export function sentSummary(details: Pick<SendDetails, "presentation" | "recipientSessionId">): string {
  const recipient: Peer = details.presentation?.to ?? { sessionId: details.recipientSessionId };
  return `Marshal · Sent to ${peerLabel(recipient)} · ${sessionLabel(recipient)}`;
}

export function sendResultComponent(
  result: AgentToolResult<unknown>,
  options: { expanded: boolean; isPartial: boolean },
  context: { isError: boolean; args: { to?: string } },
): Text {
  const details = result.details as Partial<SendDetails> | undefined;
  if (options.isPartial) return new Text("", 0, 0);
  if (context.isError || !details?.accepted) {
    const text = result.content.filter((part) => part.type === "text").map((part) => part.text).join("\n");
    return new Text(options.expanded && text ? `Marshal · Message not sent\n${text}` : "Marshal · Message not sent", 0, 0);
  }
  const summary = sentSummary(details);
  if (!options.expanded) return new Text(summary, 0, 0);
  const receipt = details.presentation;
  const lines = [summary];
  if (receipt) lines.push(
    `From: ${oneLine(receipt.from.nickname)} · ${receipt.from.sessionId}`,
    `To: ${oneLine(receipt.to.nickname)} · ${receipt.to.sessionId}`,
    `Message: ${receipt.messageId}`,
  );
  const time = timestamp(receipt?.sentAt);
  if (time) lines.push(`Time: ${time}`);
  if (!receipt && details.recipientSessionId) lines.push(`To session: ${details.recipientSessionId}`);
  lines.push(`Live push: ${details.livePush ?? "unknown"}`, `Wake: ${details.wake ?? "unobserved"}`, "", details.body ?? "");
  return new Text(lines.join("\n"), 0, 0);
}
