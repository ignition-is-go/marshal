import { describe, expect, test } from "bun:test";

import type { NotifyChannelMeta, SessionIntake } from "../src/entities.js";
import { PushDeliveryController, pushText } from "../src/push.js";

describe("live push text", () => {
  test("a whole body is shown as is", () => {
    expect(pushText("alice", { body: "hi", body_truncated: false, message_id: "m1" })).toBe(
      "new message from alice [response_required=false]: hi",
    );
  });

  test("a body that requires a response says so", () => {
    expect(pushText("alice", { body: "hi", response_required: true })).toBe(
      "new message from alice [response_required=true]: hi",
    );
  });

  test("a truncated body says so and names the message", () => {
    expect(pushText("alice", { body: "the first part", body_truncated: true, message_id: "m1" })).toBe(
      "new message from alice [response_required=false]: the first part\n" +
        "[preview truncated; read the full message with marshal_messages (message m1)]",
    );
  });

  test("a truncated body without an id still says so", () => {
    expect(pushText("alice", { body: "the first part", body_truncated: true })).toEndWith(
      "[preview truncated; read the full message with marshal_messages]",
    );
  });
});

describe("mid-turn busy deferral and intake filtering", () => {
  function harness(intake: SessionIntake = "scoped") {
    const controller = new PushDeliveryController();
    const toasts: NotifyChannelMeta[] = [];
    const prompts: Array<{ sid: string; text: string }> = [];
    let drained = 0;
    const deps = {
      showToast: (meta: NotifyChannelMeta) => {
        toasts.push(meta);
      },
      currentIntake: () => intake,
      drainInbox: async () => {
        drained++;
        return "inbox-msg";
      },
      prompt: async (sid: string, text: string) => {
        prompts.push({ sid, text });
      },
    };
    return { controller, toasts, prompts, deps, drainedCount: () => drained };
  }

  test("buffers pushes while session is busy and flushes in one prompt on session.idle", async () => {
    const h = harness();
    await h.controller.handleSessionEvent("session.status", "ses_1", "busy", h.deps);
    await h.controller.handleNotify({ to_session: "ses_1", from_nickname: "alice", body: "first" }, h.deps);
    await h.controller.handleNotify({ to_session: "ses_1", from_nickname: "bob", body: "second" }, h.deps);

    expect(h.toasts).toHaveLength(2);
    expect(h.prompts).toHaveLength(0);

    await h.controller.handleSessionEvent("session.idle", "ses_1", undefined, h.deps);
    expect(h.prompts).toHaveLength(1);
    expect(h.prompts[0].sid).toBe("ses_1");
    expect(h.prompts[0].text).toContain("new message from alice [response_required=false]: first");
    expect(h.prompts[0].text).toContain("new message from bob [response_required=false]: second");

    await h.controller.handleSessionEvent("session.status", "ses_1", "idle", h.deps);
    expect(h.prompts).toHaveLength(1);
  });

  test("flushes deferred pushes on session.status idle", async () => {
    const h = harness();
    await h.controller.handleSessionEvent("session.status", "ses_1", "busy", h.deps);
    await h.controller.handleNotify({ to_session: "ses_1", from_nickname: "alice", body: "queued-while-busy" }, h.deps);
    expect(h.prompts).toHaveLength(0);

    await h.controller.handleSessionEvent("session.status", "ses_1", "idle", h.deps);
    expect(h.prompts).toHaveLength(1);
    expect(h.prompts[0].text).toContain("queued-while-busy");
  });

  test("chat.message drains deferred pushes alongside inbox if user submits before idle", async () => {
    const h = harness();
    await h.controller.handleSessionEvent("session.status", "ses_1", "busy", h.deps);
    await h.controller.handleNotify({ to_session: "ses_1", from_nickname: "alice", body: "buffered" }, h.deps);
    expect(h.prompts).toHaveLength(0);

    const combined = await h.controller.drainForChatMessage("ses_1", h.deps);
    expect(combined).toContain("buffered");
    expect(combined).toContain("inbox-msg");

    await h.controller.handleSessionEvent("session.idle", "ses_1", undefined, h.deps);
    expect(h.prompts).toHaveLength(0);
  });

  test("session.deleted clears busy state and drops deferred pushes", async () => {
    const h = harness();
    await h.controller.handleSessionEvent("session.status", "ses_1", "busy", h.deps);
    await h.controller.handleNotify({ to_session: "ses_1", from_nickname: "alice", body: "drop me" }, h.deps);
    await h.controller.handleSessionEvent("session.deleted", "ses_1", undefined, h.deps);
    expect(h.controller.busySessions.has("ses_1")).toBe(false);
    expect(h.controller.deferredPushes.has("ses_1")).toBe(false);
  });

  test("delivery: queue shows toast and skips session.prompt", async () => {
    const h = harness();
    await h.controller.handleNotify(
      { to_session: "ses_1", from_nickname: "alice", body: "fyi", delivery: "queue" },
      h.deps,
    );
    expect(h.toasts).toHaveLength(1);
    expect(h.prompts).toHaveLength(0);
    expect(h.controller.deferredPushes.has("ses_1")).toBe(false);
  });

  test("inbox_only skips session.prompt on notify and skips auto-drain in chat.message", async () => {
    const h = harness("inbox_only");
    await h.controller.handleNotify({ to_session: "ses_1", from_nickname: "alice", body: "stay in inbox" }, h.deps);
    expect(h.toasts).toHaveLength(1);
    expect(h.prompts).toHaveLength(0);

    const chatInbox = await h.controller.drainForChatMessage("ses_1", h.deps);
    expect(chatInbox).toBeNull();
    expect(h.drainedCount()).toBe(0);
  });
});
