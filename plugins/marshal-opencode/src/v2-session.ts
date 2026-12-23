import type { Plugin } from "@opencode/plugin";
import type { MarshalDaemon } from "./daemon.js";
import type { SessionTitles } from "./titles.js";

export type SessionID = Parameters<Plugin.Context["session"]["get"]>[0]["sessionID"];

export async function resolveNotifyTargetSession(
  sid: string,
  sessions: Map<string, SessionID>,
  cwd: string,
  ctx: { session: Pick<Plugin.Context["session"], "get"> },
  daemon: Pick<MarshalDaemon, "registerSession">,
  titles: Pick<SessionTitles<SessionID>, "observe">,
): Promise<SessionID | undefined> {
  if (!sid) return undefined;
  const tracked = sessions.get(sid);
  if (tracked) return tracked;

  const found = await ctx.session.get({ sessionID: sid as SessionID }).catch(() => undefined);
  if (found && found.location.directory === cwd) {
    sessions.set(found.id, found.id);
    daemon.registerSession(found.id);
    if (found.title) titles.observe(found.id, found.title);
    return found.id;
  }
  return undefined;
}
