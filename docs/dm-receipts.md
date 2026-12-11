# Direct-message receipts

See [Marshal interaction examples](interaction-examples.md) for the tool call,
receipt, and injected context for one message.

Marshal keeps message delivery separate from the human-facing receipt. The agent receives the existing message context. A supported harness can show a compact receipt instead of the full body in its transcript.

A receipt shows the peer's nickname, reported host, and operator. The host and operator come from the peer's own Marshal session record. The operator is a reported association and can be an OS username. A history read shows the latest report available for that session. Missing values are omitted.

```text
Marshal · Received from cedar-fox · host fixture-sender-15 · operator gallery@example.invalid
```

When the harness supports expansion, the full session ID is in the expanded view. Plain-text receipts, including notifications, show the full ID with the provenance. Incoming batches group receipts by the sender's exact session ID.

Native tool renderers show `Marshal · Sending to <address>` while a send is pending. An address can be a nickname, operator, or ID prefix, so an exact recipient ID may not be known until `marshal-server` resolves it. A completed successful send uses:

```text
Marshal · Sent to cedar-fox · host fixture-sender-15 · operator gallery@example.invalid · session 01234567-89ab-7def-8123-456789abcdef
```

The completed recipient comes from the `marshal-server` result. `Sent` does not mean the recipient read, accepted, or acted on the message. `live_push` and `wake` retain their separate transport meanings.

When a sender specifies `delivery: "queue"`, or the recipient has `intake: "inbox_only"`, or an out-of-scope sender messages a recipient with default `intake: "auto"`, `marshal-server` persists the message in the recipient's durable inbox without attempting a live push or wake. The receipt reports `live_push: deferred` and `wake: not_needed`. Native opencode, Pi, and Prime Agent send results label `deferred` as queued in the inbox.

## Presentation data

`SendMessageResult.presentation` is optional for compatibility with older servers. It contains a `MessageReceipt` with the message ID, both participants' full session IDs, nicknames, optional reported hosts and operators, and the send timestamp. The existing message body is not copied into this metadata.

The `marshal-client` retains its first parseable JSON text block and existing result fields. When presentation is available, that JSON also includes `summary` and `presentation`. Object results additionally expose the same data through MCP `structuredContent`. Generic MCP clients still control their tool-call headers.

## Synchronous hooks

The hook client requests `format=json-v1`. A supporting server returns:

```json
{
  "version": 1,
  "context": "existing model context",
  "messages": [
    {
      "messageId": "message-id",
      "from": {"sessionId": "full-sender-id", "nickname": "cedar-fox"},
      "to": {"sessionId": "full-recipient-id", "nickname": "calm-tern"},
      "sentAt": 0
    }
  ]
}
```

The metadata includes only the messages selected and leased for that response. Identity-only hooks have an empty message list and produce no incoming receipt. The hook sends `context` through `additionalContext` and the short human receipt through `systemMessage`. The acknowledgement IDs and flush-before-ack behavior are unchanged.

Plaintext remains the default HTTP format. A new hook accepts an older server's plaintext as context without inventing a receipt. Oversized presentation metadata also falls back to the existing plaintext delivery rather than withholding the message. Structured metadata keeps the full session IDs.

A genuine successful `mcp__marshal__send_message` PostToolUse result can produce the completed-send receipt. The hook validates the structured result and its sender, message and resolved recipient IDs. It does not infer success from tool input or arbitrary output text. A receipt already confirmed by the send result remains available when the subsequent inbox poll fails or stalls.

## Harness support

| Harness surface | Presentation |
| --- | --- |
| Codex synchronous hooks | Stock 0.172 TUI renders `systemMessage` as a compact `↳ Hook ·` line while keeping additional context out of chat. Genuine send completion hooks can show the outgoing summary. |
| Codex idle quiet wakes | Existing empty-input wakes do not run UserPromptSubmit hooks. This receipt path does not add an idle-wake notice or manufacture a user message. Delivery and wake behavior remain unchanged. |
| Codex Desktop and IDE | Their rendering is client-specific. TUI behavior does not establish equivalent inline rendering or resume behavior. |
| Claude synchronous hooks | The hook emits the same informational output on supported events. Live MCP-channel rendering remains harness-owned; this change does not require or install modern Claude mods. |
| Pi and legacy TypeScript Prime adapter | Native custom-message and send-tool renderers use compact and expanded views. Full model content remains separate from UI details. |
| Current Rust Prime | Its native agent-message interface is a separate integration. The legacy TypeScript adapter does not establish compatibility with it. |
| OpenCode | Native toasts and successful-send result text carry the reviewed identity wording. Existing model delivery remains unchanged; no synthetic user-message receipt or unsupported inline renderer is added. |

Expanded native views retain full identities and the available message content. A truncated live-push body is explicitly a preview unless complete content has been obtained from durable history. A visible receipt is not an acknowledgement of agreement or task completion.
