// Integration test: the plugin's real MarshalDaemon (the @myko/core MykoClient
// path that the unit tests can't reach) round-tripping against a REAL
// marshal-daemon binary over the real myko WS wire (CBOR), real command/query
// handlers, real NotifyChannel push.
//
// This deliberately does NOT fake the daemon or the wire — the only thing
// under test is that round-trip, so faking either would prove nothing (cf. the
// "test the real spawn path, not a synthetic one" rule).
//
// The daemon binary is located in this order:
//   1. $MARSHAL_DAEMON_BIN
//   2. ../../target/{debug,release}/marshal-daemon (cargo build -p marshal-daemon)
// If neither exists the whole suite SKIPS (loudly) so `bun test` stays green
// on a box without the binary — run `cargo build -p marshal-daemon` first to
// enable it.
//
// Run: bun test test/integration.test.ts

import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { connect, createServer } from "node:net";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { MarshalDaemon } from "../src/daemon.js";
import type { NotifyChannelMeta } from "../src/entities.js";
import { MarshalPlugin } from "../src/index.js";
import type { Identity } from "../src/identity.js";

function resolveDaemonBin(): string | null {
  const fromEnv = process.env.MARSHAL_DAEMON_BIN;
  if (fromEnv && existsSync(fromEnv)) return fromEnv;
  for (const profile of ["debug", "release"]) {
    const p = join(import.meta.dir, "..", "..", "..", "target", profile, "marshal-daemon");
    if (existsSync(p)) return p;
  }
  return null;
}

const DAEMON_BIN = resolveDaemonBin();

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const s = createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => {
      const port = (s.address() as { port: number }).port;
      s.close(() => resolve(port));
    });
  });
}

function tcpOpen(port: number): Promise<void> {
  return new Promise((resolve, reject) => {
    const c = connect({ host: "127.0.0.1", port }, () => {
      c.end();
      resolve();
    });
    c.once("error", reject);
  });
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function waitFor(predicate: () => Promise<boolean> | boolean, timeoutMs: number, stepMs = 100): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      if (await predicate()) return true;
    } catch {
      /* keep polling */
    }
    await sleep(stepMs);
  }
  return false;
}

function makeIdentity(operator: string): Identity {
  return { operator, host: { name: "itest", os: "linux", arch: "x64" }, project: "marshal-opencode" };
}

// ── suite ────────────────────────────────────────────────────────────────

if (!DAEMON_BIN) {
  // eslint-disable-next-line no-console
  console.warn(
    "[marshal-opencode integration] SKIPPED — no marshal-daemon binary found. " +
      "Build it with `cargo build -p marshal-daemon` (from external/marshal) or set " +
      "MARSHAL_DAEMON_BIN. Unit tests still cover the wire shapes.",
  );
}

const suite = DAEMON_BIN ? describe : describe.skip;

suite("marshal-opencode ↔ real marshal-daemon", () => {
  let proc: ReturnType<typeof Bun.spawn> | undefined;
  let stateDir = "";
  let address = "";

  const A = "ses_itest_a";
  const B = "ses_itest_b";
  let daemonA: MarshalDaemon;
  let daemonB: MarshalDaemon;

  beforeAll(async () => {
    const wsPort = await freePort();
    const hookPort = await freePort();
    stateDir = mkdtempSync(join(tmpdir(), "marshal-itest-"));
    address = `ws://127.0.0.1:${wsPort}`;

    proc = Bun.spawn([DAEMON_BIN!], {
      env: {
        ...process.env,
        MARSHAL_BIND: `127.0.0.1:${wsPort}`,
        MARSHAL_HOOK_BIND: `127.0.0.1:${hookPort}`,
        MARSHAL_STATE_DIR: stateDir,
        RUST_LOG: "warn",
      },
      stdout: "pipe",
      stderr: "pipe",
    });

    const up = await waitFor(() => tcpOpen(wsPort).then(() => true), 15_000);
    if (!up) throw new Error(`marshal-daemon did not accept connections on ${wsPort} within 15s`);

    daemonA = new MarshalDaemon({ address, cwd: "/tmp/itest-a", identity: makeIdentity("alice") });
    daemonB = new MarshalDaemon({ address, cwd: "/tmp/itest-b", identity: makeIdentity("alice") });
    daemonA.start();
    daemonB.start();
    // Let both MykoClients complete their WS handshake before SETs go out.
    await sleep(500);
  }, 30_000);

  afterAll(async () => {
    try {
      daemonA?.stop();
      daemonB?.stop();
    } finally {
      proc?.kill();
      if (stateDir) rmSync(stateDir, { recursive: true, force: true });
    }
  });

  test("both sessions appear on the live roster", async () => {
    daemonA.registerSession(A);
    daemonB.registerSession(B);

    const ok = await waitFor(async () => {
      const ids = (await daemonA.roster_snapshot()).map((s) => s.id);
      return ids.includes(A) && ids.includes(B);
    }, 10_000);
    expect(ok).toBe(true);

    const roster = await daemonA.roster_snapshot();
    const a = roster.find((s) => s.id === A);
    // Assert the Session entity fields the plugin populates round-trip intact —
    // a rename on the Rust side (operator/host/cwd/project) trips these.
    expect(a?.operator).toBe("alice");
    expect(a?.host?.name).toBe("itest");
    expect(a?.cwd).toBe("/tmp/itest-a");
    expect(a?.project).toBe("marshal-opencode");
  }, 20_000);

  test("a sent message reports live push separately and does not duplicate into the inbox", async () => {
    const seen: NotifyChannelMeta[] = [];
    daemonB.onNotify((meta) => seen.push(meta));

    const res = await daemonA.sendMessage(A, B, "hello from alice");
    expect(res.messageId).toBeString();
    expect(res.toSessionId).toBe(B);
    // The result separates synchronous live push from asynchronous wake.
    expect(res.livePush).toBe("delivered");
    expect(res.wake).toBe("not_needed");
    // Compatibility alias remains while older plugin consumers migrate.
    expect(res.deliveredLive).toBe(true);
    expect(
      await waitFor(() => seen.some((meta) => meta.body === "hello from alice"), 5_000),
    ).toBe(true);

    // The sender is labeled by its daemon-ASSIGNED handle now (the plugin reads
    // it from the roster, it doesn't recompute). Wait for the assignment to
    // reach our cache, then assert the push carried that handle.
    await waitFor(() => daemonB.nicknameFor(A) !== A, 5000);
    const aHandle = daemonB.nicknameFor(A);
    expect(aHandle).toContain("-");
    expect(seen.find((meta) => meta.body === "hello from alice")?.from_nickname).toBe(aHandle);

    // A delivered live push marks the durable copy read, preventing a second
    // delivery when the next user turn drains the inbox.
    expect(await daemonB.drainInbox(B)).toBeNull();
  }, 20_000);

  test("inbound message pushes a real-time NotifyChannel to the recipient", async () => {
    const seen: string[] = [];
    daemonB.onNotify((meta) => {
      if (meta.body) seen.push(meta.body);
    });

    await daemonA.sendMessage(A, B, "ping over the wire");
    const got = await waitFor(() => seen.some((b) => b.includes("ping over the wire")), 5_000);
    expect(got).toBe(true);
  }, 20_000);

  test("cross-operator message in same project is rejected under scoped", async () => {
    const C = "ses_itest_c";
    const daemonC = new MarshalDaemon({ address, cwd: "/tmp/itest-c", identity: makeIdentity("charlie") });
    daemonC.start();
    await sleep(200);
    daemonC.registerSession(C);
    await waitFor(async () => {
      const ids = (await daemonA.roster_snapshot()).map((s) => s.id);
      return ids.includes(C);
    }, 5_000);

    await daemonA.setIntake(A, "scoped");
    let rejected = false;
    try {
      await daemonC.sendMessage(C, A, "cross-operator attempt");
    } catch (err: unknown) {
      rejected = true;
      expect((err as Error).message).toContain("scoped");
    } finally {
      await daemonA.setIntake(A, "auto");
      daemonC.stop();
    }
    expect(rejected).toBe(true);
  }, 20_000);

  test("join_room and broadcast round-trip over the wire", async () => {
    // JoinRoom: validate the command + JoinRoomResult shape. (Ad-hoc rooms get
    // a freshly-minted unique id per join, so this is a solo room.)
    const join = await daemonA.joinRoom(A, "itest-room");
    expect(join.name).toBe("itest-room");
    expect(typeof join.roomId).toBe("string");
    expect(join.created).toBe(true);

    // BroadcastMessage + delivery: broadcast to the `everyone` auto-room, which
    // both sessions are members of. Retry to absorb the auto-room saga
    // populating membership after registration (the "no other members" guard
    // throws before persisting, so retries don't duplicate the message).
    let res: Awaited<ReturnType<typeof daemonA.broadcast>> | undefined;
    const sent = await waitFor(async () => {
      try {
        res = await daemonA.broadcast(A, "everyone", "hello everyone");
        return true;
      } catch {
        return false;
      }
    }, 10_000);
    expect(sent).toBe(true);
    expect(res!.total).toBeGreaterThanOrEqual(1);
    expect(res!.delivered.length).toBeGreaterThanOrEqual(1);

    // Room broadcasts are ambient history, not direct inbox messages.
    expect(await daemonB.drainInbox(B)).toBeNull();
  }, 20_000);

  test("a live push leaves other unread messages for the next turn", async () => {
    const C = "ses_itest_oc";
    const previousAddress = process.env.MARSHAL_DAEMON_ADDRESS;
    const previousIntake = process.env.MARSHAL_INTAKE;
    let crashed: ReturnType<typeof Bun.spawn> | undefined;
    process.env.MARSHAL_DAEMON_ADDRESS = address;
    process.env.MARSHAL_INTAKE = "open";
    const prompts: string[] = [];
    // Only what the plugin calls on the opencode client.
    const client = {
      app: { log: async () => {} },
      tui: { showToast: async () => {} },
      session: {
        prompt: async (req: { body: { parts: { text: string }[] } }) => {
          prompts.push(req.body.parts.map((part) => part.text).join(""));
        },
      },
    };
    try {
      // C's opencode dies without deregistering, so the daemon keeps its row
      // through the reconnect grace and bob's message waits unread.
      crashed = Bun.spawn(
        [
          process.execPath,
          "-e",
          `const { MarshalDaemon } = await import(${JSON.stringify(join(import.meta.dir, "..", "src", "daemon.ts"))});
           const d = new MarshalDaemon({ address: ${JSON.stringify(address)}, cwd: "/tmp/itest-oc",
             identity: { operator: "carol", host: { name: "itest", os: "linux", arch: "x64" } } });
           d.start();
           d.registerSession(${JSON.stringify(C)});
           setInterval(() => {}, 1000);`,
        ],
        { env: { ...process.env, MARSHAL_INTAKE: "open" }, stdout: "ignore", stderr: "ignore" },
      );
      expect(await waitFor(async () => (await daemonB.roster_snapshot()).some((s) => s.id === C), 10_000)).toBe(true);
      crashed.kill("SIGKILL");
      await crashed.exited;
      expect(
        await waitFor(async () => (await daemonB.sendMessage(B, C, "sent while you were away")).livePush !== "delivered", 10_000, 500),
      ).toBe(true);

      // C comes back and alice's message is pushed live and prompted. The fake
      // prompt doesn't run chat.message the way opencode's does, so bob's
      // message stands in for one that turns unread while the push turn runs.
      const second = await MarshalPlugin({ client, $: Bun.$, directory: "/tmp/itest-oc", worktree: "" } as never);
      await second.event!({ event: { type: "session.created", properties: { info: { id: C } } } } as never);
      try {
        expect(
          await waitFor(async () => (await daemonA.sendMessage(A, C, "pushed live")).livePush === "delivered", 10_000, 500),
        ).toBe(true);
        expect(await waitFor(() => prompts.some((text) => text.includes("pushed live")), 5_000)).toBe(true);
        await sleep(1_000);
        expect(prompts.some((text) => text.includes("sent while you were away"))).toBe(false);

        // The next user turn still delivers bob's message as a synthetic part
        // ahead of the user's own wake prompt.
        const output = {
          message: { sessionID: C, id: "msg_itest" },
          parts: [{ type: "text", text: "user wake prompt" }] as Array<{
            type: string;
            text: string;
            synthetic?: boolean;
          }>,
        };
        await second["chat.message"]!({ sessionID: C } as never, output as never);
        expect(output.parts).toHaveLength(2);
        expect(output.parts[0].synthetic).toBe(true);
        expect(output.parts[0].text).toContain("sent while you were away");
        expect(output.parts[1].text).toBe("user wake prompt");
      } finally {
        await second.dispose!();
      }
    } finally {
      crashed?.kill("SIGKILL");
      if (previousAddress === undefined) delete process.env.MARSHAL_DAEMON_ADDRESS;
      else process.env.MARSHAL_DAEMON_ADDRESS = previousAddress;
      if (previousIntake === undefined) delete process.env.MARSHAL_INTAKE;
      else process.env.MARSHAL_INTAKE = previousIntake;
    }
  }, 40_000);

  test("set_status surfaces on the roster", async () => {
    await daemonA.setStatus(A, "running the integration test");
    const ok = await waitFor(async () => {
      const a = (await daemonA.roster_snapshot()).find((s) => s.id === A);
      return a?.currentTask === "running the integration test";
    }, 10_000);
    expect(ok).toBe(true);
  }, 20_000);

  test("default auto intake defers cold cross-project DMs, scoped rejects, open delivers live", async () => {
    const D = "ses_itest_other_project";
    const daemonD = new MarshalDaemon({
      address,
      cwd: "/tmp/other-project",
      identity: {
        operator: "dana",
        host: { name: "itest", os: "linux", arch: "x64" },
        project: "other-project",
      },
    });
    const pushed: NotifyChannelMeta[] = [];
    daemonD.onNotify((meta) => pushed.push(meta));
    daemonD.start();
    try {
      await waitFor(() => daemonD.isConnected(), 10_000);
      daemonD.registerSession(D);
      expect(
        await waitFor(async () => (await daemonA.roster_snapshot()).some((s) => s.id === D), 10_000),
      ).toBe(true);

      // Default intake is auto: cold cross-project message succeeds and defers to Queue without live push
      const autoRes = await daemonA.sendMessage(A, D, "cold cross-project ping");
      expect(autoRes.livePush).toBe("deferred");
      expect(autoRes.wake).toBe("not_needed");
      expect(autoRes.deliveredLive).toBe(false);
      await sleep(300);
      expect(pushed.length).toBe(0);

      // Explicit scoped intake rejects cold cross-project messages
      await daemonD.setIntake(D, "scoped");
      expect(
        await waitFor(
          async () => (await daemonA.roster_snapshot()).find((s) => s.id === D)?.intake === "scoped",
          10_000,
        ),
      ).toBe(true);

      let rejected = false;
      try {
        await daemonA.sendMessage(A, D, "cold cross-project ping to scoped");
      } catch (e) {
        rejected = true;
        expect(String(e)).toContain("scoped");
      }
      expect(rejected).toBe(true);

      await daemonD.setIntake(D, "open");
      expect(
        await waitFor(
          async () => (await daemonA.roster_snapshot()).find((s) => s.id === D)?.intake === "open",
          10_000,
        ),
      ).toBe(true);

      const live = await daemonA.sendMessage(A, D, "hello open worker");
      expect(live.livePush).toBe("delivered");
      expect(live.wake).toBe("not_needed");
      expect(
        await waitFor(() => pushed.some((meta) => meta.body === "hello open worker"), 5_000),
      ).toBe(true);

      const queued = await daemonA.sendMessage(A, D, "queued update", false, "queue");
      expect(queued.livePush).toBe("deferred");
      expect(queued.wake).toBe("not_needed");
      expect(queued.deliveredLive).toBe(false);
      await sleep(300);
      expect(pushed.some((meta) => meta.body === "queued update")).toBe(false);

      const drained = await daemonD.drainInbox(D);
      expect(drained).not.toBeNull();
      expect(drained!).toContain("cold cross-project ping");
      expect(drained!).toContain("queued update");
      expect(drained!.indexOf("cold cross-project ping")).toBeLessThan(drained!.indexOf("queued update"));
    } finally {
      daemonD.stop();
    }
  }, 30_000);
});
