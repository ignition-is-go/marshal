import { expect, test } from "bun:test";
import * as pi from "../src/presentation.ts";
import * as prime from "../../marshal-prime-agent/src/presentation.ts";
import * as opencode from "../../marshal-opencode/src/presentation.js";
import { MarshalDaemon } from "../../marshal-opencode/src/daemon.js";

const sender = {
  sessionId: "sender-session-full-id",
  nickname: "helpful-otter",
  host: "render-15",
  operator: "sender@example.invalid",
};
const recipient = {
  sessionId: "recipient-session-full-id",
  nickname: "steady-fox",
  host: "mini2",
  operator: "recipient@example.invalid",
};
const push = {
  from_session: sender.sessionId,
  from_nickname: sender.nickname,
  from_participant: sender,
  to_session: recipient.sessionId,
  body: "synthetic message",
};
const receipt = { messageId: "receipt-message", from: sender, to: recipient, sentAt: 0 };
const sent = {
  messageId: receipt.messageId,
  toSessionId: recipient.sessionId,
  sentAt: 0,
  deliveredLive: true,
  presentation: receipt,
};
const inbound = "Marshal · Message from helpful-otter · host render-15 · operator sender@example.invalid";
const outbound = "Marshal · Sent to steady-fox · host mini2 · operator recipient@example.invalid";

function incomingNotices(payload: Parameters<typeof pi.incomingFromPush>[0]): string[] {
  return [
    pi.incomingSummary(pi.incomingFromPush(payload)),
    prime.incomingSummary(prime.incomingFromPush(payload)),
    opencode.incomingSummary(payload).split("\n")[0],
  ];
}

test("each transcript uses sender provenance on receive and recipient provenance on send", () => {
  expect(incomingNotices(push)).toEqual([inbound, inbound, inbound]);
  const details = { presentation: receipt, recipientSessionId: recipient.sessionId };
  expect([
    pi.sentSummary(details),
    prime.sentSummary(details),
    opencode.sendResultText(sent).split("\n")[0],
  ]).toEqual([outbound, outbound, outbound]);
  expect([
    pi.incomingNotice(pi.incomingFromPush(push)),
    prime.incomingNotice(prime.incomingFromPush(push)),
    opencode.incomingSummary(push),
  ]).toEqual(Array(3).fill(`${inbound}\nsession ${sender.sessionId}`));
  expect(opencode.sendResultText(sent)).toContain(`session ${recipient.sessionId}`);
});

test("a mismatched participant cannot add another session's provenance", () => {
  const notices = incomingNotices({ ...push, from_participant: recipient });
  expect(notices).toEqual(Array(3).fill("Marshal · Message from helpful-otter"));
});

test("legacy and anonymous reports render without invented provenance", () => {
  const notices = incomingNotices({
    ...push, from_participant: { ...sender, host: "\u202e\u001b", operator: " anonymous " },
  });
  expect(notices).toEqual(Array(3).fill("Marshal · Message from helpful-otter"));
  expect(opencode.incomingSummary({ from_nickname: sender.nickname })).toBe(
    "Marshal · Message from helpful-otter\nsession unavailable",
  );
});

test("inbox pull uses the same sender provenance as the live push", () => {
  const incoming = {
    messageId: receipt.messageId,
    fromSessionId: sender.sessionId,
    fromParticipant: sender,
    toSessionId: recipient.sessionId,
    body: "synthetic message",
    sentAt: 0n,
    readByMe: false,
  };
  expect(pi.incomingSummary(pi.incomingFromMessages([incoming], () => "wrong-cache-label"))).toBe(inbound);
  expect(prime.incomingSummary(prime.incomingFromMessages([incoming], () => "wrong-cache-label"))).toBe(inbound);
  const daemon = new MarshalDaemon({
    address: "ws://127.0.0.1:1",
    cwd: "/tmp",
    identity: { operator: recipient.operator, host: { name: recipient.host, os: "linux", arch: "x64" } },
  });
  const line = daemon.formatMessageLine({ ...incoming, sentAt: 0 });
  expect(line).toContain("helpful-otter · host render-15 · operator sender@example.invalid");
  expect(line).toContain(`session ${sender.sessionId}`);
  expect(line).not.toContain(recipient.operator);
  expect(line).not.toContain(recipient.host);
});

test("receipt labels are bounded and cannot inject a separator", () => {
  const notices = incomingNotices({
    ...push, from_participant: { ...sender, host: "un·known", operator: "x".repeat(128) + "spoofed" },
  });
  for (const notice of notices) {
    expect(notice).not.toContain("unknown");
    expect(notice).not.toContain("un·known");
    expect(notice).not.toContain("spoofed");
    expect(notice.endsWith("x".repeat(128))).toBe(true);
  }
});
