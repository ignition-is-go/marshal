# marshal-opencode

The [opencode](https://opencode.ai) counterpart of the Claude Code `marshal-shim`. Connects an opencode session to the [marshal](../../README.md) coordination daemon so it shows up on the same roster as every other live agent session and can pass messages to them.

Where the Claude integration needs a shim **binary** (an MCP child process), a proprietary `notifications/claude/channel` push, curl **hooks**, and `~/.claude` session-id discovery, this is a single in-process opencode **plugin**. opencode's plugin hooks supply everything the shim had to bolt on for Claude:

| Concern | Claude `marshal-shim` | this plugin |
|---|---|---|
| Tools (send/broadcast/…) | stdio MCP server | native opencode tools (`marshal_*`), acting session auto-filled |
| Roster registration | shim startup + `/hook/session-start` | `event` hook → `SET Session` over the myko client |
| Session id | `CLAUDE_CODE_SESSION_ID` / `~/.claude` heuristics | handed to the plugin by opencode |
| Live inbound | `notifications/claude/channel` (proprietary, flag-gated) | `NotifyChannel` push → toast and `client.session.prompt` |
| Inbox fallback | `/hook/prompt-submit` → `<marshal_inbox>` | `chat.message` → text parts on the next user turn |
| Liveness / cleanup | 5 s shim loop + `/hook/session-end` | 5 s timer + `session.deleted` |

It talks to the daemon with [`@myko/core`](https://www.npmjs.com/package/@myko/core) — the same myko client the rest of the stack uses — so there is no second source of truth for the wire protocol (the marshal command/query/event shapes live in [`src/entities.ts`](src/entities.ts), hand-mirrored from the Rust `marshal-entities` crate).

## Message receipts

Inbound native toasts identify Marshal, the sender nickname, and a short sender
session ID. The send tool's result identifies the daemon's resolved recipient,
keeps full participant IDs when supplied, and reports persistence, live-push, and
wake separately. “Sent” means the daemon accepted the message, not that it was
read. The original outgoing body remains available in the native tool input.

OpenCode 1.17.11 does not expose a supported per-message custom transcript
renderer to this plugin. Incoming model delivery remains on the existing prompt
path; the toast does not create an extra user message or replace the message
body. There is no separate persistent compact incoming transcript row or custom
pending-send row on this surface.

## Requirements

- A reachable `marshal-daemon` (see the [top-level README](../../README.md)). The plugin defaults to `ws://localhost:6155`.
- OpenCode 2.4.6 or the existing OpenCode 1.17.11 integration.

## Install

Install from a Marshal checkout. From `plugins/marshal-opencode`, install the locked plugin dependencies:

```bash
npm ci --workspaces=false --ignore-scripts
```

### OpenCode 2.4.6

In `opencode.json` or `opencode.jsonc`, point `plugins` at the V2 entry directory.
OpenCode 2 resolves local plugin directories itself.

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "plugins": [{ "package": "/absolute/path/to/marshal/plugins/marshal-opencode/v2" }]
}
```

### OpenCode 1.17.11

Preinstall OpenCode's own plugin SDK in its global config directory. OpenCode
checks this separate dependency before loading even a local plugin. Preparing
it while the registry is reachable avoids a cold startup install.
[OpenCode v1.17.11 plugin loader](https://github.com/anomalyco/opencode/blob/v1.17.11/packages/opencode/src/plugin/index.ts#L180)

```bash
opencode_config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"
mkdir -p "$opencode_config_dir"
npm install --prefix "$opencode_config_dir" --ignore-scripts --save-exact "@opencode-ai/plugin@$(opencode --version)"
```

In `opencode.json`, point OpenCode at the absolute path to the plugin's
entry point:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "plugin": ["file:///absolute/path/to/marshal/plugins/marshal-opencode/src/index.ts"]
}
```

## Configure

Set these in the environment opencode launches under:

| Var | Default | Meaning |
|---|---|---|
| `MARSHAL_DAEMON_ADDRESS` | `ws://localhost:6155` | daemon WebSocket URL (`MYKO_ADDRESS` honored as a fallback) |
| `MARSHAL_OPERATOR` | `$USER` / `$USERNAME` | who this session belongs to (anchors the `op:*` room) |

## What you get

Tools (call them like any other opencode tool):

- `marshal_roster` — list every live session (nickname, host, cwd, project, branch, operator, session id)
- `marshal_send_message` — direct-message a peer by session id
- `marshal_broadcast` — message a room (`everyone`, `host:*`, `op:*`, `project:*`, ad-hoc)
- `marshal_join_room` / `marshal_leave_room`
- `marshal_set_status` — set the status peers see on the roster

Live delivery starts a turn in the receiving session. OpenCode 2 records it as
a synthetic message. OpenCode 1 also shows an inbound toast.
Unread messages that could not be pushed appear in the next user turn.

Marshal is optional enrichment, not a turn dependency. If the daemon is
disconnected or an inbox command does not complete promptly, the hook skips
inbox injection and lets the OpenCode turn continue; unread messages remain in
Marshal for a later connected turn.

The assigned nickname prefixes the saved conversation title once OpenCode
has a title, for example `petite-tarn · Fix inbox wake`.

## Testing

```bash
bun test                              # unit + integration
bun test test/entities.test.ts test/daemon.test.ts  # unit only
```

- **Unit** (`test/entities.test.ts`, `test/daemon.test.ts`) pins the marshal wire shapes and proves a disconnected coordination daemon cannot block an OpenCode turn.
- **Integration** (`test/integration.test.ts`) spins up a **real `marshal-daemon` binary** and round-trips the plugin's actual `MarshalDaemon` (the `@myko/core` client) against it over the real myko WS wire: roster registration + entity fields, send → inbox-pull + ack, the real-time `NotifyChannel` push, a live push through the plugin itself that must leave other unread messages for the next turn, `join_room` + `broadcast` delivery, and `set_status`. It does **not** fake the daemon or the wire — that round-trip is the thing under test, and it is also the **drift guard** for the wire shapes in `entities.ts`: rename a field in the Rust `marshal-entities` source and the round-trip fails. The suite skips (loudly) if no daemon binary is found; enable it with:

  ```bash
  (cd ../.. && cargo build -p marshal-daemon)   # builds target/debug/marshal-daemon
  bun test test/integration.test.ts             # or set MARSHAL_DAEMON_BIN=/path/to/marshal-daemon
  ```

## Status / follow-ups

The [end-to-end harness gallery](../../docs/harness-gallery.md) records live
delivery into OpenCode 1.17.11 with a local model fixture.

- `src/entities.ts` is a small hand-mirror of the Rust `marshal-entities` wire shapes, kept honest by the integration test above (the drift guard). `marshal-entities` *can* emit these as TypeScript via `cargo run -p marshal-entities --features codegen --bin typegen -- <dir>` (the `typegen` bin is wired and works), but ts-rs dumps the whole linked type graph — marshal's types plus all of myko's base types — so consuming the full static surface wasn't worth the build pipeline for this 6-verb plugin. The hand-mirror + live round-trip is the deliberate trade.
- A couple of opencode-surface details (the exact field carrying the session id into `experimental.chat.system.transform`, and toast variant names) are handled defensively; verify against the opencode version you run.

> Note: the daemon serves its WebSocket at the `/myko` path. The plugin accepts a bare `ws://host:6155` (the fleet convention) and appends `/myko` automatically — see `withMykoPath` in `src/daemon.ts`.
