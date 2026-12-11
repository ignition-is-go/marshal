import { describe, expect, test } from "bun:test";

import { MarshalDaemon } from "../src/daemon.ts";
import {
  broadcastMessage,
  defaultIntake,
  parseSessionIntake,
  sendMessage,
  setSessionIntake,
} from "../src/entities.ts";

// Regression: while the marshal daemon is unreachable, daemon operations must
// FAIL OPEN (resolve/return) rather than hang. A disconnected @myko/core client
// keeps `sendCommand` pending while it reconnects, so anything that awaits it
// without a connection guard blocks forever — the reported symptom is that
// calling a marshal_* tool with no daemon running spins indefinitely.
//
// Mirrors the opencode sibling plugin's test/daemon.test.ts. Run with `bun test`.
describe("marshal-pi daemon fails open while disconnected", () => {
  const makeDaemon = () =>
    new MarshalDaemon({
      address: "ws://127.0.0.1:1",
      cwd: "/tmp",
      identity: {
        operator: "test",
        host: { name: "test", os: "linux", arch: "x64" },
      },
    });

  test("reports not connected before start()", () => {
    expect(makeDaemon().isConnected()).toBe(false);
  });

  test("drainInbox returns immediately while disconnected", async () => {
    const daemon = makeDaemon();

    const outcome = await Promise.race([
      daemon.drainInbox("ses_disconnected"),
      new Promise<"blocked">((resolve) => setTimeout(() => resolve("blocked"), 100)),
    ]);

    expect(outcome).toBeNull();
  });

  test("wire builders encode SetSessionIntake and delivery queue", () => {
    expect(setSessionIntake("ses_1", "inbox_only")).toEqual({
      commandId: "SetSessionIntake",
      command: { id: "ses_1", intake: "inbox_only" },
    });
    expect(sendMessage("ses_1", "ses_2", "fyi", false, "queue")).toEqual({
      commandId: "SendMessage",
      command: { toSessionId: "ses_2", body: "fyi", responseRequired: false, delivery: "queue", asSession: "ses_1" },
    });
    expect(broadcastMessage("ses_1", "everyone", "@peer fyi", false, "queue")).toEqual({
      commandId: "BroadcastMessage",
      command: { toRoomId: "everyone", body: "@peer fyi", responseRequired: false, delivery: "queue", asSession: "ses_1" },
    });
    expect(parseSessionIntake("inbox-only")).toBe("inbox_only");
    expect(parseSessionIntake("auto")).toBe("auto");
    expect(defaultIntake("launch-worker")).toBe("auto");
    expect(defaultIntake(undefined)).toBe("auto");
  });

  test("initial intake honors MARSHAL_INTAKE and inbox_only skips pullInbox", async () => {
    const previous = process.env.MARSHAL_INTAKE;
    process.env.MARSHAL_INTAKE = "inbox_only";
    try {
      const daemon = makeDaemon();
      expect(daemon.currentIntake("ses_1")).toBe("inbox_only");
      expect(await daemon.pullInbox("ses_1")).toBeNull();
    } finally {
      if (previous === undefined) delete process.env.MARSHAL_INTAKE;
      else process.env.MARSHAL_INTAKE = previous;
    }
  });
});
