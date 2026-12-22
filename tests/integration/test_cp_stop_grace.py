"""Run the Hemlock CP (and optionally the pinned v0.9.7 CP) against a recording agent.

WITCHGRID_CP_BIN is the CP under test (absolute path; default cp/witchgrid-cp,
build it with `hemlockc cp.hml -o witchgrid-cp` in cp/). Set
WITCHGRID_HEMLOCK_CP_ORACLE to the absolute path of the v0.9.7 release
witchgrid-cp-linux-x86_64 to also pin that release's behaviour (dropping
grace_s); that case is skipped when the variable is unset.
Run with python3 -I tests/integration/test_cp_stop_grace.py from the repo root.
"""

import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import threading
import time
import unittest


CP_SHA256 = "3c30cf3e3578749263eae400946a9103e5fed34d2a1f8e9112f595fe681259de"
HOST = "127.0.0.1"
STOP = "/services/stop"
SERVICE = {"node_id": "offline-node", "id": "fake-service"}
ROOT = Path(__file__).resolve().parents[2]
DEFAULTS = {"WITCHGRID_CP_BIN": str(ROOT / "cp/witchgrid-cp")}


class RecordingAgent(BaseHTTPRequestHandler):
    timeout = 3

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.calls.append((self.path, json.loads(body)))
        self.server.bearer = self.headers.get_all("Authorization", [])
        if self.server.reply is None:
            return  # Simulate a disconnect after receiving the stop.
        status, data = self.server.reply
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass


def stop_process(process):
    process.terminate()
    try:
        process.wait(timeout=4)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=4)


class CPTestCase(unittest.TestCase):
    secret = "fixture-only"

    def request(self, path, payload=None, *, authorized=True, timeout=4):
        headers = {"Content-Type": "application/json"}
        if self.secret and authorized:
            headers["Authorization"] = "Bearer " + self.secret
        method = "GET" if payload is None else "POST"
        if isinstance(payload, dict):
            payload = json.dumps(payload)
        conn = http.client.HTTPConnection(HOST, self.port, timeout=timeout)
        try:
            conn.request(method, path, payload, headers)
            response = conn.getresponse()
            return response.status, response.read()
        finally:
            conn.close()

    def start_cp(self, variable, *, release, port=None):
        source = Path(os.environ.get(variable) or DEFAULTS.get(variable, ""))
        self.assertTrue(source.is_absolute() and source.is_file(), f"set {variable} to an absolute file")
        temp = tempfile.TemporaryDirectory(prefix="witchgrid-cp-stop-")
        self.addCleanup(temp.cleanup)
        self.root = root = Path(temp.name)
        binary = root / "cp"
        shutil.copyfile(source, binary)
        if release:
            self.assertEqual(hashlib.sha256(binary.read_bytes()).hexdigest(), CP_SHA256)
        binary.chmod(0o700)
        for name in ("home", "data"):
            (root / name).mkdir(mode=0o700)

        if port is None:
            with socket.socket() as sock:
                sock.bind((HOST, 0))
                port = sock.getsockname()[1]
        self.port = port
        env = {
            "HOME": str(root / "home"), "TMPDIR": str(root), "PATH": f"{root}/bin:/usr/bin:/bin",
            "WITCHGRID_DATA_DIR": str(root / "data"),
            "WITCHGRID_CP_HOST": HOST, "WITCHGRID_CP_PORT": str(self.port),
        }
        if self.secret:
            env["WITCHGRID_SHARED_SECRET"] = self.secret
        with (root / "cp.log").open("wb") as log:
            cp = subprocess.Popen([binary], cwd=root, env=env, stdin=subprocess.DEVNULL,
                                  stdout=log, stderr=log)
        self.addCleanup(stop_process, cp)
        deadline = time.monotonic() + 8
        while cp.poll() is None and time.monotonic() < deadline:
            try:
                status, body = self.request("/healthz")
                break
            except ConnectionRefusedError:
                time.sleep(0.04)
        else:
            self.fail((root / "cp.log").read_text(errors="replace"))
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(body)["status"], "ok")
        if release:
            self.assertEqual(json.loads(body)["version"], "0.9.7")
        self.assertTrue((root / "data/witchgrid.db").is_file())
        return cp


class StopGrace(CPTestCase):
    def start(self, variable, *, release):
        self.start_cp(variable, release=release)
        self.agent = HTTPServer((HOST, 0), RecordingAgent)
        self.addCleanup(self.agent.server_close)
        self.agent.calls = []
        thread = threading.Thread(target=self.agent.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(self.agent.shutdown)
        status, body = self.request("/register", {
            "node_id": SERVICE["node_id"], "hostname": "fixture",
            "agent_url": f"http://{HOST}:{self.agent.server_port}",
        })
        self.assertEqual(status, 200, body)
        self.assertEqual(json.loads(body)["node_id"], SERVICE["node_id"])
        self.assertEqual(self.agent.calls, [])

    def check_proxy(self, extra, expected, reply=(204, b"")):
        self.agent.reply = reply
        self.agent.calls.clear()
        payload = SERVICE | extra if isinstance(extra, dict) else extra
        self.assertEqual(self.request(STOP, payload), reply)
        body = {"id": SERVICE["id"]} | expected
        if self.secret:
            body["_auth_token"] = self.secret
        self.assertEqual(self.agent.calls, [(STOP, body)])
        if "grace_s" in expected:
            self.assertIn(type(self.agent.calls[0][1]["grace_s"]), (int, float))
            self.assertEqual(self.agent.bearer, ["Bearer " + self.secret] if self.secret else [])

    def check_contract(self, *, release):
        # No grace field means the agent, not the CP, selects the default.
        self.check_proxy({}, {})
        self.check_proxy({"report": True, "unrelated": 42}, {})
        for value in (None, -1, -0.5, True, False, "120", "bad", [], {}):
            with self.subTest(default_or_invalid=value):
                self.check_proxy({"grace_s": value}, {})
        self.check_proxy(b'{"node_id":"offline-node","id":"fake-service","grace_s":1e309}', {})

        # The wire unit is seconds, including for the 120000/180000 ms WAN drains.
        for grace_ms, seconds in ((120000, 120), (180000, 180), (0, 0), (500, 0.5), (10000, 10)):
            grace = {"grace_s": seconds}
            for extra in ({}, {"report": True}):
                with self.subTest(grace_ms=grace_ms, extra=extra):
                    self.check_proxy(grace | extra, {} if release else grace)
                    if not release:
                        self.assertEqual(self.agent.calls[0][1]["grace_s"] * 1000, grace_ms)

        self.check_proxy({}, {}, (202, b'{"gone":false}'))
        self.check_proxy({}, {}, (404, b'{"error":"not found"}'))
        with self.subTest(pending=True):
            grace = {"grace_s": 120}
            self.check_proxy(grace, {} if release else grace, (202, b'{"gone":false}'))
        self.agent.calls.clear()
        for payload, status, error in (
            ({"id": "fake-service"}, 400, "id+node_id required"),
            ({"node_id": "offline-node"}, 400, "id+node_id required"),
            (SERVICE | {"node_id": "missing", "grace_s": 120}, 404, "no agent for node_id: missing"),
            (b"{", 500, "internal"),
            (b'{"node_id":"offline-node","id":"fake-service","grace_s":NaN}', 500, "internal"),
        ):
            with self.subTest(rejected=payload):
                code, data = self.request(STOP, payload)
                self.assertEqual((code, json.loads(data)), (status, {"error": error}))
                self.assertEqual(self.agent.calls, [])
        if self.secret:
            self.assertEqual(self.request(STOP, SERVICE, authorized=False), (401, b'{"error":"unauthorized"}'))
            self.assertEqual(self.agent.calls, [])

    @unittest.skipUnless(os.environ.get("WITCHGRID_HEMLOCK_CP_ORACLE"),
                         "set WITCHGRID_HEMLOCK_CP_ORACLE to the v0.9.7 release CP")
    def test_packaged_v097_drops_grace(self):
        self.start("WITCHGRID_HEMLOCK_CP_ORACLE", release=True)
        self.check_contract(release=True)

    def test_working_cp_forwards_grace(self):
        self.start("WITCHGRID_CP_BIN", release=False)
        self.check_contract(release=False)

    def test_working_cp_stop_deadlines(self):
        self.start("WITCHGRID_CP_BIN", release=False)
        # Observe the actual budget without sleeping for each grace period.
        # Forward stdin untouched to real curl and never log the credentials.
        shim = self.root / "bin/curl"
        shim.parent.mkdir(mode=0o700)
        shim.write_text("""#!/usr/bin/python3 -I
import os, sys
secret = os.getenv("WITCHGRID_SHARED_SECRET")
if secret and any(secret in arg for arg in sys.argv):
    sys.exit(1)
with open("timeouts", "a") as log:
    print(sys.argv[sys.argv.index("--max-time") + 1], file=log)
os.execv("/usr/bin/curl", sys.argv)
""")
        shim.chmod(0o700)
        trace = self.root / "timeouts"
        self.check_proxy({}, {})
        self.check_proxy({"grace_s": "120"}, {})
        self.assertFalse(trace.exists())
        for seconds, timeout in ((0, 60), (0.5, 60), (40, 60), (40.001, 61),
                                 (120, 140), (180, 200), (2147462.5, 2147483),
                                 (2147463, 2147483), (2**40, 2147483), (1e300, 2147483)):
            with self.subTest(seconds=seconds):
                trace.write_text("")
                grace = {"grace_s": seconds}
                self.check_proxy(grace, grace, (404, '{"error":"absent ☃"}\n'.encode()))
                self.assertEqual(trace.read_text().splitlines(), [str(timeout)])

        self.agent.calls.clear()
        self.agent.reply = None
        status, data = self.request(STOP, SERVICE | {"grace_s": 120})
        self.assertEqual((status, json.loads(data)),
                         (502, {"error": "agent unreachable: HTTP request failed or timed out"}))
        self.assertEqual(len(self.agent.calls), 1, "never retry an ambiguous stop")


class StopGraceWithoutAuth(StopGrace):
    secret = None


if __name__ == "__main__":
    unittest.main(verbosity=2)
