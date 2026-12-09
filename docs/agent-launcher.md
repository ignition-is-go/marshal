# Launch a worker through Marshal

`marshal launch` sends a request to the shared `marshal-server`. The server
keeps the launch record and asks the backend to start the worker. The worker's
harness uses the Marshal client to register with the server, which can then deliver
the first task to that session. See [Marshal terminology](../README.md#terminology) and
[what runs where](../README.md#what-runs-where).

```text
marshal launch tmux codex --cwd ~/work/app --task "Run the failing test"
marshal launch ssh claude --cwd /home/agent/app --task "Run the failing test" -- --host build-03
marshal launch get launch-<uuid>
marshal launch list
marshal launch stop launch-<uuid>
```

The tmux backend starts the worker on the server host. For an SSH launch, the
daemon runs `marshal-launch-ssh` as an adapter. The adapter uses the server
service account's SSH access to invoke the worker-side helper. The helper starts
a detached session using tmux. SSH carries process
operations to the worker host. The worker's client connects back to the server
over the advertised Marshal endpoints for registration and messaging.
Install the same version of `marshal-launch-ssh` on the server's PATH
and on each target's login PATH. Set up the repo, harness login, and
Marshal wiring on the target. SSH accepts `--oauth-token-file`
after `--` when Claude needs to read a login token from a target file.
Use `--daemon http://host:6156` or `MARSHAL_LAUNCH_API` to point the CLI
at the launch API. A WebSocket URL selects the hook port of the
same host. Configure `MARSHAL_LAUNCH_ADDRESS` on the server to advertise the
WebSocket URL workers can reach and `MARSHAL_BASE_URL` for a custom hook URL.

On macOS, Local Network privacy can prevent processes launched by an SSH
tmux server from joining. Use a tmux server started from the desktop session
if the host requires it.

## Service API

POST JSON to the daemon's existing HTTP listener. The service uses the
listener's existing trust model.

| Path | Request | Response |
| --- | --- | --- |
| `/launch/v1/start` | Launch ID, backend, typed intent, display name, preflight choice, join timeout, optional first task | Launch record |
| `/launch/v1/get` | `{"launch_id":"launch-…"}` | Launch record with backend status and any observed task acknowledgment |
| `/launch/v1/list` | `{}` | Launch records with their last recorded process state |
| `/launch/v1/providers` | `{}` | Names of configured managed providers |
| `/launch/v1/stop` | `{"launch_id":"launch-…"}` | Launch record |

```json
{
  "launch_id": "launch-068e59ab16294023a4da6dd283b3deaa",
  "backend": "ssh",
  "name": "test-fix",
  "intent": {
    "kind": "process", "harness": "claude", "cwd": "/home/agent/app",
    "options": ["--host", "build-03"]
  },
  "check": true,
  "timeout_secs": 60,
  "first_task": "Run the failing test"
}
```

The caller generates a fresh `launch-` ID followed by 32 lowercase UUIDv4 hex digits
before submitting. The CLI prints the ID before sending its request. Repeat
the same request with the same ID to recover an interrupted launch. The CLI's
`--id` option sets the ID for that retry. A different request with the same
ID is rejected.

Before invoking the backend, the daemon stores the immutable request and its
recovery handle. It makes at most one start attempt per ID. When a start
response is lost, the backend can inspect that handle and recover metadata for
a still-running worker. A launch that is absent or whose state is unknown
retains its record. To start a replacement, use a fresh launch ID after
resolving the original attempt. Stop is idempotent. An uncertain stop can be
retried by the same ID. If the daemon disconnects during stop, retry
the stop request after reconnecting.

Records live in the daemon's `MARSHAL_LAUNCH_STATE` directory. The defaults are
`$MARSHAL_STATE_DIR/launches`, `$XDG_STATE_HOME/marshal/launches`, then
`~/.local/state/marshal/launches`. Use
a persistent directory where launches should survive daemon restart. One
daemon owns each launch state directory.

Process state, roster registration, and task state are separate fields in
the response. A task can be pending, delivery uncertain, stored, or
acknowledged. Acknowledged means the session's inbox reported delivery.
A launch correlation ID is not a credential.
For Codex, the launch and its tasks remain bound to the initial conversation.
If the same TUI successfully starts or resumes another conversation, app-server
recovery resumes that last confirmed conversation without replaying the original
prompt. It does not move the launch's tasks to the later conversation.
On Linux, native managed Codex tmux launches keep a dedicated app-server,
Marshal bridge, and retained live threads after `/exit` or Ctrl+D closes the
frontend. The same raw tmux attach command opens a replacement frontend on the
last confirmed retained thread. It does not replay the original prompt or
images. Ctrl+C still interrupts the active turn. `marshal-launch stop` ends the
owned runtime. An ordinary `codex-run` outside a validated managed tmux pane
keeps its existing exit cleanup. This runtime lifetime does not survive a host
reboot or continue tools owned by an exited frontend.
Marshal records the first task's stable message ID before sending it to
the exact joined session. If a restart interrupts that send, Marshal
recovers the task state from any surviving message or inbox receipt.
Without a receipt, the task remains `delivery_uncertain` and Marshal
skips redispatch on retry. The session may already have received it.

## Launch backends

The Rust trait is `LaunchBackend`. Built-in tmux implements it directly.
Marshal runs external backends as `marshal-launch-<name> <verb>` on the
daemon's PATH. The subprocess receives one JSON object on stdin and returns
one on stdout. Diagnostics go to stderr. Each stream is capped at 1 MiB.
The following is wire version 3.

- `check` examines the target without starting a worker.
- `recover` derives the stable backend handle for a request before startup.
- `launch` starts the worker and returns the same handle.
- `inspect` optionally observes a live worker and returns `{"version":3,"launched":{…}}`
  or `{"version":3,"launched":null}`.
- `status` and `stop` take the handle. Status can report running, absent, or
  unknown in the `running` field as `true`, `false`, or `null`. A successful
  stop returns `{"version":3,"state":"stopped"}` or `{"version":3,"state":"gone"}`.

**`launch`** — request:

```json
{
  "version": 3,
  "name": "claude-app",
  "launch_id": "launch-6f1c",
  "marshal_version": "0.60.5",
  "context": {
    "daemon_address": "ws://marshal.mesh:6155",
    "hook_base": null
  },
  "intent": {
    "kind": "process",
    "harness": "claude",
    "argv": ["claude"],
    "cwd": "~/work/app",
    "env": {"MARSHAL_AGENT_ID":"launch-6f1c"},
    "options": ["--host", "build-03"]
  }
}
```

Response:

```json
{
  "version": 3,
  "handle": "build-03 marshal-launch-6f1c",
  "host": "build-03",
  "cwd": "/home/agent/work/app",
  "where": "build-03 tmux:claude-app",
  "attach": "ssh -t build-03 'tmux attach -t =marshal-launch-6f1c'"
}
```

Host and working directory describe the worker as observed by the backend.
Marshal compares them with the registering worker's report. The comparison
helps correlate the reports. It is not authentication.

The SSH preflight examines config on the target and returns compatibility
facts. The daemon service account executes the backend and supplies its SSH
configuration. Provision the backend and SSH access for that account. Build
the binaries from the same checkout with
`cargo build --locked -p marshal-daemon -p marshal-launch -p marshal-launch-ssh`.
SSH and tmux use a launch-specific session name and an ownership
marker. The display name does not select the process to stop.

Both session backends use the published `tmux-session` crate through Marshal's native adapter.
SSH sends contract-v3 JSON to `marshal-launch-ssh --target`; it never falls
back to shell commands that manage tmux. A missing or incompatible helper
fails before launch. Set `MARSHAL_LAUNCH_SSH_HELPER` in the daemon service
environment to an absolute target path when the helper is outside the target's
login PATH. Keep that setting available for later inspect and stop calls.
The optional Claude token file is read inside the target worker process;
the credential value stays out of requests, responses, and tmux arguments.

The external `marshal-launch-pulse` backend uses Pulse's managed launch API.
It returns the provider's lifecycle handle. Marshal separately records the
worker's Marshal session and delivers a first task after a unique roster join.
The native tmux crate and the managed provider protocol have independent
release boundaries.

## Managed launch intent

The launch API accepts a typed intent. Process intent selects `harness`, `cwd`,
and backend `options`; Marshal resolves the executable and coordination wiring.
Managed intent selects a provider-owned launch policy. The daemon resolves
managed launches through `MARSHAL_LAUNCH_PROVIDERS`, a JSON map from provider
names to absolute adapter executable paths. For example, set
`{"pulse":"/usr/local/bin/marshal-launch-pulse"}` to enable Pulse. The
`backend` and `intent.provider` fields must name the same provider. An unset
map exposes no managed providers.

The Pulse adapter accepts this selector:

```json
{
  "kind": "managed",
  "provider": "pulse",
  "environment_id": "development",
  "preset_id": "codex-account",
  "workspace": {"provider": "session"}
}
```

The provider validates the options. Marshal forwards them in `intent`.
Marshal supplies the common launch id, label, shim version, and trusted
`context` containing the daemon address and optional hook base. The selector
accepts no executable, argv, environment map, endpoint, credential, or first
turn. Pulse owns harness selection, model/auth settings, permissions, and resume
policy. Its workspace selector follows Pulse's typed `WorkspaceRequest`,
including `pulseRoot`, `existingDirectory`, and `pulse` with a named or Levi-task
identity. Pulse validates those selections and owns workspace mechanics.

For a managed launch, the daemon persists the optional `first_task` but
excludes it from the startup request. Once the provider confirms startup,
Marshal sends a separate `submit-first-task` request to the adapter.

```json
{
  "version": 3,
  "handle": "<opaque provider handle>",
  "idempotency_key": "<launch ID>:first-task",
  "task": "Run the failing test"
}
```

The adapter must deliver the task to the conversation bound to the handle and
return `{"version":3,"receipt_id":"<provider receipt ID>"}`. If the reply is
lost, retry the original launch request. Marshal sends the same idempotency key
and the provider must return the original receipt without starting a second turn.
The launch record reports `provider_delivery_uncertain` until it receives the
receipt, then reports `provider_delivered`.

Managed startup and first-task delivery do not wait for Marshal roster
registration. A provider receipt identifies delivery in the provider's
conversation. It does not identify a Marshal roster session. Process launches
continue to deliver the first task through the Marshal inbox.
