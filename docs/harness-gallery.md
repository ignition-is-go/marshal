# Marshal end-to-end harness captures

These captures show real Linux harness sessions delivering a synthetic direct
message through an isolated Marshal v0.64.0 daemon. The sender called
`send_message` through the Marshal shim over MCP. The daemon returned
`persisted: true` for each message. The recipient harness sent the
message text to a local model fixture, which returned the visible reply only
after finding the expected message in the actual request.

The Codex PNG shows the running terminal window. The other PNGs render
terminal buffers captured from the running sessions.
The message, sender identities, and response are test data. These runs cover
delivery into the harness's model request and display of the completed turn.
They use a local fixture in place of a hosted model provider.

| Harness | Delivery exercised | Recipient session ID | Marshal message ID |
| --- | --- | --- | --- |
| Codex 0.174.0 | Inbox hook on the next user prompt | `01a24a3f-5269-73f1-9cb4-92ad15fc75d9` | `01a24a3f-54e9-7f22-bf89-abd9bdc20db0` |
| Claude Code 2.1.268 | Inbox hook on the next user prompt | `47c7627e-bd0a-4068-b8c1-5ef109d9485e` | `01a24a28-2965-77f1-be51-e36d826d968b` |
| Pi 0.84.0 | Idle live push, receipt reported `delivered` | `pi-8b253d637b36` | `01a24a24-0427-7111-bfcd-00792105a69f` |
| Prime Agent 0.7.0 | Idle live push, receipt reported `delivered` | `01a24a25-a7c8-7599-b479-154a1b88eea1` | `01a24a25-ae3f-7f41-aae6-4bfdb8398ba4` |
| OpenCode 1.17.11 | Idle live push, receipt reported `delivered` | `ses_db5bee285ffej3in8Vzb78SE69` | `01a24a41-47ec-70c2-ac2a-15685121a7b4` |

## Codex

The startup hook shows the local nickname and full session ID once. The next
user prompt after the send shows the receipt with the sender’s nickname and
full session ID. This run uses a development build of the shim and the Codex
TUI with `--no-daemon`.

![Codex terminal showing the Marshal receiving hook and the subsequent reply](images/interaction/codex.png)

## Claude Code

Claude Code shows the sender in its `UserPromptSubmit` notice. The same turn
contains the reply.

![Claude Code terminal showing its UserPromptSubmit notice and the subsequent reply](images/interaction/claude-code.png)

## Pi

The Marshal Pi extension 0.64.0 displays the message and starts a new turn
after the idle recipient gets the push.

![Pi terminal showing the Marshal message and the automatically triggered reply](images/interaction/pi.png)

## Prime Agent

The Marshal TypeScript extension 0.64.0 surfaces the push as a
`[marshal-channel]` message. The reply appears without another user prompt.
This run covers the TypeScript extension. The native Rust runtime has its own
integration.

![Prime Agent terminal showing the Marshal channel message and the automatically triggered reply](images/interaction/prime-agent.png)

## OpenCode

OpenCode ran the Marshal plugin from a source checkout. The capture shows the
incoming toast, the injected message, and the reply in the live terminal.
OpenCode started the receiving turn without another user prompt. The toast
shows a sender ID prefix. The full sender ID from the send receipt is
`4ca38223-eca7-44e4-b06b-10da95a2e1e4`.

![OpenCode terminal showing the Marshal toast, injected message, and automatically triggered reply](images/interaction/opencode.png)

[Install the Marshal plugin from source](../plugins/marshal-opencode/README.md#install)

## Refreshing the evidence

Start each harness with a fresh state directory and an isolated Marshal
daemon. Seed a recipient turn, send `The staging logs are ready.
MARSHAL_GALLERY_CHECK` from a separate test identity, and record the exact
send receipt. For the synchronous hooks, submit the next prompt after
persistence. For idle push, leave the recipient untouched after sending.
Check that the message arrives in the recipient's model request and that the
turn completes. Capture the receiving terminal only after both checks pass.
To preserve the observed buffer from tmux, use `tmux capture-pane -ep`.

The [interaction guide](interaction-examples.md) describes the payload fields
for the MCP call, the hook, and the injected context.
