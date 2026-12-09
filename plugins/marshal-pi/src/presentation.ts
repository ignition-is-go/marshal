import { Text } from "@earendil-works/pi-tui";
import type { AgentToolResult, MessageRenderer } from "@earendil-works/pi-coding-agent";
import type { MessageParticipant, MessageReceipt, MessageView } from "./generated/index.ts";
import type { NotifyChannelMeta, SessionItem } from "./entities.ts";

type Peer = Partial<MessageParticipant>;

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

function oneLine(value: unknown): string {
  return typeof value === "string"
    ? value.replace(/[\p{Cc}\p{Cf}\u2028\u2029]/gu, "")
    : "";
}

function displayLabel(value: unknown, unknown?: string): string {
  const label = [...oneLine(value).replaceAll("·", "")].slice(0, 128).join("").trim();
  return label.toLowerCase() === unknown ? "" : label;
}

function peerLabel(peer: Peer): string {
  const host = displayLabel(peer.host, "unknown");
  const operator = displayLabel(peer.operator, "anonymous");
  return [
    displayLabel(peer.nickname) || "agent",
    host && `host ${host}`,
    operator && `operator ${operator}`,
  ].filter(Boolean).join(" · ");
}

function sessionLabel(peer: Peer): string {
  return oneLine(peer.sessionId) || "unavailable";
}

function formatIncoming(details: IncomingDetails, showSessionId: boolean): string {
  const groups = new Map<string | symbol, { peer: Peer; count: number }>();
  details.messages.forEach((message) => {
    const key = message.from.sessionId ?? Symbol();
    const group = groups.get(key);
    if (group) group.count++;
    else groups.set(key, { peer: message.from, count: 1 });
  });
  return [...groups.values()].map(({ peer, count }) => {
    const summary = `Marshal · ${count === 1 ? "Message" : `${count} messages`} from ${peerLabel(peer)}`;
    return showSessionId ? `${summary}\nsession ${sessionLabel(peer)}` : summary;
  }).join("\n") || "Marshal · Message received · session unavailable";
}

export function incomingSummary(details: IncomingDetails): string {
  return formatIncoming(details, false);
}

export function incomingNotice(details: IncomingDetails): string {
  return formatIncoming(details, true);
}

export function incomingFromPush(meta: NotifyChannelMeta): IncomingDetails {
  const participant = meta.from_participant;
  const from = participant && participant.sessionId === meta.from_session
    ? participant
    : { sessionId: meta.from_session, nickname: meta.from_nickname };
  return { messages: [{
    messageId: meta.message_id,
    from,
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
    from: message.fromParticipant?.sessionId === message.fromSessionId
      ? message.fromParticipant
      : peer(message.fromSessionId),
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
    `Session: ${sessionLabel(message.from)}`,
  ];
  if (message.to) lines.push(`To: ${peerLabel(message.to)}`, `Session: ${sessionLabel(message.to)}`);
  const time = timestamp(message.sentAt);
  if (time) lines.push(`Time: ${time}`);
  if (message.messageId) lines.push(`Message: ${oneLine(message.messageId)}`);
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

/** One `marshal_roster` line. `nickname` is the daemon's nickname lookup, which answers with the
 *  session id until the daemon assigns one. The line always opens with it: every later field is set
 *  by the peer (a host named "x on box" must not pass for a nickname). Each field goes through
 *  `oneLine` and is capped, so one session is one bounded line with no control, bidi or other
 *  invisible format characters. */
export function rosterRow(s: SessionItem, nickname: string): string {
  const peer = (value: unknown) => [...oneLine(value)].slice(0, 200).join("");
  const dir = peer(s.cwd.split(/[/\\]/).filter(Boolean).pop() ?? "?");
  const branch = s.gitBranch ? ` @${peer(s.gitBranch)}` : "";
  const project = s.project && peer(s.project) !== dir ? ` project=${peer(s.project)}` : "";
  const op = s.operator ? ` (${peer(s.operator)})` : "";
  const agent = s.agentId ? ` agent_id=${JSON.stringify(peer(s.agentId))}` : "";
  const task = s.currentTask ? ` — ${peer(s.currentTask)}` : "";
  return `- ${peer(nickname || s.id)} on ${peer(s.host?.name ?? "?")}:${dir}${branch}${project}${op} [${peer(s.id)}]${agent}${task}`;
}

export function pendingSendSummary(address?: string): string {
  return address ? `Marshal · Sending to ${oneLine(address).trim()}` : "Marshal · Sending message";
}

type SendIdentity = Pick<SendDetails, "presentation" | "recipientSessionId">;

function receiptFor(details: SendIdentity): MessageReceipt | undefined {
  const receipt = details.presentation;
  return receipt && (details.recipientSessionId === undefined || receipt.to.sessionId === details.recipientSessionId)
    ? receipt
    : undefined;
}

export function sentSummary(details: SendIdentity): string {
  const recipient: Peer = receiptFor(details)?.to ?? { sessionId: details.recipientSessionId };
  return `Marshal · Sent to ${peerLabel(recipient)}`;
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
  const receipt = receiptFor(details);
  const lines = [summary];
  if (receipt) lines.push(
    `From: ${peerLabel(receipt.from)} · session ${sessionLabel(receipt.from)}`,
    `To: ${peerLabel(receipt.to)} · session ${sessionLabel(receipt.to)}`,
    `Message: ${oneLine(receipt.messageId)}`,
  );
  const time = timestamp(receipt?.sentAt);
  if (time) lines.push(`Time: ${time}`);
  if (!receipt && details.recipientSessionId) lines.push(`To session: ${oneLine(details.recipientSessionId)}`);
  lines.push(`Live push: ${details.livePush ?? "unknown"}`, `Wake: ${details.wake ?? "unobserved"}`, "", details.body ?? "");
  return new Text(lines.join("\n"), 0, 0);
}
