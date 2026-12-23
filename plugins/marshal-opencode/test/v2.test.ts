import { describe, expect, it } from "bun:test";
import { resolveNotifyTargetSession } from "../src/v2-session.js";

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
