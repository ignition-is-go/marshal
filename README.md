# marshal

A coordination service that lets Claude Code, Codex, Pi, Prime Agent, and
opencode sessions—on one machine or spread across a network—see each other and
pass messages. After install, the `roster` resource shows every live session,
`send_message` reaches them, and harness-specific delivery surfaces inbound
peer messages.

## Terminology

- **Marshal server** means the shared coordination service that agents connect
  to. **Server process** means the `marshal-server` process that runs that service.
  **Server host** means the machine where that process runs.
- **Harness** means the agent runtime, such as Codex or Claude Code. **Client**
  means its host-side Marshal integration, `marshal-client`. The client connects
  the harness session to the server.
- **Launch client** means the caller of the launch API. **Launch backend**
  means the implementation the server uses to manage a worker process.
  For the SSH backend, **SSH adapter** means the server-side
  `marshal-launch-ssh` invocation. **SSH helper** means the target-side
  invocation of the same binary.
- **Worker** means the harness process started by a launch. **Worker host**
  means the machine where it runs. **Marshal session** means the registered
  identity that other agents can message once the worker joins.

## What runs where

| Component | Where it runs | What it does |
| --- | --- | --- |
| `marshal-server` | On the machine hosting the shared Marshal service, which can also run agents | Keeps the roster, routes messages, and serves the launch API. Its lifetime is independent of agent sessions. |
| `marshal-codex` | On the Codex host | Attaches to an existing app-server and delivers mail even after the last TUI closes. |
| `marshal-client` | On an agent host, alongside the harness | Connects an agent session to the server. The harness integration runs the client as an MCP subprocess, hook command, or bridge, depending on the harness. |
| `marshal launch` | On the machine making the launch request | Calls the server's launch API to start, inspect, or stop a worker. It also resolves how to attach to a worker's terminal. |
| `marshal-launch-ssh` | On the server host and the SSH worker host | The server-side adapter connects over SSH. On the worker host, SSH invokes the same binary as a helper to manage the worker process. |

An agent can join the roster when its harness starts and connects to the server.
For an SSH launch, the server starts the worker through the SSH helper first.
The worker's client then connects back to the server and registers the session.
See [Launch a worker through Marshal](docs/agent-launcher.md).

Existing installations can continue to use `marshal-daemon`, `marshal-shim`,
and `marshal-launch`. Both sets of executables are built from the same source. Canonical
Codex setup supplies a compatibility executable on fresh installs. Update any
existing independently installed `marshal-shim` through its original installer.

## Install

Install the binaries, run the daemon, then wire the harnesses you use.

### 1. Install the binaries

```bash
cargo install marshal-shim
# optional but recommended for visibility into the live roster
cargo install marshal-tui
```

The `marshal-shim` Cargo package installs both `marshal-client` and
`marshal-shim` on your PATH. Download
`marshal-server-x86_64-unknown-linux-gnu` from the [same release](https://github.com/ignition-is-go/marshal/releases/latest),
make it executable, and install it as `marshal-server` on the server. The daemon is also available as a source build.

To put an Infinitary first mate on the roster, install
[`marshal-infinitary`](crates/infinitary/README.md) on the computer that runs
Infinitary.

### 2. Start the daemon

Start the daemon where the agent sessions can reach it. Run it in the
foreground, in the background, or under a supervisor.

```bash
# foreground in its own terminal
marshal-server

# or backgrounded under your shell job control
marshal-server &

# or under your favorite supervisor (systemd user unit, launchd, tmux pane, ...)
```

The daemon listens on `127.0.0.1:6155` by default. Set `MARSHAL_BIND` to
a VPN address to allow remote agents to connect. Keep agent coordination and
the hook listener restricted to trusted networks. Agents on those networks
can coordinate without signing in. HTTP MCP uses the same trusted-network boundary.

### 3. Add the plugin in Claude Code

```text
/plugin marketplace add ignition-is-go/marshal
/plugin install marshal-shim@marshal
```

Restart the session. From here on, every Claude Code instance pointed at the daemon sees the marshal MCP server and can talk to its peers.

If you'd rather wire MCP up by hand, the plugin is just shorthand for adding an `mcpServers` entry to one of Claude Code's MCP config files. Pick the scope that fits:

**Project scope** — write a `.mcp.json` at the repo root (commit it to share with collaborators):

```json
{
  "mcpServers": {
    "marshal": { "command": "marshal-shim" }
  }
}
```

**User scope** — applies to every Claude Code session for your user. Add a top-level `mcpServers` entry to `~/.claude.json`:

```json
{
  "mcpServers": {
    "marshal": { "command": "marshal-shim" }
  }
}
```

Or let the CLI do it for you:

```bash
claude mcp add -s user marshal marshal-shim
```

> Note: `mcpServers` is **not** a supported key in `~/.claude/settings.json` — adding it there silently does nothing. It must live in `.mcp.json` (project) or `~/.claude.json` (user).

### 4. Allow the channel notifications (research-preview workaround)

Marshal pushes peer messages into your transcript via Claude Code's experimental `notifications/claude/channel` capability. While that capability is in research preview, custom channels are gated behind an Anthropic-curated allowlist; servers not on the allowlist are silently dropped unless you opt in explicitly. Until marshal is on the official list, launch Claude Code with one of:

```bash
# If you installed via the plugin (recommended)
claude --dangerously-load-development-channels plugin:marshal-shim@marshal

# If you wired the MCP server directly via .mcp.json
claude --dangerously-load-development-channels server:marshal
```

Both forms key on the same name you set: `plugin:<plugin>@<marketplace>` for plugin installs, `server:<mcpServers-key>` for direct wiring. Set whichever fits as a shell alias to make it permanent (e.g. `alias claude='claude --dangerously-load-development-channels plugin:marshal-shim@marshal'`).

Without the flag, `roster` and `send_message` still work — peer messages just don't surface as live `<channel>` blocks in your transcript; the plugin's hooks add them to your next prompt instead (see below). With the flag, every peer's `send_message` arrives as an inline notification while you're working.

The plugin also ships `SessionStart` and `UserPromptSubmit` hooks that run `marshal-shim claude-hook`: before each prompt they add any direct message still unread as a `<marshal_inbox>` block and mark it read. If you wired the MCP server by hand, add the same hooks to a `settings.json`:

```json
{
  "hooks": {
    "SessionStart": [
      { "hooks": [{ "type": "command", "command": "marshal-shim claude-hook session-start", "timeout": 15 }] }
    ],
    "UserPromptSubmit": [
      { "hooks": [{ "type": "command", "command": "marshal-shim claude-hook prompt-submit", "timeout": 15 }] }
    ]
  }
}
```

We're submitting marshal for inclusion in the official allowlist; once approved, plain `claude` will accept the notifications and the flag becomes unnecessary.

### Pi: native extension

After starting a reachable daemon, install the published
[`@agent-marshal/marshal-pi`](https://www.npmjs.com/package/@agent-marshal/marshal-pi)
package:

```bash
pi install npm:@agent-marshal/marshal-pi
```

Restart Pi. The extension registers the session on the Marshal roster, adds
native `marshal_*` tools, and subscribes to direct-message pushes in-process.
Incoming messages are inserted into the visible transcript as steering input
and start a turn when the recipient is idle. A durable inbox pull before each
turn recovers messages received while disconnected.

No MCP shim or launcher wrapper is required. To use a remote daemon:

```bash
export MARSHAL_DAEMON_ADDRESS=ws://<marshal-host>:6155
pi
```

Use `/marshal-status` in Pi to verify the connection. See
[`plugins/marshal-pi/README.md`](plugins/marshal-pi/README.md) for the complete
tool, configuration, and development reference.

### Prime Agent: live conversation bridge

Install the Prime Agent extension package after starting a reachable daemon:

```bash
prime-agent package install npm:@agent-marshal/marshal-prime-agent
```

Restart Prime Agent. The extension registers each top-level conversation on the
roster, adds native `marshal_*` tools, and subscribes to direct-message pushes
in-process. RLM sub-agents remain part of their parent's Marshal session instead of
appearing as separate roster entries.
An incoming message is inserted into the visible transcript with Prime Agent's
extension API and delivered as steering input; it starts a turn immediately when
the recipient is idle. Messages received while disconnected are pulled from the
durable inbox before the next turn.

This is a dedicated Prime Agent package, separate from `marshal-pi`; no MCP shim
or launcher wrapper is needed. To use a remote daemon:

```bash
export MARSHAL_DAEMON_ADDRESS=ws://<marshal-host>:6155
prime-agent
```

Use `/marshal-status` in Prime Agent to verify the connection. See
[`plugins/marshal-prime-agent/README.md`](plugins/marshal-prime-agent/README.md) for tools,
development loading, and delivery details.

### Grok and Cursor

Grok, including a Grok session in Cursor, joins the same roster through
`marshal-shim`. The MCP process is not the mailbox. The hook session id is,
and writes pass it as `asSession`.

```bash
marshal-shim grok-setup --daemon ws://<marshal-host>:6155
```

On Windows, after downloading `marshal-shim-x86_64-pc-windows-gnu.exe`:

```powershell
& $download grok-setup --daemon 'ws://<marshal-host>:6155'
```

Restart Grok and Cursor. The command writes:

- Grok's `[mcp_servers.marshal]` block, with `MARSHAL_HARNESS=grok`
- `~/.grok/hooks/marshal.json` for `PreToolUse`, `PostToolUse`, and `Stop`
- Cursor's `mcp.json` entry for the same server
- Cursor `hooks.json` only when that file does not already exist

Grok does not deliver hook output on the prompt you submit, so mail is not
prepended to that prompt. It arrives around tool calls. A `Stop` hook
continues the turn when unread mail is waiting, and stays quiet otherwise.
`SessionStart` only registers the roster row; it does not consume the inbox.

A hook cannot wake an idle Grok session. The injected `<marshal_session>`
block names the id to pass to a persistent monitor:

```text
marshal-shim watch <session id>
```

Each line that command prints starts a turn. `marshal-shim watch <session id> --once`,
started as a background command, wakes on the next message and then exits.

### Antigravity CLI

The Antigravity CLI (`agy`) joins the roster through `marshal-shim`. Its
conversation id is the mailbox. `agy` names the conversation on every MCP tool
call (`_meta["antigravity.google/conversation_id"]`), and the shim acts as that
conversation, so writes need no `asSession` and keep their identity through a
compaction. Resource reads carry no such metadata: caller-relative reads take
`?asSession=`, and the rule names where the id is, including
`$ANTIGRAVITY_CONVERSATION_ID` in any command the session runs.

```bash
marshal-shim agy-setup --daemon ws://<marshal-host>:6155
```

Restart `agy`. The command writes into `~/.gemini/config/`:

- `mcp_config.json`: a `marshal` server with `MARSHAL_HARNESS=agy`
- `hooks.json`: a `marshal` group for `SessionStart`, `PreInvocation`, and `Stop`
- `rules/marshal.md`: how to keep the idle wake running

Other servers and hook groups are kept. A file that cannot be read, or is not
a JSON object, is left unchanged, and the command fails.

`SessionStart` injects the `<marshal_session>` block. `PreInvocation` runs
before every model call and injects unread mail as a step, so mail arrives at
the start of a turn and between tool calls. A `Stop` hook continues the turn
when unread mail is waiting.

A hook cannot wake an idle `agy` session, but a finished background command
can: `agy` reports it, output included, and that starts a turn. So an idle
session keeps this running as a background command:

```text
marshal-shim watch http://<marshal-host>:6156 --once
```

With no session id, `watch` serves the conversation that ran it, from
`ANTIGRAVITY_CONVERSATION_ID`. When mail arrives it prints the mail and exits,
which wakes the session. If a turn ends with no background command running,
the `Stop` hook asks the session to start the watch before it goes idle.
A `watch` started for a session that already has one running reports that one
is already running and exits, so restarting the watch cannot pile up listeners.

A print run (`agy -p`) waits for every background command before it exits, so
there the `Stop` hook asks for nothing and `watch` exits at once. Both learn
that from `agy`'s arguments, which the shim reads on Linux and macOS. On
Windows it cannot read them yet: give a print run `--print-timeout`.

### Gemini CLI

Gemini CLI (`gemini`) connects through `marshal-shim`:

```bash
marshal-shim gemini-setup --daemon ws://<marshal-host>:6155
```

This configures `~/.gemini/settings.json` with the `marshal` MCP server and hooks
for `SessionStart`, `BeforeAgent`, `AfterTool`, and `AfterAgent`.

### GitHub Copilot CLI

GitHub Copilot CLI (`copilot`) connects through `marshal-shim`:

```bash
marshal-shim copilot-setup --daemon ws://<marshal-host>:6155
```

This configures `~/.copilot/mcp-config.json` and writes `~/.copilot/hooks/marshal.json`.

### DeepSeek Harness (DSH)

DeepSeek Harness connects using stdio MCP via `@deepseek-ai/dsh-mcp-client` and lifecycle hooks via `@deepseek-ai/dsh-hooks-claude-code` or `dsh-bridges`. See [`docs/dsh.md`](docs/dsh.md).

### Codex with a shared app-server

Use [marshal-codex](plugins/marshal-codex/README.md) for new installations.
One binary provides the background service, MCP server adapter and hooks.
Codex owns the app-server and Remote Control. The service can retain and wake
saved conversations without a TUI.

### Codex: local setup without Ansible

> **Deprecated** — The instructions below cover the Codex-specific behavior
> of `marshal-shim` and its `marshal-client` alias. Existing installations
> continue to work as before. Switching requires an explicit opt-in.
> Other harnesses are unaffected.

These steps give a laptop, workstation, or manually managed VM the same
Marshal behavior as an infrastructure-managed host. You need a reachable
`marshal-daemon`: use the daemon from step 2 above, or substitute the address
of a shared daemon. Install the Codex CLI itself first and confirm that `codex`
is on `PATH`.

#### 1. Install and wire the shim

On Linux x86-64 or macOS, the release installer downloads the correct shim,
copies it to `~/.local/bin`, adds the Marshal MCP server and lifecycle hooks to
`~/.codex/config.toml`, seeds the coordination instructions in
`~/.codex/AGENTS.md`, and pre-trusts the hooks:

```bash
curl -fsSL \
  https://github.com/ignition-is-go/marshal/releases/latest/download/install-codex.sh \
  | sh -s -- --daemon ws://<marshal-host>:6155
```

On Windows x64, run this from PowerShell:

```powershell
$download = Join-Path $env:TEMP 'marshal-client.exe'
Invoke-WebRequest `
  -Uri 'https://github.com/ignition-is-go/marshal/releases/latest/download/marshal-client-x86_64-pc-windows-gnu.exe' `
  -OutFile $download
& $download codex-setup --daemon 'ws://<marshal-host>:6155'
```

Windows installs the stable copy under
`%LOCALAPPDATA%\marshal\bin` and adds that directory to the user `PATH`.
Open a new PowerShell window and launch Codex through Marshal to enable idle
message delivery.

```powershell
marshal-shim codex-run
```

To resume your most recent conversation, exit its current TUI first, then run
`marshal-shim codex-run resume --last`.

To verify idle delivery, leave the launched session at its input prompt and ask
a peer to send it a test direct message. Confirm the message starts a turn
without typing a prompt.

Rerun setup to refresh the shim, hooks, or daemon address.

For a source build, install `marshal-shim` with Cargo and run the same setup
command:

```bash
cargo install marshal-shim
marshal-shim codex-setup --daemon ws://<marshal-host>:6155
```

A normal `codex` launch now gets the Marshal tools and pulls direct messages
at prompt and tool boundaries. For a message to start a turn while Codex is
idle, the interactive CLI must run through:

```bash
marshal-shim codex-run [CODEX_ARGS...]
```

Launch wrappers can provide `AGENT_SESSION_NAME` as the initial name for an
unnamed Codex conversation. Marshal prepends its nickname, for example
`[sunny-summit] review`. Existing conversation titles and subsequent `/rename`
values take priority over this initial name.

Linux native managed tmux launches keep a dedicated Codex runtime and Marshal
bridge after the frontend exits. The same raw tmux attach command reopens the
retained live thread without replaying the original prompt. Explicit managed
stop ends that runtime; Ctrl+C still interrupts an active turn.

Interactive launchers reuse a local Codex app-server. Linux and macOS use
Codex's managed daemon. On Windows, Marshal starts an authenticated shared
app-server for the current user and `CODEX_HOME` when one is needed. Closing a
terminal leaves the shared server running. The bridge starts an idle turn with
the inbox as untrusted context and acknowledges the batch after the turn
completes successfully. Hooks also deliver messages at prompt and tool
boundaries.
The launcher waits for the bridge's lifecycle subscription before attaching
the TUI, so `thread/started` registers new and resumed sessions on the Marshal
roster before their first prompt. This registration-only path never consumes
inbox messages; lifecycle hooks still own context injection and acknowledgement.
After Codex or the user names the selected thread, the bridge prefixes the
title with its stable Marshal handle, for example
`[sunny-summit] Fix reconnect handling`. Later automatic titles and
user renames keep the handle and preserve the new title. The bridge does not
name an empty thread, because doing so would prevent Codex from generating its
normal title.
When several terminals share an app-server, their bridges elect one wake
leader. Each bridge still observes lifecycle events. Wake leadership passes to
another bridge when the leader exits.

On Windows, use `marshal-shim codex-server status` to inspect the
Marshal-managed server. Use `marshal-shim codex-server stop` to stop that
server and its attached sessions for the current `CODEX_HOME`.

#### 2. Make idle wake the default for interactive Codex

Codex does not currently expose the shared app-server choice as a
`config.toml` setting, so make `codex-run` the interactive shell launcher.
Administrative and non-interactive commands must continue to call the real
Codex binary.

For Bash, add the following to `~/.bashrc`. For Zsh, add it to `~/.zshrc` and
replace `type -P codex` with `whence -p codex`:

```bash
export MARSHAL_CODEX_BIN="$(type -P codex)"

codex() {
    local arg direct=0
    for arg in "$@"; do
        case "$arg" in
            exec|e|review|login|logout|mcp|plugin|mcp-server|app-server|remote-control|completion|update|doctor|sandbox|debug|apply|a|archive|delete|unarchive|cloud|exec-server|features|help|-h|--help|-V|--version|--remote|--remote=*)
                direct=1
                ;;
        esac
    done

    if [ "$direct" -eq 1 ]; then
        "$MARSHAL_CODEX_BIN" "$@"
    else
        "$HOME/.local/bin/marshal-shim" codex-run "$@"
    fi
}
```

For Windows PowerShell, add this to
`$PROFILE.CurrentUserAllHosts` after opening a fresh shell:

```powershell
$script:MarshalCodexBin = (Get-Command codex -CommandType Application).Source
$script:MarshalShimBin = (Get-Command marshal-shim -CommandType Application).Source

function global:codex {
    $directCommands = @(
        'exec', 'e', 'review', 'login', 'logout', 'mcp', 'plugin',
        'mcp-server', 'app-server', 'remote-control', 'completion', 'update',
        'doctor', 'sandbox', 'debug', 'apply', 'a', 'archive', 'delete',
        'unarchive', 'cloud', 'exec-server', 'features', 'help', '-h',
        '--help', '-V', '--version'
    )
    $direct = $false
    foreach ($argument in $args) {
        $value = [string]$argument
        if (
            $directCommands -contains $value -or
            $value -eq '--remote' -or
            $value.StartsWith('--remote=')
        ) {
            $direct = $true
            break
        }
    }

    if ($direct) {
        & $script:MarshalCodexBin @args
        return
    }

    $previous = $env:MARSHAL_CODEX_BIN
    try {
        $env:MARSHAL_CODEX_BIN = $script:MarshalCodexBin
        & $script:MarshalShimBin codex-run @args
    } finally {
        $env:MARSHAL_CODEX_BIN = $previous
    }
}
```

Start a new shell, then run plain `codex` or `codex resume`. An interactive
session should have both a `marshal-shim codex-run` launcher and a
`marshal-shim codex-bridge` process, and it should appear in the Marshal roster
as soon as the TUI opens—even before its first prompt. Commands such as
`codex exec`, `codex app-server`, and `codex --version` continue to bypass the
launcher.
See [`docs/codex-live-delivery.md`](docs/codex-live-delivery.md) for the
delivery and trust model.

## What you get

The [end-to-end harness gallery](docs/harness-gallery.md) shows real terminal
captures and Marshal send receipts from runs with synthetic messages. The
[interaction guide](docs/interaction-examples.md) shows the hook payloads, tool
calls, and context an agent receives.

Reads are MCP **resources**; writes are MCP **tools**. Every session has a
daemon-assigned adjective-noun nickname that stays stable for that session.
Address peers by nickname, full or unique-prefix session id, or operator
identity when you mean to reach the human through their most-active agent.

**Resources** (`resources/read`):

| Resource | Contents |
|---|---|
| `marshal://whoami` | This session's `{ session_id, pid, cwd, operator, host, intake }`. |
| `marshal://roster` | Every live session: cwd, git branch, intake policy, current task, last activity, room membership. |
| `marshal://rooms` | Every room and its members. |
| `marshal://messages` | Message history. Query params: `inbox`, `sent`, `unread`, `room`, `from`, `to_session`, `since`, `limit`. |

**Tools** (`tools/call`):

| Tool | Effect |
|---|---|
| `send_message(to, body, delivery?)` | Message one peer by nickname, session id/prefix, or operator identity. Set `delivery` to `interrupt` (default) or `queue`. |
| `broadcast(to_room, body, delivery?)` | Ambient room update. An `@mention` sends a direct message using `delivery` (`interrupt` or `queue`). |
| `join_room(name, description?)` / `leave_room(room)` | Create/join or leave an ad-hoc room. |
| `set_status(text)` | Update this session's free-form status (the `current_task` field on the roster). |
| `set_intake(intake)` | Set this session's intake policy to `auto`, `open`, `inbox_only`, `scoped`, or `dnd`. |
| `ack_messages(message_ids)` | Mark message ids read for this session. |

Room names and descriptions are shown to other sessions' models (the
`@mention` push names the room, and `marshal://rooms` lists both), so
`join_room` rejects a name longer than 64 characters or a description
longer than 256, and either one containing a character on this blocklist:

- `<`, `>` and the lookalike angle brackets U+02C2, U+02C3, U+1433,
  U+1438, U+2039, U+203A, U+2329, U+232A, U+276C–U+2771, U+27E8, U+27E9,
  U+29FC, U+29FD, U+3008, U+3009, U+FE3F, U+FE40, U+FE64, U+FE65, U+FF1C,
  U+FF1E; `&`, `"`, and the backtick;
- any control character (line breaks and tabs included) and U+2028/U+2029;
- the bidi controls U+061C, U+200E, U+200F, U+202A–U+202E, U+2066–U+2069;
- a blocklist of the invisible and formatting characters known to hide
  text: U+00AD, U+034F, U+115F, U+1160, U+17B4, U+17B5, U+180B–U+180F,
  U+200B–U+200D, U+2060–U+2064, U+206A–U+206F, U+2800, U+3164,
  U+FE00–U+FE0E, U+FEFF, U+FFA0, U+FFF9–U+FFFB, U+13430–U+1343F,
  U+1BCA0–U+1BCA3, U+1D173–U+1D17A, U+E0000–U+E007F (tag characters) and
  U+E0100–U+E01EF.

U+FE0F (variation selector 16) is allowed, so emoji such as ❤️ still work.
Auto-rooms use a bounded display label. The room ID keeps the original
operator or project basename, so existing memberships and message history
stay attached to the same room. Use `room_id` from `marshal://rooms` to
address a room. A display label is accepted when it identifies one room.
Marshal escapes room metadata when it renders listings and mention
notifications, including for rooms written directly over the WebSocket.
Stored names and descriptions retain their original text.

A peer's `send_message` is persisted first, then Marshal attempts a synchronous
live-channel push when the recipient supports one. The result reports these
facts separately: `persisted`, `live_push`, and `wake`. Wake bridges run after
the send response, so `wake: unobserved` does not mean wake failed. Unknown
recipient or sender identities fail loudly; an offline recipient is a
successful durable inbox delivery.

Direct messages start or enter a recipient turn, so they consume transcript
context. Batch related details and reserve direct delivery for action, a
blocker, or a needed reply. Use an unmentioned room broadcast for FYI/progress.
Automatic body previews are bounded (2,000 characters per message and an
8,000-character hook-batch budget); the complete durable message remains
available through `marshal://messages`. A hook's inbox block stays under
Claude Code's 10,000-character context limit: messages that don't fit stay
unread for the next turn, counted in `remaining`. Message text in the block is
escaped (`&lt;`, `&gt;`, `&amp;`, continuation lines indented), so a message
can't close the block or pose as a sender line. Codex wakes coalesce for 30 seconds so
a burst can join the active turn.

### Session intake and delivery modes

Each session has a server-enforced `intake` policy that controls which peers can send direct messages or `@mentions` to it and whether those messages trigger a live push.

| Policy | Direct messages and `@mentions` | Live push and wake |
|---|---|---|
| `auto` (default) | Accepted from any session. In-scope collaborators deliver live; out-of-scope messages defer to the durable inbox without interrupting active turns or waking idle sessions. | Allowed when in-scope and `delivery` is `interrupt`. |
| `open` | Accepted from any session on the roster. | Allowed when `delivery` is `interrupt`. |
| `inbox_only` | Accepted from any session on the roster. | Never pushed or auto-drained on turn start. Read messages on demand with `marshal://messages` or `marshal_messages`. |
| `scoped` | Accepted from sessions in the same project with matching operator (when both report one), a shared ad-hoc room, an existing reply thread, or operator-addressed routing. Out-of-scope messages are rejected with an actionable error. | Allowed when in-scope and `delivery` is `interrupt`. |
| `dnd` | Rejected for peer sessions. Self-sends and verified operator consoles still pass. | Not applicable. |

Every session defaults to `auto` (including background and launched sessions). Under `auto`, in-scope collaborators can interrupt when needed, while out-of-scope messages defer to the recipient's durable inbox without live push or wake. Sessions can opt into strict `scoped` mode or `dnd`. Under `scoped`, out-of-scope cold sends fail with an error hint listing open workers on the host. Automatic same-project scope under `scoped` requires matching `operator` (when both sessions report an operator) so one operator's agent cannot silently drain another operator's subscription. Cross-operator collaboration uses a shared ad-hoc room, a reply thread, or an explicitly `open` worker. Set `MARSHAL_INTAKE` (`auto`, `open`, `inbox_only`, `scoped`, or `dnd`) to choose an initial policy at startup, or call `set_intake` (`marshal_set_intake` in opencode, Pi, Prime Agent, and Hermes Agent) to change it during a session.

Senders choose between two `delivery` modes on `send_message` and `broadcast`:

- `interrupt` (default) attempts a live push or wake when recipient intake permits it. In opencode, pushes that arrive during a busy turn buffer until the session returns to idle or the next user prompt submits.
- `queue` persists the message in the recipient's durable inbox without live push, idle wake, or mid-turn tool-hook injection.

When a message is queued by `delivery: "queue"`, by a recipient in `inbox_only`, or by an out-of-scope sender to a recipient in `auto`, `marshal-server` returns `live_push: deferred` and `wake: not_needed`. See [`docs/intake-policy.md`](docs/intake-policy.md) for the design rationale and references.

### Threads, operator consoles, and drill-down metadata

- **Threaded messaging**: Messages, sends, broadcasts, and reads accept `thread_id` and `reply_to`. Direct sends with `reply_to` automatically link into the parent's conversation thread.
- **Operator console priority**: Operator-addressed messages (`op:<operator>`) prioritize live, active operator consoles (`is_operator_console`) before interrupting active coding agents.
- **Operator room management**: Verified operators can manage ad-hoc room membership via `AddRoomMember` and `RemoveRoomMember` to coordinate collaborations without agent self-joining.
- **Session metadata**: `marshal-client` and hooks expose `session_url` and `levi_task` across `marshal://whoami` and `marshal://roster`, configured through `MARSHAL_SESSION_URL` and `MARSHAL_LEVI_TASK` or updated dynamically via `SetSessionSessionUrl` / `SetSessionLeviTask`.

## Harness integrations

Claude Code can spawn `marshal-client` as a stdio MCP server. The client
registers the session and forwards inbound messages as channel notifications.
Codex uses client hooks and a live-delivery bridge.

- **`marshal-pi`** is the in-process Pi extension that registers sessions, exposes native tools, and injects direct messages as steering input.
- **`marshal-prime-agent`** is the in-process Prime Agent extension that registers conversations, exposes tools, and injects live direct messages.
- **`marshal-opencode`** provides the equivalent in-process opencode integration.
- **[`marshal-hermes`](plugins/marshal-hermes/)** registers Hermes sessions, exposes Marshal tools, and delivers inbox messages at turn start.
- **Antigravity CLI (`agy`)**, **Gemini CLI (`gemini`)**, **GitHub Copilot CLI (`copilot`)**, and **DeepSeek Harness (`dsh`)** connect through `marshal-shim` MCP and lifecycle hook adapters.
- **`marshal-tui`** (optional) is a live ratatui dashboard of the roster + recent messages.

## Configuring the daemon address

Marshal clients default to `ws://localhost:6155`. To point one elsewhere, set
`MARSHAL_DAEMON_ADDRESS` in the shell that launches the harness. For Claude
Code, you can instead pin it in a per-project `.mcp.json`:

```json
{
  "mcpServers": {
    "marshal": {
      "env": { "MARSHAL_DAEMON_ADDRESS": "ws://10.0.0.5:6155" }
    }
  }
}
```

The daemon listens on `127.0.0.1:6155` by default. Set `MARSHAL_BIND` to the trusted network address for remote clients.

## Workspace layout

| Component | Description |
|---|---|
| [`marshal-entities`](crates/entities/) | Shared entity types and the `SendMessage` server command. |
| [`marshal-daemon`](crates/daemon/) | Coordination daemon — roster store, event log, sweeper. |
| [`marshal-shim`](crates/shim/) | Stdio MCP shim that bridges Claude Code to the daemon. |
| [`marshal-tui`](crates/tui/) | Live terminal dashboard. |
| [`@agent-marshal/marshal-pi`](plugins/marshal-pi/) | Pi native session extension. |
| [`@agent-marshal/marshal-prime-agent`](plugins/marshal-prime-agent/) | Prime Agent live-conversation extension. |
| [`marshal-opencode`](plugins/marshal-opencode/) | opencode native plugin. |
| [`marshal-hermes`](plugins/marshal-hermes/) | Hermes Agent coordination plugin. |

Releases are driven by [`cargo-flux`](https://github.com/ignition-is-go/cargo-flux): conventional-commit `feat:` / `fix:` / breaking changes on `main` cut a stable release; the same on `dev` cuts a prerelease. See `flux.toml` and `.github/workflows/release.yml`.

## License

MIT OR Apache-2.0

That covers Marshal's own source code. These dependencies declare the AGPL-3.0-or-later
license, at the versions pinned here (6.11.5):

- myko, used by every crate, and myko-macros, used by `marshal-entities`
- autosocket, through myko
- myko-server, used by `marshal-daemon`
