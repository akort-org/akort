#!/usr/bin/env python3
"""Mock `codex app-server --listen unix://PATH`: codex v2 JSON-RPC over WebSocket on a Unix socket.

Threads stay loaded after their subscribers disconnect, as a detached host must for reattach.
Turn text drives the stream: words are echoed as deltas; `slow` streams for ~20s; `tool` runs a
command item; `edit` applies a file change; `reject` fails turn/start as invalid params; `pinned`
refuses turn/interrupt as an invalid request; `replay` repeats the previous turn's usage snapshot under
the new turn id first; `fail:KIND` ends the turn failed with a codex error (usage, rate, net, auth,
overload); `reject:KIND` refuses turn/start with that error as structured data; `burst` first streams
16 x 8 KiB deltas without pauses and holds `turn/steer` replies until the burst finishes; `status:X`
ends the turn with status X. A resumed thread replays its latest usage snapshot unless MOCK_RESUME_REPLAY=0;
`status:X` turns finish within one step; `aside` sends a message whole, without deltas; `late` answers
turn/start only after the turn is over; `busy` and `linger` make the host go on by itself afterwards (see own_turn).
turn/steer echoes
`steer<text>` into the running turn. `hangup` closes the client socket without replying while the
host keeps running; MOCK_IGNORE_SIGTERM ignores SIGTERM. `CALL_MCP:TOOL:JSON` starts the thread's
`mcp_servers.akort` server (`-c` overrides, then the thread's `config`) and runs initialize, tools/list
and one tools/call through it, appending the exchange to mcp.jsonl. Files live beside the socket; every
request is appended to requests.jsonl and the parsed `-c` overrides are written to cli.json.
"""

import asyncio
import base64
import hashlib
import json
import os
import queue
import re
import signal
import struct
import subprocess
import sys
import threading
import time
import uuid

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


# The folders that `-c projects={"/folder"={trust_level="untrusted"}}` names.
UNTRUSTED = set()


def parse_args():
    args = sys.argv[1:]
    if not args or args[0] != "app-server" or "--listen" not in args:
        sys.exit(f"usage: app-server --listen unix://PATH [-c key=value]... (got {args})")
    url = args[args.index("--listen") + 1]
    if not url.startswith("unix://"):
        sys.exit(f"unsupported --listen {url}")
    overrides = {}
    for i, arg in enumerate(args):
        if arg == "-c":
            key, value = args[i + 1].split("=", 1)
            if key == "projects":
                names = re.findall(r'("(?:[^"\\]|\\.)*")=\{trust_level="untrusted"\}', value)
                UNTRUSTED.update(json.loads(name) for name in names)
                continue
            overrides[key] = json.loads(value)
    return url[len("unix://"):], overrides


SOCKET, CLI_CONFIG = parse_args()
# A contained host starts in its worktree; its own state stays beside the socket.
os.chdir(os.path.dirname(SOCKET))
threads = {}
background_tasks = set()


class Thread:
    def __init__(self, thread_id, source, cwd, config):
        self.id = thread_id
        self.source = source
        self.cwd = cwd
        self.config = dict(CLI_CONFIG, **(config or {}))
        self.subscribers = set()
        self.turns = {}
        self.total = {}
        self.usage = None
        self.status = {}
        self.lingering = None

    def json(self):
        return {
            "id": self.id,
            "threadSource": self.source,
            "cwd": self.cwd,
            "ephemeral": False,
            "preview": "",
            "turns": [],
        }


class Conn:
    def __init__(self, reader, writer):
        self.reader = reader
        self.writer = writer
        self.initialized = False
        self.open = True

    def send(self, message):
        if not self.open:
            return
        data = json.dumps(message).encode()
        header = bytes([0x81])
        if len(data) < 126:
            header += bytes([len(data)])
        elif len(data) < 65536:
            header += bytes([126]) + struct.pack(">H", len(data))
        else:
            header += bytes([127]) + struct.pack(">Q", len(data))
        self.writer.write(header + data)

    async def read_frame(self):
        b0, b1 = await self.reader.readexactly(2)
        opcode = b0 & 0x0F
        if not b1 & 0x80:
            raise ConnectionError("client frame not masked")
        length = b1 & 0x7F
        if length == 126:
            (length,) = struct.unpack(">H", await self.reader.readexactly(2))
        elif length == 127:
            (length,) = struct.unpack(">Q", await self.reader.readexactly(8))
        mask = await self.reader.readexactly(4)
        payload = bytes(b ^ mask[i % 4] for i, b in enumerate(await self.reader.readexactly(length)))
        return opcode, payload


def notify(thread, method, params):
    for conn in list(thread.subscribers):
        conn.send({"method": method, "params": params})


FAILURES = {
    "usage": ("You've hit your usage limit. Try again in 2 days 3 hours 5 minutes.", "usageLimitExceeded"),
    "rate": ("Rate limit reached. Please try again in 20s.", "rateLimitExceeded"),
    "net": ("error sending request", {"httpConnectionFailed": {"httpStatusCode": None}}),
    "auth": ("Incorrect API key provided", "unauthorized"),
    "overload": ("Selected model is at capacity", "serverOverloaded"),
}


def log_request(message):
    with open("requests.jsonl", "a") as log:
        log.write(json.dumps(message) + "\n")


def mcp_exchange(config, tool, arguments):
    """Starts `mcp_servers.akort` as codex would and runs initialize, tools/list and one tools/call."""
    command = config.get("mcp_servers.akort.command")
    if command is None:
        return {"error": "thread was given no akort mcp server"}
    env = dict(os.environ)
    env.update(config.get("mcp_servers.akort.env") or {})
    with open("bridge.stderr", "a") as stderr:
        proc = subprocess.Popen([command, *config.get("mcp_servers.akort.args", [])], stdin=subprocess.PIPE,
                                stdout=subprocess.PIPE, stderr=stderr, env=env, text=True)
    lines = queue.Queue()
    threading.Thread(target=lambda: [lines.put(line) for line in proc.stdout], daemon=True).start()

    def send_line(message):
        proc.stdin.write(json.dumps(message) + "\n")
        proc.stdin.flush()

    def rpc(mid, method, rpc_params):
        send_line({"jsonrpc": "2.0", "id": mid, "method": method, "params": rpc_params})
        while True:
            message = json.loads(lines.get(timeout=20))
            if message.get("id") == mid:
                return message

    try:
        init = rpc(1, "initialize", {"protocolVersion": "2025-03-26", "capabilities": {},
                                     "clientInfo": {"name": "mock-codex", "version": "0"}})
        send_line({"jsonrpc": "2.0", "method": "notifications/initialized"})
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


async def call_mcp(thread, turn_id, words):
    for word in words:
        if word.startswith("CALL_MCP:"):
            _, tool, arguments = word.split(":", 2)
            result = await asyncio.get_running_loop().run_in_executor(
                None, mcp_exchange, thread.config, tool, json.loads(arguments))
            with open("mcp.jsonl", "a") as log:
                log.write(json.dumps({"threadId": thread.id, "turnId": turn_id, "result": result}) + "\n")


def own_turn(thread):
    """Begins a turn that nobody asked for, as 0.180.0 does for a goal, and returns its id: its first item is not a userMessage."""
    turn_id = str(uuid.uuid4())
    ids = {"threadId": thread.id, "turnId": turn_id}
    notify(thread, "turn/started", {"threadId": thread.id, "turn": {"id": turn_id, "status": "inProgress", "items": []}})
    for item_id, delta in ((f"own-{turn_id}", True), (f"whole-{turn_id}", False)):
        item = {"type": "agentMessage", "id": item_id, "text": "nobody asked"}
        notify(thread, "item/started", dict(ids, item=item, startedAtMs=0))
        if delta:
            notify(thread, "item/agentMessage/delta", dict(ids, itemId=item_id, delta="nobody asked"))
        notify(thread, "item/completed", dict(ids, item=item, completedAtMs=0))
    notify(thread, "thread/tokenUsage/updated", dict(ids, tokenUsage={"last": {"totalTokens": 14}, "total": {"totalTokens": 56}}))
    return turn_id


def end_own_turn(thread, turn_id):
    notify(thread, "turn/completed", {"threadId": thread.id, "turn": {"id": turn_id, "status": "completed", "items": [], "error": None}})


def join_own_turn(thread, text, client_id):
    """A message that comes while codex's own turn runs joins it, as in 0.180.0, and is answered there."""
    turn_id, thread.lingering = thread.lingering, None
    ids = {"threadId": thread.id, "turnId": turn_id}
    asked = {"type": "userMessage", "id": f"ask-{turn_id}", "clientId": client_id, "content": [{"type": "text", "text": text}]}
    notify(thread, "item/started", dict(ids, item=asked, startedAtMs=0))
    for i, word in enumerate(text.split()):
        notify(thread, "item/agentMessage/delta", dict(ids, itemId=f"msg-{turn_id}", delta=f"{word}#{i} "))
    end_own_turn(thread, turn_id)
    return turn_id


async def run_turn(thread, turn_id, text, client_id, burst_done=None):
    started = time.monotonic()
    words = text.split() or ["empty"]
    await call_mcp(thread, turn_id, words)
    slow = words[0] == "slow"
    item_id = f"msg-{turn_id}"
    status = "completed"
    error = None
    for word in words:
        if word.startswith("fail:"):
            text_of, info = FAILURES[word[len("fail:"):]]
            status = "failed"
            error = {"message": text_of, "codexErrorInfo": info, "additionalDetails": None}
    pause = 0.05 if slow else 0.03
    for word in words:
        if word.startswith("status:"):
            status = word[len("status:"):]
            pause = None
    thread.status[turn_id] = "inProgress"
    notify(thread, "turn/started", {"threadId": thread.id, "turn": {"id": turn_id, "status": "inProgress", "items": []}})
    asked = {"type": "userMessage", "id": f"ask-{turn_id}", "clientId": client_id, "content": [{"type": "text", "text": text}]}
    notify(thread, "item/started", {"threadId": thread.id, "turnId": turn_id, "item": asked, "startedAtMs": 0})
    notify(thread, "item/completed", {"threadId": thread.id, "turnId": turn_id, "item": asked, "completedAtMs": 0})
    try:
        if "tool" in words:
            item = {"type": "commandExecution", "id": f"cmd-{turn_id}", "command": "echo hi", "cwd": thread.cwd,
                    "status": "inProgress", "commandActions": []}
            notify(thread, "item/started", {"threadId": thread.id, "turnId": turn_id, "item": item, "startedAtMs": 0})
            done = dict(item, status="completed", aggregatedOutput="hi\n", exitCode=0, durationMs=7)
            notify(thread, "item/completed", {"threadId": thread.id, "turnId": turn_id, "item": done, "completedAtMs": 0})
        if "edit" in words:
            change = {"path": "src/lib.rs", "kind": {"type": "update"}, "diff": "--- a\n+++ b\n@@\n-old\n+new\n+more\n"}
            item = {"type": "fileChange", "id": f"edit-{turn_id}", "changes": [change], "status": "completed"}
            notify(thread, "item/completed", {"threadId": thread.id, "turnId": turn_id, "item": item, "completedAtMs": 0})
        if "aside" in words:
            # As 0.180.0 sends the words of its tool `send_message_to_user_async`: whole, without a delta.
            aside = {"type": "agentMessage", "id": f"aside-{turn_id}", "text": "made-up words", "phase": "final_answer", "delivery": "async", "questions": None}
            notify(thread, "item/started", {"threadId": thread.id, "turnId": turn_id, "item": aside, "startedAtMs": 0})
            notify(thread, "item/completed", {"threadId": thread.id, "turnId": turn_id, "item": aside, "completedAtMs": 0})
        if "burst" in words:
            try:
                for i in range(16):
                    notify(thread, "item/agentMessage/delta", {"threadId": thread.id, "turnId": turn_id, "itemId": item_id,
                                                               "delta": f"burst#{i} " + "x" * 8192 + " "})
                    await asyncio.sleep(0)
            finally:
                if burst_done is not None:
                    burst_done.set()
        count = 400 if slow else len(words)
        for i in range(count):
            delta = f"{words[i % len(words)]}#{i} "
            notify(thread, "item/agentMessage/delta", {"threadId": thread.id, "turnId": turn_id, "itemId": item_id, "delta": delta})
            if pause:
                await asyncio.sleep(pause)
        last = {"inputTokens": 100 + len(text), "cachedInputTokens": 0, "outputTokens": count,
                "reasoningOutputTokens": 0, "totalTokens": 100 + len(text) + count}
        for field, value in last.items():
            thread.total[field] = thread.total.get(field, 0) + value
        usage = {"threadId": thread.id, "turnId": turn_id, "tokenUsage": {"last": last, "total": dict(thread.total)}}
        if "replay" in words and thread.usage:
            notify(thread, "thread/tokenUsage/updated", dict(thread.usage, turnId=turn_id))
        thread.usage = usage
        notify(thread, "thread/tokenUsage/updated", usage)
        if "resend" in words:
            # A rate-limit-only refresh repeats the snapshot: same `last`, unchanged cumulative `total`.
            notify(thread, "thread/tokenUsage/updated", usage)
    except asyncio.CancelledError:
        status = "interrupted"
    if burst_done is not None:
        burst_done.set()
    thread.turns.pop(turn_id, None)
    thread.status[turn_id] = status
    turn = {"id": turn_id, "status": status, "items": [], "error": error,
            "durationMs": int((time.monotonic() - started) * 1000)}
    notify(thread, "turn/completed", {"threadId": thread.id, "turn": turn})
    if "busy" in words:
        for _ in range(5):
            end_own_turn(thread, own_turn(thread))
    if "linger" in words:
        thread.lingering = own_turn(thread)


def handle(conn, message):
    method = message.get("method")
    params = message.get("params") or {}
    if "id" not in message:
        return
    log_request(message)

    def reply(result):
        conn.send({"id": message["id"], "result": result})

    def error(code, text, data=None):
        failure = {"code": code, "message": text}
        if data is not None:
            failure["data"] = data
        conn.send({"id": message["id"], "error": failure})

    if method == "initialize":
        conn.initialized = True
        return reply({"userAgent": "mock-codex/0.200.0", "codexHome": os.getcwd(), "platformFamily": "unix", "platformOs": "linux"})
    if not conn.initialized:
        return error(-32002, "Not initialized")
    if method == "config/read" and params.get("includeLayers"):
        # As 0.145.0 and 0.180.0 answer. MOCK_SLIP: the settings of the project count all the same, now or from the start.
        # A file `slip` beside the socket says so later, while the host runs.
        slip = os.environ.get("MOCK_SLIP")
        if os.path.exists("slip"):
            with open("slip") as file:
                slip = file.read()
        if slip == "no answer":
            return error(-32603, "internal error")
        if slip == "no layers":
            return reply({"config": {}, "origins": {}})
        cwd, layers = params["cwd"], [{"name": {"type": "sessionFlags"}, "config": {}, "version": "1"},
                                 {"name": {"type": "user", "file": "/config.toml"}, "config": {}, "version": "1"}]
        if slip == "new kind":
            layers.append({"name": {"type": "workspace"}, "config": {}, "version": "1"})
        folder = os.path.join(cwd, ".codex")
        if os.path.isdir(folder):
            off = f"{cwd} is marked as untrusted in the effective configuration."
            if slip == "from the start" or cwd not in UNTRUSTED:
                off = f"To load project-local config, hooks, and exec policies, add {cwd} as a trusted project."
            if slip == "now":
                off = None
            layers.append({"name": {"type": "project", "dotCodexFolder": folder}, "config": {}, "disabledReason": off})
        return reply({"config": {}, "origins": {}, "layers": layers})
    if method == "fs/readFile":
        try:
            with open(params["path"], "rb") as file:
                return reply({"dataBase64": base64.b64encode(file.read()).decode()})
        except OSError as failure:
            return error(-32603, str(failure))
    if method == "thread/start":
        thread = Thread(str(uuid.uuid4()), params.get("threadSource"), params.get("cwd"), params.get("config"))
        threads[thread.id] = thread
        thread.subscribers.add(conn)
        if os.environ.get("MOCK_START_ERROR_AFTER_CREATE"):
            with open("omit-thread-list", "w") as marker:
                marker.write(thread.id)
            return error(-32603, "internal error after registration")
        reply({"thread": thread.json(), "model": params.get("model") or "mock", "modelProvider": "mock",
               "cwd": thread.cwd, "approvalPolicy": params.get("approvalPolicy"), "approvalsReviewer": "user",
               "sandbox": {"type": "workspaceWrite"}})
        return notify(thread, "thread/started", {"thread": thread.json()})
    if method == "config/read" and not os.environ.get("MOCK_NO_CONFIG_READ"):
        # As 0.180.0 answers: what nobody set is null or missing. MOCK_KEEPS_ON names settings that have no effect.
        config = {k: v for k, v in CLI_CONFIG.items() if k not in os.environ.get("MOCK_KEEPS_ON", "").split(",")}
        agents = config.get("agents.enabled")
        goals = config.get("features.goals")
        return reply({"config": {
            "model": None,
            "agents": None if agents is None else {"enabled": agents, "max_concurrent_threads_per_session": None},
            "features": {"memories": False} if goals is None else {"goals": goals, "memories": False},
        }, "origins": {setting: {"name": {"type": "sessionFlags"}} for setting in config}})
    thread = threads.get(params.get("threadId"))
    if method == "thread/loaded/list":
        return reply({"data": [] if os.path.exists("omit-thread-list") else list(threads), "nextCursor": None})
    if thread is None:
        return error(-32600, f"thread not found: {params.get('threadId')}")
    if method == "thread/resume":
        if params.get("config") is not None:
            thread.config = dict(CLI_CONFIG, **params["config"])
        thread.subscribers.add(conn)
        reply({"thread": thread.json(), "model": "mock", "modelProvider": "mock", "cwd": thread.cwd,
               "approvalPolicy": "never", "approvalsReviewer": "user", "sandbox": {"type": "workspaceWrite"}})
        if thread.usage and os.environ.get("MOCK_RESUME_REPLAY") != "0":
            conn.send({"method": "thread/tokenUsage/updated", "params": thread.usage})
        return
    if method == "thread/read":
        return reply({"thread": thread.json()})
    if method == "thread/turns/list":
        data = [{"id": turn_id, "status": status, "items": [], "itemsView": "notLoaded", "error": None}
                for turn_id, status in reversed(list(thread.status.items()))]
        return reply({"data": data, "nextCursor": None})
    if method == "thread/unsubscribe":
        thread.subscribers.discard(conn)
        return reply({"status": "unsubscribed"})
    if method == "turn/start":
        turn_id = str(uuid.uuid4())
        text = " ".join(part.get("text", "") for part in params.get("input", []))
        for word in text.split():
            if word.startswith("reject:"):
                reason, info = FAILURES[word[len("reject:"):]]
                return error(-32600, reason, {"codexErrorInfo": info})
        if "reject" in text.split():
            return error(-32602, "invalid params: input rejected")
        if "hangup" in text.split():
            raise ConnectionError("hangup")
        words = text.split()
        client_id = params.get("clientUserMessageId")
        joined = thread.lingering is not None
        if joined:
            turn_id = join_own_turn(thread, text, client_id)
        answer = {"turn": {"id": turn_id, "status": "inProgress", "items": [], "error": None}}
        if "late" not in words:
            reply(answer)
        if joined:
            return
        burst_done = asyncio.Event() if "burst" in words else None
        task = asyncio.get_running_loop().create_task(run_turn(thread, turn_id, text, client_id, burst_done))
        if "late" in words:
            task.add_done_callback(lambda _: reply(answer))
        task.pinned = "pinned" in words
        task.burst_done = burst_done
        if burst_done is not None:
            # Also for a turn that is cancelled before its flood begins.
            task.add_done_callback(lambda _: burst_done.set())
        thread.turns[turn_id] = task
        return
    if method == "turn/steer":
        turn_id = params.get("expectedTurnId")
        task = thread.turns.get(turn_id)
        if task is None:
            return error(-32600, "expected turn is not the active turn")
        text = " ".join(part.get("text", "") for part in params.get("input", []))

        def finish_steer():
            if not conn.open:
                return
            if turn_id not in thread.turns:
                return error(-32600, "expected turn is not the active turn")
            notify(thread, "item/agentMessage/delta", {"threadId": thread.id, "turnId": turn_id,
                                                       "itemId": f"msg-{turn_id}", "delta": f"steer<{text}> "})
            return reply({"turnId": turn_id})

        if task.burst_done is not None and not task.burst_done.is_set():
            async def wait_then_steer():
                await task.burst_done.wait()
                finish_steer()

            waiter = asyncio.get_running_loop().create_task(wait_then_steer())
            background_tasks.add(waiter)
            waiter.add_done_callback(background_tasks.discard)
            return
        return finish_steer()
    if method == "turn/interrupt":
        task = thread.turns.get(params.get("turnId"))
        if task is None:
            return error(-32600, "no such running turn")
        if task.pinned:
            return error(-32600, "turn cannot be interrupted")
        task.cancel()
        return reply({})
    return error(-32601, f"method not found: {method}")


async def serve(reader, writer):
    request = await reader.readuntil(b"\r\n\r\n")
    headers = dict(
        line.split(": ", 1) for line in request.decode().split("\r\n")[1:] if ": " in line
    )
    key = headers.get("Sec-WebSocket-Key", "")
    accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
    writer.write(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
        f"Sec-WebSocket-Accept: {accept}\r\n\r\n".encode()
    )
    conn = Conn(reader, writer)
    try:
        while True:
            opcode, payload = await conn.read_frame()
            if opcode == 0x8:
                break
            if opcode == 0x9:
                writer.write(bytes([0x8A, len(payload)]) + payload)
                continue
            if opcode == 0x1:
                handle(conn, json.loads(payload))
    except (asyncio.IncompleteReadError, ConnectionError):
        pass
    finally:
        conn.open = False
        for thread in threads.values():
            thread.subscribers.discard(conn)
        writer.close()


async def watchdog():
    deadline = time.monotonic() + 300
    while os.path.exists(SOCKET) and time.monotonic() < deadline:
        await asyncio.sleep(0.5)
    os._exit(0)


async def main():
    if os.environ.get("MOCK_IGNORE_SIGTERM"):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    with open("cli.json", "w") as cli:
        json.dump({"overrides": CLI_CONFIG, "host_env_has_agent_token": "AKORT_AGENT_TOKEN" in os.environ,
                   "untrusted": sorted(UNTRUSTED)}, cli)
    server = await asyncio.start_unix_server(serve, path=SOCKET)
    asyncio.get_running_loop().create_task(watchdog())
    async with server:
        await server.serve_forever()


asyncio.run(main())
