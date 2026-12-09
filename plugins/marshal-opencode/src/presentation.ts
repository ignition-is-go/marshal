import type { MessageParticipant, NotifyChannelMeta, SendMessageResult } from "./entities.js";

function oneLine(value: unknown): string {
  return typeof value === "string"
    ? value.replace(/[\p{Cc}\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069]/gu, "")
    : "";
}

function displayLabel(value: unknown, unknown?: string): string {
  const label = [...oneLine(value).replaceAll("·", "")].slice(0, 128).join("").trim();
  return label.toLowerCase() === unknown ? "" : label;
}

function peerLabel(peer: Partial<MessageParticipant>): string {
  const host = displayLabel(peer.host, "unknown");
  const operator = displayLabel(peer.operator, "anonymous");
  return [
    displayLabel(peer.nickname) || "agent",
    host && `host ${host}`,
    operator && `operator ${operator}`,
  ].filter(Boolean).join(" · ");
}

function sessionLabel(id?: string): string {
  return `session ${oneLine(id) || "unavailable"}`;
}

export function sessionDescription(peer: Partial<MessageParticipant>): string {
  return `${peerLabel(peer)} · ${sessionLabel(peer.sessionId)}`;
}

export function incomingSummary(meta: NotifyChannelMeta): string {
  const participant = meta.from_participant;
  const sender = participant && participant.sessionId === meta.from_session
    ? participant
    : { sessionId: meta.from_session, nickname: meta.from_nickname };
  return `Marshal · Message from ${peerLabel(sender)}\n${sessionLabel(sender.sessionId)}`;
}

export function sendResultText(result: SendMessageResult): string {
  const livePush = result.livePush ?? (result.deliveredLive ? "delivered" : "unknown");
  const wake =
    result.wake ??
    (livePush === "delivered" || livePush === "deferred" ? "not_needed" : "unobserved");
  const receipt = result.presentation?.to.sessionId === result.toSessionId ? result.presentation : undefined;
  const recipient = receipt?.to ?? {};
  const lines = [
    `Marshal · Sent to ${peerLabel(recipient)}`,
    sessionLabel(result.toSessionId),
  ];
  if (receipt) lines.push(`From: ${sessionDescription(receipt.from)}`);
  const detail = livePush === "deferred" ? "queued in inbox; " : "";
  lines.push(`sent (${detail}message ${oneLine(result.messageId)}; persisted=true; live_push=${livePush}; wake=${wake})`);
  return lines.join("\n");
}
