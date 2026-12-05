# Marshal harness gallery

Each screenshot shows a documentation fixture rendered in Chromium. The panels
use synthetic messages and IDs and reproduce selected output strings or fields
from Marshal's implementation. They illustrate the message flow without
capturing live sessions. Terminal layout, colors, and client-specific rendering
can vary.

The examples use one direct message from `cedar-fox` to `calm-tern`. See
[interaction examples](interaction-examples.md) for the full MCP arguments,
result fields, and Codex prompt context.

## Codex

The terminal displays a hook receipt. The agent receives the separate
`additionalContext` field. A quiet idle wake supplies inbox context through the
app-server and can start a turn without a user prompt.

![Codex fixture showing a send receipt, a receive receipt, and the separate inbox context](images/interaction/codex.png)

[Hook output](../crates/shim/src/codex_hook.rs) · [Idle wake](codex-live-delivery.md)

## Claude Code

The synchronous hook supplies `systemMessage` and `additionalContext`. Claude
Code controls how the hook notice appears. Live channel delivery emits
`notifications/claude/channel` when the session supports channels.

![Claude Code fixture showing a hook notice, the inbox context, and the live-channel event name](images/interaction/claude-code.png)

[Shared hook implementation](../crates/shim/src/codex_hook.rs) ·
[Live channel delivery](../crates/shim/src/main.rs)

## Pi

The extension renders a compact message in the transcript. Its expanded view
includes the full sender ID and message text. The send result has its own
renderer.

![Pi fixture showing the compact receipt, expanded sender ID and message, and completed tool result](images/interaction/pi.png)

[Pi message and tool renderers](../plugins/marshal-pi/src/presentation.ts)

## Prime Agent

The TypeScript extension has native message and send-result renderers. This
fixture covers that package's output. The Rust Prime runtime uses a separate
native integration.

![Prime Agent TypeScript extension fixture showing compact and expanded message views and a native send result](images/interaction/prime-agent.png)

[Prime Agent TypeScript extension](../plugins/marshal-prime-agent/README.md) ·
[Message and tool renderers](../plugins/marshal-prime-agent/src/presentation.ts)

## OpenCode

The plugin displays a toast for an incoming push. It passes a text part to
`session.prompt` so the agent can process the message. The tool result includes
the resolved recipient ID.

![OpenCode fixture showing the incoming toast, prompt text, and resolved recipient ID](images/interaction/opencode.png)

[Toast and result formatting](../plugins/marshal-opencode/src/presentation.ts) ·
[Prompt injection](../plugins/marshal-opencode/src/push.ts)

## Regenerating the screenshots

Update the fixture text when a renderer, hook, or tool result changes. From the
repository root, run the capture script with a local Chromium executable.

```sh
python3 scripts/capture-interaction-examples.py --chromium /path/to/chromium
```

Review the changed PNGs alongside the linked source. The capture uses local
fixture HTML and requires no harness account or Marshal connection.
