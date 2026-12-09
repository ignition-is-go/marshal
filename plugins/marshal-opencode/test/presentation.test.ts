import { describe, expect, test } from "bun:test";
import { incomingSummary, rosterRow, sendResultText } from "../src/presentation.js";
import type { SendMessageResult, SessionItem } from "../src/entities.js";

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
});

describe("roster rows", () => {
  const session = (fields: Partial<SessionItem>) => ({
    id: "pi-0123456789ab", cwd: "/home/op/src/shop", host: { name: "box" }, gitBranch: "main", operator: "op", ...fields,
  }) as SessionItem;

  test("lead with the nickname peers address and name a project the directory does not", () => {
    const row = rosterRow(session({ cwd: "/home/op/src/shop/api", project: "shop", currentTask: "idle" }), "quiet-heron");
    expect(row).toBe("- quiet-heron on box:api @main project=shop (op) [pi-0123456789ab] — idle");
  });

  test("open with the session id until the daemon assigns a nickname, and leave out a project equal to the directory", () => {
    expect(rosterRow(session({ project: "shop" }), "pi-0123456789ab")).toBe("- pi-0123456789ab on box:shop @main (op) [pi-0123456789ab]");
  });

  test("never let a peer's own host name pass for a nickname", () => {
    const row = rosterRow(session({ id: "pi-peer", host: { name: "quiet-heron on box" } } as Partial<SessionItem>), "pi-peer");
    expect(row.startsWith("- pi-peer on quiet-heron on box:")).toBe(true);
  });

  test("keep one session on one line whatever its peer-set task holds", () => {
    const row = rosterRow(session({ currentTask: "Continue the goal:\n\nThe objective\u202e" }), "quiet-heron");
    expect(row).not.toMatch(/[\n\u202e]/);
    expect(row).toContain("Continue the goal:The objective");
  });

  test("drop invisible format characters a peer could hide text in", () => {
    const hidden = "\u200b\u2060\ufeff\u00ad" + String.fromCodePoint(0xe0041, 0xe0042);
    const row = rosterRow(session({ project: `sh${hidden}op`, currentTask: `idle${hidden}` }), "quiet-heron");
    expect(row).toBe("- quiet-heron on box:shop @main (op) [pi-0123456789ab] — idle");
  });

  test("cap each peer field so one session cannot flood the roster", () => {
    const row = rosterRow(session({ project: "p".repeat(5000), currentTask: "t".repeat(100_000) }), "quiet-heron");
    expect(row.startsWith("- quiet-heron on box:shop @main project=")).toBe(true);
    expect(row).toContain(` project=${"p".repeat(200)} (op)`);
    expect(row.endsWith(` — ${"t".repeat(200)}`)).toBe(true);
  });
});
