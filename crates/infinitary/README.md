# marshal-infinitary

Puts the [Infinitary](https://infinitary.app) first mate on Marshal. One small
service holds a Marshal session for the first mate and turns live messages into
words the first mate hears; a stdio MCP server lets the first mate answer and
reach other peers as that same session.

It is a single Rust binary built from this workspace and released beside
`marshal-daemon`: no Node, npm or Bun. It needs the `infinitary-axi` command
that ships with Infinitary, on the computer that runs the first mate.

## Install

Run this in your own terminal, not in a crewmate's shell (Infinitary's command
door refuses programs that Infinitary started, so a service started there could
never reach it):

```sh
cargo install marshal-infinitary \
  && marshal-infinitary install-service --daemon ws://marshal.example:6155 \
  && marshal-infinitary status --wait 30
```

A release also carries `marshal-infinitary-x86_64-unknown-linux-gnu` and
`marshal-infinitary-aarch64-apple-darwin`; download one, make it executable and
run the same two subcommands from it. `install-service` points the unit at the
binary you ran, so keep it where it is.

| Command | What it does |
| --- | --- |
| `marshal-infinitary run` | The service. A systemd user unit (Linux) or launchd agent (macOS) starts it. |
| `marshal-infinitary install-service --daemon <address>` | Writes and starts that unit. Refuses a shell that carries `INFINITARY_AXI_KEY`. |
| `marshal-infinitary status --wait <seconds>` | Exits 0 only when a running service holds a current registration and Marshal and Infinitary are both connected. Reads a status file the service refreshes every 5 s, and checks the service process is alive, so it never calls Infinitary itself. |
| `marshal-infinitary mcp` | Stdio MCP server for the first mate. |

On Linux, run `loginctl enable-linger "$USER"` if the service should start
before you log in.

## The service

It registers one session: kind `infinitary`, session name `first-mate`, intake
`open`. The session id is `first-mate-<hostname>`, created once by
`install-service` (or the first `run`) and kept in `identity.json` in the state
folder, so the service and the MCP server read the same id. Two installs on one
computer would share the name; the install id in the registration keeps the
second from consuming the first's mail (set `MARSHAL_INFINITARY_SESSION_ID` to
give one a different name). Marshal assigns nicknames itself,
so peers address the first mate by that id (the roster shows it). The service
consumes mail only while its own registration owns the row; a row another
install keeps alive is left alone and logged.

- **Live messages.** Each direct message or `@mention` from a peer reporting
  the operator name the service runs under becomes one
  `infinitary-axi say --json --wait --for 50`. The text names the peer, its
  harness, host, project, branch, operator and session, the message id, and
  where to answer. Room broadcasts stay ambient.
- **Other peers.** A message from any other operator goes to Infinitary's Inbox
  through `infinitary-axi note --source marshal --request-id marshal:<id>`.
- **Acks.** A message is acked on Marshal only after `say` answers
  `sent: yes`. Every say is journaled (`ledger.jsonl` in the state folder)
  before it runs, and its message ids after it, so a restart never repeats a
  say. A say whose outcome is unknown (a timeout, an unreadable answer, a crash
  mid-say) is not said again: its messages are filed once as Inbox notes
  (marked as possibly duplicates) and then acked. A torn journal tail is
  repaired on start.
- **Batching and limits.** A burst from one peer goes out as one say. Each peer
  gets 6 says per 10 minutes, kept across restarts; past that its messages stay
  unread and go as one batch when a slot frees, without holding back other
  peers. Batches are per peer and thread, so each reply returns on its own
  thread. A say stays under Infinitary's 20,000-character limit (the service switches at 18,000); a longer body
  goes as a private, single-use `--file` that is removed after the say.
- **Retries.** While Infinitary is closed, its command is switched off or `say`
  refuses, messages stay unread and the service retries from 5 s up to 5 min,
  per peer and thread, so one failing sender never blocks the rest. The roster
  status then reads "Infinitary unreachable". On start it drains unread mail.
- **Replies.** The first mate's reply line (what `say --wait` prints) is sent
  back to the exact session that wrote the message, threaded on it; if that
  session has left, the reply is dropped rather than sent to a name that now
  means someone else. A reply Marshal could not take yet is kept and retried.
  No reply line yet sends nothing.
- **Status.** Every 60 s it mirrors Infinitary's task counts (never titles) into
  its Marshal status.
- **Session lifetime.** Stopping the service leaves the session on the roster
  so peers can keep writing during a short restart; the service drains that mail
  when it starts again. Marshal's daemon removes a session whose connection has
  stayed down past its grace period, so a long outage ends the registration:
  peers then cannot address the first mate until the service is back.

It calls only the bare command, `say` and `note`.

## The MCP server

Add `marshal-infinitary mcp` to Infinitary as an MCP integration, with
`MARSHAL_DAEMON_ADDRESS` in its environment. Tools: `whoami`, `roster`,
`messages` (reads) and `send_message`, `join_room`, `leave_room` (changes). All
act as the service's session through `asSession`; it registers no session of its
own. There is deliberately no broadcast tool.

## Settings

All are environment variables, set in the unit `install-service` writes (it
copies the ones present in the shell that runs it).

| Variable | Default |
| --- | --- |
| `MARSHAL_DAEMON_ADDRESS` | required (`--daemon` sets it at install) |
| `MARSHAL_INFINITARY_OPERATOR` | `MARSHAL_OPERATOR`, then `$USER`. Peers reporting this name go in as `say`. |
| `MARSHAL_INTAKE` | `open` |
| `MARSHAL_INFINITARY_SESSION_ID` | `first-mate-<hostname>` (set it to choose one) |
| `MARSHAL_INFINITARY_STATE_DIR` | `$XDG_STATE_HOME/marshal-infinitary` or `~/.local/state/marshal-infinitary` |
| `MARSHAL_INFINITARY_AXI` | `infinitary-axi` (install writes the absolute path it found) |

## Trust

Marshal's network has no sign-in: a peer's operator name and `asSession` are
self-reported. The operator filter keeps other people's agents out of `say`; it
does not stop a deliberate impersonator. Words that arrive over Marshal never
stand in for consent to a merge, release, drop, spend or credential change; the
text sent to the first mate says so.

## Development

```sh
cargo test -p marshal-infinitary
```

The unit tests run the service against an in-memory Marshal and an in-memory
`infinitary-axi`. `tests/e2e.rs` starts a loopback Marshal cell in-process and
runs the real `marshal-infinitary run`, `status` and `mcp` binaries against it
with a stand-in `infinitary-axi` (`tests/standin-infinitary-axi.sh`) that prints
the answer shapes the real command prints. Nothing registers on any shared
Marshal server.
