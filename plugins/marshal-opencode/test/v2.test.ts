import { describe, expect, it } from "bun:test";
import { deliverV2PromptInbox, resolveNotifyTargetSession, type SessionID } from "../src/v2-session.js";

describe("v2 reload recovery: resolveNotifyTargetSession", () => {
  it("returns already tracked session without calling ctx.session.get", async () => {
    const sessions = new Map([["ses-1", "ses-1"]]);
    let getCalled = false;
    const ctx = {
      session: {
        get: async () => {
          getCalled = true;
          throw new Error("should not be called");
        },
      },
    };
    const daemon = { registerSession: () => {} };
    const titles = { observe: () => {} };

    const result = await resolveNotifyTargetSession(
      "ses-1",
      sessions as any,
      "/work/repo",
      ctx as any,
      daemon as any,
      titles as any,
    );

    expect(result).toBe("ses-1");
    expect(getCalled).toBe(false);
  });

  it("recovers untracked session if directory matches cwd, registering with daemon and titles", async () => {
    const sessions = new Map<string, string>();
    const registered: string[] = [];
    const observed: Array<{ id: string; title: string }> = [];

    const ctx = {
      session: {
        get: async ({ sessionID }: { sessionID: string }) => {
          if (sessionID === "ses-reload") {
            return {
              id: "ses-reload",
              title: "idle work session",
              location: { directory: "/work/repo" },
            };
          }
          throw new Error("not found");
        },
      },
    };
    const daemon = {
      registerSession: (id: string) => registered.push(id),
    };
    const titles = {
      observe: (id: string, title: string) => observed.push({ id, title }),
    };

    const result = await resolveNotifyTargetSession(
      "ses-reload",
      sessions as any,
      "/work/repo",
      ctx as any,
      daemon as any,
      titles as any,
    );

    expect(result).toBe("ses-reload");
    expect(sessions.get("ses-reload")).toBe("ses-reload");
    expect(registered).toEqual(["ses-reload"]);
    expect(observed).toEqual([{ id: "ses-reload", title: "idle work session" }]);
  });

  it("returns undefined and does not track if session belongs to another directory", async () => {
    const sessions = new Map<string, string>();
    const registered: string[] = [];
    const observed: Array<{ id: string; title: string }> = [];

    const ctx = {
      session: {
        get: async ({ sessionID }: { sessionID: string }) => {
          return {
            id: sessionID,
            title: "other dir session",
            location: { directory: "/work/other" },
          };
        },
      },
    };
    const daemon = {
      registerSession: (id: string) => registered.push(id),
    };
    const titles = {
      observe: (id: string, title: string) => observed.push({ id, title }),
    };

    const result = await resolveNotifyTargetSession(
      "ses-other",
      sessions as any,
      "/work/repo",
      ctx as any,
      daemon as any,
      titles as any,
    );

    expect(result).toBeUndefined();
    expect(sessions.has("ses-other")).toBe(false);
    expect(registered).toEqual([]);
    expect(observed).toEqual([]);
  });

  it("returns undefined if session is not found or throws error", async () => {
    const sessions = new Map<string, string>();
    const ctx = {
      session: {
        get: async () => {
          throw new Error("Session does not exist");
        },
      },
    };
    const daemon = { registerSession: () => {} };
    const titles = { observe: () => {} };

    const result = await resolveNotifyTargetSession(
      "ses-missing",
      sessions as any,
      "/work/repo",
      ctx as any,
      daemon as any,
      titles as any,
    );

    expect(result).toBeUndefined();
    expect(sessions.has("ses-missing")).toBe(false);
  });
});

describe("v2 prompt inbox delivery: deliverV2PromptInbox", () => {
  it("delivers inbox as a separate synthetic message before the user wake prompt without mutating prompt.text", async () => {
    const syntheticCalls: Array<Record<string, unknown>> = [];
    const ctx = {
      session: {
        synthetic: async (input: Record<string, unknown>) => {
          syntheticCalls.push(input);
          return {} as never;
        },
      },
    };
    const event = {
      sessionID: "ses-wake" as SessionID,
      delivery: "steer" as const,
      prompt: { text: "check status" },
    };

    await deliverV2PromptInbox(
      event,
      ctx as any,
      async () => ({
        text:
          '<marshal_inbox count="2">\n' +
          '<marshal_message from="alice" response_required="false">\nfirst\n</marshal_message>\n' +
          '<marshal_message from="bob" response_required="false">\nsecond\n</marshal_message>\n' +
          "</marshal_inbox>",
        description: "Marshal · 2 messages from alice, bob",
        entries: [
          { body: "first", sentAt: 1000, sender: "alice" },
          { body: "second", sentAt: 2000, sender: "bob" },
        ],
      }),
      () => {},
    );

    expect(event.prompt.text).toBe("check status");
    expect(syntheticCalls).toEqual([
      {
        sessionID: "ses-wake",
        text:
          '<marshal_inbox count="2">\n' +
          '<marshal_message from="alice" response_required="false">\nfirst\n</marshal_message>\n' +
          '<marshal_message from="bob" response_required="false">\nsecond\n</marshal_message>\n' +
          "</marshal_inbox>",
        description: "Marshal · 2 messages from alice, bob",
        metadata: { source: "marshal" },
        delivery: "steer",
        resume: false,
      },
    ]);
  });

  it("preserves queue delivery so a queued follow-up prompt does not steer a busy turn", async () => {
    const syntheticCalls: Array<Record<string, unknown>> = [];
    const ctx = {
      session: {
        synthetic: async (input: Record<string, unknown>) => {
          syntheticCalls.push(input);
          return {} as never;
        },
      },
    };
    const event = {
      sessionID: "ses-busy" as SessionID,
      delivery: "queue" as const,
      prompt: { text: "next task" },
    };

    await deliverV2PromptInbox(
      event,
      ctx as any,
      async () => ({
        text: '<marshal_message from="alice" response_required="false">\nfyi\n</marshal_message>',
        description: "Marshal · Message from alice",
        entries: [{ body: "fyi", sentAt: 1000, sender: "alice" }],
      }),
      () => {},
    );

    expect(event.prompt.text).toBe("next task");
    expect(syntheticCalls).toHaveLength(1);
    expect(syntheticCalls[0].delivery).toBe("queue");
    expect(syntheticCalls[0].resume).toBe(false);
  });

  it("does not call ctx.session.synthetic when the inbox is empty", async () => {
    let called = false;
    const ctx = {
      session: {
        synthetic: async () => {
          called = true;
          return {} as never;
        },
      },
    };
    const event = {
      sessionID: "ses-empty" as SessionID,
      delivery: "steer" as const,
      prompt: { text: "hello" },
    };

    await deliverV2PromptInbox(event, ctx as any, async () => null, () => {});

    expect(called).toBe(false);
    expect(event.prompt.text).toBe("hello");
  });

  it("logs synthetic delivery errors without throwing or mutating prompt.text", async () => {
    const logs: string[] = [];
    const ctx = {
      session: {
        synthetic: async () => {
          throw new Error("session unavailable");
        },
      },
    };
    const event = {
      sessionID: "ses-err" as SessionID,
      delivery: "steer" as const,
      prompt: { text: "wake up" },
    };

    await deliverV2PromptInbox(
      event,
      ctx as any,
      async () => ({
        text: '<marshal_message from="alice" response_required="false">\nhi\n</marshal_message>',
        description: "Marshal · Message from alice",
        entries: [{ body: "hi", sentAt: 1000, sender: "alice" }],
      }),
      (message) => logs.push(message),
    );

    expect(event.prompt.text).toBe("wake up");
    expect(logs).toHaveLength(1);
    expect(logs[0]).toContain("session unavailable");
  });
});
