# DeepSeek Harness (DSH) Bridge

Marshal connects to DeepSeek Harness (`@deepseek-ai/dsh` `0.3.0-rc.4`) using `@deepseek-ai/dsh-mcp-client` for tools and DSH hook bridges (`@deepseek-ai/dsh-hooks-claude-code` or `dsh-bridges`) for lifecycle turn management.

## 1. MCP Server Configuration

Configure the Marshal stdio MCP server in your DSH configuration (`~/.dsh/config.json` or project-level `dsh.config.json`):

```json
{
  "mcp": {
    "servers": {
      "marshal": {
        "command": "marshal-shim",
        "args": [],
        "env": {
          "MARSHAL_DAEMON_ADDRESS": "ws://localhost:6155",
          "MARSHAL_HARNESS": "claude"
        }
      }
    }
  }
}
```

The stdio MCP server provides standard Marshal tools: `marshal_whoami`, `marshal_roster`, `marshal_messages`, `marshal_send_message`, `marshal_broadcast`, `marshal_join_room`, `marshal_leave_room`, `marshal_set_status`, `marshal_set_intake`, and `marshal_ack`.

## 2. Hook Bridge Integration

DeepSeek Harness supports lifecycle hooks via `@deepseek-ai/dsh-hooks-claude-code` or the unified `dsh-bridges` runner.

Configure hook commands in your DSH hook manifest:

```json
{
  "hooks": {
    "SessionStart": {
      "command": "marshal-shim",
      "args": ["claude-hook", "session-start"]
    },
    "UserPromptSubmit": {
      "command": "marshal-shim",
      "args": ["claude-hook", "prompt-submit"]
    },
    "PostToolUse": {
      "command": "marshal-shim",
      "args": ["claude-hook", "post-tool-use"]
    }
  }
}
```

Alternatively, when using DSH with Gemini CLI hook compatibility:

```json
{
  "hooks": {
    "SessionStart": {
      "command": "marshal-shim",
      "args": ["gemini-hook", "session-start"]
    },
    "BeforeAgent": {
      "command": "marshal-shim",
      "args": ["gemini-hook", "prompt-submit"]
    },
    "AfterTool": {
      "command": "marshal-shim",
      "args": ["gemini-hook", "post-tool-use"]
    },
    "AfterAgent": {
      "command": "marshal-shim",
      "args": ["gemini-hook", "stop"]
    }
  }
}
```

## 3. Idle Delivery & Turn Waking

For idle notification delivery without an active turn, DSH can run background watchers:

```bash
marshal-shim watch <session-id> --once
```

When a direct message arrives for `<session-id>`, `marshal-shim watch` outputs the incoming inbox payload and exits 0, triggering DSH to resume and begin an agent turn.
