"""A minimal `opencode serve` v2 stand-in; the tests put `ANSWERS`, recorded from the real program, in front of it. It logs to `$AKORT_WORKTREE/.fake-opencode.jsonl` and runs `CALL_MCP:` turns."""
import base64
import json
import os
import queue
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlparse

ANSWERS = json.loads(ANSWERS)
PASSWORD = os.environ.get("OPENCODE_SERVER_PASSWORD", "")
AUTH = "Basic " + base64.b64encode(f"opencode:{PASSWORD}".encode()).decode()
LOG = os.path.join(os.environ.get("AKORT_WORKTREE", os.getcwd()), ".fake-opencode.jsonl")
LOCK = threading.Lock()
SESSIONS = {}
MESSAGES = {}
MCP = {}
CONFIG = json.loads(os.environ.get("OPENCODE_CONFIG_CONTENT") or "{}")
# As the real one lists them: its own, those of the settings, and two more.
RULES = [*ANSWERS["agent_build"]["before"], *CONFIG.get("agents", {}).get("build", {}).get("permissions", []),
         *ANSWERS["agent_build"]["after"]]
SUBSCRIBERS = []


def log(entry):
    with LOCK, open(LOG, "a") as out:
        out.write(json.dumps(entry) + "\n")


def now_ms():
    return int(time.time() * 1000)


def emit(kind, data):
    payload = json.dumps({"type": kind, "data": data})
    with LOCK:
        for subscriber in SUBSCRIBERS:
            subscriber.put(payload)


def mcp_exchange(entry, directory, tool, arguments):
    env = dict(os.environ)
    env.update(entry.get("environment") or {})
    proc = subprocess.Popen(entry["command"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL, env=env, cwd=directory, text=True)
    lines = queue.Queue()
    threading.Thread(target=lambda: [lines.put(line) for line in proc.stdout], daemon=True).start()

    def rpc(mid, method, params):
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": mid, "method": method, "params": params}) + "\n")
        proc.stdin.flush()
        while True:
            message = json.loads(lines.get(timeout=20))
            if message.get("id") == mid:
                return message

    try:
        init = rpc(1, "initialize", {"protocolVersion": "2025-03-26", "capabilities": {},
                                     "clientInfo": {"name": "fake-opencode", "version": "0"}})
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        proc.stdin.flush()
        listed = rpc(2, "tools/list", {})
        called = rpc(3, "tools/call", {"name": tool, "arguments": arguments})
        return {"init": init, "tools": sorted(t["name"] for t in listed["result"]["tools"]), "call": called}
    except Exception as error:
        return {"error": repr(error)}
    finally:
        proc.stdin.close()
        try:
            proc.wait(5)
        except subprocess.TimeoutExpired:
            proc.kill()


def allowed(tool):
    """The last rule that fits decides."""
    return [rule["effect"] for rule in RULES if rule["action"] in ("*", tool) and rule["resource"] == "*"][-1] != "deny"


def run_turn(sid, mid, text):
    emit("session.inbox.delivered", {"sessionID": sid, "inboxID": mid})
    if text.startswith("CALL_MCP:"):
        _, tool, arguments = text.split(":", 2)
        directory = SESSIONS[sid]["location"]["directory"]
        entry = MCP.get(directory)
        result = mcp_exchange(entry, directory, tool, json.loads(arguments)) if entry else {"error": "no akort server"}
        log({"mcp_result": result, "sid": sid})
    if text == "ASK_QUESTION":
        for event in json.loads(json.dumps(ANSWERS["question"]["on" if allowed("question") else "off"]).replace("{session}", sid)):
            emit(event["type"], event["data"])
        if allowed("question"):
            return  # The real one waits for its form.
    emit("session.text.delta", {"sessionID": sid, "delta": "done"})
    emit("session.execution.succeeded", {"sessionID": sid})


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *args):
        pass

    def reply(self, status, body=None):
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def body(self):
        length = int(self.headers.get("Content-Length") or 0)
        return json.loads(self.rfile.read(length) or b"null")

    def authorized(self):
        if self.headers.get("Authorization") != AUTH:
            self.reply(401, {"_tag": "UnauthorizedError"})
            return False
        return True

    def route(self, method):
        if not self.authorized():
            return
        url = urlparse(self.path)
        parts = [unquote(p) for p in url.path.split("/") if p]
        query = {k: v[-1] for k, v in parse_qs(url.query).items()}
        if parts == ["api", "info"]:
            return self.reply(200, {**ANSWERS["info"]["body"], "pid": os.getpid()})
        if parts == ["api", "agent"]:
            log({"agents": query})
            named = os.path.isdir(query.get("location[directory]", ""))
            return self.reply(200, {"data": [{"id": "build", "mode": "primary", "permissions": RULES}] if named else []})
        if parts == ["api", "event"]:
            return self.stream()
        if parts[:3] == ["api", "experimental", "mcp"] and method == "PUT":
            config = self.body().get("config")
            folder = query.get("location[directory]", os.getcwd())
            named = ("location_not_an_object" if "location" in query else "config_missing" if config is None
                     else "taken" if os.path.isdir(folder) else "folder_missing")
            if named == "taken":
                MCP[folder] = config
            log({"mcp_put": parts[3], "query": query, "location": folder if named == "taken" else None, "config": config})
            return self.reply(ANSWERS["register"][named]["status"], ANSWERS["register"][named]["body"])
        if parts == ["api", "session"] and method == "POST":
            body = self.body()
            session = SESSIONS.setdefault(body["id"], {k: body.get(k) for k in ("id", "title", "metadata", "location")})
            session.update({k: body[k] for k in ("agent", "permissions") if k in body})
            return self.reply(200, {"data": session})
        if parts == ["api", "session"] and method == "GET":
            return self.reply(200, {"data": list(SESSIONS.values())})
        if parts == ["api", "session", "active"]:
            return self.reply(200, {"data": {}})
        if len(parts) == 3 and parts[:2] == ["api", "session"]:
            session = SESSIONS.get(parts[2])
            if session is None:
                return self.reply(404, {"_tag": "NotFound"})
            if method == "PATCH":
                body = self.body()
                for field in ("title", "metadata", "permissions"):
                    if body.get(field) is not None:
                        session[field] = body[field]
                return self.reply(204)
            return self.reply(200, {"data": session})
        if len(parts) >= 4 and parts[:2] == ["api", "session"]:
            sid, rest = parts[2], parts[3:]
            if rest == ["agent"]:
                answer = ANSWERS["session_agent"]["set" if sid in SESSIONS else "no_session"]
                if sid in SESSIONS:
                    SESSIONS[sid]["agent"] = self.body()["agent"]
                return self.reply(answer["status"], json.loads(json.dumps(answer["body"]).replace("{session}", sid)))
            if rest == ["prompt"]:
                body = self.body()
                MESSAGES.setdefault(sid, {})[body["id"]] = now_ms()
                log({"prompt": body["text"], "sid": sid})
                self.reply(200, {"data": {"id": body["id"], "sessionID": sid}})
                threading.Thread(target=run_turn, args=(sid, body["id"], body["text"]), daemon=True).start()
                return
            if rest == ["interrupt"]:
                return self.reply(200, {"interrupted": False})
            if rest == ["inbox"]:
                return self.reply(200, {"data": []})
            if rest == ["message"]:
                return self.reply(200, {"data": [], "cursor": {"previous": None, "next": None}})
            if len(rest) == 2 and rest[0] == "message":
                created = MESSAGES.get(sid, {}).get(rest[1])
                if created is None:
                    return self.reply(404, {"_tag": "NotFound"})
                return self.reply(200, {"data": {"id": rest[1], "type": "user", "time": {"created": created}}})
        self.reply(404, {"_tag": "NotFound", "path": self.path})

    def stream(self):
        subscriber = queue.Queue()
        with LOCK:
            SUBSCRIBERS.append(subscriber)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        try:
            self.wfile.write(b'data: {"type":"server.connected","data":{}}\n\n')
            self.wfile.flush()
            while True:
                try:
                    payload = subscriber.get(timeout=1)
                    self.wfile.write(f"data: {payload}\n\n".encode())
                except queue.Empty:
                    self.wfile.write(b": heartbeat\n\n")
                self.wfile.flush()
        except OSError:
            pass
        finally:
            with LOCK:
                SUBSCRIBERS.remove(subscriber)

    def do_GET(self):
        self.route("GET")

    def do_POST(self):
        self.route("POST")

    def do_PUT(self):
        self.route("PUT")

    def do_PATCH(self):
        self.route("PATCH")


def main():
    # Its own folder is never an agent's, so a registration that names none is seen.
    os.chdir("/")
    args = sys.argv[1:]
    assert args[:1] == ["serve"], args
    port = int(args[args.index("--port") + 1])
    probe = os.environ.get("FAKE_PROBE_PATH")
    log({
        "started": True,
        "config": CONFIG,
        "env_has_agent_token": "AKORT_AGENT_TOKEN" in os.environ,
        "password_in_env": bool(PASSWORD),
        "probe_visible": bool(probe) and os.path.exists(probe),
    })
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()


if __name__ == "__main__":
    main()
