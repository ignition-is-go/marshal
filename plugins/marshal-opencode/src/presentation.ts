import type { NotifyChannelMeta, SendMessageResult } from "./entities.js";

function oneLine(value: string): string {
  return value.replace(/[\u0000-\u001f\u007f-\u009f\u2028\u2029]/g, " ").trim();
}

function sessionLabel(id?: string): string {
  if (!id) return "session unavailable";
  const characters = [...oneLine(id)];
  return `session ${characters.length > 8 ? characters.slice(0, 8).join("") + "…" : characters.join("")}`;
}

export function incomingSummary(meta: NotifyChannelMeta): string {
  return `Marshal · Message from ${meta.from_nickname ? oneLine(meta.from_nickname) : "agent"} · ${sessionLabel(meta.from_session)}`;
}

export function sentSummary(result: SendMessageResult): string {
  const recipient = result.presentation?.to;
  return `Marshal · Sent to ${recipient?.nickname ? oneLine(recipient.nickname) : "agent"} · ${sessionLabel(recipient?.sessionId ?? result.toSessionId)}`;
}

export function sendResultText(result: SendMessageResult): string {
  const livePush = result.livePush ?? (result.deliveredLive ? "delivered" : "unknown");
  const wake = result.wake ?? (result.deliveredLive ? "not_needed" : "unobserved");
  const lines = [sentSummary(result)];
  const receipt = result.presentation;
  if (receipt) {
    lines.push(`From: ${oneLine(receipt.from.nickname)} · ${receipt.from.sessionId}`, `To: ${oneLine(receipt.to.nickname)} · ${receipt.to.sessionId}`);
  } else lines.push(`To session: ${result.toSessionId}`);
  lines.push(`sent (message ${result.messageId}; persisted=true; live_push=${livePush}; wake=${wake})`);
  return lines.join("\n");
}
