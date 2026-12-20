#!/usr/bin/python3
"""Differential CP suite: the v0.9.7 Hemlock CP release binary vs the Rust CP.

Every scenario runs once per engine against fresh fake agents, fake
workloads and a private data directory, then compares status codes,
selected headers and normalized JSON bodies (and, where relevant, SQLite
rows). All state, sockets and traffic are disposable and loopback-only.
"""

import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest import mock


CRATE = Path(__file__).resolve().parents[1]
ORACLE_ENV = "WITCHGRID_HEMLOCK_CP_ORACLE"
# witchgrid-cp-linux-x86_64 from the v0.9.7 release (commit bf54c6156),
# identical to the release's own SHA256SUMS entry.
SHA256 = "3c30cf3e3578749263eae400946a9103e5fed34d2a1f8e9112f595fe681259de"
RUST = CRATE / "target/debug/witchgrid-rust-cp"
ENGINES = ("hemlock", "rust")
SECRET = "s3cret-parity"
TIMESTAMP = re.compile(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d$")
COMPARED_HEADERS = ("content-type", "www-authenticate", "x-witchgrid-unreachable",
                    "x-witchgrid-stale", "connection")


def copy_verified_oracle(destination):
    source = Path(os.environ.get(ORACLE_ENV, ""))
    if not source.is_absolute() or not source.is_file():
        raise ValueError(f"set {ORACLE_ENV} to the absolute path of the v0.9.7 witchgrid-cp-linux-x86_64 binary")
    # Verify the private copy we execute, so swapping the source path after
    # the check cannot change what runs.
    shutil.copyfile(source, destination)
    digest = hashlib.sha256(destination.read_bytes()).hexdigest()
    if digest != SHA256:
        raise ValueError(f"v0.9.7 CP release SHA-256 mismatch (got {digest}, expected {SHA256})")
    destination.chmod(0o700)


def deadline(check, *, limit=15):
    expires = time.monotonic() + limit
    failure = None
    while time.monotonic() < expires:
        try:
            value = check()
            if value:
                return value
        except (OSError, http.client.HTTPException) as exc:
            failure = exc
        time.sleep(0.05)
    raise AssertionError(f"deadline exceeded for {check}, last error: {failure}")


def available_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def request(port, method, path, body=None, headers=None, *, timeout=20):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        if body is not None and not isinstance(body, (bytes, str)):
            body = json.dumps(body)
        all_headers = {"Connection": "close"}
        all_headers.update(headers or {})
        connection.request(method, path, body, all_headers)
        response = connection.getresponse()
        data = response.read()
        return response.status, response.reason, {k.lower(): v for k, v in response.getheaders()}, data
    finally:
        connection.close()


class FakeHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def handle_any(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        path = self.path.split("?", 1)[0]
        server = self.server
        with server.lock:
            server.seen.append({
                "method": self.command, "path": path,
                "authorization": self.headers.get("Authorization"),
                "body": body.decode("utf-8", "replace"),
            })
            status, payload = server.routes.get(path, (404, b'{"error":"not found"}'))
        if isinstance(payload, str):
            payload = payload.encode()
        self.send_response(status)
        if status not in (204, 304):
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.end_headers()
        if status not in (204, 304):
            self.wfile.write(payload)
        self.close_connection = True

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = handle_any

    def log_message(self, *args):
        pass


class Fake:
    """A fake agent or workload HTTP server with settable routes."""

    def __init__(self, name):
        self.name = name
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), FakeHandler)
        self.server.daemon_threads = True
        self.server.lock = threading.Lock()
        self.server.routes = {}
        self.server.seen = []
        self.port = self.server.server_port
        self.url = f"http://127.0.0.1:{self.port}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def set(self, path, status, body):
        if not isinstance(body, (bytes, str)):
            body = json.dumps(body)
        with self.server.lock:
            self.server.routes[path] = (status, body)

    def seen(self, path):
        with self.server.lock:
            return [dict(r) for r in self.server.seen if r["path"] == path]

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)


class Lab:
    """One engine's CP plus its fakes, all under a private root."""

    def __init__(self, root, engine):
        self.root = root
        self.engine = engine
        self.fakes = []
        self.proc = None
        self.log = None
        self.names = {}
        for name in ("home", "data", "cwd"):
            (root / name).mkdir(mode=0o700, exist_ok=True)
        if engine == "hemlock":
            self.binary = root / "hemlock-cp"
            if not self.binary.exists():
                copy_verified_oracle(self.binary)
        else:
            if not RUST.is_file():
                raise AssertionError(f"build the Rust binary first: {RUST}")
            self.binary = RUST

    def fake(self, name):
        fake = Fake(name)
        self.fakes.append(fake)
        self.names[fake.port] = name
        return fake

    def start(self, **env):
        assert self.proc is None
        self.port = available_port()
        self.names[self.port] = "cp"
        environment = {
            "HOME": str(self.root / "home"), "PATH": "/usr/bin:/bin", "LANG": "C",
            "TMPDIR": str(self.root), "XDG_CONFIG_HOME": str(self.root / "home"),
            "WITCHGRID_DATA_DIR": str(self.root / "data"),
            "WITCHGRID_CP_HOST": "127.0.0.1", "WITCHGRID_CP_PORT": str(self.port),
        }
        environment.update(env)
        self.log = self.root / f"{self.engine}-{self.port}.log"
        with self.log.open("wb") as log:
            self.proc = subprocess.Popen([self.binary], env=environment, cwd=self.root / "cwd",
                                         stdin=subprocess.DEVNULL, stdout=log, stderr=log)

        def healthy():
            if self.proc.poll() is not None:
                raise AssertionError(f"{self.engine} CP exited early with {self.proc.returncode}")
            return request(self.port, "GET", "/healthz", timeout=2)[0] == 200
        deadline(healthy)

    def stop(self):
        if self.proc is None:
            return
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        self.proc = None

    def close(self):
        try:
            self.stop()
        finally:
            for fake in self.fakes:
                fake.close()

    def db(self):
        db = sqlite3.connect(self.root / "data/witchgrid.db", timeout=10)
        db.row_factory = sqlite3.Row
        return contextlib.closing(db)

    def execute(self, sql, params=()):
        with self.db() as db:
            db.execute(sql, params)
            db.commit()

    def normalize(self, value):
        if isinstance(value, dict):
            return {k: self.normalize(v) for k, v in value.items()}
        if isinstance(value, list):
            return [self.normalize(v) for v in value]
        if isinstance(value, bool):
            return value
        if isinstance(value, int) and value in self.names:
            return f"<port:{self.names[value]}>"
        if isinstance(value, float) and value.is_integer():
            return int(value)
        if isinstance(value, str):
            if TIMESTAMP.match(value):
                return "<ts>"
            if value.startswith("agent unreachable: "):
                return "agent unreachable: <transport error>"
            for port, name in self.names.items():
                value = value.replace(f":{port}", f":<port:{name}>")
            return value
        return value

    def call(self, method, path, body=None, headers=None):
        status, reason, response_headers, data = request(self.port, method, path, body, headers)
        try:
            parsed = json.loads(data) if data else None
        except ValueError:
            parsed = {"<raw>": data.decode("utf-8", "replace")}
        observed = {k: self.normalize(response_headers[k]) for k in COMPARED_HEADERS if k in response_headers}
        return {"request": f"{method} {path}", "status": status, "headers": observed,
                "body": self.normalize(parsed), "reason": reason}


@contextlib.contextmanager
def lab(engine):
    with tempfile.TemporaryDirectory(prefix=f"witchgrid-cp-parity-{engine}-", dir="/tmp") as directory:
        instance = Lab(Path(directory), engine)
        try:
            yield instance
        except Exception:
            if instance.log is not None and instance.log.exists():
                print(f"--- {engine} log ---\n{instance.log.read_text(errors='replace')[-4000:]}", flush=True)
            raise
        finally:
            instance.close()


def strip_reason(transcript):
    return [{k: v for k, v in step.items() if k != "reason"} if isinstance(step, dict) else step
            for step in transcript]


class Differential(unittest.TestCase):
    maxDiff = None

    def run_both(self, scenario):
        transcripts = {}
        extras = {}
        for engine in ENGINES:
            with lab(engine) as instance:
                extra = {}
                transcripts[engine] = scenario(instance, extra)
                extras[engine] = extra
        for index, step in enumerate(transcripts["rust"]):
            print(json.dumps({"scenario": self.id().rsplit(".", 1)[-1], "step": index,
                              "rust": step, "hemlock": transcripts["hemlock"][index]
                              if index < len(transcripts["hemlock"]) else None}, sort_keys=True), flush=True)
        self.assertEqual(strip_reason(transcripts["rust"]), strip_reason(transcripts["hemlock"]))
        return transcripts, extras


def register_body(node, url, **extra):
    body = {"node_id": node, "hostname": f"{node}-host", "role": "worker", "agent_url": url}
    body.update(extra)
    return body


class Routing(Differential):
    def test_health_unknown_and_raw_target_matching(self):
        def scenario(l, _):
            l.start()
            return [l.call(m, p) for m, p in (
                ("GET", "/healthz"), ("GET", "/nope"), ("POST", "/nodes"), ("GET", "/nodes?x=1"),
                ("GET", "/healthz/"), ("GET", "/resolve"), ("PUT", "/services/stop"), ("GET", "/nodes"),
            )]
        self.run_both(scenario)


class Registry(Differential):
    def test_register_validation(self):
        bodies = [
            "nope", "", "[1]", "null", '"text"', "{}", '{"node_id":"a"}', '{"hostname":"h"}',
            '{"node_id":null,"hostname":"h"}',
            '{"node_id":"a","hostname":"h","agent_url":"ftp://10.0.0.1"}',
            '{"node_id":"a","hostname":"h","agent_url":5}',
            '{"node_id":"a","hostname":"h","agent_url":true}',
            '{"node_id":"a","hostname":"h","agent_url":"http://10.0.0.1 /"}',
            '{"node_id":"a","hostname":"h","agent_url":"http://8.8.8.8:8766"}',
            '{"node_id":"a","hostname":"h","agent_url":"http://169.254.169.254/"}',
            '{"node_id":"a","hostname":"h","agent_url":"http://172.32.0.1:1"}',
            '{"node_id":"a","hostname":"h","agent_url":"http://10.0.0"}',
            '{"node_id":"a","hostname":"h","agent_url":"http://' + "a" * 2050 + '"}',
            '{"node_id":"ok1","hostname":"h","agent_url":"http://172.16.0.1:8766"}',
            '{"node_id":"ok2","hostname":"h","agent_url":"https://merlin.lan:8766"}',
            '{"node_id":"ok3","hostname":"h","agent_url":""}',
            '{"node_id":"ok4","hostname":"h"}',
            '{"node_id":5,"hostname":"h","agent_url":"http://127.0.0.1:1"}',
            '{"node_id":"ok5","hostname":"h","role":7,"agent_version":true,"auto_restart":1}',
            '{"node_id":"bad1","hostname":"h","agent_version":{"a":1}}',
            '{"node_id":"bad2","hostname":"h","models":{}}',
            '{"node_id":"bad3","hostname":"h","models":[{"path":"p","size_mb":1}]}',
            '{"node_id":"bad4","hostname":"h","hardware":[]}',
            '{"node_id":"bad5","hostname":"h","unmanaged_processes":[{"pid":1}]}',
            '{"node_id":"bad6","hostname":"h","hardware":{"disks":[{"path":"/"}]}}',
        ]

        def scenario(l, _):
            l.start()
            steps = [l.call("POST", "/register", body) for body in bodies]
            with l.db() as db:
                rows = [dict(r) for r in db.execute(
                    "select node_id, typeof(node_id) as t, hostname, role, hardware_json, agent_url, state, "
                    "runtime_json, auto_restart, agent_version, local_services_json from nodes order by node_id")]
            steps.append({"nodes_table": l.normalize(rows)})
            return steps
        self.run_both(scenario)

    def test_inventory_refresh_nodes_view_and_operator_state(self):
        def scenario(l, _):
            l.start(WITCHGRID_MEASURE_MIN_UPTIME_S="10")
            agent = l.fake("agent")
            full = register_body("gpu", agent.url, agent_version="0.9.7", auto_restart=True,
                                 runtime={"llama_server": {"build": "b1", "path": "/x"}},
                                 hardware={
                                     "gpus": [
                                         {"index": 0, "name": "RTX", "total_mb": 24000, "free_mb": 4000,
                                          "power_draw_w": 100, "temp_c": 50},
                                         {"index": 1, "total_mb": 16000, "free_mb": 16000, "used_mb": 10},
                                     ],
                                     "ram_free_mb": 1000, "cpu_temp_c": 40.5,
                                     "disks": [{"path": "/", "free_mb": 5}, {"path": "/m", "free_mb": 6}],
                                 },
                                 models=[{"alias": "a", "path": "/m/a.gguf", "size_mb": 10, "architecture": "llama",
                                          "n_layers": 32, "general_name": "A"},
                                         {"alias": "b", "path": "/m/b.gguf", "size_mb": 20.5}],
                                 unmanaged_processes=[
                                     {"pid": 7, "process_name": "x", "vram_mb": 100, "gpu_index": 0,
                                      "ports": [1, 2], "cmdline": "x --y", "owner_uid": 1000, "owner_name": "n"},
                                     {"pid": 7, "process_name": "x", "vram_mb": 50, "gpu_index": 1},
                                 ],
                                 local_services=[
                                     {"name": "riko-voice", "port": 18093, "health_path": "/healthz",
                                      "vram_mb": 2048, "startup_timeout_s": 120, "description": "voice",
                                      "program": "/opt/voice", "argv": ["secret"]},
                                     {"name": "Bad", "port": 1}, {"name": "x", "port": 1.0},
                                     {"name": "y", "port": 2, "health_path": "no-slash", "vram_mb": -1,
                                      "startup_timeout_s": 0, "description": 5, "program": True},
                                     7,
                                 ],
                                 service_vram=[
                                     {"id": "s1", "profile": "chat", "port": 18080, "state": "running",
                                      "vram_mb": {"0": 15000}, "vram_total_mb": 15000, "uptime_s": 100,
                                      "profile_fp": "abc", "gpus": [0]},
                                     {"id": "s2", "profile": "shared:g", "port": 18081, "state": "running",
                                      "vram_mb": {"0": 1000, "1": 500}, "vram_total_mb": 1500, "uptime_s": 100,
                                      "members": [{"profile": "b", "fp": "2"}, {"profile": "a", "fp": "1"}],
                                      "gpus": [0, 1]},
                                     {"id": "s3", "profile": "young", "port": 18082, "state": "running",
                                      "vram_mb": {"1": 5}, "vram_total_mb": 5, "uptime_s": 1, "profile_fp": "y"},
                                 ],
                                 gpu_usage=[{"index": 0, "used_mb": 20000}])
            steps = [l.call("POST", "/register", full), l.call("GET", "/nodes")]
            with l.db() as db:
                # Exact stored bytes: the sanitized list is written in release key order.
                raw = db.execute("select local_services_json from nodes where node_id = 'gpu'").fetchone()[0]
            steps.append({"local_services_json_bytes": raw})
            steps.append(l.call("PATCH", "/api/nodes/gpu", {"state": "draining"}))
            # Second heartbeat: catalog replaced, version/auto_restart kept,
            # local services and VRAM views cleared, operator state kept.
            steps.append(l.call("POST", "/register", register_body(
                "gpu", agent.url, models=[{"alias": "c", "path": "/m/c", "size_mb": 1}],
                unmanaged_processes=[], hardware={"gpus": [{"index": 0, "total_mb": 10, "free_mb": 4}]})))
            steps.append(l.call("POST", "/register", register_body("cpu", agent.url, hardware={"ram_free_mb": 1})))
            steps.append(l.call("GET", "/nodes"))
            with l.db() as db:
                tables = {}
                for table, order in (("node_models", "node_id, alias"), ("node_unmanaged_procs", "node_id, pid"),
                                     ("node_samples", "node_id, metric, series, value"),
                                     ("profile_vram", "key")):
                    rows = []
                    for row in db.execute(f"select * from {table} order by {order}"):
                        row = dict(row)
                        for key in ("ports", "vram_json", "gpus_json", "local_services_json"):
                            if row.get(key) is not None:
                                row[key] = json.loads(row[key])
                        rows.append(row)
                    tables[table] = rows
                tables["types"] = [tuple(r) for r in db.execute(
                    "select metric, typeof(value) from node_samples order by metric, series, value")]
            steps.append({"tables": l.normalize(tables)})
            return steps
        self.run_both(scenario)

    def test_patch_node_statuses(self):
        def scenario(l, _):
            l.start()
            steps = [l.call("POST", "/register", register_body("n1", "http://10.0.0.1:8766"))]
            for path, body in (
                ("/api/nodes/", '{"state":"active"}'), ("/api/nodes/n1", "nope"), ("/api/nodes/n1", ""),
                ("/api/nodes/n1", "[1]"), ("/api/nodes/n1", '{"state":"gone"}'), ("/api/nodes/n1", '{"state":5}'),
                ("/api/nodes/ghost", '{"state":"active"}'), ("/api/nodes/n1?x=1", '{"state":"active"}'),
                ("/api/nodes/n1", '{"state":"disabled"}'),
            ):
                steps.append(l.call("PATCH", path, body))
            steps.append(l.call("POST", "/register", register_body("n1", "http://10.0.0.1:8766")))
            steps.append(l.call("GET", "/nodes"))
            steps.append(l.call("GET", "/api/nodes/n1"))
            return steps
        self.run_both(scenario)

    def test_stale_nodes_stay_listed_with_operator_state(self):
        def scenario(l, _):
            l.start()
            agent = l.fake("agent")
            agent.set("/services", 200, [{"id": "s", "profile": "p", "alive": True, "port": 1}])
            steps = [l.call("POST", "/register", register_body(n, agent.url)) for n in ("fresh", "old", "off")]
            l.execute("update nodes set last_seen_at = datetime('now', '-91 seconds') where node_id = 'old'")
            l.execute("update nodes set state = 'disabled' where node_id = 'off'")
            steps.append(l.call("GET", "/nodes"))
            steps.append(l.call("GET", "/services"))
            steps.append(l.call("GET", "/resolve/p"))
            return steps
        self.run_both(scenario)


class Auth(Differential):
    def requests(self, l):
        bearer = {"Authorization": f"Bearer {SECRET}"}
        reg = {"node_id": "n", "hostname": "h"}
        return [
            l.call("GET", "/healthz"), l.call("GET", "/nodes"), l.call("GET", "/resolve/x"),
            l.call("GET", "/api/ready/x"), l.call("GET", "/services"), l.call("GET", "/nope"),
            l.call("POST", "/register", reg), l.call("POST", "/register", reg, {"Authorization": "Bearer wrong"}),
            l.call("POST", "/register", reg, {"Authorization": f"bearer {SECRET}"}),
            l.call("POST", "/register", reg, {"Authorization": SECRET}),
            l.call("POST", "/register", dict(reg, _auth_token="nope")),
            l.call("POST", "/register", dict(reg, _auth_token=SECRET)),
            l.call("POST", "/register", reg, bearer),
            l.call("PATCH", "/api/nodes/n", {"state": "active"}),
            l.call("PATCH", "/api/nodes/n", {"state": "active"}, bearer),
            l.call("POST", "/services/stop", {"id": "x", "node_id": "n"}),
            l.call("GET", "/services", None, bearer),
            l.call("GET", "/nodes", None, bearer),
        ]

    def test_secret_with_public_reads(self):
        def scenario(l, _):
            l.start(WITCHGRID_SHARED_SECRET=SECRET)
            return self.requests(l)
        self.run_both(scenario)

    def test_secret_with_protected_reads(self):
        def scenario(l, _):
            l.start(WITCHGRID_SHARED_SECRET=SECRET, WITCHGRID_AUTH_PROTECT_READ="yes")
            return self.requests(l)
        self.run_both(scenario)

    def test_no_secret_ignores_protect_flags(self):
        def scenario(l, _):
            l.start(WITCHGRID_AUTH_PROTECT_READ="1")
            return self.requests(l)
        self.run_both(scenario)


class Services(Differential):
    def test_fanout_stale_cache_and_headers(self):
        def scenario(l, _):
            l.start()
            a, b, c, d = (l.fake(n) for n in ("a", "b", "c", "d"))
            a.set("/services", 200, [{"id": "s1", "profile": "chat", "alive": True, "port": 18080,
                                      "node_id": "spoofed", "vram_mb": {"0": 1}}])
            b.set("/services", 500, {"error": "boom"})
            c.set("/services", 200, [])
            d.set("/services", 200, {"not": "a list"})
            steps = [l.call("POST", "/register", register_body(n, f.url)) for n, f in
                     (("a", a), ("b", b), ("c", c), ("d", d))]
            steps.append(l.call("POST", "/register", register_body("nourl", None)))
            steps.append(l.call("GET", "/services"))
            a.set("/services", 503, "busy")
            c.set("/services", 404, "")
            steps.append(l.call("GET", "/services"))
            a.set("/services", 200, "not json")
            steps.append(l.call("GET", "/services"))
            a.set("/services", 200, [{"id": "s9", "profile": "p", "alive": True, "port": 1}])
            steps.append(l.call("GET", "/services"))
            l.execute("update nodes set last_seen_at = datetime('now', '-120 seconds') where node_id = 'a'")
            steps.append(l.call("GET", "/services"))
            with l.db() as db:
                cache = [dict(r) for r in db.execute(
                    "select node_id, body, fetched_at from node_services_cache order by node_id")]
            for row in cache:
                row["body"] = json.loads(row["body"])
            steps.append({"cache": l.normalize(cache)})
            return steps
        self.run_both(scenario)

    def test_stop_proxy(self):
        def scenario(l, extra):
            l.start(WITCHGRID_SHARED_SECRET=SECRET)
            bearer = {"Authorization": f"Bearer {SECRET}"}
            agent = l.fake("agent")
            agent.set("/services/stop", 200, {"gone": True, "killed": False})
            steps = [l.call("POST", "/register", register_body("wan", agent.url), bearer)]
            steps.append(l.call("POST", "/services/stop",
                                {"id": "svc-1", "node_id": "wan", "grace_s": 45, "report": True}, bearer))
            steps.append(l.call("POST", "/services/stop", {"id": "svc-2", "node_id": "wan"}, bearer))
            agent.set("/services/stop", 202, {"gone": False, "pending": True})
            steps.append(l.call("POST", "/services/stop", {"id": "x", "node_id": "wan", "grace_s": 1.5}, bearer))
            agent.set("/services/stop", 204, "")
            steps.append(l.call("POST", "/services/stop", {"id": "x", "node_id": "wan"}, bearer))
            agent.set("/services/stop", 404, {"error": "no running service x"})
            steps.append(l.call("POST", "/services/stop", {"id": "x", "node_id": "wan"}, bearer))
            agent.set("/services/stop", 409, "plain text")
            steps.append(l.call("POST", "/services/stop", {"id": "x", "node_id": "wan"}, bearer))
            for body in ('{"id":"x"}', '{"node_id":"wan"}', '{"id":null,"node_id":"wan"}', "nope", "[1]",
                         '{"id":"x","node_id":"ghost"}', '{"id":"x","node_id":7}'):
                steps.append(l.call("POST", "/services/stop", body, bearer))
            dead = available_port()
            steps.append(l.call("POST", "/register",
                                register_body("dead", f"http://127.0.0.1:{dead}"), bearer))
            l.names[dead] = "dead"
            steps.append(l.call("POST", "/services/stop", {"id": "x", "node_id": "dead"}, bearer))
            steps.append(l.call("POST", "/register", register_body("empty", ""), bearer))
            steps.append(l.call("POST", "/services/stop", {"id": "x", "node_id": "empty"}, bearer))
            forwarded = agent.seen("/services/stop")
            extra["forwarded"] = [(f["authorization"], json.loads(f["body"])) for f in forwarded]
            return steps

        _, extras = self.run_both(scenario)
        auth = f"Bearer {SECRET}"
        hemlock, rust = extras["hemlock"]["forwarded"], extras["rust"]["forwarded"]
        self.assertEqual(len(hemlock), 6)
        self.assertEqual(len(rust), 6)
        # v0.9.7 drops grace_s and report (the defect behind the WAN-host SIGKILL).
        self.assertEqual(hemlock[0], (auth, {"id": "svc-1", "_auth_token": SECRET}))
        self.assertEqual(hemlock[2], (auth, {"id": "x", "_auth_token": SECRET}))
        # APPROVED DEVIATION: the Rust CP forwards them to the owning agent.
        self.assertEqual(rust[0], (auth, {"id": "svc-1", "grace_s": 45, "report": True, "_auth_token": SECRET}))
        self.assertEqual(rust[2], (auth, {"id": "x", "grace_s": 1.5, "_auth_token": SECRET}))
        # Without the options, both send the same thing.
        for index in (1, 3, 4, 5):
            self.assertEqual(rust[index], hemlock[index])
            self.assertEqual(rust[index][1].keys(), {"id", "_auth_token"})


class Resolve(Differential):
    def test_resolve_and_ready_health_paths(self):
        profiles = {
            "chat": {"binary": "llama-server"}, "image": {"binary": "sd-server"},
            "stt": {"binary": "whisper-server"}, "tts": {"binary": "piper"},
            "voice": {"binary": "local", "local_service": "riko-voice"},
            "nodecl": {"binary": "local", "local_service": "missing"},
            "nolocal": {"binary": "local"}, "nobin": {},
        }

        def scenario(l, _):
            l.start()
            agent, second, workload, decl = (l.fake(n) for n in ("agent", "second", "workload", "decl"))
            w = workload.port
            listing = [{"profile": "chat", "alive": False, "port": 1},
                       {"profile": "chat", "alive": True, "port": w}]
            listing += [{"profile": p, "alive": True, "port": w}
                        for p in ("image", "stt", "tts", "voice", "nodecl", "nolocal", "nobin", "unknown")]
            listing += [{"profile": "truthy", "alive": 1, "port": w}, {"profile": "noport", "alive": True}]
            agent.set("/services", 200, listing)
            second.set("/services", 200, [{"profile": "noport", "alive": True, "port": 2}])
            steps = [l.call("POST", "/register", register_body("box", agent.url)),
                     l.call("POST", "/register", register_body("box2", second.url))]
            steps.append(l.call("POST", "/register", register_body(
                "decl", decl.url, local_services=[{"name": "riko-voice", "port": 18093,
                                                   "health_path": "/ready-test"}])))
            l.execute("update nodes set last_seen_at = datetime('now', '-500 seconds') where node_id = 'decl'")
            for name, profile in profiles.items():
                l.execute("insert into profiles (name, profile_json, version, created_at, updated_at) "
                          "values (?, ?, 2, 'x', 'x')", (name, json.dumps(profile)))
            l.execute("insert into profile_aliases values ('lily', 'chat', 'x', 'x')")
            l.execute("insert into profile_aliases values ('image-niku', 'stt', 'x', 'x')")
            for path in ("/resolve/lily", "/resolve/lily/extra", "/resolve/chat/", "/resolve/ghost",
                         "/resolve/", "/resolve//x", "/resolve/truthy", "/resolve/noport",
                         "/resolve/image-niku", "/resolve/lily?x=1"):
                steps.append(l.call("GET", path))
            health = {"lily": "/health", "image": "/sdapi/v1/options", "stt": "/", "tts": "/",
                      "voice": "/ready-test", "nodecl": "/health", "nolocal": "/health",
                      "nobin": "/health", "unknown": "/health"}
            for profile, path in health.items():
                workload.set(path, 503, "loading")
                steps.append(l.call("GET", f"/api/ready/{profile}"))
                workload.set(path, 200, "ok")
                steps.append(l.call("GET", f"/api/ready/{profile}"))
                workload.set(path, 404, "")
            steps.append(l.call("GET", "/api/ready/ghost"))
            steps.append(l.call("GET", "/api/ready/"))
            steps.append(l.call("GET", "/api/ready//"))
            # Default profiles are seeded identically: image-niku is sd-server.
            agent.set("/services", 200, [{"profile": "embed-nomic", "alive": True, "port": w}])
            workload.set("/health", 200, "ok")
            steps.append(l.call("GET", "/api/ready/embed-nomic"))
            workload.set("/health", 404, "")
            # A workload that is down reads as loading.
            agent.set("/services", 200, [{"profile": "chat", "alive": True, "port": available_port()}])
            down = l.call("GET", "/api/ready/chat")
            down["body"]["port"] = "<closed>"
            steps.append(down)
            steps.append({"probe_auth": sorted({str(r["authorization"]) for r in workload.server.seen})})
            return steps
        self.run_both(scenario)


class Database(unittest.TestCase):
    maxDiff = None
    SLICE_TABLES = ("nodes", "profile_vram", "node_services_cache", "node_models", "node_samples",
                    "node_unmanaged_procs", "profiles", "profile_aliases")

    def snapshot(self, l):
        with l.db() as db:
            schema = {r["name"]: r["sql"] for r in db.execute(
                "select name, sql from sqlite_master where name in (%s) or tbl_name in (%s)"
                % (",".join("?" * len(self.SLICE_TABLES)), ",".join("?" * len(self.SLICE_TABLES))),
                self.SLICE_TABLES + self.SLICE_TABLES)}
            profiles = [tuple(r) for r in db.execute(
                "select name, profile_json, version from profiles order by rowid")]
            mode = db.execute("pragma journal_mode").fetchone()[0]
        return schema, profiles, mode

    def test_fresh_schema_and_seeded_profiles_match(self):
        snapshots = {}
        for engine in ENGINES:
            with lab(engine) as l:
                l.start()
                snapshots[engine] = self.snapshot(l)
        self.assertEqual(snapshots["rust"][0], {k: v for k, v in snapshots["hemlock"][0].items()
                                                if k in snapshots["rust"][0]})
        self.assertEqual(set(snapshots["rust"][0]), set(snapshots["hemlock"][0]))
        self.assertEqual(snapshots["rust"][1], snapshots["hemlock"][1])
        self.assertEqual(len(snapshots["rust"][1]), 17)
        self.assertEqual(snapshots["rust"][2], "wal")
        self.assertEqual(snapshots["hemlock"][2], "wal")

    def check_handoff(self, first, second):
        with tempfile.TemporaryDirectory(prefix="witchgrid-cp-handoff-", dir="/tmp") as directory:
            root = Path(directory)
            a, b = Lab(root, first), Lab(root, second)
            try:
                agent = a.fake("agent")
                b.names = a.names
                agent.set("/services", 200, [{"id": "s", "profile": "chat", "alive": True, "port": 9}])
                a.start()
                a.call("POST", "/register", register_body("n1", agent.url, agent_version="0.9.7",
                                                          local_services=[{"name": "v", "port": 9}]))
                a.call("PATCH", "/api/nodes/n1", {"state": "draining"})
                a.execute("insert into profile_aliases values ('lily', 'chat', 'x', 'x')")
                before = [a.call("GET", "/nodes"), a.call("GET", "/services"), a.call("GET", "/resolve/lily")]
                a.stop()
                b.start()
                after = [b.call("GET", "/nodes"), b.call("GET", "/services"), b.call("GET", "/resolve/lily")]
                b.call("POST", "/register", register_body("n1", agent.url))
                kept = b.call("GET", "/nodes")
                b.stop()
            finally:
                a.close()
                b.close()
        self.assertEqual(strip_reason(after), strip_reason(before))
        self.assertEqual(kept["body"][0]["state"], "draining")
        self.assertEqual(kept["body"][0]["agent_version"], "0.9.7")

    def test_rust_created_db_opens_in_hemlock(self):
        self.check_handoff("rust", "hemlock")

    def test_hemlock_created_db_opens_in_rust(self):
        self.check_handoff("hemlock", "rust")


class KnownDifferences(Differential):
    @unittest.expectedFailure
    def test_status_reason_phrases(self):
        """UNAPPROVED, cosmetic: v0.9.7 `status_text` maps only 200/201/204/400/404/405/500
        and writes "OK" for every other code (e.g. "HTTP/1.1 401 OK", "502 OK"). Hyper
        writes canonical phrases ("Unauthorized", "Bad Gateway"). Clients key off the
        numeric status. Expected to fail until the difference is approved or reproduced."""
        def scenario(l, _):
            l.start(WITCHGRID_SHARED_SECRET=SECRET)
            agent = l.fake("agent")
            agent.set("/services/stop", 502, "{}")
            bearer = {"Authorization": f"Bearer {SECRET}"}
            l.call("POST", "/register", register_body("n", agent.url), bearer)
            return [{"status": s["status"], "reason": s["reason"]} for s in (
                l.call("GET", "/services"),
                l.call("POST", "/services/stop", {"id": "x", "node_id": "n"}, bearer),
            )]
        transcripts = {}
        for engine in ENGINES:
            with lab(engine) as instance:
                transcripts[engine] = scenario(instance, {})
        print(json.dumps({"reason_phrases": transcripts}), flush=True)
        self.assertEqual(transcripts["rust"], transcripts["hemlock"])


class OracleValidation(unittest.TestCase):
    def test_requires_explicit_absolute_file(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            destination = root / "private-oracle"
            for env in ({}, {ORACLE_ENV: "oracle"}, {ORACLE_ENV: directory},
                        {ORACLE_ENV: str(root / "missing")}):
                with self.subTest(env=env), mock.patch.dict(os.environ, env, clear=True):
                    with self.assertRaisesRegex(ValueError, ORACLE_ENV):
                        copy_verified_oracle(destination)
                    self.assertFalse(destination.exists())

    def test_rejects_bytes_that_do_not_match_the_pinned_release(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source, destination = root / "source", root / "private-oracle"
            source.write_bytes(b"wrong release")
            with mock.patch.dict(os.environ, {ORACLE_ENV: str(source)}):
                with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                    copy_verified_oracle(destination)
            self.assertFalse(destination.stat().st_mode & 0o111)

    def test_verified_copy_is_private(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source, destination = root / "release binary", root / "private-oracle"
            data = b"fixture bytes, never executed"
            source.write_bytes(data)
            source.chmod(0o600)
            with (mock.patch.dict(os.environ, {ORACLE_ENV: str(source)}),
                  mock.patch(f"{__name__}.SHA256", hashlib.sha256(data).hexdigest())):
                copy_verified_oracle(destination)
            self.assertEqual(destination.read_bytes(), data)
            self.assertEqual(destination.stat().st_mode & 0o777, 0o700)


if __name__ == "__main__":
    unittest.main(verbosity=2)
