#!/usr/bin/python3
"""Loopback test server with a non-exec wrapper and a drainable descendant."""

import json
import os
import signal
import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


def register():
    pid = os.getpid()
    stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    path = Path(f"process-{pid}.tmp")
    path.write_text(json.dumps({
        "pid": pid, "pgid": os.getpgrp(), "ticks": int(stat[19]),
        "log": os.readlink("/proc/self/fd/1"),
    }))
    path.rename(f"process-{pid}.json")
    signal.alarm(90)


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        startup_path = os.environ.get("STARTUP_PROBE")
        if startup_path and self.path in (startup_path, "/health"):
            status = 200 if self.path == "/health" or Path("startup-ready").exists() else 204
            if self.path == startup_path:
                with Path("startup-probes").open("a") as probes:
                    probes.write(f"{status} {int('Authorization' in self.headers)}\n")
            self.send_response(status)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if self.path not in ("/ready-test", "/inspect"):
            self.send_error(404)
            return
        body = json.dumps({
            "argv": sys.argv[1:], "pid": os.getpid(), "pgid": os.getpgrp(),
            "cwd": os.getcwd(), "bind": list(self.server.server_address),
            "PORT": os.environ["PORT"], "CUDA_VISIBLE_DEVICES": os.environ.get("CUDA_VISIBLE_DEVICES"),
            "DEVICE": os.environ.get("DEVICE"), "PASSED": os.environ.get("WG_TEST_PASS"),
            "canary_leaked": "WG_TEST_CANARY" in os.environ or "WITCHGRID_SHARED_SECRET" in os.environ,
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def drain(_signal, _frame):
    Path("draining").touch()
    time.sleep(float(os.environ.get("DRAIN", "0.15")))
    Path("drained").write_text("done")
    raise SystemExit(0)


register()
child = os.fork()
if child == 0:
    register()
    signal.signal(signal.SIGTERM, drain)
    if os.environ.get("STARTUP_PROBE"):
        while not Path("startup-bind").exists():
            time.sleep(0.02)
    with HTTPServer(("127.0.0.1", int(os.environ["PORT"])), Handler) as server:
        server.serve_forever()
    raise SystemExit(0)

# Leave the worker to finish its drain, then reap it in the normal shutdown
# path. Both processes are targets of the group's single TERM signal.
signal.signal(signal.SIGTERM, lambda *_: None)
os.waitpid(child, 0)
