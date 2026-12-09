import { describe, expect, test } from "bun:test";

import { InboxPuller } from "../src/inbox-pull.ts";
import type { NotifyChannelMeta } from "../src/entities.ts";
import { deliverLivePush, type LivePushTarget } from "../src/live-push.ts";

function fakeSession(unread: string[]) {
  const injected: string[] = [];
  const acked: string[] = [];
  const puller = new InboxPuller({
    read: async () => unread.map((body, index) => ({ messageId: `m${index}`, body, fromSessionId: "sender-id", sentAt: 0n })),
    render: messages => messages.map(message => message.body).join("\n"),
    ack: async (_session, ids) => { acked.push(...ids); unread.length = 0; },
  });
  const target: LivePushTarget = {
    inject: async (content) => { injected.push(content); },
    ack: async (messageId) => { acked.push(messageId); },
    pullInbox: () => puller.pull("recipient-id"),
  };
  return { target, injected, unread, acked };
}

describe("deliverLivePush", () => {
  test("injects the pushed body", async () => {
    const session = fakeSession([]);
    await deliverLivePush({ body: "hello" }, "alice", session.target);
    expect(session.injected).toEqual(["new message from alice [response_required=false]: hello"]);
  });

  test("preserves a pushed reply requirement", async () => {
    const session = fakeSession([]);
    await deliverLivePush({ body: "please answer", response_required: true }, "alice", session.target);
    expect(session.injected).toEqual(["new message from alice [response_required=true]: please answer"]);
  });

  // The daemon marks a delivered push read, so the drain after it can only
  // find OTHER messages, e.g. one sent while this session had no live client.
  test("leaves another unread message for the inbox", async () => {
    const session = fakeSession(["new message from bob: sent while you were reconnecting"]);
    await deliverLivePush({ body: "hello" }, "alice", session.target);
    expect(session.injected).toEqual(["new message from alice [response_required=false]: hello"]);
    expect(session.unread).toEqual(["new message from bob: sent while you were reconnecting"]);
  });

  // A direct push is already read when it arrives, but a room @mention is not:
  // ack the pushed message itself so the next inbox doesn't show it again.
  test("acks the pushed message and nothing else", async () => {
    const session = fakeSession(["new message from bob: still unread"]);
    await deliverLivePush({ body: "@you look at this", message_id: "msg_7" }, "alice", session.target);
    expect(session.acked).toEqual(["msg_7"]);
    expect(session.unread).toEqual(["new message from bob: still unread"]);
  });

  test("acks nothing when the push names no message", async () => {
    const session = fakeSession([]);
    await deliverLivePush({ body: "hello" }, "alice", session.target);
    expect(session.acked).toEqual([]);
  });

  test("keeps the truncation notice and still leaves the inbox alone", async () => {
    const session = fakeSession(["new message from bob: still unread"]);
    await deliverLivePush({ body: "the first part", body_truncated: true, message_id: "msg_1" }, "alice", session.target);
    expect(session.injected).toEqual([
      "new message from alice [response_required=false]: the first part\n[preview truncated; read the full message with marshal_messages (message msg_1)]",
    ]);
    expect(session.unread).toEqual(["new message from bob: still unread"]);
  });

  test("falls back to the inbox when the push has no body", async () => {
    const meta: NotifyChannelMeta = { from_session: "ses_a" };
    const session = fakeSession(["new message from alice: hello"]);
    await deliverLivePush(meta, "alice", session.target);
    expect(session.injected).toEqual(["new message from alice: hello"]);
    expect(session.unread).toEqual([]);
  });

  test("injects nothing when the push has no body and the inbox is empty", async () => {
    const session = fakeSession([]);
    await deliverLivePush({}, "alice", session.target);
    expect(session.injected).toEqual([]);
  });

  test("skips steer injection and ack when delivery is queue", async () => {
    const session = fakeSession(["unread"]);
    await deliverLivePush(
      { body: "fyi", message_id: "msg_q", delivery: "queue" },
      "alice",
      session.target,
    );
    expect(session.injected).toEqual([]);
    expect(session.acked).toEqual([]);
    expect(session.unread).toEqual(["unread"]);
  });
});

test("failed live body injection never acknowledges the push", async () => {
  const session = fakeSession([]);
  session.target.inject = () => { throw new Error("injection failed"); };
  await expect(deliverLivePush({body: "body", message_id: "m1"}, "sender", session.target)).rejects.toThrow("injection failed");
  expect(session.acked).toEqual([]);
});

test("fallback leases typed messages until injection succeeds, releasing on failure", async () => {
  const session = fakeSession(["body"]);
  session.target.inject = () => { throw new Error("injection failed"); };
  await expect(deliverLivePush({}, "sender", session.target)).rejects.toThrow("injection failed");
  expect(session.acked).toEqual([]);
  expect(session.unread).toEqual(["body"]);
  session.target.inject = (text, metadata, messages) => {
    expect(session.acked).toEqual([]);
    expect(metadata).toBeUndefined();
    expect(messages?.[0]?.fromSessionId).toBe("sender-id");
    session.injected.push(text);
  };
  await deliverLivePush({}, "sender", session.target);
  expect(session.injected).toEqual(["body"]);
  expect(session.acked).toEqual(["m0"]);
  expect(session.unread).toEqual([]);
});
