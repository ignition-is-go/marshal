import { describe, expect, test } from "bun:test";

import { MarshalDaemon } from "../src/daemon.js";
import type { MessageView } from "../src/entities.js";
import { formatInboxEntries } from "../src/push.js";

function makeDaemon(): MarshalDaemon {
  return new MarshalDaemon({
    address: "ws://127.0.0.1:1",
    cwd: "/tmp",
    identity: {
      operator: "test",
      host: { name: "test", os: "linux", arch: "x64" },
    },
  });
}

describe("optional per-turn inbox delivery", () => {
  test("returns immediately while Marshal is disconnected", async () => {
    const daemon = makeDaemon();

    const outcome = await Promise.race([
      daemon.drainInbox("ses_disconnected"),
      new Promise<"blocked">((resolve) => setTimeout(() => resolve("blocked"), 100)),
    ]);

    expect(outcome).toBeNull();
  });

  test("presents ReadMessages results in chronological oldest-first order", () => {
    const daemon = makeDaemon();
    // ReadMessages returns newest-first (Reverse(sent_at)).
    const newestFirst: MessageView[] = [
      {
        messageId: "m3",
        fromSessionId: "ses_c",
        fromParticipant: { sessionId: "ses_c", nickname: "carol" },
        body: "third message",
        sentAt: 3000,
        readByMe: false,
      },
      {
        messageId: "m2",
        fromSessionId: "ses_b",
        fromParticipant: { sessionId: "ses_b", nickname: "bob" },
        body: "second message",
        sentAt: 2000,
        readByMe: false,
        responseRequired: true,
      },
      {
        messageId: "m1",
        fromSessionId: "ses_a",
        fromParticipant: { sessionId: "ses_a", nickname: "alice" },
        body: "first message",
        sentAt: 1000,
        readByMe: false,
      },
    ];

    const entries = daemon.toInboxEntries(newestFirst);
    expect(entries.map((entry) => entry.messageId)).toEqual(["m1", "m2", "m3"]);
    expect(entries.map((entry) => entry.sender)).toEqual(["alice", "bob", "carol"]);

    const formatted = formatInboxEntries(entries)!;
    expect(formatted.text).toStartWith('<marshal_inbox count="3">\n');
    expect(formatted.text).toContain('id="m2" from="bob" from_session="ses_b"');
    expect(formatted.text).toContain('response_required="true"');
    expect(formatted.text.indexOf("first message")).toBeLessThan(formatted.text.indexOf("second message"));
    expect(formatted.text.indexOf("second message")).toBeLessThan(formatted.text.indexOf("third message"));
    expect(formatted.description).toBe("Marshal · 3 messages from alice, bob, carol");
  });
});
