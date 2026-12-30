#!/usr/bin/env python3
"""An `opencode serve` that answers `/api/model` from `$HOME/answers.json` and records what it was started with and each request."""
import base64
import json
import os
import subprocess
import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

HOME = os.environ["HOME"]
AUTH = "Basic " + base64.b64encode(f"opencode:{os.environ['OPENCODE_SERVER_PASSWORD']}".encode()).decode()
with open(os.path.join(HOME, "answers.json")) as source:
    ANSWERS = json.load(source)

helper = subprocess.Popen(["sleep", "60"])
with open(os.path.join(HOME, "started.json"), "w") as out:
    json.dump({"args": sys.argv[1:], "pids": [os.getpid(), helper.pid], "cwd": os.getcwd(), "env": dict(os.environ)}, out)

if ANSWERS == "exit":
    sys.exit(3)


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        with open(os.path.join(HOME, "asked"), "a") as asked:
            asked.write(".")
        if ANSWERS == "hang":
            time.sleep(60)
        authorized = self.headers.get("Authorization") == AUTH and self.path == "/api/model"
        status, body = (ANSWERS.pop(0) if len(ANSWERS) > 1 else ANSWERS[0]) if authorized else (401, {})
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


HTTPServer(("127.0.0.1", int(sys.argv[sys.argv.index("--port") + 1])), Handler).serve_forever()
