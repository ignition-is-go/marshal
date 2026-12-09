# Session intake policy and delivery modes

Marshal enforces direct-message admission and interruption rules in `marshal-server`. This document explains why the design takes this shape and cites the prior agent-messaging designs that informed each choice.

## Problem

Room broadcasts in Marshal are already ambient in `crates/entities/src/broadcast_message.rs` so they never hijack active turns. Direct messages and `@mentions` still allowed any session on the fleet to interrupt any other session mid-turn. Remote agents scanning `marshal://roster` for a host match could cold-call an unrelated interactive terminal with a delegated task, polluting its transcript before the recipient could decline.

## Adopted patterns and references

Each piece of the Marshal design draws from a concrete pattern established in existing multi-agent messaging systems and protocols.

| Pattern adopted in Marshal | Source | How Marshal implements it |
| --- | --- | --- |
| Per-agent contact policy with project isolation and auto-allow for active collaborators | [MCP Agent Mail](https://github.com/Dicklesworthstone/mcp_agent_mail/blob/main/SKILL.md) | `SessionIntake` (`open`, `scoped`, `inbox_only`, `dnd`) in `crates/entities/src/intake.rs`. Every session defaults to `scoped`. Automatic same-project scope under `scoped` requires matching `operator` (when both sessions report an operator) so one operator's agent cannot silently drain another operator's subscription. Same-project peers with matching operator, shared ad-hoc rooms, replies to recipient-initiated direct messages, verified operator consoles, and operator-addressed relays are permitted. Cross-operator collaboration uses a shared ad-hoc room, a reply thread, or an explicitly `open` worker. |
| Skip gated recipients on broadcast without generating contact-request spam | [MCP Agent Mail PR #271](https://github.com/Dicklesworthstone/mcp_agent_mail/pull/271) | `BroadcastMessage::execute` in `crates/entities/src/broadcast_message.rs` evaluates `evaluate_intake` per `@mention`, records blocked targets in `failed`, and completes the room broadcast without sending handshake intro messages. |
| Directional asymmetry where directory visibility does not grant write access | [AgentWorkforce Relaycast](https://github.com/AgentWorkforce/relaycast) and [Relaygate policy](https://github.com/AgentWorkforce/infra/blob/main/docs/self-hosted-relaygate.md) | `marshal://roster` retains fleet visibility while annotating each row with `intake` and caller-relative `reachable`. All sessions (including background and launched sessions) default to `scoped`. Managed environments explicitly opt shared org-funded workers into `open` via `MARSHAL_INTAKE=open` or `set_intake("open")`. |
| Split `queue` delivery from `interrupt` delivery | [OpenAI Responses Multi-Agent](https://developers.openai.com/api/docs/guides/responses-multi-agent), [Codex PR #18400](https://github.com/openai/codex/pull/18400), and [Agent Message Queue (AMQ)](https://github.com/avivsinai/agent-message-queue) | `DeliveryMode` (`interrupt` or `queue`) on `SendMessage`, `BroadcastMessage`, and `Message`. `DeliveryMode::Queue` returns `live_push: deferred` and `wake: not_needed`, and skips live pushes, idle wakes, and mid-turn tool hooks. |
| Pull-based inbox delivery over unconditional push under concurrent load | [October 2026 study on agent inboxes (arxiv:2610.36264)](https://arxiv.org/html/2610.36264) | `SessionIntake::InboxOnly` keeps direct messages in durable storage without live pushes, wakes, or auto-drain on turn start, emitting only a one-line unread notice on prompt hooks. `PushDeliveryController` in `plugins/marshal-opencode/src/push.ts` buffers live pushes during busy turns until `session.idle` or `chat.message`. |
| Route cross-host task execution to workers rather than random live sessions | [Gas City agent communication](https://docs.gascity.com/tutorials/04-communication), [Gas Town mail protocol](https://docs.gastownhall.ai/design/mail-protocol), [A2A task lifecycle](https://a2a-protocol.org/latest/topics/life-of-a-task), and [A2A AgentCard](https://a2a-protocol.org/latest/specification/agent-card/) | Cold rejections from `evaluate_intake` fail loudly with a `CommandError` listing explicitly `open` worker sessions on the recipient host. On-demand worker launching (`marshal launch`) belongs only in registered managed environments (such as `pulse-agents` managed presets with org-owned credentials and explicit provider registration, not arbitrary SSH or tmux hosts carrying personal logins). |
| Scope peer messaging to explicit collaborations | [Claude Code agent teams](https://code.claude.com/docs/en/agent-teams) | Cross-project coordination and cross-operator interaction between `scoped` sessions require a shared ad-hoc room (`join_room`), a prior direct message from the recipient, or explicit opt-in via `set_intake("open")`. |

## Patterns intentionally skipped

Two common patterns from the same ecosystem were evaluated and left out on purpose.

- **Automatic `request_contact` intro messages on blocked sends.** Early MCP Agent Mail behavior turned blocked broadcasts into pending intro messages, which moved spam from direct messages into handshake prompts. Marshal rejects cold sends with a `CommandError` to the sender and leaves the recipient untouched.
- **Per-host LLM routers or federation services.** Every Marshal client already connects to `marshal-server`. Running an LLM router on every host adds latency, token cost, process supervision, and prompt-injection risk for a deterministic access check.
