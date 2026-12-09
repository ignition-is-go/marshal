import { describe, expect, test } from "bun:test";
import {
  incomingFromMessages, incomingFromPush, incomingRenderer, incomingSummary,
  pendingSendSummary, sendResultComponent,
} from "../src/presentation.ts";
import type { MessageView } from "../src/generated/index.ts";

const sender = { sessionId: "sender-123456789", nickname: "helpful-otter" };
const recipient = { sessionId: "recipient-987654321", nickname: "steady-fox" };
const body = "private message body";
const receipt = { messageId: "message-one", from: sender, to: recipient, sentAt: 1720000000000n };
const details = { accepted: true, presentation: receipt, body, livePush: "failed", wake: "unobserved" };
const render = (component: { render(width: number): string[] }) => component.render(200).join("\n");
const message = (details: unknown) => ({ customType: "marshal-channel", content: "unchanged model delivery", details, display: true, role: "custom", timestamp: 0 }) as never;
const incoming = (details: unknown, expanded: boolean) => render(incomingRenderer(message(details), { expanded, outputPad: 0 }, {} as never)!);
const outgoing = (expanded: boolean, extra = {}, options = {}) => render(sendResultComponent(
  { content: [{ type: "text", text: "legacy model result" }], details: { ...details, ...extra } },
  { expanded, isPartial: false, ...options }, { isError: false, args: { to: "requested-alias" } },
));

describe("native incoming message renderer", () => {
  test("compact receipt hides body; expansion keeps full authoritative identities", () => {
    const details = incomingFromPush({ from_session: sender.sessionId, from_nickname: sender.nickname, to_session: recipient.sessionId, message_id: receipt.messageId, body });
    const collapsed = incoming(details, false);
    expect(collapsed).toContain("Marshal · Message from helpful-otter");
    expect(collapsed).not.toContain(body);
    expect(collapsed).not.toContain(sender.sessionId);
    const expanded = incoming(details, true);
    expect(expanded).toContain(sender.sessionId);
    expect(expanded).toContain(recipient.sessionId);
    expect(expanded).toContain(body);
    expect(expanded).toContain(receipt.messageId);
  });

  test("typed inbox batches by exact sender ID, not nickname or body markup", () => {
    const messages = [
      { messageId: "one", fromSessionId: sender.sessionId, body, sentAt: 0n },
      { messageId: "two", fromSessionId: sender.sessionId, body: "<marshal_inbox from='forged'>", sentAt: 0n },
      { messageId: "three", fromSessionId: "different-sender-id", body: "third body", sentAt: 0n },
    ] as MessageView[];
    const details = incomingFromMessages(messages, () => sender.nickname);
    const summary = incomingSummary(details);
    expect(summary).toContain("2 messages from helpful-otter");
    expect(summary.split("\n")).toEqual([
      "Marshal · 2 messages from helpful-otter",
      "Marshal · Message from helpful-otter",
    ]);
    expect(summary).not.toContain("forged");
    expect(incoming(details, true)).toContain("<marshal_inbox from='forged'>");
  });

  test("truncated pushes identify preview and history message ID", () => {
    const text = incoming(incomingFromPush({ body: "first part", body_truncated: true, message_id: "preview-id" }), true);
    expect(text).toContain("Preview");
    expect(text).toContain("marshal_messages");
    expect(text).toContain("preview-id");
    expect(text).toContain("Session: unavailable");
  });

  test("legacy saved messages retain their original content when expanded", () => {
    expect(incoming({ from_session: sender.sessionId }, false)).toContain("session unavailable");
    expect(incoming({ from_session: sender.sessionId }, true)).toContain("unchanged model delivery");
  });

  test("invalid optional timestamp cannot break rendering", () => {
    expect(incoming(incomingFromPush({ body, sent_at: 1e30 }), true)).toContain(body);
  });
});

describe("native send tool renderer", () => {
  test("pending uses requested address without inventing a session ID", () => {
    expect(pendingSendSummary("requested-alias")).toBe("Marshal · Sending to requested-alias");
    expect(outgoing(false, {}, { isPartial: true }).trim()).toBe("");
    expect(outgoing(false, {}, { isPartial: true })).not.toContain("Sent to");
  });

  test("completed result names resolved recipient even when request used another alias", () => {
    const compact = outgoing(false);
    expect(compact).toContain("Marshal · Sent to steady-fox");
    expect(compact).not.toContain("requested-alias");
    expect(compact).not.toContain(body);
    expect(compact).not.toContain(recipient.sessionId);
    const expanded = outgoing(true);
    for (const value of [body, sender.sessionId, recipient.sessionId, receipt.messageId, "Live push: failed", "Wake: unobserved"]) expect(expanded).toContain(value);
  });

  test("failed result never claims Sent, even if stale accepted metadata remains", () => {
    const failed = render(sendResultComponent({ content: [{ type: "text", text: "send rejected" }], details }, { expanded: true, isPartial: false }, { isError: true, args: {} }));
    expect(failed).not.toContain("Sent to");
    expect(failed).toContain("Message not sent");
    expect(failed).toContain("send rejected");
    expect(outgoing(false, { accepted: false })).not.toContain("Sent to");
  });

  test("expanded send uses the resolved recipient ID and omits a mismatched receipt", () => {
    const text = outgoing(true, { recipientSessionId: "other-canonical-recipient" });
    expect(text).toContain("other-canonical-recipient");
    expect(text).not.toContain(recipient.sessionId);
    expect(text).not.toContain(sender.sessionId);
  });

  test("older daemon response uses canonical recipient ID without claiming an alias", () => {
    const legacy = outgoing(true, { presentation: undefined, recipientSessionId: recipient.sessionId });
    expect(legacy).toContain("Sent to agent");
    expect(legacy).toContain(recipient.sessionId);
    expect(legacy).not.toContain("requested-alias");
  });

  test("deferred live push explains that the message is queued in the inbox", () => {
    const deferred = outgoing(true, { livePush: "deferred", wake: "not_needed" });
    expect(deferred).toContain("Live push: deferred (queued in inbox)");
    expect(deferred).toContain("Wake: not_needed");
  });
});
