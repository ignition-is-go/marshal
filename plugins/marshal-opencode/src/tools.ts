import { z } from "zod";
import type { MarshalDaemon } from "./daemon.js";
import type { Identity } from "./identity.js";
import { sendResultText } from "./presentation.js";

function tool<Shape extends z.ZodRawShape>(definition: {
  description: string;
  args: Shape;
  execute: (args: z.infer<z.ZodObject<Shape>>, context: { sessionID: string }) => Promise<string>;
}) {
  const schema = z.object(definition.args);
  return {
    ...definition,
    input: z.toJSONSchema(schema),
    executeValidated: (input: unknown, context: { sessionID: string }) =>
      definition.execute(schema.parse(input), context),
  };
}

export function marshalTools(daemon: MarshalDaemon, identity: Identity, cwd: string) {
  return {
    marshal_send_message: tool({
      description:
        "Send a direct message to a sibling agent session via marshal. Address it by the " +
        "recipient's session id (find ids with marshal_roster).",
      args: {
        to: z.string().describe("recipient session id"),
        body: z.string().describe("message text"),
        response_required: z.boolean().optional().describe("Whether this message needs an answer; defaults to false. Keep it out of the body."),
      },
      async execute(args, ctx) {
        daemon.registerSession(ctx.sessionID);
        const r = await daemon.sendMessage(ctx.sessionID, args.to, args.body, args.response_required);
        return sendResultText(r);
      },
    }),

    marshal_broadcast: tool({
      description:
        "Broadcast a message to every member of a marshal room (e.g. everyone, host:*, op:*, " +
        "project:*, or an ad-hoc room).",
      args: {
        room: z.string().describe("room id/name"),
        body: z.string().describe("message text"),
        response_required: z.boolean().optional().describe("Whether this message needs an answer; defaults to false. Keep it out of the body."),
      },
      async execute(args, ctx) {
        daemon.registerSession(ctx.sessionID);
        const r = await daemon.broadcast(ctx.sessionID, args.room, args.body, args.response_required);
        return `broadcast to ${r.toRoomName}: delivered ${r.delivered.length}/${r.total}`;
      },
    }),

    marshal_join_room: tool({
      description: "Create or join an ad-hoc marshal room.",
      args: {
        name: z.string().describe("room name"),
        description: z.string().optional().describe("optional room description"),
      },
      async execute(args, ctx) {
        daemon.registerSession(ctx.sessionID);
        const r = await daemon.joinRoom(ctx.sessionID, args.name, args.description);
        return `${r.created ? "created and joined" : r.joined ? "joined" : "already in"} room ${r.name}`;
      },
    }),

    marshal_leave_room: tool({
      description: "Leave an ad-hoc marshal room.",
      args: { room: z.string().describe("room id/name") },
      async execute(args, ctx) {
        daemon.registerSession(ctx.sessionID);
        const r = await daemon.leaveRoom(ctx.sessionID, args.room);
        return r.left ? `left room ${args.room}` : `was not a member of ${args.room}`;
      },
    }),

    marshal_set_status: tool({
      description: "Set this session's free-form status text, shown to peers on the roster.",
      args: { text: z.string().describe("status text") },
      async execute(args, ctx) {
        daemon.registerSession(ctx.sessionID);
        await daemon.setStatus(ctx.sessionID, args.text);
        return `status set: ${args.text}`;
      },
    }),

    marshal_whoami: tool({
      description:
        "Show THIS opencode session's marshal coordination identity — its nickname, host, " +
        "operator, project, git branch, and session id (how peers see and address you).",
      args: {},
      async execute(_args, ctx) {
        const nick = daemon.nicknameFor(ctx.sessionID);
        const host = identity.host.name;
        const branch = identity.gitBranch ? ` (${identity.gitBranch})` : "";
        const oneline = `[${identity.operator}@${host} ${identity.project ?? "-"}${branch} ${nick}]`;
        return [
          oneline,
          "",
          `nickname:  ${nick}`,
          `operator:  ${identity.operator}`,
          `agent_id:  ${JSON.stringify(identity.agentId ?? null)}`,
          `host:      ${host}`,
          `project:   ${identity.project ?? "(none)"}`,
          `branch:    ${identity.gitBranch ?? "(none)"}`,
          `cwd:       ${cwd}`,
          `session:   ${ctx.sessionID}`,
        ].join("\n");
      },
    }),

    marshal_roster: tool({
      description:
        "List every live agent session on the marshal roster — host, cwd, operator, branch, " +
        "and session id (use the id to send_message).",
      args: {},
      async execute(_args, ctx) {
        daemon.registerSession(ctx.sessionID);
        const sessions = await daemon.roster_snapshot();
        if (sessions.length === 0) return "no live sessions on the roster";
        const rows = sessions.map((s) => {
          const host = s.host?.name ?? "?";
          const dir = s.cwd.split(/[/\\]/).filter(Boolean).pop() ?? "?";
          const branch = s.gitBranch ? ` @${s.gitBranch}` : "";
          const op = s.operator ? ` (${s.operator})` : "";
          const task = s.currentTask ? ` — ${s.currentTask}` : "";
          return `- ${host}:${dir}${branch}${op} [${s.id}]${s.agentId ? ` agent_id=${JSON.stringify(s.agentId)}` : ""}${task}`;
        });
        return rows.join("\n");
      },
    }),

    marshal_messages: tool({
      description:
        "Read marshal message history — your inbox (direct messages + the rooms you're in), " +
        "or a specific room's messages with room=. This is how you SEE broadcasts: they're " +
        "ambient (not injected into your turn), so read them here. Filter with since= (unix " +
        "millis) and limit=.",
      args: {
        room: z
          .string()
          .optional()
          .describe("room id to read (e.g. project:foo, everyone); omit for your inbox"),
        since: z
          .number()
          .optional()
          .describe("only messages after this unix-millis timestamp"),
        limit: z.number().optional().describe("max messages (default 50)"),
      },
      async execute(args, ctx) {
        daemon.registerSession(ctx.sessionID);
        const msgs = await daemon.readHistory(ctx.sessionID, args);
        if (msgs.length === 0) return "no messages";
        return msgs.map((m) => daemon.formatMessageLine(m)).join("\n");
      },
    }),

    marshal_ack: tool({
      description:
        "Mark messages read (stop them surfacing in your inbox). Pass the message ids shown by marshal_messages.",
      args: {
        message_ids: z
          .array(z.string())
          .describe("message ids to mark read"),
      },
      async execute(args, ctx) {
        daemon.registerSession(ctx.sessionID);
        const n = await daemon.ackMessages(ctx.sessionID, args.message_ids);
        return `acked ${n} message(s)`;
      },
    }),
  };
}
