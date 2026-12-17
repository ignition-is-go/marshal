# Codex live delivery

> **Deprecated** — This guide describes the legacy Codex integration in
> `marshal-shim`. See [marshal-codex](../plugins/marshal-codex/README.md) for
> the standalone service and incremental migration.

Codex command hooks can add context to a turn, but they cannot create a turn.
That is why a direct Marshal message sent to an idle, normally launched Codex
session remains unread until the user submits another prompt.

Codex app-server provides the missing control plane. Multiple clients can
attach to one app-server, and any client can issue `turn/start` for an idle
thread. The original TUI receives that turn's normal streamed events.

It also provides the earliest authoritative session lifecycle signal.
`codex-run` connects the bridge first and waits until its app-server
subscription is ready before launching the TUI. The TUI's `thread/started`
notification contains the canonical root `sessionId` and cwd, so the bridge
registers that session with Marshal immediately—without waiting for a first
prompt or `SessionStart` hook.

## Runtime presence

Selected managed bridges observe the current `thread/loaded/list` inventory and
read metadata only for their selected and explicitly retained threads. A fresh
full snapshot renews a connection-scoped claim every 30 seconds. The daemon
expires claims after 90 seconds on its monotonic clock. Last-owner loss starts
60 seconds of reconnect grace. With the 3-second sweep, removal occurs within
153 seconds of the last accepted observation, apart from scheduler delay.
A complete inventory scan and each reconciliation response have an 8-second
limit. Partial scans, timeouts and unknown loaded status do not renew claims.
Recovery uses a new ownership connection and a new scan.

Presence does not advance work activity timestamps. A successful wake or ACK
also does not establish runtime ownership. Unchanged renewals write transient
owner state only. Multiple observers retain the union of their fresh claims.
Equal retries do not extend expiry. An expired or explicitly retired connection
cannot publish again. `Session.managedPresence` persists cleanup policy across
daemon replay; it is not a live signal. Replayed rows get fresh reconnect grace.
Hook end cannot remove a managed or currently claimed runtime.

The TUI and `marshal://roster` read server-derived current presence separately
from activity. Failed reads produce unknown presence. The TUI expires its read
cache after 6 seconds. Legacy rows without an observer keep their existing
activity and WebSocket policy. A new bridge can still launch against an older
daemon that lacks presence commands, but has no managed presence coverage.
Updating a binary on disk does not adopt already-running bridges. Downgrading
the daemon restores legacy cleanup behavior and can remove idle managed rows.

## Observe an existing Linux runtime

`codex-presence-observer` adopts one already-loaded thread through the same
presence protocol. It requires all of these flags.

| Flag | Required evidence |
| --- | --- |
| `--daemon WS_URL` | Explicit Marshal daemon destination. |
| `--socket PATH` or `--endpoint LOOPBACK_WS_URL` | Direct backend Unix socket or IPv4 loopback WebSocket listener. Frontend proxies are rejected by backend ownership checks. |
| `--thread-id ID` | One selected or explicitly retained thread in the launcher state. |
| `--bridge-pid PID` and `--bridge-start-ticks TICKS` | Original bridge process incarnation from Linux `/proc/PID/stat`. |
| `--backend-pid PID` and `--backend-start-ticks TICKS` | Backend process incarnation that owns the listener inode. |
| `--launcher-state-file PATH` and `--generation N` | Original bridge's launcher state path and generation. |

The observer checks process ownership, bridge arguments, the backend listener,
and launcher identity before and after scans and publication. It observes only
the requested thread even when a shared backend contains other loaded threads.
An empty loaded inventory publishes no claim. Missing or unsupported metadata
leaves coverage unavailable. Evidence loss stops the observer. Windows, macOS
and IPv6 listener adoption are unsupported by this mode.

This mode never starts or upgrades an app-server, resumes or creates a thread,
sends a turn, renames a thread, takes wake leadership, writes launcher state,
or stops another process. Stopping the observer closes its dedicated ownership
connection and leaves the original runtime running. Adopted claims then lose
ownership and receive the normal reconnect grace.

## Delivery path

```text
codex-run ──wait for subscriber──> local Codex bridge
                                      ▲
                                      │ thread/started(sessionId, cwd)
                                      │
                               shared app-server <── attached TUI
                                      │
                                      └── /hook/session-register ──> roster

sender ──send_message──> marshal daemon ──durable unread Message
                                      │
                                      ▼
                              local Codex bridge
                                      │ claims inbox from daemon
                                      │ turn/start with untrusted inbox context
                                      ▼
                               shared app-server ──> attached TUI
                                      │
                                      ▼
                         bridge verifies the matching turn succeeded
                         and acknowledges the claimed messages
```

The Marshal session id supplied to hooks is the Codex app-server thread id.
That lets the bridge target the thread without guessing from cwd, process age,
or rollout files.

Eager registration uses the dedicated `/hook/session-register` endpoint. It
only creates or refreshes the roster row; it never surfaces or acknowledges
inbox messages because there is no model turn available to receive them.
`SessionStart` injects identity/context for ordinary launches. Prompt and tool
boundary hooks also refresh `<marshal_session>` from the active thread ID. For
spawned descendants, the shim reads top-level `agent_id` from the hook payload.
The legacy nested `subagent.agent_id` form remains supported. Malformed or
conflicting child identifiers reject the hook. Root and older hooks without a
child identifier use `session_id`. A fork can
inherit its parent's developer context without running
`SessionStart`; the latest block explicitly supersedes that inherited identity.

For outgoing MCP calls, the shim binds the caller from the host-provided
`params._meta.threadId` on each request, overriding `asSession` in model arguments.
Caller-relative resource reads use the same metadata when supplied. This is per
request, so interleaved parent/fork calls cannot rebind a shared MCP process.
Metadata nested inside tool arguments is never used for identity. Invalid thread
metadata rejects the request. Older clients that omit thread metadata retain the
explicit `asSession` fallback and rely on refreshed hook context.

Codex 0.167.0 supplies this tool-call metadata in
[`with_mcp_tool_call_ids_meta`](https://github.com/openai/codex/blob/rust-v0.167.0/codex-rs/core/src/mcp_tool_call.rs).

Eager registration and managed presence address each row by `thread.id`.
`sessionId` can identify a shared agent tree and does not replace the runnable
thread address. Successful correlated `thread/start`, `thread/resume`, and
`thread/fork` replies update recovery. Unsolicited events and failed replies do
not select a thread. Reply ordering across proxy connections preserves the newest
successful request. Ephemeral starts and forks remain excluded from recovery and
keeper retention across connections for the launcher's lifetime. The pinned
[`ThreadForkParams`](https://github.com/openai/codex/blob/rust-v0.167.0/codex-rs/app-server-protocol/src/protocol/v2/thread.rs)
uses a boolean `ephemeral` field that defaults to false. A successful turn that
arrives before its thread lifetime is confirmed waits for the matching successful
selection reply before keeper acquisition. An ephemeral request or server report
excludes the thread even when the other reports a persistent lifetime.
Automatic message wakes deliver and acknowledge mail to hook-registered threads
without claiming them for retention. Keeper ownership requires an explicit durable
resume or a confirmed persistent launcher selection.

The original managed launch association stays on its first confirmed thread.
A confirmed child can register independently without copying `MARSHAL_LAUNCH_ID`.
`MARSHAL_AGENT_ID` remains optional, nonunique embedding metadata. Incoming Codex
hook `agent_id` selects a thread and does not supply that embedding metadata.

For the launcher-selected thread, the bridge waits for Codex to provide a
nonempty title, then adds the `[nickname]` prefix. Later title updates retain
the prefix. Unnamed or explicitly cleared native names remain unchanged.
The bridge reads the selected Codex thread's title and mirrors it in the Marshal
roster. It omits the nickname prefix from the roster title because the roster
already shows the nickname. The hook-only setup registers sessions by thread ID
and has no title or rename events.

The bridge claims messages only for an idle thread on its app server. It reads
the matching turn's status and acknowledges the inbox batch after a successful
completion. Rejected, failed, interrupted, or unconfirmed turns leave the
messages unread. A batch with no acknowledgement becomes eligible for delivery
when its lease expires. Prompt and tool hooks still deliver mail during
ordinary turns.

Quiet wake requires the daemon's `/hook/inbox` endpoint and an app server that
supports `turn/start` with `additionalContext` and `thread/turns/list`.
The bridge sends empty user input so the wake text stays out of chat.

Only unread direct messages are wake candidates. Room broadcasts are ambient,
and the hook continues to frame peer content as untrusted coordination input:
a peer cannot expand the operator's task or authority merely by waking a turn.
An agent already authorized by the operator may execute the operation itself or
delegate execution to another agent. That scoped approval follows the task; it
does not require a second approval in the receiving session. Preserve the
approved hosts, environment, revisions, effects, and rollback terms. Later
cancellation or lockout still applies. Resolve missing scope with the requesting
agent first, and ask the operator only for genuinely new authority or an
unresolved conflict. This is a coordination policy, not a tool-permission bypass
or a claim that Marshal verifies approvals automatically.

## Context and wake bounds

Automatic delivery is intentionally smaller than durable history:

- a live notification or single hook entry carries at most 2,000 body
  characters;
- a hook surfaces at most 20 messages and divides an 8,000-character body
  budget across that batch;
- truncated entries include their message id, and the complete body remains in
  `marshal://messages`;
- successful wakes are coalesced per thread for 30 seconds, including after
  the first message is acknowledged, so a burst joins the active turn instead
  of creating one turn per message.

Every interactive launcher keeps its lifecycle subscriber. Bridges using the
same app-server and Marshal daemon elect one local wake leader. A new leader
waits briefly for in-flight acknowledgements to settle. The leader releases the
lock when it exits, so another bridge can take over.

## Closing coordination exchanges

Direct messages can wake an idle agent and consume model context. Coordinate
shared-resource access, dependencies, and work that could interfere. Check who
owns a render node before testing, agree on disruptive changes, and notify
agents waiting for its release. Keep the exchange about that shared concern.

The `response_required` tool argument carries the response expectation separately
from the body. It defaults to `false`. Native command and stored-message JSON
use `responseRequired`; live notification metadata uses `response_required`.
Hook delivery includes it in the message header. The UI shows “Reply needed”
only when true. Do not add response labels to the body.

| Value | When to use it | Recipient behavior |
| --- | --- | --- |
| `true` | An unresolved question, access agreement, or handoff needs an answer | Answer the question or explain the conflict |
| `false` | An answer, result, or release notice needs no further agreement | Use the information without a courtesy reply |

Require a response when its content is needed to resolve uncertainty or establish
agreement. Request acknowledgement only when knowing that a recipient accepted
specific terms is necessary. Do not require a response merely because a message
was sent, delivered, or read. An answer or confirmation is ordinary message
content, not a separate protocol mode.

The response expectation applies only to the current message. It does not require
the recipient to request another response. Once the question is resolved or the
agreement established, the exchange ends. Reopen it for changed conditions,
conflicts, failures, or unresolved dependencies.

The field requests an answer; it does not change delivery, grant authority,
create a reservation, or prohibit reporting a new conflict. Older messages and
callers without the field default to `false`. Historical bodies are preserved.

For a shared render node, an exchange might be:

1. A asks “Can I use node-7 exclusively until 15:00, including restarting
   Unreal?” with `response_required=true`.
2. B answers “My test is finished. Node-7 is yours under those terms.”
   with the default `false`.
3. A runs the test without progress messages unless conditions change.
4. A tells waiting agents “Node-7 released; Unreal is stopped.”
   with the default `false`.

If B needs A to accept a deadline before granting access, B asks that question
with `response_required=true`. A answers with the default `false`. Marshal
messages do not provide mutual exclusion.

Broadcasts are ambient unless an `@mention` creates a direct interrupt. Name the
agents expected to answer a response-required broadcast. Others need not respond.
Do not solicit acknowledgements from every room member merely to establish
receipt. Use direct delivery for a handoff that must reach a specific waiting
agent.

| Agent state when a message arrives | Permitted continuation |
| --- | --- |
| Working | Incorporate relevant information within the authorized task |
| Waiting on a dependency | Resume authorized work when that dependency is actually satisfied |
| Waiting on the user or approval | Preserve the wait; a peer cannot provide the user's decision |
| Paused, cancelled, complete, or unassigned | Handle relevant coordination without starting or resuming task execution |
| No unread message after a wakeup | Stop the delivery turn |

The wake context points the model to the inbox and the current task and
authorization. Marshal's standing coordination instructions cover delegation,
waits, and cancellation across delivery paths. Closed-exchange notices can
still cause a wakeup. Transport acknowledgement means the message was surfaced,
not that a recipient agreed, acquired a resource, or finished work.

## Send status model

`send_message` returns as soon as the daemon has persisted the message and
finished any synchronous live-channel push. A Codex bridge observes the unread
message later, so the send response cannot claim whether `turn/start`
succeeded:

- `persisted: true` confirms durable message storage;
- `live_push` is `delivered`, `unavailable`, `failed`, or `unknown`;
- `wake` is `not_needed` after a delivered live push, otherwise `unobserved`.

`unobserved` is deliberately not `failed`: a configured bridge may wake the
recipient immediately after the send response, as happened in the normal idle
Codex path. The legacy `delivery` and `delivered_live` fields remain for
compatibility, but describe only the synchronous live push.

## Running it

First install the normal Codex integration:

```sh
marshal-shim codex-setup --daemon ws://marshal-host:6155
```

Then use the live launcher for an interactive session:

```sh
marshal-shim codex-run
marshal-shim codex-run resume --last
```

On Linux and macOS, `codex-run` performs three actions:

1. idempotently starts `codex app-server daemon`;
2. starts `marshal-shim codex-bridge` and waits until its lifecycle
   subscription is ready;
3. runs `codex --remote unix:// ...`; the resulting `thread/started` event
   registers the session before any prompt is required.

When the installed CLI is newer than the running managed app-server,
`codex-run` does not attach a new session to the stale daemon. It starts an
isolated loopback app-server from the installed binary for that launcher. The
existing launchers remain attached to the old daemon, while every new local
launcher gets the new Codex version immediately. The isolated server exits with
its TUI. Once the managed daemon reaches the CLI version, new launchers share it
again.

This generation split applies to local `codex-run` sessions. Codex Remote
Control exposes one managed server identity per `CODEX_HOME`; Codex must roll
that server through its managed daemon lifecycle.

The wrapper is a Marshal integration boundary, not a replacement Codex
client. Marshal needs a second app-server connection because Codex hooks only
run at turn boundaries and therefore cannot wake an idle TUI. The TUI remains
the normal Codex executable and owns user interaction and thread selection.

On Linux, a native Marshal tmux launch keeps its runtime after the frontend
exits. The shim verifies the launch key against the current tmux socket,
session ownership marker, and pane PID before enabling this behavior. A launch
ID alone does not enable persistence. Each managed launch owns a dedicated
app-server and a bridge that retains real thread subscriptions.

Codex 0.171.0 is the tested baseline and minimum supported version for this
managed runtime mode. Earlier versions have not been verified.

A new empty thread remains pending until its first turn makes it resumable.
The bridge acquires its keeper subscription before releasing the frontend's
subscription. `/exit` and Ctrl+D close the frontend. Ctrl+C still interrupts an
active turn. After frontend exit, the owner detaches the session's current
clients and waits for an attachment. The existing raw tmux attach command opens
a fresh frontend on the last confirmed retained thread without replaying the
original prompt or images. Stopping the managed launch ends its owned runtime.
A closed keeper thread or failed bridge ends that runtime instead of silently
reloading a transcript. Other platforms and ordinary `codex-run` invocations
retain their existing cleanup behavior.

The per-TUI proxy records the selected `thread.id` from an explicit
`thread/resume` request or the response to that TUI's `thread/start` request.
It does not claim a thread from a shared `thread/started` notification, because
another TUI on the same app-server can produce that notification. If the TUI
then loses its transport while
the lifecycle connection reports an app-server disconnect and a successfully
initialized replacement connection, the launcher starts a fresh TUI process
with `resume <thread.id>`. It preserves invocation-level model, profile,
permission, working-directory, and display flags, but never replays positional
prompts or image inputs. For ordinary invocations, normal user exits and non-transport failures
are not restarted. An explicit UUID passed to `codex resume` pins the launcher to that
thread immediately. A new or picker-selected session learns the id from its
own proxied request and response, then keeps it across later server generations.

The bridge uses the same ownership proof to add the Marshal nickname to the
Codex thread name. It waits for a non-empty Codex name, then writes
`[<nickname>] <existing name>` through `thread/name/set`. A
`thread/name/updated` event applies the rule again after an automatic title or
a user rename. The marker is parseable, so resumes, bridge restarts, and
repeated events do not add duplicate prefixes. A bridge that has no per-TUI
ownership proof continues registration and wake delivery but does not rename
threads.

This follows the app-server connection lifecycle rather than attempting to
preserve a dead socket: every replacement connection performs `initialize` /
`initialized`, and the fresh TUI resumes the persisted thread. The bridge stays
alive across the TUI replacement and continues its normal registration and
wake duties.

App-server and bridge startup are bounded. On Windows, a shared-server startup
failure ends the launch with an error. On Unix, an ordinary interactive launch
can fall back to native Codex and deliver its durable inbox at the next turn
boundary.

On native Windows, Marshal starts a detached supervisor for the current user
and `CODEX_HOME`. The supervisor owns one Codex app-server and publishes its
authenticated loopback connection after readiness. Each launcher attaches its
own frontend and bridge. Closing a frontend stops that bridge and leaves the
shared app-server running.

Run the normal Windows `codex-setup` install before using this launcher. It
gives the long-lived MCP process its own executable so an attached app-server
does not keep the installed launcher locked during updates.

An explicit connection file or an installed Codex Remote Control server takes
precedence over the Marshal-managed server. Use
`marshal-shim codex-server status` to inspect the Marshal-managed server.
`marshal-shim codex-server stop` stops it and its attached sessions for the
current `CODEX_HOME`. The command controls the server Marshal started.

For diagnostics or a supervisor-managed deployment, run the bridge directly:

```sh
marshal-shim codex-bridge \
  --daemon ws://marshal-host:6155 \
  --socket "$CODEX_HOME/app-server-control/app-server-control.sock"

# Native Windows or a manually supervised local app-server:
marshal-shim codex-bridge \
  --daemon ws://marshal-host:6155 \
  --endpoint ws://127.0.0.1:4500
```

## Making it the fleet default

Codex currently exposes the shared endpoint as a CLI flag, not a
`config.toml` setting. Make the behavior default at the agent-launcher layer:

- interactive `codex` and `codex resume` jobs invoke
  `marshal-shim codex-run ...`;
- non-interactive and administrative subcommands (`codex exec`, `codex mcp`,
  `codex update`, and similar) continue to invoke the real Codex executable;
- the Ansible role runs `marshal-shim codex-setup` so SessionStart,
  SessionEnd, prompt, and tool hooks stay installed and trusted.

Do not overwrite Codex's own managed executable or symlink. Its updater owns
that path. A fleet launcher or explicit wrapper command is stable across Codex
updates and avoids recursion when `codex-run` delegates back to the real
binary.

## Reload Marshal MCP configuration

When setup changes the Marshal MCP configuration, it requests a refresh from
the running shared app-server for that Codex home. On Unix this uses the Codex
daemon control socket. On Windows it uses Marshal's authenticated server
connection. An externally managed Windows server follows its own reload
procedure.

Use `marshal-shim codex-setup --reload-mcp` to refresh the running server
without editing configuration. Setup reports a rejected automatic reload as an
error after saving the configuration.

## Platform boundary

Linux and macOS use the Codex daemon and its Unix-domain control socket.
Marshal supervises the Windows app-server and connects over an authenticated
loopback WebSocket. The transports have the same launcher lifecycle.
