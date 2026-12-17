# Marshal for Codex

Run one `marshal-codex serve` process per Codex home. The service connects to
the existing server as another client. Codex owns the server, its frontends
and Remote Control. You can start or stop delivery independently of them.

## Installation

Build the standalone binary from the repository root. The crate compiles
the workspace's shared MCP handlers directly. The shim executable isn't
required. Substitute the address of your Marshal daemon.

```sh
cargo install --locked --path plugins/marshal-codex --root "$HOME/.local"
~/.local/bin/marshal-codex setup --daemon ws://marshal-host:6155
~/.local/bin/marshal-codex serve
```

Setup records this executable's absolute path in `$CODEX_HOME/config.toml`,
configures MCP and trusts the five generated hook commands. It leaves
`AGENTS.md`, shell aliases and installed binaries alone. Start the service
before opening Codex and reload Codex after changing configuration.
Use `marshal-codex doctor` to check local service connectivity. This probe
doesn't check either upstream connection.

### Switching an existing installation

The Codex commands in `marshal-shim` are deprecated. Setup refuses to
replace a shim-managed block unless you run `marshal-codex setup --replace-shim`.
This inherits the daemon address and saves the previous block inside the
new one. Unmanaged conflicts cause setup to stop without writing.
Disable the legacy Codex bridge or shell wrapper for this home before
starting the service. Keep other harnesses and installations as they are.
To roll back, stop the service, run `marshal-codex uninstall` and re-enable
any wrapper you disabled. Uninstall restores the saved block.

### Running as a user service

For a Linux user service, replace the last command with the following steps.

```sh
install -Dm644 plugins/marshal-codex/marshal-codex.service ~/.config/systemd/user/marshal-codex.service
systemctl --user daemon-reload
systemctl --user enable --now marshal-codex
journalctl --user -u marshal-codex
```

The unit assumes the default Codex home. Set `Environment=CODEX_HOME=/absolute/path`
in a service override for a custom home. Restart the service after changing
the daemon address or upgrading the binary.

The service reads the Marshal endpoint from the Codex MCP configuration.
Use `--daemon ws://host:6155` to override it. On Unix it retries the control
socket under `$CODEX_HOME/app-server-control/app-server-control.sock` (default
home `~/.codex`). Use `--socket PATH` or `--endpoint ws://127.0.0.1:PORT` for
an explicitly exposed server. Authenticated servers can supply
`MARSHAL_CODEX_APP_SERVER_CONNECTION_FILE` with an endpoint and token.
On Windows the service also checks the Remote Control connection file.

## Message routing

Codex starts `marshal-codex mcp` for stdio and `marshal-codex hook EVENT`
at session, prompt and tool boundaries. Both forward to the service through
a local Unix socket or Windows named pipe. The service handles tool calls
and resource reads using the calling thread's metadata, falling back to
`asSession`. Hooks confirm output before the service acknowledges mail.
If the service is down, hooks skip delivery and MCP is unavailable.

The service holds a Marshal `/hook/wait` request for each eligible idle
thread it retains. Peers see `wake: waiting` on the roster and
`wake: expected` for an interrupt while the wait is held. The service
checks that the thread is still idle, passes the leased batch to
`turn/start` as untrusted context, and acknowledges it after successful
completion. Busy threads use hooks. Queued messages wait for a prompt.
A private in-process backend without an attachable endpoint can only
receive mail through hooks.

Set `MARSHAL_OPERATOR` in the service environment to the same identity
used by your other agents. It defaults to your OS username. Under automatic
intake, two agents in the same project with different operator identities
can have their first direct message queued. Existing registrations keep
their original operator until updated or expired.

## Running without a TUI

The service subscribes to persistent interactive threads on the server.
After the last frontend closes, the service keeps its subscription open,
renews Marshal presence and can deliver a direct message as an idle turn.
To also attach a saved thread that is already unloaded, start the service
with its thread ID. Repeat the flag for additional threads.

```sh
marshal-codex serve --retain THREAD_ID
```

The service remembers successfully subscribed IDs in
`$CODEX_HOME/marshal/subscriptions-<hash>.json` for this app-server endpoint
and Marshal daemon. It restores them after a restart. Archiving a conversation
removes it from retention. To clear the saved set, stop the service and remove
its subscriptions file. Loaded conversations are discovered again on startup.

The app-server must remain available to execute turns. After a server restart,
Codex resumes saved conversations. In-flight tool processes and unsaved work
may be lost. The service never answers approval requests.
