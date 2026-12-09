import { execFile } from "node:child_process";
import { promisify } from "node:util";
import type { Plugin } from "@opencode/plugin";

import { MarshalDaemon } from "../src/daemon.js";
import { resolveIdentityWith } from "../src/identity.js";
import { marshalInstructions } from "../src/instructions.js";
import { pushText } from "../src/push.js";
import { SessionTitles } from "../src/titles.js";
import { marshalTools } from "../src/tools.js";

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
    const sessions = new Map<string, Parameters<typeof ctx.session.get>[0]["sessionID"]>();
    const titles = new SessionTitles(
      (id) => daemon.assignedNickname(id),
      async (sessionID, title) => { await ctx.session.update({ sessionID, title }); },
      log,
    );

    daemon.onNicknamesChanged(() => titles.refresh());
    daemon.onNotify(async (meta) => {
      const sessionID = sessions.get(meta.to_session ?? "");
      if (!sessionID) return;
      daemon.recordCommunication(sessionID, meta.from_session);
      const who = meta.from_nickname ?? meta.from_session ?? "a sibling session";
      const text = meta.body ? pushText(who, meta) : await daemon.drainInbox(sessionID);
      if (text) {
        await ctx.session.synthetic({ sessionID, text }).catch((error: unknown) =>
          log(`marshal: OpenCode live delivery failed: ${String(error)}`),
        );
      }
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
      const inbox = await daemon.drainInbox(sessionID);
      if (inbox) event.prompt.text += `\n\n${inbox}`;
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
          case "session.deleted": {
            const sessionID = event.data.sessionID;
            sessions.delete(sessionID);
            titles.remove(sessionID);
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
