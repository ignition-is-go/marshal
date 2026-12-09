"""Run with the Hermes v1.0.0 Python runtime and MARSHAL_DAEMON_BIN set."""

import json
import os
import shutil
import socket
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def ready(address):
    for _ in range(100):
        try:
            with socket.create_connection(("127.0.0.1", address), timeout=0.1):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError("Marshal fixture did not start")


def check():
    ws, hooks = port(), port()
    with tempfile.TemporaryDirectory(prefix="marshal-hermes-") as path:
        home = Path(path)
        plugin = Path(__file__).resolve().parents[1]
        shutil.copytree(plugin, home / "plugins" / "marshal-hermes",
                        ignore=shutil.ignore_patterns("tests", "__pycache__"))
        (home / "config.yaml").write_text("plugins:\n  enabled: [marshal-hermes]\n")
        os.environ.update(
            HERMES_HOME=path, MARSHAL_BASE_URL=f"http://127.0.0.1:{hooks}",
            MARSHAL_DAEMON_ADDRESS=f"ws://127.0.0.1:{ws}",
            MARSHAL_OPERATOR="hermes-fixture@example.invalid",
        )
        daemon = subprocess.Popen([os.environ["MARSHAL_DAEMON_BIN"]], env={
            "PATH": os.environ["PATH"], "HOME": path, "MARSHAL_BIND": f"127.0.0.1:{ws}",
            "MARSHAL_HOOK_BIND": f"127.0.0.1:{hooks}",
        })
        try:
            ready(hooks)
            exercise()
        finally:
            daemon.terminate()
            daemon.wait(timeout=8)


def exercise():
    from hermes_cli.plugins import get_plugin_manager
    from run_agent import AIAgent
    from tools.registry import registry

    manager = get_plugin_manager()
    manager.discover_and_load()
    sender, recipient = "hermes-fixture-sender", "hermes-fixture-recipient"
    marker = "MARSHAL_HERMES_LIVE_FIXTURE"
    seen = []

    def invoke(name, sid, **extra):
        return manager.invoke_hook(name, session_id=sid, **extra)

    def tool(name, sid, **args):
        return json.loads(registry.dispatch(name, args, scope=manager.scope_key, session_id=sid))

    for session_id in (sender, recipient):
        invoke("on_session_open", session_id)
        identity = tool("marshal_whoami", session_id)
        assert identity["session_id"] == session_id and identity["nickname"], identity

    assert "error" in tool("marshal_send_message", sender, to=recipient, body=marker, asSession=recipient)
    result = tool("marshal_send_message", sender, to=recipient, body=marker)
    assert result.get("toSessionId") == recipient and result.get("messageId"), result
    assert marker not in json.dumps(tool("marshal_messages", sender))
    assert marker in json.dumps(tool("marshal_messages", recipient, unread=True))

    class Model(BaseHTTPRequestHandler):
        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            seen.append(request)
            text = "Received the Marshal fixture."
            common = {"id": "chatcmpl-fixture", "created": 1, "model": "fixture"}
            if request.get("stream"):
                chunks = [
                    {"index": 0, "finish_reason": None, "delta": {"role": "assistant", "content": text}},
                    {"index": 0, "finish_reason": "stop", "delta": {}},
                ]
                events = [
                    json.dumps(dict(common, object="chat.completion.chunk", choices=[chunk]))
                    for chunk in chunks
                ]
                body = ("".join(f"data: {item}\n\n" for item in events) + "data: [DONE]\n\n").encode()
                content_type = "text/event-stream"
            else:
                body = json.dumps(dict(common, object="chat.completion", choices=[
                    {"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": text}}
                ], usage={"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15})).encode()
                content_type = "application/json"
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Model) as model:
        worker = threading.Thread(target=model.serve_forever, daemon=True)
        worker.start()
        try:
            agent = AIAgent(
                session_id=recipient, provider="custom", api_mode="chat_completions",
                base_url=f"http://127.0.0.1:{model.server_port}/v1", api_key="fixture-only",
                model="fixture", enabled_toolsets=["marshal"], quiet_mode=True,
                skip_memory=True, skip_background_review=True, skip_context_files=True,
                max_iterations=3, run_budget_seconds=20,
            )
            turn = agent.run_conversation("Check the Marshal fixture.")
            assert turn.get("final_response") == "Received the Marshal fixture.", turn
            assert sum(marker in json.dumps(request.get("messages", [])) for request in seen) == 1, seen
            assert "marshal_send_message" in json.dumps(seen)
            assert marker not in json.dumps(tool("marshal_messages", recipient, unread=True))
            second = agent.run_conversation("Check once more.")
            assert second.get("final_response") == "Received the Marshal fixture.", second
            assert sum(marker in json.dumps(request.get("messages", [])) for request in seen) == 1, seen
        finally:
            model.shutdown()
            worker.join()
    uncompleted = "MARSHAL_HERMES_UNCOMPLETED_FIXTURE"
    assert tool("marshal_send_message", sender, to=recipient, body=uncompleted)["messageId"]
    pending = invoke("pre_llm_call", recipient, turn_id="uncompleted-turn")
    assert uncompleted in json.dumps(pending), pending
    invoke("post_llm_call", recipient, turn_id="unrelated-turn")
    assert uncompleted in json.dumps(tool("marshal_messages", recipient, unread=True))
    intake = tool("marshal_set_intake", recipient, intake="inbox_only")
    assert intake == {"id": recipient, "intake": "inbox_only"}, intake
    queued = tool("marshal_send_message", sender, to=recipient, body="MARSHAL_HERMES_QUEUED", delivery="queue")
    assert queued.get("livePush") == "deferred", queued
    notice = invoke("pre_llm_call", recipient, turn_id="inbox-only-turn")
    assert notice and 'mode="inbox_only"' in notice.get("context", ""), notice
    invoke("post_llm_call", recipient, turn_id="inbox-only-turn")
    assert "MARSHAL_HERMES_QUEUED" in json.dumps(tool("marshal_messages", recipient, unread=True))
    invoke("on_session_finalize", recipient)
    assert recipient not in json.dumps(tool("marshal_roster", sender))
    print("Hermes loaded the plugin, sent and displayed the inbox message, acked it, and cleaned up.")


if __name__ == "__main__":
    check()
