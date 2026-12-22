"""Shared launcher for CP integration tests (moved from test_cp_stop_grace.py, C23).

CPTestCase.start_cp(variable, release=...) copies the absolute binary named by
the environment variable into a private temp root (fresh HOME, CWD and SQLite
dir), verifies the v0.9.7 release SHA-256 when release=True, and waits for
/healthz. Imported with HERE on sys.path because the suites run with python3 -I.
"""

import hashlib
import http.client
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time
import unittest


CP_SHA256 = "3c30cf3e3578749263eae400946a9103e5fed34d2a1f8e9112f595fe681259de"
HOST = "127.0.0.1"
STOP = "/services/stop"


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
        source = Path(os.environ.get(variable, ""))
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
