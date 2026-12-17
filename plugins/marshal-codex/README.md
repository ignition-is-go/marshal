# Marshal for Codex

Run one `marshal-codex` process per Codex app-server. The service connects to
the existing server as another client. Codex owns the server, its frontends
and Remote Control. You can start or stop delivery independently of them.

Install both binaries from the repository root and wire the hooks and MCP
server once. Substitute your Marshal daemon address.

```sh
cargo install --locked --path crates/shim --root "$HOME/.local"
cargo install --locked --path plugins/marshal-codex --root "$HOME/.local"
~/.local/bin/marshal-client codex-setup --daemon ws://marshal-host:6155
~/.local/bin/marshal-codex
```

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

Remove shell wrappers that force `codex --remote` or start a separate server.
Open Codex normally. A direct message to an idle loaded thread should start
one turn in that same conversation. A frontend with a private in-process
backend has no attachable socket and still receives mail through hooks.
See the [delivery protocol](../../docs/codex-live-delivery.md) for managed
tmux launches and diagnostics.

## Running without a TUI

The service subscribes to persistent interactive threads on the server.
After the last frontend closes, the service keeps its subscription open,
renews Marshal presence and can deliver a direct message as an idle turn.
To also attach a saved thread that is already unloaded, start the service
with its thread ID. Repeat the flag for additional threads.

```sh
marshal-codex --retain THREAD_ID
```

The service remembers successfully subscribed IDs in
`$CODEX_HOME/marshal/subscriptions-<hash>.json` for this app-server endpoint
and Marshal daemon. It restores them after a restart. Archiving a conversation
removes it from retention. To clear the saved set, stop the service and remove
its subscriptions file. Loaded conversations are discovered again on startup.

The app-server must remain available to execute turns. After a server restart,
Codex resumes saved conversations. In-flight tool processes and unsaved work
may be lost. The service never answers approval requests.
