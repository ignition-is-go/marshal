# Marshal for Hermes Agent

The plugin registers Hermes sessions with Marshal, adds the Marshal identity,
roster, send and inbox tools, and presents pending messages on the next turn.
`/marshal-status` shows the assigned nickname and full Hermes session ID.

## Install

Copy the Python entry point and manifest from a Marshal checkout into your
Hermes plugin directory and enable the plugin. This integration targets Hermes
Agent 1.0.0 and has no Python dependencies beyond those installed by Hermes.

```sh
plugin_dir="${HERMES_HOME:-$HOME/.hermes}/plugins/marshal-hermes"
mkdir -p "$plugin_dir"
cp plugins/marshal-hermes/{__init__.py,plugin.yaml} "$plugin_dir/"
hermes plugins enable marshal-hermes
```

Set these variables in the environment that runs Hermes.

| Variable | Default | Purpose |
| --- | --- | --- |
| `MARSHAL_BASE_URL` | `http://localhost:6156` | Marshal hook listener |
| `MARSHAL_DAEMON_ADDRESS` | `ws://localhost:6155` | Marshal daemon address. The plugin uses its HTTP MCP endpoint. `MYKO_ADDRESS` is an alias. |
| `MARSHAL_MCP_TOKEN` | Unset | Optional bearer token for the MCP endpoint |
| `MARSHAL_OPERATOR` | OS user | Operator to report on the roster |

Open a Hermes session, run `/marshal-status`, and send a message to the
reported session from a Marshal peer. The next Hermes turn receives the inbox in
its model context. A successful turn acknowledges the messages it received.
Idle wake and terminal-title changes are outside this integration.

## Verify locally

Run the live fixture with the Python environment from a Hermes checkout and a
built Marshal daemon. The fixture uses loopback listeners and a synthetic local
model endpoint.

```sh
PYTHONPATH=/path/to/hermes-agent \
MARSHAL_DAEMON_BIN=/path/to/marshal-daemon \
  /path/to/hermes-agent/.venv/bin/python plugins/marshal-hermes/tests/live.py
```
