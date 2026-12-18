#!/usr/bin/env python3
# Mock ACP agent for provider_adapters_e2e: logs every message it reads and plays scripted turns.
import json
import os
import queue
import subprocess
import sys
import threading
import time

LOG = os.environ["MOCK_ACP_LOG"]
STORE = os.environ["MOCK_ACP_STORE"]
LOAD_SESSION = "--load-session" in sys.argv
MULTIPLEX = "--multiplex" in sys.argv


def flag(name):
    prefix = f"--{name}="
    return next((arg[len(prefix):] for arg in sys.argv if arg.startswith(prefix)), None)


# Reported models: `--model-config` as an ACP `model` select option, `--model-legacy` as `models.currentModelId`.
MODEL_CONFIG = flag("model-config")
MODEL_LEGACY = flag("model-legacy")
# Written right behind the `session/new` answer, before any prompt is read.
POST_NEW_MODEL = flag("post-new-model")

write_lock = threading.Lock()
log_lock = threading.Lock()
pending = {}
cancels = {}
next_request = [0]
sessions = []
# `mcpServers` each session/new and session/load handed over, by session id.
mcp_servers = {}


def log(entry):
    entry["pid"] = os.getpid()
    with log_lock, open(LOG, "a") as f:
        f.write(json.dumps(entry) + "\n")


def send(message):
    with write_lock:
        sys.stdout.write(json.dumps(message) + "\n")
        sys.stdout.flush()


def update(session_id, body):
    send({"jsonrpc": "2.0", "method": "session/update",
          "params": {"sessionId": session_id, "update": body}})


def model_option(model):
    return [{"id": "model", "name": "Model", "category": "model", "type": "select",
             "currentValue": model, "options": [{"value": model, "name": model}]}]


def session_state(sid):
    state = {"sessionId": sid}
    if MODEL_CONFIG:
        state["configOptions"] = model_option(MODEL_CONFIG)
    if MODEL_LEGACY:
        state["models"] = {"currentModelId": MODEL_LEGACY,
                           "availableModels": [{"modelId": MODEL_LEGACY, "name": MODEL_LEGACY}]}
    return state


def chunk(session_id, text):
    update(session_id, {"sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": text}})


def ask(method, params):
    next_request[0] += 1
    rid = f"agent-{next_request[0]}"
    done = threading.Event()
    pending[rid] = [done, None]
    send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
    done.wait(30)
    return pending.pop(rid)[1]


def mcp_exchange(sid, tool, arguments):
    """Starts the session's `akort` MCP server as an ACP client would and runs initialize, tools/list and one tools/call."""
    entry = next((s for s in mcp_servers.get(sid) or [] if s.get("name") == "akort"), None)
    if entry is None:
        return {"error": "session was given no akort mcpServer"}
    env = dict(os.environ)
    env.update({e["name"]: e["value"] for e in entry.get("env", [])})
    with open(os.path.join(STORE, "bridge.stderr"), "a") as stderr:
        proc = subprocess.Popen([entry["command"], *entry.get("args", [])], stdin=subprocess.PIPE,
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
                                     "clientInfo": {"name": "mock-acp", "version": "0"}})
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


def prompt(rid, params):
    sid = params["sessionId"]
    last = params["prompt"][-1].get("text", "")
    if last.startswith("CALL_MCP:"):
        _, tool, arguments = last.split(":", 2)
        result = mcp_exchange(sid, tool, json.loads(arguments))
        log({"mcp_result": result, "sid": sid})
        chunk(sid, "mcp:" + json.dumps(result, sort_keys=True))
    elif last.startswith("SETMODEL:"):
        update(sid, {"sessionUpdate": "config_option_update",
                     "configOptions": model_option(last.split(":", 1)[1].split()[0])})
        chunk(sid, "model set")
    elif last.startswith("MIDTURN_SETMODEL:"):
        chunk(sid, "under the first model")
        update(sid, {"sessionUpdate": "config_option_update",
                     "configOptions": model_option(last.split(":", 1)[1].split()[0])})
        chunk(sid, "under the switched model")
    elif last.startswith("CLEARMODEL"):
        update(sid, {"sessionUpdate": "config_option_update", "configOptions": []})
        chunk(sid, "model withdrawn")
    elif last.startswith("POST_REPLY_SETMODEL:"):
        # The prompt's answer and the switch share one write, so the switch is on the wire right behind it.
        with write_lock:
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid,
                                         "result": {"stopReason": "end_turn"}}) + "\n")
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": sid, "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": model_option(last.split(":", 1)[1].split()[0])}}}) + "\n")
            sys.stdout.flush()
        return
    elif "PERMISSION" in last:
        answer = ask("session/request_permission", {
            "sessionId": sid,
            "toolCall": {"toolCallId": "perm-1", "title": "rm -rf /"},
            "options": [
                {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                {"optionId": "no", "name": "Reject", "kind": "reject_once"},
            ],
        })
        log({"permission_answer": answer})
        chunk(sid, "permission:" + json.dumps(answer, sort_keys=True))
    elif last.startswith("FAIL "):
        send({"jsonrpc": "2.0", "id": rid, "error": json.loads(last[5:])})
        return
    elif last.startswith("FAILEOF "):
        send({"jsonrpc": "2.0", "id": rid, "error": json.loads(last[8:])})
        os._exit(0)
    elif "DIEONCANCEL" in last:
        event = threading.Event()
        cancels[sid] = event
        chunk(sid, "dying")
        event.wait(30)
        os._exit(0)
    elif "STUBBORN" in last:
        chunk(sid, "stubborn")
        threading.Event().wait(30)
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        return
    elif "SLOW" in last:
        event = threading.Event()
        cancels[sid] = event
        chunk(sid, "working")
        cancelled = event.wait(30)
        cancels.pop(sid, None)
        send({"jsonrpc": "2.0", "id": rid,
              "result": {"stopReason": "cancelled" if cancelled else "end_turn"}})
        return
    else:
        update(sid, {"sessionUpdate": "tool_call", "toolCallId": "call-1",
                     "title": "read_file", "rawInput": {"path": "a.rs"}})
        chunk(sid, f"echo[{sid}]:{last}")
    send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})


def answer_deaf(rid):
    while not os.path.exists(os.path.join(STORE, "answer")):
        time.sleep(0.02)
    send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})


def handle(message):
    log({"recv": message})
    method = message.get("method")
    rid = message.get("id")
    params = message.get("params") or {}
    if method is None:
        entry = pending.get(rid)
        if entry is not None:
            entry[1] = message.get("result", message.get("error"))
            entry[0].set()
        return
    if method == "initialize":
        caps = {"loadSession": LOAD_SESSION}
        if MULTIPLEX:
            caps["_meta"] = {"multiplexSessions": True}
        send({"jsonrpc": "2.0", "id": rid,
              "result": {"protocolVersion": 1, "agentCapabilities": caps}})
    elif method == "session/new":
        if sessions and not MULTIPLEX:
            send({"jsonrpc": "2.0", "id": rid,
                  "error": {"code": -32000, "message": "single-session agent"}})
            return
        sid = f"sess-{os.getpid()}-{len(sessions) + 1}"
        sessions.append(sid)
        mcp_servers[sid] = params.get("mcpServers")
        open(os.path.join(STORE, sid), "w").close()
        if POST_NEW_MODEL:
            with write_lock:
                sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid,
                                             "result": session_state(sid)}) + "\n")
                sys.stdout.write(json.dumps({
                    "jsonrpc": "2.0", "method": "session/update",
                    "params": {"sessionId": sid, "update": {
                        "sessionUpdate": "config_option_update",
                        "configOptions": model_option(POST_NEW_MODEL)}}}) + "\n")
                sys.stdout.flush()
            return
        send({"jsonrpc": "2.0", "id": rid, "result": session_state(sid)})
    elif method == "session/load":
        sid = params["sessionId"]
        if not LOAD_SESSION or not os.path.exists(os.path.join(STORE, sid)):
            send({"jsonrpc": "2.0", "id": rid,
                  "error": {"code": -32002, "message": "unknown session"}})
            return
        sessions.append(sid)
        mcp_servers[sid] = params.get("mcpServers")
        chunk(sid, "history replayed during load")
        state = session_state(sid)
        del state["sessionId"]
        send({"jsonrpc": "2.0", "id": rid, "result": state or None})
    elif method == "session/prompt":
        if "DEAF" in params["prompt"][-1].get("text", ""):
            # Stops reading stdin until `store/resume` exists; answers once `store/answer` does.
            sid = params["sessionId"]
            chunk(sid, "deaf")
            threading.Thread(target=answer_deaf, args=(rid,), daemon=True).start()
            while not os.path.exists(os.path.join(STORE, "resume")):
                time.sleep(0.02)
            return
        if "WEDGE" in params["prompt"][-1].get("text", ""):
            # Answers, then stops reading stdin, so later writes pile up in the pipe.
            send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
            time.sleep(60)
            return
        threading.Thread(target=prompt, args=(rid, params), daemon=True).start()
    elif method == "session/cancel":
        # A cancel with no SLOW prompt in flight is a no-op, as the ACP spec requires.
        event = cancels.get(params["sessionId"])
        if event is not None:
            event.set()
    elif rid is not None:
        send({"jsonrpc": "2.0", "id": rid,
              "error": {"code": -32601, "message": method}})


log({"host_env_has_agent_token": "AKORT_AGENT_TOKEN" in os.environ})

for line in sys.stdin:
    line = line.strip()
    if line:
        handle(json.loads(line))
