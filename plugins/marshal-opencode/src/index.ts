// marshal-opencode — connect an opencode session to the marshal coordination
// daemon so it can see and message sibling agent sessions (Claude Code shims,
// other opencode sessions, the TUI) on the same roster.
//
// This is the opencode-native counterpart of the Claude Code `marshal-shim`.
// Where Claude needs a shim binary (MCP child), a proprietary
// `notifications/claude/channel` push, curl hooks, and ~/.claude session-id
// discovery, opencode's plugin system gives us all of it in-process:
//
//   • tools   → native opencode tools (marshal_*); the acting session id is
//               filled from the tool context, so the model never deals with
//               marshal's `asSession`.
//   • register→ `event` hook (session.created / lifecycle) SETs the roster row.
//   • deliver → real-time toast via `client.tui.showToast` on inbound push,
//               plus an authoritative per-turn inbox pull injected through
//               `experimental.chat.system.transform` (the documented context
//               injection point — mirrors Claude's UserPromptSubmit inbox).
//
// Config: set MARSHAL_DAEMON_ADDRESS (default ws://localhost:6155) and
// MARSHAL_OPERATOR (optional) in the environment opencode runs under.

import { type Hooks, type Plugin } from "@opencode-ai/plugin";
import type { Event } from "@opencode-ai/sdk";

import { MarshalDaemon } from "./daemon.js";
import { resolveIdentity } from "./identity.js";
import { PushDeliveryController, type DeliveredInbox } from "./push.js";
import { incomingSummary } from "./presentation.js";

import { marshalInstructions } from "./instructions.js";
import { marshalTools } from "./tools.js";
import { SessionTitles } from "./titles.js";

const DEFAULT_ADDRESS = "ws://localhost:6155";

// @myko/core emits an UNCONDITIONAL ws-timing diagnostic via console.info every
// 250ms on any WS traffic. Under the Rust shim that's stderr (invisible); in
// opencode the plugin runs in-process, so it floods the TUI. Drop just those
// lines at the source. Guarded so it patches once regardless of module reloads.
// TODO(marshal-opencode): remove once myko gates this behind an env/log-level
// (the logger violates myko's own "diagnostics are opt-in" convention).
{
  const g = globalThis as { __marshalWsTimingSilenced?: boolean };
  if (!g.__marshalWsTimingSilenced) {
    g.__marshalWsTimingSilenced = true;
    const original = console.info.bind(console);
    console.info = (...args: unknown[]) => {
      if (typeof args[0] === "string" && args[0].startsWith("[ws_timing")) return;
      (original as (...a: unknown[]) => void)(...args);
    };
  }
}

/** Dig the session id out of an opencode event. The session-lifecycle and
 *  message events carry it differently — `properties.info.id` for session.*
 *  (info is an opencode Session), `properties.sessionID` for idle/compacted,
 *  `properties.info.sessionID` for message.* (info is a Message). */
function eventSessionId(event: Event): string | undefined {
  const props = (event as { properties?: Record<string, unknown> }).properties;
  if (!props) return undefined;
  const info = props.info as { id?: unknown; sessionID?: unknown } | undefined;
  const candidates: unknown[] = [props.sessionID, info?.id, info?.sessionID];
  for (const c of candidates) {
    if (typeof c === "string" && c.length > 0) return c;
  }
  return undefined;
}

export const MarshalPlugin: Plugin = async (input) => {
  const { client, $, directory, worktree } = input;
  const ui = (input as typeof input & {
    ui?: { invalidate(input: { surface: "sidebar" | "statusline" }): void };
  }).ui;
  const cwd = worktree || directory || process.cwd();
  const address = process.env.MARSHAL_DAEMON_ADDRESS || process.env.MYKO_ADDRESS || DEFAULT_ADDRESS;
  const identity = await resolveIdentity($, cwd);

  const log = (message: string) =>
    void client.app.log({ body: { service: "marshal", level: "info", message } }).catch(() => {});

  const daemon = new MarshalDaemon({ address, cwd, identity, log });
  const pushController = new PushDeliveryController();

  const promptSession = async (sid: string, delivery: DeliveredInbox) => {
    await client.session
      .prompt({ path: { id: sid }, body: { parts: [{ type: "text", text: delivery.text }] } })
      .then(() => log(`marshal: auto-advanced session ${sid}`))
      .catch((e: unknown) => log(`marshal: auto-advance prompt failed: ${String(e)}`));
  };

  daemon.onNotify(async (meta) => {
    daemon.recordCommunication(meta.to_session ?? "", meta.from_session);
    await pushController.handleNotify(meta, {
      showToast: (m) =>
        void client.tui
          .showToast({ body: { message: incomingSummary(m), variant: "info" } })
          .catch(() => {}),
      currentIntake: (sid) => daemon.currentIntake(sid),
      drainInbox: (sid) => daemon.drainInboxEntries(sid),
      prompt: promptSession,
      log,
    });
  });
  const titles = new SessionTitles(
    (id) => daemon.assignedNickname(id),
    async (id, title) => {
      await client.session.update({ path: { id }, body: { title } });
    },
    log,
  );
  daemon.onNicknamesChanged(() => titles.refresh());
  daemon.onRosterChanged(() => ui?.invalidate({ surface: "sidebar" }));
  daemon.onConnectionChanged(() => {
    ui?.invalidate({ surface: "sidebar" });
    ui?.invalidate({ surface: "statusline" });
  });

  daemon.start();

  // The session id of the most recent active turn — a fallback for the chat
  // hook on the off chance opencode doesn't hand it one.
  let lastActiveSession: string | undefined;

  const hooks: Hooks = {
    // Release the daemon WS on plugin teardown so a one-shot `opencode run`
    // can exit (the open socket would otherwise keep the event loop alive).
    dispose: async () => daemon.stop(),

    // Standing marshal context in the system prompt — stated ONCE per turn, the
    // way Claude Code's marshal MCP server states it. This is where the
    // untrusted-peer + how-to-reply framing belongs, so each injected
    // `<marshal_message>` stays concise instead of repeating a warning block.
    "experimental.chat.system.transform": async (_input, output) => {
      output.system.push(marshalInstructions);
    },

    // Roster lifecycle off the opencode event bus.
    event: async ({ event }) => {
      const sid = eventSessionId(event);
      if (sid) lastActiveSession = sid;

      if (event.type === "session.deleted") {
        if (sid) {
          titles.remove(sid);
          await pushController.handleSessionEvent(event.type, sid, undefined, {
            prompt: promptSession,
            log,
          });
          daemon.deregisterSession(sid);
        }
        return;
      }
      if (!sid) return;
      if (event.type === "session.created" || event.type === "session.updated") {
        titles.observe(sid, event.properties.info.title);
      }
      // registerSession is idempotent and self-heals a dropped row, so it's
      // safe to call on session.created and on any later activity alike.
      daemon.registerSession(sid);
      const statusType = (event.properties as { status?: { type?: string } } | undefined)?.status?.type;
      await pushController.handleSessionEvent(event.type, sid, statusType, {
        prompt: promptSession,
        log,
      });
    },

    "chat.message": async (input, output) => {
      const sid = input.sessionID ?? output.message.sessionID ?? lastActiveSession;
      if (!sid) return;
      daemon.registerSession(sid); // ensure we're on the roster before reading
      const inbox = await pushController.drainForChatMessage(sid, {
        currentIntake: (id) => daemon.currentIntake(id),
        drainInbox: (id) => daemon.drainInboxEntries(id),
      });
      if (!inbox) return;
      output.parts.unshift({
        id: `prt_marshal_${crypto.randomUUID().replace(/-/g, "").slice(0, 20)}`,
        sessionID: output.message.sessionID,
        messageID: output.message.id,
        type: "text",
        text: inbox.text,
        synthetic: true,
        metadata: { source: "marshal" },
      });
      log(`marshal: delivered ${inbox.text.length}-char inbox to session ${sid}`);
    },

    tool: marshalTools(daemon, identity, cwd, () => ui?.invalidate({ surface: "sidebar" })),
  };

  // sidebar + statusline hooks — served by the ignition-is-go/opencode fork via
  // GET /experimental/sidebar|statusline (see plugins/marshal-opencode README).
  // Stock @opencode-ai/plugin types don't carry these hooks yet, so merge them
  // in via Object.assign + a downcast instead of the Hooks object literal (which
  // would trip the excess-property check against the un-forked types).
  type Status = "success" | "warning" | "error" | "info";
  const sidebar = () => {
    const connected = daemon.isConnected();
    const current = daemon.currentNickname() ?? "(starting)";
    const intake = daemon.currentIntake();
    const recent = daemon
      .recentCollaborators()
      .slice(0, 3);
    const blocks = [
      { type: "row" as const, label: "nickname", value: current, status: "success" as Status },
      { type: "row" as const, label: "status", value: connected ? "online" : "offline", status: connected ? "success" as Status : "error" as Status },
      { type: "row" as const, label: "intake", value: intake, status: "info" as Status },
      { type: "separator" as const },
      {
        type: "section" as const,
        title: "Recent collaboration",
        blocks: recent.map((session) => ({
          type: "row" as const,
          label: daemon.nicknameForUi(session.id),
          value: `${session.project ?? session.cwd.split(/[/\\]/).filter(Boolean).pop() ?? "?"} (${session.operator ?? "?"})`,
          status: "info" as Status,
        })),
      },
    ];
    return [{ id: "marshal", title: "marshal", items: [], blocks }];
  };

  const statusline = () => {
    const connected = daemon.isConnected();
    if (!connected) return [{ text: "marshal:offline", status: "error" as Status }];
    return [{ text: `marshal:${daemon.rosterSync().length}`, status: "success" as Status }];
  };

  return Object.assign(hooks, { sidebar, statusline }) as Hooks;
};

export default MarshalPlugin;
