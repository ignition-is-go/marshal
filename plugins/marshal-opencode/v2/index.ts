import { execFile } from "node:child_process";
import { promisify } from "node:util";
import type { Plugin } from "@opencode/plugin";

import { MarshalDaemon } from "../src/daemon.js";
import { resolveIdentityWith } from "../src/identity.js";
import { marshalInstructions } from "../src/instructions.js";
import { PushDeliveryController, type DeliveredInbox } from "../src/push.js";
import { SessionTitles } from "../src/titles.js";
import { marshalTools } from "../src/tools.js";
import { deliverV2PromptInbox, resolveNotifyTargetSession, type SessionID } from "../src/v2-session.js";

const run = promisify(execFile);

export default {
  id: "marshal",
  async setup(ctx) {
    const cwd = ctx.location.directory;
    const identity = await resolveIdentityWith(cwd, async (command, args) => {
      const { stdout } = await run(command, args, { cwd, timeout: 1000, windowsHide: true });
      return stdout;
    });
    const log = (message: string) => console.error(message);
    const daemon = new MarshalDaemon({
      address: process.env.MARSHAL_DAEMON_ADDRESS || process.env.MYKO_ADDRESS || "ws://localhost:6155",
      cwd,
      identity,
      log,
    });
    const pushController = new PushDeliveryController();
    const sessions = new Map<string, SessionID>();
    const titles = new SessionTitles(
      (id) => daemon.assignedNickname(id),
      async (sessionID, title) => { await ctx.session.update({ sessionID, title }); },
      log,
    );
    const promptSession = async (sid: string, delivery: DeliveredInbox) => {
      const sessionID = sessions.get(sid);
      if (!sessionID) return;
      await ctx.session
        .synthetic({
          sessionID,
          text: delivery.text,
          description: delivery.description,
          metadata: { source: "marshal" },
        })
        .catch((error: unknown) =>
          log(`marshal: OpenCode live delivery failed: ${String(error)}`),
        );
    };

    daemon.onNicknamesChanged(() => titles.refresh());
    daemon.onNotify(async (meta) => {
      const sid = meta.to_session ?? "";
      const sessionID = await resolveNotifyTargetSession(sid, sessions, cwd, ctx, daemon, titles);
      if (!sessionID) return;
      daemon.recordCommunication(sessionID, meta.from_session);
      await pushController.handleNotify(meta, {
        showToast: () => {},
        currentIntake: (sid) => daemon.currentIntake(sid),
        drainInbox: (sid) => daemon.drainInboxEntries(sid),
        prompt: promptSession,
        log,
      });
    });

    await ctx.session.hook("prompt", async (event) => {
      const sessionID = event.sessionID;
      const alreadyTracked = sessions.has(sessionID);
      sessions.set(sessionID, sessionID);
      daemon.registerSession(sessionID);
      if (!alreadyTracked) {
        void ctx.session.get({ sessionID }).then((session) => {
          if (session.title && sessions.has(sessionID)) titles.observe(sessionID, session.title);
        }).catch((error: unknown) => log(`marshal: cannot read OpenCode session title: ${String(error)}`));
      }
      await deliverV2PromptInbox(
        event,
        ctx,
        () =>
          pushController.drainForChatMessage(sessionID, {
            currentIntake: (sid) => daemon.currentIntake(sid),
            drainInbox: (sid) => daemon.drainInboxEntries(sid),
          }),
        log,
      );
    });
    await ctx.session.hook("context", (event) => {
      event.system.push({ type: "text", text: marshalInstructions });
    });
    const tools = marshalTools(daemon, identity, cwd);
    await ctx.tool.transform((editor) => {
      for (const [name, tool] of Object.entries(tools)) {
        editor.add({
          name,
          description: tool.description,
          input: tool.input,
          async execute(input, context) {
            return { content: await tool.executeValidated(input, context) };
          },
        });
      }
    });

    const controller = new AbortController();
    void (async () => {
      for await (const event of ctx.event.subscribe({ signal: controller.signal })) {
        switch (event.type) {
          case "session.created": {
            const { sessionID, location, title } = event.data;
            if (location.directory !== cwd) break;
            sessions.set(sessionID, sessionID);
            daemon.registerSession(sessionID);
            if (title) titles.observe(sessionID, title);
            break;
          }
          case "session.renamed": {
            const { sessionID, title } = event.data;
            if (sessions.has(sessionID)) titles.observe(sessionID, title);
            break;
          }
          case "session.status": {
            const { sessionID, status } = event.data;
            if (sessions.has(sessionID)) {
              await pushController.handleSessionEvent("session.status", sessionID, status.type, {
                prompt: promptSession,
                log,
              });
            }
            break;
          }
          case "session.idle": {
            const { sessionID } = event.data;
            if (sessions.has(sessionID)) {
              await pushController.handleSessionEvent("session.idle", sessionID, undefined, {
                prompt: promptSession,
                log,
              });
            }
            break;
          }
          case "session.deleted": {
            const sessionID = event.data.sessionID;
            sessions.delete(sessionID);
            titles.remove(sessionID);
            await pushController.handleSessionEvent("session.deleted", sessionID, undefined, {
              prompt: promptSession,
              log,
            });
            daemon.deregisterSession(sessionID);
            break;
          }
        }
      }
    })().catch((error: unknown) => {
      if (!controller.signal.aborted) log(`marshal: OpenCode event stream failed: ${String(error)}`);
    });

    daemon.start();
    return () => {
      controller.abort();
      daemon.stop();
    };
  },
} satisfies Plugin.Plugin;
