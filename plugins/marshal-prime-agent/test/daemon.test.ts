import assert from "node:assert/strict";
import { describe, test } from "node:test";

import { MarshalDaemon } from "../src/daemon.ts";
import {
  broadcastMessage,
  defaultIntake,
  parseSessionIntake,
  sendMessage,
  setSessionIntake,
} from "../src/entities.ts";

describe("inbox pull", () => {
  test("returns at once while Marshal is disconnected", async () => {
    const daemon = new MarshalDaemon({
      address: "ws://127.0.0.1:1",
      cwd: "/tmp",
      identity: { operator: "test", host: { name: "test", os: "linux", arch: "x64" } },
    });

    const outcome = await Promise.race([
      daemon.pullInbox("ses_disconnected"),
      new Promise<"blocked">((resolve) => setTimeout(() => resolve("blocked"), 100)),
    ]);

    assert.equal(outcome, null);
  });

  test("wire builders encode SetSessionIntake and delivery queue", () => {
    assert.deepEqual(setSessionIntake("ses_1", "dnd"), {
      commandId: "SetSessionIntake",
      command: { id: "ses_1", intake: "dnd" },
    });
    assert.deepEqual(sendMessage("ses_1", "ses_2", "fyi", false, "queue"), {
      commandId: "SendMessage",
      command: { toSessionId: "ses_2", body: "fyi", responseRequired: false, delivery: "queue", asSession: "ses_1" },
    });
    assert.deepEqual(broadcastMessage("ses_1", "everyone", "@peer fyi", false, "queue"), {
      commandId: "BroadcastMessage",
      command: { toRoomId: "everyone", body: "@peer fyi", responseRequired: false, delivery: "queue", asSession: "ses_1" },
    });
    assert.equal(parseSessionIntake("inbox-only"), "inbox_only");
    assert.equal(parseSessionIntake("auto"), "auto");
    assert.equal(defaultIntake("launch-123"), "auto");
    assert.equal(defaultIntake(undefined), "auto");
  });

  test("initial intake honors MARSHAL_INTAKE and inbox_only skips pullInbox", async () => {
    const previous = process.env.MARSHAL_INTAKE;
    process.env.MARSHAL_INTAKE = "inbox_only";
    try {
      const daemon = new MarshalDaemon({
        address: "ws://127.0.0.1:1",
        cwd: "/tmp",
        identity: { operator: "test", host: { name: "test", os: "linux", arch: "x64" } },
      });
      assert.equal(daemon.currentIntake("ses_1"), "inbox_only");
      assert.equal(await daemon.pullInbox("ses_1"), null);
    } finally {
      if (previous === undefined) delete process.env.MARSHAL_INTAKE;
      else process.env.MARSHAL_INTAKE = previous;
    }
  });
});
