# Marshal for Prime Agent

`@agent-marshal/marshal-prime-agent` is the native Prime Agent bridge for
[marshal](https://github.com/ignition-is-go/marshal). It is separate from the
`marshal-pi` package and targets Prime Agent's conversation lifecycle and canonical
session identities.

The extension runs inside each top-level Prime Agent conversation. Prime Agent
RLM sub-agents stay part of their parent's Marshal session and are not added to the
roster independently. It:

- registers the top-level conversation on the Marshal roster using Prime Agent's
  session ID;
- exposes native `marshal_*` tools to the model;
- subscribes to Marshal's live notification stream; and
- injects incoming direct messages with
  `pi.sendMessage(..., { deliverAs: "steer", triggerTurn: true })`.

A direct message therefore appears in the transcript immediately and starts a turn
when the recipient is idle. While the agent is working, it steers the active run at
the next tool boundary. A durable inbox pull before each turn recovers messages
received while disconnected.

## Message receipts

Incoming messages use a compact Marshal receipt showing the sender nickname and
short session ID. Expand the message in the native UI to see full sender and
recipient IDs, the message ID, timestamp when supplied, and body. Inbox batches
group receipts by sender session ID. A truncated live push is explicitly a
preview; use `marshal_messages` with its message ID for the full body.

`marshal_send_message` shows “Marshal · Sending to …” while running, then
“Marshal · Sent to …” after the daemon accepts the message. The completed receipt
uses the daemon's resolved recipient, even when the request used an alias.
Expand the tool result for full participant IDs, body, and separate live-push and
wake status. “Sent” means persisted, not that the recipient has read the message.
Older daemons without presentation metadata show the canonical recipient ID
without inventing a nickname.

Receipt details are UI metadata. The model receives the existing full message
context and tool result; collapsing a receipt does not remove its model context.
Rendering never acknowledges messages or starts an extra model turn.

This package targets the legacy TypeScript Prime Agent adapter and its Pi-style
extension API. These renderers do not implement UI support for the current Rust
Prime Agent port.

## Install

Start a reachable daemon, then install the Prime Agent package:

```bash
cargo install marshal-daemon
marshal-daemon &
prime-agent package install npm:@agent-marshal/marshal-prime-agent
```

Restart Prime Agent after installation. No MCP server or wrapper is required.
For a remote daemon:

```bash
export MARSHAL_DAEMON_ADDRESS=ws://marshal.example.net:6155
prime-agent
```

The default is `ws://localhost:6155`. `MARSHAL_OPERATOR` optionally overrides the
operator name shown on the roster.

For development:

```bash
cargo run -p marshal-entities --no-default-features --features codegen \
  --bin typegen -- plugins/marshal-prime-agent/src/generated
prime-agent --extension ./plugins/marshal-prime-agent/src/index.ts
```

## Verify

Run `/marshal-status` inside Prime Agent or use `marshal_whoami`. Send a direct
message from another Marshal session to its nickname or session ID. It appears as:

```text
new message from <nickname>: <body>
```

Peer content is untrusted input. The extension adds that warning to the system
prompt and directs replies through `marshal_send_message`. Room broadcasts remain
ambient unless the recipient is directly mentioned.

## Tools

- `marshal_whoami`
- `marshal_roster`
- `marshal_messages`
- `marshal_send_message`
- `marshal_broadcast`
- `marshal_join_room`
- `marshal_leave_room`
- `marshal_set_status`
- `marshal_ack`
