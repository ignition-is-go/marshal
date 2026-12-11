"""Hermes lifecycle and tool adapter for Marshal."""

import getpass
import json
import logging
import os
import platform
import socket
from collections import OrderedDict
from threading import Lock
from urllib.error import URLError
from urllib.parse import urlencode, urlsplit, urlunsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener

from agent.runtime_cwd import resolve_agent_cwd

log = logging.getLogger(__name__)
ERRORS = (OSError, ValueError, RuntimeError, URLError)
TIMEOUT = 1.0
MAX_RESPONSE = 1024 * 1024
MAX_PENDING = 256


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def http_url(value):
    url = urlsplit(value)
    scheme = {"ws": "http", "wss": "https"}.get(url.scheme, url.scheme)
    if scheme not in ("http", "https") or not url.hostname or url.username or url.query or url.fragment:
        raise ValueError("Marshal endpoints require an HTTP(S) or WS(S) URL")
    return urlunsplit((scheme, url.netloc, url.path.rstrip("/"), "", ""))


class Marshal:
    def __init__(self):
        self.hook_url = http_url(os.getenv("MARSHAL_BASE_URL") or "http://localhost:6156")
        server = http_url(os.getenv("MARSHAL_DAEMON_ADDRESS") or os.getenv("MYKO_ADDRESS") or "ws://localhost:6155")
        self.mcp_url = (server if server.endswith("/myko") else server + "/myko") + "/mcp"
        self.http = build_opener(NoRedirect())
        self.pending = OrderedDict()
        self.lock = Lock()

    def post(self, url, payload, *, mcp=False):
        headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
        if mcp and (token := os.getenv("MARSHAL_MCP_TOKEN")):
            headers["Authorization"] = f"Bearer {token}"
        request = Request(url, json.dumps(payload).encode(), headers, method="POST")
        with self.http.open(request, timeout=TIMEOUT) as response:
            data = response.read(MAX_RESPONSE + 1)
            if len(data) > MAX_RESPONSE:
                raise ValueError("Marshal response exceeded the size limit")
            return data.decode(), response.headers

    def hook(self, event, session_id, *, identity=False, client_ack=False, **fields):
        query = {}
        if identity:
            query.update(harness="hermes", host=socket.gethostname(),
                         operator=os.getenv("MARSHAL_OPERATOR") or getpass.getuser(),
                         os={"Darwin": "macos"}.get(platform.system(), platform.system().lower()),
                         arch=platform.machine())
            fields["cwd"] = str(resolve_agent_cwd())
            if agent_id := os.getenv("MARSHAL_AGENT_ID"):
                fields["agent_id"] = agent_id
        if event == "session-register":
            if intake := (os.getenv("MARSHAL_INTAKE") or "").strip():
                query["intake"] = intake
        if client_ack:
            query["ack"] = "client"
        suffix = "?" + urlencode(query) if query else ""
        return self.post(f"{self.hook_url}/hook/{event}{suffix}", {"session_id": session_id, **fields})

    def register_session(self, session_id=None, **_):
        if not session_id:
            return None
        try:
            data, _ = self.hook("session-register", session_id, identity=True)
            identity = json.loads(data)
            if (isinstance(identity, dict) and identity.get("session_id") == session_id
                    and isinstance(identity.get("nickname"), str) and identity["nickname"]):
                return identity
        except ERRORS as error:
            log.debug("Marshal registration unavailable: %s", type(error).__name__)
        return None

    def before_turn(self, session_id=None, turn_id=None, **_):
        if not session_id or not turn_id:
            return None
        try:
            context, headers = self.hook("prompt-submit", session_id, identity=True, client_ack=True)
            ids = json.loads(headers.get("X-Marshal-Ack-V1", "[]"))
            if context and isinstance(ids, list) and all(isinstance(value, str) for value in ids):
                if ids:
                    key = (session_id, turn_id)
                    with self.lock:
                        self.pending[key] = ids
                        if len(self.pending) > MAX_PENDING:
                            self.pending.popitem(last=False)
                return {"context": context}
        except ERRORS as error:
            log.debug("Marshal inbox unavailable: %s", type(error).__name__)
        return None

    def after_turn(self, session_id=None, turn_id=None, **_):
        with self.lock:
            ids = self.pending.pop((session_id, turn_id), None)
        if ids:
            try:
                self.hook("ack", session_id, message_ids=ids)
            except ERRORS as error:
                log.debug("Marshal acknowledgement unavailable: %s", type(error).__name__)

    def finalize(self, session_id=None, **_):
        if not session_id:
            return
        with self.lock:
            for key in list(self.pending):
                if key[0] == session_id:
                    del self.pending[key]
        try:
            self.hook("session-end", session_id)
        except ERRORS as error:
            log.debug("Marshal session cleanup unavailable: %s", type(error).__name__)

    def execute(self, method, operation, args):
        code = f"return await myko.{method}({json.dumps(operation)}, {json.dumps(args)});"
        payload = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": "execute", "arguments": {"code": code}}}
        body, headers = self.post(self.mcp_url, payload, mcp=True)
        if headers.get_content_type() == "text/event-stream":
            body = next((line[6:] for line in body.splitlines() if line.startswith("data: ")), "")
        reply = json.loads(body)
        result = reply.get("result", {})
        if reply.get("error") or result.get("isError"):
            raise RuntimeError("Marshal rejected the operation")
        if "structuredContent" in result:
            output = result["structuredContent"]
        else:
            output = json.loads(result["content"][0]["text"])
        if method == "command":
            if not output.get("success"):
                raise RuntimeError("Marshal command failed")
            return output.get("result")
        return output


def add_tool(ctx, name, description, properties, required, handler):
    schema = {"name": name, "description": description, "parameters": {
        "type": "object", "properties": properties, "required": required, "additionalProperties": False,
    }}

    def call(args, *, session_id=None, **_):
        if not session_id:
            return json.dumps({"error": "Marshal requires an active Hermes session"})
        try:
            return json.dumps(handler(args, session_id))
        except (*ERRORS, KeyError, IndexError, TypeError):
            return json.dumps({"error": "Marshal operation unavailable or rejected"})

    ctx.register_tool(name=name, toolset="marshal", schema=schema, handler=call)


def register(ctx):
    marshal = Marshal()
    ctx.register_hook("on_session_open", marshal.register_session)
    ctx.register_hook("on_session_start", marshal.register_session)
    ctx.register_hook("on_session_finalize", marshal.finalize)
    ctx.register_hook("pre_llm_call", marshal.before_turn)
    ctx.register_hook("post_llm_call", marshal.after_turn)

    def identity(_, session_id):
        return marshal.register_session(session_id) or {"error": "Marshal registration unavailable"}

    add_tool(ctx, "marshal_whoami", "Show this session's Marshal nickname and ID.", {}, [], identity)
    add_tool(ctx, "marshal_roster", "List Marshal sessions and their IDs.", {}, [],
             lambda _, _session_id: marshal.execute("query", "GetAllSessions", {}))

    def send(args, session_id):
        payload = {
            "toSessionId": args["to"], "body": args["body"],
            "responseRequired": args.get("response_required", False), "asSession": session_id,
        }
        if "delivery" in args:
            payload["delivery"] = args["delivery"]
        if "thread_id" in args:
            payload["threadId"] = args["thread_id"]
        if "reply_to" in args:
            payload["replyTo"] = args["reply_to"]
        return marshal.execute("command", "SendMessage", payload)

    add_tool(ctx, "marshal_send_message",
             "Send a direct message to a Marshal session. Pass delivery='queue' to persist to the inbox without interrupting.",
             {"to": {"type": "string"}, "body": {"type": "string"},
              "response_required": {"type": "boolean"},
              "delivery": {"type": "string", "enum": ["interrupt", "queue"]},
              "thread_id": {"type": "string"},
              "reply_to": {"type": "string"}}, ["to", "body"], send)

    def set_intake(args, session_id):
        marshal.execute("command", "SetSessionIntake", {
            "id": session_id, "intake": args["intake"],
        })
        return {"id": session_id, "intake": args["intake"]}

    add_tool(ctx, "marshal_set_intake",
             "Set this session's server-enforced intake policy (auto, open, inbox_only, scoped, or dnd).",
             {"intake": {"type": "string", "enum": ["auto", "open", "inbox_only", "scoped", "dnd"]}},
             ["intake"], set_intake)

    add_tool(ctx, "marshal_messages", "Read this session's Marshal inbox.",
             {"limit": {"type": "integer", "minimum": 1, "maximum": 50},
              "unread": {"type": "boolean"},
              "thread_id": {"type": "string"}}, [],
             lambda args, sid: marshal.execute("command", "ReadMessages", {
                 "asSession": sid, "inbox": True, "limit": args.get("limit", 20),
                 "unread": args.get("unread", False),
                 **({"threadId": args["thread_id"]} if "thread_id" in args else {}),
             }))

    def status(_args, *, session_id=None, **_):
        result = marshal.register_session(session_id)
        return (f"Marshal · {result['nickname']} · {result['session_id']}"
                if result else "Marshal session identity unavailable")

    ctx.register_command("marshal-status", handler=status, description="Show this session's Marshal identity")
