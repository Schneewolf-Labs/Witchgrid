#!/usr/bin/python3
"""A local service whose process group cannot be emptied by SIGKILL.

leader (group G) forks a keeper; the keeper forks a child that exits at once,
then moves itself into its own process group and never reaps that child. The
zombie stays a member of G until the keeper dies, so kill(-G, 0) keeps
succeeding after the leader is killed: the unprivileged stand-in for a group
stuck in uninterruptible sleep. The keeper writes keeper.json (pid, ticks) so
the test can release the zombie by killing the keeper through a pidfd.
"""

import json
import os
import signal
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


def ticks(pid):
    return int(Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19])


keeper = os.fork()
if keeper == 0:
    zombie = os.fork()
    if zombie == 0:
        os._exit(0)
    os.setpgid(0, 0)  # leave G; the zombie child stays in G
    me = os.getpid()
    Path("keeper.tmp").write_text(json.dumps({"pid": me, "ticks": ticks(me), "zombie": zombie}))
    Path("keeper.tmp").rename("keeper.json")
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    signal.alarm(120)  # never outlive a broken test by much (SIGALRM terminates)
    while True:
        time.sleep(3600)


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *args):
        pass


with HTTPServer(("127.0.0.1", int(os.environ["PORT"])), Handler) as server:
    server.serve_forever()
