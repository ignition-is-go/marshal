# Slack Socket Mode Bridge

`marshal-slack` connects Slack workspaces directly to a `marshal-server` coordination mesh using Slack Socket Mode. It allows human operators to inspect the live agent roster, send messages to specific agent sessions, and receive agent alerts and approvals in Slack DMs and channels.

Because it uses Socket Mode, `marshal-slack` establishes outbound WebSocket connections to Slack. It requires no public IP address, open ingress ports, or webhook URLs.

## 1. Create and configure the Slack App

1. Open [api.slack.com/apps](https://api.slack.com/apps) and click **Create New App**.
2. Select **From an app manifest**.
3. Choose your workspace and paste the manifest from [`crates/slack/slack-manifest.yaml`](../crates/slack/slack-manifest.yaml).
4. In **Settings -> Socket Mode**, verify Socket Mode is enabled. Generate an app-level token with the `connections:write` scope and name it (for example `marshal-socket`). Copy this token; it starts with `xapp-`.
5. In **Settings -> Install App**, install the application to your workspace. Copy the **Bot User OAuth Token**; it starts with `xoxb-`.
6. Invite the bot user `@Pulse` to any channels where you want agent notifications or commands enabled. Note their channel IDs (for example `C0123456789`).

## 2. Run locally for testing

Run `marshal-slack` directly against your running `marshal-server`:

```sh
export SLACK_APP_TOKEN="xapp-..."
export SLACK_BOT_TOKEN="xoxb-..."
export MARSHAL_SERVER_ADDRESS="ws://127.0.0.1:6155"
export SLACK_ALLOWED_CHANNELS="C0123456789"

cargo run --bin marshal-slack
```

Once running:
- Mention `@Pulse roster` or run `/pulse roster` in an allowlisted channel to view active sessions.
- Mention `@Pulse roles` or run `/pulse roles` to list configured specialist and coordinator roles.
- Mention `@Pulse <role> <task>` (or `/pulse <role> <task>`) to dispatch work directly to a specialist role (e.g. `@Pulse infra restart staging`).
- Mention `@Pulse @<nickname> <message>` to route a direct message to a session.
- Mention `@Pulse <open-ended goal>` in an unowned thread to trigger stateless one-shot triage, launching a per-thread coordinator or routing to the appropriate specialist role.
- Reply in any thread where Pulse posted to continue the conversation with that agent.

## 3. Role Catalog & Managed Launches

`marshal-slack` supports role-based routing and automated worker provisioning via `pulse-agents`.

### Role Catalog Configuration (`MARSHAL_SLACK_ROLES_FILE`)

Point `MARSHAL_SLACK_ROLES_FILE` to a JSON catalog file defining roles, target execution environments, personas, and channel defaults:

```json
{
  "coordinator": {
    "name": "coordinator",
    "description": "Per-thread coordinator for multi-step tasks",
    "display_name": "Pulse Coordinator",
    "icon_emoji": ":brain:",
    "target": {
      "kind": "managed_preset",
      "environment_id": "env-datacenter-us-east-1",
      "preset_id": "coordinator-v1",
      "workspace": { "provider": "session" }
    }
  },
  "roles": {
    "infra": {
      "name": "infra",
      "description": "Infrastructure automation and deployments",
      "display_name": "Pulse · Infra",
      "icon_emoji": ":wrench:",
      "target": {
        "kind": "managed_preset",
        "environment_id": "env-datacenter-us-east-1",
        "preset_id": "infra-agent-v1",
        "workspace": { "provider": "session" }
      }
    },
    "review": {
      "name": "review",
      "description": "Code review and PR verification",
      "display_name": "Pulse · Review",
      "icon_emoji": ":mag:",
      "target": {
        "kind": "open_session",
        "match_project": "pulse"
      }
    }
  },
  "channel_defaults": {
    "C0123456789": "infra"
  }
}
```

### Role Targets
- `managed_preset`: Provisions a fresh agent session via `pulse-agents-control-plane` using the specified `environment_id` and `preset_id`. When `PULSE_CONSOLE_BASE_URL` is configured, launch notifications include a direct link to the web console.
- `open_session`: Matches an existing live session registered on the Marshal mesh with open intake policy matching optional project, host, or nickname filters.

### Per-Role Personas (`chat:write.customize`)
With the `chat:write.customize` bot scope enabled in the Slack app manifest, `marshal-slack` overrides the message sender username and emoji per-role (e.g. `Pulse · Infra` with `:wrench:`), making it immediately clear in Slack which specialist role is speaking.

### Stateless One-Shot Triage
When an operator provides an open-ended goal without naming a specific role (e.g. `@Pulse investigate memory leaks on host-3`), `marshal-slack` optionally calls a stateless triage LLM (`MARSHAL_SLACK_TRIAGE_URL`). The triage endpoint classifies the task into a single specialist role, routes to the per-thread coordinator with role catalog context, or asks clarifying questions without launching workers. If triage is unconfigured or unavailable, it falls back cleanly to the configured coordinator or sole role.

## 4. Deploy to Kubernetes

Deploy `marshal-slack` as a single-replica Deployment using the Kustomize base in `crates/slack/deploy/k8s/`.

### Secrets

Create the required Slack credentials secret in your cluster namespace:

```sh
kubectl create secret generic marshal-slack-secrets \
  --from-literal=SLACK_APP_TOKEN="xapp-..." \
  --from-literal=SLACK_BOT_TOKEN="xoxb-..."
```

### ConfigMap

Adjust `configmap.yaml` or set environment variables in your overlay:

- `MARSHAL_SERVER_ADDRESS`: Address of `marshal-server` inside the cluster (default: `ws://marshal-mesh:6155`).
- `SLACK_ALLOWED_CHANNELS`: Comma-separated list of allowed Slack channel IDs. Leave empty for DM-only mode.
- `MARSHAL_SLACK_STATE_DIR`: Directory for durable ledger storage (default: `/var/lib/marshal-slack`).
- `MARSHAL_SLACK_ROOM_PREFIX`: Prefix for ad-hoc room names mapped from Slack channels (default: `slack-`).
- `MARSHAL_SLACK_SESSION_ID`: Identity of the bridge session in the Marshal mesh (default: `marshal-slack`).

### Apply

Include `crates/slack/deploy/k8s` in your overlay `kustomization.yaml`:

```yaml
resources:
  - path/to/crates/slack/deploy/k8s
```

Apply with kubectl:

```sh
kubectl apply -k .
```

The Deployment runs unprivileged with a read-only root filesystem, drops all Linux capabilities, and uses a dedicated NetworkPolicy allowing outbound connections only to DNS, HTTPS (Slack API), and `marshal-server`.
