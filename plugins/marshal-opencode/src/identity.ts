// Resolve the session-identity metadata the roster shows for this opencode
// session: operator, host, git branch, and project basename. Mirrors the Rust
// shim's startup probes (main.rs::detect_*).

import type { PluginInput } from "@opencode-ai/plugin";

import type { HostInfo } from "./entities.js";

export interface Identity {
  agentId?: string;
  operator: string;
  host: HostInfo;
  gitBranch?: string;
  project?: string;
  sessionUrl?: string;
  leviTask?: string;
}

/** Bun's `$` shell exactly as handed to the plugin in its context. */
type Shell = PluginInput["$"];

/** Map Bun's `process.platform` to the same `os` tokens the Rust shim reports
 *  (`std::env::consts::OS`), so a mixed Claude/opencode roster reads uniformly. */
function normalizeOs(platform: string): string {
  switch (platform) {
    case "darwin":
      return "macos";
    case "win32":
      return "windows";
    default:
      return platform; // "linux" etc. already match
  }
}

export function resolveIdentity($: Shell, cwd: string): Promise<Identity> {
  return resolveIdentityWith(cwd, (command, args) => $`${command} ${args}`.text());
}

export async function resolveIdentityWith(
  cwd: string,
  run: (command: string, args: string[]) => Promise<string>,
): Promise<Identity> {
  const tryText = async (command: string, args: string[] = []) => {
    try {
      return (await run(command, args)).trim() || undefined;
    } catch {
      return undefined;
    }
  };
  // Operator: explicit override → unix `$USER` → windows `%USERNAME%` →
  // "anonymous" (same precedence as the Rust shim's detect_operator).
  const operator =
    process.env.MARSHAL_OPERATOR || process.env.USER || process.env.USERNAME || "anonymous";

  const hostnameRaw = await tryText("hostname");
  // `hostname` can return an FQDN; the daemon's host:* auto-room keys on the
  // short name, so drop the domain (matches the daemon's own trimming).
  const name = (hostnameRaw ?? "unknown").split(".")[0] || "unknown";

  const host: HostInfo = {
    name,
    os: normalizeOs(process.platform),
    arch: process.arch,
  };

  let gitBranch = await tryText("git", ["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"]);
  if (gitBranch === "HEAD") gitBranch = undefined; // detached head → no branch

  const toplevel = await tryText("git", ["-C", cwd, "rev-parse", "--show-toplevel"]);
  const project = toplevel ? toplevel.split(/[/\\]/).pop() || undefined : undefined;

  const sessionUrlRaw = process.env.MARSHAL_SESSION_URL?.trim();
  const sessionUrl =
    sessionUrlRaw &&
    sessionUrlRaw.length <= 512 &&
    !/[\s\x00-\x1f]/.test(sessionUrlRaw) &&
    /^https?:\/\/[^\s/$.?#].[^\s]*$/i.test(sessionUrlRaw)
      ? sessionUrlRaw
      : undefined;

  const leviTaskRaw = process.env.MARSHAL_LEVI_TASK?.trim();
  const leviTask =
    leviTaskRaw &&
    leviTaskRaw.length <= 64 &&
    !/[\s<>&"`\x00-\x1f]/.test(leviTaskRaw)
      ? leviTaskRaw
      : undefined;

  return {
    operator,
    host,
    gitBranch,
    project,
    agentId: process.env.MARSHAL_AGENT_ID?.trim() || undefined,
    sessionUrl,
    leviTask,
  };
}
