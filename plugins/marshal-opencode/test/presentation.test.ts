import { describe, expect, test } from "bun:test";
import { incomingSummary, sendResultText } from "../src/presentation.js";
import type { SendMessageResult } from "../src/entities.js";

describe("supported OpenCode receipt surfaces", () => {
  test("incoming toast uses metadata and hides the body", () => {
    const text = incomingSummary({ from_session: "sender-123456789", from_nickname: "helpful-otter", body: "private body" });
    expect(text).toBe("Marshal · Message from helpful-otter\nsession sender-123456789");
    expect(text).not.toContain("private body");
    expect(incomingSummary({ from_nickname: "nickname-without-id" })).toContain("session unavailable");
  });

  test("accepted result uses canonical resolved recipient and retains separate delivery states", () => {
    const result: SendMessageResult = {
      messageId: "message-one", toSessionId: "recipient-987654321", sentAt: 0, deliveredLive: false,
      livePush: "failed", wake: "unobserved",
      presentation: {
        messageId: "message-one", sentAt: 0,
        from: { sessionId: "sender-123456789", nickname: "helpful-otter" },
        to: { sessionId: "recipient-987654321", nickname: "steady-fox" },
      },
    };
    const text = sendResultText(result);
    expect(text).toStartWith("Marshal · Sent to steady-fox\nsession recipient-987654321");
    expect(text).toContain("sender-123456789");
    expect(text).toContain("recipient-987654321");
    expect(text).toContain("persisted=true; live_push=failed; wake=unobserved");
    const legacy = sendResultText({ ...result, presentation: undefined });
    expect(legacy).toContain("Sent to agent\nsession recipient-987654321");
    expect(legacy).not.toContain("steady-fox");
  });

  test("deferred live push explains that the message is queued in the inbox", () => {
    const deferred: SendMessageResult = {
      messageId: "message-two",
      toSessionId: "recipient-987654321",
      sentAt: 0,
      deliveredLive: false,
      livePush: "deferred",
      wake: "not_needed",
    };
    const text = sendResultText(deferred);
    expect(text).toContain("queued in inbox");
    expect(text).toContain("live_push=deferred; wake=not_needed");
  });
});
