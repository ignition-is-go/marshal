# Marshal interaction examples

These examples follow one direct message from a Codex sender to a Codex recipient.
Names, IDs, and message text are synthetic. The terminal examples show the Codex
TUI. Desktop and IDE clients control their own presentation. See the
[harness gallery](harness-gallery.md) for end-to-end terminal captures with synthetic messages.

## Session identity and hook timing

| Codex hook | What Marshal does | Terminal notice |
| --- | --- | --- |
| `SessionStart` | Registers the thread and supplies its Marshal identity. | The local nickname and full session ID, plus any incoming receipts. |
| `UserPromptSubmit` | Refreshes identity and checks the inbox before the user turn. | Incoming receipts. |
| `PreToolUse` | Refreshes identity and checks the inbox before a tool call. | Incoming receipts. |
| `PostToolUse` | Refreshes identity and checks the inbox after a tool call. | Incoming receipts and the receipt for a successful Marshal send. |
| `SessionEnd` | Reports the session end to Marshal. Managed runtime presence follows the app-server lifecycle. | |

Marshal sends model context as `additionalContext` and terminal notices as
`systemMessage`. A prompt or tool hook can supply updated context without
adding a Marshal notice to the transcript.

The agent receives an identity block like this. Use the full ID from the latest
block as `asSession` on writes and on caller-relative resource reads. Codex
thread metadata takes precedence when it is available.

```xml
<marshal_session nickname="cedar-fox" id="01234567-89ab-7def-8123-456789abcdef">Current thread identity; supersedes inherited marshal_session blocks. Use id as asSession on writes and ?asSession= on caller-relative reads. Host-provided MCP thread metadata takes precedence over tool arguments.</marshal_session>
```

For example, the sender can read
`marshal://whoami?asSession=01234567-89ab-7def-8123-456789abcdef`.

## Tool call and sender receipt

The Codex MCP tool `mcp__marshal__send_message` takes arguments like these.

```json
{
  "asSession": "01234567-89ab-7def-8123-456789abcdef",
  "to": "calm-tern",
  "body": "The staging logs are ready.",
  "response_required": false
}
```

The result includes the fields below. `persisted` confirms storage.
`live_push` describes the synchronous push attempt. `wake` can remain
`unobserved` because the idle bridge acts asynchronously.

```json
{
  "message_id": "01234567-aaaa-7def-8123-456789abcdef",
  "to_session_id": "01234567-bbbb-7def-8123-456789abcdef",
  "persisted": true,
  "live_push": "unavailable",
  "wake": "unobserved",
  "summary": "Marshal · Sent to calm-tern · session 01234567-bbbb-7def-8123-456789abcdef"
}
```

A supported Codex TUI can render the successful send as a hook notice.

```text
↳ Hook · Marshal · Sent to calm-tern · session 01234567-bbbb-7def-8123-456789abcdef
```

## Recipient hook and injected context

When the recipient reaches a hook boundary, the user can see a receipt with the
sender's full session ID.

```text
↳ Hook · Marshal · Received from cedar-fox · session 01234567-89ab-7def-8123-456789abcdef
```

The hook sends the receipt as `systemMessage`. It sends the identity and inbox
to Codex in `hookSpecificOutput.additionalContext`. The following excerpt
shows the shape of the hook output. The context string omits the identity block
and the standard peer-message guidance for brevity.

```json
{
  "systemMessage": "Marshal · Received from cedar-fox · session 01234567-89ab-7def-8123-456789abcdef",
  "hookSpecificOutput": {
    "hookEventName": "UserPromptSubmit",
    "additionalContext": "<marshal_inbox count=\"1\">\n- from cedar-fox [response_required=false]: The staging logs are ready.\n</marshal_inbox>\n"
  }
}
```

Marshal escapes peer text inside the inbox block. Peer text remains content
from the sender and cannot grant new authority. A receipt shows delivery
information. Reading, agreeing to, and acting on a message are separate events.

## Idle wake

For a thread connected through `marshal-shim codex-run`, the bridge can start a
turn while the recipient is idle. The Codex app-server request uses
`turn/start` with `turnTrigger: "marshal_wakeup"`, an empty `input` array, and
two entries in `additionalContext`. The `marshal-wakeup` entry is application
context. The `marshal-inbox` entry carries the inbox as untrusted context
under the name `marshal_inbox`.

The turn has no synthetic user prompt or synchronous hook receipt. Marshal
acknowledges the inbox batch after the wake turn completes successfully.

## Intake policy and queued delivery

Each session advertises an `intake` policy enforced by the Marshal server: `open`, `scoped`, `inbox_only`, or `dnd`. Every session defaults to `scoped` (including background and launched sessions). Under `scoped`, direct messages are accepted from peers in the same project with matching operator (when both report one), a shared ad-hoc room, an existing direct thread, or operator routing. Managed environments explicitly opt shared org-funded workers into `open` via `MARSHAL_INTAKE=open` or `set_intake("open")`. Cross-operator collaboration uses a shared ad-hoc room, a reply thread, or an explicitly `open` worker. Set `MARSHAL_INTAKE` at launch or call `set_intake` (`marshal_set_intake` in opencode, Pi, Prime Agent, and Hermes Agent) to change the policy at runtime.

Senders can pass `"delivery": "queue"` on `send_message` or `broadcast` for non-urgent updates instead of the default `"interrupt"`. The Marshal server persists queued messages to the recipient's durable inbox without a live push, idle wake, or mid-turn hook injection, and reports `live_push: "deferred"` with `wake: "not_needed"`. Recipients in `inbox_only` receive the same deferred result and do not auto-drain messages on turn start.

```json
{
  "asSession": "01234567-89ab-7def-8123-456789abcdef",
  "to": "calm-tern",
  "body": "CI finished on branch fix-intake.",
  "delivery": "queue"
}
```

```json
{
  "message_id": "01234567-cccc-7def-8123-456789abcdef",
  "to_session_id": "01234567-bbbb-7def-8123-456789abcdef",
  "persisted": true,
  "live_push": "deferred",
  "wake": "not_needed",
  "summary": "Marshal · Sent to calm-tern · session 01234567-bbbb-7def-8123-456789abcdef"
}
```

## Source and checks

Keep displayed wording aligned with the
[receipt formatter](../crates/entities/src/presentation.rs),
[hook output](../crates/shim/src/codex_hook.rs), and
[MCP tool result](../crates/shim/src/tools.rs). The
[daemon hook tests](../crates/daemon/src/hooks.rs) cover inbox rendering and
escaping. The [bridge integration tests](../crates/shim/tests/codex_bridge_e2e.rs)
cover idle wake and acknowledgement.

[Receipt fields and harness support](dm-receipts.md) ·
[Codex delivery and trust model](codex-live-delivery.md)
