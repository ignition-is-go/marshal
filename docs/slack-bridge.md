# Slack Socket Mode Bridge

`marshal-slack` connects Slack workspaces directly to a `marshal-server` coordination mesh using Slack Socket Mode. It allows human operators to inspect the live agent roster, send messages to specific agent sessions, and receive agent alerts and approvals in Slack DMs and channels.

Because it uses Socket Mode, `marshal-slack` establishes outbound WebSocket connections to Slack. It requires no public IP address, open ingress ports, or webhook URLs.

## 1. Create and configure the Slack App

1. Open [api.slack.com/apps](https://api.slack.com/apps) and click **Create New App**.
2. Select **From an app manifest**.
3. Choose your workspace and paste the manifest from [`crates/slack/slack-manifest.yaml`](../crates/slack/slack-manifest.yaml).
4. In **Settings -> Socket Mode**, verify Socket Mode is enabled. Generate an app-level token with the `connections:write` scope and name it (for example `marshal-socket`). Copy this token; it starts with `xapp-`.
5. In **Settings -> Install App**, install the application to your workspace. Copy the **Bot User OAuth Token**; it starts with `xoxb-`.
6. Invite the bot user `@Marshal` to any channels where you want agent notifications or commands enabled. Note their channel IDs (for example `C0123456789`).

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
- Mention `@Marshal roster` or run `/marshal roster` in an allowlisted channel to view active sessions.
- Mention `@Marshal @<nickname> <message>` to route a direct message to a session.
- Reply in any thread where Marshal posted to continue the conversation with that agent.

## 3. Deploy to Kubernetes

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
