#!/usr/bin/python3
"""Local-service fixture: records its launch (argv, full environment, cwd,
session, stdio) to $DUMP_DIR/dump-<label>.json, then optionally listens on
$PORT after $LISTEN_AFTER seconds. Leaves a marker in $DUMP_DIR so the
parity fixture can identify (and, if needed, kill) exactly this process."""

import json
import os
import signal
import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

directory = Path(os.environ["DUMP_DIR"])
pid = os.getpid()
stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()


def link(fd):
    try:
        return os.readlink(f"/proc/self/fd/{fd}")
    except OSError:
        return None


record = {
    "argv": sys.argv[1:], "env": dict(os.environ), "cwd": os.getcwd(),
    "pid": pid, "pgid": os.getpgrp(), "sid": os.getsid(0),
    "stdin": link(0), "stdout_is_stderr": link(1) == link(2),
}
label = os.environ.get("DUMP_LABEL", "unlabeled")
(directory / f"dump-{label}.tmp").write_text(json.dumps(record))
(directory / f"dump-{label}.tmp").rename(directory / f"dump-{label}.json")
marker = directory / f"process-{pid}.json"
marker.write_text(json.dumps({"pid": pid, "pgid": os.getpgrp(), "ticks": int(stat[19]), "log": link(1)}))
signal.alarm(90)
print(f"launched {label}", flush=True)


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *args):
        pass


after = os.environ.get("LISTEN_AFTER")
if after is None:
    while True:
        time.sleep(1)
time.sleep(float(after))
with HTTPServer(("127.0.0.1", int(os.environ["PORT"])), Handler) as server:
    server.serve_forever()
