#!/usr/bin/python3
"""Release-binary acceptance suite. All agents, state and traffic are disposable."""

import contextlib
import ctypes
import errno
import hashlib
import http.client
import importlib.util
import json
import os
from pathlib import Path
from queue import Queue
import re
import secrets
import select
import shlex
import shutil
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time
import types
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from unittest import mock


CRATE = Path(__file__).resolve().parents[1]
ORACLE_ENV = "WITCHGRID_HEMLOCK_ORACLE"
SHA256 = "9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb"
# WITCHGRID_RUST_AGENT_BIN (absolute path) runs another build of the Rust
# agent, e.g. target/release/witchgrid-rust-agent; default is the debug build.
RUST = Path(os.environ.get("WITCHGRID_RUST_AGENT_BIN") or CRATE / "target/debug/witchgrid-rust-agent")
if not RUST.is_absolute():
    raise SystemExit(f"WITCHGRID_RUST_AGENT_BIN must be an absolute path, got {RUST}")
FINGERPRINT_CORPUS = Path(__file__).with_name("fingerprint_corpus.json")
FINGERPRINT_PROJECTION = Path(__file__).with_name("fingerprint_projection.json")
FINGERPRINT_KEY_CASES = Path(__file__).with_name("fingerprint_key_cases.json")
FINGERPRINT_NUMERIC_CASES = Path(__file__).with_name("fingerprint_numeric_cases.json")
FINGERPRINT_NUMERIC_EXTREMES = Path(__file__).with_name("fingerprint_numeric_extremes.json")
FINGERPRINT_STRING_VALUES = Path(__file__).with_name("fingerprint_string_values.json")
JSON_BOUNDARY_CASES = Path(__file__).with_name("json_boundary_cases.json")
NODE = "offline-fixture"
INVENTORY_KEYS = ("role", "hardware", "unmanaged_processes", "service_vram", "gpu_usage")
LITERAL = "space ; $(touch shell-was-used) *"
TEST_CUDA_ROOT_ENV = "WITCHGRID_TEST_CUDA_ROOT"
CUDA_ROOT_EXEC = "--cuda-root-exec"
SECCOMP_ERRNO_EXEC = "--seccomp-errno-exec"
# =1 in the test environment is forwarded to every Rust agent the fixture starts.
FORCE_PGID_FALLBACK_ENV = "WITCHGRID_RUST_FORCE_PGID_FALLBACK"


def _load_sibling(name):
    # The suite runs under `python3 -I`, which keeps the script directory off
    # sys.path: load the helper from this exact file, not by search.
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(f"{name}.py"))
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


# Feature parity, not byte parity (Nina, 2026-12-22): see semantic_http.py.
semantic_http = _load_sibling("semantic_http")
HttpResponse = semantic_http.HttpResponse
parse_response = semantic_http.parse_response
from_client = semantic_http.from_client
assert_semantically_equal = semantic_http.assert_semantically_equal
assert_parity = semantic_http.assert_parity


def copy_verified_oracle(destination):
    source = Path(os.environ.get(ORACLE_ENV, ""))
    if not source.is_absolute() or not source.is_file():
        raise ValueError(f"set {ORACLE_ENV} to the absolute path of the v0.9.7 Linux x86-64 release binary")
    # Verify the private copy we will execute, so replacement of the source
    # path cannot swap in a different executable after the hash check.
    shutil.copyfile(source, destination)
    digest = hashlib.sha256(destination.read_bytes()).hexdigest()
    if digest != SHA256:
        raise ValueError(f"v0.9.7 release SHA-256 mismatch (got {digest}, expected {SHA256})")
    destination.chmod(0o700)


def deadline(check, *, limit=14):
    expires = time.monotonic() + limit
    failure = None
    while time.monotonic() < expires:
        try:
            value = check()
            if value:
                return value
        except (OSError, http.client.HTTPException, sqlite3.OperationalError) as exc:
            failure = exc
        time.sleep(0.04)
    raise AssertionError(f"deadline exceeded for {check}, last error: {failure}")


def request(port, method, path, payload=None, *, timeout=4, raw_response=False):
    response, data = exchange(port, method, path, payload, timeout=timeout)
    if raw_response:
        return response.status, data
    return response.status, json.loads(data) if data else None


def exchange(port, method, path, payload=None, *, timeout=8, authorization=None):
    # HTTPConnection uses the given literal host directly and no proxy config.
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        body = payload
        if payload is not None and not isinstance(payload, bytes):
            body = json.dumps(payload)
        headers = {"Content-Type": "application/json", "Connection": "close"}
        if authorization is not None:
            headers["Authorization"] = authorization
        connection.request(method, path, body, headers)
        response = connection.getresponse()
        return response, response.read()
    finally:
        connection.close()


# Ports are handed out from below the kernel's ephemeral range, so an outbound
# connection cannot be assigned a port between our probe and the agent's bind.
# 18000-18999 (llama defaults, production 18571/18572), 8766 (production agent)
# and shared_port_base's 20000+ runs stay out of the pool.
_PORT_POOL = (10000, 18000)
_PORT_LOCK = threading.Lock()
_PORTS_GIVEN = set()
_PORT_CURSOR = [None]


def available_port():
    low, high = _PORT_POOL
    with contextlib.suppress(OSError, ValueError):
        ephemeral_low = int(Path("/proc/sys/net/ipv4/ip_local_port_range").read_text().split()[0])
        high = min(high, ephemeral_low)
    if high <= low:
        raise AssertionError(f"no port pool below the ephemeral range ({low}..{high})")
    with _PORT_LOCK:
        if _PORT_CURSOR[0] is None:
            # A per-process random start keeps concurrent runs apart.
            _PORT_CURSOR[0] = low + secrets.randbelow(high - low)
        for _ in range(high - low):
            port = _PORT_CURSOR[0]
            _PORT_CURSOR[0] = low + (port + 1 - low) % (high - low)
            if port in _PORTS_GIVEN:
                continue
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
                try:
                    sock.bind(("127.0.0.1", port))
                except OSError:
                    continue
            _PORTS_GIVEN.add(port)
            return port
    raise AssertionError("port pool exhausted")


def proc_stat(pid_or_path):
    path = pid_or_path if isinstance(pid_or_path, Path) else Path(f"/proc/{pid_or_path}")
    fields = (path / "stat").read_bytes().rsplit(b")", 1)[1].split()
    return int(fields[1]), fields[0].decode("ascii"), int(fields[2]), int(fields[3]), int(fields[19])


def stat(pid):
    return proc_stat(pid)[1:]


def marker_identity(rec):
    return rec["pgid"], rec["pgid"], rec["ticks"]


@contextlib.contextmanager
def child_process(pid):
    with contextlib.ExitStack() as files:
        dirfd = os.open(f"/proc/{pid}", os.O_DIRECTORY | os.O_RDONLY)
        files.callback(os.close, dirfd)
        anchored = Path(f"/proc/self/fd/{dirfd}")
        try:
            pidfd = os.pidfd_open(pid)
        except OSError as error:
            # The process was reaped between the two opens (by its parent, or
            # by this fixture's other waiter). Recent kernels answer ESRCH.
            # Older ones (the CI runner's 6.8) answer EINVAL while the number
            # is still a PGID/SID, i.e. for a reaped group leader whose
            # members are not all reaped yet. Letting it escape killed
            # reap_workers, so reparented service zombies were never reaped.
            if error.errno == errno.EINVAL:
                raise ProcessLookupError(errno.ESRCH, f"pid {pid} is no thread-group leader") from error
            raise
        files.callback(os.close, pidfd)
        # The anchored directory still has to refer to a child after opening
        # the pidfd, so PID reuse between the two opens cannot retarget it.
        parent, state, pgid, session, ticks = proc_stat(anchored)
        if parent != os.getpid():
            raise ChildProcessError
        yield anchored, pidfd, state, (pgid, session, ticks)


class FakeCP(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path != "/register":
            self.send_error(404)
            return
        record = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        # Compare in the handler. Never retain either wire credential in a capture.
        secret = self.server.expected_secret
        bearer = self.headers.get_all("Authorization", [])
        has_token = "_auth_token" in record
        token = record.pop("_auth_token", None)
        self.server.envelopes.append((
            self.command, self.path, self.headers.get_all("Content-Type"),
            bearer == (["Bearer " + secret] if secret else []),
            token == secret if secret else not has_token,
        ))
        # Catalog tests opt in to the measured catalog and runtime values.
        if self.server.raw_capture is not None:
            self.server.raw_capture.append({key: record.get(key) for key in ("models", "runtime")})
        # Inventory tests opt in to the measured hardware/VRAM/process values.
        if self.server.inventory_capture is not None:
            self.server.inventory_capture.append(
                {key: record.get(key, "<absent>") for key in INVENTORY_KEYS + ("agent_url",)})
        # Only the shape of Hemlock's dynamic inventory is relevant here.
        for key in ("role", "hardware", "models", "runtime", "unmanaged_processes", "service_vram", "gpu_usage"):
            if key in record:
                record[key] = type(record[key])
        self.server.registrations.append(record)
        if self.server.reply is not None:
            return self.server.reply(self)
        self.reply_ok()

    def reply_ok(self):
        data = b'{"ok":true}'
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def setup(self):
        super().setup()
        self.connection.settimeout(2)

    def log_message(self, *args):
        pass


class Fixture:
    def __init__(self, root, *, require_rust=True, secret=None, cp_port=None):
        self.root = root
        self.secret = secret
        self.owner = None
        self.sentinel = None
        self.sequence = 0
        self.logs = []
        # Set by stage_install_tools: the fake CUDA root both agents probe.
        self.cuda_root = None
        for name in ("state", "home", "declarations", "work", "models", "bin", "sentinel"):
            (root / name).mkdir(mode=0o700)
        # Keep process identity checks available, but exclude host inventory tools.
        for name in ("id", "stat", "ps"):
            utility = Path("/usr/bin") / name
            if utility.is_file():
                (root / "bin" / name).symlink_to(utility)
        if require_rust and not RUST.is_file():
            raise AssertionError(f"build the Rust binary first: {RUST}")

        # The CP integration runs only Rust and supplies its own loopback CP.
        self.server = None
        if cp_port is None:
            self.oracle = root / "hemlock-agent"
            copy_verified_oracle(self.oracle)
            self.server = HTTPServer(("127.0.0.1", 0), FakeCP)
            self.server.expected_secret = secret
            self.server.envelopes = []
            self.server.registrations = []
            self.server.raw_capture = None
            self.server.inventory_capture = None
            self.server.reply = None
            self.cp_thread = threading.Thread(target=self.server.serve_forever, daemon=True)
            self.cp_thread.start()
            cp_port = self.server.server_port
        self.cp_port = cp_port
        self.reaper_stop = threading.Event()
        self.reaper = threading.Thread(target=self.reap_workers, daemon=True)
        self.reaper.start()

    def markers(self):
        for directory in ("work", "sentinel"):
            for marker in (self.root / directory).glob("process-*.json"):
                with contextlib.suppress(FileNotFoundError):
                    yield directory, json.loads(marker.read_text())

    def reap_workers(self):
        while not self.reaper_stop.wait(0.025):
            for directory, rec in self.markers():
                if directory != "work":
                    continue  # Sentinel cleanup reaps its Popen and worker.
                with contextlib.suppress(ChildProcessError, ProcessLookupError, FileNotFoundError):
                    with child_process(rec["pid"]) as (_, pidfd, _, identity):
                        if identity == marker_identity(rec):
                            os.waitid(os.P_PIDFD, pidfd, os.WEXITED | os.WNOHANG)

    def sweep_children(self, pending):
        markers = {rec["pid"]: rec for _, rec in self.markers()}
        directories = {self.root, self.root / "work", self.root / "sentinel"}
        direct = {proc.pid for proc in (self.owner, self.sentinel) if proc is not None}
        for path in Path("/proc").iterdir():
            if not path.name.isdecimal():
                continue
            pid = int(path.name)
            if pid in direct:
                continue  # Popen owns these waits, including on a timeout.
            if pid in pending:
                continue
            try:
                parent = proc_stat(path)[0]
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
            if parent != os.getpid():
                continue
            with contextlib.suppress(ChildProcessError, ProcessLookupError, FileNotFoundError):
                with child_process(pid) as (anchored, pidfd, state, identity):
                    dead = state in ("Z", "X", "x")
                    if dead:
                        # A zombie has no cwd. Its marker supplies its identity.
                        rec = markers.get(pid)
                        if rec is None or identity != marker_identity(rec):
                            continue
                    # A newly adopted child may not have written a marker yet.
                    elif (anchored / "cwd").readlink() not in directories:
                        continue
                    pending[pid] = os.dup(pidfd)
                    if not dead:
                        signal.pidfd_send_signal(pidfd, signal.SIGKILL)
        return all(not self.marker_alive(rec) for rec in markers.values())

    def clean_children(self):
        pending = {}
        quiet_passes = 0

        def children_gone():
            nonlocal quiet_passes
            marked_gone = self.sweep_children(pending)
            # Keep the pidfd through reaping, including for children that die
            # without writing a marker and lose their cwd on exit.
            for pid, pidfd in list(pending.items()):
                try:
                    if os.waitid(os.P_PIDFD, pidfd, os.WEXITED | os.WNOHANG) is None:
                        continue
                except (ChildProcessError, ProcessLookupError):
                    pass
                os.close(pending.pop(pid))
            # Recheck after a parent may have exited during the previous scan.
            quiet_passes = quiet_passes + 1 if not pending and marked_gone else 0
            return quiet_passes == 2

        try:
            deadline(children_gone, limit=4)
        finally:
            for pidfd in pending.values():
                os.close(pidfd)
        for _, rec in self.markers():
            if re.fullmatch(r"/tmp/witchgrid-[0-9A-F]{32}\.log", rec["log"]):
                Path(rec["log"]).unlink(missing_ok=True)

    def stop_sentinel(self):
        if self.sentinel is not None:
            self.sentinel.kill()
            self.sentinel.wait(timeout=4)
            self.sentinel = None

    def close(self):
        try:
            with contextlib.ExitStack() as cleanup:
                cleanup.callback(self.clean_children)
                cleanup.callback(self.stop_sentinel)
                self.handoff()
        finally:
            self.reaper_stop.set()
            self.reaper.join(timeout=2)
            if self.server is not None:
                self.server.shutdown()
                self.server.server_close()
                self.cp_thread.join(timeout=2)

    @staticmethod
    def marker_alive(rec):
        try:
            return stat(rec["pid"])[1:] == marker_identity(rec)
        except (FileNotFoundError, ProcessLookupError):
            return False

    def env(self):
        return {
            "HOME": str(self.root / "home"), "PATH": str(self.root / "bin"),
            "XDG_CONFIG_HOME": str(self.root / "home"), "XDG_DATA_HOME": str(self.root / "home"),
            "TMPDIR": str(self.root), "LANG": "C", "PYTHONDONTWRITEBYTECODE": "1",
            "WG_TEST_CANARY": "should stay with the agent", "WG_TEST_PASS": "allowlisted",
            "PORT": "1", "CUDA_VISIBLE_DEVICES": "99",
        }

    def handoff(self):
        if self.owner is None:
            return
        owner = self.owner
        if owner.poll() is None:
            owner.terminate()
            try:
                owner.wait(timeout=4)
            except subprocess.TimeoutExpired:
                owner.kill()
                owner.wait(timeout=4)
        self.owner = None

    def agent(self, engine, *, heartbeat_seconds=1, workload_ports=(), extra_env=None,
              executable=None, new_session=False, wrap=()):
        """Start `engine` ("hemlock"/"rust"). `executable` runs an installed copy
        instead of the fixture binary; `new_session` starts it as its own
        session leader, as systemd does for a unit's main process. `wrap` is an
        argv prefix that ends by exec'ing the binary (e.g. seccomp_errno_wrap)."""
        assert self.owner is None, "previous agent must be reaped before any handoff"
        if self.server is None and engine != "rust":
            raise ValueError("only the Rust agent can use the external test CP")
        self.agent_port = available_port()
        while self.agent_port in workload_ports:
            self.agent_port = available_port()
        env = self.env() | {
            "WITCHGRID_CP_URL": f"http://127.0.0.1:{self.cp_port}",
            "WITCHGRID_AGENT_URL": f"http://127.0.0.1:{self.agent_port}",
            "WITCHGRID_AGENT_HOST": "127.0.0.1", "WITCHGRID_AGENT_PORT": str(self.agent_port),
            "WITCHGRID_NODE_ID": NODE, "WITCHGRID_HEARTBEAT_SECONDS": str(heartbeat_seconds),
            "WITCHGRID_DATA_DIR": str(self.root / "state"),
            "WITCHGRID_LOCAL_SERVICES": str(self.root / "declarations"),
            "WITCHGRID_MODEL_DIR": str(self.root / "models"),
        }
        if self.secret is not None:
            env["WITCHGRID_SHARED_SECRET"] = self.secret
        if engine == "rust" and os.environ.get(FORCE_PGID_FALLBACK_ENV) == "1":
            # CI-like runs on a kernel with pidfd group signals: the Rust agent
            # takes the verified kill(-pgid) fallback (scripts/ci-oracle.sh
            # forwards the variable and reports the mode it selected).
            env[FORCE_PGID_FALLBACK_ENV] = "1"
        binary = [executable or (self.oracle if engine == "hemlock" else RUST)]
        if self.cuda_root is not None:
            if engine == "rust":
                env[TEST_CUDA_ROOT_ENV] = str(self.cuda_root)
            else:
                # v0.9.7 probes only the fixed /usr/local/cuda/bin/nvcc and
                # then `which nvcc` on PATH (CUDA_HOME/CUDA_PATH are not read),
                # so it gets the same root through a private mount namespace.
                binary = [sys.executable, "-I", str(Path(__file__).resolve()), CUDA_ROOT_EXEC,
                          str(self.root / "usr-local"), str(binary[0])]
        if wrap:
            assert self.cuda_root is None, "one exec wrapper at a time"
            binary = [*wrap, str(binary[0])]
        env.update(extra_env or {})
        self.sequence += 1
        path = self.root / f"{self.sequence}-{engine}.log"
        self.logs.append(path)
        with path.open("wb") as log:
            self.owner = subprocess.Popen(
                binary,
                env=env, cwd=self.root, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                start_new_session=new_session,
            )

        def health():
            if self.owner.poll() is not None:
                raise AssertionError(f"{engine} exited early with {self.owner.returncode}")
            return self.call("GET", "/healthz")[0] == 200

        deadline(health)
        if engine == "hemlock":
            deadline(lambda: any(r.get("agent_url") == env["WITCHGRID_AGENT_URL"] and
                                 r.get("agent_version") == "0.9.7" for r in self.server.registrations))

    def declare(self, port, device, *, drain=0.15):
        declaration = {
            "name": "fake", "argv": [str(CRATE / "tests/fake_service.py"), LITERAL, "port={port}"],
            "cwd": str(self.root / "work"), "env": {"DEVICE": device, "DRAIN": str(drain)},
            "inherit_env": ["WG_TEST_PASS"], "port": port, "health_path": "/ready-test",
        }
        path = self.root / "declarations/fake.json"
        path.write_text(json.dumps(declaration))
        path.chmod(0o600)

    def start_sentinel(self, port):
        with (self.root / "sentinel.log").open("wb") as log:
            self.sentinel = subprocess.Popen(
                [CRATE / "tests/fake_service.py", "sentinel"],
                cwd=self.root / "sentinel", env=self.env() | {"PORT": str(port)},
                start_new_session=True, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
            )
        return self.inspect(port)

    def call(self, method, path, payload=None):
        return request(self.agent_port, method, path, payload, timeout=8)

    def inspect(self, port):
        def read():
            status, body = request(port, "GET", "/inspect")
            return body if status == 200 else None
        return deadline(read)

    def inspect_health(self, port):
        def read():
            return request(port, "GET", "/health")[0]
        return deadline(read)

    def read_db(self):
        path = self.root / "state/witchgrid-agent.db"
        return contextlib.closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=2))

    def row(self, service_id):
        with self.read_db() as db:
            db.row_factory = sqlite3.Row
            return dict(db.execute("select * from services where id = ?", (service_id,)).fetchone())


@contextlib.contextmanager
def fixture(*, require_rust=True, secret=None, cp_port=None):
    with tempfile.TemporaryDirectory(prefix="witchgrid-parity-", dir="/tmp") as directory:
        lab = Fixture(Path(directory), require_rust=require_rust, secret=secret, cp_port=cp_port)
        try:
            yield lab
        except Exception:
            for log in lab.logs:
                if not secret:  # A leak regression must not publish credentials to the runner.
                    print(f"--- {log.name} ---\n{log.read_text(errors='replace')[-6000:]}", flush=True)
            raise
        finally:
            lab.close()


def placement(port, gpus):
    return {
        "profile_name": "fixture-pinned", "port": port, "gpus": gpus, "model": "/bin/false",
        "profile": {
            "binary": "local", "local_service": "fake", "__version": 7, "extra_flags": ["wrong"],
            "pin": {"node_id": NODE, "port": port, "gpus": gpus},
        },
    }


def durable_fields(row):
    # Hemlock's heartbeat refreshes VRAM observations even on a CPU-only host.
    return {key: value for key, value in row.items() if key not in ("vram_json", "vram_measured_at")}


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
                with self.assertRaisesRegex(ValueError, "release SHA-256 mismatch"):
                    copy_verified_oracle(destination)
            self.assertFalse(destination.stat().st_mode & 0o111)

    def test_verified_copy_accepts_path_with_spaces_and_is_private(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source, destination = root / "release binary", root / "private-oracle"
            data = b"fixture bytes, never executed"
            source.write_bytes(data)
            source.chmod(0o600)
            digest = hashlib.sha256(data).hexdigest()
            with (mock.patch.dict(os.environ, {ORACLE_ENV: str(source)}),
                  mock.patch(f"{__name__}.SHA256", digest)):
                copy_verified_oracle(destination)
            self.assertEqual(destination.read_bytes(), data)
            self.assertEqual(destination.stat().st_mode & 0o777, 0o700)
            self.assertEqual(source.stat().st_mode & 0o777, 0o600)


class FixtureRegressions(unittest.TestCase):
    def test_request_uses_http_connection_and_closes_it(self):
        with mock.patch.object(http.client, "HTTPConnection") as connect:
            connection = connect.return_value
            response = connection.getresponse.return_value
            response.status = 201
            response.read.return_value = b'{"ok": true}'

            self.assertEqual(request(4321, "POST", "/example", {"value": 1}, timeout=2),
                             (201, {"ok": True}))
            connect.assert_called_once_with("127.0.0.1", 4321, timeout=2)
            connection.request.assert_called_once_with(
                "POST", "/example", '{"value": 1}',
                {"Content-Type": "application/json", "Connection": "close"},
            )
            connection.close.assert_called_once_with()

            connection.getresponse.side_effect = OSError("response failed")
            with self.assertRaisesRegex(OSError, "response failed"):
                request(4321, "GET", "/example")
            self.assertEqual(connection.close.call_count, 2)

            connection.getresponse.side_effect = None
            raw = b'{"value":-0e0,"integer":9223372036854775808}'
            self.assertEqual(request(4321, "POST", "/example", raw), (201, {"ok": True}))
            self.assertIs(connection.request.call_args.args[2], raw)
            self.assertEqual(connection.close.call_count, 3)

            raw = br'{"profile_name":"first","profile_name":"second","profile":{"a\u0000b":true}}'
            response.status = 422
            response.read.return_value = b"duplicate field"
            self.assertEqual(request(4321, "POST", "/services", raw, raw_response=True),
                             (422, b"duplicate field"))
            self.assertIs(connection.request.call_args.args[2], raw)
            self.assertEqual(connection.close.call_count, 4)

    def test_close_reaps_sentinel_when_inspect_fails_before_markers(self):
        popen = subprocess.Popen

        def start_without_markers(_argv, **kwargs):
            # Keep a real child alive past the cleanup timeout without opening a socket.
            return popen([sys.executable, "-c", "import time; time.sleep(10)"], **kwargs)

        with self.assertRaisesRegex(RuntimeError, "inspect failed"):
            with fixture() as lab:
                with (
                    mock.patch.object(subprocess, "Popen", side_effect=start_without_markers),
                    mock.patch.object(lab, "inspect", side_effect=RuntimeError("inspect failed")),
                ):
                    try:
                        lab.start_sentinel(1)
                    finally:
                        sentinel = lab.sentinel
                        self.assertEqual(list(lab.markers()), [])
        self.assertIsNotNone(sentinel.returncode)

    def test_reaper_survives_pidfd_open_einval(self):
        # Linux 6.8 answers EINVAL (not ESRCH) when a marked group leader is
        # reaped between child_process's /proc open and pidfd_open while its
        # PGID is still held. That used to kill reap_workers, so no later
        # reparented service was reaped and an agent's stop waited for a
        # zombie-held group (CI run 50831397395, ServiceCreateListRelease).
        real_pidfd_open = os.pidfd_open
        with fixture() as lab:
            pid = os.posix_spawn(sys.executable, [sys.executable, "-I", "-c", "import time; time.sleep(0.5)"],
                                 {}, setsid=True)
            handle = real_pidfd_open(pid)  # Cleanup signals and waits through this, never by number.
            try:
                ticks = proc_stat(pid)[4]
                (lab.root / "work" / f"process-{pid}.json").write_text(json.dumps(
                    {"pid": pid, "pgid": pid, "ticks": ticks, "log": "/dev/null"}))
                inject, reaper_hits = threading.Event(), []
                inject.set()

                def pidfd_open(target, *args):
                    if target == pid and inject.is_set():
                        if threading.current_thread() is lab.reaper:
                            reaper_hits.append(target)
                        raise OSError(errno.EINVAL, "Invalid argument")
                    return real_pidfd_open(target, *args)

                with mock.patch.object(os, "pidfd_open", pidfd_open):
                    with self.assertRaises(ProcessLookupError):
                        with child_process(pid):
                            pass
                    deadline(lambda: reaper_hits)
                    inject.clear()
                    # The reaper is still running and reaps the child once it exits.
                    deadline(lambda: not Path(f"/proc/{pid}").exists(), limit=8)
                self.assertTrue(lab.reaper.is_alive())
            finally:
                with contextlib.suppress(ProcessLookupError):
                    signal.pidfd_send_signal(handle, signal.SIGKILL)
                with contextlib.suppress(ChildProcessError):
                    os.waitid(os.P_PIDFD, handle, os.WEXITED)
                os.close(handle)


class FingerprintCorpus(unittest.TestCase):
    def test_source_bytes_match_pinned_hashes(self):
        cases = json.loads(FINGERPRINT_CORPUS.read_text(encoding="utf-8"))
        self.assertTrue(cases)
        self.assertEqual(len({case["name"] for case in cases}), len(cases))
        for case in cases:
            with self.subTest(case=case["name"]):
                for canonical, fingerprint in (("canonical_input", "input_profile_fp"),
                                               ("canonical_persisted", "expected_profile_fp")):
                    digest = hashlib.sha256(case[canonical].encode("utf-8")).hexdigest()
                    self.assertEqual(digest[:16], case[fingerprint], canonical)


class FingerprintRelease(unittest.TestCase):
    def test_release_create_list_and_reopen(self):
        self.check_create_and_handoffs((("created", "hemlock"), ("reopened", "hemlock")))

    def test_rust_create_reopen_and_hemlock_handoff(self):
        self.check_create_and_handoffs((
            ("created", "rust"), ("reopened", "rust"),
            ("hemlock_handoff", "hemlock"), ("rust_handoff", "rust"),
        ))

    def check_create_and_handoffs(self, phases):
        cases = json.loads(FINGERPRINT_CORPUS.read_text(encoding="utf-8"))
        self.assertTrue(cases)
        with fixture(require_rust=any(engine == "rust" for _, engine in phases)) as lab:
            lab.agent(phases[0][1])
            created = {}
            identities = {}
            for case in cases:
                name = case["name"]
                with self.subTest(case=name):
                    port = available_port()
                    lab.declare(port, "fingerprint")
                    envelope = json.dumps({"profile_name": name, "port": port, "gpus": []})
                    raw = (envelope[:-1] + ',"profile":' + case["profile_json"] + "}").encode("utf-8")
                    status, record = lab.call("POST", "/services", raw)
                    self.assertEqual(status, 201, record)
                    created[name] = record
                    identities[name] = stat(record["pid"])[1:]
            self.assertEqual(len(created), len(cases))

            for index, (phase, engine) in enumerate(phases):
                if index:
                    lab.handoff()
                    lab.agent(engine)
                status, rows = lab.call("GET", "/services")
                self.assertEqual(status, 200, rows)
                self.assertCountEqual([row["id"] for row in rows], [r["id"] for r in created.values()])
                by_id = {row["id"]: row for row in rows}
                for case in cases:
                    name = case["name"]
                    with self.subTest(case=name, phase=phase):
                        record = created[name]
                        row = by_id[record["id"]]
                        self.assertEqual((row["pid"], row["state"], row["alive"]), (record["pid"], "running", True))
                        self.assertEqual(stat(record["pid"])[1:], identities[name])
                        stored = lab.row(record["id"])["profile_json"]
                        print(json.dumps({
                            "case": name, "phase": phase, "engine": engine, "profile_fp": row["profile_fp"],
                            "stored_profile_json": stored,
                        }), flush=True)
                        self.assertEqual(row["profile_fp"], case["expected_profile_fp"])
                        self.assertEqual(stored, case["stored_profile_json"])


class FingerprintProjectionRelease(unittest.TestCase):
    def setUp(self):
        self.corpus = json.loads(FINGERPRINT_PROJECTION.read_text(encoding="utf-8"))

    def create_profile(self, lab, case):
        port = available_port()
        lab.declare(port, "fingerprint-projection")
        envelope = json.dumps({"profile_name": case["name"], "port": port, "gpus": []})
        raw = (envelope[:-1] + ',"profile":' + case["profile_json"] + "}").encode("utf-8")
        status, record = lab.call("POST", "/services", raw)
        self.assertEqual(status, 201, record)
        self.assertEqual((record["profile"], record["port"]), (case["name"], port))
        return record

    def assert_storage(self, lab, expected):
        with lab.read_db() as db:
            stored = dict(db.execute("select id, cast(profile_json as blob) from services"))
        self.assertEqual(stored, expected)

    def assert_live_row(self, row, created, expected_fp):
        self.assertEqual((row["id"], row["pid"], row["port"]),
                         (created["id"], created["pid"], created["port"]))
        self.assertEqual((row["state"], row["alive"]), ("running", True))
        self.assertEqual(row["profile_fp"], expected_fp)

    def test_projected_profiles_list_with_source_hashes(self):
        cases = self.corpus["projection"]
        self.assertEqual(len(cases), 3)
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine)
                created = [self.create_profile(lab, case) for case in cases]
                status, rows = lab.call("GET", "/services")
                self.assertEqual(status, 200, rows)
                self.assertCountEqual([row["id"] for row in rows], [r["id"] for r in created])
                by_id = {row["id"]: row for row in rows}
                self.assert_storage(lab, {
                    record["id"]: case["stored_profile_json"].encode("utf-8")
                    for case, record in zip(cases, created)
                })
                for case, record in zip(cases, created):
                    self.assert_live_row(by_id[record["id"]], record, case["expected_profile_fp"])

    def test_nested_keys_member_listing_differs(self):
        case = self.corpus["keys_shadow"]
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine)
                created = self.create_profile(lab, case)
                status, body = request(lab.agent_port, "GET", "/services", timeout=8,
                                       raw_response=True)
                print(json.dumps({"case": case["name"], "engine": engine,
                                  "list_status": status, "body": json.loads(body)}), flush=True)
                if engine == "hemlock":
                    self.assertEqual((status, body), (500, b'{"error":"internal"}'))
                else:
                    self.assertEqual(status, 200, body)
                    rows = json.loads(body)
                    self.assertEqual(len(rows), 1)
                    self.assert_live_row(rows[0], created, case["rust_profile_fp"])
                self.assert_storage(lab, {created["id"]: case["stored_profile_json"].encode("utf-8")})
                worker = lab.inspect(created["port"])
                self.assertNotEqual(worker["pid"], created["pid"])
                self.assertEqual(worker["pgid"], created["pid"])


class RawFingerprintRelease(unittest.TestCase):
    def check_raw_cases(self, owners, *, cases=None):
        if cases is None:
            cases = json.loads(self.corpus.read_text(encoding="utf-8"))
        self.assertTrue(cases)
        self.assertEqual(len({case["name"] for case in cases}), len(cases))
        origin = owners[0]
        with fixture() as lab:
            lab.agent(origin)
            created = {}
            for case in cases:
                name = case["name"]
                port = available_port()
                lab.declare(port, self.device)
                # Preserve the raw tokens, including numbers, escapes and duplicate keys.
                raw = case["request_json"]
                if raw.startswith("{"):
                    # Keep profile error columns independent of the dynamic port.
                    raw = raw[:-1] + f',"port":{port},"gpus":[]}}'
                status, body = request(lab.agent_port, "POST", "/services", raw.encode("utf-8"),
                                       timeout=8, raw_response=True)
                print(json.dumps({"case": name, "origin": origin, "post_status": status}), flush=True)
                expected = case[origin]
                self.assertEqual(status, expected["status"], (name, origin, body))
                if "error_body" in expected:
                    self.assertEqual(body, expected["error_body"].encode("utf-8"), (name, origin))
                if status == 201:
                    record = json.loads(body)
                    self.assertEqual((record["profile"], record["port"]), (name, port))
                    if "legacy_profile_json" in case:
                        # Restore the exact pre-policy text into the private fixture.
                        path = lab.root / "state/witchgrid-agent.db"
                        with contextlib.closing(sqlite3.connect(path, timeout=2)) as db, db:
                            self.assertEqual(db.execute(
                                "update services set profile_json = ? where id = ?",
                                (case["legacy_profile_json"], record["id"]),
                            ).rowcount, 1)
                    worker = lab.inspect(port)
                    self.assertNotEqual(worker["pid"], record["pid"])
                    self.assertEqual(worker["pgid"], record["pid"])
                    leader_identity = stat(record["pid"])[1:]
                    self.assertEqual(leader_identity[:2], (record["pid"], record["pid"]))
                    worker_identity = stat(worker["pid"])[1:]
                    self.assertEqual(worker_identity[:2], leader_identity[:2])
                    created[name] = (record, leader_identity, worker, worker_identity)

            expected_ids = [record["id"] for record, *_ in created.values()]
            for phase, owner in zip(("created", "takeover", "handback"), owners):
                if phase != "created":
                    previous = lab.owner
                    lab.handoff()
                    self.assertIsNotNone(previous.returncode)
                    lab.agent(owner)
                status, rows = lab.call("GET", "/services")
                self.assertEqual(status, 200, rows)
                self.assertCountEqual([row["id"] for row in rows], expected_ids)
                with lab.read_db() as db:
                    columns = {column[1] for column in db.execute("pragma table_info(services)")}
                    stored = dict(db.execute("select id, cast(profile_json as blob) from services"))
                # The listing derives profile_fp from profile_json. SQLite has no profile_fp column.
                self.assertNotIn("profile_fp", columns)
                self.assertCountEqual(stored, expected_ids)
                self.assertEqual(len(list(lab.markers())), 2 * len(created))
                by_id = {row["id"]: row for row in rows}
                for case in cases:
                    name = case["name"]
                    if name not in created:
                        continue
                    with self.subTest(case=name, origin=origin, phase=phase):
                        record, leader, worker, worker_identity = created[name]
                        service_id, pid = record["id"], record["pid"]
                        row = by_id[service_id]
                        actual_leader = stat(pid)[1:]
                        actual_worker = lab.inspect(record["port"])
                        actual_worker_identity = stat(actual_worker["pid"])[1:]
                        print(json.dumps({
                            "case": name, "origin": origin, "phase": phase, "owner": owner,
                            "list_status": status, "profile_fp": row["profile_fp"],
                            "stored_profile_json": stored[service_id].decode("utf-8"),
                            "leader": [pid, *actual_leader],
                            "worker": [actual_worker["pid"], *actual_worker_identity],
                        }), flush=True)
                        self.assertEqual((row["pid"], row["state"], row["alive"]), (pid, "running", True))
                        self.assertEqual((row["profile"], row["port"]), (name, record["port"]))
                        self.assertEqual((actual_leader, actual_worker, actual_worker_identity),
                                         (leader, worker, worker_identity))
                        expected = case[origin]
                        self.assertEqual(stored[service_id], expected["stored_profile_json"].encode("utf-8"))
                        self.assertEqual(row["profile_fp"], expected["profile_fp"][owner])


class FingerprintKeyRelease(RawFingerprintRelease):
    corpus = FINGERPRINT_KEY_CASES
    device = "fingerprint-keys"

    def test_hemlock_create_rust_takeover_hemlock_handback(self):
        self.check_raw_cases(("hemlock", "rust", "hemlock"))

    def test_rust_rejects_duplicate_and_nul_keys(self):
        self.check_raw_cases(("rust",))

    def test_pre_policy_nul_profile_survives_rust_hemlock_rust_handoff(self):
        case = next(case for case in json.loads(self.corpus.read_text(encoding="utf-8"))
                    if case["name"] == "escaped_nul_key_collision")
        old = case["rust_before_fix"]
        legacy = old["stored_profile_json"]
        expected_hash = old["profile_fp"]["hemlock"]
        self.check_raw_cases(("rust", "hemlock", "rust"), cases=[{
            "name": case["name"],
            "request_json": json.dumps({"profile_name": case["name"],
                                        "profile": {"binary": "local", "local_service": "fake"}}),
            "legacy_profile_json": legacy,
            "rust": {"status": 201, "stored_profile_json": legacy,
                     "profile_fp": {"rust": expected_hash, "hemlock": expected_hash}},
        }])


class FingerprintNumericRelease(RawFingerprintRelease):
    corpus = FINGERPRINT_NUMERIC_CASES
    device = "fingerprint-numeric"

    def test_hemlock_create_rust_takeover_hemlock_handback(self):
        self.check_raw_cases(("hemlock", "rust", "hemlock"))

    def test_rust_create_hemlock_takeover_rust_handback(self):
        self.check_raw_cases(("rust", "hemlock", "rust"))


class FingerprintNumericExtremesRelease(RawFingerprintRelease):
    device = "fingerprint-numeric-extremes"

    def setUp(self):
        self.cases = json.loads(FINGERPRINT_NUMERIC_EXTREMES.read_text(encoding="utf-8"))

    def test_hemlock_create_rust_takeover_hemlock_handback(self):
        self.check_raw_cases(("hemlock", "rust", "hemlock"), cases=self.cases["accepted"])

    def test_rust_create_hemlock_takeover_rust_handback(self):
        self.check_raw_cases(("rust", "hemlock", "rust"), cases=self.cases["accepted"])

    def test_nested_overflow_error_and_launch_side_effect(self):
        for case in self.cases["overflow"]:
            for engine in ("hemlock", "rust"):
                with self.subTest(case=case["name"], engine=engine), fixture() as lab:
                    port = available_port()
                    lab.declare(port, self.device)
                    lab.agent(engine, workload_ports=(port,))
                    # Keep the Axum error's profile column independent of the chosen port.
                    raw = case["request_json"][:-1] + f',"port":{port},"gpus":[]}}'
                    status, body = request(lab.agent_port, "POST", "/services", raw.encode("utf-8"),
                                           timeout=8, raw_response=True)
                    expected = case[engine]
                    self.assertEqual((status, body), (expected["status"], expected["error_body"].encode()))
                    self.assertEqual(lab.call("GET", "/services"), (200, []))
                    with lab.read_db() as db:
                        self.assertEqual(db.execute("select * from services").fetchall(), [])

                    if expected["process_markers"]:
                        # Hemlock has spawned before finish_spawn fails to serialize the profile.
                        worker = lab.inspect(port)
                        markers = {rec["pid"]: rec for _, rec in lab.markers()}
                        self.assertEqual(len(markers), expected["process_markers"])
                        leader = worker["pgid"]
                        self.assertNotEqual(leader, worker["pid"])
                        self.assertCountEqual(markers, (leader, worker["pid"]))
                        self.assertEqual(worker["bind"], ["127.0.0.1", port])
                        self.assertEqual(worker["DEVICE"], self.device)
                        for pid, rec in markers.items():
                            self.assertEqual(stat(pid)[1:], (leader, leader, rec["ticks"]))
                    else:
                        self.assertEqual(list(lab.markers()), [])
                        with lab.read_db() as db:
                            self.assertEqual(db.execute("select * from rust_local_identity").fetchall(), [])


class FingerprintStringValuesRelease(RawFingerprintRelease):
    corpus = FINGERPRINT_STRING_VALUES
    device = "fingerprint-string-values"

    def test_hemlock_create_rust_takeover_hemlock_handback(self):
        self.check_raw_cases(("hemlock", "rust", "hemlock"))

    def test_rust_create_hemlock_takeover_rust_handback_and_reject_raw_control(self):
        self.check_raw_cases(("rust", "hemlock", "rust"))


class JsonBoundaryRelease(RawFingerprintRelease):
    corpus = JSON_BOUNDARY_CASES
    device = "json-boundaries"

    def test_hemlock_create(self):
        self.check_raw_cases(("hemlock",))

    def test_rust_create(self):
        cases = json.loads(self.corpus.read_text(encoding="utf-8"))
        cases.extend([
            {"name": "nested_escaped_duplicate_key",
             "request_json": r'{"profile":{"binary":"local","local_service":"fake","intent":[{"x":1,"\u0078":2}]}}',
             "rust": {"status": 422}},
            {"name": "nested_nul_key",
             "request_json": r'{"profile":{"binary":"local","local_service":"fake","intent":[{"\u0000x":1}]}}',
             "rust": {"status": 422}},
            {"name": "duplicate_in_ignored_envelope_field",
             "request_json": r'{"profile":{"binary":"local","local_service":"fake"},"ignored":[{"x":1,"x":2}]}',
             "rust": {"status": 422}},
        ])
        self.check_raw_cases(("rust",), cases=cases)


FINGERPRINT_GENERATED = Path(__file__).with_name("fingerprint_generated.json")
RECORD_GENERATED_ENV = "WITCHGRID_RECORD_GENERATED"


class FingerprintGeneratedRelease(unittest.TestCase):
    """The seeded generated corpus (tests/gen_fingerprint_corpus.py) created
    through both runtimes: status, error body, SQLite profile_json bytes and
    the listing profile_fp must be equal for every case."""

    BATCH = 20

    def run_engine(self, engine, cases):
        out = {}
        with fixture() as lab:
            lab.agent(engine, heartbeat_seconds=120)
            for start in range(0, len(cases), self.BATCH):
                created = {}
                for case in cases[start:start + self.BATCH]:
                    port = available_port()
                    lab.declare(port, "generated")
                    envelope = json.dumps({"profile_name": case["name"], "port": port, "gpus": []})
                    raw = (envelope[:-1] + ',"profile":' + case["profile_json"] + "}").encode("utf-8")
                    status, body = request(lab.agent_port, "POST", "/services", raw, timeout=10,
                                           raw_response=True)
                    if status == 201:
                        created[case["name"]] = json.loads(body)
                        out[case["name"]] = {"status": status}
                    else:
                        out[case["name"]] = {"status": status, "error_body": body.decode("utf-8", "replace")}
                status, listing = lab.call("GET", "/services")
                self.assertEqual(status, 200, listing)
                by_id = {e["id"]: e for e in listing}
                with lab.read_db() as db:
                    stored = dict(db.execute("select id, cast(profile_json as blob) from services"))
                for name, record in created.items():
                    out[name]["stored_profile_json"] = stored[record["id"]].decode("utf-8")
                    out[name]["profile_fp"] = by_id[record["id"]]["profile_fp"]
                for record in created.values():
                    status, _ = lab.call("POST", "/services/stop", {"id": record["id"], "grace_s": 1})
                    self.assertEqual(status, 204, record)
            # Two markers (wrapper + worker) per process the runtime launched.
            out["<launched>"] = len(list((lab.root / "work").glob("process-*.json"))) // 2
        return out

    def test_generated_corpus_matches_v097(self):
        corpus = json.loads(FINGERPRINT_GENERATED.read_text(encoding="utf-8"))
        cases = corpus["cases"]
        self.assertGreaterEqual(len(cases), 300)
        hemlock, rust = self.run_engine("hemlock", cases), self.run_engine("rust", cases)
        launched = {"hemlock": hemlock.pop("<launched>"), "rust": rust.pop("<launched>")}
        mismatches = {name: {"hemlock": hemlock[name], "rust": rust[name]}
                      for name in hemlock if hemlock[name] != rust[name]}
        record = os.environ.get(RECORD_GENERATED_ENV)
        if record:
            for case in cases:
                case["hemlock"] = hemlock[case["name"]]
            Path(record).write_text(json.dumps(corpus, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
        self.maxDiff = None
        self.assertEqual(mismatches, {})
        # Decided: an object/array `__version` gets v0.9.7's 400 bind error,
        # but v0.9.7 has already launched (and leaves running) the process;
        # Rust refuses before launch.
        bind = [name for name, v in hemlock.items()
                if v.get("error_body", "").startswith('{"error":"Cannot bind value of type: ')]
        accepted = sum(1 for v in hemlock.values() if v["status"] == 201)
        self.assertEqual(accepted + len(bind), len(cases))
        self.assertEqual(launched, {"hemlock": len(cases), "rust": accepted})
        for case in cases:
            if "hemlock" in case:
                with self.subTest(case=case["name"]):
                    self.assertEqual(hemlock[case["name"]], case["hemlock"])
        print(f"generated corpus: {len(cases)} cases, {accepted} accepted, {len(bind)} bind errors", flush=True)


def typed_json(data):
    """JSON with number spellings and kinds kept, so 3, 3.0 and true differ."""
    return json.loads(data, parse_int=lambda s: ("int", s), parse_float=lambda s: ("float", s))


class VersionScalarRelease(unittest.TestCase):
    """Every scalar `__version` (and a missing one): create status and body
    `profile_version`, the stored column (type and quoted bytes) and the
    listing `profile_version` must equal v0.9.7's."""

    CASES = {
        "string-digits": '"7"', "string-word": '"abc"', "string-empty": '""',
        "int": "3", "int-negative": "-2", "int-large": "1234567890123",
        "float": "2.5", "float-integral": "3.0", "float-exponent": "1e3",
        "true": "true", "false": "false", "null": "null", "missing": None,
        # Outside i64 or spelled with an exponent (Hemlock prints `1e+20`).
        "float-1e20": "1e20", "float-1e21": "1e21", "float-1.5e300": "1.5e300",
        "float-neg-1e20": "-1e20", "float-1e-7": "1e-7", "int-beyond-u64": "123456789012345678901",
    }

    def run_engine(self, engine):
        out = {}
        with fixture() as lab:
            lab.agent(engine, heartbeat_seconds=120)
            created = {}
            for name, version in self.CASES.items():
                port = available_port()
                lab.declare(port, "version")
                profile = '{"binary":"local","local_service":"fake"'
                profile += "}" if version is None else ',"__version":' + version + "}"
                envelope = json.dumps({"profile_name": name, "port": port, "gpus": []})
                raw = (envelope[:-1] + ',"profile":' + profile + "}").encode("utf-8")
                status, body = request(lab.agent_port, "POST", "/services", raw, timeout=10, raw_response=True)
                out[name] = {"status": status}
                if status != 201:
                    out[name]["error_body"] = body.decode("utf-8", "replace")
                    continue
                record = typed_json(body)
                created[name] = record["id"]
                out[name]["created"] = record.get("profile_version", "<absent>")
            status, listing = request(lab.agent_port, "GET", "/services", raw_response=True)
            self.assertEqual(status, 200, listing)
            by_id = {e["id"]: e for e in typed_json(listing)}
            with lab.read_db() as db:
                for name, service_id in created.items():
                    out[name]["column"] = db.execute(
                        "select typeof(profile_version), quote(profile_version) from services where id = ?",
                        (service_id,)).fetchone()
                    out[name]["listed"] = by_id[service_id].get("profile_version", "<absent>")
            for service_id in created.values():
                status, _ = lab.call("POST", "/services/stop", {"id": service_id, "grace_s": 1})
                self.assertEqual(status, 204, service_id)
        return out

    def test_scalar_versions_match_v097(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        self.assertEqual(rust, hemlock)
        for name in self.CASES:
            self.assertEqual(hemlock[name]["status"], 201, name)
        self.assertEqual(hemlock["string-digits"]["column"], ("integer", 7))
        self.assertEqual(hemlock["string-word"]["listed"], "abc")
        self.assertEqual(hemlock["float"]["column"], ("real", "2.5"))
        self.assertEqual(hemlock["true"]["created"], True)
        self.assertEqual(hemlock["true"]["listed"], ("int", "1"))
        # v0.9.7's json_format_float spellings (shortest %.15g..%.17g).
        for name, text, column in (("float-1e20", "1e+20", "1.0e+20"), ("float-neg-1e20", "-1e+20", "-1.0e+20"),
                                   ("float-1e21", "1e+21", "1.0e+21"), ("float-1.5e300", "1.5e+300", "1.5e+300"),
                                   ("float-1e-7", "1e-07", "1.0e-07"),
                                   ("int-beyond-u64", "1.2345678901234568e+20", "1.23456789012345683972e+20")):
            self.assertEqual((hemlock[name]["created"], hemlock[name]["listed"], hemlock[name]["column"]),
                             (("float", text), ("float", text), ("real", column)), name)


ZOMBIE_GROUP = CRATE / "tests/fake_zombie_group.py"
WATCHDOG_KILL = re.compile(r"\[watchdog\] local service (\S+) \(pgid (\d+)\) still running (\d+)s after SIGTERM; "
                           r"sending SIGKILL to the group")


class StopStuckGroupRelease(unittest.TestCase):
    """A group SIGKILL cannot empty (a zombie member whose parent left the
    group and never reaps it): the stop answers 202 with a report, and the
    watchdog re-sends SIGKILL on ticks until the group finally empties."""

    def keeper_kill(self, lab):
        keeper = json.loads((lab.root / "work/keeper.json").read_text())
        pidfd = os.pidfd_open(keeper["pid"])
        try:
            if proc_stat(keeper["pid"])[4] == keeper["ticks"]:
                signal.pidfd_send_signal(pidfd, signal.SIGKILL)
        finally:
            os.close(pidfd)

    def run_engine(self, engine):
        with fixture() as lab:
            port = available_port()
            path = lab.root / "declarations/stuck.json"
            path.write_text(json.dumps({"name": "stuck", "argv": [str(ZOMBIE_GROUP)], "port": port,
                                        "cwd": str(lab.root / "work"), "health_path": "/"}))
            path.chmod(0o600)
            lab.agent(engine, heartbeat_seconds=1)
            status, created = lab.call("POST", "/services", {
                "profile_name": "stuck", "port": port, "profile": {"binary": "local", "local_service": "stuck"}})
            self.assertEqual(status, 201, created)
            deadline(lambda: (lab.root / "work/keeper.json").exists())
            group = created["pid"]
            started = time.monotonic()
            try:
                status, report = request(lab.agent_port, "POST", "/services/stop",
                                         {"id": created["id"], "grace_s": 1, "report": True}, timeout=40)
                elapsed = time.monotonic() - started
                os.killpg(group, 0)  # the zombie keeps the group present
                out = {"status": status, "report": report, "elapsed": elapsed,
                       "row_after_202": lab.row(created["id"])["state"],
                       "listing_after_202": [(e["state"], e["alive"]) for e in lab.call("GET", "/services")[1]
                                             if e["id"] == created["id"]]}

                def escalations():
                    text = lab.logs[-1].read_text(errors="replace")
                    hits = [m.groups() for m in WATCHDOG_KILL.finditer(text)]
                    return hits if len(hits) >= 2 else None
                hits = deadline(escalations, limit=30)
                out["escalation"] = [(i == created["id"], int(p) == group, int(s) >= 15) for i, p, s in hits]
            finally:
                self.keeper_kill(lab)
            deadline(lambda: not Path(f"/proc/{group}").exists() or not _group_present(group))
            time.sleep(2.5)  # ticks after the group emptied
            out["row_final"] = lab.row(created["id"])["state"]
            out["listing_final"] = [(e["state"], e["alive"]) for e in lab.call("GET", "/services")[1]
                                    if e["id"] == created["id"]]
            out["report_shape"] = {k: v for k, v in report.items() if k not in ("id", "pid", "waited_s")}
            out["report_ids"] = (report.get("id") == created["id"], report.get("pid") == group)
            return out

    def test_202_and_tick_escalation_until_the_group_empties(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        print("stuck stop", {"hemlock": hemlock, "rust": rust}, flush=True)
        self.assertEqual(hemlock["status"], 202)
        self.assertEqual(rust["status"], hemlock["status"])
        self.assertEqual(rust["report_shape"], hemlock["report_shape"])
        self.assertEqual(list(rust["report"]), list(hemlock["report"]))  # key order
        self.assertEqual(rust["report_ids"], (True, True))
        self.assertEqual(hemlock["report_ids"], (True, True))
        for key in ("row_after_202", "listing_after_202", "row_final", "listing_final"):
            self.assertEqual(rust[key], hemlock[key], key)
        # Both re-send SIGKILL on later ticks, 15 s+ after stopped_at.
        self.assertTrue(all(all(hit) for hit in hemlock["escalation"]), hemlock["escalation"])
        self.assertTrue(all(all(hit) for hit in rust["escalation"]), rust["escalation"])
        # Decided (Stop row): Rust waits 2 s after KILL before answering 202, v0.9.7 15 s.
        self.assertLess(rust["elapsed"], 8)
        self.assertGreater(hemlock["elapsed"], 15)


def _group_present(pgid):
    try:
        os.killpg(pgid, 0)
        return True
    except ProcessLookupError:
        return False


class LongGraceRelease(unittest.TestCase):
    def launch(self, lab, engine, drain, *, hemlock_heartbeat=180):
        port = available_port()
        lab.declare(port, "long-grace", drain=drain)
        # Rust launches keep logs inside the private fixture, including on handoff.
        lab.agent("rust", workload_ports=(port,))
        status, record = lab.call("POST", "/services", placement(port, []))
        self.assertEqual(status, 201, record)
        if engine == "hemlock":
            lab.handoff()
            # By default isolate the handler from finish_stops' independent 15 s escalation.
            lab.agent(engine, heartbeat_seconds=hemlock_heartbeat, workload_ports=(port,))
        self.assertEqual(lab.inspect(port)["pgid"], record["pid"])
        return record

    def check_stopped(self, lab, record, *, killed=False, expected_processes=2):
        self.assertEqual(lab.call("GET", "/services"), (200, []))
        row = lab.row(record["id"])
        self.assertEqual(row["state"], "stopped")
        self.assertIsNotNone(row["stopped_at"])
        self.assertTrue((lab.root / "work/draining").exists())
        self.assertEqual((lab.root / "work/drained").exists(), not killed)
        markers = list(lab.markers())
        self.assertEqual(len(markers), expected_processes)
        self.assertFalse(any(lab.marker_alive(rec) for _, rec in markers))

    def test_long_grace_and_short_escalation(self):
        for engine in ("hemlock", "rust"):
            for grace, drain in ((120, 61), (180, 0.15), (0.5, 5)):
                with self.subTest(engine=engine, grace=grace), fixture() as lab:
                    record = self.launch(lab, engine, drain)
                    payload = {"id": record["id"], "grace_s": grace, "report": True}
                    start = time.monotonic()
                    status, report = request(lab.agent_port, "POST", "/services/stop", payload, timeout=drain + 10)
                    elapsed = time.monotonic() - start
                    self.assertEqual(status, 200, report)
                    self.assertEqual((report["id"], report["pid"]), (record["id"], record["pid"]))
                    self.assertTrue(report["found"] and report["gone"])
                    self.assertFalse(report["sigterm_unreceivable"])
                    self.assertEqual(report["killed"], grace < drain)
                    self.assertGreaterEqual(elapsed, min(grace, drain))
                    self.assertGreaterEqual(report["waited_s"], min(grace, drain) - 0.01)
                    self.check_stopped(lab, record, killed=grace < drain)

    def test_invalid_grace_leaves_group_and_intent_untouched(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                record = self.launch(lab, engine, 0.15)
                saved = durable_fields(lab.row(record["id"]))
                worker = lab.inspect(record["port"])
                # v0.9.7's f64() throws on these (500); Rust now matches.
                # true and numeric strings are valid graces in both (see
                # StopIntentRelease). Malformed JSON (NaN) is Rust's admission
                # 400; a non-finite number is admission's 422 (as in PUT
                # /settings) and an unrepresentable grace is Rust's 400.
                invalid = [('"bad"', 500), ('[]', 500), ('{}', 500), ('NaN', 400)]
                if engine == "rust":
                    invalid.extend([('1e309', 422), ('1e300', 400)])
                for value, rust_status in invalid:
                    raw = f'{{"id":"{record["id"]}","grace_s":{value}}}'.encode()
                    response, _ = exchange(lab.agent_port, "POST", "/services/stop", raw)
                    self.assertEqual(response.status, 500 if engine == "hemlock" else rust_status, value)
                    self.assertEqual(durable_fields(lab.row(record["id"])), saved)
                    self.assertEqual(lab.inspect(record["port"]), worker)
                    self.assertFalse((lab.root / "work/draining").exists())
                # A negative number selects the default grace.
                self.assertEqual(lab.call("POST", "/services/stop", {"id": record["id"], "grace_s": -0.5}),
                                 (204, None))
                self.check_stopped(lab, record)

    def test_disconnect_after_term_preserves_stop(self):
        for engine in ("hemlock", "rust"):
            for grace, drain in ((180, 1.5), (1, 10)):
                with self.subTest(engine=engine, grace=grace), fixture() as lab:
                    record = self.launch(lab, engine, drain)
                    body = json.dumps({"id": record["id"], "grace_s": grace, "report": True})
                    conn = http.client.HTTPConnection("127.0.0.1", lab.agent_port, timeout=4)
                    with contextlib.closing(conn):
                        conn.request("POST", "/services/stop", body, {"Content-Type": "application/json"})
                        deadline(lambda: (lab.root / "work/draining").exists(), limit=4)
                        row = lab.row(record["id"])
                        self.assertEqual(row["state"], "stopped")
                        self.assertIsNotNone(row["stopped_at"])
                        self.assertFalse((lab.root / "work/drained").exists())
                    # The slower worker needs KILL even after the client goes away.
                    deadline(lambda: not any(lab.marker_alive(rec) for _, rec in lab.markers()), limit=6)
                    # With the client gone there is no response to wait for, and
                    # the Rust stop worker notices the empty group on its next
                    # 20 ms wait_gone poll, then takes the request gate to
                    # finish; until then the row lists as "stopping". Measured
                    # (kill(-pgid) fallback, the CI mode): the listing empties
                    # 12-36 ms after the last process dies (v0.9.7: ~1 ms). Wait
                    # for that, bounded at 2 s, then check everything as before.
                    deadline(lambda: lab.call("GET", "/services") == (200, []), limit=2)
                    self.check_stopped(lab, record, killed=grace < drain)
                    self.assertEqual(lab.row(record["id"])["stopped_at"], row["stopped_at"])

    def test_repeat_during_drain_across_watchdog_tick(self):
        self.check_during_drain(same_port=False)

    def test_same_port_during_drain_across_watchdog_tick(self):
        self.check_during_drain(same_port=True)

    def check_port_conflict(self, lab, engine, result, elapsed, markers):
        if engine == "rust":
            self.assertLess(elapsed, 2, result)
            self.assertEqual(result, (409, {"error": "port is still held by a stopping service"}))
            self.assertCountEqual(list(lab.markers()), markers)
            return []

        # v0.9.7 tries to spawn. Account for the failed group explicitly so
        # a transient duplicate launch cannot pass as a pre-spawn refusal.
        status, body = result
        self.assertEqual(status, 502, body)
        self.assertIn(f"[Errno {errno.EADDRINUSE}]", body["error"])
        failed = [entry for entry in lab.markers() if entry not in markers]
        self.assertEqual(len(failed), 2, failed)
        [leader] = [m["pid"] for _, m in failed if m["pgid"] == m["pid"]]
        self.assertTrue(body["error"].startswith(f"spawn died immediately (pid {leader} "))
        for _, marker in failed:
            self.assertEqual(marker["pgid"], leader)
            self.assertFalse(lab.marker_alive(marker))
        return failed

    def check_port_reuse(self, lab, contender, stopped, previous):
        port = contender["port"]
        status, created = lab.call("POST", "/services", contender)
        self.assertEqual(status, 201, created)
        self.assertNotEqual(created["id"], stopped["id"])
        self.assertEqual((created["profile"], created["port"]), (contender["profile_name"], port))
        worker = lab.inspect(port)
        leader = created["pid"]
        self.assertEqual((worker["bind"], worker["pgid"]), (["127.0.0.1", port], leader))
        self.assertNotEqual(worker["pid"], leader)
        fresh = [entry for entry in lab.markers() if entry not in previous]
        self.assertCountEqual([(m["pid"], m["pgid"]) for _, m in fresh], [(leader, leader), (worker["pid"], leader)])
        self.assertTrue(all(lab.marker_alive(m) for _, m in fresh))
        status, rows = lab.call("GET", "/services")
        self.assertEqual(status, 200)
        self.assertEqual([(r["id"], r["pid"], r["port"], r["state"], r["alive"]) for r in rows],
                         [(created["id"], leader, port, "running", True)])
        with lab.read_db() as db:
            self.assertCountEqual(db.execute("select id, state, restart_count from services").fetchall(),
                                  [(stopped["id"], "stopped", 0), (created["id"], "running", 0)])
        self.assertEqual(durable_fields(lab.row(stopped["id"])), stopped)
        status, report = request(lab.agent_port, "POST", "/services/stop",
                                 {"id": created["id"], "report": True}, timeout=12)
        self.assertEqual(status, 200, report)
        self.assertEqual((report["pid"], report["gone"], report["killed"]), (leader, True, False))
        self.assertEqual(lab.call("GET", "/services"), (200, []))
        self.assertCountEqual(list(lab.markers()), previous + fresh)
        self.assertFalse(any(lab.marker_alive(m) for _, m in lab.markers()))

    def check_during_drain(self, *, same_port):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                drain = 6 if same_port else 5
                record = self.launch(lab, engine, drain, hemlock_heartbeat=1)
                service_id, pid, port = record["id"], record["pid"], record["port"]
                worker = lab.inspect(port)["pid"]
                self.assertNotEqual(worker, pid)
                markers = list(lab.markers())
                self.assertCountEqual([(m["pid"], m["pgid"]) for _, m in markers], [(pid, pid), (worker, pid)])
                saved = durable_fields(lab.row(service_id))
                self.assertEqual((saved["state"], saved["stopped_at"], saved["restart_count"]), ("running", None, 0))
                self.assertEqual(lab.call("GET", "/settings"), (200, {"auto_restart": True}))

                def identities():
                    with lab.read_db() as db:
                        return db.execute("select service_id, boot_id, pid, start_ticks from rust_local_identity").fetchall()

                identity = [(service_id, Path("/proc/sys/kernel/random/boot_id").read_text().strip(), pid, stat(pid)[3])]
                self.assertEqual(identities(), identity)
                path = "/services/stop"
                payload = {"id": service_id, "grace_s": 120, "report": True}
                first = http.client.HTTPConnection("127.0.0.1", lab.agent_port, timeout=10)
                with contextlib.closing(first):
                    start = time.monotonic()
                    first.request("POST", path, json.dumps(payload), {"Content-Type": "application/json"})
                    draining = lab.root / "work/draining"
                    deadline(draining.exists, limit=3)
                    term = draining.stat().st_mtime_ns
                    stopped = durable_fields(lab.row(service_id))
                    self.assertTrue(stopped["stopped_at"])
                    self.assertEqual(stopped, saved | {"state": "stopped", "stopped_at": stopped["stopped_at"]})
                    baseline = len(lab.server.registrations)
                    # Cross a one-second watchdog interval and a SQLite timestamp boundary.
                    time.sleep(1.25)
                    if same_port:
                        # Use a different profile to isolate the port reservation.
                        contender = placement(port, []) | {"profile_name": "same-port"}
                        deadline(lambda: len(lab.server.registrations) > baseline, limit=2)
                        self.assertCountEqual(list(lab.markers()), markers)
                    repeat = time.monotonic()
                    result = (lab.call("POST", "/services", contender) if same_port else
                              lab.call("POST", path, payload | {"grace_s": 0}))
                    repeat_s = time.monotonic() - repeat
                    failed = []
                    if same_port:
                        failed = self.check_port_conflict(lab, engine, result, repeat_s, markers)
                    else:
                        self.assertLess(repeat_s, 2, result)
                        self.assertEqual(result, (404, {"error": "not found"}))
                    deadline(lambda: len(lab.server.registrations) >= baseline + 2, limit=2.5)
                    status, rows = lab.call("GET", "/services")
                    self.assertEqual(status, 200)
                    self.assertEqual([(r["id"], r["pid"], r["port"], r["state"], r["alive"], r["stopped_at"]) for r in rows],
                                     [(service_id, pid, port, "stopping", False, stopped["stopped_at"])])
                    self.assertEqual(select.select([first.sock], [], [], 0)[0], [], "first stop replied during drain")
                    self.assertFalse((lab.root / "work/drained").exists())
                    self.assertCountEqual(list(lab.markers()), markers + failed)
                    with lab.read_db() as db:
                        self.assertEqual(db.execute("select id from services").fetchall(), [(service_id,)])
                    self.assertEqual(durable_fields(lab.row(service_id)), stopped)
                    self.assertEqual(identities(), identity)
                    for _, marker in markers:
                        state, *current = stat(marker["pid"])
                        self.assertNotIn(state, ("Z", "X", "x"))
                        self.assertEqual(tuple(current), marker_identity(marker))
                    response = first.getresponse()
                    report = json.loads(response.read())
                    elapsed = time.monotonic() - start
                    self.assertEqual(response.status, 200, report)
                    self.assertEqual((report["id"], report["pid"]), (service_id, pid))
                    self.assertTrue(report["found"] and report["gone"])
                    self.assertFalse(report["killed"] or report["sigterm_unreceivable"])
                    self.assertGreaterEqual(elapsed, drain)
                    self.assertGreaterEqual(report["waited_s"], drain - 0.01)
                    action = "same_port" if same_port else "repeat"
                    print(json.dumps({"engine": engine, action + "_s": repeat_s, "first_s": elapsed,
                                      action: result[0] if same_port else result, "first": report}), flush=True)

                self.assertEqual(draining.stat().st_mtime_ns, term)
                self.assertEqual((lab.root / "work/drained").read_text(), "done")
                self.assertEqual(identities(), [] if engine == "rust" else identity)
                baseline = len(lab.server.registrations)
                deadline(lambda: len(lab.server.registrations) >= baseline + 2, limit=5)
                self.check_stopped(lab, record, expected_processes=2 + len(failed))
                self.assertCountEqual(list(lab.markers()), markers + failed)
                self.assertEqual(durable_fields(lab.row(service_id)), stopped)
                with lab.read_db() as db:
                    self.assertEqual(db.execute("select id from services").fetchall(), [(service_id,)])
                with self.assertRaises(ConnectionRefusedError):
                    request(port, "GET", "/inspect", timeout=0.7)
                if same_port:
                    self.check_port_reuse(lab, contender, stopped, markers + failed)


class StartupReadinessRelease(unittest.TestCase):
    @staticmethod
    def control(lab, method, path, payload=None):
        response, data = exchange(lab.agent_port, method, path, payload,
                                  authorization="Bearer " + lab.secret)
        return response.status, json.loads(data) if data else None

    def assert_running(self, lab, created, saved, identities):
        status, rows = self.control(lab, "GET", "/services")
        self.assertEqual(status, 200, rows)
        self.assertEqual(len(rows), 1, rows)
        [row] = rows
        self.assertEqual((row["state"], row["alive"]), ("running", True))
        for key in ("id", "pid", "port", "profile", "model_path", "log_path", "started_at", "profile_version"):
            self.assertEqual(row[key], created[key], key)
        self.assertEqual(durable_fields(lab.row(created["id"])), saved)
        with lab.read_db() as db:
            self.assertEqual(db.execute("select id from services").fetchall(), [(created["id"],)])
        self.assertCountEqual([rec for where, rec in lab.markers() if where == "work"], identities)
        for rec in identities:
            state, pgid, session, ticks = stat(rec["pid"])
            self.assertNotIn(state, ("Z", "X", "x"))
            self.assertEqual((pgid, session, ticks), (created["pid"], created["pid"], rec["ticks"]))

    def test_create_and_supervise_independently_of_workload_health(self):
        health_path = "/startup-check?fixture=1"
        startup_timeout = 3
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture(secret=secrets.token_hex(24)) as lab:
                port = available_port()
                work = lab.root / "work"
                lab.declare(port, "startup-fixture")
                path = lab.root / "declarations/fake.json"
                declaration = json.loads(path.read_text())
                declaration.update(health_path=health_path, startup_timeout_s=startup_timeout)
                declaration["env"]["STARTUP_PROBE"] = health_path
                path.write_text(json.dumps(declaration))
                lab.agent(engine, workload_ports=(port,))

                status, body = self.control(lab, "GET", "/local-services")
                self.assertEqual(status, 200, body)
                [public] = body["services"]
                self.assertEqual((public["name"], public["port"], public["health_path"],
                                  public["startup_timeout_s"]), ("fake", port, health_path, startup_timeout))

                payload = placement(port, [])
                del payload["profile"]["pin"]
                started = time.monotonic()
                status, created = self.control(lab, "POST", "/services", payload)
                self.assertEqual(status, 201, created)
                self.assertGreaterEqual(time.monotonic() - started, 2.0)
                with self.assertRaises(ConnectionRefusedError):
                    request(port, "GET", health_path)
                saved = durable_fields(lab.row(created["id"]))
                deadline(lambda: len(list(work.glob("process-*.json"))) >= 2)
                identities = [rec for where, rec in lab.markers() if where == "work"]
                self.assertEqual(len(identities), 2)
                self.assertIn(created["pid"], {rec["pid"] for rec in identities})
                self.assert_running(lab, created, saved, identities)

                (work / "startup-bind").touch()
                worker = lab.inspect(port)
                self.assertEqual({created["pid"], worker["pid"]}, {rec["pid"] for rec in identities})
                self.assertEqual(request(port, "GET", health_path), (204, None))
                # Keep returning 204 for longer than the advertised timeout after bind.
                time.sleep(startup_timeout + 0.25)
                self.assertEqual(request(port, "GET", health_path), (204, None))
                self.assert_running(lab, created, saved, identities)

                (work / "startup-ready").touch()
                self.assertEqual(request(port, "GET", health_path), (200, None))
                self.assertEqual(lab.inspect(port), worker)
                self.assert_running(lab, created, saved, identities)
                self.assertEqual((work / "startup-probes").read_text().splitlines(), ["204 0", "204 0", "200 0"])

                status, report = self.control(lab, "POST", "/services/stop", {
                    "id": created["id"], "grace_s": 2, "report": True,
                })
                self.assertEqual(status, 200, report)
                self.assertEqual((report["gone"], report["killed"]), (True, False))
                self.assertTrue((work / "drained").exists())
                self.assertEqual(lab.row(created["id"])["state"], "stopped")
                deadline(lambda: all(not lab.marker_alive(rec) for rec in identities))
                self.assertEqual(self.control(lab, "GET", "/services"), (200, []))


class ReleaseParity(unittest.TestCase):
    def check_listing(self, lab, record, expected_fp=None):
        status, rows = lab.call("GET", "/services")
        self.assertEqual(status, 200)
        self.assertEqual(len(rows), 1, rows)
        running = rows[0]
        for key in ("id", "profile", "model_path", "pid", "port", "log_path", "started_at", "profile_version"):
            self.assertEqual(running[key], record[key], key)
        self.assertEqual((running["alive"], running["state"], running["binary"]), (True, "running", "local"))
        if expected_fp is not None:
            self.assertEqual(running["profile_fp"], expected_fp)
        return running["profile_fp"]

    def test_hemlock_rust_hemlock_handoff_then_rust_group_stop(self):
        with fixture() as lab:
            sentinel_port = available_port()
            sentinel = lab.start_sentinel(sentinel_port)
            port = available_port()
            lab.declare(port, "hemlock-original")
            lab.agent("hemlock")
            status, record = lab.call("POST", "/services", placement(port, [2, 4]))
            self.assertEqual(status, 201, record)
            saved = lab.row(record["id"])
            initial = lab.inspect(port)
            leader = stat(record["pid"])
            self.assertEqual(leader[1:3], (record["pid"], record["pid"]))
            self.assertNotEqual(initial["pid"], record["pid"], "HTTP worker must be a descendant")
            self.assertEqual(initial["pgid"], record["pid"])
            self.assertEqual(initial["bind"], ["127.0.0.1", port])
            self.assertEqual(initial["argv"], [LITERAL, f"port={port}"])
            self.assertEqual(initial["cwd"], str(lab.root / "work"))
            self.assertEqual(initial["PORT"], str(port))
            self.assertEqual(initial["CUDA_VISIBLE_DEVICES"], "2,4")
            self.assertEqual(initial["DEVICE"], "hemlock-original")
            self.assertEqual(initial["PASSED"], "allowlisted")
            self.assertFalse(initial["canary_leaked"])
            fp = self.check_listing(lab, record)

            for owner in ("rust", "hemlock", "rust"):
                previous = lab.owner
                lab.handoff()
                self.assertIsNotNone(previous.returncode)
                before_register = len(lab.server.registrations)
                lab.agent(owner)
                self.check_listing(lab, record, fp)
                self.assertEqual(lab.inspect(port), initial)
                self.assertEqual(stat(record["pid"])[1:], leader[1:])
                self.assertEqual(durable_fields(lab.row(record["id"])), durable_fields(saved))
                self.assertEqual(len(list((lab.root / "work").glob("process-*.json"))), 2)
                if owner == "hemlock":
                    deadline(lambda: len(lab.server.registrations) >= before_register + 2)

            status, report = lab.call("POST", "/services/stop", {"id": record["id"], "grace_s": 1.5, "report": True})
            self.assertEqual(status, 200, report)
            self.assertTrue(report["gone"])
            self.assertFalse(report["killed"])
            self.assertEqual((lab.root / "work/drained").read_text(), "done")
            self.assertFalse((lab.root / "work/shell-was-used").exists())
            self.assertEqual(lab.call("GET", "/services"), (200, []))
            self.assertEqual(lab.row(record["id"])["state"], "stopped")
            self.assertEqual(lab.inspect(sentinel_port), sentinel)
            with self.assertRaises(OSError):
                request(port, "GET", "/inspect", timeout=0.7)

    def test_rust_launch_can_be_readopted_and_stopped_by_hemlock(self):
        with fixture() as lab:
            port = available_port()
            lab.declare(port, "before-edit")
            lab.agent("rust")
            lab.declare(port, "from-reloaded-declaration")
            status, record = lab.call("POST", "/services", placement(port, []))
            self.assertEqual(status, 201, record)
            initial = lab.inspect(port)
            self.assertEqual(initial["DEVICE"], "from-reloaded-declaration")
            self.assertEqual(initial["CUDA_VISIBLE_DEVICES"], "")
            saved = lab.row(record["id"])
            leader = stat(record["pid"])
            fp = self.check_listing(lab, record)
            lab.handoff()
            lab.agent("hemlock")
            self.check_listing(lab, record, fp)
            self.assertEqual(durable_fields(lab.row(record["id"])), durable_fields(saved))
            self.assertEqual(lab.inspect(port), initial)
            self.assertEqual(stat(record["pid"])[1:], leader[1:])
            status, report = lab.call("POST", "/services/stop", {"id": record["id"], "grace_s": 2, "report": True})
            self.assertEqual(status, 200, report)
            self.assertTrue(report["gone"])
            self.assertFalse(report["killed"])
            self.assertEqual(lab.row(record["id"])["state"], "stopped")
            self.assertEqual((lab.root / "work/drained").read_text(), "done")

    def test_hemlock_exec_wrapper_launch_is_adopted_and_stopped_by_rust(self):
        # Decided (DEVIATIONS, exec-wrapper adoption): a declaration whose
        # argv[0] is a `#!` launcher that `exec`s python (production's
        # bin/wan-host) runs as python under the launch PID. Rust adopts the
        # v0.9.7 row on handoff once start time, UIDs, PORT, cwd and the
        # group-owned listener all match, instead of reporting identity_error.
        with fixture() as lab:
            port = available_port()
            wrapper = lab.root / "wan-host"
            wrapper.write_text("#!/bin/sh\nexec /usr/bin/python3 -I "
                               f"{shlex.quote(str(CRATE / 'tests/fake_service.py'))} \"$@\"\n")
            wrapper.chmod(0o700)
            declaration = {
                "name": "fake", "argv": [str(wrapper), LITERAL, "port={port}"],
                "cwd": str(lab.root / "work"), "env": {"DEVICE": "exec-wrapper", "DRAIN": "0.15"},
                "port": port, "health_path": "/ready-test",
            }
            path = lab.root / "declarations/fake.json"
            path.write_text(json.dumps(declaration))
            path.chmod(0o600)
            lab.agent("hemlock")
            status, record = lab.call("POST", "/services", placement(port, []))
            self.assertEqual(status, 201, record)
            initial = lab.inspect(port)
            self.assertEqual(initial["pgid"], record["pid"])
            self.assertEqual(initial["argv"], [LITERAL, f"port={port}"])
            # The precondition this test is about: the leader exec'd away
            # from the script, so its cmdline no longer names the launch.
            cmdline = Path(f"/proc/{record['pid']}/cmdline").read_bytes().split(b"\0")
            self.assertEqual(cmdline[:2], [b"/usr/bin/python3", b"-I"])
            self.assertNotIn(str(wrapper).encode(), cmdline)
            leader = stat(record["pid"])
            hemlock_list = from_client(*exchange(lab.agent_port, "GET", "/services"))
            self.assertEqual(hemlock_list.status, 200)

            lab.handoff()
            lab.agent("rust")
            rust_list = from_client(*exchange(lab.agent_port, "GET", "/services"))
            # Same service in the same run: PIDs/ports/timestamps stay exact.
            # VRAM observation time (as durable_fields) and uptime follow the clock.
            assert_semantically_equal(hemlock_list, rust_list, volatile={},
                                      ignore_fields=("vram_measured_at", "uptime_s"))
            rows = json.loads(rust_list.body)
            self.assertEqual(len(rows), 1, rows)
            self.assertEqual((rows[0]["id"], rows[0]["pid"], rows[0]["alive"]), (record["id"], record["pid"], True))
            self.assertNotIn("identity_error", rows[0])
            self.assertEqual(stat(record["pid"])[1:], leader[1:])
            self.assertEqual(lab.inspect(port), initial)
            log = lab.logs[-1].read_text(errors="replace")
            self.assertEqual(log.count("adopted legacy exec-wrapper row"), 1, log)

            status, report = lab.call("POST", "/services/stop", {"id": record["id"], "grace_s": 2, "report": True})
            self.assertTrue(200 <= status < 300, (status, report))
            self.assertTrue(report["gone"])
            self.assertFalse(report["killed"])
            self.assertEqual((lab.root / "work/drained").read_text(), "done")
            self.assertFalse(_group_present(record["pid"]))
            self.assertEqual(lab.call("GET", "/services"), (200, []))
            self.assertEqual(lab.row(record["id"])["state"], "stopped")


LEGACY_BINARY_WIRE =r'{"binary":"local","b\u0069nary":"unsupported-fixture","local_service":"fake"}'
LEGACY_BINARY_STORED = '{"binary":"local","binary":"unsupported-fixture","local_service":"fake"}'
LEGACY_LOCAL_WIRE = r'{"binary":"local","local_service\u0000tail":"fake","local_service":"undeclared"}'
LEGACY_LOCAL_STORED = '{"binary":"local","local_service":"fake","local_service":"undeclared"}'
LOCAL_FP = "08761aa9ec0effa8"


def legacy_pins(first_port, second_port, first_gpus=(), second_gpus=()):
    first = json.dumps({"node_id": NODE, "port": first_port, "gpus": first_gpus}, separators=(",", ":"))
    second = json.dumps({"node_id": "other-fixture", "port": second_port, "gpus": second_gpus},
                        separators=(",", ":"))
    local = '{"binary":"local","local_service":"fake"'
    prefix = local + ',"pin":' + first
    return (prefix + r',"p\u0069n":' + second + '}',
            prefix + ',"pin":' + second + '}')


def pin_field_profiles(case, first_port, second_port):
    # Keep member order explicit. Python dicts cannot represent these profiles.
    prefix = '{"binary":"local","local_service":"fake",'
    first = f'{{"node_id":"{NODE}","port":{first_port},"gpus":[4,2]}}'
    other_node = '{"node_id":"other-fixture"'
    if case == "nul_pin":
        second = other_node + f',"port":{second_port},"gpus":[7]}}'
        wire = prefix + r'"pin\u0000tail":' + first + ',"pin":' + second + '}'
        return wire, wire.replace(r'\u0000tail', '')

    prefix += '"pin":'
    if case == "duplicate_pin_node_id":
        last = other_node + f',"port":{first_port},"gpus":[4,2]}}'
        wire = prefix + f'{{"node_id":"{NODE}",' + last[1:] + '}'
        return wire, wire

    last = f',"port":{second_port},"gpus":[7]'
    if case == "duplicate_pin_port_gpus":
        wire = prefix + first[:-1] + last + '}}'
        return wire, wire

    assert case == "nul_pin_port_gpus", case
    escaped = first.replace('"port"', r'"port\u0000tail"').replace('"gpus"', r'"gpus\u0000tail"')
    wire = prefix + escaped[:-1] + last + '}}'
    return wire, wire.replace(r'\u0000tail', '')


class LegacyOperationalKeyRelease(unittest.TestCase):
    # Before legacy operational decoding, Rust hid these live rows and
    # refused stop with HTTP 400. Require parity through handback and stop.
    def test_duplicate_decoded_binary_handoff_and_stop(self):
        self.check_live_handoff(
            "duplicate_binary", LEGACY_BINARY_WIRE, LEGACY_BINARY_STORED, verify_stop=True,
        )

    def test_nul_local_service_handoff_and_stop(self):
        self.check_live_handoff(
            "nul_local_service", LEGACY_LOCAL_WIRE, LEGACY_LOCAL_STORED,
            verify_stop=True, legacy_text=LEGACY_LOCAL_WIRE,
        )

    def test_duplicate_decoded_pin_preserves_live_placement(self):
        # A same-node pin with placement different from the live row is inert
        # while the process is healthy. The competing pin names another node.
        wire, stored = legacy_pins(19097, 19098)
        self.check_live_handoff("duplicate_pin", wire, stored)

    def check_live_handoff(self, name, wire, stored_text, *, verify_stop=False, legacy_text=None):
        with fixture() as lab:
            port = available_port()
            while name == "duplicate_pin" and port in (19097, 19098):
                port = available_port()
            lab.declare(port, name)
            lab.agent("hemlock")
            envelope = json.dumps({"profile_name": name, "port": port, "gpus": []})
            raw = (envelope[:-1] + ',"profile":' + wire + '}').encode("utf-8")
            status, record = lab.call("POST", "/services", raw)
            self.assertEqual(status, 201, record)
            service_id, pid = record["id"], record["pid"]
            self.assertEqual((record["profile"], record["model_path"], record["port"]),
                             (name, "local:fake", port))
            worker = lab.inspect(port)
            self.assertEqual((worker["bind"], worker["DEVICE"], worker["CUDA_VISIBLE_DEVICES"]),
                             (["127.0.0.1", port], name, ""))
            leader_identity = stat(pid)[1:]
            worker_identity = stat(worker["pid"])[1:]
            self.assertEqual(leader_identity[:2], (pid, pid))
            self.assertNotEqual(worker["pid"], pid)
            self.assertEqual(worker_identity[:2], leader_identity[:2])
            durable = durable_fields(lab.row(service_id))
            self.assertEqual((durable["state"], durable["restart_count"]), ("running", 0))
            boot_id = Path("/proc/sys/kernel/random/boot_id").read_text().strip()

            def stored_profiles(db):
                return db.execute("select id, cast(profile_json as blob) from services").fetchall()

            def identities(db):
                return db.execute("select service_id, boot_id, pid, start_ticks from rust_local_identity").fetchall()

            def work_markers():
                return [rec for directory, rec in lab.markers() if directory == "work"]

            def check_state(phase, *, adopted=False):
                self.assertEqual(lab.call("GET", "/settings"), (200, {"auto_restart": True}))
                with lab.read_db() as db:
                    profiles = stored_profiles(db)
                    identity = identities(db) if adopted else []
                status, rows = lab.call("GET", "/services")
                current_worker = lab.inspect(port)
                current_leader = stat(pid)[1:]
                current_worker_identity = stat(current_worker["pid"])[1:]
                print(json.dumps({
                    "case": name, "phase": phase, "list_status": status,
                    "listing": rows, "stored_profile_hex": [(key, data.hex()) for key, data in profiles],
                    "rust_identity": identity, "leader": [pid, *current_leader],
                    "worker": [current_worker["pid"], *current_worker_identity],
                }), flush=True)
                self.assertEqual(status, 200, rows)
                self.assertEqual(profiles, [(service_id, stored_text.encode("utf-8"))])
                self.assertEqual(durable_fields(lab.row(service_id)), durable)
                self.assertEqual((current_leader, current_worker, current_worker_identity),
                                 (leader_identity, worker, worker_identity))
                self.assertCountEqual([rec["pid"] for rec in work_markers()], [pid, worker["pid"]])
                if adopted:
                    self.assertEqual(identity, [(service_id, boot_id, pid, leader_identity[2])])
                self.assertEqual(len(rows), 1, rows)
                row = rows[0]
                self.assertEqual((row["id"], row["pid"], row["port"], row["model_path"]),
                                 (service_id, pid, port, "local:fake"))
                self.assertEqual((row["state"], row["alive"], row["binary"], row["profile_fp"]),
                                 ("running", True, "local", LOCAL_FP))

            check_state("hemlock_create")
            lab.handoff()
            if legacy_text is not None:
                # Simulate an older writer retaining the escape in a private row.
                # Install the bytes once with no agent owner, then require exact preservation.
                path = lab.root / "state/witchgrid-agent.db"
                with contextlib.closing(sqlite3.connect(path, timeout=2)) as db, db:
                    self.assertEqual(db.execute("update services set profile_json = ? where id = ?",
                                                (legacy_text, service_id)).rowcount, 1)
                durable["profile_json"] = stored_text = legacy_text

            registrations = len(lab.server.registrations)
            lab.agent("hemlock")
            deadline(lambda: len(lab.server.registrations) >= registrations + 2)
            check_state("hemlock_reopen")
            lab.handoff()
            lab.agent("rust")
            time.sleep(2.1)  # Allow periodic reconciliation as well as startup reconciliation.
            check_state("rust_takeover", adopted=True)
            if not verify_stop:
                return

            # The identical request remains inadmissible as a Rust write.
            self.assertEqual(request(lab.agent_port, "POST", "/services", raw, raw_response=True)[0], 422)
            sentinel_port = available_port()
            sentinel = lab.start_sentinel(sentinel_port)
            lab.handoff()
            registrations = len(lab.server.registrations)
            lab.agent("hemlock")
            deadline(lambda: len(lab.server.registrations) >= registrations + 2)
            check_state("hemlock_handback", adopted=True)
            lab.handoff()
            lab.agent("rust")
            check_state("rust_readoption", adopted=True)

            markers = work_markers()
            status, report = lab.call("POST", "/services/stop", {"id": service_id, "grace_s": 2, "report": True})
            print(json.dumps({"case": name, "stop_status": status, "stop_response": report}), flush=True)
            self.assertEqual(status, 200, report)
            self.assertEqual((report["id"], report["pid"]), (service_id, pid))
            self.assertTrue(report["found"] and report["gone"], report)
            self.assertFalse(report["killed"], report)
            deadline(lambda: all(not lab.marker_alive(rec) for rec in markers))
            self.assertEqual((lab.root / "work/drained").read_text(), "done")
            time.sleep(2.1)  # Check durable stop with auto-restart still on.
            self.assertEqual(lab.call("GET", "/services"), (200, []))
            self.assertEqual(lab.call("GET", "/settings"), (200, {"auto_restart": True}))
            with self.assertRaises(ConnectionRefusedError):
                request(port, "GET", "/inspect", timeout=0.7)
            self.assertEqual(lab.inspect(sentinel_port), sentinel)
            self.assertCountEqual(work_markers(), markers)
            stopped = durable_fields(lab.row(service_id))
            self.assertTrue(stopped["stopped_at"])
            self.assertEqual(stopped, durable | {"state": "stopped", "stopped_at": stopped["stopped_at"]})
            with lab.read_db() as db:
                self.assertEqual(stored_profiles(db), [(service_id, stored_text.encode("utf-8"))])
                self.assertEqual(identities(db), [])


class LegacyRecoveryRelease(unittest.TestCase):
    PIN_FIELD_CASES = ("duplicate_pin_node_id", "duplicate_pin_port_gpus", "nul_pin", "nul_pin_port_gpus")

    def test_duplicate_binary_boot_and_watchdog_recovery(self):
        self.compare_recovery("duplicate_binary")

    def test_nul_local_service_boot_and_watchdog_recovery(self):
        self.compare_recovery("nul_local_service")

    def test_duplicate_pin_boot_and_watchdog_placement(self):
        self.compare_recovery("duplicate_pin")

    def test_duplicate_binary_boot_and_watchdog_with_auto_restart_disabled(self):
        self.compare_recovery("duplicate_binary", auto_restart=False)

    def test_nul_local_service_boot_and_watchdog_with_auto_restart_disabled(self):
        self.compare_recovery("nul_local_service", auto_restart=False)

    def test_duplicate_pin_boot_and_watchdog_with_auto_restart_disabled(self):
        self.compare_recovery("duplicate_pin", auto_restart=False)

    def test_pin_fields_healthy_rollback_boot_and_watchdog_recovery(self):
        for case in self.PIN_FIELD_CASES:
            self.compare_recovery(case)

    def test_pin_fields_boot_and_watchdog_with_auto_restart_disabled(self):
        for case in self.PIN_FIELD_CASES:
            self.compare_recovery(case, auto_restart=False)

    def compare_recovery(self, case, *, auto_restart=True):
        for phase in ("boot", "watchdog"):
            for engine in ("hemlock", "rust"):
                with self.subTest(case=case, phase=phase, engine=engine, auto_restart=auto_restart), fixture() as lab:
                    self.check_recovery(lab, case, phase, engine, auto_restart)

    def check_recovery(self, lab, case, phase, engine, auto_restart):
        pin_fields = case in self.PIN_FIELD_CASES
        pin_collision = pin_fields or case == "duplicate_pin"
        ports = [available_port()]
        source_text = None
        if pin_collision:
            while len(ports) < 3:
                candidate = available_port()
                if candidate not in ports:
                    ports.append(candidate)
        if pin_fields:
            wire, hemlock_text = pin_field_profiles(case, *ports[1:])
            source_text = wire
        elif pin_collision:
            wire, hemlock_text = legacy_pins(*ports[1:], [4, 2], [7])
        elif case == "duplicate_binary":
            wire, hemlock_text = LEGACY_BINARY_WIRE, LEGACY_BINARY_STORED
        else:
            wire, hemlock_text = LEGACY_LOCAL_WIRE, LEGACY_LOCAL_STORED

        def rows():
            with lab.read_db() as db:
                return {row[0]: row[1:] for row in db.execute(
                    "select id, pid, state, restart_count, port, gpus_json, cast(profile_json as blob) from services"
                )}

        def identities():
            with lab.read_db() as db:
                if pin_fields and not db.execute(
                    "select 1 from sqlite_master where type = 'table' and name = 'rust_local_identity'"
                ).fetchone():
                    return []
                return db.execute("select service_id, boot_id, pid, start_ticks from rust_local_identity").fetchall()

        def listing():
            status, listed = lab.call("GET", "/services")
            self.assertEqual(status, 200, listed)
            return listed

        def workload(port, gpus, leader):
            worker = lab.inspect(port)
            self.assertEqual((worker["bind"], worker["PORT"], worker["argv"], worker["DEVICE"],
                              worker["CUDA_VISIBLE_DEVICES"]),
                             (["127.0.0.1", port], str(port), [LITERAL, f"port={port}"], case,
                              ",".join(map(str, gpus))))
            worker_pid = worker["pid"]
            self.assertNotEqual(leader, worker_pid)
            group = [(pid, *stat(pid)[1:]) for pid in (leader, worker_pid)]
            for _, pgid, session, _ in group:
                self.assertEqual((pgid, session), (leader, leader))
            return group

        def check_listing(row, service_id, pid, port, gpus, alive):
            keys = ("id", "pid", "port", "gpus", "profile", "model_path", "state", "alive", "binary", "profile_fp")
            self.assertEqual(tuple(row[key] for key in keys),
                             (service_id, pid, port, gpus, case, "local:fake", "running", alive, "local", LOCAL_FP))

        def work_markers():
            return [(rec["pid"], *marker_identity(rec)) for directory, rec in lab.markers() if directory == "work"]

        def check_unused_ports(live_port):
            for unused in (candidate for candidate in ports if candidate != live_port):
                with self.assertRaises(ConnectionRefusedError):
                    request(unused, "GET", "/inspect", timeout=0.7)

        port, gpus = ports[0], [1]
        lab.declare(port, case)
        lab.agent("hemlock", heartbeat_seconds=120, workload_ports=ports)
        envelope = json.dumps({"profile_name": case, "port": port, "gpus": gpus})
        status, created = lab.call("POST", "/services", (envelope[:-1] + ',"profile":' + wire + '}').encode())
        self.assertEqual(status, 201, created)
        service_id, pid = created["id"], created["pid"]
        before = workload(port, gpus, pid)
        self.assertEqual(rows(), {service_id: (pid, "running", 0, port, "[1]", hemlock_text.encode())})
        if pin_fields:
            listed = listing()
            self.assertEqual(len(listed), 1, listed)
            check_listing(listed[0], service_id, pid, port, gpus, True)
            self.assertEqual(identities(), [])
            self.assertCountEqual(work_markers(), before)
            check_unused_ports(port)
        if not auto_restart:
            self.assertEqual(lab.call("PUT", "/settings", {"auto_restart": False}), (200, {"auto_restart": False}))
        lab.handoff()

        if case == "nul_local_service":
            # Exercise the same pre-policy escaped bytes as the live handoff.
            source_text = wire
        if source_text is None:
            source_text = hemlock_text
        if source_text != hemlock_text:
            # Only seed escaped legacy bytes after the original owner is reaped.
            path = lab.root / "state/witchgrid-agent.db"
            with contextlib.closing(sqlite3.connect(path, timeout=2)) as db, db:
                self.assertEqual(db.execute("update services set profile_json = ? where id = ?",
                                            (source_text, service_id)).rowcount, 1)
        original = (pid, "running", 0, port, "[1]", source_text.encode())
        self.assertEqual(rows(), {service_id: original})

        boot_id = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
        old_identity = [(service_id, boot_id, pid, before[0][3])]
        if pin_fields:
            durable = durable_fields(lab.row(service_id))
        if pin_fields and phase == "boot" and engine == "rust":
            for owner_engine, expected_identity in (("hemlock", []), ("rust", old_identity),
                                                    ("hemlock", old_identity)):
                lab.agent(owner_engine, heartbeat_seconds=120, workload_ports=ports)
                self.assertEqual(lab.call("GET", "/settings"), (200, {"auto_restart": auto_restart}))
                listed = listing()
                self.assertEqual(len(listed), 1, listed)
                check_listing(listed[0], service_id, pid, port, gpus, True)
                self.assertEqual(workload(port, gpus, pid), before)
                self.assertEqual(rows(), {service_id: original})
                self.assertEqual(durable_fields(lab.row(service_id)), durable)
                self.assertEqual(identities(), expected_identity)
                self.assertCountEqual(work_markers(), before)
                check_unused_ports(port)
                lab.handoff()
        elif phase == "watchdog":
            lab.agent(engine, workload_ports=ports)
            owner = lab.owner
            listed = listing()
            self.assertEqual(len(listed), 1, listed)
            check_listing(listed[0], service_id, pid, port, gpus, True)
            self.assertEqual(workload(port, gpus, pid), before)
            self.assertEqual(rows(), {service_id: original})
            if engine == "rust":
                self.assertEqual(identities(), old_identity)
            elif pin_fields:
                self.assertEqual(identities(), [])
            if pin_fields:
                self.assertEqual(durable_fields(lab.row(service_id)), durable)
                self.assertCountEqual(work_markers(), before)
                check_unused_ports(port)

        if pin_fields:
            pre_crash_identities = identities()
            self.assertEqual(pre_crash_identities, old_identity if engine == "rust" else [])

        # Crash the whole fake workload. Anchor both PIDs and verify their identities
        # before sending a signal, including after the owner has been stopped for boot.
        with contextlib.ExitStack() as fds:
            targets = []
            for member, pgid, session, ticks in before:
                fd = os.pidfd_open(member)
                fds.callback(os.close, fd)
                self.assertEqual(stat(member)[1:], (pgid, session, ticks))
                targets.append(fd)
            for fd in targets:
                with contextlib.suppress(ProcessLookupError):
                    signal.pidfd_send_signal(fd, signal.SIGKILL)

        def exited(member):
            try:
                state, *identity = stat(member[0])
                return state in ("Z", "X", "x") or identity != list(member[1:])
            except (FileNotFoundError, ProcessLookupError):
                return True

        deadline(lambda: all(exited(member) for member in before))
        if pin_fields:
            def group_gone():
                try:
                    os.killpg(pid, 0)
                except ProcessLookupError:
                    return True
                return False

            deadline(group_gone)
            if phase == "boot":
                self.assertCountEqual(work_markers(), before)
                check_unused_ports(None)
        if phase == "boot":
            self.assertEqual(rows(), {service_id: original})
            # Keep the release heartbeat beyond this test's boot observation.
            lab.agent(engine, heartbeat_seconds=120, workload_ports=ports)
            if auto_restart and engine == "hemlock":
                self.assertIn("[agent] auto-restarted 1 service(s)", lab.logs[-1].read_text())
        else:
            if auto_restart:
                deadline(lambda: any(key != service_id and row[2] == 1 for key, row in rows().items())
                         and service_id not in rows())
            elif engine == "hemlock":
                registrations = len(lab.server.registrations)
                deadline(lambda: len(lab.server.registrations) >= registrations + 2)
            else:
                time.sleep(2.2)  # Rust has no heartbeat. Allow two one-second reconcile ticks.
            self.assertIs(lab.owner, owner)
            self.assertIsNone(owner.poll())

        self.assertEqual(lab.call("GET", "/settings"), (200, {"auto_restart": auto_restart}))
        stored, listed = rows(), listing()
        print(json.dumps({
            "case": case, "engine": engine, "phase": phase, "auto_restart": auto_restart,
            "before": before, "original": original, "rows": stored, "listing": listed,
        }, default=bytes.hex), flush=True)
        after = []
        live_port = None
        if auto_restart:
            self.assertEqual(len(listed), 1, listed)
            replacement = listed[0]
            new_id, new_pid = replacement["id"], replacement["pid"]
            self.assertNotEqual(new_id, service_id)
            live_port, live_gpus = (ports[1], [4, 2]) if pin_collision else (port, gpus)
            expected = {new_id: (new_pid, "running", 1, live_port,
                                 json.dumps(live_gpus, separators=(",", ":")), hemlock_text.encode())}
            self.assertEqual(stored, expected)
            check_listing(replacement, new_id, new_pid, live_port, live_gpus, True)
            after = workload(live_port, live_gpus, new_pid)
            self.assertTrue(set(before).isdisjoint(after))
            if engine == "rust":
                self.assertEqual(identities(), [(new_id, boot_id, new_pid, after[0][3])])
            elif pin_fields:
                self.assertEqual(identities(), [])
        else:
            self.assertEqual(stored, {service_id: (pid, "dead", *original[2:])})
            self.assertEqual(listed, [])
            if pin_fields:
                # Supervisor.reconcile uses Store.mark when auto-restart is off.
                self.assertEqual(identities(), pre_crash_identities)
                self.assertEqual(durable_fields(lab.row(service_id)), durable | {"state": "dead"})
            elif engine == "rust":
                self.assertEqual(identities(), old_identity if phase == "watchdog" else [])

        markers = work_markers()
        print(json.dumps({"case": case, "engine": engine, "phase": phase, "after": after,
                          "launch_count": len(markers) // 2, "markers": markers}), flush=True)
        self.assertCountEqual(markers, before + after)
        check_unused_ports(live_port)


class InboundAuthRelease(unittest.TestCase):
    def setUp(self):
        self.set_secret(secrets.token_hex(24))
        self.wrong = secrets.token_hex(24)

    def set_secret(self, secret):
        self.secret = secret
        self.bearer = "Bearer " + secret
        self.digest = hashlib.sha256(secret.encode()).hexdigest()

    def assert_private(self, data):
        for credential in (self.secret, self.wrong, self.digest):
            self.assertFalse(credential.encode() in data, "credential exposed by agent")

    @contextlib.contextmanager
    def agent(self, engine):
        with fixture(secret=self.secret) as lab:
            lab.agent(engine, heartbeat_seconds=120)
            yield lab
            lab.handoff()
            for log in lab.logs:
                self.assert_private(log.read_bytes())
            with lab.read_db() as db:
                self.assert_private("\n".join(db.iterdump()).encode())

    def call(self, lab, method, path, payload=None, *, auth=None, status=200):
        response, body = exchange(lab.agent_port, method, path, payload, authorization=auth)
        self.assert_private(bytes(response.headers))
        self.assert_private(body)
        self.assertEqual(response.status, status)
        challenge = response.headers.get_all("WWW-Authenticate")
        if status == 401:
            self.assertEqual(challenge, ['Bearer realm="witchgrid"'])
            self.assertEqual(response.getheader("Content-Type"), "application/json")
            self.assertEqual(body, b'{"error":"unauthorized"}')
        else:
            self.assertIsNone(challenge)
        return body

    def test_unset_and_empty_leave_reads_and_writes_open(self):
        for engine in ("hemlock", "rust"):
            for secret in (None, ""):
                with self.subTest(engine=engine, unset=secret is None), fixture(secret=secret) as lab:
                    lab.agent(engine)
                    self.assertEqual(lab.call("GET", "/healthz"), (200, {"status": "ok"}))
                    self.assertEqual(lab.call("GET", "/services"), (200, []))
                    self.assertEqual(lab.call("PUT", "/settings", {"auto_restart": False}),
                                     (200, {"auto_restart": False}))
                    self.assertEqual(json.loads(self.call(lab, "GET", "/settings", auth="Basic bad")),
                                     {"auto_restart": False})

    def test_public_health_and_protected_dispatch(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), self.agent(engine) as lab:
                for auth in (None, "Bearer " + self.wrong):
                    self.assertEqual(self.call(lab, "GET", "/healthz", auth=auth), b'{"status":"ok"}')
                for path in ("/settings", "/local-services", "/services",
                             "/models", "/capabilities", "/scan-dirs"):
                    self.call(lab, "GET", path, status=401)
                    self.call(lab, "GET", path, auth=self.bearer)
                for header in (self.secret, "bearer " + self.secret, "Bearer  " + self.secret,
                               "Bearer " + self.wrong, "Bearer " + self.digest, self.bearer + "x"):
                    self.call(lab, "GET", "/settings", auth=header, status=401)
                self.call(lab, "GET", "/profiles", status=404)
                self.call(lab, "DELETE", "/settings", status=404)
                for token in (self.secret, self.digest):
                    self.assertEqual(self.call(lab, "GET", "/services?token=" + token, status=404),
                                     b'{"error":"not found"}')

    def test_body_fallback_and_write_admission(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), self.agent(engine) as lab:
                fallback = {"_auth_token": self.secret}
                for bad in (b'{', json.dumps(fallback).encode() + b'x', [fallback], {"child": fallback},
                            {"_auth_token": None}, {"_auth_token": self.wrong}, {"_auth_token": [self.secret]}):
                    self.call(lab, "PUT", "/settings", bad, status=401)
                self.call(lab, "PUT", "/settings", b"{", auth=self.bearer, status=400)
                # Authentication does not depend on the method or on a valid header.
                self.assertEqual(self.call(lab, "GET", "/services", fallback, auth="Basic bad"), b'[]')
                self.call(lab, "GET", "/services", {"_auth_token\0suffix": self.secret})
                pair = '{"_auth_token":"%s","_auth_token":"%s"}'
                self.call(lab, "GET", "/services", (pair % (self.secret, self.wrong)).encode())
                self.call(lab, "GET", "/services", (pair % (self.wrong, self.secret)).encode(), status=401)
                body = fallback | {"auto_restart": False}
                self.assertEqual(json.loads(self.call(lab, "PUT", "/settings", body,
                                                      auth="Bearer " + self.wrong)),
                                 {"auto_restart": False})
                # The approved Rust write policy still sees both decoded keys after auth.
                raw = (json.dumps(fallback)[:-1] +
                       r',"auto_restart":true,"ignored":{"x":1,"\u0078":2}}').encode()
                if engine == "rust":
                    self.assertEqual(self.call(lab, "PUT", "/settings", raw, status=422),
                                     b"duplicate JSON object key")
                else:
                    self.assertEqual(json.loads(self.call(lab, "PUT", "/settings", raw)),
                                     {"auto_restart": True})
                self.assertEqual(json.loads(self.call(lab, "GET", "/settings", auth=self.bearer)),
                                 {"auto_restart": engine == "hemlock"})
                self.assertEqual(json.loads(self.call(lab, "PUT", "/settings",
                                                      {"auto_restart": True, "_auth_token": self.wrong},
                                                      auth=self.bearer)), {"auto_restart": True})

    def test_non_null_token_conversion(self):
        # The reference concatenates "Bearer " with the parsed member.
        number = secrets.randbelow(10**12) + 10**12
        for value in (number, [number, 1], {"key": number}):
            self.set_secret(json.dumps(value, separators=(",", ":")))
            for engine in ("hemlock", "rust"):
                with self.subTest(engine=engine, kind=type(value).__name__), self.agent(engine) as lab:
                    self.assertEqual(self.call(lab, "GET", "/services", {"_auth_token": value}), b"[]")

    def test_body_limit(self):
        def padded(size, char="x"):
            prefix = '{"pad":"'
            suffix = '","auto_restart":false,"_auth_token":"' + self.secret + '"}'
            return (prefix + char * (size - len(prefix + suffix)) + suffix).encode()

        def release_status(lab, body, expected):
            # v0.9.7 calls recv once. Unread input can reset the connection
            # mid-headers. Require the actual status line, never just EOF or
            # reset. This alone cannot prove how many bytes it parsed.
            headers = (f"PUT /settings HTTP/1.1\r\nHost: 127.0.0.1\r\n"
                       f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n").encode()
            with socket.create_connection(("127.0.0.1", lab.agent_port), timeout=8) as conn:
                conn.sendall(headers + body)
                with conn.makefile("rb") as stream:
                    self.assertEqual(stream.readline(128), f"HTTP/1.1 {expected} OK\r\n".encode())

        limit = 1_048_576
        below = json.dumps({"auto_restart": False, "_auth_token": self.secret}).encode().ljust(limit - 1)
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), self.agent(engine) as lab:
                if engine == "hemlock":
                    release_status(lab, padded(limit), 401)
                else:
                    for size in (limit, limit + 1):
                        self.call(lab, "PUT", "/settings", padded(size), status=401)
                    self.call(lab, "GET", "/settings", padded(limit), auth=self.bearer)
                    self.call(lab, "GET", "/settings", padded(limit - 1))
                    self.call(lab, "GET", "/settings", padded(limit - 1, "é"))
                    self.call(lab, "GET", "/settings", padded(limit, "é"), status=401)
                self.assertEqual(json.loads(self.call(lab, "GET", "/settings", auth=self.bearer)),
                                 {"auto_restart": True})
                # A complete JSON prefix plus whitespace remains valid on a short read.
                if engine == "hemlock":
                    release_status(lab, below, 200)
                else:
                    self.call(lab, "PUT", "/settings", below)
                self.assertEqual(json.loads(self.call(lab, "GET", "/settings", auth=self.bearer)),
                                 {"auto_restart": False})
                size = limit - 1 if engine == "rust" else 4096
                self.assertEqual(json.loads(self.call(lab, "PUT", "/settings", padded(size))),
                                 {"auto_restart": False})

    def test_denied_writes_and_authenticated_lifecycle(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), self.agent(engine) as lab:
                port = available_port()
                lab.declare(port, "auth")
                case = json.loads(FINGERPRINT_CORPUS.read_text())[0]
                payload = json.dumps({"profile_name": "auth", "port": port, "gpus": []})[:-1]
                raw = (payload + ',"profile":' + case["profile_json"] + '}').encode()
                with lab.read_db() as db:
                    before = db.execute("select * from agent_settings where key='auto_restart'").fetchall()
                self.call(lab, "PUT", "/settings", {"auto_restart": False}, status=401)
                self.call(lab, "PUT", "/settings?token=" + self.digest, {"auto_restart": False}, status=404)
                self.call(lab, "POST", "/services", raw, auth="Bearer " + self.wrong, status=401)
                self.call(lab, "POST", "/services/stop", b"{", status=401)
                self.assertEqual(json.loads(self.call(lab, "GET", "/settings", auth=self.bearer)),
                                 {"auto_restart": True})
                self.assertEqual(self.call(lab, "GET", "/services", auth=self.bearer), b"[]")
                with lab.read_db() as db:
                    self.assertEqual(db.execute("select * from agent_settings where key='auto_restart'").fetchall(),
                                     before)
                    self.assertEqual(db.execute("select count(*) from services").fetchone(), (0,))
                    if engine == "rust":
                        self.assertEqual(db.execute("select count(*) from rust_local_identity").fetchone(), (0,))
                self.assertEqual(list(lab.markers()), [])
                with socket.socket() as sock:
                    sock.bind(("127.0.0.1", port))

                authenticated = raw[:-1] + b',"_auth_token":"' + self.secret.encode() + b'"}'
                record = json.loads(self.call(lab, "POST", "/services", authenticated, status=201))
                saved = lab.row(record["id"])
                self.assert_private(saved["profile_json"].encode())
                self.assertEqual(saved["profile_json"], case["stored_profile_json"])
                worker = lab.inspect(port)
                self.assertFalse(worker["canary_leaked"])
                self.assert_private(json.dumps(worker).encode())
                self.assertEqual(worker["pgid"], record["pid"])
                stop = {"id": record["id"], "grace_s": 2, "report": True}
                self.call(lab, "POST", "/services/stop", stop | {"_auth_token": self.wrong}, status=401)
                self.assertEqual(durable_fields(lab.row(record["id"])), durable_fields(saved))
                self.assertEqual(lab.inspect(port), worker)
                self.assertFalse((lab.root / "work/drained").exists())
                rows = json.loads(self.call(lab, "GET", "/services", auth=self.bearer))
                self.assertEqual([(row["id"], row["pid"], row["alive"], row["profile_fp"]) for row in rows],
                                 [(record["id"], record["pid"], True, case["expected_profile_fp"])])
                report = json.loads(self.call(lab, "POST", "/services/stop", stop, auth=self.bearer))
                self.assertTrue(report["gone"])
                self.assertEqual(lab.row(record["id"])["state"], "stopped")
                self.assertEqual(len(list(lab.markers())), 2)


class HealthzRelease(unittest.TestCase):
    def check_health(self, lab, engine, method, suffix, status, *, auth=None):
        # exchange() asks for close and HTTPConnection hides bytes after HEAD.
        # Leave HTTP/1.1 persistence at its default and check the wire through EOF.
        request = f"{method} /healthz{suffix} HTTP/1.1\r\nHost: 127.0.0.1\r\n"
        if auth is not None:
            request += f"Authorization: {auth}\r\n"
        expected = b'{"status":"ok"}' if status == 200 else b'{"error":"not found"}'
        # Every application header is pinned, including absence of Allow and
        # WWW-Authenticate.
        assert_json_wire(self, engine, method, raw_http(lab.agent_port, (request + "\r\n").encode(), timeout=4),
                         status, expected, what=f"{engine} {method} /healthz{suffix}")

    def test_exact_get_queries_and_method_misses(self):
        secret = secrets.token_hex(24)
        bearer = "Bearer " + secret
        digest = hashlib.sha256(secret.encode()).hexdigest()
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture(secret=secret) as lab:
                # No workload or process identity utilities needed for health.
                empty_bin = lab.root / "empty-bin"
                empty_bin.mkdir(mode=0o700)
                with mock.patch.object(lab, "env", return_value=lab.env() | {"PATH": str(empty_bin)}):
                    lab.agent(engine, heartbeat_seconds=120)
                # InboundAuthRelease already covers missing and wrong bearers on bare GET.
                for suffix, auth, status in (
                    ("", bearer, 200),
                    ("?", None, 404),
                    ("?probe=1", "Bearer wrong", 404),
                    ("?token=" + digest, bearer, 404),
                ):
                    with self.subTest(method="GET", query=suffix.partition("=")[0]):
                        self.check_health(lab, engine, "GET", suffix, status, auth=auth)
                for method in ("HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "get"):
                    with self.subTest(method=method):
                        self.check_health(lab, engine, method, "", 404)


def assert_json_wire(test, engine, method, raw, status, expected, *, what):
    """One agent JSON answer, read to EOF, against its golden status, headers
    and body (semantic_http): exact status code, Content-Type
    application/json, WWW-Authenticate exactly on 401 and no other
    application header, Content-Length consistent with the body sent, and
    the parsed body equal to `expected` including the error text (the text
    is what tells a route miss from a handler's own 404 here). Not compared:
    reason phrase (v0.9.7 says "401 OK"), Date/Connection, key order."""
    head = method == "HEAD"
    actual = parse_response(raw, head_request=head, what=what)
    headers = [("Content-Type", "application/json")]
    if status == 401:
        headers.append(("WWW-Authenticate", 'Bearer realm="witchgrid"'))
    assert_semantically_equal(HttpResponse(status, headers, expected), actual,
                              volatile={}, compare_error_text=True, msg=what)
    if head:
        # A HEAD answer announces the GET body's length. Hemlock also sends
        # that body; Axum (Rust) does not.
        test.assertEqual(actual.header_values("Content-Length"), [str(len(expected))], what)
        test.assertEqual(actual.body, b"" if engine == "rust" else expected, what)


class JsonDispatchTestCase(unittest.TestCase):
    def check_wire(self, lab, engine, method, status, expected, *, suffix="", auth=None, body=b""):
        # No client-requested close: reading to EOF within the timeout also
        # shows the agent closed the connection itself. Read through EOF even on HEAD.
        request = (f"{method} {self.path}{suffix} HTTP/1.1\r\nHost: 127.0.0.1\r\n"
                   f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\n")
        if auth is not None:
            request += f"Authorization: {auth}\r\n"
        raw = raw_http(lab.agent_port, (request + "\r\n").encode() + body, timeout=4)
        assert_json_wire(self, engine, method, raw, status, expected,
                         what=f"{engine} {method} {self.path}{suffix}")


class LocalServicesDispatchRelease(JsonDispatchTestCase):
    path = "/local-services"

    def test_exact_get_and_target_before_auth(self):
        token = secrets.token_hex(24)
        bearer, wrong = "Bearer " + token, "Bearer wrong"
        digest = hashlib.sha256(token.encode()).hexdigest()
        fallback = json.dumps({"_auth_token": token}).encode()
        denied, missing = b'{"error":"unauthorized"}', b'{"error":"not found"}'
        for engine in ("hemlock", "rust"):
            for mode, secret in (("unset", None), ("empty", ""), ("enabled", token)):
                with self.subTest(engine=engine, mode=mode), fixture(secret=secret) as lab:
                    empty_bin = lab.root / "empty-bin"
                    empty_bin.mkdir(mode=0o700)
                    with mock.patch.object(lab, "env", return_value=lab.env() | {"PATH": str(empty_bin)}):
                        lab.agent(engine, heartbeat_seconds=120)

                    # Declare after boot so registration cannot read the test file.
                    port = available_port()
                    lab.declare(port, "private-env-value")
                    public = {
                        "name": "fake", "description": "", "program": str(CRATE / "tests/fake_service.py"),
                        "cwd": str(lab.root / "work"), "env_keys": ["DEVICE", "DRAIN"], "port": port,
                        "health_path": "/ready-test", "vram_mb": 0, "startup_timeout_s": 60,
                    }
                    listing = {"dir": str(lab.root / "declarations"), "services": [public], "errors": []}
                    # Both runtimes keep the release's field order.
                    listed = json.dumps(listing, separators=(",", ":")).encode()
                    for label, cred, body in (
                        ("missing", None, b""),
                        ("wrong", wrong, b""),
                        ("bearer", bearer, b""),
                        ("body token", wrong, fallback),
                    ):
                        with self.subTest(bare=label):
                            if secret and cred != bearer and not body:
                                self.check_wire(lab, engine, "GET", 401, denied, auth=cred)
                            else:
                                self.check_wire(lab, engine, "GET", 200, listed, auth=cred, body=body)

                    for suffix, cred, body in (
                        ("?", None, b""),
                        ("?", bearer, b""),
                        ("?probe=1", wrong, b""),
                        ("?token=" + digest, None, b""),
                        ("?probe=1", bearer, b""),
                        ("?probe=1", wrong, fallback),
                    ):
                        with self.subTest(query=suffix.partition("=")[0], valid_bearer=cred == bearer,
                                          fallback=bool(body)):
                            self.check_wire(lab, engine, "GET", 404, missing,
                                            suffix=suffix, auth=cred, body=body)
                    for method in ("HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "TRACE", "get"):
                        for cred in (None, bearer):
                            with self.subTest(method=method, valid_bearer=cred == bearer):
                                self.check_wire(lab, engine, method, 404, missing, auth=cred)


def declaration_cases(exe, noexec, work):
    """Fixture declaration files: (file name, bytes or kind, mode)."""
    def base(name, **extra):
        return {"name": name, "argv": [exe], "port": 19300, **extra}

    def js(value):
        return json.dumps(value).encode()

    cases = [
        ("ok-min.json", js(base("ok-min"))),
        # Secrets in argv/env values never reach the view; env_keys keep document order.
        ("ok-full.json", js({"_comment": [1], "port": 19301, "name": "ok-full", "description": "d",
                             "argv": [exe, "{port}", "argv-secret"], "cwd": work,
                             "env": {"Z": "env-secret", "A": "2", "WITCHGRID_SHARED_SECRET": "x"},
                             "inherit_env": ["HF_HOME"], "health_path": "/h", "vram_mb": 5,
                             "startup_timeout_s": 7})),
        ("unknown.json", js(base("unknown", zeta=1, alpha=2))),
        ("nullkeys.json", js(base("nullkeys", cwd=None, env=None, inherit_env=None, health_path=None,
                                  vram_mb=None, startup_timeout_s=None, description=None))),
        # Duplicate keys: the first one wins, every one counts as a key.
        ("dup.json", b'{"name":"dup","argv":["%s"],"port":19300,"port":70000}' % exe.encode()),
        ("dup2.json", b'{"name":"dup2","argv":["%s"],"port":70000,"port":19302}' % exe.encode()),
        ("dupenv.json", b'{"name":"dupenv","argv":["%s"],"port":19300,"env":{"B":"1","A":"x","B":5}}'
         % exe.encode()),
        ("dupkey.json", b'{"name":"dupkey","zz":1,"argv":["%s"],"port":19300,"name":"x"}' % exe.encode()),
        ("mismatch.json", js(base("other"))),
        # Code-point limits and non-ASCII names.
        ("café.json", js(base("café"))),
        ("UP.json", js(base("UP"))),
        ("desc512.json", js(base("desc512", description="é" * 512))),
        ("desc513.json", js(base("desc513", description="é" * 513))),
        ("arglong.json", js(base("arglong", argv=[exe, "é" * 4096]))),
        ("arglong2.json", js(base("arglong2", argv=[exe, "a" * 4097]))),
        ("argv65.json", js(base("argv65", argv=[exe] * 65))),
        ("argvctl.json", js(base("argvctl", argv=[exe, "a\nb"]))),
        ("argnul.json", js(base("argnul", argv=[exe, "a\u0000b"]))),
        ("argvnum.json", js(base("argvnum", argv=[exe, 5]))),
        ("argvempty.json", js(base("argvempty", argv=[]))),
        ("rel.json", js(base("rel", argv=["run.sh"]))),
        ("tilde.json", js(base("tilde", argv=["~/bin/h.sh"], cwd="~/"))),
        ("tilde2.json", js(base("tilde2", argv=["~/bin/h.sh"], cwd="~"))),
        ("noexec.json", js(base("noexec", argv=[noexec]))),
        ("missingexe.json", js(base("missingexe", argv=[work + "/nope"]))),
        ("direxe.json", js(base("direxe", argv=[work]))),
        ("cwdmiss.json", js(base("cwdmiss", cwd=work + "/nope"))),
        ("cwdrel.json", js(base("cwdrel", cwd="work"))),
        ("cwdempty.json", js(base("cwdempty", cwd=""))),
        ("cwdnum.json", js(base("cwdnum", cwd=5))),
        ("envarr.json", js(base("envarr", env=["A"]))),
        ("envbad.json", js(base("envbad", env={"1A": "x"}))),
        ("envport.json", js(base("envport", env={"PORT": "x"}))),
        ("envnum.json", js(base("envnum", env={"A": 1}))),
        ("env129.json", js(base("env129", env={f"K{i}": "v" for i in range(129)}))),
        ("envvlong.json", js(base("envvlong", env={"A": "é" * 4097}))),
        ("inhsecret.json", js(base("inhsecret", inherit_env=["WITCHGRID_SHARED_SECRET"]))),
        ("inhcvd.json", js(base("inhcvd", inherit_env=["CUDA_VISIBLE_DEVICES"]))),
        ("inhstr.json", js(base("inhstr", inherit_env="A"))),
        ("port1023.json", js(base("port1023", port=1023))),
        ("port65536.json", js(base("port65536", port=65536))),
        ("portf.json", b'{"name":"portf","argv":["%s"],"port":19300.0}' % exe.encode()),
        ("porte.json", b'{"name":"porte","argv":["%s"],"port":2e4}' % exe.encode()),
        ("porthuge.json", b'{"name":"porthuge","argv":["%s"],"port":99999999999999999999}' % exe.encode()),
        ("portstr.json", js(base("portstr", port="19300"))),
        ("portmiss.json", js({"name": "portmiss", "argv": [exe]})),
        ("health.json", js(base("health", health_path="nope"))),
        ("healthsp.json", js(base("healthsp", health_path="/a b"))),
        ("healthlong.json", js(base("healthlong", health_path="/" + "é" * 255))),
        ("vramneg.json", js(base("vramneg", vram_mb=-1))),
        ("vrambig.json", js(base("vrambig", vram_mb=1048577))),
        ("tmo0.json", js(base("tmo0", startup_timeout_s=0))),
        ("descnum.json", js(base("descnum", description=5))),
        ("namenull.json", js(base(None))),
        ("ctl.json", b'{"name":"ctl","argv":["%s"],"port":19300,"description":"a\tb\x01"}' % exe.encode()),
        ("nulesc.json", js(base("nulesc", description="a\u0000b"))),
        ("arr.json", b"[1]"),
        ("null.json", b"null"),
        ("empty.json", b""),
        ("big2.json", js(base("big2")).ljust(65536)),
        ("big3.json", js(base("big3")).ljust(65537)),
        ("world.json", js(base("world")), 0o666),
        ("group.json", js(base("group")), 0o620),
        ("adir.json", "dir"),
        ("fifo.json", "fifo"),
        (".json", js(base("x"))),
        ("notjson.txt", js(base("x"))),
        # Decided differences (see test_decided_differences).
        ("link.json", "symlink"),
        ("dangle.json", "dangling"),
        ("nul.json", js(base("nul")) + b"\x00garbage"),
        ("nonutf.json", js(base("nonutf", description="@")).replace(b'"@"', b'"\xff"')),
    ]
    entries = [(case[0], case[1], case[2] if len(case) > 2 else 0o600) for case in cases]
    # Every inherit_env entry type is rendered with `"" + value` in the refusal.
    for i, entry in enumerate([5, None, {"a": 1, "b": 'x"y', "c": [None, 0.1]}, 1.5, True, [1, "a"],
                               1e20, -0.0, 1e-7, 123456789.125, 3000000000, "bad key", "é", [], {}]):
        entries.append((f"inh{i}.json", js(base(f"inh{i}", inherit_env=[entry])), 0o600))
    for i, text in enumerate(['{"name" 1}', '{"name":1,}', '[1,]', '{"name":"x"', '{"a":tru}', '{"a":01}',
                              '{"a":"\\x"}', '{"a":"\\ud800"}', '{"a":"abc', '{"a":1 "b":2}', '[1 2]', '[1',
                              '[' * 1001 + ']' * 1001, '{a:1}', '{"a":-}', '{"a":1.}', '{"a":"\\u12"}',
                              '"str"', '{"a":[}', '{,}', '{"a":1,,"b":2}', '{"a":"\\uDC00"}',
                              '{"a":Infinity}', '{"a":"x"}garbage', '{"a":1e}', '{"a":{',
                              ' \n\t{"name":"x"} \n', '{"a":"\\u00e9\\ud83d\\ude00"}']):
        entries.append((f"bad{i}.json", text.encode(), 0o600))
    return entries


class LocalDeclarationRelease(unittest.TestCase):
    """GET /local-services and /capabilities over identical declaration fixtures."""

    def stage(self, lab):
        work = lab.root / "work"
        exe, noexec = work / "run.sh", work / "noexec"
        exe.write_text("#!/bin/sh\nexec sleep 30\n")
        exe.chmod(0o700)
        noexec.write_text("")
        noexec.chmod(0o600)
        (lab.root / "home/bin").mkdir()
        (lab.root / "home/bin/h.sh").write_text("#!/bin/sh\n")
        (lab.root / "home/bin/h.sh").chmod(0o700)
        target = lab.root / "link-target.json"
        target.write_text(json.dumps({"name": "link", "argv": [str(exe)], "port": 19300}))
        target.chmod(0o600)
        directory = lab.root / "declarations"
        for name, content, mode in declaration_cases(str(exe), str(noexec), str(work)):
            path = directory / name
            if content == "dir":
                path.mkdir()
            elif content == "fifo":
                os.mkfifo(path)
            elif content == "symlink":
                path.symlink_to(target)
            elif content == "dangling":
                path.symlink_to(lab.root / "nowhere")
            else:
                path.write_bytes(content)
                path.chmod(mode)

    def fetch(self, lab, path):
        response, data = exchange(lab.agent_port, "GET", path)
        self.assertEqual(response.status, 200, (path, data))
        # Normalize only the per-fixture temp root.
        data = data.replace(str(lab.root).encode(), b"@ROOT@")
        text = data.decode("utf-8", "surrogateescape")
        body = json.loads(text)
        # The body is compact JSON with raw non-ASCII and the release's key order.
        if b"\xff" not in data:
            self.assertEqual(json.dumps(body, separators=(",", ":"), ensure_ascii=False).encode(), data)
        return body

    def collect(self, engine):
        with fixture() as lab:
            # Stage after boot: the boot registration must not carry the fixtures.
            lab.agent(engine, heartbeat_seconds=120)
            self.stage(lab)
            order = [name for name in os.listdir(lab.root / "declarations")
                     if len(name) > 5 and name.endswith(".json")]
            listing = self.fetch(lab, "/local-services")
            caps = self.fetch(lab, "/capabilities")["local"]
            states = self.directory_states(lab)
            return order, listing, caps, states

    def directory_states(self, lab):
        directory = lab.root / "declarations"
        for path in list(directory.iterdir()):
            if path.is_dir() and not path.is_symlink():
                path.rmdir()
            else:
                path.unlink()
        ok = {"name": "ok", "argv": [str(lab.root / "work/run.sh")], "port": 19300}
        (directory / "ok.json").write_text(json.dumps(ok))
        (directory / "ok.json").chmod(0o600)
        states = {"base": self.fetch(lab, "/local-services")}
        for label, mode in (("group-writable", 0o770), ("world-writable", 0o702)):
            directory.chmod(mode)
            states[label] = self.fetch(lab, "/local-services")
        directory.chmod(0o700)
        moved = lab.root / "moved"
        directory.rename(moved)
        states["missing"] = self.fetch(lab, "/local-services")
        directory.write_text("x")
        states["file"] = self.fetch(lab, "/local-services")
        directory.unlink()
        directory.symlink_to(moved)
        states["symlinked"] = self.fetch(lab, "/local-services")
        directory.unlink()
        directory.symlink_to(lab.root / "nowhere")
        states["dangling"] = self.fetch(lab, "/local-services")
        directory.unlink()
        moved.rename(directory)
        return states

    def test_listing_capabilities_and_directory_states(self):
        results = {engine: self.collect(engine) for engine in ("hemlock", "rust")}
        for engine, (order, listing, caps, _) in results.items():
            with self.subTest(engine=engine):
                self.assertEqual(listing["dir"], "@ROOT@/declarations")
                # Both list in directory (readdir) order, unsorted.
                files = [name for name in order if name != ".json"]
                listed = [service["name"] + ".json" for service in listing["services"]]
                refused = [error["file"] for error in listing["errors"]]
                self.assertEqual(sorted(listed + refused), sorted(files))
                self.assertEqual(listed, [name for name in files if name in listed])
                self.assertEqual(refused, [name for name in files if name in refused])
                self.assertEqual(list(caps), [s["name"] for s in listing["services"]])
                self.assertEqual(list(caps.values()), listing["services"])
                self.assertNotIn("argv-secret", json.dumps(listing))
                self.assertNotIn("env-secret", json.dumps(listing))
        hemlock, rust = results["hemlock"][1], results["rust"][1]
        services = {s["name"]: s for s in hemlock["services"]}
        errors = {e["file"]: e["error"] for e in hemlock["errors"]}
        self.assert_decided(services, errors, rust)
        self.assertEqual(results["hemlock"][3], results["rust"][3])
        self.assertEqual(results["hemlock"][3]["dangling"], {"dir": "@ROOT@/declarations", "services": [],
                                                             "errors": []})

    def assert_decided(self, services, errors, rust):
        # Hemlock follows a declaration symlink; Rust refuses it as a trust escape.
        self.assertEqual(services.pop("link")["program"], "@ROOT@/work/run.sh")
        self.assertEqual(errors.pop("dangle.json"),
                         "Failed to stat '@ROOT@/declarations/dangle.json': No such file or directory")
        # Hemlock's C reader stops at a raw NUL; Rust refuses the trailing bytes.
        self.assertEqual(services.pop("nul")["name"], "nul")
        # Invalid UTF-8 reaches Hemlock's wire raw; Rust sends U+FFFD.
        self.assertEqual(services.pop("nonutf")["description"], "\udcff")
        rust_services = {s["name"]: s for s in rust["services"]}
        rust_errors = {e["file"]: e["error"] for e in rust["errors"]}
        self.assertEqual(rust_services.pop("nonutf")["description"], "�")
        self.assertEqual(rust_errors.pop("link.json"), "not a regular file")
        self.assertEqual(rust_errors.pop("dangle.json"), "not a regular file")
        self.assertEqual(rust_errors.pop("nul.json"), "invalid JSON: Unexpected trailing characters in JSON")
        self.assertEqual(rust_services, services)
        self.assertEqual(rust_errors, errors)
        self.assertIn("ok-full", services)
        self.assertEqual(services["ok-full"]["env_keys"], ["Z", "A", "WITCHGRID_SHARED_SECRET"])
        self.assertEqual(errors["inh2.json"],
                         """inherit_env entry '{"a":1,"b":"x\\"y","c":[null,0.1]}' is not a valid variable name""")

    def test_unreadable_files_crash_hemlock_and_are_reported_by_rust(self):
        for engine in ("hemlock", "rust"):
            for label in ("file", "directory"):
                with self.subTest(engine=engine, unreadable=label), fixture() as lab:
                    directory = lab.root / "declarations"
                    path = directory / "unread.json"
                    path.write_text(json.dumps({"name": "unread", "argv": ["/bin/sh"], "port": 19300}))
                    lab.agent(engine, heartbeat_seconds=120)
                    (path if label == "file" else directory).chmod(0o200 if label == "file" else 0o300)
                    try:
                        if engine == "hemlock":
                            # v0.9.7's uncaught open error takes the agent down.
                            with self.assertRaises((OSError, http.client.HTTPException)):
                                exchange(lab.agent_port, "GET", "/local-services")
                            self.assertIsNotNone(lab.owner.wait(timeout=4))
                            continue
                        body = self.fetch(lab, "/local-services")
                        shown = "@ROOT@/declarations"
                        if label == "file":
                            expected = {"file": "unread.json", "error":
                                        f"invalid JSON: Failed to open '{shown}/unread.json': Permission denied"}
                        else:
                            expected = {"file": shown, "error":
                                        f"cannot list: Failed to open directory '{shown}': Permission denied"}
                        self.assertEqual(body, {"dir": shown, "services": [], "errors": [expected]})
                    finally:
                        directory.chmod(0o700)
                        path.chmod(0o600)


class EmptyServicesDispatchTestCase(JsonDispatchTestCase):
    def assert_empty(self, lab, engine):
        with lab.read_db() as db:
            self.assertEqual(db.execute("select count(*) from services").fetchone(), (0,))
            if engine == "rust":
                self.assertEqual(db.execute("select count(*) from rust_local_identity").fetchone(), (0,))
        self.assertEqual(list(lab.markers()), [])

    def check_with_empty_services(self, check_dispatch):
        token = secrets.token_hex(24)
        for engine in ("hemlock", "rust"):
            for mode, secret in (("unset", None), ("empty", ""), ("enabled", token)):
                with self.subTest(engine=engine, mode=mode), fixture(secret=secret) as lab:
                    empty_bin = lab.root / "empty-bin"
                    empty_bin.mkdir(mode=0o700)
                    with mock.patch.object(lab, "env", return_value=lab.env() | {"PATH": str(empty_bin)}):
                        lab.agent(engine, heartbeat_seconds=120)
                    self.assert_empty(lab, engine)
                    check_dispatch(lab, engine, token)
                    self.assert_empty(lab, engine)


class ServicesDispatchRelease(EmptyServicesDispatchTestCase):
    path = "/services"

    def check_dispatch(self, lab, engine, token):
        bearer, wrong = "Bearer " + token, "Bearer wrong"
        digest = hashlib.sha256(token.encode()).hexdigest()
        denied, missing = b'{"error":"unauthorized"}', b'{"error":"not found"}'
        # No binary, model, port or declaration. Pin the existing handler errors separately.
        invalid = b'{"profile":{}}'
        fallback = json.dumps({"profile": {}, "_auth_token": token}).encode()
        # Rust now runs the release's engine path for a non-local profile.
        rejected = b'{"error":"profile+model required (CP must inline profile object since v0.7)"}'
        for method, payload, status, expected in (("GET", b"", 200, b"[]"), ("POST", invalid, 400, rejected)):
            for label, cred, body in (
                ("missing", None, payload),
                ("wrong", wrong, payload),
                ("bearer", bearer, payload),
                ("body token", wrong, fallback),
            ):
                with self.subTest(method=method, bare=label):
                    if lab.secret and cred != bearer and body != fallback:
                        self.check_wire(lab, engine, method, 401, denied, auth=cred, body=body)
                    else:
                        self.check_wire(lab, engine, method, status, expected, auth=cred, body=body)

            for suffix, cred, body in (
                ("?", None, payload),
                ("?", bearer, payload),
                ("?probe=1", wrong, payload),
                ("?token=" + digest, None, payload),
                ("?probe=1", bearer, payload),
                ("?probe=1", wrong, fallback),
            ):
                with self.subTest(method=method, query=suffix.partition("=")[0],
                                  valid_bearer=cred == bearer, fallback=body == fallback):
                    self.check_wire(lab, engine, method, 404, missing, suffix=suffix, auth=cred, body=body)

        # Neither an auth failure nor a target miss should reach JSON extraction.
        if lab.secret:
            with self.subTest(malformed="unauthorized"):
                self.check_wire(lab, engine, "POST", 401, denied, auth=wrong, body=b"{")
        with self.subTest(malformed="query"):
            self.check_wire(lab, engine, "POST", 404, missing, suffix="?", auth=bearer, body=b"{")
        for method in ("HEAD", "PUT", "DELETE", "PATCH", "OPTIONS", "TRACE", "get", "post"):
            for cred in (None, bearer):
                with self.subTest(method=method, valid_bearer=cred == bearer):
                    self.check_wire(lab, engine, method, 404, missing, auth=cred,
                                    body=b"" if method == "HEAD" else invalid)

    def test_exact_methods_and_target_before_auth(self):
        self.check_with_empty_services(self.check_dispatch)


class StopDispatchRelease(EmptyServicesDispatchTestCase):
    path = "/services/stop"

    def check_dispatch(self, lab, engine, token):
        bearer, wrong = "Bearer " + token, "Bearer wrong"
        digest = hashlib.sha256(token.encode()).hexdigest()
        denied, missing = b'{"error":"unauthorized"}', b'{"error":"not found"}'
        payload = b'{"id":"nonexistent"}'
        fallback = json.dumps({"id": "nonexistent", "_auth_token": token}).encode()
        # Both runtimes use the route-miss body for an unknown service too.
        unknown = missing
        for label, cred, body, authorized in (
            ("missing", None, payload, False),
            ("wrong bearer", wrong, payload, False),
            ("wrong token", None, b'{"id":"nonexistent","_auth_token":"wrong"}', False),
            ("bearer", bearer, payload, True),
            ("body token", wrong, fallback, True),
        ):
            with self.subTest(bare=label):
                if lab.secret and not authorized:
                    self.check_wire(lab, engine, "POST", 401, denied, auth=cred, body=body)
                else:
                    self.check_wire(lab, engine, "POST", 404, unknown, auth=cred, body=body)
        if lab.secret:
            with self.subTest(bare="wrong bearer and malformed JSON"):
                self.check_wire(lab, engine, "POST", 401, denied, auth=wrong, body=b"{")

        for suffix, cred, body in (
            ("?", None, payload),
            ("?", bearer, payload),
            ("?probe=1", wrong, payload),
            ("?token=" + digest, None, payload),
            ("?probe=1", bearer, payload),
            ("?probe=1", wrong, fallback),
            ("?", bearer, b"{"),
        ):
            with self.subTest(query=suffix.partition("=")[0], valid_bearer=cred == bearer,
                              fallback=body == fallback, malformed=body == b"{"):
                self.check_wire(lab, engine, "POST", 404, missing, suffix=suffix, auth=cred, body=body)
        for method in ("GET", "HEAD", "PUT", "DELETE", "PATCH", "OPTIONS", "TRACE", "post"):
            for cred in (None, bearer):
                with self.subTest(method=method, valid_bearer=cred == bearer):
                    self.check_wire(lab, engine, method, 404, missing, auth=cred,
                                    body=b"" if method == "HEAD" else payload)

    def test_exact_post_and_target_before_auth(self):
        self.check_with_empty_services(self.check_dispatch)


class PortCheckRelease(JsonDispatchTestCase):
    path = "/port_check"

    def test_exact_post_and_target_before_auth(self):
        token = secrets.token_hex(24)
        bearer, wrong = "Bearer " + token, "Bearer wrong"
        digest = hashlib.sha256(token.encode()).hexdigest()
        denied, missing = b'{"error":"unauthorized"}', b'{"error":"not found"}'
        for engine in ("hemlock", "rust"):
            for mode, secret in (("unset", None), ("empty", ""), ("enabled", token)):
                with self.subTest(engine=engine, mode=mode), fixture(secret=secret) as lab:
                    empty_bin = lab.root / "empty-bin"
                    empty_bin.mkdir(mode=0o700)
                    with mock.patch.object(lab, "env", return_value=lab.env() | {"PATH": str(empty_bin)}):
                        lab.agent(engine, heartbeat_seconds=120)

                    # A dispatched, valid request would probe the agent's own occupied port.
                    payload = json.dumps({"port": lab.agent_port}).encode()
                    fallback = json.dumps({"port": lab.agent_port, "_auth_token": token}).encode()
                    occupied = f'{{"port":{lab.agent_port},"available":false}}'.encode()
                    auth = bearer if secret else None
                    with self.subTest(bare="occupied"):
                        self.check_wire(lab, engine, "POST", 200, occupied, auth=auth, body=payload)
                    with self.subTest(bare="malformed"):
                        self.check_wire(lab, engine, "POST", 400, b'{"error":"bad json"}',
                                        auth=auth, body=b"{")
                    if secret:
                        with self.subTest(bare="missing bearer"):
                            self.check_wire(lab, engine, "POST", 401, denied, body=payload)
                        with self.subTest(bare="wrong bearer"):
                            self.check_wire(lab, engine, "POST", 401, denied, auth=wrong, body=b"{")
                        with self.subTest(bare="body token"):
                            self.check_wire(lab, engine, "POST", 200, occupied, auth=wrong, body=fallback)

                    for suffix, cred, body in (
                        ("?", None, payload),
                        ("?probe=1", wrong, payload),
                        ("?token=" + digest, None, payload),
                        ("?probe=1", bearer, payload),
                        ("?probe=1", wrong, fallback),
                        ("?", bearer, b"{"),
                    ):
                        with self.subTest(query=suffix.partition("=")[0], valid_bearer=cred == bearer,
                                          fallback=body == fallback):
                            self.check_wire(lab, engine, "POST", 404, missing,
                                            suffix=suffix, auth=cred, body=body)
                    for method in ("GET", "HEAD", "PUT", "DELETE", "PATCH", "OPTIONS", "TRACE", "post"):
                        for cred in (None, bearer):
                            with self.subTest(method=method, valid_bearer=cred == bearer):
                                self.check_wire(lab, engine, method, 404, missing, auth=cred, body=payload)

    def check_port(self, lab, payload, status, expected, *, auth=None):
        response, body = exchange(lab.agent_port, "POST", "/port_check", payload,
                                  authorization=auth)
        self.assertEqual(response.status, status)
        self.assertEqual(response.getheader("Content-Type"), "application/json")
        self.assertEqual(response.headers.get_all("WWW-Authenticate"),
                         ['Bearer realm="witchgrid"'] if status == 401 else None)
        self.assertEqual(body, expected)

    def test_occupied_and_free_ports_with_unrelated_loopback_listener(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine, heartbeat_seconds=120)
                occupied = lab.agent_port
                self.check_port(lab, {"port": occupied}, 200,
                                f'{{"port":{occupied},"available":false}}'.encode())
                with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as unrelated:
                    unrelated.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                    unrelated.bind(("127.0.0.2", 0))
                    port = unrelated.getsockname()[1]
                    self.check_port(lab, {"port": port}, 200,
                                    f'{{"port":{port},"available":true}}'.encode())
                    unrelated.listen(1)
                    self.check_port(lab, {"port": port}, 200,
                                    f'{{"port":{port},"available":false}}'.encode())
                    # The probe wraps an in-range i32 to the socket's 16-bit port.
                    for value in (port + 65536, port - 65536, port + 0.5, str(port)):
                        echo = json.dumps(value)
                        self.check_port(lab, {"port": value}, 200,
                                        f'{{"port":{echo},"available":false}}'.encode())
                    free = available_port()
                    while free == port:
                        free = available_port()
                    self.check_port(lab, {"port": free}, 200,
                                    f'{{"port":{free},"available":true}}'.encode())
                self.check_port(lab, {"port": port}, 200,
                                f'{{"port":{port},"available":true}}'.encode())

    def test_time_wait_depends_on_previous_sockets_reuseaddr(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine, heartbeat_seconds=120)
                for reuse in (False, True):
                    with self.subTest(reuse=reuse), socket.socket() as listener, socket.socket() as client:
                        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, int(reuse))
                        listener.settimeout(2)
                        client.settimeout(2)
                        listener.bind(("127.0.0.1", 0))
                        port = listener.getsockname()[1]
                        listener.listen(1)
                        client.connect(("127.0.0.1", port))
                        server, _ = listener.accept()
                        with server:
                            server.settimeout(2)
                            # The server endpoint closes first, leaving its local port in TIME_WAIT.
                            server.shutdown(socket.SHUT_WR)
                            self.assertEqual(client.recv(1), b"")
                            client.shutdown(socket.SHUT_WR)
                            self.assertEqual(server.recv(1), b"")
                        listener.close()
                        with socket.socket() as probe:
                            with self.assertRaises(OSError) as conflict:
                                probe.bind(("127.0.0.1", port))
                            self.assertEqual(conflict.exception.errno, errno.EADDRINUSE)
                        available = "true" if reuse else "false"
                        self.check_port(lab, {"port": port}, 200,
                                        f'{{"port":{port},"available":{available}}}'.encode())

    def test_invalid_payloads_and_port_coercion(self):
        bad_json = b'{"error":"bad json"}'
        required = b'{"error":"port required"}'
        internal = b'{"error":"internal"}'
        cases = [
            (None, 400, bad_json),
            (b'{"port":', 400, bad_json),
            (b'{"port":0,}', 400, bad_json),
            (b'{"port":0} trailing', 400, bad_json),
            (br'{"port":0,"ignored":"\ud800"}', 400, bad_json),
            ({}, 400, required),
            (b"null", 400, required),
            ({"port": None}, 400, required),
            (b'{"port":null,"port":0}', 400, required),
            ([], 500, internal),
            (b"0", 500, internal),
            ({"port": []}, 500, internal),
            ({"port": {}}, 500, internal),
            ({"port": "bad"}, 500, internal),
            ({"port": ""}, 500, internal),
            ({"port": 2147483648}, 500, internal),
            (b'{"port":1e309}', 500, internal),
            (b'{"port":0.0}', 200, b'{"port":0,"available":true}'),
            (b'{"port":"0x0"}', 200, b'{"port":"0x0","available":true}'),
            (b'{"port":false}', 200, b'{"port":false,"available":true}'),
            (b'{"port":0,"port":null}', 200, b'{"port":0,"available":true}'),
            (br'{"port\u0000suffix":0}', 200, b'{"port":0,"available":true}'),
            (b'{"port":"\t0"}', 200, br'{"port":"\t0","available":true}'),
            (b'{"port":0}\x00trailing', 200, b'{"port":0,"available":true}'),
        ]
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine, heartbeat_seconds=120)
                for payload, status, expected in cases:
                    with self.subTest(payload=payload):
                        self.check_port(lab, payload, status, expected)

    def test_shared_secret_precedes_validation(self):
        secret = secrets.token_hex(24)
        bearer = "Bearer " + secret
        denied = b'{"error":"unauthorized"}'
        free = b'{"port":0,"available":true}'
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture(secret=secret) as lab:
                lab.agent(engine, heartbeat_seconds=120)
                self.check_port(lab, {"port": 0}, 401, denied)
                self.check_port(lab, b"{", 401, denied, auth="Bearer wrong")
                self.check_port(lab, {"port": 0}, 200, free, auth=bearer)
                self.check_port(lab, b"{", 400, b'{"error":"bad json"}', auth=bearer)
                self.check_port(lab, {"_auth_token": secret, "port": 0}, 200, free,
                                auth="Bearer wrong")
                self.check_port(lab, {"port": 0, "_auth_token": "wrong"}, 401, denied)


class ServiceLogDispatchRelease(EmptyServicesDispatchTestCase):
    path = "/services/log/"

    def check_dispatch(self, lab, engine, token):
        bearer, wrong = "Bearer " + token, "Bearer wrong"
        fallback = json.dumps({"_auth_token": token}).encode()
        digest = hashlib.sha256(token.encode()).hexdigest()
        denied, missing = b'{"error":"unauthorized"}', b'{"error":"not found"}'
        # Only the empty suffix lacks an ID. Even a lone '?' reaches lookup.
        for suffix in (
            "", "nonexistent", "/", "%2F", "%00", "%FF", "nonexistent/row%2Fv1%3Fx",
            "?", "?probe=1", "nonexistent?", "nonexistent?probe=1",
            "?token=" + token, "nonexistent?token=" + digest,
        ):
            result = (404, b'{"error":"no such service"}') if suffix else (400, b'{"error":"id required"}')
            for label, cred, body, authorized in (
                ("missing", None, b"", False),
                ("wrong bearer", wrong, b"", False),
                ("wrong token", None, b'{"_auth_token":"wrong"}', False),
                ("malformed", wrong, b"{", False),
                ("bearer", bearer, b"", True),
                ("bearer with malformed body", bearer, b"{", True),
                ("body token", None, fallback, True),
                ("body after wrong bearer", wrong, fallback, True),
            ):
                with self.subTest(suffix=suffix.partition("=")[0], auth=label):
                    status, expected = (401, denied) if lab.secret and not authorized else result
                    self.check_wire(lab, engine, "GET", status, expected, suffix=suffix, auth=cred, body=body)

        # Neither the bare prefix nor the wildcard should dispatch HEAD to GET.
        for method in ("HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "TRACE", "get"):
            for suffix in ("", "nonexistent", "nonexistent%2Fid?probe=1"):
                for cred in (None, bearer):
                    with self.subTest(method=method, suffix=suffix, valid_bearer=cred == bearer):
                        self.check_wire(lab, engine, method, 404, missing, suffix=suffix, auth=cred)

    def test_get_prefix_and_raw_suffix_before_lookup(self):
        self.check_with_empty_services(self.check_dispatch)


class UnmatchedDispatchRelease(EmptyServicesDispatchTestCase):
    path = ""  # Each case supplies the entire request target.

    def check_dispatch(self, lab, engine, token):
        # An encoded slash cannot complete the literal /services/log/ prefix.
        for method, target, body in (
            ("GET", "/services/log", b""),
            ("GET", "/services/log%2F", b""),
            ("GET", "/services/log%2Fnonexistent", b""),
            ("GET", "/profiles", b""),
            ("GET", "/unknown?probe=1", b""),
            ("HEAD", "/unknown", b""),
            ("POST", "/unknown", b"{"),
        ):
            for label, auth in (("missing", None), ("wrong", "Bearer wrong"), ("bearer", "Bearer " + token)):
                with self.subTest(method=method, target=target, auth=label):
                    self.check_wire(lab, engine, method, 404, b'{"error":"not found"}',
                                    suffix=target, auth=auth, body=body)

    def test_unmatched_targets_before_auth_and_extraction(self):
        self.check_with_empty_services(self.check_dispatch)


class ServiceLogRelease(unittest.TestCase):
    prefix = "/services/log/"

    def insert_log_row(self, lab, service_id, stored_path):
        with contextlib.closing(sqlite3.connect(lab.root / "state/witchgrid-agent.db", timeout=2)) as db, db:
            db.execute(
                "insert into services (id, profile, model_path, pid, port, log_path, "
                "args_json, started_at, state) values (?, ?, '', 0, 0, ?, '[]', datetime('now'), 'dead')",
                (service_id, service_id, stored_path),
            )

    def check_log(self, lab, suffix, status, expected, *, auth=None, payload=None):
        response, body = exchange(lab.agent_port, "GET", self.prefix + suffix, payload,
                                  authorization=auth)
        self.assertEqual(response.status, status)
        content_type = "text/plain; charset=utf-8" if status == 200 else "application/json"
        self.assertEqual(response.getheader("Content-Type"), content_type)
        self.assertEqual(response.getheader("Content-Length"), str(len(expected)))
        self.assertEqual(response.headers.get_all("WWW-Authenticate"),
                         ['Bearer realm="witchgrid"'] if status == 401 else None)
        self.assertEqual(body, expected)

    def test_missing_id_row_path_and_file(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine, heartbeat_seconds=120)
                self.check_log(lab, "", 400, b'{"error":"id required"}')
                elsewhere = lab.root / "work" / "log with spaces"
                elsewhere.write_bytes(b"stored path\n")
                # A real file exists at this relative path, but the ID has no DB row.
                (lab.root / "work" / "unbound.log").write_bytes(b"never serve this\n")
                self.check_log(lab, "work/unbound.log", 404, b'{"error":"no such service"}')
                self.insert_log_row(lab, "blank", "")
                self.insert_log_row(lab, "lost", str(lab.root / "missing.log"))
                self.insert_log_row(lab, "directory", str(elsewhere.parent))
                for suffix in ("blank", "lost", "directory"):
                    self.check_log(lab, suffix, 200, b"")

                self.insert_log_row(lab, "legacy/row%2Fv1?tag=x", "work/log with spaces")
                self.check_log(lab, "legacy/row%2Fv1?tag=x", 200, b"stored path\n")
                self.check_log(lab, "legacy/row%2Fv1", 404, b'{"error":"no such service"}')

    def test_exact_tail_bytes(self):
        cap = 32_768
        cases = (
            ("empty", b"", b""),
            ("short", b"one\ntwo\n", b"one\ntwo\n"),
            ("at cap", b"x" * cap, b"x" * cap),
            ("long", b"discard me\n" + b"x" * (cap - 4) + b"end\n", b"x" * (cap - 4) + b"end\n"),
            ("UTF-8", "caf\u00e9 \U0001f43a\n".encode(), "caf\u00e9 \U0001f43a\n".encode()),
            ("split UTF-8", b"\xc3\xa9" + b"x" * (cap - 1), b"\xa9" + b"x" * (cap - 1)),
            ("binary", b"raw\xff\x80\r\n\0ignored", b"raw\xff\x80\r\n"),
            ("leading NUL", b"\0ignored", b""),
            ("NUL outside tail", b"discard\0" + b"x" * cap, b"x" * cap),
        )
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine, heartbeat_seconds=120)
                path = lab.root / "work" / "fixture output"
                self.insert_log_row(lab, "fixture", str(path))
                for label, content, expected in cases:
                    with self.subTest(engine=engine, content=label):
                        path.write_bytes(content)
                        self.check_log(lab, "fixture", 200, expected)
                path.unlink()
                self.check_log(lab, "fixture", 200, b"")

    def test_authentication_precedes_lookup(self):
        secret = secrets.token_hex(24)
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture(secret=secret) as lab:
                lab.agent(engine, heartbeat_seconds=120)
                path = lab.root / "work" / "private.log"
                path.write_bytes(b"private service output\n")
                self.insert_log_row(lab, "fixture", str(path))
                denied = b'{"error":"unauthorized"}'
                for suffix in ("fixture", "", "missing"):
                    self.check_log(lab, suffix, 401, denied)
                self.check_log(lab, "fixture", 401, denied, auth="Bearer wrong")
                token = hashlib.sha256(secret.encode()).hexdigest()
                self.check_log(lab, "fixture?token=" + token, 401, denied)
                self.check_log(lab, "fixture", 200, b"private service output\n", auth="Bearer " + secret)
                self.check_log(lab, "fixture", 200, b"private service output\n",
                               payload={"_auth_token": secret})


class SettingsLogsRelease(unittest.TestCase):
    """PUT /settings coercions and service-log tail edge cases."""

    BODIES = (b'{"auto_restart":false}', b'{"auto_restart":true}', b'{"auto_restart":"false"}',
              b'{"auto_restart":"true"}', b'{"auto_restart":"0"}', b'{"auto_restart":""}',
              b'{"auto_restart":0}', b'{"auto_restart":1}', b'{"auto_restart":1.0}',
              b'{"auto_restart":null}', b'{}', b'[]', b'[true]', b'5', b'"x"', b'null', b'', b'{',
              b'{"auto_restart":{}}', b'{"auto_restart":[true]}', b'{"other":1,"auto_restart":true}')

    def settings_transcript(self, engine):
        out = []
        with fixture() as lab:
            lab.agent(engine, heartbeat_seconds=120)
            for body in self.BODIES:
                for prime in (b'{"auto_restart":true}', b'{"auto_restart":false}'):
                    exchange(lab.agent_port, "PUT", "/settings", prime)
                    response, data = exchange(lab.agent_port, "PUT", "/settings", body)
                    current = exchange(lab.agent_port, "GET", "/settings")[1]
                    with lab.read_db() as db:
                        stored = db.execute(
                            "select value from agent_settings where key = 'auto_restart'").fetchone()
                    out.append((body, prime, response.status, data, current, stored))
        return out

    def test_settings_put_coercions_match(self):
        hemlock, rust = (self.settings_transcript(engine) for engine in ("hemlock", "rust"))
        self.assertEqual(hemlock, rust)
        results = {(body, prime): rest for body, prime, *rest in rust}
        primed_on = b'{"auto_restart":true}'
        # Only JSON true enables; any other non-null value stores false.
        self.assertEqual(results[(b'{"auto_restart":"true"}', primed_on)],
                         [200, b'{"auto_restart":false}', b'{"auto_restart":false}', ("false",)])
        self.assertEqual(results[(b'{}', primed_on)][:2], [400, b'{"error":"auto_restart (bool) required"}'])
        self.assertEqual(results[(b'{', primed_on)][:2], [400, b'{"error":"bad json"}'])
        self.assertEqual(results[(b'[true]', primed_on)][:2], [500, b'{"error":"internal"}'])

    def test_log_tail_edges(self):
        insert = ServiceLogRelease.insert_log_row
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine, heartbeat_seconds=120)
                work = lab.root / "work"

                def get(service_id, timeout=4):
                    response, data = exchange(lab.agent_port, "GET", "/services/log/" + service_id,
                                              timeout=timeout)
                    self.assertEqual(response.status, 200)
                    return data

                # Equal: a symlinked log is followed; directory, unreadable and empty logs are empty.
                (work / "real.log").write_bytes(b"real\n")
                (work / "link.log").symlink_to(work / "real.log")
                (work / "unread.log").write_bytes(b"secret\n")
                (work / "unread.log").chmod(0)
                (work / "empty.log").write_bytes(b"")
                for service_id, path, expected in (("link", "link.log", b"real\n"), ("dir", "", b""),
                                                   ("unread", "unread.log", b""), ("empty", "empty.log", b"")):
                    insert(self, lab, service_id, str(work / path) if path else str(work))
                    self.assertEqual(get(service_id), expected)

                # Decided: offsets past 2 GiB. v0.9.7's i32 offset conversion throws
                # and returns empty; Rust serves the real last 32 KiB.
                tail = b"z" * 40_000 + b"END\n"
                for size in (3 << 30, 5 << 30):
                    sparse = work / f"sparse-{size}"
                    with sparse.open("wb") as handle:
                        handle.truncate(size - len(tail))
                        handle.seek(size - len(tail))
                        handle.write(tail)
                    insert(self, lab, f"sparse-{size}", str(sparse))
                    self.assertEqual(get(f"sparse-{size}"), b"" if engine == "hemlock" else tail[-32_768:])
                    sparse.unlink()

                # Decided: a growing log. v0.9.7 reads from its offset to EOF,
                # past the cap; Rust never returns more than 32 KiB.
                grow = work / "grow.log"
                grow.write_bytes(b"x" * 40_000)
                insert(self, lab, "grow", str(grow))
                done = threading.Event()

                def writer():
                    with grow.open("ab") as handle:
                        while not done.is_set():
                            handle.write(b"y" * 65_536)
                            handle.flush()
                thread = threading.Thread(target=writer)
                thread.start()
                try:
                    sizes = [len(get("grow")) for _ in range(20)]
                finally:
                    done.set()
                    thread.join()
                if engine == "rust":
                    self.assertEqual(set(sizes), {32_768})
                else:
                    self.assertGreater(max(sizes), 32_768)

                # Decided: a FIFO log path. v0.9.7's open blocks that request;
                # Rust serves only regular files and returns empty at once.
                os.mkfifo(work / "fifo.log")
                insert(self, lab, "fifo", str(work / "fifo.log"))
                if engine == "hemlock":
                    with self.assertRaises(TimeoutError):
                        get("fifo", timeout=3)
                else:
                    self.assertEqual(get("fifo"), b"")
                # Either way the agent keeps serving.
                self.assertEqual(get("empty"), b"")


class SettingsDispatchRelease(JsonDispatchTestCase):
    path = "/settings"

    def check_dispatch(self, lab, engine, token):
        bearer = "Bearer " + token
        wrong = "Bearer wrong"
        auth = bearer if lab.secret else None
        digest = hashlib.sha256(token.encode()).hexdigest()
        on, off = b'{"auto_restart":true}', b'{"auto_restart":false}'
        fallback = json.dumps({"_auth_token": token, "auto_restart": True}).encode()
        denied, missing = b'{"error":"unauthorized"}', b'{"error":"not found"}'

        self.check_wire(lab, engine, "GET", 200, on, auth=auth)
        self.check_wire(lab, engine, "PUT", 200, off, auth=auth, body=off)
        self.check_wire(lab, engine, "GET", 200, off, auth=auth)
        if lab.secret:
            for cred in (None, wrong):
                self.check_wire(lab, engine, "GET", 401, denied, auth=cred)
                self.check_wire(lab, engine, "PUT", 401, denied, auth=cred, body=on)
            self.check_wire(lab, engine, "GET", 200, off, auth=wrong, body=fallback)

        for method in ("GET", "PUT"):
            payload = on if method == "PUT" else b""
            for suffix, cred, body in (
                ("?", None, payload),
                ("?probe=1", wrong, payload),
                ("?token=" + digest, None, payload),
                ("?probe=1", bearer, payload),
                ("?probe=1", wrong, fallback),
            ):
                with self.subTest(method=method, query=suffix.partition("=")[0],
                                  valid_bearer=cred == bearer, fallback=body == fallback):
                    self.check_wire(lab, engine, method, 404, missing, suffix=suffix, auth=cred, body=body)
        # A query miss must precede even authenticated JSON extraction.
        self.check_wire(lab, engine, "PUT", 404, missing, suffix="?", auth=bearer, body=b"{")
        for method in ("HEAD", "POST", "DELETE", "PATCH", "OPTIONS", "TRACE", "get", "put"):
            for cred in (None, bearer):
                with self.subTest(method=method, valid_bearer=cred == bearer):
                    self.check_wire(lab, engine, method, 404, missing, auth=cred,
                                    body=b"" if method == "HEAD" else on)

        # Every rejected write attempts the opposite value.
        self.check_wire(lab, engine, "GET", 200, off, auth=auth)
        with lab.read_db() as db:
            rows = db.execute("select value from agent_settings where key = 'auto_restart'").fetchall()
        self.assertEqual(rows, [("false",)])

    def test_exact_methods_and_target_before_auth(self):
        token = secrets.token_hex(24)
        for engine in ("hemlock", "rust"):
            for mode, secret in (("unset", None), ("empty", ""), ("enabled", token)):
                with self.subTest(engine=engine, mode=mode), fixture(secret=secret) as lab:
                    empty_bin = lab.root / "empty-bin"
                    empty_bin.mkdir(mode=0o700)
                    with mock.patch.object(lab, "env", return_value=lab.env() | {"PATH": str(empty_bin)}):
                        lab.agent(engine, heartbeat_seconds=120)
                    self.check_dispatch(lab, engine, token)


class SettingsHandoffRelease(unittest.TestCase):
    def assert_settings(self, lab, enabled, *, method="GET", payload=None):
        status, body = lab.call(method, "/settings", payload)
        self.assertEqual((status, body), (200, {"auto_restart": enabled}))
        self.assertIs(body["auto_restart"], enabled)

    def assert_stored(self, lab, enabled):
        with lab.read_db() as db:
            rows = db.execute("select value from agent_settings where key = 'auto_restart'").fetchall()
        self.assertEqual(rows, [("true" if enabled else "false",)])

    def wait_registration(self, lab, engine, since, *, heartbeat_value=None):
        version = "0.9.7" if engine == "hemlock" else "witchgrid-rust-agent/0.1.0"
        url = f"http://127.0.0.1:{lab.agent_port}"

        def first_matching():
            for record in lab.server.registrations[since:]:
                if record.get("agent_url") == url and record.get("agent_version") == version:
                    if heartbeat_value is None or record.get("auto_restart") is heartbeat_value:
                        return record
            return None

        record = deadline(first_matching)
        self.assertEqual(record["node_id"], NODE)
        return record

    def check_handoff(self, hemlock_writes, rust_writes):
        with fixture() as lab:
            self.assertFalse((lab.root / "state/witchgrid-agent.db").exists())
            enabled = True
            phases = (("hemlock", hemlock_writes), ("rust", rust_writes), ("hemlock", ()))
            for engine, writes in phases:
                since = len(lab.server.registrations)
                lab.agent(engine)
                # Assert the first registration from this owner, even if a heartbeat follows.
                boot = self.wait_registration(lab, engine, since)
                self.assertIs(boot["auto_restart"], enabled)
                self.assert_settings(lab, enabled)
                self.assert_stored(lab, enabled)

                for enabled in writes:
                    self.assert_settings(lab, enabled, method="PUT", payload={"auto_restart": enabled})
                    since = len(lab.server.registrations)
                    self.assert_settings(lab, enabled)
                    self.assert_stored(lab, enabled)
                    # A heartbeat sampled before the PUT may still be in flight.
                    self.wait_registration(lab, engine, since, heartbeat_value=enabled)

                owner = lab.owner
                self.assertIsNone(owner.poll(), "owner exited before handoff")
                lab.handoff()
                self.assertIsNotNone(owner.poll(), "owner was not reaped before handoff")
                self.assert_stored(lab, enabled)

    def test_hemlock_disables_rust_enables_and_hemlock_reopens(self):
        self.check_handoff((False,), (True,))

    def test_hemlock_reenables_rust_disables_and_hemlock_reopens(self):
        self.check_handoff((False, True), (False,))


class BootRegistrationRelease(unittest.TestCase):
    def check_boot(self, lab, engine, hostname, restart, public):
        before = len(lab.server.registrations)
        lab.agent(engine, heartbeat_seconds=120)
        self.assertEqual(len(lab.server.registrations), before + 1)
        self.assertEqual(lab.server.envelopes[-1], ("POST", "/register", ["application/json"], True, True))
        record = lab.server.registrations[-1]
        if lab.secret:
            self.assertFalse(lab.secret in repr(record))
        expected = {
            "node_id": NODE, "hostname": hostname,
            "agent_url": f"http://127.0.0.1:{lab.agent_port}",
            "agent_version": "0.9.7" if engine == "hemlock" else "witchgrid-rust-agent/0.1.0",
            "auto_restart": restart, "local_services": [public],
        }
        # Both engines measure the catalog and engine runtime before registering.
        expected.update(models=list, runtime=dict)
        # Both engines probe hardware, unmanaged processes and VRAM at boot.
        expected.update(role=str, hardware=dict,
                        unmanaged_processes=list, service_vram=list, gpu_usage=list)
        self.assertIs(record["auto_restart"], restart)
        self.assertEqual(record, expected)

    def test_boot_envelope_with_enabled_unset_and_empty_secret(self):
        for secret in (secrets.token_hex(24), None, ""):
            with self.subTest(enabled=bool(secret), unset=secret is None), fixture(secret=secret) as lab:
                env = lab.env()
                if secret:
                    env["HOSTNAME"] = "fixture-host"
                    hostname = lab.root / "bin/hostname"
                    hostname.write_text('#!/bin/sh\nprintf "%s\\n" "$HOSTNAME"\n')
                    hostname.chmod(0o700)
                port = available_port()
                lab.declare(port, "private-env-value")
                public = {
                    "name": "fake", "description": "", "program": str(CRATE / "tests/fake_service.py"),
                    "cwd": str(lab.root / "work"), "env_keys": ["DEVICE", "DRAIN"], "port": port,
                    "health_path": "/ready-test", "vram_mb": 0, "startup_timeout_s": 60,
                }
                with mock.patch.object(lab, "env", return_value=env):
                    host = env.get("HOSTNAME", "unknown")
                    self.check_boot(lab, "hemlock", host, True, public)
                    lab.handoff()
                    self.check_boot(lab, "rust", host, True, public)
                    if secret:
                        response, _ = exchange(lab.agent_port, "PUT", "/settings",
                                               {"auto_restart": False}, authorization="Bearer " + secret)
                        self.assertEqual(response.status, 200)
                        for engine in ("hemlock", "rust"):
                            lab.handoff()
                            self.check_boot(lab, engine, host, False, public)

    def test_invalid_bearer_never_falls_back_to_an_anonymous_post(self):
        token = secrets.token_hex(24)
        with fixture(secret=token + "\ninvalid") as lab:
            lab.agent("rust")
            self.assertEqual(lab.call("GET", "/settings")[0], 401)
            self.assertEqual(lab.server.registrations, [])
            self.assertFalse(token.encode() in lab.logs[-1].read_bytes())

    def test_cp_failure_is_nonfatal_and_rust_ignores_redirects_and_response_bodies(self):
        secret = secrets.token_hex(24)
        for engine, status in (("hemlock", 401), ("rust", 401), ("rust", 307)):
            with self.subTest(engine=engine, status=status), fixture(secret=secret) as lab:
                def reply(cp):
                    # Hemlock logs the CP response verbatim. Test a reflected token only on Rust.
                    body = secret.encode() if engine == "rust" else b'{"error":"unauthorized"}'
                    cp.send_response(status)
                    if status == 307:
                        cp.send_header("Location", "/register")
                    cp.send_header("Content-Length", str(len(body)))
                    cp.end_headers()
                    cp.wfile.write(body)

                lab.server.reply = reply
                lab.agent(engine, heartbeat_seconds=120)
                self.assertEqual(lab.call("GET", "/healthz"), (200, {"status": "ok"}))
                self.assertEqual(lab.call("GET", "/settings")[0], 401)
                if engine == "rust":
                    time.sleep(1.1)  # Cross a watchdog tick before any scheduled retry.
                self.assertEqual(len(lab.server.registrations), 1)
                log = lab.logs[-1].read_bytes()
                self.assertFalse(secret.encode() in log)
                self.assertIn(f"CP returned {status}".encode(), log)

    def test_stalled_cp_times_out_before_health_and_does_not_retry(self):
        with fixture(secret=secrets.token_hex(24)) as lab:
            release = threading.Event()
            lab.server.reply = lambda cp: release.wait(6)
            started = time.monotonic()
            try:
                lab.agent("rust")
                self.assertLess(time.monotonic() - started, 5)
                self.assertIn(b"[register] request timed out", lab.logs[-1].read_bytes())
                self.assertEqual(len(lab.server.registrations), 1)
            finally:
                release.set()


class HeartbeatRegistrationRelease(unittest.TestCase):
    def call(self, lab, method, path, payload=None, *, status=200, timeout=4):
        response, body = exchange(lab.agent_port, method, path, payload,
                                  authorization="Bearer " + lab.secret, timeout=timeout)
        self.assertEqual(response.status, status)
        return json.loads(body) if body else None

    def test_periodic_auth_and_next_tick_reads_live_settings_and_declaration(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture(secret=secrets.token_hex(24)) as lab:
                received = Queue()
                release = threading.Event()
                port = available_port()
                lab.declare(port, "private-env-value")

                def reply(cp):
                    received.put((time.monotonic(), lab.server.envelopes[-1], lab.server.registrations[-1]))
                    if len(lab.server.registrations) == 2:
                        release.wait(4)
                    cp.reply_ok()

                lab.server.reply = reply
                try:
                    lab.agent(engine, workload_ports=(port,))
                    boot_at, boot_auth, boot = received.get(timeout=8)
                    first_at, first_auth, first = received.get(timeout=8)
                    self.assertGreaterEqual(first_at - boot_at, 0.9)
                    self.assertEqual(first, boot)
                    self.assertIs(first["auto_restart"], True)

                    path = lab.root / "declarations/fake.json"
                    declaration = json.loads(path.read_text())
                    declaration.update(description="edited live", health_path="/edited-ready")
                    replacement = path.with_suffix(".tmp")
                    replacement.write_text(json.dumps(declaration))
                    replacement.chmod(0o600)
                    replacement.replace(path)
                    self.assertEqual(self.call(lab, "PUT", "/settings", {"auto_restart": False}),
                                     {"auto_restart": False})
                    edited_at = time.monotonic()
                finally:
                    release.set()

                next_at, next_auth, updated = received.get(timeout=8)
                self.assertGreaterEqual(next_at - edited_at, 0.9)
                for envelope in (boot_auth, first_auth, next_auth):
                    self.assertEqual(envelope, ("POST", "/register", ["application/json"], True, True))
                public = {
                    "name": "fake", "description": "", "program": str(CRATE / "tests/fake_service.py"),
                    "cwd": str(lab.root / "work"), "env_keys": ["DEVICE", "DRAIN"], "port": port,
                    "health_path": "/ready-test", "vram_mb": 0, "startup_timeout_s": 60,
                }
                expected = {
                    "node_id": NODE, "hostname": "unknown", "agent_url": f"http://127.0.0.1:{lab.agent_port}",
                    "agent_version": "0.9.7" if engine == "hemlock" else "witchgrid-rust-agent/0.1.0",
                    "auto_restart": True, "local_services": [public],
                }
                # Both engines measure the catalog and engine runtime before registering.
                expected.update(models=list, runtime=dict)
                # Both engines probe hardware, unmanaged processes and VRAM each tick.
                expected.update(role=str, hardware=dict,
                                unmanaged_processes=list, service_vram=list, gpu_usage=list)
                self.assertEqual(boot, expected)
                self.assertEqual(updated, expected | {
                    "auto_restart": False,
                    "local_services": [public | {"description": "edited live", "health_path": "/edited-ready"}],
                })

    def test_cp_transport_outage_and_recovery_preserve_service_ownership(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture(secret=secrets.token_hex(24)) as lab:
                port = available_port()
                lab.declare(port, "outage")
                lab.agent(engine, workload_ports=(port,))
                record = self.call(lab, "POST", "/services", placement(port, []), status=201)
                worker = lab.inspect(port)
                leader_identity = stat(record["pid"])[1:]
                worker_identity = stat(worker["pid"])[1:]
                saved = lab.row(record["id"])
                offline = threading.Event()
                dropped = Queue()
                recovered = threading.Event()

                def reply(cp):
                    if offline.is_set():
                        cp.close_connection = True
                        dropped.put((time.monotonic(), lab.server.envelopes[-1]))
                        return
                    cp.reply_ok()
                    recovered.set()

                def check_ownership():
                    self.assertEqual(lab.call("GET", "/healthz"), (200, {"status": "ok"}))
                    rows = self.call(lab, "GET", "/services")
                    self.assertEqual([(row["id"], row["pid"], row["alive"], row["state"]) for row in rows],
                                     [(record["id"], record["pid"], True, "running")])
                    self.assertEqual(lab.inspect(port), worker)
                    self.assertEqual(stat(record["pid"])[1:], leader_identity)
                    self.assertEqual(stat(worker["pid"])[1:], worker_identity)
                    self.assertEqual(durable_fields(lab.row(record["id"])), durable_fields(saved))
                    self.assertEqual(len(list(lab.markers())), 2)
                    self.assertFalse((lab.root / "work/draining").exists())

                offline.set()
                lab.server.reply = reply
                first_at, first_auth = dropped.get(timeout=8)
                check_ownership()
                second_at, second_auth = dropped.get(timeout=8)
                self.assertGreaterEqual(second_at - first_at, 0.9)
                for envelope in (first_auth, second_auth):
                    self.assertEqual(envelope, ("POST", "/register", ["application/json"], True, True))
                check_ownership()
                offline.clear()
                self.assertTrue(recovered.wait(8), "CP did not receive a recovery registration")
                self.assertEqual(lab.server.envelopes[-1], ("POST", "/register", ["application/json"], True, True))
                self.assertIs(lab.server.registrations[-1]["auto_restart"], True)
                check_ownership()

    def test_rust_stalled_heartbeat_leaves_http_and_supervisor_available(self):
        with fixture(secret=secrets.token_hex(24)) as lab:
            lab.agent("rust")
            entered = threading.Event()
            release = threading.Event()
            recovered = threading.Event()

            def stall(cp):
                entered.set()
                release.wait(6)

            def reply(cp):
                cp.reply_ok()
                recovered.set()

            lab.server.reply = stall
            try:
                self.assertTrue(entered.wait(8), "CP did not receive a heartbeat")
                self.assertEqual(request(lab.agent_port, "GET", "/healthz", timeout=1),
                                 (200, {"status": "ok"}))
                self.assertEqual(self.call(lab, "GET", "/settings", timeout=1), {"auto_restart": True})
                self.assertNotIn(b"[register] request timed out", lab.logs[-1].read_bytes())
                deadline(lambda: b"[register] request timed out" in lab.logs[-1].read_bytes(), limit=4)
                lab.server.reply = reply
            finally:
                release.set()
            self.assertTrue(recovered.wait(8), "CP did not receive the next heartbeat")


# ---- Catalog, capabilities, scan dirs and model delete ----

(GGUF_U8, GGUF_I8, GGUF_U16, GGUF_I16, GGUF_U32, GGUF_I32, GGUF_F32, GGUF_BOOL,
 GGUF_STR, GGUF_ARR, GGUF_U64, GGUF_I64, GGUF_F64) = range(13)


def gguf_string(value):
    value = value.encode() if isinstance(value, str) else value
    return struct.pack("<Q", len(value)) + value


def gguf_kv(key, kind, payload):
    return gguf_string(key) + struct.pack("<I", kind) + payload


def gguf_u32(key, value):
    return gguf_kv(key, GGUF_U32, struct.pack("<I", value & 0xFFFFFFFF))


def gguf_str(key, value):
    return gguf_kv(key, GGUF_STR, gguf_string(value))


def gguf_file(kvs, *, version=3, count=None, tensors=0):
    return b"GGUF" + struct.pack("<IQQ", version, tensors, len(kvs) if count is None else count) + b"".join(kvs)


def llama_kvs(name="Model", arch="llama", extra=()):
    return [
        gguf_str("general.architecture", arch), gguf_u32(arch + ".block_count", 32),
        gguf_u32(arch + ".attention.head_count", 32), gguf_u32(arch + ".attention.head_count_kv", 8),
        gguf_u32(arch + ".embedding_length", 4096), gguf_u32(arch + ".context_length", 8192),
        gguf_str("general.name", name), *extra,
    ]


def ordered(data):
    # Keep each object's member order. String escape spellings are not compared.
    return json.loads(data, object_pairs_hook=lambda pairs: ("object", pairs)) if data else None


def aliases(models):
    return [entry["alias"] for entry in models]


def tree(root):
    return sorted(str(path.relative_to(root)) for path in root.rglob("*")
                  if path.is_file() or path.is_symlink())


FAKE_HELP = """----- common params -----

-h,    --help, --usage                  print usage and exit
-fa,   --flash-attn [on|off|auto]       set Flash Attention use ('on', 'off', 'auto', default: 'auto')
-t,    --threads N                      number of threads
--cpu-strict <0|1>                      use strict CPU placement
-ctk,  --cache-type-k TYPE              KV cache data type for K
--lo-hi lo-hi                           range
-x                                      short only
-1, --numeric  value                    numeric short
\t--tabbed\tTAB\tdesc\twith tabs
--trailing-space   \r
   continuation line text
-- 
---
-ab,-cd, --multi, --multi-alias VAL   multi longs
--mixed Lo-hi desc
--weird -5 desc
--x, -y, --z desc
--comma-val N, desc
--Ünï <ä> ünïcode
--threads M replaced in place
"""


def fake_engine(path, *, help_out=b"", help_err=b"", version_out=b"", version_err=b""):
    """A shell script printing fixed --help/--version text from sidecar files."""
    cat = shutil.which("cat", path="/usr/bin:/bin")
    path.parent.mkdir(parents=True, exist_ok=True)
    for suffix, data in (("help-out", help_out), ("help-err", help_err),
                         ("version-out", version_out), ("version-err", version_err)):
        Path(f"{path}.{suffix}").write_bytes(data.encode() if isinstance(data, str) else data)
    path.write_text(
        "#!/bin/sh\n"
        f'case "$1" in\n'
        f'--help) {cat} -- "$0.help-out"; {cat} -- "$0.help-err" >&2; exit 3;;\n'
        f'--version) {cat} -- "$0.version-out"; {cat} -- "$0.version-err" >&2;;\n'
        "esac\n")
    path.chmod(0o700)


class CatalogTestCase(unittest.TestCase):
    @staticmethod
    def stage_catalog(lab):
        """Synthetic GGUFs in the canonical dir and one extra dir, plus find on PATH."""
        (lab.root / "bin/find").symlink_to(shutil.which("find", path="/usr/bin:/bin"))
        canonical, extra = lab.root / "models", lab.root / "extra"
        extra.mkdir(mode=0o700)
        valid = gguf_file(llama_kvs())
        files = {
            "models/Mahou-1.5.Q5_K_M.gguf": gguf_file(llama_kvs("Mahou", extra=[
                gguf_str("general.source.url", "https://example.invalid/mahou")])),
            # Alias collisions: canonical before extra, first find result within a root.
            "models/shared.gguf": gguf_file(llama_kvs("canonical copy")),
            "extra/shared.gguf": gguf_file(llama_kvs("extra copy")),
            "extra/sub/SHARED.gguf": gguf_file(llama_kvs("nested copy")),
            "extra/only-extra.gguf": gguf_file(llama_kvs("extra", arch="qwen2")),
            # Corrupt, unsupported and hostile files are skipped.
            "models/corrupt.gguf": valid[:37],
            "models/v2.gguf": gguf_file(llama_kvs(), version=2),
            "models/no-arch.gguf": gguf_file([gguf_u32("llama.block_count", 1)]),
            "models/hostile-kv-count.gguf": gguf_file(llama_kvs(), count=(1 << 20) + 1),
            "models/hostile-string.gguf": gguf_file([], count=1) + struct.pack("<Q", 1 << 40) + b"x" * 16,
            "models/hostile-array.gguf": gguf_file(llama_kvs(extra=[gguf_kv(
                "tokenizer.ggml.tokens", GGUF_ARR, struct.pack("<IQ", GGUF_U8, 1 << 30))])),
            # Value shapes: zero-extended ints, wrapping u64, f32 as null, bool as 1.
            "models/scalars.gguf": gguf_file([
                gguf_str("general.architecture", "t"), gguf_kv("t.block_count", GGUF_U8, b"\x20"),
                gguf_kv("t.attention.head_count", GGUF_I8, b"\xff"),
                gguf_kv("t.embedding_length", GGUF_STR, gguf_string("4096")),
                gguf_kv("t.context_length", GGUF_F32, b"\0\0\x80\x3f"),
                gguf_kv("general.name", GGUF_BOOL, b"\x01"),
                gguf_kv("general.source.url", GGUF_U64, b"\xff" * 8),
                gguf_kv("tokenizer.ggml.tokens", GGUF_ARR,
                        struct.pack("<IQ", GGUF_STR, 2) + gguf_string("a") + gguf_string("bb")),
            ]),
            # A discarded value cut short at EOF is listed: v0.9.7 fails only
            # when a missing byte is indexed (f32/f64 values, array bodies and
            # array string bodies are read and discarded).
            "models/trailing-f32.gguf": gguf_file(llama_kvs("tf32", extra=[
                gguf_kv("llama.rope.freq_base", GGUF_F32, b"\0\0")])),
            "models/trailing-f64.gguf": gguf_file(llama_kvs("tf64", extra=[
                gguf_kv("llama.rope.freq_base", GGUF_F64, b"")])),
            "models/trailing-array.gguf": gguf_file(llama_kvs("tarr", extra=[gguf_kv(
                "tokenizer.ggml.scores", GGUF_ARR, struct.pack("<IQ", GGUF_U32, 40) + b"\0" * 8)])),
            "models/trailing-array-string.gguf": gguf_file(llama_kvs("tstr", extra=[gguf_kv(
                "tokenizer.ggml.tokens", GGUF_ARR, struct.pack("<IQQ", GGUF_STR, 1, 9) + b"ab")])),
            # ...but an indexed short read is not: an integer scalar, or any
            # key after a short discard.
            "models/trailing-u32.gguf": gguf_file(llama_kvs(extra=[
                gguf_kv("llama.x", GGUF_U32, b"\1\2")])),
            "models/after-short.gguf": gguf_file(llama_kvs(extra=[gguf_kv(
                "tokenizer.ggml.scores", GGUF_ARR, struct.pack("<IQ", GGUF_U32, 40) + b"\0" * 8)]),
                count=9),
            # Latin-1 decoding, dropped NULs, and the 256-character rule.
            "models/latin1.gguf": gguf_file(llama_kvs(b"Caf\xc3\xa9\0 \xff", extra=[
                gguf_str("general.source.url", "u" * 257), gguf_str("general.source_url", "fallback")])),
            # Non-GGUF names, hidden paths and directories are never parsed.
            "models/notes.txt": valid,
            "models/upper.GGUF": valid,
            "models/.cache/hidden.gguf": valid,
            "models/.dot.gguf": valid,
        }
        for name, data in files.items():
            path = lab.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        (canonical / "directory.gguf").mkdir()
        with (canonical / "sparse.gguf").open("wb") as sparse:
            sparse.write(valid)
            sparse.truncate(3 * 1048576 + 524288)
        (canonical / "linked.gguf").symlink_to(canonical / "Mahou-1.5.Q5_K_M.gguf")
        (canonical / "dangling.gguf").symlink_to(canonical / "missing")
        return canonical, extra

    def boot(self, lab, engine, *, heartbeat_seconds=120, **env):
        with mock.patch.object(lab, "env", return_value=lab.env() | env):
            lab.agent(engine, heartbeat_seconds=heartbeat_seconds)

    def raw(self, lab, method, path, body=None, *, auth=None):
        response, data = exchange(lab.agent_port, method, path, body, authorization=auth)
        self.assertEqual(response.getheader("Content-Type"), "application/json")
        return response.status, ordered(data)

    @staticmethod
    def live(lab, *keys):
        with lab.read_db() as db:
            rows = dict(db.execute("select key, value from agent_settings").fetchall())
        return {key: ordered(rows[key]) if key in rows else None for key in keys}


class CatalogRelease(CatalogTestCase):
    def test_models_and_rescan_over_canonical_and_extra(self):
        with fixture() as lab:
            canonical, extra = self.stage_catalog(lab)
            seen = {}
            for engine in ("hemlock", "rust"):
                self.boot(lab, engine, WITCHGRID_MODEL_DIRS_EXTRA=f" {extra} :")
                plain = lab.call("GET", "/models")
                steps = [self.raw(lab, "GET", "/models")]
                late = extra / "late.gguf"
                late.write_bytes(gguf_file(llama_kvs("late")))
                steps.append(self.raw(lab, "POST", "/rescan", b"{"))  # The body is ignored.
                steps.append(self.raw(lab, "GET", "/models"))
                steps.append(self.live(lab, "live:models", "live:scan_dirs"))
                late.unlink()
                steps.append(self.raw(lab, "POST", "/rescan"))
                lab.handoff()
                seen[engine] = steps

                self.assertEqual(plain[0], 200)
                models = {entry["alias"]: entry for entry in plain[1]}
                self.assertEqual(models["shared"]["path"], str(canonical / "shared.gguf"))
                self.assertEqual(models["sparse"]["size_mb"], 3)
                self.assertEqual(models["linked"]["general_name"], "Mahou")
                self.assertEqual(models["mahou-1.5.q5_k_m"]["source_url"], "https://example.invalid/mahou")
                self.assertEqual(models["latin1"]["general_name"], "CafÃ© ÿ")
                self.assertEqual(models["latin1"]["source_url"], "fallback")
                self.assertEqual(
                    {key: models["scalars"][key] for key in
                     ("n_layers", "n_heads", "n_kv_heads", "embedding_length", "claimed_context",
                      "general_name", "source_url")},
                    {"n_layers": 32, "n_heads": 255, "n_kv_heads": 255, "embedding_length": "4096",
                     "claimed_context": 0, "general_name": 1, "source_url": -1})
                self.assertEqual(sorted(models), sorted([
                    "mahou-1.5.q5_k_m", "shared", "only-extra", "scalars", "latin1", "sparse", "linked",
                    "trailing-f32", "trailing-f64", "trailing-array", "trailing-array-string"]))
                self.assertEqual(models["trailing-array-string"]["general_name"], "tstr")
                self.assertEqual(steps[1], (200, ("object", [("count", 12)])))
            self.assertEqual(seen["rust"], seen["hemlock"])


class ScanDirsRelease(CatalogTestCase):
    def test_get_and_post_valid_and_invalid_inputs(self):
        with fixture() as lab:
            canonical, extra = self.stage_catalog(lab)
            missing = f"{lab.root}/missing"
            bodies = [
                b"", b"{", b"null", b"[]", b"5", b'"x"', {}, {"extra": None}, {"extra": []},
                {"extra": ["rel"]}, {"extra": [f"{missing}/../b"]}, {"extra": [f"{missing}/.."]},
                {"extra": ["../a"]}, {"extra": [".."]}, {"extra": [42]}, {"extra": [None]},
                {"extra": [1.5]}, {"extra": [True]}, {"extra": [1e300]}, {"extra": [{"a": 1}]},
                {"extra": [[1, "x"]]}, {"extra": "/abc"}, {"extra": {"x": 1}}, {"extra": 5},
                {"extra": True}, {"extra": [f"{missing}-1", "rel"]},
                ('{"extra":{"a":"%s-a","a":"%s-b"}}' % (missing, missing)).encode(),
                ('{"extra":["%s-first"],"extra":["%s-second"]}' % (missing, missing)).encode(),
                ('{"extra\\u0000x":["%s-nul"]}' % missing).encode(),
                {"extra": {}}, {"extra": ""},
                {"extra": [f"{missing}/..a/b..", "", "  ", f"\t{missing}-tab\n"]},
                {"extra": [f"{extra}/", str(extra)]},
                {"extra": [str(extra)], "ignored": 1},
            ]
            seen = {}
            for engine in ("hemlock", "rust"):
                self.boot(lab, engine)
                results = [self.raw(lab, "GET", "/scan-dirs")]
                for body in bodies:
                    results.append(self.raw(lab, "POST", "/scan-dirs", body))
                    results.append(self.raw(lab, "GET", "/scan-dirs"))
                results.append(self.live(lab, "scan_dirs_extra", "live:scan_dirs"))
                lab.handoff()
                # Start the next engine from the same empty override.
                with contextlib.closing(sqlite3.connect(lab.root / "state/witchgrid-agent.db")) as db, db:
                    db.execute("delete from agent_settings where key = 'scan_dirs_extra'")
                seen[engine] = results
            self.assertEqual(seen["rust"], seen["hemlock"])
            # 11 = the 7 original runnable fixtures + the 4 trailing-* fixtures cf6e131 added to
            # stage_catalog (CatalogRelease counts 12 with late.gguf); v0.9.7 reports the same.
            expected = ("object", [("canonical", str(canonical)), ("extra", [str(extra)]), ("count", 11)])
            self.assertEqual(seen["rust"][-3], (200, expected))

    def test_scan_dirs_extra_survives_sequential_handoffs(self):
        with fixture() as lab:
            canonical, extra = self.stage_catalog(lab)
            second = lab.root / "second"
            second.mkdir()
            (second / "second-only.gguf").write_bytes(gguf_file(llama_kvs("second")))
            self.boot(lab, "hemlock")
            self.assertNotIn("only-extra", aliases(lab.call("GET", "/models")[1]))
            self.assertEqual(lab.call("POST", "/scan-dirs", {"extra": [str(extra)]})[0], 200)
            hemlock_models = lab.call("GET", "/models")
            self.assertIn("only-extra", aliases(hemlock_models[1]))
            lab.handoff()

            self.boot(lab, "rust")
            self.assertEqual(lab.call("GET", "/scan-dirs"),
                             (200, {"canonical": str(canonical), "extra": [str(extra)]}))
            self.assertEqual(lab.call("GET", "/models"), hemlock_models)
            self.assertEqual(lab.call("POST", "/scan-dirs", {"extra": [str(second), str(extra)]})[0], 200)
            rust_models = lab.call("GET", "/models")
            self.assertIn("second-only", aliases(rust_models[1]))
            saved = self.live(lab, "scan_dirs_extra")
            lab.handoff()

            self.boot(lab, "hemlock")
            self.assertEqual(lab.call("GET", "/scan-dirs"),
                             (200, {"canonical": str(canonical), "extra": [str(second), str(extra)]}))
            self.assertEqual(lab.call("GET", "/models"), rust_models)
            self.assertEqual(self.live(lab, "scan_dirs_extra"), saved)
            lab.handoff()

            # A persisted override replaces the environment's list on both engines.
            for engine in ("rust", "hemlock"):
                self.boot(lab, engine, WITCHGRID_MODEL_DIRS_EXTRA=f"{lab.root}/ignored")
                self.assertEqual(lab.call("GET", "/scan-dirs")[1]["extra"], [str(second), str(extra)])
                lab.handoff()


class ModelDeleteRelease(CatalogTestCase):
    def stage_delete(self, lab):
        canonical, extra = self.stage_catalog(lab)
        outside = lab.root / "outside"
        outside.mkdir()
        (outside / "target.gguf").write_bytes(gguf_file(llama_kvs("outside target")))
        (canonical / "target-link.gguf").symlink_to(outside / "target.gguf")
        (canonical / "delete-me.gguf").write_bytes(gguf_file(llama_kvs("delete me")))
        (extra / "delete-extra.gguf").write_bytes(gguf_file(llama_kvs("delete extra")))
        return canonical, extra, outside

    def test_outcome_classes(self):
        seen = {}
        for engine in ("hemlock", "rust"):
            with fixture() as lab:
                canonical, extra, outside = self.stage_delete(lab)
                self.boot(lab, engine, WITCHGRID_MODEL_DIRS_EXTRA=str(extra))
                cases = [
                    b"", b"{", b"null", {}, {"path": None}, {"path": ""}, {"path": 5}, {"path": True},
                    {"path": ["x.gguf"]}, {"path": {"a": 1}},
                    {"path": f"{canonical}/notes.txt"},                   # not a .gguf
                    {"path": f"{canonical}/../outside/target.gguf"},      # traversal
                    {"path": "../x.gguf"},
                    {"path": f"{outside}/target.gguf"},                   # outside every root
                    {"path": f"{canonical}-evil/x.gguf"},                 # prefix without boundary
                    {"path": "rel/x.gguf"}, {"path": ".gguf"},
                    {"path": f"{canonical}/missing.gguf"},                # missing
                    {"path": f"{canonical}/dangling.gguf"},               # dangling link is missing
                    ('{"path":"%s/missing.gguf","path":5}' % canonical).encode(),
                    {"path": f"{canonical}/target-link.gguf"},            # unlinks the link only
                    {"path": f"{canonical}//delete-me.gguf"},             # canonical
                    {"path": f"{extra}/delete-extra.gguf"},               # extra
                ]
                results = [self.raw(lab, "POST", "/models/delete", body) for body in cases]
                results.append(self.raw(lab, "GET", "/models"))
                lab.handoff()
                results.append(tree(lab.root / "models") + tree(lab.root / "extra") + tree(lab.root / "outside"))
                self.assertTrue((outside / "target.gguf").is_file())
                self.assertFalse(os.path.lexists(canonical / "target-link.gguf"))
                self.assertFalse((canonical / "delete-me.gguf").exists())
                self.assertFalse((extra / "delete-extra.gguf").exists())
                # Paths in the GET /models listing differ only by the private lab root.
                seen[engine] = json.loads(json.dumps(results).replace(str(lab.root), "LAB"))
        self.assertEqual(seen["rust"], seen["hemlock"])
        statuses = [status for status, _ in seen["rust"][:-2]]
        self.assertEqual(statuses, [500, 500, 400, 400, 400, 400, 500, 500, 500, 500, 400, 400, 400,
                                    403, 403, 403, 403, 404, 404, 404, 200, 200, 200])

    def test_rust_refuses_directory_escapes_and_reports_removal_failures(self):
        # Intentional differences from v0.9.7, asserted on both engines.
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                canonical, extra, outside = self.stage_delete(lab)
                (canonical / "escape").symlink_to(outside)
                self.boot(lab, engine)
                status, _ = self.raw(lab, "POST", "/models/delete", {"path": f"{canonical}/escape/target.gguf"})
                if engine == "hemlock":
                    # The release checks only the path string and deletes through the link.
                    self.assertEqual(status, 200)
                    self.assertFalse((outside / "target.gguf").exists())
                else:
                    self.assertEqual(status, 403)
                    self.assertEqual(lab.call("POST", "/models/delete",
                                              {"path": f"{canonical}/escape/target.gguf"})[1],
                                     {"error": "path is not under a scan dir"})
                    self.assertTrue((outside / "target.gguf").is_file())
                body = {"path": f"{canonical}/directory.gguf"}
                if engine == "hemlock":
                    # Any removal failure ends the release process.
                    with self.assertRaises((http.client.HTTPException, ConnectionError)):
                        exchange(lab.agent_port, "POST", "/models/delete", body)
                    self.assertNotEqual(lab.owner.wait(timeout=4), 0)
                else:
                    status, reply = lab.call("POST", "/models/delete", body)
                    self.assertEqual((status, reply), (500, {"error": "delete failed: Is a directory (os error 21)"}))
                    self.assertEqual(lab.call("GET", "/healthz"), (200, {"status": "ok"}))
                self.assertTrue((canonical / "directory.gguf").is_dir())

    def test_writes_and_reads_require_authentication(self):
        secret = secrets.token_hex(24)
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture(secret=secret) as lab:
                canonical, extra, outside = self.stage_delete(lab)
                self.boot(lab, engine)
                target = canonical / "delete-me.gguf"
                for method, path, body in (
                    ("POST", "/models/delete", {"path": str(target)}),
                    ("POST", "/scan-dirs", {"extra": [str(extra)]}),
                    ("POST", "/rescan", None),
                    ("GET", "/models", None), ("GET", "/capabilities", None), ("GET", "/scan-dirs", None),
                ):
                    for auth in (None, "Bearer wrong"):
                        self.assertEqual(self.raw(lab, method, path, body, auth=auth),
                                         (401, ordered(b'{"error":"unauthorized"}')))
                self.assertTrue(target.is_file())
                status, reply = self.raw(lab, "GET", "/scan-dirs", auth="Bearer " + secret)
                self.assertEqual((status, reply[1][1]), (200, ("extra", [])))
                status, reply = self.raw(lab, "POST", "/models/delete",
                                         {"path": str(target), "_auth_token": secret})
                self.assertEqual(status, 200)
                self.assertFalse(target.exists())


class CapabilitiesRelease(CatalogTestCase):
    maxDiff = None
    def stage_engines(self, lab, variant):
        home = lab.root / "home"
        if variant == "path":
            fake_engine(lab.root / "bin/llama-server", help_out=FAKE_HELP,
                        help_err="ggml_cuda_init: noise\n--from-stderr N  stderr flag\n",
                        version_err="noise\nversion: 8635 (e15efe007)\nbuilt with GNU 11.4.0 for Linux x86_64\n")
            fake_engine(lab.root / "bin/sd-server",
                        help_out="--steps N  number of steps\n-p, --prompt [PROMPT] the prompt\n")
            whisper = home / ".witchgrid/whisper-server/v1/build/bin/whisper-server"
            whisper.parent.mkdir(parents=True)
            whisper.write_text("")
            (home / ".witchgrid/whisper-server/current").symlink_to(home / ".witchgrid/whisper-server/v1")
        elif variant == "installed":
            # A managed install wins over PATH; output stops at NUL; CRLF is stripped.
            fake_engine(home / ".witchgrid/llama-server/current/llama-b1/llama-server",
                        help_out=b"--a A\n\0--hidden-after-nul x\n", help_err="--err-flag desc\r\n",
                        version_out="  version:   b1   \nbuilt with\nversion: 2 (x\nversion: 3 x) (h)\n")
            fake_engine(lab.root / "bin/llama-server", help_out="--never-used N\n")
            (home / ".witchgrid/piper/current/sub/bin/piper").mkdir(parents=True)
            (home / ".witchgrid/sd-server/current").mkdir(parents=True)
        # "missing": no engine binary anywhere.

    def test_fake_engines_on_path_installed_and_missing(self):
        for variant in ("path", "installed", "missing"):
            with self.subTest(variant=variant), fixture() as lab:
                self.stage_engines(lab, variant)
                lab.declare(available_port(), "capabilities")
                lab.server.raw_capture = []
                seen = {}
                for engine in ("hemlock", "rust"):
                    del lab.server.raw_capture[:]
                    self.boot(lab, engine)
                    seen[engine] = [
                        self.raw(lab, "GET", "/capabilities"),
                        self.live(lab, "live:caps", "live:runtime"),
                        lab.server.raw_capture[0]["runtime"],
                    ]
                    lab.handoff()
                self.assertEqual(seen["rust"], seen["hemlock"])
                self.assertEqual(seen["rust"][0][0], 200)
                names = [name for name, _ in seen["rust"][0][1][1]]
                self.assertEqual(names, ["llama-server", "sd-server", "whisper-server", "piper", "local"])
                runtime = seen["rust"][2]
                if variant == "path":
                    self.assertEqual(runtime, {"llama_server": {
                        "binary": "llama-server", "version": "8635", "build_hash": "e15efe007",
                        "built": "GNU 11.4.0 for Linux x86_64"}})
                elif variant == "installed":
                    self.assertEqual(runtime["llama_server"]["version"], "3 x)")
                    self.assertTrue(runtime["llama_server"]["binary"].endswith("/current/llama-b1/llama-server"))
                else:
                    self.assertEqual(runtime, {})


class CatalogRegistrationRelease(CatalogTestCase):
    def test_boot_and_heartbeat_payloads_carry_catalog_and_runtime(self):
        with fixture() as lab:
            canonical, extra = self.stage_catalog(lab)
            CapabilitiesRelease.stage_engines(self, lab, "path")
            lab.server.raw_capture = []
            seen = {}
            for engine in ("hemlock", "rust"):
                captured = lab.server.raw_capture
                del captured[:]
                self.boot(lab, engine, heartbeat_seconds=1, WITCHGRID_MODEL_DIRS_EXTRA=str(extra))
                deadline(lambda: len(captured) >= 2)
                boot, heartbeat = captured[0], captured[1]
                self.assertEqual(boot["models"], lab.call("GET", "/models")[1])
                late = extra / "late.gguf"
                late.write_bytes(gguf_file(llama_kvs("late")))
                self.assertEqual(lab.call("POST", "/rescan")[0], 200)
                after = len(captured)
                refreshed = deadline(lambda: next((c for c in captured[after:] if "late" in aliases(c["models"])), None))
                late.unlink()
                lab.handoff()
                seen[engine] = [boot, heartbeat, refreshed]
                self.assertEqual(heartbeat, boot)
                self.assertEqual(boot["runtime"]["llama_server"]["version"], "8635")
            # Registration bodies compare as parsed JSON: Rust builds the payload
            # as a sorted map, and the CP reads members by name.
            self.assertEqual(seen["rust"], seen["hemlock"])


class TransferTestCase(CatalogTestCase):
    maxDiff = None

    @staticmethod
    def stage_find(lab):
        (lab.root / "bin/find").symlink_to(shutil.which("find", path="/usr/bin:/bin"))

    @staticmethod
    def stage_model(lab, name="m.gguf", pad=3 * 1048576 + 17):
        data = gguf_file(llama_kvs("served")) + bytes(range(256)) * (pad // 256) + b"\x07" * (pad % 256)
        (lab.root / "models" / name).write_bytes(data)
        return data

    @staticmethod
    def stage_hf(lab):
        """A fake `hf` on the agent's private PATH. Never a real client."""
        (lab.root / "seed.gguf").write_bytes(gguf_file(llama_kvs("from hf")))
        hf = lab.root / "bin/hf"
        hf.write_text(FAKE_HF)
        hf.chmod(0o700)

    @staticmethod
    def auth(lab):
        return "Bearer " + lab.secret if lab.secret else None

    def transfers(self, lab):
        response, data = exchange(lab.agent_port, "GET", "/models/transfers", authorization=self.auth(lab))
        self.assertEqual((response.status, response.getheader("Content-Type")), (200, "application/json"))
        rows = json.loads(data)
        # Same SQL order on both engines; ties within one second are unordered.
        self.assertEqual([r["started_at"] for r in rows], sorted((r["started_at"] for r in rows), reverse=True))
        return rows

    def pull(self, lab, body):
        response, data = exchange(lab.agent_port, "POST", "/models/pull", body, authorization=self.auth(lab))
        return response.status, json.loads(data)

    def settle(self, lab, transfer_id):
        def done():
            row = next((r for r in self.transfers(lab) if r["id"] == transfer_id), None)
            return row if row and row["status"] in ("complete", "error") else None
        return deadline(done)

    @staticmethod
    def normal(value, *labs):
        """Normalize only nondeterministic fields: transfer IDs (random), SQLite
        timestamps (wall clock), loopback ports and private lab roots."""
        def walk(item):
            if isinstance(item, dict):
                out = {}
                for key, child in item.items():
                    if key in ("id", "transfer_id") and isinstance(child, str):
                        out[key] = "ID" if re.fullmatch(r"[0-9A-F]{16}", child) else child
                    elif key in ("started_at", "completed_at") and child is not None:
                        out[key] = "TS" if re.fullmatch(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d", child) else child
                    else:
                        out[key] = walk(child)
                return out
            if isinstance(item, (list, tuple)):
                return [walk(child) for child in item]
            if isinstance(item, str):
                for index, lab in enumerate(labs):
                    item = item.replace(str(lab.root), f"LAB{index}")
                return re.sub(r"127\.0\.0\.1:\d+", "127.0.0.1:PORT", item)
            return item
        return walk(value)

    @staticmethod
    def by_alias(rows):
        return sorted(rows, key=lambda r: (r["alias"], r.get("source_url") or "", r.get("hf_file") or ""))


class PullValidationRelease(TransferTestCase):
    BODIES = [
        b"", b"{", b"null", b"[]", b"5", b'"x"', b"[1]", {}, {"alias": "a"}, {"source": {}},
        {"alias": None, "source": {"kind": "peer"}}, {"alias": 5, "source": {}}, {"alias": True, "source": {}},
        {"alias": ["a"], "source": {}}, {"alias": [], "source": {}}, {"alias": ["/"], "source": {}},
        {"alias": "a", "source": "str"}, {"alias": "a", "source": 5}, {"alias": "a", "source": []},
        {"alias": "../x", "source": "str"},
        {"alias": "a", "source": {}}, {"alias": "a", "source": {"kind": None}}, {"alias": "a", "source": {"kind": 5}},
        {"alias": "a", "source": {"kind": {"x": 1}}}, {"alias": "a", "source": {"kind": "Peer"}},
        {"alias": "a", "source": {"kind": ["peer"]}},
        {"alias": "../x", "source": {"kind": "peer"}}, {"alias": "-x", "source": {}}, {"alias": "a/b", "source": {}},
        {"alias": "", "source": {}}, {"alias": "a" * 129, "source": {}}, {"alias": "é", "source": {}},
        {"alias": "a.b", "source": {"kind": "peer"}},
        {"alias": "a", "source": {"kind": "peer", "url": 5}}, {"alias": "a", "source": {"kind": "peer", "url": True}},
        {"alias": "a", "source": {"kind": "peer", "url": {}}}, {"alias": "a", "source": {"kind": "peer", "url": []}},
        {"alias": "a", "source": {"kind": "peer", "url": ["http://127.0.0.1/"]}},
        {"alias": "a", "source": {"kind": "peer", "url": ["http://"]}},
        {"alias": "a", "source": {"kind": "peer", "url": ["http://", " "]}},
        *({"alias": "a", "source": {"kind": "peer", "url": url}} for url in (
            "ftp://127.0.0.1/", "HTTP://127.0.0.1/", "file:///etc/passwd", "http://8.8.8.8/",
            "http://169.254.169.254/", "http://127.0.0.1 /", "http://127.0.0.1/\r\n", "http://1.2.3/",
            "http://127.0.0.256/", "http:///x", "http://", "http://..../", "http://10..1.1/", "http://010.0.0.1/",
            "http://10.0.0.08/", "http://10.0.0.0400/", "http://172.32.0.1/", "http://0.0.0.0/",
            "http://127.4294967297.0.1/", "http://" + "1" * 2041)),
        {"alias": "a", "source": {"kind": "huggingface"}}, {"alias": "a", "source": {"kind": "huggingface", "repo": "o/r"}},
        {"alias": "a", "source": {"kind": "huggingface", "file": "f"}},
        {"alias": "a", "source": {"kind": "huggingface", "repo": 5, "file": "f"}},
        {"alias": "a", "source": {"kind": "huggingface", "repo": ["o"], "file": "f"}},
        {"alias": "a", "source": {"kind": "huggingface", "repo": "-o", "file": {}}},
        {"alias": "a", "source": {"kind": "huggingface", "repo": "o", "file": {}}},
        {"alias": "a", "source": {"kind": "huggingface", "repo": "o", "file": []}},
        {"alias": "a", "source": {"kind": "huggingface", "repo": "o/r", "file": "../f"}},
        {"alias": "a", "source": {"kind": "huggingface", "repo": "o r", "file": "f"}},
        {"alias": "a", "source": {"kind": "huggingface", "repo": "o", "file": "--local-dir"}},
        b'{"alias":"a","alias":"../b","source":{"kind":"x"}}',
        b'{"alias\\u0000z":"a","source":{"kind":"x"}}',
    ]
    # Accepted on both engines; each fails fast against a closed loopback port.
    ACCEPTED = [
        ("closed", "http://127.0.0.1:{closed}/models/m/blob"),
        ("octal", "http://127.0.0.01:{closed}/models/m/blob"),
        ("octal2", "http://127.0.0.00000000000000000000001:{closed}/"),
        ("query", "http://127.0.0.1:{closed}?x"),
    ]
    # Intentional difference: the authority actually contacted must be LAN
    # with no userinfo. v0.9.7 accepts these (202) and then fetches.
    RUST_REFUSED = ["http://user@8.8.8.8/", "http://10.0.0.1@8.8.8.8/", "http://8.8.8.8?x=/",
                    "http://user:pw@127.0.0.1:{closed}/"]

    def test_validation_error_classes_and_rows(self):
        closed = available_port()
        seen = {}
        for engine in ("hemlock", "rust"):
            with fixture() as lab:
                self.boot(lab, engine)
                results = [self.pull(lab, body) for body in self.BODIES]
                for alias, url in self.ACCEPTED:
                    status, reply = self.pull(lab, {"alias": alias, "source": {"kind": "peer", "url": url.format(closed=closed)}})
                    self.assertEqual(status, 202)
                    self.settle(lab, reply["transfer_id"])
                    results.append((status, reply))
                refused = [self.pull(lab, {"alias": "r", "source": {"kind": "peer", "url": url.format(closed=closed)}})[0]
                           for url in self.RUST_REFUSED]
                self.assertEqual(refused, [202] * 4 if engine == "hemlock" else [400] * 4)
                # Both accept https; a refused connect fails identically before any
                # TLS (HttpsPeerPullRelease covers the TLS cases).
                status, reply = self.pull(lab, {"alias": "tls", "source": {
                    "kind": "peer", "url": f"https://127.0.0.1:{closed}/x"}})
                self.assertEqual(status, 202)
                self.assertEqual(self.settle(lab, reply["transfer_id"])["error"],
                                 "Streaming HTTP connection failed or timed out")
                rows = [r for r in self.transfers(lab) if r["alias"] not in ("r", "tls")]
                lab.handoff()
                results.append(self.by_alias(rows))
                self.assertFalse(list((lab.root / "models").glob("*.partial")))
                seen[engine] = self.normal(results, lab)
        for index, (hemlock, rust) in enumerate(zip(seen["hemlock"], seen["rust"])):
            body = self.BODIES[index] if index < len(self.BODIES) else index
            self.assertEqual(rust, hemlock, f"case {body!r}")
        statuses = [status for status, _ in seen["rust"][:len(self.BODIES)]]
        self.assertEqual((statuses.count(500), statuses.count(202)), (17, 0))
        self.assertEqual({r["alias"]: r["error"] for r in seen["rust"][-1]},
                         dict.fromkeys(("closed", "octal", "octal2", "query"),
                                       "Streaming HTTP connection failed or timed out"))


class ModelsPrefixDispatchRelease(TransferTestCase):
    def test_exact_then_prefix_targets_and_query_credential(self):
        secret = secrets.token_hex(24)
        digest = hashlib.sha256(secret.encode()).hexdigest()
        seen = {}
        for engine in ("hemlock", "rust"):
            with fixture(secret=secret) as lab:
                self.stage_find(lab)
                data = self.stage_model(lab, pad=200000)
                self.boot(lab, engine)
                results = []
                for method, target in (
                    ("GET", "/models/m/blob"), ("GET", "/models/m/blob?token=" + digest),
                    ("GET", "/models/m/blob?a=1&token=" + digest), ("GET", "/models/m/blob?token=" + secret),
                    ("GET", "/models/m/blob?token=" + digest.upper()), ("GET", "/models/m/blob?token="),
                    ("GET", "/models/nope/blob?token=" + digest), ("GET", "/models//blob?token=" + digest),
                    ("GET", "/models/m?token=" + digest), ("GET", "/models/m/blobs?token=" + digest),
                    ("GET", "/models/m/blob/?token=" + digest), ("GET", "/models/?token=" + digest),
                    ("GET", "/models/transfers?token=" + digest), ("GET", "/models/transfers?x"),
                    ("GET", "/models/delete"), ("GET", "/models/pull?token=" + digest),
                    ("GET", "/models/transfers"), ("GET", "/models?token=" + digest),
                    ("GET", "/services?token=" + digest), ("HEAD", "/models/m/blob"),
                    ("POST", "/models/m/blob"), ("POST", "/models/pull?x"), ("POST", "/models/transfers"),
                    ("PUT", "/models/pull"), ("POST", "/models/delete?x"),
                ):
                    for auth in (None, "Bearer " + secret):
                        response, body = exchange(lab.agent_port, method, target, b"{}" if method != "GET" else None,
                                                  authorization=auth)
                        headers = {k.lower(): v for k, v in response.getheaders() if k.lower() != "date"}
                        fields = response.getheaders()
                        blob = response.status == 200 and target.startswith("/models/m/blob")
                        if blob:
                            self.assertEqual(body, data)
                            # Framing checked here; the compared view carries a stand-in body.
                            self.assertEqual(headers.get("content-length"), str(len(data)))
                            body = b"BLOB"
                            fields = [(k, v) for k, v in fields if k.lower() != "content-length"]
                        shown = target.replace(digest, "DIGEST").replace(secret, "SECRET")
                        view = HttpResponse(response.status, fields, body, head_request=method == "HEAD",
                                            what=f"{engine} {method} {shown} auth={auth is not None}")
                        results.append(((method, shown, auth is not None), view, headers))
                lab.handoff()
                seen[engine] = results
        self.assertEqual([r[0] for r in seen["rust"]], [r[0] for r in seen["hemlock"]])
        for hemlock, rust in zip(seen["hemlock"], seen["rust"]):
            # Error text kept: it is what tells a route miss from a lookup miss.
            assert_semantically_equal(hemlock[1], rust[1], compare_error_text=True, msg=str(hemlock[0]))
        blob = next(r for r in seen["rust"] if r[1].status == 200 and r[1].body == b"BLOB")
        self.assertEqual(blob[2], {"content-type": "application/octet-stream", "x-witchgrid-alias": "m",
                                   "content-length": str(len(data)), "connection": "close"})


class PeerPullRelease(TransferTestCase):
    def run_pair(self, source_engine, puller_engine, secret):
        with fixture(secret=secret) as source, fixture(secret=secret) as puller:
            self.stage_find(source)
            self.stage_find(puller)
            data = self.stage_model(source)
            self.boot(source, source_engine)
            puller.server.raw_capture = []
            self.boot(puller, puller_engine, heartbeat_seconds=1)
            url = f"http://127.0.0.1:{source.agent_port}/models/m/blob"
            status, reply = self.pull(puller, {"alias": "pulled", "source": {"kind": "peer", "url": url}})
            self.assertEqual(status, 202)
            self.assertEqual(reply["target_path"], str(puller.root / "models/pulled.gguf"))
            row = self.settle(puller, reply["transfer_id"])
            missing = self.settle(puller, self.pull(puller, {"alias": "missing", "source": {
                "kind": "peer", "url": f"http://127.0.0.1:{source.agent_port}/models/zz/blob"}})[1]["transfer_id"])
            self.assertEqual((puller.root / "models/pulled.gguf").read_bytes(), data)
            models = aliases(puller.call("GET", "/models")[1]) if not secret else aliases(json.loads(
                exchange(puller.agent_port, "GET", "/models", authorization=self.auth(puller))[1]))
            captured = puller.server.raw_capture
            beat = deadline(lambda: next((c for c in captured if "pulled" in aliases(c["models"])), None))
            rows = self.by_alias(self.transfers(puller))
            puller.handoff()
            source.handoff()
            for lab in (source, puller):
                for log in lab.logs:
                    if secret:
                        self.assertNotIn(secret.encode(), log.read_bytes())
                        self.assertNotIn(hashlib.sha256(secret.encode()).hexdigest().encode(), log.read_bytes())
                with lab.read_db() as db:
                    dump = "\n".join(db.iterdump()).encode()
                    if secret:
                        self.assertNotIn(hashlib.sha256(secret.encode()).hexdigest().encode(), dump)
            self.assertEqual(tree(puller.root / "models"), ["pulled.gguf"])
            return self.normal([row, missing, sorted(models), sorted(aliases(beat["models"])), rows], source, puller)

    def test_rust_and_hemlock_pull_from_each_other(self):
        for secret in (None, secrets.token_hex(24)):
            for source_engine in ("hemlock", "rust"):
                with self.subTest(source=source_engine, secret=bool(secret)):
                    seen = {puller: self.run_pair(source_engine, puller, secret) for puller in ("hemlock", "rust")}
                    self.assertEqual(seen["rust"], seen["hemlock"])
                    row, missing = seen["rust"][0], seen["rust"][1]
                    self.assertEqual((row["status"], row["bytes_total"]), ("complete", row["bytes_downloaded"]))
                    self.assertEqual(missing["error"], "download_streaming() failed with status 404")
                    self.assertEqual(seen["rust"][2], ["pulled"])

    def test_same_alias_concurrent_pulls(self):
        outcomes = {}
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as source, fixture() as puller:
                self.stage_find(source)
                self.stage_find(puller)
                data = self.stage_model(source, pad=8 * 1048576)
                self.boot(source, "hemlock")
                self.boot(puller, engine)
                url = f"http://127.0.0.1:{source.agent_port}/models/m/blob"
                replies = [self.pull(puller, {"alias": "same", "source": {"kind": "peer", "url": url}}) for _ in range(2)]
                self.assertEqual([status for status, _ in replies], [202, 202])
                self.assertNotEqual(replies[0][1]["transfer_id"], replies[1][1]["transfer_id"])

                def settled():
                    if puller.owner.poll() is not None:
                        return "exited"
                    rows = {r["id"]: r["status"] for r in self.transfers(puller)}
                    states = [rows.get(reply["transfer_id"]) for _, reply in replies]
                    return states if all(state in ("complete", "error") for state in states) else None
                outcomes[engine] = deadline(settled)
                if engine == "rust":
                    # Rust serializes same-target pulls; both publish intact bytes.
                    self.assertEqual(outcomes[engine], ["complete", "complete"])
                    self.assertEqual((puller.root / "models/same.gguf").read_bytes(), data)
                    self.assertEqual(tree(puller.root / "models"), ["same.gguf"])
                elif outcomes[engine] == "exited":
                    # Intentional difference (v0.9.7 bug): both tasks write one .partial
                    # and the loser's uncaught rename failure ends the agent process.
                    self.assertIn(b"Failed to rename", puller.logs[-1].read_bytes())
                puller.handoff()
                source.handoff()

class DyingPeer:
    def __init__(self, head, body, *, linger=0.2):
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(8)
        self.port = self.sock.getsockname()[1]
        self.head, self.body, self.linger = head, body, linger
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn:
                conn.recv(65536)
                conn.sendall(self.head + self.body)
                time.sleep(self.linger)

    def close(self):
        self.sock.close()


class PeerDiesRelease(TransferTestCase):
    def test_truncated_and_failed_streams(self):
        peers = {
            "short": DyingPeer(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n", b"x" * 70000),
            "chunked": DyingPeer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n", b"5\r\nhello\r\n"),
            "nolen": DyingPeer(b"HTTP/1.1 200 OK\r\n\r\n", b"y" * 5000),
            "status500": DyingPeer(b"HTTP/1.1 500 Oops\r\nContent-Length: 2\r\n\r\n", b"no"),
            "redirect": DyingPeer(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n", b""),
            "garbage": DyingPeer(b"NOT HTTP\r\n\r\n", b""),
        }
        try:
            seen = {}
            for engine in ("hemlock", "rust"):
                with fixture() as lab:
                    self.stage_find(lab)
                    self.boot(lab, engine)
                    for alias, peer in peers.items():
                        status, reply = self.pull(lab, {"alias": alias, "source": {
                            "kind": "peer", "url": f"http://127.0.0.1:{peer.port}/models/m/blob"}})
                        self.assertEqual(status, 202)
                        self.settle(lab, reply["transfer_id"])
                    rows = {r["alias"]: r for r in self.normal(self.transfers(lab), lab)}
                    files = tree(lab.root / "models")
                    models = aliases(lab.call("GET", "/models")[1])
                    lab.handoff()
                    seen[engine] = (rows, files, models)
            hemlock, rust = seen["hemlock"], seen["rust"]
            for alias in ("nolen", "status500", "redirect", "garbage"):
                self.assertEqual(rust[0][alias], hemlock[0][alias], alias)
            self.assertEqual(rust[0]["nolen"]["status"], "complete")
            self.assertEqual(rust[0]["status500"]["error"], "download_streaming() failed with status 500")
            self.assertEqual(rust[0]["redirect"]["error"], "download_streaming() failed with status 302")
            # Intentional difference: v0.9.7 publishes a stream that ends early as complete.
            for alias, size in (("short", 70000), ("chunked", 5)):
                self.assertEqual((hemlock[0][alias]["status"], hemlock[0][alias]["bytes_total"]), ("complete", size))
                self.assertEqual(rust[0][alias]["status"], "error")
                self.assertTrue(rust[0][alias]["error"].startswith("download_streaming() error mid-transfer: "))
                self.assertIn(f"{alias}.gguf", hemlock[1])
                self.assertNotIn(f"{alias}.gguf", rust[1])
            self.assertEqual(rust[1], ["nolen.gguf"])
            self.assertFalse(any(name.endswith(".partial") for name in hemlock[1] + rust[1]))
            # The published bytes are not a GGUF, so neither catalog lists them.
            self.assertEqual((rust[2], hemlock[2]), ([], []))
        finally:
            for peer in peers.values():
                peer.close()


def tls_material(directory, kind, *, ip="127.0.0.1"):
    """Throwaway TLS material from the openssl CLI: (trust bundle, server
    context). `kind`: "ca" (a CA issuing a CA:FALSE serverAuth leaf for
    `ip`; the bundle is the CA), "leaf" (that leaf signed by itself,
    CA:FALSE; its own bundle) or "x509" (`openssl req -x509`, which marks the
    certificate CA:TRUE, used directly as the server certificate)."""
    import ssl
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)

    def openssl(*args):
        subprocess.run(["/usr/bin/openssl", *args], check=True, capture_output=True, cwd=directory,
                       env={"PATH": "/usr/bin:/bin", "HOME": str(directory)})
    if kind == "x509":
        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "key.pem", "-out", "cert.pem",
                "-days", "1", "-subj", f"/CN={ip}", "-addext", f"subjectAltName=IP:{ip}")
        bundle = directory / "cert.pem"
    else:
        (directory / "leaf.ext").write_text(
            "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\n"
            f"extendedKeyUsage=serverAuth\nsubjectAltName=IP:{ip}\n")
        openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", "key.pem", "-out", "leaf.csr",
                "-subj", f"/CN={ip}")
        if kind == "leaf":
            openssl("x509", "-req", "-in", "leaf.csr", "-signkey", "key.pem", "-days", "1", "-set_serial", "7",
                    "-extfile", "leaf.ext", "-out", "cert.pem")
            bundle = directory / "cert.pem"
        else:
            openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.pem",
                    "-days", "1", "-subj", "/CN=witchgrid-parity-ca", "-addext", "keyUsage=critical,keyCertSign,cRLSign")
            openssl("x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-days", "1",
                    "-set_serial", "7", "-extfile", "leaf.ext", "-out", "cert.pem")
            bundle = directory / "ca.pem"
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(directory / "cert.pem", directory / "key.pem")
    return bundle, context


class TlsPeer:
    """A loopback https peer with throwaway certificates. The last path
    segment picks the answer: `ok` (Content-Length, then close_notify),
    `missing` (404), `cut-length` (half of a Content-Length body, then a TCP
    close without close_notify), `cut-close` (close-delimited, half the
    body, no close_notify) and `clean-close` (close-delimited, whole body,
    close_notify). Records every request's target and header names."""

    def __init__(self, context, data):
        self.context, self.data = context, data
        self.requests, self.handshake_failures, self.handshake_errors = [], 0, []
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(16)
        self.port = self.sock.getsockname()[1]
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            try:
                raw, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self.handle, args=(raw,), daemon=True).start()

    def handle(self, raw):
        import ssl
        raw.settimeout(10)
        try:
            conn = self.context.wrap_socket(raw, server_side=True)
        except (ssl.SSLError, OSError) as exc:
            self.handshake_failures += 1
            self.handshake_errors.append(getattr(exc, "reason", None) or type(exc).__name__)
            raw.close()
            return
        try:
            head = b""
            while b"\r\n\r\n" not in head:
                chunk = conn.recv(65536)
                if not chunk:
                    return
                head += chunk
            lines = head.split(b"\r\n\r\n", 1)[0].decode("latin-1").split("\r\n")
            target = lines[0].split(" ")[1]
            names = sorted(line.split(":", 1)[0].lower() for line in lines[1:] if ":" in line)
            self.requests.append({"target": target, "headers": names,
                                  "authorization": any(n == "authorization" for n in names)})
            mode = target.split("?", 1)[0].rstrip("/").rsplit("/", 1)[-1]
            data, half = self.data, self.data[:len(self.data) // 2]
            if mode == "missing":
                conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found")
            elif mode == "cut-length":
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n" % len(data) + half)
                time.sleep(0.2)
                conn.shutdown(socket.SHUT_RDWR)  # SSLSocket.shutdown sends no close_notify
                return
            elif mode == "cut-close":
                conn.sendall(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n" + half)
                time.sleep(0.2)
                conn.shutdown(socket.SHUT_RDWR)
                return
            elif mode == "clean-close":
                conn.sendall(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n" + data)
            else:
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\nConnection: close\r\n\r\n" % len(data) + data)
            with contextlib.suppress(OSError, ssl.SSLError):
                conn.unwrap()  # close_notify
        except (ssl.SSLError, OSError):
            pass
        finally:
            with contextlib.suppress(OSError):
                conn.close()

    def close(self):
        self.sock.close()


class HttpsPeerPullRelease(TransferTestCase):
    """`https://` peer pulls on the pinned v0.9.7 agent and the Rust agent,
    against loopback fake peers with throwaway certificates."""
    DATA = bytes(range(256)) * 4096 + b"\x07" * 17  # 1 MiB + 17, not a GGUF

    def run_config(self, engine, material, *, trust=(), secret=None, paths=("ok",), host="127.0.0.1",
                   tls_root=None):
        """Boot `engine` with the trust variables in `trust` (names of
        variables set to the bundle, or (name, value) pairs), pull each path
        from a fresh TlsPeer and return normalized rows, files and requests."""
        bundle, context = material
        env = {}
        for item in trust:
            name, value = (item, str(bundle)) if isinstance(item, str) else item
            env[name] = value
        peer = TlsPeer(context, self.DATA)
        try:
            with fixture(secret=secret) as lab:
                self.stage_find(lab)
                self.boot(lab, engine, **env)
                ids = {}
                for path in paths:
                    status, reply = self.pull(lab, {"alias": path, "source": {
                        "kind": "peer", "url": f"https://{host}:{peer.port}/models/{path}"}})
                    self.assertEqual(status, 202, reply)
                    ids[path] = reply["transfer_id"]
                    self.settle(lab, reply["transfer_id"])
                rows = {r["alias"]: r for r in self.normal(self.transfers(lab), lab)}
                if tls_root is not None:
                    rows = json.loads(json.dumps(rows).replace(str(tls_root), "LAB-TLS"))
                files = {name: hashlib.sha256((lab.root / "models" / name).read_bytes()).hexdigest()
                         for name in tree(lab.root / "models")}
                lab.handoff()
                logs = b"".join(log.read_bytes() for log in lab.logs)
                if secret:
                    token = hashlib.sha256(secret.encode()).hexdigest()
                    self.assertNotIn(secret.encode(), logs)
                    self.assertNotIn(token.encode(), logs)
                    self.assertNotIn(token, json.dumps(rows))
                requests = [dict(r, target=r["target"].replace(
                    hashlib.sha256(secret.encode()).hexdigest(), "TOKEN") if secret else r["target"])
                    for r in peer.requests]
                return {"rows": {p: {k: rows[p][k] for k in ("status", "error", "bytes_downloaded", "bytes_total")}
                                 for p in paths},
                        "files": files, "requests": sorted(requests, key=lambda r: r["target"]),
                        "handshake_failures": peer.handshake_failures,
                        "handshake_errors": sorted(set(peer.handshake_errors))}
        finally:
            peer.close()

    def characterize(self):
        out = {}
        with tempfile.TemporaryDirectory(prefix="witchgrid-tls-", dir="/tmp") as directory:
            root = Path(directory)
            ca = tls_material(root / "ca", "ca")
            leaf = tls_material(root / "leaf", "leaf")
            x509 = tls_material(root / "x509", "x509")
            other = tls_material(root / "other", "ca", ip="127.0.0.2")
            configs = {
                "untrusted": (ca, (), None, ("ok",)),
                "ssl_cert_file": (ca, ("SSL_CERT_FILE",), None, ("ok", "missing", "cut-length", "cut-close", "clean-close")),
                "curl_ca_bundle": (ca, ("CURL_CA_BUNDLE",), None, ("ok",)),
                "both": (ca, ("SSL_CERT_FILE", "CURL_CA_BUNDLE"), None, ("ok",)),
                "missing_bundle": (ca, (("SSL_CERT_FILE", str(root / "nope.pem")),), None, ("ok",)),
                "self_signed_leaf": (leaf, ("SSL_CERT_FILE",), None, ("ok",)),
                "self_signed_ca_true": (x509, ("SSL_CERT_FILE",), None, ("ok",)),
                "hostname_mismatch": (other, ("SSL_CERT_FILE",), None, ("ok",)),
                "secret": (ca, ("SSL_CERT_FILE",), "s3cret-" + secrets.token_hex(8), ("ok", "missing")),
            }
            for engine in ("hemlock", "rust"):
                for name, (material, trust, secret, paths) in configs.items():
                    out.setdefault(name, {})[engine] = self.run_config(engine, material, trust=trust,
                                                                       secret=secret, paths=paths, tls_root=root)
        return out

    def test_release_fails_every_https_pull_rust_verifies_and_completes(self):
        """Characterized on v0.9.7: every https pull ends at the TLS handshake
        (the client hangs up; the peer sees EOF, never a request), whatever
        the trust variables, certificate shape or answer, so no token is sent
        and nothing is written. Rust (decided deviation, rust-agent/PARITY.md):
        verified TLS with the Rust CP's trust rule; the same statuses, texts
        and cleanup as the http path once connected; a truncated body (with or
        without Content-Length, no close_notify) is an error, never published;
        refused certificates fail like the release with the reason appended."""
        seen = self.characterize()
        print(json.dumps(seen, indent=1, sort_keys=True), flush=True)
        failed = "Streaming HTTP connection failed or timed out"
        size = len(self.DATA)
        digest = hashlib.sha256(self.DATA).hexdigest()
        for name, engines in seen.items():
            hemlock, rust = engines["hemlock"], engines["rust"]
            with self.subTest(config=name):
                # The release: one handshake failure per pull, nothing else.
                self.assertEqual(hemlock["requests"], [])
                self.assertEqual(hemlock["files"], {})
                self.assertEqual(hemlock["handshake_failures"], len(hemlock["rows"]))
                for row in hemlock["rows"].values():
                    self.assertEqual(row, {"status": "error", "error": failed,
                                           "bytes_downloaded": 0, "bytes_total": 0})
                self.assertFalse(any(f.endswith(".partial") for f in rust["files"]), rust["files"])
        refused = {"untrusted": "invalid peer certificate: UnknownIssuer",
                   "hostname_mismatch": 'invalid peer certificate: certificate not valid for name "127.0.0.1"; '
                                        "certificate is only valid for IpAddress(127.0.0.2)",
                   "self_signed_ca_true": "invalid peer certificate: Other(OtherError(CaUsedAsEndEntity))"}
        for name, reason in refused.items():
            with self.subTest(config=name):
                rust = seen[name]["rust"]
                self.assertEqual((rust["requests"], rust["files"], rust["handshake_failures"]), ([], {}, 1))
                self.assertEqual(rust["rows"]["ok"], {"status": "error", "bytes_downloaded": 0, "bytes_total": 0,
                                                      "error": f"{failed}: TLS handshake failed: {reason}"})
        with self.subTest(config="missing_bundle"):
            rust = seen["missing_bundle"]["rust"]
            # Fail closed before connecting: the peer sees no connection at all.
            self.assertEqual((rust["requests"], rust["files"], rust["handshake_failures"]), ([], {}, 0))
            self.assertEqual(rust["rows"]["ok"]["status"], "error")
            self.assertTrue(rust["rows"]["ok"]["error"].startswith(f"{failed}: CA bundle LAB-TLS/nope.pem: "),
                            rust["rows"]["ok"])
        complete = {"status": "complete", "error": None, "bytes_downloaded": size, "bytes_total": size}
        for name in ("ssl_cert_file", "curl_ca_bundle", "both", "self_signed_leaf", "secret"):
            with self.subTest(config=name):
                rust = seen[name]["rust"]
                self.assertEqual(rust["rows"]["ok"], complete)
                self.assertEqual(rust["files"]["ok.gguf"], digest)
                self.assertEqual(rust["handshake_failures"], 0)
        rust = seen["ssl_cert_file"]["rust"]
        self.assertEqual(rust["rows"]["clean-close"], complete)
        self.assertEqual(rust["rows"]["missing"], {"status": "error", "bytes_downloaded": 0, "bytes_total": 0,
                                                   "error": "download_streaming() failed with status 404"})
        for cut in ("cut-length", "cut-close"):
            self.assertEqual(rust["rows"][cut]["status"], "error", cut)
            self.assertTrue(rust["rows"][cut]["error"].startswith("download_streaming() error mid-transfer: "),
                            rust["rows"][cut])
        self.assertEqual(sorted(rust["files"]), ["clean-close.gguf", "ok.gguf"])
        self.assertEqual([r["target"] for r in rust["requests"]],
                         ["/models/clean-close", "/models/cut-close", "/models/cut-length", "/models/missing",
                          "/models/ok"])
        for r in rust["requests"]:
            self.assertEqual((r["headers"], r["authorization"]), (["host"], False))
        # The derived credential rides in the query string (as on the http
        # path: download_streaming cannot attach headers), never a header.
        secret = seen["secret"]["rust"]
        self.assertEqual([(r["target"], r["authorization"]) for r in secret["requests"]],
                         [("/models/missing?token=TOKEN", False), ("/models/ok?token=TOKEN", False)])
        self.assertEqual(secret["rows"]["missing"]["error"], "download_streaming() failed with status 404")


FAKE_HF = """#!/bin/sh
PATH=/usr/bin:/bin
dir="$3"; repo="$5"; file="$6"
printf '%s|' "$@" >> "$dir/../hf-argv"
echo >> "$dir/../hf-argv"
case "$file" in
  fail.gguf) printf 'Traceback\\n%s\\n' "$(printf 'e%.0s' $(seq 1 1500))" >&2; printf 'stdout ignored'; exit 4;;
  missing.gguf) exit 0;;
  *) mkdir -p "$(dirname "$dir/$file")"; cat "$dir/../seed.gguf" > "$dir/$file"; printf '%s' "$repo" >> "$dir/$file";;
esac
"""


class HfPullRelease(TransferTestCase):
    CASES = [
        ("ok", "org/repo", "model.Q4.gguf"),
        ("nested", "org/repo", "sub/dir/x.gguf"),
        ("same", "org/repo", "same.gguf"),
        ("fail", "org/repo", "fail.gguf"),
        ("missing", "org/repo", "missing.gguf"),
    ]

    def run_engine(self, engine, *, install_hf):
        with fixture() as lab:
            self.stage_find(lab)
            if install_hf:
                self.stage_hf(lab)
            lab.server.raw_capture = []
            self.boot(lab, engine, heartbeat_seconds=1)
            replies = []
            for alias, repo, file in self.CASES:
                status, reply = self.pull(lab, {"alias": alias, "source": {"kind": "huggingface", "repo": repo, "file": file}})
                self.assertEqual(status, 202)
                replies.append(reply)
                self.settle(lab, reply["transfer_id"])
            rows = self.by_alias(self.transfers(lab))
            models = sorted(aliases(lab.call("GET", "/models")[1]))
            beat = None
            if install_hf:
                captured = lab.server.raw_capture
                beat = deadline(lambda: next((sorted(aliases(c["models"])) for c in captured
                                              if "nested" in aliases(c["models"])), None))
            lab.handoff()
            argv = (lab.root / "hf-argv").read_text() if install_hf else None
            files = {name: (lab.root / "models" / name).read_bytes() for name in tree(lab.root / "models")}
            return self.normal([replies, rows, models, beat, argv, files], lab)

    def test_fake_hf_success_failure_subdirectory_and_missing(self):
        seen = {engine: self.run_engine(engine, install_hf=True) for engine in ("hemlock", "rust")}
        self.assertEqual(seen["rust"], seen["hemlock"])
        replies, rows, models, beat, argv, files = seen["rust"]
        self.assertEqual(argv.splitlines()[0], "download|--local-dir|LAB0/models|--|org/repo|model.Q4.gguf|")
        statuses = {r["alias"]: (r["status"], r["error"]) for r in rows}
        self.assertEqual(statuses["ok"], ("complete", None))
        self.assertEqual(statuses["nested"], ("complete", None))
        self.assertTrue(statuses["fail"][1].startswith("hf download exited 4: "))
        self.assertEqual(len(statuses["fail"][1]) - len("hf download exited 4: "), 1024)
        self.assertEqual(statuses["missing"][1], "hf download said success but expected file at "
                         "LAB0/models/missing.gguf is missing — check repo path")
        self.assertEqual(models, ["nested", "ok", "same"])
        self.assertEqual(beat, ["nested", "ok", "same"])
        self.assertEqual(sorted(files), ["nested.gguf", "ok.gguf", "same.gguf"])

    def test_missing_hf_binary(self):
        seen = {engine: self.run_engine(engine, install_hf=False) for engine in ("hemlock", "rust")}
        self.assertEqual(seen["rust"], seen["hemlock"])
        self.assertEqual({r["error"] for r in seen["rust"][1]},
                         {"hf download exited 127: exec_argv() failed to execute 'hf': No such file or directory\n"})


class TransferHandoffRelease(TransferTestCase):
    def test_rows_survive_sequential_handoffs_both_ways(self):
        schemas = {}
        for engine in ("hemlock", "rust"):
            with fixture() as lab:
                self.boot(lab, engine)
                lab.handoff()
                with lab.read_db() as db:
                    schemas[engine] = db.execute(
                        "select type, name, tbl_name, sql from sqlite_master where tbl_name = 'model_transfers' "
                        "order by name").fetchall()
        self.assertEqual(schemas["rust"], schemas["hemlock"])
        self.assertEqual(len(schemas["rust"]), 3)  # table, primary-key autoindex, status index

        for first, second in (("hemlock", "rust"), ("rust", "hemlock")):
            with self.subTest(first=first), fixture() as lab:
                self.stage_find(lab)
                self.stage_hf(lab)
                self.boot(lab, first)
                for alias, file in (("one", "one.gguf"), ("bad", "fail.gguf")):
                    reply = self.pull(lab, {"alias": alias, "source": {"kind": "huggingface", "repo": "o/r", "file": file}})[1]
                    self.settle(lab, reply["transfer_id"])
                before = self.transfers(lab)
                lab.handoff()
                with contextlib.closing(sqlite3.connect(lab.root / "state/witchgrid-agent.db")) as db, db:
                    db.execute("insert into model_transfers (id, alias, source_kind, source_url, target_path, status, "
                               "started_at) values ('00000000000000AA', 'stuck', 'peer', 'http://127.0.0.1:1/', "
                               "'/x/stuck.gguf', 'downloading', datetime('now', '-3 hours'))")
                    db.execute("insert into model_transfers (id, alias, source_kind, target_path, status, "
                               "started_at) values ('00000000000000BB', 'old', 'huggingface', '/x/old.gguf', "
                               "'complete', datetime('now', '-3 hours'))")
                self.boot(lab, second)
                after = self.transfers(lab)
                self.assertEqual(self.by_alias(after), self.by_alias(before + [r for r in after if r["alias"] == "stuck"]))
                self.assertEqual([r["alias"] for r in after][-1], "stuck")
                self.assertIn("one", aliases(lab.call("GET", "/models")[1]))
                reply = self.pull(lab, {"alias": "two", "source": {"kind": "huggingface", "repo": "o/r", "file": "two.gguf"}})[1]
                self.settle(lab, reply["transfer_id"])
                handed = self.transfers(lab)
                lab.handoff()
                self.boot(lab, first)
                self.assertEqual(self.by_alias(self.transfers(lab)), self.by_alias(handed))
                self.assertEqual(sorted(aliases(lab.call("GET", "/models")[1])), ["one", "two"])
                lab.handoff()

# ── llama-server / sd-server launch (differential, fake engines) ─────────────

FAKE_ENGINE_SOURCE = Path(__file__).with_name("fake_engine.c")
EMPTY_CAPS = "agent has no parsed capabilities for {} (introspection may have failed at boot — check agent log)"


def build_fake_engine(lab, out, *, fa_enum=True, tensor_split=True, sd=False, lora=False, cram=True):
    """Compile tests/fake_engine.c to `out`: an ELF whose argv[0] is the engine name."""
    out.parent.mkdir(parents=True, exist_ok=True)
    gcc = shutil.which("gcc", path="/usr/bin:/bin")
    subprocess.run(
        [gcc, "-std=c11", "-D_DEFAULT_SOURCE", "-Wall", "-Wextra", "-Werror",
         f'-DRECORD_DIR="{lab.root / "work"}"', f"-DFA_ENUM={int(fa_enum)}",
         f"-DHAS_TS={int(tensor_split)}", f"-DSD={int(sd)}", f"-DLORA={int(lora)}", f"-DCRAM={int(cram)}",
         str(FAKE_ENGINE_SOURCE), "-o", str(out)],
        check=True, env={"PATH": "/usr/bin:/bin", "LANG": "C"}, stdin=subprocess.DEVNULL)
    out.chmod(0o700)


def launch_records(lab):
    records = {}
    for path in (lab.root / "work").glob("launch-*.json"):
        with contextlib.suppress(FileNotFoundError):
            rec = json.loads(path.read_text())
            records[rec["pid"]] = rec
    return records


def wait_launch(lab, pid):
    return deadline(lambda: launch_records(lab).get(pid))


def stage_engines(lab, *, fa_enum=True, tensor_split=True, llama=True, sd=True):
    if llama:
        build_fake_engine(lab, lab.root / "bin/llama-server", fa_enum=fa_enum, tensor_split=tensor_split)
    if sd:
        # A managed install, so argv[0] and LD_LIBRARY_PATH are absolute.
        install = lab.root / "home/.witchgrid/sd-server"
        build_fake_engine(lab, install / "v1/bin/sd-server", sd=True)
        (install / "current").symlink_to(install / "v1")
    models = lab.root / "models"
    (models / "vl").mkdir()
    # Directory order decides "first"; f16 must beat q8 case-insensitively.
    for name in ("vl/model.gguf", "vl/mmproj-Q8_0.gguf", "vl/MMPROJ-F16.gguf", "vl/mmproj-other.gguf",
                 "plain.gguf", "die.gguf"):
        (models / name).write_bytes(b"not a real gguf")


class Normalizer:
    """Replace only values that differ between two runs by construction:
    the fixture root (temp dir), service IDs, PIDs, ports picked per run,
    SQLite timestamps / uptimes, and the log path (Rust keeps its existing
    per-agent data-dir convention; v0.9.7 uses /tmp)."""

    def __init__(self, lab):
        self.root = str(lab.root)
        self.ports = {}
        self.pids = {}
        self.ids = {}

    def port(self, port, label):
        self.ports[port] = f"<port:{label}>"
        self.ports[str(port)] = f"<port:{label}>"
        return port

    def __call__(self, value, key=None):
        if isinstance(value, dict):
            return {k: self(v, k) for k, v in value.items()}
        if isinstance(value, list):
            return [self(v) for v in value]
        if key in ("started_at", "stopped_at", "uptime_s") and value is not None:
            return "<time>"
        if key == "log_path":
            return "<log>"
        if key in ("id", "service_id") and isinstance(value, str):
            return self.ids.setdefault(value, f"<id:{len(self.ids)}>")
        if key in ("pid", "pgid", "sid") and isinstance(value, int):
            return self.pids.setdefault(value, f"<pid:{len(self.pids)}>")
        if key == "args_json" and isinstance(value, str):
            return self(json.loads(value))
        if isinstance(value, (int, str)) and not isinstance(value, bool) and value in self.ports:
            return self.ports[value]
        if isinstance(value, str):
            value = value.replace(self.root, "<root>")
            # One pass: "pid N" in text (log lines) is a PID even when N
            # equals a port picked this run; other digit runs that are a
            # port (log lines, default_port in profile_json) become its label.
            return TEXT_PID_OR_NUMBER.sub(
                lambda m: "pid <pid>" if m.group(0).startswith("pid") else self.ports.get(m.group(0), m.group(0)),
                value)
        return value


# "pid N" first (leftmost match wins over the bare digit run inside it).
TEXT_PID_OR_NUMBER = re.compile(r"pid \d+|(?<!\d)\d+(?!\d)")


def pin_content_length(head, body, what):
    """`head` with each Content-Length value replaced by "<len>", after
    asserting it equals the byte length of `body` (the raw bytes that
    followed it). The value is checked per side here because the compared,
    normalized body can hold a different number of bytes than the raw one
    (a PID or ID of another digit count)."""
    def pin(m):
        if int(m.group(2)) != len(body):
            raise AssertionError(f"{what}: Content-Length {m.group(2)} but {len(body)} body bytes: {head!r}")
        return m.group(1) + "<len>"
    return re.sub(r"(?im)^(content-length:[ \t]*)(\d+)(?=[ \t]*\r?$)", pin, head)


def launch_view(rec):
    # cwd/stdin/session are compared; the session must be the child's own.
    return {
        "argv": rec["argv"], "CUDA_VISIBLE_DEVICES": rec["CUDA_VISIBLE_DEVICES"],
        "LD_LIBRARY_PATH": rec["LD_LIBRARY_PATH"], "stdin": rec["stdin"], "cwd": rec["cwd"],
        "own_session": rec["sid"] == rec["pid"] == rec["pgid"],
        "secret_inherited": rec["secret_inherited"],
    }


def row_view(row):
    # VRAM observations are refreshed by each heartbeat at run-specific times;
    # the measured values are compared in InventoryServicesVramRelease.
    return durable_fields(row)


def all_rows(lab):
    """Every services row (any state), in insertion order, as row_view."""
    with lab.read_db() as db:
        db.row_factory = sqlite3.Row
        return [row_view(dict(r)) for r in db.execute("select * from services order by rowid")]


def superseded_gone(lab, service_id):
    with lab.read_db() as db:
        return db.execute("select count(*) from services where id = ?", (service_id,)).fetchone()[0] == 0


def listing_view(entry):
    # Same exclusion as row_view, for the listing's measurement timestamp.
    return {k: v for k, v in entry.items() if k not in ("vram_measured_at",)}


ENGINE_CASES = (
    # label, payload builder(models, port) — "untouched" runs first, before any
    # pinned spawn, because v0.9.7 unsets the agent's own CUDA_VISIBLE_DEVICES
    # after a pinned spawn (see the explicit divergence check below).
    ("cpu-untouched", lambda m, p: {
        "profile_name": "cpu", "port": p, "model": str(m / "plain.gguf"),
        "profile": {"binary": "llama-server", "__version": 1, "intent": {"context": 2048}}}),
    ("cpu-only", lambda m, p: {
        "profile_name": "cpu-only", "port": p, "model": str(m / "plain.gguf"),
        "profile": {"binary": "llama-server", "__version": 2,
                    "intent": {"gpu_layers": 0, "context": 4096, "flash_attention": False}}}),
    ("single-gpu-context-kv", lambda m, p: {
        "profile_name": "single", "port": p, "gpus": [1], "model": str(m / "plain.gguf"),
        "profile": {"binary": "llama-server", "__version": 3,
                    "intent": {"context": 131072, "kv_cache_k": "q4_0", "kv_cache_v": "q8_0",
                               "flash_attention": True, "gpu_layers": 99, "parallel_slots": 1}}}),
    ("multi-gpu-split", lambda m, p: {
        "profile_name": "multi", "port": p, "gpus": [1, 0], "tensor_split": [0.6, 0.4],
        "model": str(m / "plain.gguf"),
        "profile": {"binary": "llama-server", "intent": {"flash_attention": "auto", "gpu_layers": 99}}}),
    ("chat-template", lambda m, p: {
        "profile_name": "chat", "port": p, "model": str(m / "plain.gguf"),
        "profile": {"binary": "llama-server", "intent": {"context": 8192},
                    "extra_flags": ["--jinja", "--chat-template-file", "/nonexistent/witchgrid-fixture/t.jinja"]}}),
    ("embeddings", lambda m, p: {
        "profile_name": "embed", "port": p, "model": str(m / "plain.gguf"),
        "profile": {"binary": "llama-server", "extra_flags": ["--embeddings"]}}),
    ("mmproj-auto", lambda m, p: {
        "profile_name": "vision", "port": p, "model": str(m / "vl/model.gguf"),
        "profile": {"binary": "llama-server", "intent": {"context": 1.5}}}),
    ("mmproj-explicit", lambda m, p: {
        "profile_name": "vision-explicit", "port": p, "model": str(m / "vl/model.gguf"),
        "profile": {"binary": "llama-server", "extra_flags": ["--mmproj", "/nonexistent/witchgrid-fixture/mmproj.gguf"]}}),
    ("sd-pinned", lambda m, p: {
        "profile_name": "image", "port": p, "gpus": [2], "tensor_split": [1, 2],
        "model": str(m / "plain.gguf"),
        "profile": {"binary": "sd-server", "__version": 4, "intent": {}, "extra_flags": ["--diffusion-fa"]}}),
    ("default-port", lambda m, p: {
        "profile_name": "defport", "model": str(m / "plain.gguf"),
        "profile": {"binary": "llama-server", "default_port": p}}),
)

ENGINE_ERRORS = (
    ("no-model", lambda m, p: {"profile": {"binary": "llama-server"}, "port": p}),
    ("no-port", lambda m, p: {"profile": {"binary": "llama-server"}, "model": str(m / "plain.gguf")}),
    ("unknown-intent", lambda m, p: {"profile": {"binary": "llama-server", "intent": {"bogus": 1}},
                                      "model": str(m / "plain.gguf"), "port": p}),
    ("whisper", lambda m, p: {"profile": {"binary": "whisper-server"}, "model": str(m / "plain.gguf"), "port": p}),
    ("piper", lambda m, p: {"profile": {"binary": "piper"}, "model": str(m / "plain.gguf"), "port": p}),
    ("no-binary", lambda m, p: {"profile": {}, "model": str(m / "plain.gguf"), "port": p}),
    ("no-binary-intent", lambda m, p: {"profile": {"intent": {"context": 64}}, "model": str(m / "plain.gguf"),
                                       "port": p}),
    ("null-binary", lambda m, p: {"profile": {"binary": None}, "model": str(m / "plain.gguf"), "port": p}),
    ("died", lambda m, p: {"profile": {"binary": "llama-server", "intent": {"context": 64}},
                            "model": str(m / "die.gguf"), "port": p}),
)


def kill_marked_fakes(lab):
    """SIGKILL fake-service processes this fixture started, by pidfd and only
    while /proc still shows the identity each one recorded in its marker."""
    for _, rec in lab.markers():
        with contextlib.suppress(ProcessLookupError, FileNotFoundError, OSError):
            pidfd = os.pidfd_open(rec["pid"])
            try:
                if stat(rec["pid"])[1:] == marker_identity(rec):
                    signal.pidfd_send_signal(pidfd, signal.SIGKILL)
            finally:
                os.close(pidfd)


DUMP = CRATE / "tests/fake_dump.py"


class LocalLaunchEnvRelease(unittest.TestCase):
    """Per-case argv/env/cwd/session of a local launch, both runtimes."""

    def declare(self, lab, name, argv, **extra):
        work = lab.root / "work"
        declaration = {"name": name, "argv": argv, "port": 19300,
                       "env": {"DUMP_DIR": str(work), "DUMP_LABEL": name} | extra.pop("env", {})} | extra
        path = lab.root / "declarations" / f"{name}.json"
        path.write_text(json.dumps(declaration))
        path.chmod(0o600)

    def launch(self, lab, norm, name, *, port_label=None, **request_extra):
        port = norm.port(available_port(), port_label or name)
        profile = {"binary": "local", "local_service": name} | request_extra.pop("profile", {})
        payload = {"profile_name": name, "port": port, "profile": profile} | request_extra
        status, created = request(lab.agent_port, "POST", "/services", payload, timeout=10)
        self.assertEqual(status, 201, created)
        dump = deadline(lambda: json.loads((lab.root / f"work/dump-{name}.json").read_text()))
        return port, created, dump

    def view(self, norm, dump):
        # Normalize only the temp root, ports and PIDs (different per run by construction).
        return norm({
            "argv": dump["argv"], "env": dump["env"], "cwd": dump["cwd"], "stdin": dump["stdin"],
            "stdout_is_stderr": dump["stdout_is_stderr"],
            "own_session": dump["sid"] == dump["pgid"], "leader": dump["pid"] == dump["pgid"],
        })

    def stop(self, lab, created):
        self.assertEqual(request(lab.agent_port, "POST", "/services/stop",
                                 {"id": created["id"], "grace_s": 0}, timeout=10)[0], 204)

    def stage(self, lab):
        work = lab.root / "work"
        (work / "exec.sh").write_text(f'#!/bin/sh\nexec {DUMP} "$@"\n')
        (work / "child.sh").write_text(f'#!/bin/sh\n{DUMP} "$@"\n')
        for script in ("exec.sh", "child.sh"):
            (work / script).chmod(0o700)
        (lab.root / "home/svc").mkdir()
        dump = str(DUMP)
        self.declare(lab, "ports", [dump, "{port}", "--p={port}:{port}", "x{port}y", LITERAL, "{PORT}"],
                     cwd=str(work), inherit_env=["WG_TEST_PASS", "WG_TEST_ABSENT"],
                     env={"LANG": "declared", "DEVICE": "x", "WITCHGRID_SHARED_SECRET": "declared-value"})
        self.declare(lab, "defaults", [dump])  # cwd: directory of argv[0]
        self.declare(lab, "tilde", [dump], cwd="~/svc")
        self.declare(lab, "gpu", [dump], cwd=str(work), vram_mb=512)
        self.declare(lab, "exec-wrapper", [str(work / "exec.sh"), "via-exec", "{port}"], cwd=str(work))
        self.declare(lab, "child-wrapper", [str(work / "child.sh"), "via-child"], cwd=str(work))
        self.declare(lab, "no-listener", [dump], cwd=str(work))
        self.declare(lab, "late-listener", [dump], cwd=str(work), env={"LISTEN_AFTER": "3"})

    def run_engine(self, engine):
        out = {}
        with fixture() as lab:
            norm = Normalizer(lab)
            self.stage(lab)
            lab.agent(engine, heartbeat_seconds=120)
            norm.port(lab.agent_port, "agent")
            cases = (
                # The request model and argv-shaped profile fields are ignored.
                ("ports", {"model": "/bin/false", "profile": {
                    "intent": {"context": 4096}, "extra_flags": ["--evil"], "argv": ["/bin/false"],
                    "model": "/bin/false", "default_port": 1}}),
                ("defaults", {}),
                ("tilde", {}),
                ("gpu", {}),  # vram_mb > 0, unpinned: the agent's CUDA_VISIBLE_DEVICES
                ("gpu", {"gpus": [2, 0], "label": "gpu-pinned"}),
                ("gpu", {"profile": {"intent": {"gpu_layers": 0}}, "label": "gpu-cpu-intent"}),
                ("defaults", {"gpus": [1], "label": "zero-vram-pinned"}),
                ("exec-wrapper", {}),
                ("child-wrapper", {}),
                ("no-listener", {}),
                ("late-listener", {}),
            )
            for name, extra in cases:
                extra = dict(extra)
                label = extra.pop("label", name)
                port, created, dump = self.launch(lab, norm, name, port_label=label, **extra)
                (lab.root / f"work/dump-{name}.json").unlink()
                status, listing = request(lab.agent_port, "GET", "/services")
                entry = next(e for e in listing if e["id"] == created["id"])
                view = self.view(norm, dump)
                if label == "late-listener":
                    view["closed_at_create"] = port_closed(port)
                    view["health_after"] = deadline(lambda: request(port, "GET", "/health")[0], limit=10)
                out[label] = (view, entry["alive"], entry["state"], norm(created["model_path"]))
                self.stop(lab, created)
            # PATH fallback and an agent without CUDA_VISIBLE_DEVICES.
            lab.handoff()
            bare = {k: v for k, v in lab.env().items() if k not in ("PATH", "CUDA_VISIBLE_DEVICES")}
            with mock.patch.object(lab, "env", return_value=bare):
                lab.agent(engine, heartbeat_seconds=120)
            norm.port(lab.agent_port, "agent")
            for name, label in (("gpu", "bare-gpu"), ("defaults", "bare-defaults")):
                port, created, dump = self.launch(lab, norm, name, port_label=label)
                (lab.root / f"work/dump-{name}.json").unlink()
                out[label] = (self.view(norm, dump),)
                self.stop(lab, created)
        return out

    def test_argv_env_cwd_wrappers_and_listeners(self):
        self.maxDiff = None
        hemlock, rust = (self.run_engine(engine) for engine in ("hemlock", "rust"))
        self.assertEqual(hemlock, rust)
        view = rust["ports"][0]
        self.assertEqual(view["argv"][:4], ["<port:ports>", "--p=<port:ports>:<port:ports>",
                                            "x<port:ports>y", LITERAL])
        self.assertEqual(view["env"]["LANG"], "declared")
        self.assertEqual(view["env"]["PORT"], "<port:ports>")
        self.assertNotIn("WG_TEST_CANARY", view["env"])
        self.assertEqual(rust["gpu"][0]["env"]["CUDA_VISIBLE_DEVICES"], "99")
        self.assertEqual(rust["gpu-pinned"][0]["env"]["CUDA_VISIBLE_DEVICES"], "2,0")
        self.assertEqual(rust["gpu-cpu-intent"][0]["env"]["CUDA_VISIBLE_DEVICES"], "")
        self.assertEqual(rust["bare-defaults"][0]["env"]["PATH"], "/usr/local/bin:/usr/bin:/bin")
        self.assertNotIn("CUDA_VISIBLE_DEVICES", rust["bare-gpu"][0]["env"])
        self.assertTrue(rust["late-listener"][0]["closed_at_create"])


class ServiceCreateListRelease(unittest.TestCase):
    """POST /services and GET /services for local services, both runtimes."""

    def run_engine(self, engine):
        out = []
        with fixture() as lab:
            norm = Normalizer(lab)
            lab.agent(engine, heartbeat_seconds=120)
            norm.port(lab.agent_port, "agent")
            p1, p2, p3, p4 = (norm.port(available_port(), f"p{i}") for i in range(1, 5))
            lab.declare(p1, "dev")
            work, declarations = lab.root / "work", lab.root / "declarations"
            for name, script in (("die", "echo dying on $PORT\necho err >&2\nexit 3\n"), ("silent", "exit 0\n")):
                (work / f"{name}.sh").write_text("#!/bin/sh\n" + script)
                (work / f"{name}.sh").chmod(0o700)
                (declarations / f"{name}.json").write_text(json.dumps(
                    {"name": name, "argv": [str(work / f"{name}.sh")], "port": p3}))
                (declarations / f"{name}.json").chmod(0o600)

            def call(label, payload):
                response, data = exchange(lab.agent_port, "POST", "/services", json.dumps(payload).encode())
                body = json.loads(data)
                # The release's key order is part of the wire.
                self.assertEqual(json.dumps(body, separators=(",", ":"), ensure_ascii=False).encode(), data)
                out.append((label, response.status, norm(body)))
                return response.status, body

            def local(**extra):
                return {"profile_name": "fake-prof",
                        "profile": {"binary": "local", "local_service": "fake", "__version": 3}} | extra

            for label, payload in (
                ("empty", {}), ("null-profile", {"profile": None}),
                ("no-model", {"profile": {"binary": "llama-server"}}),
                ("undeclared", {"profile": {"binary": "local", "local_service": "nope"}}),
                ("name-null", {"profile": {"binary": "local"}}),
                ("name-number", {"profile": {"binary": "local", "local_service": 5}}),
                ("name-upper", {"profile": {"binary": "local", "local_service": "UP"}}),
                ("name-object", {"profile": {"binary": "local", "local_service": {"a": 1}}}),
                ("reserved", local(port=lab.agent_port)),
                # The request model is ignored; the declaration port is the default.
                ("first", local(model="/bin/false")),
                # The same profile again, on a distinct port, pinned to two GPUs.
                ("second", local(port=p2, gpus=[1, 0])),
                ("duplicate-port", local(port=p1)),
                ("died-with-log", {"profile": {"binary": "local", "local_service": "die"}}),
                ("died-silent", {"profile_name": "s", "profile": {"binary": "local", "local_service": "silent"}}),
                ("low-port", local(port=80)),
            ):
                call(label, payload)
            (declarations / "die.json").write_text(json.dumps(
                {"name": "die", "argv": [str(CRATE / "tests/fake_service.py")], "cwd": str(work), "port": p3}))
            call("retry-after-failure", {"profile_name": "retry", "profile": {"binary": "local", "local_service": "die"}})

            # Failed publication: the services table is write-locked past both
            # runtimes' 5 s busy timeout while the start completes.
            with contextlib.closing(sqlite3.connect(lab.root / "state/witchgrid-agent.db", timeout=10,
                                                    isolation_level=None, check_same_thread=False)) as db:
                db.execute("begin exclusive")
                release = threading.Timer(9.0, db.execute, ("commit",))
                release.start()
                try:
                    call("locked", local(port=p4))
                finally:
                    release.join()
            time.sleep(0.5)
            # Killed with the other fakes at the end when it survives.
            out.append(("locked-group-running", not port_closed(p4)))

            status, rows = request(lab.agent_port, "GET", "/services")
            by_port = {row["port"]: row for row in rows}
            self.assertEqual(request(lab.agent_port, "POST", "/services/stop", {"id": by_port[p3]["id"]})[0], 204)
            # Craft a lingering stopped row and a failed row on identical DBs.
            lab.handoff()
            with contextlib.closing(sqlite3.connect(lab.root / "state/witchgrid-agent.db", timeout=10,
                                                    isolation_level=None)) as db:
                db.execute("update services set state = 'stopped', stopped_at = datetime('now') where id = ?",
                           (by_port[p2]["id"],))
                db.execute("update services set state = 'failed' where id = ?", (by_port[p3]["id"],))
            lab.agent(engine, heartbeat_seconds=120)
            response, data = exchange(lab.agent_port, "GET", "/services")
            listing = json.loads(data)
            self.assertEqual(json.dumps(listing, separators=(",", ":"), ensure_ascii=False).encode(), data)
            out.append(("listing", [norm(listing_view(entry)) for entry in listing]))
            for entry in listing:
                if entry["state"] == "running":
                    self.assertEqual(request(lab.agent_port, "POST", "/services/stop",
                                             {"id": entry["id"], "grace_s": 0})[0], 204)
            kill_marked_fakes(lab)
        return out

    def test_create_errors_starts_retries_and_listing(self):
        hemlock, rust = (dict((step[0], step[1:]) for step in self.run_engine(engine))
                         for engine in ("hemlock", "rust"))
        # Decided: Rust refuses a port another of its groups holds before
        # launching (409); v0.9.7 launches a second group whose bind fails (502).
        # The CP passes any non-2xx through, so both are a failed start.
        self.assertEqual(hemlock.pop("duplicate-port")[0], 502)
        self.assertEqual(rust.pop("duplicate-port"), (409, {"error": "port already has a running row"}))
        # Decided: Rust refuses ports below 1024 (400); v0.9.7 launches and the bind fails.
        self.assertEqual(hemlock.pop("low-port")[0], 502)
        self.assertEqual(rust.pop("low-port"), (400, {"error": "service port must be in 1024–65535"}))
        # Decided: logs stay under the data dir (v0.9.7 /tmp); the text names the stored path.
        for runtime, prefix in ((hemlock, "/tmp/witchgrid-"), (rust, "<root>/state/witchgrid-")):
            status, body = runtime.pop("died-silent")
            self.assertEqual(status, 502)
            self.assertRegex(body["error"], r"^spawn died immediately \(pid <pid> exited within 2\.0s\) "
                             r"\(no log output captured at " + re.escape(prefix) + r"[0-9A-F]{32}\.log\)$")
        # Decided: after a failed publication v0.9.7 leaves the group running
        # without a row; Rust kills it. Both answer the same 400.
        self.assertEqual(hemlock.pop("locked-group-running"), (True,))
        self.assertEqual(rust.pop("locked-group-running"), (False,))
        self.assertEqual(hemlock, rust)
        self.assertEqual(rust["locked"], (400, {"error": "SQL execution error: database is locked"}))
        self.assertEqual(rust["first"][0], 201)
        self.assertEqual(rust["second"][0], 201)
        self.assertEqual(rust["died-with-log"],
                         (502, {"error": "spawn died immediately (pid <pid> exited within 2.0s); log tail:\n"
                                         "dying on <port:p3>\nerr\n"}))
        states = [(e["profile"], e["state"], e["alive"], e["device"], e["gpus"]) for e in rust["listing"][0]]
        self.assertEqual(states, [("retry", "failed", False, "cpu", []),
                                  ("fake-prof", "stopping", False, "gpu", [1, 0]),
                                  ("fake-prof", "running", True, "cpu", [])])


class StopIntentRelease(unittest.TestCase):
    """POST /services/stop payloads, reports, repeats and the watchdog's
    escalation of lingering stopped rows, both runtimes."""

    GRACES = (
        ("omit", {}), ("null", {"grace_s": None}), ("neg", {"grace_s": -1}),
        ("str5", {"grace_s": "5"}), ("str-space", {"grace_s": " 5"}), ("str-hex", {"grace_s": "0x10"}),
        ("str-abc", {"grace_s": "abc"}), ("str-empty", {"grace_s": ""}), ("str-inf", {"grace_s": "inf"}),
        ("bool", {"grace_s": True}), ("list", {"grace_s": [1]}), ("object", {"grace_s": {"a": 1}}),
        ("half-report", {"grace_s": 0.5, "report": True}), ("report-false", {"report": False}),
        ("report-string", {"report": "true"}), ("huge", {"grace_s": 1e300, "report": True}),
    )
    BODIES = (
        ("unknown", b'{"id":"nope","report":true}'), ("no-id", b"{}"), ("null-id", b'{"id":null}'),
        ("null", b"null"), ("array", b"[]"), ("string", b'"x"'), ("number", b"5"),
        ("number-id", b'{"id":5}'), ("empty-id", b'{"id":""}'),
    )

    def stage(self, lab):
        work = lab.root / "work"
        (work / "ignore.sh").write_text(f"#!/bin/sh\ntrap '' TERM\nexec {DUMP}\n")
        (work / "orphan.sh").write_text(f"#!/bin/sh\n{DUMP} &\n/bin/sleep 3\nexit 0\n")
        for script in ("ignore.sh", "orphan.sh"):
            (work / script).chmod(0o700)
        for name, argv in (("plain", [str(DUMP)]), ("ignore", [str(work / "ignore.sh")]),
                           ("orphan", [str(work / "orphan.sh")])):
            path = lab.root / "declarations" / f"{name}.json"
            path.write_text(json.dumps({"name": name, "argv": argv, "port": 19300, "cwd": str(work),
                                        "env": {"DUMP_DIR": str(work), "DUMP_LABEL": name}}))
            path.chmod(0o600)

    def start(self, lab, name):
        status, body = request(lab.agent_port, "POST", "/services", {
            "profile_name": name, "port": available_port(),
            "profile": {"binary": "local", "local_service": name}}, timeout=10)
        self.assertEqual(status, 201, body)
        path = lab.root / f"work/dump-{name}.json"
        dump = deadline(lambda: json.loads(path.read_text()))
        path.unlink()
        # Our own fake: watch it by pidfd, never by number.
        return body, dump, os.pidfd_open(dump["pid"])

    def stop(self, lab, payload, *, timeout=40):
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        started = time.monotonic()
        response, raw = exchange(lab.agent_port, "POST", "/services/stop", data, timeout=timeout)
        elapsed = time.monotonic() - started
        body = json.loads(raw) if raw else None
        if body is not None:
            # The release's key order is part of the wire.
            self.assertEqual(json.dumps(body, separators=(",", ":"), ensure_ascii=False).encode(), raw)
            if "waited_s" in body:
                body["waited_s"] = "<waited>"
            body = {k: ("<pid>" if k == "pid" else "<id>" if k == "id" else v) for k, v in body.items()}
        return response.status, body, elapsed

    @staticmethod
    def exited(pidfd, wait=0.0):
        return bool(select.select([pidfd], [], [], wait)[0])

    def run_engine(self, engine):
        out, timing = {}, {}
        pidfds = []
        with fixture() as lab:
            self.stage(lab)
            lab.agent(engine, heartbeat_seconds=120)
            try:
                for label, extra in self.GRACES:
                    svc, _, pidfd = self.start(lab, "plain")
                    pidfds.append(pidfd)
                    out[label] = self.stop(lab, {"id": svc["id"]} | extra)[:2]
                    out[label + "/repeat"] = self.stop(lab, {"id": svc["id"]})[:2]
                    if out[label][0] >= 400:
                        out[label + "/cleanup"] = self.stop(lab, {"id": svc["id"], "grace_s": 0})[:2]
                    out[label + "/exited"] = self.exited(pidfd, 5)
                for label, body in self.BODIES:
                    out[label] = self.stop(lab, body)[:2]

                # A TERM-ignoring leader, and a repeat while its stop drains.
                svc, _, pidfd = self.start(lab, "ignore")
                pidfds.append(pidfd)
                first = {}
                worker = threading.Thread(target=lambda: first.update(
                    result=self.stop(lab, {"id": svc["id"], "grace_s": 3, "report": True})))
                worker.start()
                time.sleep(0.4)
                out["ignore/concurrent-repeat"] = self.stop(lab, {"id": svc["id"]})[:2]
                worker.join()
                status, body, timing["ignore"] = first["result"]
                out["ignore"] = (status, body)
                out["ignore/exited"] = self.exited(pidfd, 1)

                # A group whose leader exited, leaving a member running. With
                # auto-restart off neither runtime respawns it.
                self.assertEqual(request(lab.agent_port, "PUT", "/settings", {"auto_restart": False})[0], 200)
                svc, _, pidfd = self.start(lab, "orphan")
                pidfds.append(pidfd)
                time.sleep(4)
                status, rows = request(lab.agent_port, "GET", "/services")
                out["orphan/listed"] = [(r["state"], r["alive"]) for r in rows if r["id"] == svc["id"]]
                out["orphan"] = self.stop(lab, {"id": svc["id"], "grace_s": 2, "report": True})[:2]
                out["orphan/member-exited"] = self.exited(pidfd, 1)
                self.assertEqual(request(lab.agent_port, "PUT", "/settings", {"auto_restart": True})[0], 200)

                # A stopped (SIGSTOP) leader: SIGTERM stays pending, SIGKILL lands.
                svc, _, pidfd = self.start(lab, "plain")
                pidfds.append(pidfd)
                signal.pidfd_send_signal(pidfd, signal.SIGSTOP)
                out["sigstop"] = self.stop(lab, {"id": svc["id"], "grace_s": 1, "report": True})[:2]
                out["sigstop/exited"] = self.exited(pidfd, 1)

                # Lingering stopped rows across a handoff: a repeat stop is 404
                # and the watchdog SIGKILLs only rows 15 s..1 h past stopped_at.
                lingering = {}
                for label in ("recent", "due", "expired"):
                    svc, _, pidfd = self.start(lab, "plain")
                    pidfds.append(pidfd)
                    lingering[label] = (svc, pidfd)
                lab.handoff()
                with contextlib.closing(sqlite3.connect(lab.root / "state/witchgrid-agent.db", timeout=10,
                                                        isolation_level=None)) as db:
                    for label, offset in (("recent", "-0 seconds"), ("due", "-20 seconds"),
                                          ("expired", "-2 hours")):
                        db.execute("update services set state = 'stopped', stopped_at = datetime('now', ?)"
                                   " where id = ?", (offset, lingering[label][0]["id"]))
                lab.agent(engine, heartbeat_seconds=1)
                status, rows = request(lab.agent_port, "GET", "/services")
                ids = {svc["id"]: label for label, (svc, _) in lingering.items()}
                out["lingering/listed"] = sorted((ids[r["id"]], r["state"], r["alive"])
                                                 for r in rows if r["id"] in ids)
                for label, (svc, pidfd) in lingering.items():
                    out[f"lingering/{label}/repeat"] = self.stop(lab, {"id": svc["id"], "report": True})[:2]
                out["lingering/due/exited"] = self.exited(lingering["due"][1], 12)
                time.sleep(3)
                for label in ("recent", "expired"):
                    out[f"lingering/{label}/exited"] = self.exited(lingering[label][1])
            finally:
                kill_marked_fakes(lab)
                for pidfd in pidfds:
                    os.close(pidfd)
        return out, timing

    def test_stop_payloads_reports_repeats_and_escalation(self):
        self.maxDiff = None
        (hemlock, h_time), (rust, r_time) = (self.run_engine(engine) for engine in ("hemlock", "rust"))
        # Decided: a grace no Duration holds is refused before any intent
        # (v0.9.7 accepts it and would wait on a TERM-ignoring group forever).
        self.assertEqual(hemlock.pop("huge")[0], 200)
        self.assertEqual(rust.pop("huge"), (400, {"error": "grace_s must be a finite, representable duration"}))
        self.assertEqual(hemlock.pop("huge/repeat"), (404, {"error": "not found"}))
        self.assertEqual(rust.pop("huge/repeat"), (204, None))
        self.assertEqual(rust.pop("huge/cleanup"), (404, {"error": "not found"}))
        # Decided: Rust waits the requested grace for a leader that ignores
        # SIGTERM; v0.9.7 cuts it to 1 s. Both then SIGKILL the group.
        self.assertLess(h_time["ignore"], 2.5)
        self.assertGreaterEqual(r_time["ignore"], 2.9)
        # Decided: Rust's 1 s supervisor tick SIGKILLs a group whose leader
        # exited and reaps the row; v0.9.7 keeps listing it (not alive) until
        # its heartbeat reconcile, and a stop then signals the group.
        self.assertEqual(hemlock.pop("orphan/listed"), [("running", False)])
        self.assertEqual(rust.pop("orphan/listed"), [])
        self.assertEqual(hemlock.pop("orphan")[1]["gone"], True)
        self.assertEqual(rust.pop("orphan"), (404, {"error": "not found"}))
        # Decided: a stopped row whose verified group is still present stays
        # listed as "stopping" past v0.9.7's 1 h window (its VRAM is in use).
        for runtime, expected in ((hemlock, ["due", "recent"]), (rust, ["due", "expired", "recent"])):
            listed = runtime.pop("lingering/listed")
            self.assertEqual([label for label, _, _ in listed], expected)
            self.assertTrue(all(state == "stopping" and not alive for _, state, alive in listed), listed)
        self.assertEqual(hemlock, rust)
        self.assertEqual(rust["str5"], (204, None))
        self.assertEqual(rust["str-abc"], (500, {"error": "internal"}))
        self.assertEqual(rust["no-id"], (400, {"error": "id required"}))
        self.assertEqual(rust["half-report"][1], {"pid": "<pid>", "gone": True, "killed": False,
                                                  "sigterm_unreceivable": False, "waited_s": "<waited>",
                                                  "found": True, "id": "<id>"})
        self.assertEqual(rust["ignore"][1]["killed"], True)
        self.assertEqual(rust["ignore/concurrent-repeat"], (404, {"error": "not found"}))
        for label in ("recent", "due", "expired"):
            self.assertEqual(rust[f"lingering/{label}/repeat"], (404, {"error": "not found"}))
        self.assertTrue(rust["lingering/due/exited"])
        self.assertFalse(rust["lingering/recent/exited"])
        self.assertFalse(rust["lingering/expired/exited"])


class EngineLaunchRelease(unittest.TestCase):
    def run_engine(self, engine):
        with fixture() as lab:
            stage_engines(lab)
            norm = Normalizer(lab)
            lab.agent(engine, heartbeat_seconds=120)
            models = lab.root / "models"
            out = {"created": {}, "errors": {}}
            created = {}
            for label, build in ENGINE_CASES:
                port = norm.port(available_port(), label)
                status, body = lab.call("POST", "/services", build(models, port))
                self.assertEqual(status, 201, (engine, label, body))
                created[label] = body
                rec = wait_launch(lab, body["pid"])
                self.assertEqual(lab.inspect_health(port), 200)
                out["created"][label] = norm({
                    "response": body, "launch": launch_view(rec), "row": row_view(lab.row(body["id"])),
                })
            # Same untouched placement after a pinned spawn (see divergence test).
            port = norm.port(available_port(), "untouched-after-pin")
            status, body = lab.call("POST", "/services", ENGINE_CASES[0][1](models, port) | {"profile_name": "late"})
            self.assertEqual(status, 201, body)
            out["late_cuda"] = wait_launch(lab, body["pid"])["CUDA_VISIBLE_DEVICES"]
            for label, build in ENGINE_ERRORS:
                port = norm.port(available_port(), label)
                status, body = lab.call("POST", "/services", build(models, port))
                out["errors"][label] = (status, norm(body))
            share_port = norm.port(available_port(), "share")
            out["share"] = lab.call("POST", "/services", {
                "profile": {"binary": "llama-server", "share_group": "g", "intent": {"context": 4096}},
                "model": str(models / "plain.gguf"), "port": share_port})
            out["reserved"] = lab.call("POST", "/services", {
                "profile": {"binary": "llama-server"}, "model": str(models / "plain.gguf"),
                "port": lab.agent_port})[0]
            status, listing = lab.call("GET", "/services")
            self.assertEqual(status, 200)
            mine = {entry["id"] for entry in created.values()}
            out["listing"] = sorted(
                (norm(listing_view(e)) for e in listing if e["id"] in mine), key=lambda e: e["profile"])
            # Logs: the release tail of the live service's own output.
            chat = created["chat-template"]
            status, log = request(lab.agent_port, "GET", f"/services/log/{chat['id']}", raw_response=True)
            out["log"] = (status, norm(log.decode()))
            # Stop: 204, group gone, row stopped; then a report for an absent id.
            status, _ = lab.call("POST", "/services/stop", {"id": chat["id"]})
            out["stop"] = (status, lab.row(chat["id"])["state"])
            deadline(lambda: not Path(f"/proc/{chat['pid']}").exists()
                     or stat(chat["pid"])[0] in ("Z", "X"))
            out["stop_again"] = lab.call("POST", "/services/stop", {"id": chat["id"]})[0]
            out["launch_count"] = len(launch_records(lab))
            return out

    def test_argv_env_rows_listing_logs_stop_and_errors(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        pinned = False
        for label, build in ENGINE_CASES:
            with self.subTest(case=label):
                ours, theirs = rust["created"][label], hemlock["created"][label]
                payload = build(Path("/m"), 1)
                untouched = not payload.get("gpus") and payload["profile"].get("intent", {}).get("gpu_layers") != 0
                if pinned and untouched:
                    # v0.9.7's unsetenv after an earlier pinned spawn (asserted below).
                    self.assertIsNone(theirs["launch"].pop("CUDA_VISIBLE_DEVICES"))
                    self.assertEqual(ours["launch"].pop("CUDA_VISIBLE_DEVICES"), "99")
                pinned |= bool(payload.get("gpus"))
                self.assertEqual(ours, theirs)
        self.assertEqual(rust["listing"], hemlock["listing"])
        # Spot-check the oracle's argv shapes that the comparison relies on.
        multi = hemlock["created"]["multi-gpu-split"]["launch"]
        self.assertEqual(multi["argv"][-2:], ["-ts", "0.6,0.4"])
        self.assertEqual(multi["CUDA_VISIBLE_DEVICES"], "1,0")
        self.assertEqual(hemlock["created"]["cpu-only"]["launch"]["CUDA_VISIBLE_DEVICES"], "")
        self.assertEqual(hemlock["created"]["cpu-untouched"]["launch"]["CUDA_VISIBLE_DEVICES"], "99")
        self.assertEqual(hemlock["created"]["mmproj-auto"]["launch"]["argv"][-2:],
                         ["--mmproj", "<root>/models/vl/MMPROJ-F16.gguf"])
        sd = hemlock["created"]["sd-pinned"]["launch"]
        self.assertEqual(sd["LD_LIBRARY_PATH"], "<root>/home/.witchgrid/sd-server/current/bin")
        self.assertEqual(sd["argv"][-4:], ["--listen-port", "<port:sd-pinned>", "-l", "0.0.0.0"])
        # Intentional difference: v0.9.7 mutates its own environment around
        # posix_spawn and unsets CUDA_VISIBLE_DEVICES afterwards, so a later
        # untouched spawn loses the agent's inherited value. Rust sets env per
        # child and keeps it.
        self.assertIsNone(hemlock["late_cuda"])
        self.assertEqual(rust["late_cuda"], "99")
        for label, _ in ENGINE_ERRORS:
            with self.subTest(error=label):
                self.assertEqual(rust["errors"][label], hemlock["errors"][label])
        self.assertEqual(hemlock["errors"]["whisper"],
                         (400, {"error": EMPTY_CAPS.format("whisper-server")}))
        self.assertEqual(hemlock["errors"]["piper"], (400, {"error": EMPTY_CAPS.format("piper")}))
        # No `binary` key: v0.9.7's runtime field error (services.hml:2230),
        # a 400 from the create handler; a present null is a capabilities miss.
        missing = (400, {"error": "[agent.hml:2230] Object has no field 'binary' (use ?. for optional access)"})
        self.assertEqual(hemlock["errors"]["no-binary"], missing)
        self.assertEqual(hemlock["errors"]["no-binary-intent"], missing)
        self.assertEqual(hemlock["errors"]["null-binary"], (400, {"error": EMPTY_CAPS.format("null")}))
        self.assertEqual(hemlock["errors"]["died"][0], 502)
        # Shared LoRA (ported): the release's own refusal, status and text.
        self.assertEqual(hemlock["share"][0], 409)
        self.assertTrue(hemlock["share"][1]["error"].startswith("share: "))
        self.assertEqual(hemlock["share"], (409, {"error": "share: sharing profile needs intent.parallel_slots"}))
        self.assertEqual(rust["share"], hemlock["share"])
        self.assertEqual(rust["reserved"], hemlock["reserved"])
        self.assertEqual(rust["log"], hemlock["log"])
        self.assertIn("listening on 127.0.0.1", hemlock["log"][1])
        self.assertEqual(rust["stop"], hemlock["stop"])
        self.assertEqual(hemlock["stop"], (204, "stopped"))
        self.assertEqual(rust["stop_again"], hemlock["stop_again"])
        # No refusal launched anything; the died case launched once.
        self.assertEqual(rust["launch_count"], hemlock["launch_count"])
        self.assertEqual(hemlock["launch_count"], len(ENGINE_CASES) + 2)


class EngineCapabilityVariantsRelease(unittest.TestCase):
    def run_engine(self, engine):
        with fixture() as lab:
            stage_engines(lab, fa_enum=False, tensor_split=False, sd=False)
            norm = Normalizer(lab)
            lab.agent(engine, heartbeat_seconds=120)
            models = lab.root / "models"
            out = {}
            port = norm.port(available_port(), "legacy-fa")
            status, body = lab.call("POST", "/services", {
                "profile_name": "legacy", "port": port, "model": str(models / "plain.gguf"),
                "profile": {"binary": "llama-server", "intent": {"flash_attention": True, "context": 512}}})
            self.assertEqual(status, 201, body)
            out["legacy_on"] = norm(launch_view(wait_launch(lab, body["pid"])))
            port = norm.port(available_port(), "legacy-off")
            status, body = lab.call("POST", "/services", {
                "profile_name": "legacy-off", "port": port, "model": str(models / "plain.gguf"),
                "profile": {"binary": "llama-server", "intent": {"flash_attention": False}}})
            self.assertEqual(status, 201, body)
            out["legacy_off"] = norm(launch_view(wait_launch(lab, body["pid"])))
            for label, payload in (
                ("legacy-auto", {"profile": {"binary": "llama-server", "intent": {"flash_attention": "auto"}}}),
                ("no-tensor-split", {"profile": {"binary": "llama-server"}, "gpus": [0, 1],
                                     "tensor_split": [1, 1]}),
                ("missing-sd-binary", {"profile": {"binary": "sd-server"}}),
            ):
                port = norm.port(available_port(), label)
                status, body = lab.call("POST", "/services", payload | {
                    "model": str(models / "plain.gguf"), "port": port})
                out[label] = (status, norm(body))
            out["launch_count"] = len(launch_records(lab))
        with fixture() as lab:
            # No llama-server anywhere: the boot probe yields an empty map.
            models = lab.root / "models"
            lab.agent(engine, heartbeat_seconds=120)
            out["empty-caps"] = lab.call("POST", "/services", {
                "profile": {"binary": "llama-server"}, "model": str(models / "x.gguf"),
                "port": available_port()})
        return out

    def test_legacy_dialect_missing_tensor_split_and_empty_caps(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        self.assertEqual(hemlock["legacy_on"]["argv"][:4], ["llama-server", "-fa", "-c", "512"])
        self.assertEqual(hemlock["legacy_off"]["argv"][1:3], ["-m", "<root>/models/plain.gguf"])
        for key in ("legacy_on", "legacy_off", "legacy-auto", "no-tensor-split", "empty-caps", "launch_count"):
            with self.subTest(case=key):
                self.assertEqual(rust[key], hemlock[key])
        self.assertEqual(hemlock["no-tensor-split"][0], 400)
        self.assertIn("binary does not support --tensor-split", hemlock["no-tensor-split"][1]["error"])
        self.assertEqual(hemlock["empty-caps"], (400, {"error": EMPTY_CAPS.format("llama-server")}))
        # A missing sd-server binary fails at spawn: same status; the
        # spawn error text is runtime-specific (Hemlock vs Rust io::Error).
        self.assertEqual(rust["missing-sd-binary"][0], hemlock["missing-sd-binary"][0])
        self.assertEqual(hemlock["missing-sd-binary"][0], 400)
        self.assertTrue(rust["missing-sd-binary"][1]["error"].startswith("spawn failed: "))


class EngineRestartRelease(unittest.TestCase):
    def run_engine(self, engine):
        with fixture() as lab:
            stage_engines(lab)
            norm = Normalizer(lab)
            lab.agent(engine, heartbeat_seconds=1)
            models = lab.root / "models"
            out = {}
            for label, payload in (
                ("llama", {"profile_name": "chat", "gpus": [1, 0], "tensor_split": [3, 1],
                           "model": str(models / "vl/model.gguf"),
                           "profile": {"binary": "llama-server", "__version": 5,
                                       "intent": {"context": 4096, "flash_attention": True}}}),
                ("sd", {"profile_name": "image", "gpus": [2], "model": str(models / "plain.gguf"),
                        "profile": {"binary": "sd-server", "extra_flags": ["--offload-to-cpu"]}}),
            ):
                port = norm.port(available_port(), label)
                status, first = lab.call("POST", "/services", payload | {"port": port})
                self.assertEqual(status, 201, first)
                before = launch_view(wait_launch(lab, first["pid"]))
                os.kill(first["pid"], signal.SIGKILL)

                def respawned():
                    status, listing = lab.call("GET", "/services")
                    return next((e for e in listing if e["profile"] == payload["profile_name"]
                                 and e["pid"] != first["pid"] and e["alive"]), None)
                second = deadline(respawned, limit=20)
                after = launch_view(wait_launch(lab, second["pid"]))
                self.assertEqual(after, before)
                with lab.read_db() as db:
                    states = db.execute("select state from services where id = ?", (first["id"],)).fetchall()
                # The full row set once the tick has pruned the superseded row.
                deadline(lambda: superseded_gone(lab, first["id"]))
                out[label] = norm({"argv_env": after, "row": row_view(lab.row(second["id"])),
                                   "old": [s for (s,) in states], "rows": all_rows(lab)})
            return out

    def test_watchdog_respawns_with_the_same_argv_and_env(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        for key in ("llama", "sd"):
            with self.subTest(service=key):
                # v0.9.7's prune_service_history deletes the superseded dead
                # row in the same tick; Rust now does too.
                self.assertEqual(hemlock[key].pop("old"), [])
                self.assertEqual(rust[key].pop("old"), [])
                self.assertEqual(rust[key], hemlock[key])
        self.assertEqual(hemlock["llama"]["row"]["restart_count"], 1)
        self.assertEqual(hemlock["llama"]["argv_env"]["argv"][-2:], ["-ts", "3,1"])
        # Only the respawned rows remain (llama, then llama + sd).
        self.assertEqual([r["profile"] for r in hemlock["sd"]["rows"]], ["chat", "image"])


class EngineHandoffRelease(unittest.TestCase):
    PAYLOADS = (
        ("llama", lambda m: {"profile_name": "chat", "gpus": [1], "model": str(m / "vl/model.gguf"),
                             "profile": {"binary": "llama-server", "intent": {"context": 4096}}}),
        ("sd", lambda m: {"profile_name": "image", "gpus": [0], "model": str(m / "plain.gguf"),
                          "profile": {"binary": "sd-server"}}),
        ("cpu", lambda m: {"profile_name": "cpu", "model": str(m / "plain.gguf"),
                           "profile": {"binary": "llama-server", "intent": {"gpu_layers": 0}}}),
    )

    def check(self, first, second):
        with fixture() as lab:
            stage_engines(lab)
            models = lab.root / "models"
            lab.agent(first, heartbeat_seconds=1)
            created = {}
            for label, build in self.PAYLOADS:
                status, body = lab.call("POST", "/services", build(models) | {"port": available_port()})
                self.assertEqual(status, 201, body)
                wait_launch(lab, body["pid"])
                created[label] = (body, stat(body["pid"]), lab.row(body["id"]))
            launches = len(launch_records(lab))
            lab.handoff()
            lab.agent(second, heartbeat_seconds=1)
            time.sleep(2.5)  # several watchdog ticks: nothing may relaunch.

            def adopted():
                status, listing = lab.call("GET", "/services")
                by_id = {e["id"]: e for e in listing}
                return all(by_id.get(body["id"], {}).get("alive") for body, _, _ in created.values()) and by_id
            listing = deadline(adopted)
            for label, (body, leader, row) in created.items():
                with self.subTest(direction=f"{first}->{second}", service=label):
                    self.assertEqual(listing[body["id"]]["pid"], body["pid"])
                    self.assertEqual(stat(body["pid"]), leader)
                    self.assertNotIn("identity_error", listing[body["id"]])
                    self.assertEqual(row_view(lab.row(body["id"])), row_view(row))
            self.assertEqual(len(launch_records(lab)), launches)
            for label, (body, _, _) in created.items():
                status, report = lab.call("POST", "/services/stop",
                                          {"id": body["id"], "grace_s": 2, "report": True})
                self.assertEqual(status, 200, (label, report))
                self.assertTrue(report["gone"])
                self.assertEqual(lab.row(body["id"])["state"], "stopped")
            self.assertEqual(len(launch_records(lab)), launches)

    def test_hemlock_launch_adopted_and_stopped_by_rust(self):
        self.check("hemlock", "rust")

    def test_rust_launch_adopted_and_stopped_by_hemlock(self):
        self.check("rust", "hemlock")


class TakeoverRelease(unittest.TestCase):
    """Sequential owner swaps over one data dir/DB/HOME. Workloads must
    survive agent-only restarts with the same identity in both directions."""

    PAYLOADS = (
        ("llama", lambda m, p: {"profile_name": "chat", "port": p, "model": str(m / "plain.gguf"),
                                "profile": {"binary": "llama-server", "intent": {"context": 4096}}}),
        ("sd", lambda m, p: {"profile_name": "image", "port": p, "gpus": [0], "model": str(m / "plain.gguf"),
                             "profile": {"binary": "sd-server"}}),
        ("local", lambda m, p: placement(p, [])),
    )

    def snapshot(self, lab, created):
        status, listing = lab.call("GET", "/services")
        self.assertEqual(status, 200)
        by_id = {e["id"]: e for e in listing}
        out = {}
        for label, body in created.items():
            entry = by_id.get(body["id"])
            self.assertIsNotNone(entry, (label, listing))
            out[label] = {
                "listing": (entry["alive"], entry["state"], entry["port"], entry["pid"], entry["profile_fp"]),
                "leader": stat(body["pid"]),
                "row": row_view(lab.row(body["id"])),
            }
        return out

    def traffic(self, lab, created):
        for label, body in created.items():
            if label == "local":
                self.assertEqual(lab.inspect(body["port"])["pgid"], body["pid"])
            else:
                self.assertEqual(request(body["port"], "GET", "/health")[0], 200)

    def spawn_count(self, lab):
        return len(launch_records(lab)), len(list((lab.root / "work").glob("process-*.json")))

    def stop_all(self, lab, created):
        for label, body in created.items():
            status, report = lab.call("POST", "/services/stop", {"id": body["id"], "grace_s": 2, "report": True})
            self.assertEqual(status, 200, (label, report))
            self.assertTrue(report["gone"], (label, report))
            self.assertEqual(lab.row(body["id"])["state"], "stopped")
            with self.assertRaises(OSError):
                os.killpg(body["pid"], 0)
            status, _ = request(lab.agent_port, "GET", f"/services/log/{body['id']}", raw_response=True)
            self.assertEqual(status, 200, label)

    def swap(self, owners, *, hard=False, edit=False):
        with fixture() as lab:
            stage_engines(lab)
            models = lab.root / "models"
            sentinel_port = available_port()
            sentinel = lab.start_sentinel(sentinel_port)
            local_port = available_port()
            lab.declare(local_port, "first-owner")
            lab.agent(owners[0], heartbeat_seconds=1)
            created = {}
            for label, build in self.PAYLOADS:
                port = local_port if label == "local" else available_port()
                status, body = lab.call("POST", "/services", build(models, port))
                self.assertEqual(status, 201, (label, body))
                if label != "local":
                    wait_launch(lab, body["pid"])
                body["port"] = port
                created[label] = body
            self.traffic(lab, created)
            before = self.snapshot(lab, created)
            spawned = self.spawn_count(lab)
            for owner in owners[1:]:
                if hard:
                    lab.owner.kill()
                    lab.owner.wait(timeout=4)
                    lab.owner = None
                    wal = lab.root / "state/witchgrid-agent.db-wal"
                    self.assertTrue(not wal.exists() or wal.stat().st_size >= 0)
                else:
                    lab.handoff()
                self.traffic(lab, created)  # direct traffic with no owner at all
                if edit:
                    lab.declare(local_port, f"edited-before-{owner}")
                lab.agent(owner, heartbeat_seconds=1)
                time.sleep(2.5)  # several watchdog ticks: nothing may relaunch
                self.traffic(lab, created)
                self.assertEqual(self.snapshot(lab, created), before, owner)
                self.assertEqual(self.spawn_count(lab), spawned, owner)
                # Adopted as-is: the running worker keeps its launch environment.
                self.assertEqual(lab.inspect(local_port)["DEVICE"], "first-owner")
            self.assertEqual(lab.inspect(sentinel_port), sentinel)
            self.stop_all(lab, created)
            self.assertEqual(lab.inspect(sentinel_port), sentinel)
            if edit:
                # The edit applies on the next start only.
                status, body = lab.call("POST", "/services", placement(local_port, []))
                self.assertEqual(status, 201, body)
                self.assertEqual(lab.inspect(local_port)["DEVICE"], f"edited-before-{owners[-1]}")
                lab.call("POST", "/services/stop", {"id": body["id"], "grace_s": 2})

    def test_mixed_engines_hemlock_rust_hemlock(self):
        self.swap(("hemlock", "rust", "hemlock"))

    def test_mixed_engines_rust_hemlock_rust(self):
        self.swap(("rust", "hemlock", "rust"))

    def test_rust_to_rust(self):
        self.swap(("rust", "rust"))

    def test_declaration_edited_between_owners(self):
        self.swap(("hemlock", "rust"), edit=True)
        self.swap(("rust", "hemlock"), edit=True)

    def test_kill9_owner_with_wal_both_directions(self):
        self.swap(("hemlock", "rust"), hard=True)
        self.swap(("rust", "hemlock"), hard=True)

    def second_owner(self, lab, engine):
        port = available_port()
        env = lab.env() | {
            "WITCHGRID_CP_URL": f"http://127.0.0.1:{lab.cp_port}",
            "WITCHGRID_AGENT_URL": f"http://127.0.0.1:{port}", "WITCHGRID_AGENT_HOST": "127.0.0.1",
            "WITCHGRID_AGENT_PORT": str(port), "WITCHGRID_NODE_ID": NODE, "WITCHGRID_HEARTBEAT_SECONDS": "1",
            "WITCHGRID_DATA_DIR": str(lab.root / "state"),
            "WITCHGRID_LOCAL_SERVICES": str(lab.root / "declarations"),
            "WITCHGRID_MODEL_DIR": str(lab.root / "models"),
        }
        log = lab.root / f"second-{engine}.log"
        with log.open("wb") as out:
            proc = subprocess.Popen([lab.oracle if engine == "hemlock" else RUST], env=env, cwd=lab.root,
                                    stdin=subprocess.DEVNULL, stdout=out, stderr=out)
        try:
            def settled():
                if proc.poll() is not None:
                    return ("exited", proc.returncode)
                with contextlib.suppress(OSError):
                    if request(port, "GET", "/healthz", timeout=1)[0] == 200:
                        return ("serving", None)
                return None
            return deadline(settled), log.read_text(errors="replace")
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=4)

    def test_second_writer_while_first_owner_runs(self):
        results = {}
        for first in ("hemlock", "rust"):
            with fixture() as lab:
                port = available_port()
                lab.declare(port, "first")
                lab.agent(first, heartbeat_seconds=1)
                status, body = lab.call("POST", "/services", placement(port, []))
                self.assertEqual(status, 201, body)
                leader = stat(body["pid"])
                for second in ("hemlock", "rust"):
                    results[(first, second)] = self.second_owner(lab, second)
                    self.assertEqual(stat(body["pid"]), leader)
                self.assertEqual(len(list((lab.root / "work").glob("process-*.json"))), 2)
                lab.call("POST", "/services/stop", {"id": body["id"], "grace_s": 2})
        # Rust refuses to be a second writer next to any live owner.
        for first in ("hemlock", "rust"):
            outcome, log = results[(first, "rust")]
            self.assertEqual(outcome[0], "exited", (first, log))
            self.assertNotEqual(outcome[1], 0)
            self.assertIn("another agent", log)
        # Decided: v0.9.7 has no owner lock and serves as a second writer.
        self.assertEqual(results[("hemlock", "hemlock")][0], ("serving", None))
        self.assertEqual(results[("rust", "hemlock")][0], ("serving", None))

    def test_backup_restored_over_live_replacement(self):
        results = {}
        for engine in ("hemlock", "rust"):
            with fixture() as lab:
                port = available_port()
                lab.declare(port, "original")
                lab.agent(engine, heartbeat_seconds=1)
                status, old = lab.call("POST", "/services", placement(port, []))
                self.assertEqual(status, 201, old)
                lab.handoff()
                backup = lab.root / "backup.db"
                with contextlib.closing(sqlite3.connect(lab.root / "state/witchgrid-agent.db")) as src, \
                        contextlib.closing(sqlite3.connect(backup)) as dst:
                    src.backup(dst)
                lab.agent(engine, heartbeat_seconds=1)
                self.assertEqual(lab.call("POST", "/services/stop", {"id": old["id"], "grace_s": 2})[0], 204)
                lab.declare(port, "replacement")
                status, new = lab.call("POST", "/services", placement(port, []))
                self.assertEqual(status, 201, new)
                replacement = stat(new["pid"])
                lab.handoff()
                state = lab.root / "state"
                for suffix in ("-wal", "-shm"):
                    (state / f"witchgrid-agent.db{suffix}").unlink(missing_ok=True)
                shutil.copyfile(backup, state / "witchgrid-agent.db")
                lab.agent(engine, heartbeat_seconds=1)
                time.sleep(3)  # watchdog ticks against the stale row
                # The live replacement is never signaled or duplicated.
                self.assertEqual(stat(new["pid"]), replacement)
                self.assertEqual(lab.inspect(port)["DEVICE"], "replacement")
                status, listing = lab.call("GET", "/services")
                results[engine] = {
                    "stale_listed": [(e["alive"], e["state"]) for e in listing if e["id"] == old["id"]],
                    "markers": len(list((lab.root / "work").glob("process-*.json"))),
                }
                kill_marked_fakes(lab)
        # Neither runtime adopts or signals the live replacement. Decided:
        # v0.9.7 keeps respawning the restored stale row onto the occupied
        # port (each attempt starts a duplicate wrapper that fails to bind);
        # Rust starts nothing over a live listener.
        self.assertEqual(results["rust"]["stale_listed"], results["hemlock"]["stale_listed"])
        self.assertEqual(results["rust"]["stale_listed"], [(False, "running")])
        self.assertEqual(results["rust"]["markers"], 4)
        self.assertGreater(results["hemlock"]["markers"], 4)

    # ── wrapper-exec takeover: the engine binary is a #!/bin/sh wrapper ──

    WRAPPERS = {
        # Runs the real (fake) engine as its child and waits: the row PID is
        # the shell; the listener is a grandchild in the shell's group.
        "child": "#!/bin/sh\n{engine} \"$@\"\nstatus=$?\nexit $status\n",
        # Replaces itself with the engine: the row PID is the engine.
        "exec": "#!/bin/sh\nexec {engine} \"$@\"\n",
    }

    # v0.9.7 reconcile_services_locked, after a respawn whose child died
    # within SPAWN_FAILURE_GRACE_SECONDS: printed once the row's
    # restart_count is updated. The pid is the spawned leader (the duplicate
    # wrapper shell), the pgid in that attempt's launch record.
    RELEASE_ATTEMPT_DONE = re.compile(
        r"^\[watchdog\] failed to restart chat \(attempt \d+\): spawn died immediately \(pid (\d+) exited",
        re.MULTILINE)

    def settle_release_attempts(self, lab, leader, owner):
        """Wait until the current v0.9.7 owner has finished one respawn
        attempt and every attempt launched so far (by any owner) is finished.

        A v0.9.7 attempt is a launch record (the duplicate engine starts
        and dies on the bound port) followed, SPAWN_FAILURE_GRACE_SECONDS
        (2 s) later, by the restart_count bump and the line above. A view
        taken inside those 2 s sees one more spawn than restarts. A fixed
        sleep also lets a variable number of attempts in, and the
        crash-loop guard parks the row as 'failed' at the sixth. After the
        owner's first completed attempt, its heartbeat_loop sleeps a full
        interval (1 s) before the next tick, so the view and the handoff
        that follow land while no attempt is in flight. That covers the
        current owner; a kill also loses nothing, because every earlier
        attempt is finished."""
        if owner != "hemlock":
            return

        def settled():
            done = {int(pid) for path in lab.logs
                    for pid in self.RELEASE_ATTEMPT_DONE.findall(path.read_text(errors="replace"))}
            mine = self.RELEASE_ATTEMPT_DONE.findall(lab.logs[-1].read_text(errors="replace"))
            launched = {r["pgid"] for r in launch_records(lab).values() if r["pgid"] != leader}
            return bool(mine) and launched <= done
        deadline(settled, limit=30)

    @staticmethod
    def adopt_wrapper(pid):
        """The wrapper is reparented to this (subreaper) test process when its
        agent exits; reap it on exit as init would, by pidfd only."""
        with contextlib.suppress(ProcessLookupError, FileNotFoundError):
            fd = os.pidfd_open(pid)
            if proc_stat(pid)[0] != os.getpid():
                os.close(fd)
                return

            def wait():
                with contextlib.suppress(ChildProcessError):
                    os.waitid(os.P_PIDFD, fd, os.WEXITED)
                os.close(fd)
            threading.Thread(target=wait, daemon=True).start()

    def wrapper_run(self, owners, *, wrapper="child", hard=False):
        """One owner sequence over a wrapper engine. Returns the normalized
        outcome per owner step (adoption, identity, listing, row, spawns,
        traffic) and the stop result, for comparison across sequences."""
        with fixture() as lab:
            stage_engines(lab, llama=False, sd=False)
            engine = lab.root / "engine/llama-server"
            build_fake_engine(lab, engine)
            script = lab.root / "bin/llama-server"
            script.write_text(self.WRAPPERS[wrapper].format(engine=engine))
            script.chmod(0o700)
            norm = Normalizer(lab)
            port = norm.port(available_port(), "engine")
            lab.agent(owners[0], heartbeat_seconds=1)
            status, body = lab.call("POST", "/services", {
                "profile_name": "chat", "port": port, "model": str(lab.root / "models/plain.gguf"),
                "profile": {"binary": "llama-server", "intent": {"context": 4096}}})
            self.assertEqual(status, 201, body)
            leader = body["pid"]

            def engine_record():
                return next((r for r in launch_records(lab).values() if r["pgid"] == leader), None)

            rec = deadline(engine_record)
            if wrapper == "exec":
                self.assertEqual(rec["pid"], leader)
            else:
                self.assertNotEqual(rec["pid"], leader)
                self.assertEqual((rec["pgid"], rec["sid"]), (leader, leader))
                self.assertEqual(proc_stat(rec["pid"])[0], leader)  # grandchild of the agent
            self.assertEqual(request(port, "GET", "/health")[0], 200)
            identity = (stat(leader)[3], stat(rec["pid"])[3])

            def view():
                status, listing = lab.call("GET", "/services")
                self.assertEqual(status, 200)
                entries = [listing_view(e) for e in listing if e["id"] == body["id"]]
                new_rows = [r for r in all_rows(lab) if r["id"] != body["id"]]
                return norm({
                    "listing": entries, "row": row_view(lab.row(body["id"])), "other_rows": new_rows,
                    "listed_ids": len(listing),
                    "leader": stat(leader), "engine": stat(rec["pid"]),
                    "spawns": len(launch_records(lab)),
                    "health": request(port, "GET", "/health")[0],
                })

            # A v0.9.7 owner of a non-exec wrapper respawns it every tick
            # (see assert_child_wrapper_steps); views are taken only between
            # its attempts.
            settle = wrapper == "child"
            if settle:
                self.settle_release_attempts(lab, leader, owners[0])
            steps = [view()]
            for owner in owners[1:]:
                if hard:
                    lab.owner.kill()
                    lab.owner.wait(timeout=4)
                    lab.owner = None
                else:
                    lab.handoff()
                self.assertEqual(request(port, "GET", "/health")[0], 200)  # no owner at all
                self.adopt_wrapper(leader)
                lab.agent(owner, heartbeat_seconds=1)
                if settle and owner == "hemlock":
                    self.settle_release_attempts(lab, leader, owner)
                else:
                    time.sleep(2.5)  # several watchdog ticks
                steps.append(view())
            status, report = request(lab.agent_port, "POST", "/services/stop",
                                     {"id": body["id"], "grace_s": 2, "report": True}, timeout=30)
            def dead(pid, ticks):
                try:
                    state = stat(pid)
                except (FileNotFoundError, ProcessLookupError):
                    return True
                return state[0] in ("Z", "X") or state[3] != ticks

            gone = {}
            for name, pid, ticks in (("wrapper", leader, identity[0]), ("engine", rec["pid"], identity[1])):
                until = time.monotonic() + 4
                while not dead(pid, ticks) and time.monotonic() < until:
                    time.sleep(0.05)
                gone[name] = dead(pid, ticks)
            group = True
            with contextlib.suppress(ProcessLookupError):
                os.killpg(leader, 0)
                group = False
            stop = norm({"status": status, "report": report, "gone": gone, "group_gone": group,
                         "state": lab.row(body["id"])["state"], "port_closed": port_closed(port)})
            kill_marked_fakes(lab)
            return {"steps": steps, "stop": stop}

    @staticmethod
    def wrapper_summary(run):
        """Per owner step after the first: what changed against the first
        owner's view. The stop result drops only its timing."""
        first = run["steps"][0]
        steps = []
        for prev, step in zip(run["steps"], run["steps"][1:]):
            steps.append({
                "listing": step["listing"] == first["listing"],
                "row": {k: v for k, v in step["row"].items() if k != "restart_count"}
                == {k: v for k, v in first["row"].items() if k != "restart_count"},
                "identity": (step["leader"], step["engine"]) == (first["leader"], first["engine"]),
                "spawned": step["spawns"] - prev["spawns"],
                "restarts": step["row"]["restart_count"] - prev["row"]["restart_count"],
                "health": step["health"], "other_rows": step["other_rows"], "listed": step["listed_ids"],
            })
        stop = dict(run["stop"], report={k: v for k, v in run["stop"]["report"].items() if k != "waited_s"})
        return steps, stop

    ADOPTED = {"listing": True, "row": True, "identity": True, "health": 200, "other_rows": [], "listed": 1}
    STOPPED = {"status": 200, "report": {"pid": "<pid:0>", "gone": True, "killed": False,
                                         "sigterm_unreceivable": False, "found": True, "id": "<id:0>"},
               "gone": {"wrapper": True, "engine": True}, "group_gone": True, "state": "stopped",
               "port_closed": True}
    UNVERIFIED = "legacy leader executable or argv does not match the persisted launch"

    def assert_child_wrapper_steps(self, owners, steps):
        """Every owner keeps the same workload (ID, PID/PGID/SID/start of the
        shell and of the listening grandchild, listing, durable row, traffic,
        no new row). Spawn attempts differ by owner: Rust recognizes the
        shell leader as the launched engine and starts nothing; v0.9.7's
        `proc_runs_binary` only looks for "llama-server" in argv[0], which is
        "/bin/sh" for a non-exec wrapper, so every v0.9.7 start reproduces the
        release defect: duplicate respawns of the live row that die on the
        bound port (restart_count counts them; the original keeps serving)."""
        self.assertEqual(len(steps), len(owners) - 1)
        for owner, step in zip(owners[1:], steps):
            self.assertEqual({k: step[k] for k in self.ADOPTED}, self.ADOPTED, (owners, owner, step))
            if owner == "rust":
                self.assertEqual((step["spawned"], step["restarts"]), (0, 0), (owners, step))
            else:
                self.assertGreaterEqual(step["spawned"], 1, (owners, step))
                self.assertEqual(step["restarts"], step["spawned"], (owners, step))

    def test_wrapper_child_engine_takeover_equals_release(self):
        base_steps, base_stop = self.wrapper_summary(self.wrapper_run(("hemlock", "hemlock", "hemlock")))
        self.assert_child_wrapper_steps(("hemlock", "hemlock", "hemlock"), base_steps)
        self.assertEqual(base_stop, self.STOPPED)
        for owners in (("hemlock", "rust", "hemlock"), ("rust", "hemlock", "rust"), ("rust", "rust")):
            steps, stop = self.wrapper_summary(self.wrapper_run(owners))
            self.assert_child_wrapper_steps(owners, steps)
            # Stop after the swap kills the whole group: shell and grandchild.
            self.assertEqual(stop, base_stop, owners)

    def test_wrapper_child_engine_kill9_both_directions(self):
        base_steps, base_stop = self.wrapper_summary(self.wrapper_run(("hemlock", "hemlock"), hard=True))
        self.assert_child_wrapper_steps(("hemlock", "hemlock"), base_steps)
        self.assertEqual(base_stop, self.STOPPED)
        for owners in (("hemlock", "rust"), ("rust", "hemlock")):
            steps, stop = self.wrapper_summary(self.wrapper_run(owners, hard=True))
            self.assert_child_wrapper_steps(owners, steps)
            self.assertEqual(stop, base_stop, owners)

    def test_wrapper_exec_engine_takeover(self):
        """An `exec` wrapper: the row PID becomes the real engine ELF.
        v0.9.7 adopts it everywhere (argv[0] is the engine path). Rust adopts
        its own launches (recorded identity), but refuses a v0.9.7-made row:
        the leader's executable/argv is not what was launched (the script),
        so it lists the row as not alive with `identity_error`, starts
        nothing, and refuses to signal it. Decided (fail-closed adoption)."""
        base = self.wrapper_run(("hemlock", "hemlock", "hemlock"), wrapper="exec")
        base_steps, base_stop = self.wrapper_summary(base)
        clean = dict(self.ADOPTED, spawned=0, restarts=0)
        self.assertEqual(base_steps, [clean, clean])
        self.assertEqual(base_stop, self.STOPPED)
        steps, stop = self.wrapper_summary(self.wrapper_run(("rust", "hemlock", "rust"), wrapper="exec"))
        self.assertEqual((steps, stop), (base_steps, base_stop))
        run = self.wrapper_run(("hemlock", "rust", "hemlock"), wrapper="exec")
        steps, stop = self.wrapper_summary(run)
        self.assertEqual(steps, [dict(clean, listing=False), clean])
        self.assertEqual(stop, base_stop)
        # The exact listing difference under Rust.
        first, under_rust = run["steps"][0]["listing"], run["steps"][1]["listing"]
        self.assertEqual(under_rust, [dict(first[0], alive=False, identity_error=self.UNVERIFIED)])
        # Stop while Rust owns the v0.9.7 row: refused, nothing signalled.
        run = self.wrapper_run(("hemlock", "rust"), wrapper="exec")
        steps, stop = self.wrapper_summary(run)
        self.assertEqual(steps, [dict(clean, listing=False)])
        self.assertEqual(stop, {
            "status": 409, "report": {"error": f"refusing to signal an unverified group: {self.UNVERIFIED}"},
            "gone": {"wrapper": False, "engine": False}, "group_gone": False, "state": "running",
            "port_closed": False})


# ── shared-base LoRA ────────────────────────────────────────────────────────

SHARE_KEY = re.compile(r"\b([a-z0-9._-]+)#[0-9a-f]{12}\b")


class SharedNormalizer(Normalizer):
    """Normalizer plus: share keys (a key hashes the model path, which holds
    the per-run temp root, so its digest differs by construction), the
    member view's server_id (a service ID), the fake upstream's server_pid
    (a PID), and stop waits (wall-clock)."""

    def __init__(self, lab):
        super().__init__(lab)
        self.keys = {}

    def internal(self, base):
        # Shared servers take loopback ports from WITCHGRID_SHARED_PORT_BASE up.
        for offset in range(20):
            self.port(base + offset, f"internal+{offset}")

    def label(self, name, *, id=None, pid=None):
        # Name IDs and PIDs by role, so the labels do not depend on the order
        # each agent happens to serialize (and so traverse) its JSON keys.
        if id is not None:
            self.ids[id] = f"<id:{name}>"
        if pid is not None:
            self.pids[pid] = f"<pid:{name}>"

    def __call__(self, value, key=None):
        if isinstance(value, tuple):
            return [self(v) for v in value]
        if key == "waited_s" and isinstance(value, (int, float)):
            return "<secs>"
        if key in ("server_id", "member_id") and isinstance(value, str):
            return self.ids.setdefault(value, f"<id:{len(self.ids)}>")
        if key in ("server_pid", "agent_pid") and isinstance(value, int):
            return self.pids.setdefault(value, f"<pid:{len(self.pids)}>")
        if isinstance(value, str):
            value = SHARE_KEY.sub(
                lambda m: self.keys.setdefault(m.group(0), f"{m.group(1)}#<key:{len(self.keys)}>"), value)
        return super().__call__(value, key)


def stage_shared(lab, *, cram=True):
    build_fake_engine(lab, lab.root / "bin/llama-server", lora=True, cram=cram)
    for name in ("base.gguf", "other.gguf"):
        (lab.root / "models" / name).write_bytes(b"not a real gguf")
    (lab.root / "loras").mkdir()
    for name in ("luna.gguf", "riko.gguf"):
        (lab.root / "loras" / name).write_bytes(b"")


def shared_port_base():
    """A run of 20 free loopback ports for the agents' internal servers."""
    while True:
        base = 20000 + secrets.randbelow(35000)
        try:
            with contextlib.ExitStack() as held:
                for port in range(base, base + 20):
                    sock = held.enter_context(socket.socket())
                    sock.bind(("127.0.0.1", port))
            return base
        except OSError:
            continue


def share_profile(lab, name):
    loras = lab.root / "loras"
    intent = {"context": 4096, "parallel_slots": 2, "gpu_layers": 0, "flash_attention": True}
    common = {"binary": "llama-server", "kv_type": "f16", "share_group": "spark"}
    return {
        "luna": common | {"__version": 3, "intent": intent, "extra_flags": ["--jinja", "--lora", str(loras / "luna.gguf")]},
        "fam": common | {"intent": intent, "extra_flags": ["--jinja"]},
        "riko": common | {"intent": intent | {"context": 8192, "parallel_slots": 1},
                          "extra_flags": ["--jinja", "-a", "riko-narrator"],
                          "lora": [{"path": str(loras / "riko.gguf"), "scale": 0.5}]},
        "bad": common | {"intent": intent | {"parallel_slots": 1}, "extra_flags": []},
    }[name]


def share_payload(lab, name, port, **extra):
    return {"profile_name": f"{name}-t", "port": port, "model": str(lab.root / "models/base.gguf"),
            "profile": share_profile(lab, name)} | extra


SHARE_ERRORS = (
    ("no-slots", lambda L: {"binary": "llama-server", "share_group": "spark", "intent": {"context": 4096}}),
    ("bad-group", lambda L: {"share_group": "Bad Name", "intent": {"context": 1, "parallel_slots": 1}}),
    ("colon-path", lambda L: {"share_group": "spark", "intent": {"context": 1, "parallel_slots": 1},
                              "lora": f"{L}/a:b.gguf"}),
    ("refused-flag", lambda L: {"share_group": "spark", "intent": {"context": 1, "parallel_slots": 1},
                                "extra_flags": ["-c", "8192"]}),
    ("lora-type", lambda L: {"share_group": "spark", "intent": {"context": 1, "parallel_slots": 1}, "lora": 5}),
    ("duplicate", lambda L: {"share_group": "spark", "intent": {"context": 1, "parallel_slots": 1},
                             "lora": f"{L}/luna.gguf", "extra_flags": ["--lora", f"{L}/luna.gguf"]}),
    ("zero-slots", lambda L: {"share_group": "spark", "intent": {"context": 1, "parallel_slots": 0}}),
    ("no-binary-caps", lambda L: {"binary": None, "share_group": "spark",
                                  "intent": {"context": 1, "parallel_slots": 1}}),
)


def raw_http(port, data, *, timeout=8):
    with socket.create_connection(("127.0.0.1", port), timeout=timeout) as sock:
        sock.sendall(data)
        chunks = []
        while True:
            try:
                chunk = sock.recv(65536)
            except ConnectionResetError:
                break
            if not chunk:
                break
            chunks.append(chunk)
    return b"".join(chunks)


def fake_requests(lab):
    records = []
    for path in (lab.root / "work").glob("request-*.json"):
        with contextlib.suppress(FileNotFoundError):
            records.append(json.loads(path.read_text()))
    return sorted(records, key=lambda r: r["t"])


def port_closed(port):
    try:
        socket.create_connection(("127.0.0.1", port), timeout=1).close()
        return False
    except OSError:
        return True


def process_gone(pid):
    try:
        return stat(pid)[0] in ("Z", "X")
    except (FileNotFoundError, ProcessLookupError):
        return True


def shared_servers(lab):
    status, listing = lab.call("GET", "/services")
    return [e for e in listing if (e.get("shared") or {}).get("role") == "server" and e["state"] == "running"]


FP_FIELDS = ("binary", "context", "default_model", "extra_flags", "intent", "kv_type",
             "local_service", "lora", "model_alias", "share_group")


def profile_fp(profile_json):
    """The v0.9.7 fingerprint (agent/fingerprint.hml) for the ASCII, integer-
    only profiles used here; FingerprintCorpus pins the general algorithm."""
    profile = json.loads(profile_json)
    fields = {f: profile[f] for f in FP_FIELDS if profile.get(f) is not None
              and not (f == "intent" and profile[f] == {}) and not (f == "extra_flags" and profile[f] == [])}
    canonical = json.dumps(fields, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(canonical.encode()).hexdigest()[:16]


def shared_listing(lab, norm):
    status, listing = lab.call("GET", "/services")
    assert status == 200, listing
    entries = []
    for entry in map(listing_view, listing):
        # profile_fp hashes profile_json, which holds the temp root: check it
        # against the row's own profile_json, then compare that profile_json.
        expected = profile_fp(lab.row(entry["id"])["profile_json"])
        if entry.get("profile_fp") == expected:
            entry["profile_fp"] = "<fp of profile_json>"
        entries.append(norm(entry))
    # Same-second rows tie on started_at; compare as a set in a stable order.
    return sorted(entries, key=lambda e: json.dumps(e, sort_keys=True))


def post(path, body, *, headers=()):
    data = body if isinstance(body, bytes) else json.dumps(body).encode()
    head = [f"POST {path} HTTP/1.1", "Host: client", "Content-Type: application/json", *headers,
            f"Content-Length: {len(data)}", "Connection: close"]
    return ("\r\n".join(head) + "\r\n\r\n").encode() + data


def get(path, *, version="HTTP/1.1"):
    return f"GET {path} {version}\r\nHost: client\r\nConnection: close\r\n\r\n".encode()


class SharedTraffic:
    """Exchanges through a member port, with what the fake upstream saw."""

    def __init__(self, lab, norm):
        self.lab, self.norm, self.seen = lab, norm, 0

    def __call__(self, port, data):
        response = raw_http(port, data)
        records = fake_requests(self.lab)
        upstream = [{k: r[k] for k in ("server_pid", "method", "target", "head", "body")}
                    for r in records[self.seen:]]
        for r in upstream:
            r["head"] = pin_content_length(r["head"], r["body"].encode(), f"upstream {r['target']}")
        self.seen = len(records)
        # The client-side answer is compared semantically (assert_parity);
        # what the upstream received stays exact after normalization.
        return {"response": parse_response(response, norm=self.norm, what=f"port {port} {data[:40]!r}"),
                "upstream": self.norm(upstream)}


class SharedLoraJoinRelease(unittest.TestCase):
    """Membership, rows, listing and errors through the release's lifecycle:
    first join, restarts with the loading window, conflicting settings,
    covered rejoin without restart, leaves, last leave and GPU-keyed servers."""

    def join_with_loading(self, lab, payload, watch_port):
        """Join while polling another member's port. Returns the 503 bodies
        seen. Which reasons appear is a timing window (the old server's row
        stays 'running' until its group is gone, then no row exists until the
        replacement passes its spawn check), so the caller compares the set
        against the two reasons rather than one sample."""
        result = {}
        thread = threading.Thread(target=lambda: result.update(join=lab.call("POST", "/services", payload)))
        thread.start()
        loading = []
        while thread.is_alive():
            with contextlib.suppress(OSError, http.client.HTTPException):
                status, body = request(watch_port, "GET", "/health", timeout=2)
                if status == 503 and body not in loading:
                    loading.append(body)
            time.sleep(0.03)
        thread.join()
        return result["join"], loading

    def run_engine(self, engine):
        with fixture() as lab:
            stage_shared(lab)
            norm = SharedNormalizer(lab)
            base = shared_port_base()
            norm.internal(base)
            lab.agent(engine, heartbeat_seconds=1, extra_env={"WITCHGRID_SHARED_PORT_BASE": str(base)})
            loras = lab.root / "loras"
            ports = {label: norm.port(available_port(), label)
                     for label in ("luna", "fam", "riko", "bad", "error", "luna-gpu", "fam-gpu")}
            out = {"errors": {}}
            for label, build in SHARE_ERRORS:
                out["errors"][label] = norm(lab.call("POST", "/services", {
                    "profile_name": label, "port": ports["error"], "model": str(lab.root / "models/base.gguf"),
                    # Every case names its binary: v0.9.7 dereferences profile.binary
                # before the share rules, so a missing one is a runtime error.
                "profile": {"binary": "llama-server"} | build(loras)}))
            self.assertEqual(launch_records(lab), {})

            status, luna = lab.call("POST", "/services", share_payload(lab, "luna", ports["luna"]))
            self.assertEqual(status, 201, luna)
            [first] = shared_servers(lab)
            norm.label("agent", pid=lab.owner.pid)
            norm.label("luna", id=luna["id"])
            norm.label("server-1", id=first["id"], pid=first["pid"])
            out["first"] = norm({
                "response": luna, "server_launch": launch_view(wait_launch(lab, first["pid"])),
                "server_row": row_view(lab.row(first["id"])), "member_row": row_view(lab.row(luna["id"])),
                "listing": shared_listing(lab, norm)})
            status, log = request(lab.agent_port, "GET", f"/services/log/{luna['id']}", raw_response=True)
            out["member_log"] = (status, norm(log.decode()))

            (status, fam), loading = self.join_with_loading(lab, share_payload(lab, "fam", ports["fam"]), ports["luna"])
            self.assertEqual(status, 201, fam)
            [second] = shared_servers(lab)
            self.assertNotEqual(second["pid"], first["pid"])
            norm.label("fam", id=fam["id"])
            norm.label("server-2", id=second["id"], pid=second["pid"])
            deadline(lambda: process_gone(first["pid"]))
            reasons = {"shared llama-server for this member is not running",
                       "shared llama-server not accepting connections yet"}
            self.assertTrue(loading, "no 503 seen on the other member's port during the restart")
            for body in loading:
                self.assertEqual(set(body["error"]) - {"witchgrid"}, {"code", "message", "type"}, body)
                self.assertIn(body["error"]["witchgrid"], reasons, body)
            out["restart"] = norm({
                "response": fam,
                "loading": sorted({json.dumps({**b, "error": {**b["error"], "witchgrid": "<reason>"}})
                                   for b in loading}), "server_launch": launch_view(wait_launch(lab, second["pid"])),
                "server_row": row_view(lab.row(second["id"])), "listing": shared_listing(lab, norm)})

            out["conflict"] = norm(lab.call("POST", "/services", share_payload(lab, "bad", ports["bad"])))

            status, riko = lab.call("POST", "/services", share_payload(lab, "riko", ports["riko"]))
            self.assertEqual(status, 201, riko)
            [third] = shared_servers(lab)
            norm.label("riko", id=riko["id"])
            norm.label("server-3", id=third["id"], pid=third["pid"])
            out["riko"] = norm({"response": riko, "server_launch": launch_view(wait_launch(lab, third["pid"])),
                                "listing": shared_listing(lab, norm)})

            status, report = lab.call("POST", "/services/stop", {"id": fam["id"], "report": True})
            out["leave"] = norm({
                "status": status, "report": report, "port_closed": port_closed(ports["fam"]),
                "server_same": [s["pid"] for s in shared_servers(lab)] == [third["pid"]],
                "member_row": row_view(lab.row(fam["id"])), "listing": shared_listing(lab, norm)})

            launches = len(launch_records(lab))
            status, again = lab.call("POST", "/services", share_payload(lab, "fam", ports["fam"]))
            self.assertEqual(status, 201, again)
            norm.label("fam-again", id=again["id"])
            out["rejoin"] = norm({
                "response": again, "relaunched": len(launch_records(lab)) - launches,
                "server_same": [s["pid"] for s in shared_servers(lab)] == [third["pid"]]})

            reports = []
            for member in (luna, again, riko):
                status, report = lab.call("POST", "/services/stop", {"id": member["id"], "report": True})
                reports.append((status, report))
            deadline(lambda: process_gone(third["pid"]))
            with lab.read_db() as db:
                states = sorted(db.execute("select profile, share_role, state from services").fetchall())
            out["last"] = norm({
                "reports": reports, "ports_closed": [port_closed(ports[p]) for p in ("luna", "fam", "riko")],
                "listing": shared_listing(lab, norm), "server_state": lab.row(third["id"])["state"],
                # v0.9.7 prunes superseded server rows each tick; compare the live set only.
                "members": [s for s in states if s[1] == "member" and s[2] == "running"]})

            # GPU-keyed servers last: v0.9.7 unsets the agent's CUDA_VISIBLE_DEVICES
            # after a pinned spawn (EngineLaunchRelease asserts that divergence).
            gpu_luna = share_payload(lab, "luna", ports["luna-gpu"], gpus=[1])
            pinned = share_payload(lab, "fam", ports["fam-gpu"], gpus=[2])
            pinned["profile"]["pin"] = {"node_id": NODE, "gpus": [2], "port": ports["fam-gpu"]}
            gpu = {}
            for label, payload in (("luna", gpu_luna), ("fam", pinned)):
                status, body = lab.call("POST", "/services", payload)
                self.assertEqual(status, 201, body)
                gpu[label] = body
            servers = sorted(shared_servers(lab), key=lambda s: s["gpus"])
            self.assertEqual(len(servers), 2)
            for label, body in gpu.items():
                norm.label(f"{label}-gpu", id=body["id"])
            for index, server in enumerate(servers, 1):
                norm.label(f"gpu-server-{index}", id=server["id"], pid=server["pid"])
            out["gpus"] = norm({
                "responses": gpu, "launches": [launch_view(wait_launch(lab, s["pid"])) for s in servers],
                "listing": shared_listing(lab, norm)})
            out["gpu_stops"] = norm([lab.call("POST", "/services/stop", {"id": b["id"], "report": True})
                                     for b in gpu.values()])
            out["launch_count"] = len(launch_records(lab))
            return out

    def test_join_restart_conflict_leave_and_gpu_keys(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        for key in hemlock:
            with self.subTest(step=key):
                self.assertEqual(rust[key], hemlock[key])
        # Spot-check the oracle's shapes the comparison relies on.
        first = hemlock["first"]
        argv = first["server_launch"]["argv"]
        self.assertEqual(argv[-6:], ["-m", "<root>/models/base.gguf", "--port", "<port:internal+0>",
                                     "--host", "127.0.0.1"])
        self.assertIn("--lora-scaled", argv)
        self.assertEqual(argv[argv.index("--lora-scaled") + 1], "<root>/loras/luna.gguf:0")
        self.assertEqual(argv[argv.index("--cache-ram") + 1], "0")
        self.assertEqual(first["server_launch"]["CUDA_VISIBLE_DEVICES"], "")
        self.assertEqual(first["server_row"]["share_role"], "server")
        self.assertEqual(first["member_row"]["share_role"], "member")
        self.assertEqual(first["member_row"]["args_json"], [])
        self.assertEqual(first["response"]["shared"]["restarted"], False)
        self.assertEqual(hemlock["restart"]["response"]["shared"]["restarted"], True)
        self.assertEqual([json.loads(b)["error"]["message"] for b in hemlock["restart"]["loading"]],
                         ["Loading model"])
        self.assertEqual(hemlock["conflict"][0], 409)
        self.assertIn("already serves", hemlock["conflict"][1]["error"])
        self.assertEqual(hemlock["rejoin"]["relaunched"], 0)
        self.assertEqual(hemlock["rejoin"]["response"]["shared"]["restarted"], False)
        self.assertTrue(hemlock["leave"]["server_same"])
        self.assertEqual(hemlock["last"]["reports"][-1][1]["server_stopped"], True)
        self.assertEqual(hemlock["last"]["listing"], [])
        for label, (status, _) in hemlock["errors"].items():
            with self.subTest(error=label):
                self.assertEqual(status, 409)
        self.assertEqual([l["CUDA_VISIBLE_DEVICES"] for l in hemlock["gpus"]["launches"]], ["1", "2"])


class SharedLoraProxyRelease(unittest.TestCase):
    """Per-request adapter selection, alias rewrite, SSE relay, refused
    adapter/slot mutation and malformed requests through member ports,
    compared byte for byte with what the fake upstream received."""

    def run_engine(self, engine):
        with fixture() as lab:
            stage_shared(lab)
            norm = SharedNormalizer(lab)
            base = shared_port_base()
            norm.internal(base)
            lab.agent(engine, heartbeat_seconds=1, extra_env={"WITCHGRID_SHARED_PORT_BASE": str(base)})
            ports = {label: norm.port(available_port(), label) for label in ("luna", "fam", "riko")}
            members = {}
            for name in ("luna", "fam", "riko"):
                status, body = lab.call("POST", "/services", share_payload(lab, name, ports[name]))
                self.assertEqual(status, 201, body)
                members[name] = body
                norm.label(name, id=body["id"])
            norm.label("agent", pid=lab.owner.pid)
            [server] = shared_servers(lab)
            norm.label("server", id=server["id"], pid=server["pid"])
            traffic = SharedTraffic(lab, norm)
            traffic.seen = len(fake_requests(lab))
            L, F, R = ports["luna"], ports["fam"], ports["riko"]
            chunked = (b"POST /completion HTTP/1.1\r\nHost: client\r\nTransfer-Encoding: chunked\r\n"
                       b"Expect: 100-continue\r\nConnection: close\r\n\r\n"
                       b"6;x=1\r\n{\"p\":1\r\n1\r\n}\r\n0\r\nTrailer: t\r\n\r\n")
            cases = (
                ("luna-completion-override", L, post("/completion", {"prompt": "hi", "lora": [{"id": 1, "scale": 1}]})),
                ("fam-completion", F, post("/completion", {"prompt": "hi"})),
                ("riko-completion-query-header", R, post("/completion?x=1", {"prompt": "hi"}, headers=("X-Test: abc",))),
                ("riko-chat", R, post("/v1/chat/completions", {"messages": [{"role": "user", "content": "hi"}]})),
                ("fam-empty-generation", F, post("/v1/completions", b"")),
                ("luna-empty-object", L, post("/infill", b" { } ")),
                ("luna-array-body", L, post("/completion", b"[1,2]")),
                ("luna-tokenize-bytes", L, post("/tokenize", "{\"content\":\"héllo — ✓\"}  ".encode())),
                ("luna-chunked-expect", L, chunked),
                ("luna-http10", L, get("/health", version="HTTP/1.0")),
                ("riko-v1-models-alias", R, get("/v1/models")),
                ("riko-models-alias", R, get("/models?x=1")),
                ("riko-props-alias", R, get("/props")),
                ("luna-v1-models-plain", L, get("/v1/models")),
                ("fam-adapters-get", F, get("/lora-adapters")),
                ("fam-adapters-post", F, post("/lora-adapters", [{"id": 0, "scale": 1}])),
                ("luna-slots-restore", L, post("/slots/0?action=restore", {"filename": "x"})),
                ("riko-unknown", R, get("/nope")),
                ("bad-chunk", L, b"POST /completion HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n"),
                ("too-large", L, b"POST /completion HTTP/1.1\r\nContent-Length: 67108865\r\n\r\n"),
                ("garbage", L, b"GARBAGE\r\n\r\n"),
            )
            out = {label: traffic(port, data) for label, port, data in cases}
            # The body holds the agent PID, whose digit count differs between
            # the two runs: each side's Content-Length is checked against its
            # own body by parse_response, the PID by role below.
            probe = parse_response(raw_http(L, get("/__witchgrid/lora-proxy")), norm=norm, what="lora-proxy probe")
            raw_probe = json.loads(probe.body)
            out["probe"] = {"response": probe, "is_member": raw_probe["member_id"] == members["luna"]["id"],
                            "is_agent": raw_probe["agent_pid"] == lab.owner.pid}

            # SSE: the first frame must reach the client while the upstream
            # still holds the second (it waits for the gate file).
            gate = lab.root / "work/sse-gate"
            with socket.create_connection(("127.0.0.1", L), timeout=8) as sock:
                sock.sendall(post("/completion", {"prompt": "hi", "stream": True}))
                got = b""
                while b'data: {"n":0}\n\n' not in got:
                    chunk = sock.recv(65536)
                    self.assertTrue(chunk, got)
                    got += chunk
                first_before_gate = b'data: {"n":1}' not in got and not list((lab.root / "work").glob("sse-*.json"))
                gate.write_text("open")
                while chunk := sock.recv(65536):
                    got += chunk
            gate.unlink()
            sse = [json.loads(p.read_text()) for p in (lab.root / "work").glob("sse-*.json")]
            records = fake_requests(lab)
            traffic.seen = len(records)
            out["sse"] = {"response": parse_response(got, norm=norm, errors="strict", what="sse"),
                          **norm({"first_before_gate": first_before_gate,
                                  "upstream_gated": sse, "upstream_body": records[-1]["body"]})}
            out["adapters_after"] = traffic(L, get("/lora-adapters"))
            out["no_adapter_posts_upstream"] = not any(
                r["method"] == "POST" and r["target"].startswith("/lora-adapters") for r in fake_requests(lab))
            return out

    def test_normalizer_pid_vs_port_and_content_length(self):
        # No processes: the two harness flakes of CI run 51197571470.
        norm = SharedNormalizer(types.SimpleNamespace(root="/tmp/wg-selftest"))
        norm.port(41234, "luna")
        self.assertEqual(norm("fake engine pid 41234 on 127.0.0.1:41234"),
                         "fake engine pid <pid> on 127.0.0.1:<port:luna>")
        self.assertEqual(norm({"pid": 41234, "port": 41234}), {"pid": "<pid:0>", "port": "<port:luna>"})
        bodies = (b'{"agent_pid":99999,"member_id":"m"}', b'{"agent_pid":100000,"member_id":"m"}')
        heads = [f"HTTP/1.1 200 OK\r\nContent-Length: {len(b)}\r\nConnection: close" for b in bodies]
        # Upstream request heads still pin Content-Length after checking it.
        self.assertEqual(*(pin_content_length(h, b, "probe") for h, b in zip(heads, bodies)))
        self.assertEqual(pin_content_length(heads[0], bodies[0], "probe"),
                         "HTTP/1.1 200 OK\r\nContent-Length: <len>\r\nConnection: close")
        with self.assertRaisesRegex(AssertionError, "Content-Length 35 but 36 body bytes"):
            pin_content_length(heads[0], bodies[1], "probe")
        # Responses: the CI 51197571470 probe flake (65 vs 66 bytes) compares
        # equal semantically; each side's own framing is still checked.
        probes = [parse_response(f"{h}\r\nContent-Type: application/json\r\n\r\n".encode() + b, what="probe")
                  for h, b in zip(heads, bodies)]
        assert_semantically_equal(*probes)
        with self.assertRaisesRegex(AssertionError, "Content-Length '35' but 36 body bytes"):
            parse_response(f"{heads[0]}\r\n\r\n".encode() + bodies[1], what="probe")
        stream = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"
        self.assertEqual(parse_response(stream).interim, (100,))
        with self.assertRaises(AssertionError):
            parse_response(stream + b"!")
        with self.assertRaisesRegex(AssertionError, r"interim 1xx \[100\] != \[\]"):
            assert_semantically_equal(parse_response(stream), parse_response(stream.partition(b"\r\n\r\n")[2]))
        sse = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: 1\n\n"
        self.assertEqual(parse_response(sse).text, "data: 1\n\n")

    def test_semantic_comparator_ignores_incidental_bytes(self):
        # No processes: what feature parity (Nina, 2026-12-22) lets differ.
        hemlock = HttpResponse(401, [("Content-Type", "application/json"),
                                     ("WWW-Authenticate", 'Bearer realm="witchgrid"'),
                                     ("Connection", "close")],
                               b'{"error":"unauthorized","pid":999,"port":41234,"started_at":"2026-12-22 10:00:00",'
                               b'"waited_s":0.5,"items":[1,2],"error_obj":{"error":{"code":503,"message":"a"}}}')
        rust = HttpResponse(401, [("date", "Tue, 22 Dec 2026 10:00:00 GMT"), ("server", "x"),
                                  ("www-authenticate", 'Bearer realm="witchgrid"'),
                                  ("content-type", "Application/JSON")],
                            b'{"items":[2,1],"error_obj":{"error":{"message":"b","code":503}},"waited_s":2,'
                            b'"started_at":"2026-12-22T10:00:01Z","port":51234,"pid":100000,'
                            b'"error":"denied by policy"}',
                            reason="Unauthorized")
        assert_semantically_equal(hemlock, rust, unordered_paths=("items",))
        # Framing: an honest Content-Length on each side, of different values.
        a = parse_response(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n"
                           b'{"pid":999}')
        b = parse_response(b"HTTP/1.0 200 Fine\r\ncontent-type: application/json\r\n"
                           b"Transfer-Encoding: chunked\r\n\r\nd\r\n{\"pid\":10000}\r\n0\r\n\r\n")
        assert_semantically_equal(a, b)
        # Same-run comparisons keep PIDs/ports exact.
        with self.assertRaisesRegex(AssertionError, r"pid: 999 != 10000"):
            assert_semantically_equal(a, b, volatile={})
        assert_parity({"x": [a, (1, "y")]}, {"x": [b, (1, "y")]})
        # Non-JSON bodies: normalized text, or required substrings only.
        log = HttpResponse(200, [("Content-Type", "text/plain; charset=utf-8")], b"fake engine pid 41 up\n",
                           norm=lambda v: re.sub(r"pid \d+", "pid <pid>", v) if isinstance(v, str) else v)
        log2 = HttpResponse(200, [("Content-Type", "text/plain;charset=UTF-8")], b"fake engine pid 41234 up\n",
                            norm=lambda v: re.sub(r"pid \d+", "pid <pid>", v) if isinstance(v, str) else v)
        assert_semantically_equal(log, log2)
        html = HttpResponse(200, [("Content-Type", "text/html")], b"<h1>Witchgrid</h1><p>a</p>")
        html2 = HttpResponse(200, [("Content-Type", "text/html")], b"<h1>Witchgrid</h1>\n<p>b</p>")
        assert_semantically_equal(html, html2, required_substrings=("Witchgrid",))
        with self.assertRaises(TypeError):
            _ = a == b  # plain equality would hide a semantic difference

    def test_semantic_comparator_fails_on_client_visible_differences(self):
        def resp(status=200, body=b'{"id":"x","pid":5,"ok":true,"error":{"code":409,"message":"m"}}', **kw):
            headers = kw.pop("headers", [("Content-Type", "application/json")])
            return HttpResponse(status, headers, body, **kw)

        base = resp()
        cases = {
            "status class 2xx -> 5xx": (resp(500), r"status 200 != 500"),
            "201 vs 200": (resp(201), r"status 200 != 201"),
            "missing field": (resp(body=b'{"id":"x","pid":5,"error":{"code":409,"message":"m"}}'), r"ok: missing"),
            "extra field": (resp(body=b'{"id":"x","pid":5,"ok":true,"new":1,"error":{"code":409,"message":"m"}}'),
                            r"new: unexpected field"),
            "changed type": (resp(body=b'{"id":"x","pid":5,"ok":1,"error":{"code":409,"message":"m"}}'),
                             r"ok: type bool != int"),
            "changed value": (resp(body=b'{"id":"y","pid":5,"ok":true,"error":{"code":409,"message":"m"}}'),
                              r"id: 'x' != 'y'"),
            "machine-readable error code": (resp(body=b'{"id":"x","pid":5,"ok":true,"error":{"code":500,"message":"m"}}'),
                                            r"error.code: 409 != 500"),
            "pid that is not a pid": (resp(body=b'{"id":"x","pid":"5","ok":true,"error":{"code":409,"message":"m"}}'),
                                      r"volatile 'pid' type changed"),
            "negative pid": (resp(body=b'{"id":"x","pid":-1,"ok":true,"error":{"code":409,"message":"m"}}'),
                             r"volatile 'pid' fails its type check"),
            "content type": (resp(headers=[("Content-Type", "text/plain")]), r"headers: expected-only"),
            "JSON on one side": (resp(headers=[]), r"JSON on one side only"),
            "lying Content-Length": (resp(headers=[("Content-Type", "application/json"), ("Content-Length", "3")]),
                                     r"framing: .*Content-Length '3'"),
            "body type": (resp(body=b'[1,2]'), r"<body>: type object != array"),
        }
        for label, (other, pattern) in cases.items():
            with self.subTest(case=label):
                with self.assertRaisesRegex(AssertionError, pattern):
                    assert_semantically_equal(base, other)
        with self.assertRaisesRegex(AssertionError, r"\n  0: 1 != 2\n  1: 2 != 1\n"):  # lists are ordered
            assert_semantically_equal(resp(body=b"[1,2]"), resp(body=b"[2,1]"))
        # Auth outcome: 401 vs 200, and the challenge header.
        denied = resp(401, b'{"error":"unauthorized"}',
                      headers=[("Content-Type", "application/json"), ("WWW-Authenticate", 'Bearer realm="witchgrid"')])
        allowed = resp(200, b'{"error":"unauthorized"}')
        with self.assertRaisesRegex(AssertionError, r"status 401 != 200"):
            assert_semantically_equal(denied, allowed)
        no_challenge = resp(401, b'{"error":"unauthorized"}')
        with self.assertRaisesRegex(AssertionError, r"www-authenticate"):
            assert_semantically_equal(denied, no_challenge)
        # The opt-in keeps error text where it is the only discriminator.
        with self.assertRaisesRegex(AssertionError, r"error: 'not found' != 'no such service'"):
            assert_semantically_equal(resp(404, b'{"error":"not found"}'), resp(404, b'{"error":"no such service"}'),
                                      compare_error_text=True)
        assert_semantically_equal(resp(404, b'{"error":"not found"}'), resp(404, b'{"error":"no such service"}'))
        with self.assertRaisesRegex(AssertionError, r"error: type string != null"):
            assert_semantically_equal(resp(404, b'{"error":"not found"}'), resp(404, b'{"error":null}'))
        # Unordered paths are multisets, not sets.
        with self.assertRaisesRegex(AssertionError, r"unordered"):
            assert_semantically_equal(resp(body=b'{"s":[1,1,2]}'), resp(body=b'{"s":[1,2,2]}'),
                                      unordered_paths=("s",))
        # assert_parity: a non-response leaf and a response leaf both fail.
        with self.assertRaisesRegex(AssertionError, r"x\[1\]: True != False"):
            assert_parity({"x": [base, True]}, {"x": [base, False]})
        with self.assertRaisesRegex(AssertionError, r"(?s)x\[0\]: responses differ.*status 200 != 500"):
            assert_parity({"x": [base, True]}, {"x": [resp(500), True]})
        # A side that sent nothing at all is not an HTTP response.
        with self.assertRaisesRegex(AssertionError, r"status 200 != None"):
            assert_semantically_equal(base, parse_response(b""))

    def test_assert_parity_strict_types(self):
        # No processes: plain == lets True == 1 and 1 == 1.0 through; the
        # opt-in strict_types (fleet_interop's structured views) does not.
        def resp(status=200):
            return HttpResponse(status, [("Content-Type", "application/json")], b'{"alive":true}')
        assert_parity({"alive": True, "mb": 1}, {"alive": 1, "mb": 1.0})
        for expected, actual, pattern in (({"alive": True}, {"alive": 1}, r"alive: type bool != int"),
                                          ([1], [1.0], r"\[0\]: type int != float"),
                                          ({"x": (0, None)}, {"x": (0, False)}, r"x\[1\]: type NoneType != bool")):
            with self.subTest(expected=expected):
                with self.assertRaisesRegex(AssertionError, pattern):
                    assert_parity(expected, actual, strict_types=True)
        assert_parity({"alive": True, "gpus": [0, 1], "r": resp()}, {"alive": True, "gpus": [0, 1], "r": resp()},
                      strict_types=True)
        with self.assertRaisesRegex(AssertionError, r"r: responses differ"):
            assert_parity({"r": resp()}, {"r": resp(201)}, strict_types=True)

    def test_application_headers_and_dechunk(self):
        # No processes: the public helpers cp_parity uses for answers it
        # reads off a raw socket (status codes parse_response refuses).
        hemlock = HttpResponse(200, [("content-type", "text/event-stream"), ("cache-control", "no-cache"),
                                     ("connection", "keep-alive"), ("x-accel-buffering", "no")], b"")
        rust = HttpResponse(200, [("Date", "Tue, 22 Dec 2026 10:00:00 GMT"), ("X-Accel-Buffering", "no"),
                                  ("Content-Type", "Text/Event-Stream"), ("Transfer-Encoding", "chunked"),
                                  ("Cache-Control", "no-cache")], b"")
        want = [("cache-control", "no-cache"), ("content-type", "text/event-stream"), ("x-accel-buffering", "no")]
        self.assertEqual(semantic_http.application_headers(hemlock), want)
        self.assertEqual(semantic_http.application_headers(rust), want)
        self.assertEqual(semantic_http.application_headers(rust, ("Cache-Control",)), [want[1], want[2]])
        # A changed value or a missing application header shows.
        self.assertNotEqual(semantic_http.application_headers(HttpResponse(200, [("Cache-Control", "max-age=1"),
                                                                                  ("Content-Type", "text/event-stream"),
                                                                                  ("X-Accel-Buffering", "no")])), want)
        self.assertNotEqual(semantic_http.application_headers(HttpResponse(200, want[1:])), want)
        self.assertEqual(semantic_http.dechunk(b'7;x=1\r\n{"s":1}\r\n0\r\n\r\n'), b'{"s":1}')
        self.assertEqual(semantic_http.dechunk(b"0\r\n\r\n"), b"")
        for broken in (b"", b"7\r\n{\"s\"", b"zz\r\n", b"3\r\nabcd\r\n0\r\n\r\n"):
            with self.subTest(broken=broken):
                self.assertIsNone(semantic_http.dechunk(broken))

    def test_selection_alias_sse_and_refusals_through_member_ports(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        for key in hemlock:
            if key == "luna-array-body":
                continue  # the recorded hardening difference, asserted below
            with self.subTest(case=key):
                assert_parity(hemlock[key], rust[key], path=key)
        # Hardening (PARITY "Observed mismatches and decisions"): v0.9.7 sends
        # a generation body it cannot pin upstream unchanged, without the
        # member's adapter; Rust answers 400 and sends nothing upstream.
        unpinned = hemlock["luna-array-body"]
        self.assertEqual(unpinned["response"].status, 200, unpinned)
        self.assertEqual([u["body"] for u in unpinned["upstream"]], ["[1,2]"])
        refused = rust["luna-array-body"]
        self.assertEqual(refused["response"].status, 400, refused)
        self.assertIn("refusing to forward it without this member's adapter selection", refused["response"].text)
        self.assertEqual(refused["upstream"], [])
        upstream = hemlock["luna-completion-override"]["upstream"][0]["body"]
        self.assertTrue(upstream.endswith(',"lora":[{"id":0,"scale":1.0},{"id":1,"scale":0.0}]}'), upstream)
        self.assertTrue(hemlock["riko-completion-query-header"]["upstream"][0]["body"].endswith(
            '"lora":[{"id":0,"scale":0.0},{"id":1,"scale":0.5}]}'))
        self.assertEqual(hemlock["fam-empty-generation"]["upstream"][0]["body"],
                         '{"lora":[{"id":0,"scale":0.0},{"id":1,"scale":0.0}]}')
        self.assertIn("riko-narrator", hemlock["riko-v1-models-alias"]["response"].text)
        self.assertEqual(hemlock["fam-adapters-post"]["upstream"], [])
        self.assertEqual(hemlock["fam-adapters-post"]["response"].status, 403)
        self.assertTrue(hemlock["sse"]["first_before_gate"])
        self.assertEqual(hemlock["sse"]["upstream_gated"], [{"gated": True}])
        self.assertTrue(hemlock["no_adapter_posts_upstream"])
        self.assertTrue(hemlock["probe"]["is_member"] and hemlock["probe"]["is_agent"])


class SharedLoraLifecycleRelease(unittest.TestCase):
    """Watchdog respawn of a dead shared server, agent restart re-binding
    member proxies with the server PID unchanged, and stopping the server."""

    def run_engine(self, engine):
        with fixture() as lab:
            stage_shared(lab)
            norm = SharedNormalizer(lab)
            base = shared_port_base()
            norm.internal(base)
            env = {"WITCHGRID_SHARED_PORT_BASE": str(base)}
            lab.agent(engine, heartbeat_seconds=1, extra_env=env)
            ports = {label: norm.port(available_port(), label) for label in ("luna", "riko")}
            members = {}
            for name in ("luna", "riko"):
                status, body = lab.call("POST", "/services", share_payload(lab, name, ports[name]))
                self.assertEqual(status, 201, body)
                members[name] = body
            traffic = SharedTraffic(lab, norm)
            out = {}
            [server] = shared_servers(lab)
            before = launch_view(wait_launch(lab, server["pid"]))

            os.kill(server["pid"], signal.SIGKILL)

            def respawned():
                found = [s for s in shared_servers(lab) if s["pid"] != server["pid"] and s["alive"]]
                return found[0] if found else None
            fresh = deadline(respawned, limit=20)
            completion = deadline(lambda: (r := traffic(ports["luna"], post("/completion", {"prompt": "x"})))
                                  ["response"].status == 200 and r)
            # v0.9.7 deletes the superseded server row once the respawn is up.
            deadline(lambda: superseded_gone(lab, server["id"]))
            out["watchdog"] = norm({
                "same_launch": launch_view(wait_launch(lab, fresh["pid"])) == before,
                "row": row_view(lab.row(fresh["id"])), "listing": shared_listing(lab, norm),
                "completion": completion, "rows": all_rows(lab)})

            launches = len(launch_records(lab))
            identity = stat(fresh["pid"])
            first_agent = lab.owner.pid
            lab.handoff()
            out["ports_closed_with_agent"] = [port_closed(p) for p in ports.values()]
            lab.agent(engine, heartbeat_seconds=1, extra_env=env)
            completion = deadline(lambda: (r := traffic(ports["riko"], post("/completion", {"prompt": "y"})))
                                  ["response"].status == 200 and r)
            with lab.read_db() as db:
                pids = {pid for (pid,) in db.execute(
                    "select pid from services where share_role = 'member' and state = 'running'")}
            out["restart"] = norm({
                "server_pid_same": stat(fresh["pid"]) == identity, "relaunched": len(launch_records(lab)) - launches,
                "member_pids": [p == lab.owner.pid != first_agent for p in pids],
                "listing": shared_listing(lab, norm), "completion": completion})

            status, report = lab.call("POST", "/services/stop", {"id": fresh["id"], "report": True})
            deadline(lambda: process_gone(fresh["pid"]))
            out["server_stop"] = norm({
                "status": status, "report": report,
                "members": [lab.row(m["id"])["state"] for m in members.values()],
                "ports_closed": [port_closed(p) for p in ports.values()],
                "listing": shared_listing(lab, norm)})
            return out

    def test_watchdog_agent_restart_and_server_stop(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        for key in hemlock:
            with self.subTest(step=key):
                assert_parity(hemlock[key], rust[key], path=key)
        self.assertTrue(hemlock["watchdog"]["same_launch"])
        self.assertEqual(hemlock["watchdog"]["row"]["restart_count"], 1)
        # Two members plus the one respawned server: no superseded row left.
        self.assertEqual(sorted(r["share_role"] for r in hemlock["watchdog"]["rows"]),
                         ["member", "member", "server"])
        self.assertEqual(hemlock["ports_closed_with_agent"], [True, True])
        self.assertTrue(hemlock["restart"]["server_pid_same"])
        self.assertEqual(hemlock["restart"]["relaunched"], 0)
        self.assertEqual(hemlock["restart"]["member_pids"], [True])
        self.assertEqual(hemlock["server_stop"]["report"]["role"], "server")
        self.assertEqual(hemlock["server_stop"]["members"], ["stopped", "stopped"])
        self.assertEqual(hemlock["server_stop"]["listing"], [])


class SharedLoraHandoffRelease(unittest.TestCase):
    """A shared server and its members started by one agent are adopted by
    the other: member proxies re-bound, server PID unchanged, no relaunch."""

    def check(self, first, second):
        with fixture() as lab:
            stage_shared(lab)
            norm = SharedNormalizer(lab)
            base = shared_port_base()
            norm.internal(base)
            env = {"WITCHGRID_SHARED_PORT_BASE": str(base)}
            lab.agent(first, heartbeat_seconds=1, extra_env=env)
            ports = {label: norm.port(available_port(), label) for label in ("luna", "riko")}
            members = {}
            for name in ("luna", "riko"):
                status, body = lab.call("POST", "/services", share_payload(lab, name, ports[name]))
                self.assertEqual(status, 201, body)
                members[name] = body
            [server] = shared_servers(lab)
            identity = stat(server["pid"])
            server_row = row_view(lab.row(server["id"]))
            traffic = SharedTraffic(lab, norm)
            traffic.seen = len(fake_requests(lab))
            cases = [(ports["luna"], post("/completion", {"prompt": "a"})),
                     (ports["riko"], get("/v1/models"))]
            before = [traffic(p, d) for p, d in cases]
            launches = len(launch_records(lab))
            lab.handoff()
            lab.agent(second, heartbeat_seconds=1, extra_env=env)
            deadline(lambda: traffic(ports["luna"], get("/health"))["response"].status == 200)
            time.sleep(2.5)  # several watchdog ticks: nothing may relaunch.
            after = [traffic(p, d) for p, d in cases]

            def adopted():
                status, listing = lab.call("GET", "/services")
                by_id = {e["id"]: e for e in listing}
                return all(by_id.get(i, {}).get("alive") for i in (server["id"], *(m["id"] for m in members.values()))) and by_id
            listing = deadline(adopted)
            label = f"{first}->{second}"
            self.assertEqual(stat(server["pid"]), identity, label)
            self.assertEqual(len(launch_records(lab)), launches, label)
            # The same server answers before and after the owner swap: PIDs,
            # ports and the rest of the bodies stay exact (volatile={}); only
            # the proxying owner's incidental bytes (header order, Date,
            # reason phrase) may differ.
            assert_parity(before, after, path=label, volatile={})
            self.assertNotIn("identity_error", listing[server["id"]])
            self.assertEqual(row_view(lab.row(server["id"])), server_row, label)
            for member in members.values():
                self.assertEqual(listing[member["id"]]["pid"], lab.owner.pid, label)
                self.assertTrue(listing[member["id"]]["shared"]["server_alive"], label)
            status, report = lab.call("POST", "/services/stop", {"id": members["luna"]["id"], "report": True})
            self.assertEqual((status, report["server_stopped"]), (200, False), report)
            status, report = lab.call("POST", "/services/stop", {"id": members["riko"]["id"], "report": True})
            self.assertEqual((status, report["server_stopped"], report["gone"]), (200, True, True), report)
            deadline(lambda: process_gone(server["pid"]))
            self.assertEqual(len(launch_records(lab)), launches, label)

    def test_hemlock_shared_server_adopted_by_rust(self):
        self.check("hemlock", "rust")

    def test_rust_shared_server_adopted_by_hemlock(self):
        self.check("rust", "hemlock")


# ── engine install and activate ─────────────────────────────────────────────

FAKE_TOOL = r'''#!/usr/bin/python3 -I
"""Fake install tool. Records argv+cwd, fails when <lab>/fail-<step> exists."""
import json, os, shutil, sys
from pathlib import Path
LAB = Path(__LAB__)
tool = Path(sys.argv[0]).name
args = sys.argv[1:]
with open(LAB / "tools.jsonl", "a") as log:
    log.write(json.dumps({"tool": tool, "argv": args, "cwd": os.getcwd()}) + "\n")


def fail(step, code=7):
    if (LAB / f"fail-{step}").exists():
        sys.stderr.write(f"fake {step} failure\n" + "x" * 700 + "\nTAIL-OF-" + step + "\n")
        sys.exit(code)


def block(step):
    """With <lab>/block-<step> present, park until it is removed (bounded),
    then exit 5 without producing anything: an install the agent died in."""
    gate = LAB / f"block-{step}"
    if not gate.exists():
        return
    import time
    (LAB / f"blocked-{step}").write_text(str(os.getpid()))
    limit = time.monotonic() + 120
    while gate.exists() and time.monotonic() < limit:
        time.sleep(0.05)
    (LAB / f"released-{step}").write_text("")
    sys.exit(5)


def materialize(manifest, dest):
    for rel, content in json.loads(Path(manifest).read_text()).items():
        path = Path(dest) / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        if content == "@engine":
            shutil.copy(LAB / "engine-b", path)
        elif content == "@engine-legacy":
            shutil.copy(LAB / "engine-a", path)
        else:
            path.write_text(content)


if tool == "curl":
    url = args[-1]
    name = url.rsplit("/", 1)[-1]
    fixture = LAB / "fixtures" / name
    if not fixture.exists():
        sys.stderr.write("curl: (22) The requested URL returned error: 404\n")
        sys.exit(22)
    if "-o" in args:
        shutil.copyfile(fixture, args[args.index("-o") + 1])
    else:
        sys.stdout.write(fixture.read_text())
elif tool in ("tar", "unzip"):
    fail(tool, 2)
    archive, dest = (args[1], args[3]) if tool == "tar" else (args[1], args[3])
    materialize(archive, dest)
elif tool == "git":
    if args[0] == "clone":
        fail("clone", 128)
        target = Path(args[-1])
        target.mkdir(parents=True)
        (target / "CMakeLists.txt").write_text(args[-2])
    elif args[2] == "checkout":
        fail("checkout", 1)
    else:
        fail("submodule", 1)
elif tool == "cmake":
    if args[0] == "-S":
        fail("configure", 1)
        Path(args[3]).mkdir(parents=True, exist_ok=True)
    else:
        block("build")
        fail("build", 2)
        if not (LAB / "nobin-build").exists():
            build, target = Path(args[1]), args[-1]
            out = build / ("piper" if target == "piper" else "bin/" + target)
            out.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(LAB / "engine-b", out)
elif tool == "nproc":
    print(4)
elif tool == "nvidia-smi":
    if "--query-gpu=compute_cap" in args:
        print("8.9")
    elif (LAB / "gpu-present").exists():
        print("0, Fake GPU, 24576, 20000, GPU-fake, 100.0, 300.0, 40")
    else:
        sys.exit(9)
elif tool == "which":
    sys.exit(1)
elif tool == "chmod":
    path = Path(args[-1])
    path.chmod(path.stat().st_mode | 0o111)
'''

INSTALL_TOOLS = ("curl", "tar", "unzip", "git", "cmake", "nproc", "nvidia-smi", "which", "chmod")
INSTALL_ENGINES = {"llama_cpp": "llama-server", "sd_cpp": "sd-server",
                   "whisper_cpp": "whisper-server", "piper_cpp": "piper"}
INSTALL_ACTIVE = ("queued", "downloading", "extracting", "cloning", "building")
# Rust-only refusal for tags that are not one directory name (see PARITY.md).
# Each agent's nvcc under the shared fake CUDA root (see stage_install_tools).
NVCC_SEEN = {"hemlock": "/usr/local/cuda/bin/nvcc", "rust": "<root>/cuda/bin/nvcc"}
TAG_SHAPE = "tag must be a string naming one install directory (not empty, '.', '..' or 'current'; no '/')"


def stage_install_tools(lab, *, nvcc=True):
    """Fakes for every install tool, plus real ln (v0.9.7 flips `current` with
    `ln -sfn`; Rust renames a symlink in-process) and two fake engine builds.
    Both agents probe a private fake CUDA root (`<root>/cuda`, holding
    `bin/nvcc` when `nvcc`), never the host's /usr/local/cuda: Rust through
    WITCHGRID_TEST_CUDA_ROOT, v0.9.7 through /usr/local bind-mounted to
    `<root>/usr-local` (whose `cuda` links to the same root)."""
    cuda = lab.root / "cuda"
    (cuda / "bin").mkdir(parents=True)
    if nvcc:
        (cuda / "bin/nvcc").write_text("#!/bin/sh\nexit 0\n")
        (cuda / "bin/nvcc").chmod(0o700)
    (lab.root / "usr-local").mkdir()
    (lab.root / "usr-local/cuda").symlink_to(cuda)
    lab.cuda_root = cuda
    script = FAKE_TOOL.replace("__LAB__", repr(str(lab.root)))
    for name in INSTALL_TOOLS:
        path = lab.root / "bin" / name
        path.write_text(script)
        path.chmod(0o700)
    (lab.root / "bin/ln").symlink_to(shutil.which("ln", path="/usr/bin:/bin"))
    (lab.root / "fixtures").mkdir()
    # engine-a: legacy boolean -fa; engine-b: enum -fa. Both record launches.
    build_fake_engine(lab, lab.root / "engine-a", fa_enum=False)
    build_fake_engine(lab, lab.root / "engine-b", fa_enum=True)
    (lab.root / "models/plain.gguf").write_bytes(b"not a real gguf")


def tool_records(lab):
    """Records since the last call. Hemlock's hardware probe runs nvidia-smi
    at boot, heartbeat and /flavor (Rust's prototype registration does not),
    so only the compute_cap query that install jobs issue is compared."""
    path = lab.root / "tools.jsonl"
    if not path.exists():
        return []
    lines = path.read_text().splitlines()
    path.write_text("")
    out = []
    for line in lines:
        rec = json.loads(line)
        if rec["tool"] == "nvidia-smi" and "--query-gpu=compute_cap" not in rec["argv"]:
            continue
        out.append(rec)
    return out


class InstallNormalizer:
    """Install IDs (random per run) by first appearance, SQLite times, and the
    fixture root (temp dir). Nothing else is rewritten."""

    def __init__(self, lab, nvcc=None):
        self.root = str(lab.root)
        self.nvcc = nvcc
        self.ids = {}

    def __call__(self, value, key=None):
        if isinstance(value, dict):
            return {k: self(v, k) for k, v in value.items()}
        if isinstance(value, (list, tuple)):
            return [self(v) for v in value]
        if key in ("started_at", "completed_at") and value is not None:
            return "<time>"
        if key in ("id", "install_id") and isinstance(value, str):
            return self.ids.setdefault(value, f"<id:{len(self.ids)}>")
        if isinstance(value, str):
            if self.nvcc is not None:
                value = value.replace(self.nvcc, "<nvcc>")
            return value.replace(self.root, "<root>")
        return value


def install_tree(lab, engine):
    root = lab.root / "home/.witchgrid" / engine
    if not root.exists():
        return None
    out = []
    for path in sorted(root.rglob("*")):
        rel = str(path.relative_to(root))
        if path.is_symlink():
            out.append((rel, "->", os.readlink(path).replace(str(lab.root), "<root>")))
        elif path.is_dir():
            out.append((rel, "dir", oct(path.stat().st_mode & 0o777)))
        else:
            out.append((rel, "file", oct(path.stat().st_mode & 0o111)))
    return out


class InstallTestCase(unittest.TestCase):
    maxDiff = None

    @staticmethod
    def flags(lab, *names):
        for flag in ("fail-tar", "fail-unzip", "fail-clone", "fail-checkout", "fail-submodule",
                     "fail-configure", "fail-build", "nobin-build", "gpu-present"):
            (lab.root / flag).unlink(missing_ok=True)
        for name in names:
            (lab.root / name).write_text("")

    @staticmethod
    def job_row(lab, prefix, install_id):
        with lab.read_db() as db:
            db.row_factory = sqlite3.Row
            return dict(db.execute(f"select * from {prefix}_installs where id = ?",
                                   (install_id,)).fetchone())

    def installed(self, lab, norm, prefix):
        """GET /installed. recent_jobs must be newest first; rows from the
        same second keep insertion order, and where second boundaries fall
        differs per run, so jobs are then compared keyed by normalized id."""
        status, body = lab.call("GET", f"/{prefix}/installed")
        times = [job["started_at"] for job in body["recent_jobs"]]
        self.assertEqual(times, sorted(times, reverse=True))
        body = norm(body)
        body["recent_jobs"] = sorted(body["recent_jobs"], key=lambda job: int(job["id"][4:-1]))
        return status, body

    def settle(self, lab, prefix, install_id):
        return deadline(lambda: (row := self.job_row(lab, prefix, install_id))["status"]
                        not in INSTALL_ACTIVE and row, limit=30)

    def scenario(self, lab, norm, prefix, body, flags=()):
        self.flags(lab, *flags)
        tool_records(lab)
        status, reply = lab.call("POST", f"/{prefix}/install", body)
        out = {"status": status, "reply": reply}
        if status == 202:
            out["row"] = self.settle(lab, prefix, reply["install_id"])
        out["tools"] = tool_records(lab)
        out["tree"] = install_tree(lab, INSTALL_ENGINES[prefix])
        return norm(out)

    def both(self, run, *, nvcc=True):
        seen, self.nvcc_hits = {}, {}
        for engine in ("hemlock", "rust"):
            with fixture() as lab:
                stage_install_tools(lab, nvcc=nvcc)
                lab.agent(engine, heartbeat_seconds=120)
                tool_records(lab)
                raw = NVCC_SEEN[engine].replace("<root>", str(lab.root))
                norm = InstallNormalizer(lab, raw)
                seen[engine] = run(lab, norm, engine)
                self.nvcc_hits[engine] = json.dumps(seen[engine], default=str).count("<nvcc>")
        return seen

    def compare(self, run, **kw):
        seen = self.both(run, **kw)
        for key in seen["hemlock"]:
            with self.subTest(case=key):
                self.assertEqual(seen["rust"][key], seen["hemlock"][key])
        self.assertEqual(seen["rust"].keys(), seen["hemlock"].keys())
        return seen["rust"]


def manifest(lab, name, files):
    (lab.root / "fixtures" / name).write_text(json.dumps(files))


class LlamaInstallRelease(InstallTestCase):
    def run_llama(self, lab, norm, engine):
        p, out = "llama_cpp", {}
        for label, body in (("no-body", None), ("bad-json", b"{"), ("array", [1]), ("null", "null"),
                            ("empty", {}), ("no-flavor", {"tag": "b1"}), ("null-tag", {"tag": None, "flavor": "x"})):
            out[f"validate:{label}"] = lab.call("POST", "/llama_cpp/install",
                                                b"null" if body == "null" else body)
        manifest(lab, "llama-b100-bin-ubuntu-x64.tar.gz", {"llama-b100/llama-server": "@engine-legacy",
                                                           "llama-b100/LICENSE": "mit"})
        manifest(lab, "llama-b102-bin-ubuntu-x64.tar.gz", {"llama-b102/llama-server": "x"})
        manifest(lab, "llama-b103-bin-ubuntu-vulkan-x64.tar.gz", {"README": "no binary"})
        out["prebuilt-ok"] = self.scenario(lab, norm, p, {"tag": "b100", "flavor": "ubuntu-x64"})
        out["prebuilt-curl-fail"] = self.scenario(lab, norm, p, {"tag": "b101", "flavor": "ubuntu-x64"})
        out["prebuilt-tar-fail"] = self.scenario(lab, norm, p, {"tag": "b102", "flavor": "ubuntu-x64"},
                                                 ["fail-tar"])
        out["prebuilt-no-binary"] = self.scenario(lab, norm, p, {"tag": "b103", "flavor": "ubuntu-vulkan-x64"})
        # Prebuilt has no target-dir conflict check: re-extracts over b100.
        out["prebuilt-again"] = self.scenario(lab, norm, p, {"tag": "b100", "flavor": "ubuntu-x64"})
        out["source-ok"] = self.scenario(lab, norm, p, {"tag": "b200", "flavor": "source"})
        out["source-conflict"] = self.scenario(lab, norm, p, {"tag": "b200", "flavor": "source"})
        out["source-head"] = self.scenario(lab, norm, p, {"tag": "Master", "flavor": "source"})
        for tag, flag in (("b201", "fail-clone"), ("b202", "fail-checkout"), ("b203", "fail-configure"),
                          ("b204", "fail-build"), ("b205", "nobin-build")):
            out[f"source-{flag}"] = self.scenario(lab, norm, p, {"tag": tag, "flavor": "source"}, [flag])
        self.flags(lab)
        out["installed"] = self.installed(lab, norm, "llama_cpp")
        for label, body in (("bad-json", b"{"), ("no-tag", {}), ("unknown", {"tag": "b999"}),
                            ("no-binary", {"tag": "b103"}), ("failed-clone", {"tag": "b201"})):
            out[f"activate:{label}"] = norm(lab.call("POST", "/llama_cpp/activate", body))
        out["activate:b100"] = norm(lab.call("POST", "/llama_cpp/activate", {"tag": "b100"}))
        out["installed-b100"] = self.installed(lab, norm, "llama_cpp")
        out["caps-b100"] = norm(lab.call("GET", "/capabilities")[1]["llama-server"])
        # A service launched from b100 survives activation of b200 untouched.
        port = available_port()
        status, first = lab.call("POST", "/services", {
            "profile_name": "chat", "port": port, "model": str(lab.root / "models/plain.gguf"),
            "profile": {"binary": "llama-server", "intent": {"flash_attention": True}}})
        self.assertEqual(status, 201, first)
        first_launch = wait_launch(lab, first["pid"])
        before = (stat(first["pid"]), row_view(lab.row(first["id"])))
        out["activate:b200"] = norm(lab.call("POST", "/llama_cpp/activate", {"tag": "b200"}))
        time.sleep(1.5)  # watchdog ticks: nothing restarts.
        self.assertEqual((stat(first["pid"]), row_view(lab.row(first["id"]))), before)
        out["caps-b200"] = norm(lab.call("GET", "/capabilities")[1]["llama-server"])
        out["live"] = norm(CatalogTestCase.live(lab, "live:caps", "live:runtime"))
        out["installed-b200"] = self.installed(lab, norm, "llama_cpp")
        status, second = lab.call("POST", "/services", {
            "profile_name": "chat2", "port": available_port(), "model": str(lab.root / "models/plain.gguf"),
            "profile": {"binary": "llama-server", "intent": {"flash_attention": True}}})
        self.assertEqual(status, 201, second)
        second_launch = wait_launch(lab, second["pid"])
        # Ports are picked per run; only the value after --port is replaced.
        out["launches"] = norm([[("<port>" if argv[i - 1] == "--port" else arg) for i, arg in enumerate(argv)]
                                for argv in (first_launch["argv"], second_launch["argv"])])
        out["services-alive"] = sorted(e["alive"] for e in lab.call("GET", "/services")[1])
        self.flags(lab)
        out["flavor-cpu"] = lab.call("GET", "/llama_cpp/flavor")
        self.flags(lab, "gpu-present")
        out["flavor-gpu"] = lab.call("GET", "/llama_cpp/flavor")
        self.flags(lab)
        for label, body in (("number-tag", {"tag": 5, "flavor": "ubuntu-x64"}),
                            ("escape-tag", {"tag": "../escape", "flavor": "ubuntu-x64"})):
            out[f"divergent:{label}"] = lab.call("POST", "/llama_cpp/install", body)
        tool_records(lab)
        return out

    def test_validation_jobs_tools_tree_activate_and_launch(self):
        seen = self.both(self.run_llama)
        hemlock, rust = seen["hemlock"], seen["rust"]
        # Intentional: Rust refuses tags that are not one directory name; the
        # release coerces 5 to "5" and joins "../escape" outside the root.
        for label in ("number-tag", "escape-tag"):
            self.assertEqual(rust.pop(f"divergent:{label}"), (400, {"error": TAG_SHAPE}))
            self.assertEqual(hemlock.pop(f"divergent:{label}")[0], 202)
        for key in hemlock:
            with self.subTest(case=key):
                self.assertEqual(rust[key], hemlock[key])
        self.assertEqual(rust.keys(), hemlock.keys())
        # Spot-check the shared answers, so parity is not parity of nonsense.
        self.assertEqual(rust["prebuilt-ok"]["row"]["status"], "complete")
        self.assertEqual(rust["source-ok"]["reply"]["mode"], "source-build")
        self.assertEqual(rust["source-conflict"]["status"], 409)
        self.assertEqual(rust["source-fail-build"]["row"]["error"][-14:], "TAIL-OF-build\n")
        self.assertEqual(len(rust["source-fail-build"]["row"]["error"]), 600)
        first, second = rust["launches"]
        self.assertTrue(first[0].endswith("/current/llama-b100/llama-server"), first)
        self.assertTrue(second[0].endswith("/current/build/bin/llama-server"), second)
        self.assertNotEqual(rust["caps-b100"]["flash-attn"], rust["caps-b200"]["flash-attn"])
        self.assertEqual(rust["services-alive"], [True, True])
        self.assertEqual(rust["flavor-cpu"], (200, {"flavor": "ubuntu-x64"}))
        self.assertEqual(rust["flavor-gpu"], (200, {"flavor": "ubuntu-vulkan-x64"}))

    def run_source_auto(self, lab, norm, engine):
        return {"source-auto": self.scenario(lab, norm, "llama_cpp", {"tag": "auto", "flavor": "source"})}

    def test_source_auto_detect_follows_the_fake_cuda_root(self):
        """flavor=source auto-detects its backend from the fake CUDA root
        (stage_install_tools), present then absent, never the host's
        /usr/local/cuda. With no nvcc the next probe is the host's
        /usr/include/vulkan/vulkan.h (identical for both agents on one host)."""
        configure = {}
        for nvcc in (True, False):
            with self.subTest(nvcc=nvcc):
                job = self.compare(self.run_source_auto, nvcc=nvcc)["source-auto"]
                self.assertEqual(job["row"]["status"], "complete", job)
                argv = [t["argv"] for t in job["tools"] if t["tool"] == "cmake" and t["argv"][:1] == ["-S"]]
                self.assertEqual(len(argv), 1, job["tools"])
                configure[nvcc] = argv[0]
                self.assertEqual(self.nvcc_hits["rust"], self.nvcc_hits["hemlock"])
                self.assertEqual(self.nvcc_hits["rust"] > 0, nvcc, self.nvcc_hits)
        self.assertIn("-DGGML_CUDA=ON", configure[True])
        self.assertIn("-DCMAKE_CUDA_COMPILER=<nvcc>", configure[True])
        self.assertFalse([arg for arg in configure[False] if "CUDA" in arg], configure[False])



SD_RELEASE = {"assets": [
    {"name": "sd-master-602-bin-Linux-Ubuntu-24.04-x86_64-vulkan.zip",
     "browser_download_url": "https://example.invalid/dl/sd-vulkan.zip"},
    {"name": "sd-master-602-bin-Linux-Ubuntu-24.04-x86_64-cuda12.zip",
     "browser_download_url": "https://example.invalid/dl/sd-cuda.zip"},
    {"name": "sd-master-602-bin-Linux-Ubuntu-24.04-x86_64.zip",
     "browser_download_url": "https://example.invalid/dl/sd-cpu.zip"},
    {"name": "sd-master-602-bin-Darwin-macOS-15-arm64.zip",
     "browser_download_url": "https://example.invalid/dl/sd-mac.zip"},
    {"name": "sd-master-602-bin-Linux-Ubuntu-24.04-x86_64-cpu.txt",
     "browser_download_url": "https://example.invalid/dl/not-a-zip"},
]}


class SdInstallRelease(InstallTestCase):
    def run_sd(self, lab, norm, engine):
        p, out = "sd_cpp", {}
        for label, body in (("bad-json", b"{"), ("null", b"null"), ("no-flavor", {"tag": "t"})):
            out[f"validate:{label}"] = lab.call("POST", "/sd_cpp/install", body)
        (lab.root / "fixtures/m602").write_text(json.dumps(SD_RELEASE))
        (lab.root / "fixtures/broken").write_text("<html>not json")
        manifest(lab, "sd-cpu.zip", {"sd-master/bin/sd-server": "@engine"})
        manifest(lab, "sd-vulkan.zip", {"README": "no binary"})
        manifest(lab, "sd-mac.zip", {"sd-server": "x"})
        out["cpu-ok"] = self.scenario(lab, norm, p, {"tag": "m602", "flavor": "cpu"})
        out["api-404"] = self.scenario(lab, norm, p, {"tag": "missing", "flavor": "cpu"})
        out["api-garbage"] = self.scenario(lab, norm, p, {"tag": "broken", "flavor": "cpu"})
        out["no-asset"] = self.scenario(lab, norm, p, {"tag": "m602", "flavor": "rocm"})
        out["unknown-flavor"] = self.scenario(lab, norm, p, {"tag": "m602", "flavor": "cuda"})
        # Prebuilts re-extract into an existing dir: m602 already has a binary.
        out["vulkan-over-existing"] = self.scenario(lab, norm, p, {"tag": "m602", "flavor": "vulkan"})
        (lab.root / "fixtures/m604").write_text(json.dumps(SD_RELEASE))
        out["no-binary"] = self.scenario(lab, norm, p, {"tag": "m604", "flavor": "vulkan"})
        (lab.root / "fixtures/m603").write_text(json.dumps(SD_RELEASE))
        out["unzip-fail"] = self.scenario(lab, norm, p, {"tag": "m603", "flavor": "macos-arm64"}, ["fail-unzip"])
        out["source-ok"] = self.scenario(lab, norm, p, {"tag": "s1", "flavor": "source"})
        out["source-conflict"] = self.scenario(lab, norm, p, {"tag": "s1", "flavor": "source"})
        out["source-head"] = self.scenario(lab, norm, p, {"tag": "head", "flavor": "source"})
        out["source-submodule-fail"] = self.scenario(lab, norm, p, {"tag": "s2", "flavor": "source"},
                                                     ["fail-submodule"])
        out["source-checkout-fail"] = self.scenario(lab, norm, p, {"tag": "s3", "flavor": "source"},
                                                    ["fail-checkout"])
        out["source-configure-fail"] = self.scenario(lab, norm, p, {"tag": "s4", "flavor": "source"},
                                                     ["fail-configure"])
        self.flags(lab)
        out["installed"] = self.installed(lab, norm, "sd_cpp")
        out["activate:unknown"] = norm(lab.call("POST", "/sd_cpp/activate", {"tag": "nope"}))
        out["activate:m602"] = norm(lab.call("POST", "/sd_cpp/activate", {"tag": "m602"}))
        out["caps-m602"] = norm(lab.call("GET", "/capabilities")[1]["sd-server"])
        out["activate:s1"] = norm(lab.call("POST", "/sd_cpp/activate", {"tag": "s1"}))
        out["caps-s1"] = norm(lab.call("GET", "/capabilities")[1]["sd-server"])
        out["live"] = norm(CatalogTestCase.live(lab, "live:caps", "live:runtime"))
        out["installed-after"] = self.installed(lab, norm, "sd_cpp")
        out["flavor"] = lab.call("GET", "/sd_cpp/flavor")
        tool_records(lab)
        return out

    def test_asset_resolution_jobs_tools_tree_and_activate(self):
        rust = self.compare(self.run_sd)
        self.assertEqual(rust["cpu-ok"]["row"]["source_url"], "https://example.invalid/dl/sd-cpu.zip")
        self.assertEqual(rust["cpu-ok"]["row"]["status"], "complete")
        self.assertEqual(rust["api-404"]["status"], 400)
        self.assertEqual(rust["vulkan-over-existing"]["row"]["status"], "complete")
        self.assertEqual(rust["no-binary"]["row"]["status"], "error")
        self.assertEqual(rust["activate:s1"][0], 200)
        self.assertEqual(rust["flavor"], (200, {"flavor": "cpu"}))


class AudioInstallRelease(InstallTestCase):
    """whisper_cpp and piper_cpp: source builds for every flavor. The CUDA
    path probes the fake CUDA root (stage_install_tools; `which nvcc` is faked
    to fail), with and without `bin/nvcc`. With no nvcc, auto-detect then
    reads the host's /usr/include/vulkan/vulkan.h (identical for both agents
    on one host)."""

    def run_audio(self, lab, norm, engine):
        out = {}
        for p in ("whisper_cpp", "piper_cpp"):
            for label, body in (("bad-json", b"{"), ("empty", {}), ("no-flavor", {"tag": "v1"})):
                out[f"{p}:validate:{label}"] = lab.call("POST", f"/{p}/install", body)
            for flavor in ("cpu", "cuda", "vulkan", "macos-arm64", "source", "rocm"):
                out[f"{p}:{flavor}"] = self.scenario(lab, norm, p, {"tag": f"v-{flavor}", "flavor": flavor})
            out[f"{p}:conflict"] = self.scenario(lab, norm, p, {"tag": "v-cpu", "flavor": "cpu"})
            out[f"{p}:head"] = self.scenario(lab, norm, p, {"tag": "LATEST", "flavor": "cpu"})
            for tag, flag in (("f1", "fail-clone"), ("f2", "fail-checkout"), ("f3", "fail-configure"),
                              ("f4", "fail-build"), ("f5", "nobin-build")):
                out[f"{p}:{flag}"] = self.scenario(lab, norm, p, {"tag": tag, "flavor": "cpu"}, [flag])
            self.flags(lab)
            out[f"{p}:installed"] = self.installed(lab, norm, p)
            out[f"{p}:activate:none"] = norm(lab.call("POST", f"/{p}/activate", {"tag": "f5"}))
            out[f"{p}:activate"] = norm(lab.call("POST", f"/{p}/activate", {"tag": "v-cpu"}))
            out[f"{p}:installed-after"] = self.installed(lab, norm, p)
            out[f"{p}:flavor"] = lab.call("GET", f"/{p}/flavor")
        out["caps"] = norm(lab.call("GET", "/capabilities")[1])
        out["live"] = norm(CatalogTestCase.live(lab, "live:caps"))
        tool_records(lab)
        return out

    def test_backends_jobs_tools_tree_and_activate(self):
        rust = self.compare(self.run_audio)
        self.assertIn("-DGGML_VULKAN=1", rust["whisper_cpp:vulkan"]["tools"][3]["argv"])
        self.assertIn("-DWHISPER_COREML=1", rust["whisper_cpp:macos-arm64"]["tools"][3]["argv"])
        self.assertTrue(rust["piper_cpp:fail-configure"]["row"]["error"].endswith("a working network)"))
        self.assertEqual(rust["caps"]["whisper-server"], {"installed": True})
        self.assertEqual(rust["caps"]["piper"], {"installed": True})
        # Each agent named its own probe of the fake root (raw paths in NVCC_SEEN).
        configure = [t["argv"] for t in rust["whisper_cpp:cuda"]["tools"] if t["argv"][:1] == ["-S"]]
        self.assertEqual(len(configure), 1, rust["whisper_cpp:cuda"]["tools"])
        self.assertIn("-DCMAKE_CUDA_COMPILER=<nvcc>", configure[0])
        self.assertEqual(self.nvcc_hits["rust"], self.nvcc_hits["hemlock"])
        self.assertGreater(self.nvcc_hits["rust"], 0)

    def test_cuda_flavor_without_nvcc_under_the_fake_root(self):
        rust = self.compare(self.run_audio, nvcc=False)
        self.assertEqual(self.nvcc_hits, {"hemlock": 0, "rust": 0})
        # piper builds CPU-only for every flavor; whisper's CUDA job fails.
        row = rust["whisper_cpp:cuda"]["row"]
        self.assertEqual(row["status"], "error")
        self.assertTrue(row["error"].startswith("flavor=cuda but nvcc not found on PATH or /usr/local/cuda/bin"),
                        row["error"])
        self.assertNotIn("CMAKE_CUDA_COMPILER", json.dumps(rust))


class InstallHandoffRelease(InstallTestCase):
    """Rows and the install tree written by one agent are read by the other
    (sequential takeover on the same DB file and HOME)."""

    def check(self, first, second):
        with fixture() as lab:
            stage_install_tools(lab)
            manifest(lab, "llama-b100-bin-ubuntu-x64.tar.gz", {"llama-b100/llama-server": "@engine"})
            lab.agent(first, heartbeat_seconds=120)
            for p, body in (("llama_cpp", {"tag": "b100", "flavor": "ubuntu-x64"}),
                            ("llama_cpp", {"tag": "b200", "flavor": "source"}),
                            ("whisper_cpp", {"tag": "v1", "flavor": "cpu"}),
                            ("piper_cpp", {"tag": "p1", "flavor": "cpu"})):
                status, reply = lab.call("POST", f"/{p}/install", body)
                self.assertEqual(status, 202, reply)
                self.assertEqual(self.settle(lab, p, reply["install_id"])["status"], "complete")
            self.assertEqual(lab.call("POST", "/llama_cpp/activate", {"tag": "b200"})[0], 200)
            self.assertEqual(lab.call("POST", "/whisper_cpp/activate", {"tag": "v1"})[0], 200)
            views = {}
            for owner in (first, second):
                if owner == second:
                    lab.handoff()
                    lab.agent(second, heartbeat_seconds=120)
                views[owner] = {p: lab.call("GET", f"/{p}/installed") for p in INSTALL_ENGINES}
                views[owner]["caps"] = lab.call("GET", "/capabilities")[1]
            self.assertEqual(views[second], views[first])
            self.assertTrue(views[second]["llama_cpp"][1]["current_path"].endswith(
                "/llama-server/current/build/bin/llama-server"))
            # The new owner can flip back and launch the other build.
            self.assertEqual(lab.call("POST", "/llama_cpp/activate", {"tag": "b100"})[0], 200)
            status, svc = lab.call("POST", "/services", {
                "profile_name": "chat", "port": available_port(), "model": str(lab.root / "models/plain.gguf"),
                "profile": {"binary": "llama-server", "intent": {"context": 512}}})
            self.assertEqual(status, 201, svc)
            self.assertTrue(wait_launch(lab, svc["pid"])["argv"][0].endswith("/current/llama-b100/llama-server"))

    def test_hemlock_installs_rust_takes_over(self):
        self.check("hemlock", "rust")

    def test_rust_installs_hemlock_takes_over(self):
        self.check("rust", "hemlock")


class InstallInterruptRelease(InstallTestCase):
    """(1) The agent is SIGKILLed while a source build blocks in the fake
    cmake, then restarted: job row, /installed, /flavor and a retry of the
    same install. (2) The first heartbeat after /llama_cpp/activate carries
    the activated runtime."""

    def interrupted(self, lab, norm, engine):
        gate, blocked, released = (lab.root / f"{n}-build" for n in ("block", "blocked", "released"))
        gate.write_text("")
        try:
            status, reply = lab.call("POST", "/llama_cpp/install", {"tag": "b300", "flavor": "source"})
            self.assertEqual(status, 202, reply)
            install_id = reply["install_id"]
            deadline(blocked.exists, limit=30)
            out = {"reply": reply, "row_before": self.job_row(lab, "llama_cpp", install_id)}
            lab.owner.kill()
            lab.owner.wait(timeout=4)
            lab.owner = None
            lab.agent(engine, heartbeat_seconds=120)
            out["row_after_restart"] = self.job_row(lab, "llama_cpp", install_id)
            out["installed"] = self.installed(lab, norm, "llama_cpp")
            out["flavor"] = lab.call("GET", "/llama_cpp/flavor")
            out["tree_while_blocked"] = install_tree(lab, "llama-server")
        finally:
            # Let the orphaned build tool exit (it writes nothing more).
            gate.unlink(missing_ok=True)
        deadline(released.exists, limit=10)
        tool_records(lab)
        status, retry = lab.call("POST", "/llama_cpp/install", {"tag": "b300", "flavor": "source"})
        out["retry"] = (status, retry)
        if status == 202:
            out["retry_row"] = self.settle(lab, "llama_cpp", retry["install_id"])
        out["retry_tools"] = tool_records(lab)
        out["row_final"] = self.job_row(lab, "llama_cpp", install_id)
        out["installed_final"] = self.installed(lab, norm, "llama_cpp")
        out["tree_final"] = install_tree(lab, "llama-server")
        return norm(out)

    def test_agent_killed_mid_install(self):
        seen = self.compare(lambda lab, norm, engine: {"interrupted": self.interrupted(lab, norm, engine)})
        run = seen["interrupted"]
        self.assertEqual(run["row_before"]["status"], "building")
        # Both runtimes leave the dead job 'building' after the restart and
        # refuse a retry of the tag because its target dir exists.
        self.assertEqual(run["row_after_restart"]["status"], "building")
        self.assertEqual(run["row_final"]["status"], "building")
        self.assertEqual(run["retry"][0], 409)
        self.assertTrue(run["retry"][1]["error"].startswith("target dir already exists: "))

    def test_next_heartbeat_runtime_after_activate(self):
        seen = {}
        for engine in ("hemlock", "rust"):
            with fixture() as lab:
                stage_install_tools(lab)
                manifest(lab, "llama-b100-bin-ubuntu-x64.tar.gz", {"llama-b100/llama-server": "@engine"})
                lab.server.raw_capture = captured = []
                lab.agent(engine, heartbeat_seconds=1)
                deadline(lambda: len(captured) >= 2)
                out = {"boot": captured[0]["runtime"]}
                status, reply = lab.call("POST", "/llama_cpp/install", {"tag": "b100", "flavor": "ubuntu-x64"})
                self.assertEqual(status, 202, reply)
                self.assertEqual(self.settle(lab, "llama_cpp", reply["install_id"])["status"], "complete")
                after_install = len(captured)
                deadline(lambda: len(captured) > after_install)
                # Installed but not active: the heartbeat runtime is unchanged.
                out["installed_not_active"] = captured[-1]["runtime"]
                status, _ = lab.call("POST", "/llama_cpp/activate", {"tag": "b100"})
                self.assertEqual(status, 200)
                after = len(captured)
                deadline(lambda: len(captured) > after + 1)
                out["next"] = captured[after]["runtime"]
                out["following"] = captured[after + 1]["runtime"]
                out["live"] = CatalogTestCase.live(lab, "live:runtime")
                seen[engine] = InstallNormalizer(lab)(out)
        self.maxDiff = None
        self.assertEqual(seen["rust"], seen["hemlock"])
        runtime = seen["hemlock"]["next"]["llama_server"]
        self.assertEqual(runtime["version"], "4242")
        self.assertTrue(runtime["binary"].endswith("/current/llama-b100/llama-server"))


# ── boot, reap and reconcile ────────────────────────────────────────────────

# Real llama-servers run on these ports on the development host. A fixture
# row never uses them, so v0.9.7's pgrep-based discovery (which lists every
# same-UID llama-server) can never match one of them to fixture history.
HOST_ENGINE_PORTS = frozenset({18571, 18572})


def boot_port(norm, label):
    port = available_port()
    while port in HOST_ENGINE_PORTS:
        port = available_port()
    return norm.port(port, label)


def enable_pgrep(lab):
    """v0.9.7 finds orphans with `pgrep -u <uid> -f <engine>`; the fixture PATH
    otherwise holds only id/stat/ps, which silently disables its discovery.
    pgrep only reads the process table. The Rust agent scans /proc itself and
    matches only the fixture's resolved engine executable."""
    (lab.root / "bin/pgrep").symlink_to("/usr/bin/pgrep")


def write_db(lab):
    # Only between agents (no owner running), except where noted.
    return contextlib.closing(sqlite3.connect(lab.root / "state/witchgrid-agent.db", timeout=2))


def copy_row(db, source_id, new_id, **changes):
    columns = [r[1] for r in db.execute("pragma table_info(services)")]
    row = dict(zip(columns, db.execute("select * from services where id = ?", (source_id,)).fetchone()))
    row.update(id=new_id, **changes)
    db.execute(f"insert into services ({', '.join(row)}) values ({', '.join('?' * len(row))})",
               list(row.values()))


def db_rows(lab, norm):
    """Every services row in insertion order. IDs and PIDs are labelled in
    that order (not per column order, which differs between a Hemlock- and a
    Rust-created schema); VRAM observations are excluded as in row_view."""
    with lab.read_db() as db:
        db.row_factory = sqlite3.Row
        rows = [dict(r) for r in db.execute("select * from services order by rowid")]
    for row in rows:
        norm.ids.setdefault(row["id"], f"<id:{len(norm.ids)}>")
        norm.pids.setdefault(row["pid"], f"<pid:{len(norm.pids)}>")
    return [norm(row_view(row)) for row in rows]


def listing(lab, norm):
    status, entries = lab.call("GET", "/services")
    assert status == 200, entries
    # Same-second rows tie on started_at; compare in a stable order.
    return sorted((norm(listing_view(e)) for e in entries), key=lambda e: json.dumps(e, sort_keys=True))


def kill_launched(lab, pid):
    """SIGKILL a fake engine the fixture's agent launched (its launch record
    proves it), through a pidfd so a recycled PID is never signalled."""
    wait_launch(lab, pid)
    rec = deadline(lambda: {r["pid"]: r for _, r in lab.markers()}.get(pid))
    pidfd = os.pidfd_open(pid)
    try:
        # Checked after the pidfd exists, so PID reuse cannot retarget it.
        assert stat(pid)[1:] == marker_identity(rec), "not the fixture's engine"
        signal.pidfd_send_signal(pidfd, signal.SIGKILL)
    finally:
        os.close(pidfd)
    deadline(lambda: process_gone(pid))


def engine_payload(models, label):
    return {
        "llama": {"profile_name": "chat", "gpus": [1], "model": str(models / "vl/model.gguf"),
                  "profile": {"binary": "llama-server", "__version": 2, "intent": {"context": 4096}}},
        "sd": {"profile_name": "image", "gpus": [0], "model": str(models / "plain.gguf"),
               "profile": {"binary": "sd-server", "extra_flags": ["--offload-to-cpu"]}},
    }[label]


def start_engine(test, lab, norm, label, *, name=None, model=None):
    payload = engine_payload(lab.root / "models", label)
    if name is not None:
        payload["profile_name"] = name
    if model is not None:
        payload["model"] = model
    port = boot_port(norm, name or label)
    status, body = lab.call("POST", "/services", payload | {"port": port})
    test.assertEqual(status, 201, body)
    wait_launch(lab, body["pid"])
    return body


AGENT_LOG_TAGS = re.compile(r"^\[(orphan|adopt|reconcile|watchdog)\] ")


# v0.9.7's pgrep discovery also reports the development host's own
# llama-servers (HOST_ENGINE_PORTS); Rust only scans for the fixture's
# resolved engine (recorded difference), so those lines are host noise.
HOST_ORPHAN_LINE = re.compile(r"^\[orphan\] .*port=(%s)\b" % "|".join(map(str, sorted(HOST_ENGINE_PORTS))))
# v0.9.7 skips a tick while SHARE_LOCK is held (a boot member-proxy pass can
# overlap the first tick); the skipped work runs next tick. Timing, see
# PARITY "Boot, reap and reconcile" (reconcile deferral).
DEFERRED_TICK = "[watchdog] shared-server change in progress; reconcile deferred to next tick"


def agent_log_lines(lab, norm, first=0):
    """Distinct [orphan]/[adopt]/[reconcile]/[watchdog] lines the agents
    from lab.logs[first:] wrote, normalized, in first-seen order. Repeats
    are collapsed: how many ticks fit in a sleep is timing, not contract.
    An 8-hex row-ID prefix (`row ABCD1234…`) becomes that row's label."""
    with lab.read_db() as db:
        ids = [service_id for (service_id,) in db.execute("select id from services order by rowid")]

    def row_label(match):
        full = [i for i in ids + list(norm.ids) if i.startswith(match.group(1))]
        return "row " + (norm.ids.setdefault(full[0], f"<id:{len(norm.ids)}>") if full else "<gone>") + "…"
    seen = []
    for path in lab.logs[first:]:
        for line in path.read_text(errors="replace").splitlines():
            if not AGENT_LOG_TAGS.match(line) or HOST_ORPHAN_LINE.match(line) or line == DEFERRED_TICK:
                continue
            line = re.sub(r"row ([0-9A-F]{8})…", row_label, norm(line))
            if line not in seen:
                seen.append(line)
    return seen


# v0.9.7 runs its supervisor tick (reap/respawn) on the heartbeat task,
# right after that task's blocking /register POST (agent.hml heartbeat_loop
# -> cp_post_json -> http post, ~20 s client timeout). One late or lost
# /register reply therefore holds the next reap for up to ~21 s, and logs
# nothing until the POST times out. Measured against the fixture CP: a reply
# held 8 s delayed the reap 9.0 s with no log line; held 20 s or 60 s, the
# reap came 21.0 s later, after "[heartbeat] CP unreachable". The Rust agent
# keeps its tick off the register path (2 s request timeout), so only the
# release's waits get this allowance.
HEMLOCK_STALLED_REGISTER_SECONDS = 22


def wait_tick(lab, engine, check, *, limit=14):
    """deadline() for a state change made by the agent's supervisor tick."""
    posts = len(lab.server.envelopes)
    extra = HEMLOCK_STALLED_REGISTER_SECONDS if engine == "hemlock" else 0
    try:
        return deadline(check, limit=limit + extra)
    except AssertionError as error:
        raise AssertionError(f"{error}; {engine} /register posts meanwhile: "
                             f"{len(lab.server.envelopes) - posts}") from None


def assert_runs_equal(test, hemlock, rust):
    test.maxDiff = None
    test.assertEqual(rust.keys(), hemlock.keys())
    for key in hemlock:
        with test.subTest(step=key):
            test.assertEqual(rust[key], hemlock[key])


class BootOrphanRelease(unittest.TestCase):
    """v0.9.7 `discover_orphan_{llama,sd}_servers`: engine processes that
    outlived their agent and whose rows were retired are re-attached at boot
    to the newest dead/stopped row on the same port and model; ineligible
    processes are left alone. Both runs start from an identical fixture
    created by the pinned release, then the agent under test boots."""

    def test_orphan_llama_and_sd_adopted(self):
        assert_runs_equal(self, self.run_adoption("hemlock"), self.run_adoption("rust"))

    def run_adoption(self, engine):
        with fixture() as lab:
            stage_engines(lab)
            enable_pgrep(lab)
            norm = Normalizer(lab)
            lab.agent("hemlock", heartbeat_seconds=1)
            created = {label: start_engine(self, lab, norm, label) for label in ("llama", "sd")}
            identities = {label: stat(body["pid"]) for label, body in created.items()}
            lab.handoff()
            # Retired rows whose processes survived (v0.9.7's adoption case).
            with write_db(lab) as db, db:
                db.execute("update services set state = 'dead'")
            launches = len(launch_records(lab))
            first_log = len(lab.logs)
            lab.agent(engine, heartbeat_seconds=1)
            time.sleep(2.5)  # boot discovery, first reconcile and two ticks
            out = {
                "log": agent_log_lines(lab, norm, first_log),
                "rows": db_rows(lab, norm), "listing": listing(lab, norm),
                "relaunched": len(launch_records(lab)) - launches,
                "same_processes": {k: stat(b["pid"]) == identities[k] for k, b in created.items()},
            }
            stops = {}
            for label, body in created.items():
                status, report = lab.call("POST", "/services/stop",
                                          {"id": body["id"], "grace_s": 2, "report": True})
                stops[label] = (status, report.get("gone"), lab.row(body["id"])["state"])
            out["stops"] = stops
            out["rows_after_stop"] = db_rows(lab, norm)
            self.assertEqual(out["relaunched"], 0)
            self.assertEqual(out["same_processes"], {"llama": True, "sd": True})
            self.assertEqual([r["state"] for r in out["rows"]], ["running", "running"])
            self.assertEqual(stops, {"llama": (200, True, "stopped"), "sd": (200, True, "stopped")})
            self.assertEqual([line.split(" — ")[0] for line in out["log"]],
                             ["[adopt] pid <pid> port=<port:llama> profile=chat v2",
                              "[adopt] sd pid <pid> port=<port:sd> profile=image vnull"])
            return out

    def test_ineligible_orphans_ignored(self):
        hemlock, rust = self.run_ineligible("hemlock"), self.run_ineligible("rust")
        # Recorded difference (PARITY "Boot, reap and reconcile"): v0.9.7
        # adopts any same-UID process whose argv[0] merely contains
        # "llama-server"; Rust requires the agent's resolved engine binary.
        self.assertEqual(hemlock["alt"], ("running", True))
        self.assertEqual(rust["alt"], ("dead", False))
        alt_adopt = [line for line in hemlock["log"] if line.startswith("[adopt] ")
                     and "profile=alt-history " in line]
        self.assertEqual(len(alt_adopt), 1)
        self.assertNotIn(alt_adopt[0], rust["log"])
        hemlock["log"].remove(alt_adopt[0])
        for run in (hemlock, rust):
            run.pop("alt")
            run["rows"] = [r for r in run["rows"] if r["profile"] != "alt-history"]
        assert_runs_equal(self, hemlock, rust)
        states = {r["profile"]: r["state"] for r in hemlock["rows"]}
        self.assertEqual(states, {"chat": "running", "chat-history": "dead", "other-history": "dead"})

    def run_ineligible(self, engine):
        with fixture() as lab:
            stage_engines(lab, sd=False)
            enable_pgrep(lab)
            norm = Normalizer(lab)
            models = lab.root / "models"
            lab.agent("hemlock", heartbeat_seconds=1)
            chat = start_engine(self, lab, norm, "llama")
            lab.handoff()
            # Two same-UID processes the fixture starts itself: another build
            # whose path contains "llama-server", and another program whose
            # command line (not argv[0]) mentions it. Both serve their port.
            build_fake_engine(lab, lab.root / "alt/llama-server")
            build_fake_engine(lab, lab.root / "other/witch-engine")
            ports = {name: boot_port(norm, name) for name in ("alt", "other")}
            other_model = str(models / "llama-server-weights.gguf")
            procs = []
            try:
                for name, program, model in (("alt", lab.root / "alt/llama-server", chat["model_path"]),
                                             ("other", lab.root / "other/witch-engine", other_model)):
                    procs.append(subprocess.Popen(
                        [program, "-m", model, "--port", str(ports[name]), "--host", "0.0.0.0"],
                        cwd=lab.root, env=lab.env(), start_new_session=True,
                        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
                    self.assertEqual(lab.inspect_health(ports[name]), 200)
                with write_db(lab) as db, db:
                    # History rows matching each process's port and model, and
                    # one matching the still-tracked chat process.
                    copy_row(db, chat["id"], "alt-row", profile="alt-history", port=ports["alt"],
                             state="dead", pid=0)
                    copy_row(db, chat["id"], "other-row", profile="other-history", port=ports["other"],
                             model_path=other_model, state="dead", pid=0)
                    copy_row(db, chat["id"], "tracked-row", profile="chat-history", state="dead", pid=0)
                # Label PIDs by role: the alt row's PID differs by design.
                norm.pids.update({chat["pid"]: "<pid:chat>", 0: "<pid:none>", procs[0].pid: "<pid:alt>"})
                launches = len(launch_records(lab))
                first_log = len(lab.logs)
                lab.agent(engine, heartbeat_seconds=1)
                time.sleep(2.5)
                alt = lab.row("alt-row")
                out = {
                    "log": agent_log_lines(lab, norm, first_log),
                    "alt": (alt["state"], alt["pid"] == procs[0].pid),
                    "rows": db_rows(lab, norm), "listing": [e for e in listing(lab, norm)
                                                            if e["profile"] != "alt-history"],
                    "relaunched": len(launch_records(lab)) - launches,
                    "chat_pid_same": lab.row(chat["id"])["pid"] == chat["pid"],
                    "others_alive": [p.poll() is None for p in procs],
                }
                lab.handoff()
                return out
            finally:
                for proc in procs:
                    proc.kill()
                    with contextlib.suppress(ChildProcessError, subprocess.TimeoutExpired):
                        proc.wait(timeout=4)


class HistoryPruneRelease(unittest.TestCase):
    """v0.9.7 `prune_service_history` after reap, after a watchdog respawn
    and for a shared server superseded by a restart: the services table is
    compared row for row (normalized) between the release and Rust."""

    def test_reap_then_prune_with_auto_restart_off(self):
        assert_runs_equal(self, self.run_reap("hemlock"), self.run_reap("rust"))

    def run_reap(self, engine):
        with fixture() as lab:
            stage_engines(lab)
            norm = Normalizer(lab)
            lab.agent(engine, heartbeat_seconds=1)
            self.assertEqual(lab.call("PUT", "/settings", {"auto_restart": False}),
                             (200, {"auto_restart": False}))
            chat = start_engine(self, lab, norm, "llama")
            image = start_engine(self, lab, norm, "sd")
            # History rows: one past the 7-day window, one recent (kept).
            # Written while the agent runs (WAL + 5 s busy timeout on both
            # agents; ~1000 such commits across every tick phase never cost
            # v0.9.7 a tick).
            with write_db(lab) as db, db:
                copy_row(db, chat["id"], "ancient-row", profile="ancient", state="dead", pid=0,
                         started_at="2000-01-01 00:00:00")
                copy_row(db, chat["id"], "recent-row", profile="recent", state="dead", pid=0)
            kill_launched(lab, chat["pid"])
            wait_tick(lab, engine, lambda: lab.row(chat["id"])["state"] == "dead")
            time.sleep(1.5)
            out = {"after_reap": db_rows(lab, norm)}
            status, _ = lab.call("POST", "/services/stop", {"id": image["id"], "grace_s": 2})
            self.assertEqual(status, 204)
            time.sleep(1.5)
            out["after_stop"] = db_rows(lab, norm)
            # Running again supersedes both terminal rows on the next tick.
            start_engine(self, lab, norm, "llama", name="chat")
            start_engine(self, lab, norm, "sd", name="image")
            time.sleep(2.5)
            out["after_supersede"] = db_rows(lab, norm)
            out["listing"] = listing(lab, norm)
            self.assertEqual([r["profile"] for r in out["after_reap"]], ["chat", "image", "recent"])
            self.assertEqual([r["state"] for r in out["after_supersede"]], ["dead", "running", "running"])
            return out

    def test_respawn_rows_after_child_killed(self):
        assert_runs_equal(self, self.run_respawn("hemlock"), self.run_respawn("rust"))

    def run_respawn(self, engine):
        with fixture() as lab:
            stage_engines(lab)
            norm = Normalizer(lab)
            lab.agent(engine, heartbeat_seconds=1)
            out = {}
            for label in ("llama", "sd"):
                first = start_engine(self, lab, norm, label)
                kill_launched(lab, first["pid"])

                def respawned():
                    with lab.read_db() as db:
                        return db.execute("select count(*) from services where pid <> ? and state = 'running' "
                                          "and profile = ?", (first["pid"], first["profile"])).fetchone()[0]
                wait_tick(lab, engine, respawned, limit=20)
                time.sleep(1.5)  # the tick after the respawn
                out[label] = db_rows(lab, norm)
            out["listing"] = listing(lab, norm)
            self.assertEqual([(r["profile"], r["restart_count"]) for r in out["sd"]], [("chat", 1), ("image", 1)])
            return out

    def test_shared_server_superseded_rows_after_restart(self):
        assert_runs_equal(self, self.run_shared("hemlock"), self.run_shared("rust"))

    def run_shared(self, engine):
        with fixture() as lab:
            stage_shared(lab)
            norm = SharedNormalizer(lab)
            base = shared_port_base()
            norm.internal(base)
            lab.agent(engine, heartbeat_seconds=1, extra_env={"WITCHGRID_SHARED_PORT_BASE": str(base)})
            out = {}
            for name in ("luna", "fam"):  # fam is not covered: the server restarts
                status, body = lab.call("POST", "/services",
                                        share_payload(lab, name, boot_port(norm, name)))
                self.assertEqual(status, 201, body)
                norm.label(name, id=body["id"])
                if name == "luna":
                    out["first_join"] = db_rows(lab, norm)
            # The superseded server row is 'stopped' until the next tick
            # prunes it (racing the tick, so only the settled table is compared).
            time.sleep(2.5)
            out["after_ticks"] = db_rows(lab, norm)
            self.assertEqual([(r["share_role"], r["state"]) for r in out["after_ticks"]],
                             [("member", "running"), ("server", "running"), ("member", "running")])
            return out


class ReconcilePolicyRelease(unittest.TestCase):
    """v0.9.7 `reconcile_services` policy: auto-restart off, stopped intent
    across an agent restart, the five-rapid-attempt park and the 120 s
    stability reset (exercised with a backdated `started_at`)."""

    def test_auto_restart_off_reaps_without_respawn(self):
        assert_runs_equal(self, self.run_off("hemlock"), self.run_off("rust"))

    def run_off(self, engine):
        with fixture() as lab:
            stage_engines(lab, sd=False)
            norm = Normalizer(lab)
            lab.agent(engine, heartbeat_seconds=1)
            lab.call("PUT", "/settings", {"auto_restart": False})
            chat = start_engine(self, lab, norm, "llama")
            launches = len(launch_records(lab))
            kill_launched(lab, chat["pid"])
            wait_tick(lab, engine, lambda: lab.row(chat["id"])["state"] == "dead")
            time.sleep(2.5)
            out = {"rows": db_rows(lab, norm), "listing": listing(lab, norm),
                   "relaunched": len(launch_records(lab)) - launches}
            # Still off after an agent restart: boot reconcile only reaps.
            lab.handoff()
            lab.agent(engine, heartbeat_seconds=1)
            time.sleep(2.5)
            out["after_restart"] = db_rows(lab, norm)
            out["relaunched_after_restart"] = len(launch_records(lab)) - launches
            out["log"] = agent_log_lines(lab, norm)
            self.assertEqual(out["relaunched_after_restart"], 0)
            return out

    def test_stopped_intent_survives_agent_restart(self):
        assert_runs_equal(self, self.run_stopped("hemlock"), self.run_stopped("rust"))

    def run_stopped(self, engine):
        with fixture() as lab:
            stage_engines(lab)
            enable_pgrep(lab)
            norm = Normalizer(lab)
            lab.agent(engine, heartbeat_seconds=1)
            chat = start_engine(self, lab, norm, "llama")
            image = start_engine(self, lab, norm, "sd")
            status, _ = lab.call("POST", "/services/stop", {"id": chat["id"], "grace_s": 2})
            self.assertEqual(status, 204)
            launches = len(launch_records(lab))
            identity = stat(image["pid"])
            lab.handoff()
            lab.agent(engine, heartbeat_seconds=1)
            time.sleep(2.5)
            out = {"rows": db_rows(lab, norm), "listing": listing(lab, norm),
                   "relaunched": len(launch_records(lab)) - launches,
                   "image_same": stat(image["pid"]) == identity, "log": agent_log_lines(lab, norm)}
            self.assertEqual([r["state"] for r in out["rows"]], ["stopped", "running"])
            self.assertEqual(out["relaunched"], 0)
            return out

    def test_five_rapid_crashes_park(self):
        assert_runs_equal(self, self.run_crash_loop("hemlock"), self.run_crash_loop("rust"))

    def run_crash_loop(self, engine):
        with fixture() as lab:
            stage_engines(lab, sd=False)
            (lab.root / "models/crash.gguf").write_bytes(b"not a real gguf")
            norm = Normalizer(lab)
            lab.agent(engine, heartbeat_seconds=1)
            crashy = start_engine(self, lab, norm, "llama", name="crashy",
                                  model=str(lab.root / "models/crash.gguf"))

            def parked():
                with lab.read_db() as db:
                    return db.execute("select count(*) from services where state = 'failed'").fetchone()[0]
            deadline(parked, limit=90)
            time.sleep(2.5)  # parked rows stay parked
            out = {"rows": db_rows(lab, norm), "listing": listing(lab, norm),
                   "launches": len(launch_records(lab)), "first_pruned": lab_has_no_row(lab, crashy["id"]),
                   "log": agent_log_lines(lab, norm)}
            self.assertEqual([(r["state"], r["restart_count"]) for r in out["rows"]], [("failed", 5)])
            self.assertEqual(out["launches"], 6)
            self.assertEqual(out["log"][:5], [f"[watchdog] restarted crashy on port <port:crashy> (pid <pid>, "
                                              f"attempt {n})" for n in range(1, 6)])
            return out

    def test_stable_uptime_resets_the_count(self):
        assert_runs_equal(self, self.run_stable("hemlock"), self.run_stable("rust"))

    def run_stable(self, engine):
        with fixture() as lab:
            stage_engines(lab, sd=False)
            norm = Normalizer(lab)
            lab.agent(engine, heartbeat_seconds=1)
            stable = start_engine(self, lab, norm, "llama", name="stable")
            rapid = start_engine(self, lab, norm, "llama", name="rapid")
            lab.handoff()
            for body in (stable, rapid):
                kill_launched(lab, body["pid"])
            # Five rapid attempts already used; only the stable row ran 120 s+.
            with write_db(lab) as db, db:
                db.execute("update services set restart_count = 5, "
                           "started_at = datetime('now', '-300 seconds') where id = ?", (stable["id"],))
                db.execute("update services set restart_count = 5, "
                           "started_at = datetime('now', '-60 seconds') where id = ?", (rapid["id"],))
            lab.agent(engine, heartbeat_seconds=1)
            time.sleep(2.5)
            out = {"rows": db_rows(lab, norm), "listing": listing(lab, norm), "log": agent_log_lines(lab, norm)}
            self.assertEqual([(r["profile"], r["state"], r["restart_count"]) for r in out["rows"]],
                             [("rapid", "failed", 5), ("stable", "running", 1)])
            return out


def lab_has_no_row(lab, service_id):
    with lab.read_db() as db:
        return db.execute("select count(*) from services where id = ?", (service_id,)).fetchone()[0] == 0



# ── live inventory, measured VRAM and unmanaged processes ───────────────────

INVENTORY_GPUS = ("0, Fake GPU, 24576, 20000, GPU-fake-0, 100.5, 350.0, 45\n"
                  "1, Fake GPU Two, 12288, 12000, GPU-fake-1, [N/A], [N/A], [N/A]\n")
SQUATTER_PORT = 23456  # spelled in the squatter's argv (--port)
SQUATTER_LISTEN = 23999  # what the fake ss reports for it
INVENTORY_TOOLS = {
    # Each fake reads its stdout from <root>/inventory so a test can change
    # the next sample between heartbeats. Unexpected argv exits 64.
    "nvidia-smi": r"""D=__DATA__
case "$1" in
--query-gpu=index,name,memory.total,memory.free,uuid,power.draw,power.limit,temperature.gpu) f=gpus;;
--query-compute-apps=pid,used_memory,gpu_uuid) f=apps;;
--query-compute-apps=pid,process_name,used_memory,gpu_uuid) f=procs;;
*) exit 64;;
esac
[ "$#" -eq 2 ] && [ "$2" = --format=csv,noheader,nounits ] || exit 64
[ -e "$D/nvidia.fail" ] && exit 9
exec /bin/cat "$D/nvidia.$f"
""",
    "ss": r"""[ "$#" -eq 1 ] && [ "$1" = -Hltnp ] || exit 64
exec /bin/cat __DATA__/ss.out
""",
    # Owner lookups get a fixed identity; v0.9.7's orphan UID probe
    # (stat -c %u) still sees the real owner.
    "stat": r"""if [ "$#" -eq 3 ] && [ "$1" = -c ] && [ "$2" = "%U %u" ]; then echo "fixture-user 4242"; exit 0; fi
exec /usr/bin/stat "$@"
""",
    # v0.9.7 runs `df -B1 <path>`, Rust `df -B1 -- <path>`.
    "df": r"""[ "$1" = -B1 ] || exit 64
p=$2; [ "$p" = -- ] && p=$3
[ -e __DATA__/df.fail ] && exit 1
case "$p" in
*/scan-a) echo 'Filesystem 1B-blocks Used Available Use% Mounted on'; echo '/dev/fake2 5368709120 0 4294967296 20% /scan';;
*) echo 'Filesystem 1B-blocks Used Available Use% Mounted on'; echo '/dev/fake 10737418240 1073741824 9663676416 10% /';;
esac
""",
}


def stage_inventory(lab, *, rocm=None):
    data = lab.root / "inventory"
    data.mkdir()
    (lab.root / "bin/stat").unlink()
    for name, body in INVENTORY_TOOLS.items():
        path = lab.root / "bin" / name
        path.write_text("#!/bin/sh\n" + body.replace("__DATA__", shlex_quote(str(data))))
        path.chmod(0o700)
    if rocm is not None:
        path = lab.root / "bin/rocm-smi"
        path.write_text(f"#!/bin/sh\nprintf '%s\\n' {shlex_quote(rocm)}\n")
        path.chmod(0o700)
    # v0.9.7's CPU temperature probe is `sh -c` over /sys with cat.
    for tool in ("sh", "cat"):
        (lab.root / "bin" / tool).symlink_to(Path("/bin") / tool)
    (lab.root / "scan-a").mkdir()
    write_inventory(lab, "nvidia.gpus", INVENTORY_GPUS)
    for name in ("nvidia.apps", "nvidia.procs", "ss.out"):
        write_inventory(lab, name, "")
    return data


def shlex_quote(text):
    return "'" + text.replace("'", "'\\''") + "'"


def write_inventory(lab, name, text):
    # Atomic, so a probe never reads a half-written sample.
    path = lab.root / "inventory" / name
    tmp = path.with_suffix(".tmp")
    tmp.write_text(text)
    tmp.replace(path)


@contextlib.contextmanager
def squatter(lab):
    """A GPU 'squatter' the agent did not spawn: the only process any kill
    test may signal besides the fixture's own fake services."""
    proc = subprocess.Popen(
        ["/usr/bin/python3", "-I", "-c", "import time; time.sleep(120)", "--port", str(SQUATTER_PORT)],
        cwd=lab.root, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        start_new_session=True, env={"PATH": "/usr/bin:/bin"})
    try:
        deadline(lambda: b"--port" in Path(f"/proc/{proc.pid}/cmdline").read_bytes())
        yield proc
    finally:
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=4)


def squat_samples(lab, squat, *apps):
    """Fake compute apps: every (pid, name, MB, GPU) row, then the squatter."""
    rows = [*apps, (squat, "python3", 512, "GPU-fake-0")]
    write_inventory(lab, "nvidia.apps", "".join(f"{p}, {mb}, {g}\n" for p, _, mb, g in rows))
    write_inventory(lab, "nvidia.procs", "".join(f"{p}, {n}, {mb}, {g}\n" for p, n, mb, g in rows))
    write_inventory(lab, "ss.out", f'LISTEN 0 128 127.0.0.1:{SQUATTER_LISTEN} 0.0.0.0:* '
                                   f'users:(("python3",pid={squat},fd=3))\n')


class InventoryNormalizer(SharedNormalizer):
    """SharedNormalizer plus SQLite measurement timestamps (wall clock)."""

    def __call__(self, value, key=None):
        if key in ("measured_at", "vram_measured_at") and value is not None:
            return "<time>"
        return super().__call__(value, key)


def inventory_view(record, norm):
    out = {key: copy_json(record[key]) for key in INVENTORY_KEYS}
    hardware = out["hardware"]
    if isinstance(hardware, dict):
        # Live host readings, not fixtures: free RAM moves between samples,
        # and the CPU temperature is read from the real /sys at different
        # moments (compare only that both runtimes found one, or neither).
        hardware["ram_free_mb"] = "<live>"
        hardware["cpu_temp_c"] = type(hardware["cpu_temp_c"]).__name__
    return norm(out)


def copy_json(value):
    return json.loads(json.dumps(value))


def registrations_from(lab, url, count):
    captured = lab.server.inventory_capture
    return deadline(lambda: (rows := [r for r in captured if r["agent_url"] == url])[count - 1:] and rows,
                    limit=20)


def chat_payload(lab, port, gpus):
    return {"profile_name": "chat", "port": port, "gpus": gpus, "model": str(lab.root / "models/plain.gguf"),
            "profile": {"binary": "llama-server", "__version": 2, "intent": {"context": 2048}}}


class InventoryRegistrationRelease(unittest.TestCase):
    """(a) boot + two heartbeats and (b) GET /vram, with a running fake llama
    and an unmanaged squatter attributed by the fake nvidia-smi."""

    def run_engine(self, engine):
        with fixture() as lab:
            build_fake_engine(lab, lab.root / "bin/llama-server")
            (lab.root / "models/plain.gguf").write_bytes(b"not a real gguf")
            stage_inventory(lab)
            norm = InventoryNormalizer(lab)
            lab.server.inventory_capture = []
            with squatter(lab) as squat:
                norm.label("squatter", pid=squat.pid)
                squat_samples(lab, squat.pid)
                extra = {"WITCHGRID_MODEL_DIRS_EXTRA": f"{lab.root}/scan-a:{lab.root}/missing-scan"}
                lab.agent(engine, heartbeat_seconds=1, extra_env=extra)
                url = f"http://127.0.0.1:{lab.agent_port}"
                boot = registrations_from(lab, url, 1)[0]
                port = norm.port(available_port(), "llama")
                status, body = lab.call("POST", "/services", chat_payload(lab, port, [0]))
                self.assertEqual(status, 201, body)
                wait_launch(lab, body["pid"])
                self.assertEqual(lab.inspect_health(port), 200)
                norm.label("llama", id=body["id"], pid=body["pid"])
                # The llama is known (filtered from unmanaged) and measured on
                # both GPUs; the squatter stays unmanaged and unclaimed.
                squat_samples(lab, squat.pid, (body["pid"], "llama-server", 2048, "GPU-fake-0"),
                              (body["pid"], "llama-server", 100, "GPU-fake-1"))
                # Skip a heartbeat that may have sampled before the write.
                mark = len(registrations_from(lab, url, 1))
                beats = registrations_from(lab, url, mark + 3)[mark + 1:mark + 3]
                status, vram = lab.call("GET", "/vram")
                self.assertEqual(status, 200)
                status, listing = lab.call("GET", "/services")
                self.assertEqual(status, 200)
                return {
                    "boot": inventory_view(boot, norm),
                    "heartbeats": [inventory_view(b, norm) for b in beats],
                    "vram": norm(vram),
                    "listing": norm([{k: e[k] for k in ("id", "vram_mb", "vram_total_mb", "vram_measured_at")}
                                     for e in listing]),
                }

    def test_boot_heartbeats_and_vram_match(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        self.assertEqual(rust["boot"], hemlock["boot"])
        self.assertEqual(rust["heartbeats"], hemlock["heartbeats"])
        self.assertEqual(rust["vram"], hemlock["vram"])
        self.assertEqual(rust["listing"], hemlock["listing"])
        # Spot-check what the comparison covers in the oracle's own output.
        boot = hemlock["boot"]
        self.assertEqual(boot["role"], "gpu")
        self.assertEqual([g["uuid"] for g in boot["hardware"]["gpus"]], ["GPU-fake-0", "GPU-fake-1"])
        self.assertEqual([(d["path"], d["role"]) for d in boot["hardware"]["disks"]],
                         [("<root>/models", "canonical"), ("<root>/scan-a", "scan")])
        self.assertEqual(boot["service_vram"], [])
        self.assertEqual(boot["unmanaged_processes"], [{
            "pid": "<pid:squatter>", "process_name": "python3", "vram_mb": 512, "gpu_index": 0,
            "owner_name": "fixture-user", "owner_uid": 4242, "ports": [SQUATTER_LISTEN, SQUATTER_PORT],
            "cmdline": f"/usr/bin/python3 -I -c import time; time.sleep(120) --port {SQUATTER_PORT}"}])
        beat = hemlock["heartbeats"][0]
        self.assertEqual(hemlock["heartbeats"][1], beat)
        self.assertEqual(beat["unmanaged_processes"], boot["unmanaged_processes"])
        [service] = beat["service_vram"]
        self.assertEqual((service["id"], service["vram_mb"], service["vram_total_mb"]),
                         ("<id:llama>", {"0": 2048, "1": 100}, 2148))
        self.assertEqual([(g["services_mb"], g["other_mb"]) for g in beat["gpu_usage"]],
                         [(2048, 4576 - 2048), (100, 288 - 100)])
        self.assertEqual(hemlock["vram"]["other"], [{"pid": "<pid:squatter>", "gpu_index": 0, "used_mb": 512}])
        self.assertEqual(hemlock["listing"][0]["vram_total_mb"], 2148)


class InventoryServicesVramRelease(unittest.TestCase):
    """(c) GET /services measured VRAM for llama, sd, local and a shared
    server + member, after GET /vram measured them."""

    def run_engine(self, engine):
        with fixture() as lab:
            stage_shared(lab)  # a LoRA-capable fake llama-server serves both kinds
            stage_engines(lab, llama=False, sd=True)
            stage_inventory(lab)
            norm = InventoryNormalizer(lab)
            base = shared_port_base()
            norm.internal(base)
            lab.agent(engine, heartbeat_seconds=120, extra_env={"WITCHGRID_SHARED_PORT_BASE": str(base)})
            ports = {label: norm.port(available_port(), label) for label in ("llama", "sd", "local", "luna")}
            created = {}
            status, created["llama"] = lab.call("POST", "/services", chat_payload(lab, ports["llama"], [0]))
            self.assertEqual(status, 201, created["llama"])
            status, created["sd"] = lab.call("POST", "/services", {
                "profile_name": "image", "port": ports["sd"], "gpus": [1], "model": str(lab.root / "models/plain.gguf"),
                "profile": {"binary": "sd-server", "__version": 4, "intent": {}, "extra_flags": []}})
            self.assertEqual(status, 201, created["sd"])
            lab.declare(ports["local"], "gpu")
            status, created["local"] = lab.call("POST", "/services", placement(ports["local"], [0]))
            self.assertEqual(status, 201, created["local"])
            worker = lab.inspect(ports["local"])["pid"]
            status, created["luna"] = lab.call("POST", "/services", share_payload(lab, "luna", ports["luna"]))
            self.assertEqual(status, 201, created["luna"])
            [server] = shared_servers(lab)
            for name in ("llama", "sd", "local", "luna"):
                norm.label(name, id=created[name]["id"], pid=created[name]["pid"])
            norm.label("server", id=server["id"], pid=server["pid"])
            norm.label("worker", pid=worker)
            for name in ("llama", "sd"):
                wait_launch(lab, created[name]["pid"])
            # The local service's GPU process is its worker (a group member);
            # the shared server's memory is its own row's, never the member's.
            write_inventory(lab, "nvidia.apps", "".join(f"{p}, {mb}, {g}\n" for p, mb, g in (
                (created["llama"]["pid"], 3000, "GPU-fake-0"), (created["sd"]["pid"], 2500, "GPU-fake-1"),
                (worker, 700, "GPU-fake-0"), (server["pid"], 1500, "GPU-fake-1"))))
            status, vram = lab.call("GET", "/vram")
            self.assertEqual(status, 200)
            status, listing = lab.call("GET", "/services")
            self.assertEqual(status, 200)
            fields = ("id", "profile", "vram_mb", "vram_total_mb", "vram_measured_at")
            for entry in vram["services"]:
                # profile_fp hashes profile_json, which can hold the temp root.
                if entry["profile_fp"] == profile_fp(lab.row(entry["id"])["profile_json"]):
                    entry["profile_fp"] = "<fp of profile_json>"
                for member in entry.get("members", []):
                    row = next(r for r in (lab.row(c["id"]) for c in created.values())
                               if r["profile"] == member["profile"])
                    if member["fp"] == profile_fp(row["profile_json"]):
                        member["fp"] = "<fp of profile_json>"
            return {
                "vram": norm(vram),
                "listing": sorted((norm({k: e[k] for k in fields}) for e in listing), key=lambda e: e["id"]),
            }

    def test_listing_reports_measured_vram_for_every_service_kind(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        self.assertEqual(rust["vram"], hemlock["vram"])
        self.assertEqual(rust["listing"], hemlock["listing"])
        listed = {e["id"]: (e["vram_mb"], e["vram_total_mb"], e["vram_measured_at"]) for e in hemlock["listing"]}
        self.assertEqual(listed, {
            "<id:llama>": ({"0": 3000}, 3000, "<time>"),
            "<id:sd>": ({"1": 2500}, 2500, "<time>"),
            "<id:local>": ({"0": 700}, 700, "<time>"),
            "<id:server>": ({"1": 1500}, 1500, "<time>"),
            "<id:luna>": ({}, 0, None),  # members are never measured
        })
        [shared] = [s for s in hemlock["vram"]["services"] if s["id"] == "<id:server>"]
        self.assertEqual(shared["members"], [{"profile": "luna-t", "fp": "<fp of profile_json>"}])
        self.assertEqual(hemlock["vram"]["other"], [])


class UnmanagedKillRelease(unittest.TestCase):
    """(d) POST /unmanaged/kill: success, unknown PID, managed PID, bad
    bodies and auth. Only fixture-spawned processes are ever signaled."""

    def run_engine(self, engine):
        secret = secrets.token_hex(16)
        with fixture(secret=secret) as lab:
            build_fake_engine(lab, lab.root / "bin/llama-server")
            (lab.root / "models/plain.gguf").write_bytes(b"not a real gguf")
            stage_inventory(lab)
            pid_max = int(Path("/proc/sys/kernel/pid_max").read_text())
            self.assertLess(pid_max, 2**31 - 1)
            bearer = "Bearer " + secret

            def kill(body, *, authorization=bearer):
                data = body if isinstance(body, bytes) else json.dumps(body).encode()
                response, raw = exchange(lab.agent_port, "POST", "/unmanaged/kill", data,
                                         authorization=authorization)
                return response.status, json.loads(raw) if raw else None

            with squatter(lab) as squat:
                lab.agent(engine, heartbeat_seconds=120)
                port = available_port()
                response, raw = exchange(lab.agent_port, "POST", "/services",
                                         json.dumps(chat_payload(lab, port, [])).encode(), authorization=bearer)
                self.assertEqual(response.status, 201, raw)
                llama = json.loads(raw)
                wait_launch(lab, llama["pid"])
                local_port = available_port()
                lab.declare(local_port, "cpu")
                response, raw = exchange(lab.agent_port, "POST", "/services",
                                         json.dumps(placement(local_port, [])).encode(), authorization=bearer)
                self.assertEqual(response.status, 201, raw)
                worker = lab.inspect(local_port)["pid"]
                out = {"auth": [], "bodies": {}}
                for authorization in (None, "Bearer wrong"):
                    out["auth"].append(kill({"pid": squat.pid}, authorization=authorization))
                    out["auth"].append(exchange(lab.agent_port, "GET", "/vram", authorization=authorization)[0].status)
                self.assertIsNone(squat.poll(), "an unauthorized request signaled the squatter")
                for label, body in (("bad-json", b"{bad"), ("empty", b""), ("array", b"[]"), ("string", b'"x"'),
                                    ("no-pid", {}), ("null-pid", {"pid": None}), ("text-pid", {"pid": "abc"}),
                                    ("overflow", {"pid": 2**31}), ("one", {"pid": 1}), ("zero", {"pid": 0}),
                                    ("negative", {"pid": -5}), ("bool", {"pid": True}),
                                    ("agent", {"pid": lab.owner.pid})):
                    out["bodies"][label] = kill(body)
                # Above pid_max no process can exist: nothing is signaled.
                out["unknown"] = kill({"pid": pid_max + 1})
                out["unknown-text"] = kill({"pid": str(pid_max + 7)})
                out["managed"] = kill({"pid": llama["pid"]})
                out["managed_alive"] = Path(f"/proc/{llama['pid']}").exists() and stat(llama["pid"])[0] not in "ZX"
                # v0.9.7 refuses only a running row's own PID; Rust also refuses
                # the local service's group member (asserted as a difference).
                out["group_member"] = kill({"pid": worker})
                time.sleep(0.3)
                out["group_member_alive"] = process_alive_view(worker)
                out["squatter"] = kill({"pid": squat.pid})
                squat.wait(timeout=4)
                out["squatter_exit"] = squat.returncode
                # The body credential is accepted like the bearer.
                out["body_token"] = kill(json.dumps({"pid": pid_max + 3, "_auth_token": secret}).encode(),
                                         authorization=None)
                out["get"] = exchange(lab.agent_port, "GET", "/unmanaged/kill", authorization=bearer)[0].status
                out["vram_post"] = exchange(lab.agent_port, "POST", "/vram", b"{}", authorization=bearer)[0].status
                out["vram_query"] = exchange(lab.agent_port, "GET", "/vram?now=1", authorization=bearer)[0].status
                return out

    def test_statuses_bodies_auth_and_signals(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        self.maxDiff = None
        managed = (409, {"error": "that pid is a managed witchgrid service — use stop"})
        # Intentional difference (PARITY "Observed mismatches"): v0.9.7 signals
        # a local service's group member; Rust refuses it as managed.
        self.assertEqual(hemlock.pop("group_member"), (200, {"ok": True}))
        self.assertFalse(hemlock.pop("group_member_alive"))
        self.assertEqual(rust.pop("group_member"), managed)
        self.assertTrue(rust.pop("group_member_alive"))
        self.assertEqual(rust, hemlock)
        self.assertEqual(hemlock["auth"], [(401, {"error": "unauthorized"}), 401] * 2)
        self.assertEqual(hemlock["bodies"]["bad-json"], (500, {"error": "internal"}))
        self.assertEqual(hemlock["bodies"]["no-pid"], (400, {"error": "pid required"}))
        self.assertEqual(hemlock["bodies"]["one"],
                         (400, {"error": "pid must be >= 2 (group/broadcast kills refused)"}))
        self.assertEqual(hemlock["bodies"]["agent"], (400, {"error": "refusing to kill the agent itself"}))
        self.assertEqual(hemlock["unknown"], (200, {"ok": True}))
        self.assertEqual(hemlock["managed"], managed)
        self.assertTrue(hemlock["managed_alive"])
        self.assertEqual((hemlock["squatter"], hemlock["squatter_exit"]), ((200, {"ok": True}), -signal.SIGTERM))
        self.assertEqual((hemlock["get"], hemlock["vram_post"], hemlock["vram_query"]), (404, 404, 404))


def process_alive_view(pid):
    try:
        return stat(pid)[0] not in ("Z", "X")
    except (FileNotFoundError, ProcessLookupError):
        return False


COLLECTOR_FAILURES = (
    # label, staging. Each is a failure v0.9.7 survives at boot and heartbeat.
    ("no-nvidia-smi", lambda lab: (lab.root / "bin/nvidia-smi").unlink()),
    ("failing-nvidia-smi", lambda lab: write_inventory(lab, "nvidia.fail", "")),
    ("garbage-rocm-smi", None),
    ("failing-df", lambda lab: write_inventory(lab, "df.fail", "")),
)


class InventoryCollectorFailureRelease(unittest.TestCase):
    """(e) Collector failures still register on boot and on heartbeats."""

    def run_engine(self, engine, label, stage):
        with fixture() as lab:
            stage_inventory(lab, rocm="not json {{{" if label == "garbage-rocm-smi" else None)
            norm = InventoryNormalizer(lab)
            lab.server.inventory_capture = []
            with squatter(lab) as squat:
                norm.label("squatter", pid=squat.pid)
                squat_samples(lab, squat.pid)
                if stage is not None:
                    stage(lab)
                lab.agent(engine, heartbeat_seconds=1)
                url = f"http://127.0.0.1:{lab.agent_port}"
                rows = registrations_from(lab, url, 3)[:3]
                self.assertIsNone(lab.owner.poll(), f"{engine} exited")
                return [inventory_view(r, norm) for r in rows]

    def test_failures_degrade_like_the_release(self):
        self.maxDiff = None
        for label, stage in COLLECTOR_FAILURES:
            with self.subTest(failure=label):
                hemlock, rust = self.run_engine("hemlock", label, stage), self.run_engine("rust", label, stage)
                self.assertEqual(rust, hemlock)
                for row in hemlock:
                    self.assertNotIn("<absent>", row.values())
                gpus = hemlock[0]["hardware"]["gpus"]
                disks = hemlock[0]["hardware"]["disks"]
                if label in ("no-nvidia-smi", "failing-nvidia-smi"):
                    self.assertEqual((hemlock[0]["role"], gpus, hemlock[0]["unmanaged_processes"]), ("cpu", [], []))
                    self.assertEqual(hemlock[0]["gpu_usage"], [])
                else:
                    self.assertEqual(len(gpus), 2)
                    self.assertEqual(len(hemlock[0]["unmanaged_processes"]), 1)
                self.assertEqual(disks, [] if label == "failing-df" else
                                 [{"path": "<root>/models", "role": "canonical", "total_mb": 10240, "free_mb": 9216}])


class InventoryMemoryFailureRelease(unittest.TestCase):
    """A failed RAM read: sysinfo(2) (what both runtimes read for RAM; no
    /proc/meminfo) fails with EFAULT, its one documented error, through a
    seccomp filter on the agent. v0.9.7 exits 1 at boot before it listens
    or registers. Rust (C3) keeps serving and registers on boot and every
    heartbeat with RAM 0/0 and the rest of the release's healthy payload."""

    def run_engine(self, engine, failing):
        with fixture() as lab:
            stage_inventory(lab)
            norm = InventoryNormalizer(lab)
            lab.server.inventory_capture = []
            wrap = seccomp_errno_wrap(SYS_SYSINFO_X86_64, errno.EFAULT) if failing else ()
            try:
                lab.agent(engine, heartbeat_seconds=1, wrap=wrap)
            except AssertionError:
                return {"exit": lab.owner.wait(timeout=4), "registrations": len(lab.server.inventory_capture),
                        "log": lab.logs[-1].read_text(errors="replace")}
            rows = registrations_from(lab, f"http://127.0.0.1:{lab.agent_port}", 3)[:3]
            self.assertIsNone(lab.owner.poll(), f"{engine} exited")
            healthz = lab.call("GET", "/healthz")
            return {"exit": None, "healthz": healthz,
                    "ram": [(r["hardware"]["ram_total_mb"], r["hardware"]["ram_free_mb"]) for r in rows],
                    "views": [inventory_view(r, norm) for r in rows],
                    "log": lab.logs[-1].read_text(errors="replace")}

    def test_release_exits_rust_registers_with_zero_ram(self):
        self.maxDiff = None
        release = self.run_engine("hemlock", True)
        self.assertEqual((release["exit"], release["registrations"]), (1, 0))
        self.assertIn("Error: total_memory() failed: Bad address", release["log"])
        self.assertNotIn("listening on", release["log"])
        healthy = self.run_engine("hemlock", False)
        rust = self.run_engine("rust", True)
        self.assertIsNone(rust["exit"])
        self.assertEqual(rust["healthz"], healthy["healthz"])
        self.assertEqual(rust["ram"], [(0, 0)] * 3)
        self.assertTrue(all(total > 0 for total, _ in healthy["ram"]), healthy["ram"])
        # Everything but the RAM counters equals the release's healthy payload.
        want = copy_json(healthy["views"])
        for view in want:
            view["hardware"]["ram_total_mb"] = 0
        self.assertEqual(rust["views"], want)
        for field in ("Total", "Free"):
            self.assertIn(f"[hardware] degraded: Memory(MemoryUnavailable({field}, Os {{ code: 14,", rust["log"])


class InventoryCollectorCrashRelease(unittest.TestCase):
    """Malformed nvidia-smi numbers throw out of v0.9.7's probe: the agent
    exits at boot and the heartbeat task dies silently later. Rust keeps
    registering with no NVIDIA cards (PARITY "Observed mismatches")."""

    def run_engine(self, engine, phase):
        with fixture() as lab:
            stage_inventory(lab)
            lab.server.inventory_capture = []
            garbage = "0, Fake GPU, lots, 400, GPU-fake-0\n"
            if phase == "boot":
                write_inventory(lab, "nvidia.gpus", garbage)
            try:
                lab.agent(engine, heartbeat_seconds=1)
            except AssertionError:
                return {"exit": lab.owner.wait(timeout=4), "registrations": len(lab.server.inventory_capture),
                        "log": lab.logs[-1].read_text(errors="replace")}
            url = f"http://127.0.0.1:{lab.agent_port}"
            registrations_from(lab, url, 2)
            if phase == "heartbeat":
                write_inventory(lab, "nvidia.gpus", garbage)
            time.sleep(1.5)  # let any in-flight heartbeat finish
            mark = len(lab.server.inventory_capture)
            time.sleep(3.2)
            later = lab.server.inventory_capture[mark:]
            return {"exit": lab.owner.poll(), "later": len(later),
                    "roles": sorted({r["role"] for r in later}), "gpus": [r["hardware"]["gpus"] for r in later]}

    def test_release_dies_rust_registers_without_nvidia_cards(self):
        boot = self.run_engine("hemlock", "boot")
        self.assertEqual((boot["exit"], boot["registrations"]), (1, 0))
        self.assertIn("Uncaught exception: Cannot parse 'lots' as integer", boot["log"])
        beat = self.run_engine("hemlock", "heartbeat")
        self.assertEqual((beat["exit"], beat["later"]), (None, 0))
        for phase in ("boot", "heartbeat"):
            with self.subTest(phase=phase):
                rust = self.run_engine("rust", phase)
                self.assertIsNone(rust["exit"])
                self.assertGreaterEqual(rust["later"], 2)
                self.assertEqual(rust["roles"], ["cpu"])
                self.assertTrue(all(gpus == [] for gpus in rust["gpus"]))


# ── Startup, agent database and HTTP envelope ─────────────────────────────

SCHEMA_HISTORY = Path(__file__).with_name("fixtures") / "agent_schema_history.json"
NETNS_CHILD = "--netns-startup-child"
FAKE_HOSTNAME = "netns-fixture-host"


def wait_exit(proc, limit=10):
    try:
        return proc.wait(timeout=limit)
    except subprocess.TimeoutExpired:
        return None


def tree_files(root):
    # The DB's -wal/-shm siblings come and go with checkpoints; the file
    # that matters for "where does the DB land" is the main file.
    return sorted(str(p.relative_to(root)) for p in root.rglob("*")
                  if not p.name.endswith(("-wal", "-shm")))


def netns_child(spec):
    """Runs inside `unshare --user --map-root-user --net --mount`: a private
    loopback where the default 0.0.0.0:8766 bind is safe, and a private
    /var/lib so the release's /var/lib/witchgrid fallback can be exercised."""
    subprocess.run(["/usr/bin/ip", "link", "set", "lo", "up"], check=True)
    subprocess.run(["/usr/bin/mount", "--bind", spec["var_lib"], "/var/lib"], check=True)
    server = HTTPServer(("127.0.0.1", 0), FakeCP)
    server.expected_secret, server.envelopes, server.registrations = None, [], []
    server.raw_capture = server.inventory_capture = server.reply = None
    threading.Thread(target=server.serve_forever, daemon=True).start()
    env = {"PATH": spec["path"], "LANG": "C",
           "WITCHGRID_CP_URL": f"http://127.0.0.1:{server.server_port}",
           "WITCHGRID_AGENT_URL": "http://127.0.0.1:8766"}
    env.update(spec["env"])
    result = {}
    with open(spec["log"], "wb") as log:
        proc = subprocess.Popen([spec["binary"]], cwd=spec["cwd"], env=env,
                                stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        try:
            def up():
                if proc.poll() is not None:
                    raise AssertionError(f"agent exited with {proc.returncode}")
                return request(8766, "GET", "/healthz")[0] == 200 and server.registrations
            deadline(up, limit=20)
            result["healthz"] = request(8766, "GET", "/healthz")
            result["scan_dirs"] = request(8766, "GET", "/scan-dirs")[1]
            result["local"] = [s["name"] for s in request(8766, "GET", "/local-services")[1]["services"]]
            record = server.registrations[0]
            result["registration"] = {key: record.get(key) for key in ("node_id", "hostname", "agent_url")}
            result["local_registered"] = [s["name"] for s in record.get("local_services", [])]
        finally:
            proc.terminate()
            result["exit"] = wait_exit(proc)
            if result["exit"] is None:
                proc.kill()
                proc.wait()
    server.shutdown()
    return result


class StartupConfigRelease(unittest.TestCase):
    """Env names, defaults and failures as v0.9.7: a unit written for the
    release must start the Rust agent unchanged."""

    @contextlib.contextmanager
    def lab(self):
        with tempfile.TemporaryDirectory(prefix="witchgrid-startup-", dir="/tmp") as directory:
            root = Path(directory)
            for name in ("home", "cwd", "bin", "var-lib"):
                (root / name).mkdir(mode=0o700)
            copy_verified_oracle(root / "hemlock-agent")
            # Both runtimes detect the node with `hostname` from PATH.
            script = root / "bin/hostname"
            script.write_text(f"#!/bin/sh\necho {FAKE_HOSTNAME}\n")
            script.chmod(0o700)
            for name in ("id", "stat", "ps"):
                if (Path("/usr/bin") / name).is_file():
                    (root / "bin" / name).symlink_to(Path("/usr/bin") / name)
            yield root

    def binary(self, root, engine):
        return str(root / "hemlock-agent") if engine == "hemlock" else str(RUST)

    def run_failure(self, engine, env, *, expect_exit=True):
        with self.lab() as root:
            port = available_port()
            base = {"HOME": str(root / "home"), "PATH": str(root / "bin"), "LANG": "C",
                    "WITCHGRID_CP_URL": "http://127.0.0.1:9",
                    "WITCHGRID_AGENT_URL": f"http://127.0.0.1:{port}",
                    "WITCHGRID_AGENT_HOST": "127.0.0.1", "WITCHGRID_AGENT_PORT": str(port)}
            for key, value in env.items():
                if value is None:
                    base.pop(key, None)
                else:
                    base[key] = value
            log = root / "log"
            with log.open("wb") as out:
                proc = subprocess.Popen([self.binary(root, engine)], cwd=root / "cwd", env=base,
                                        stdin=subprocess.DEVNULL, stdout=out, stderr=out)
            code = wait_exit(proc)
            if code is None:
                proc.kill()
                proc.wait()
            return {"exit": code, "log": log.read_text(errors="replace"),
                    "files": tree_files(root / "home") + tree_files(root / "cwd")}

    def test_missing_required_urls_exit_1_before_side_effects(self):
        for key in ("WITCHGRID_CP_URL", "WITCHGRID_AGENT_URL"):
            for value in (None, ""):
                results = {}
                for engine in ("hemlock", "rust"):
                    with self.subTest(key=key, unset=value is None, engine=engine):
                        results[engine] = result = self.run_failure(engine, {key: value})
                        self.assertIn(f"[agent] missing required env var: {key}", result["log"])
                self.assertEqual(results["hemlock"]["exit"], 1)
                self.assertEqual(results["rust"]["exit"], 1)
                self.assertEqual(results["hemlock"]["files"], [])
                self.assertEqual(results["rust"]["files"], [])

    def test_unparseable_port_and_heartbeat_exit_1(self):
        for key, value in (("WITCHGRID_AGENT_PORT", "abc"), ("WITCHGRID_HEARTBEAT_SECONDS", "abc")):
            with self.subTest(key=key):
                hemlock = self.run_failure("hemlock", {key: value})
                rust = self.run_failure("rust", {key: value})
                self.assertEqual((hemlock["exit"], rust["exit"]), (1, 1))
                self.assertIn("Cannot parse 'abc' as integer", hemlock["log"])
                self.assertEqual((hemlock["files"], rust["files"]), ([], []))

    def test_values_the_release_mishandles_fail_clearly_in_rust(self):
        # Decided difference: v0.9.7 throws on a non-IP host only after it
        # created the DB and registered; Rust exits 1 before any side effect.
        hemlock = self.run_failure("hemlock", {"WITCHGRID_AGENT_HOST": "localhost"})
        self.assertEqual(hemlock["exit"], 1)
        self.assertIn("Invalid IP address: localhost", hemlock["log"])
        self.assertIn("witchgrid-agent.db", hemlock["files"])
        rust = self.run_failure("rust", {"WITCHGRID_AGENT_HOST": "localhost"})
        self.assertEqual((rust["exit"], rust["files"]), (1, []))
        self.assertIn("Invalid IP address: localhost", rust["log"])
        # Decided difference: v0.9.7 binds an out-of-range port truncated to
        # 16 bits (65536 + P listens on P); Rust refuses it.
        with fixture() as lab:
            port = available_port()
            lab.agent_port = port
            env = lab.env() | {"WITCHGRID_CP_URL": f"http://127.0.0.1:{lab.cp_port}",
                               "WITCHGRID_AGENT_URL": f"http://127.0.0.1:{port}",
                               "WITCHGRID_AGENT_HOST": "127.0.0.1",
                               "WITCHGRID_AGENT_PORT": str(65536 + port),
                               "WITCHGRID_DATA_DIR": str(lab.root / "state"),
                               "WITCHGRID_LOCAL_SERVICES": str(lab.root / "declarations"),
                               "WITCHGRID_MODEL_DIR": str(lab.root / "models"),
                               "WITCHGRID_HEARTBEAT_SECONDS": "120"}
            with (lab.root / "truncated.log").open("wb") as log:
                lab.owner = subprocess.Popen([lab.oracle], env=env, cwd=lab.root,
                                             stdin=subprocess.DEVNULL, stdout=log, stderr=log)
            deadline(lambda: lab.call("GET", "/healthz")[0] == 200)
            lab.handoff()
        rust = self.run_failure("rust", {"WITCHGRID_AGENT_PORT": "70000"})
        self.assertEqual((rust["exit"], rust["files"]), (1, []))
        self.assertIn("WITCHGRID_AGENT_PORT 70000 is not 0-65535", rust["log"])
        # Decided difference: a zero heartbeat makes v0.9.7 POST /register in
        # a busy loop; Rust refuses it at startup.
        with fixture() as lab:
            lab.agent("hemlock", heartbeat_seconds=0)
            time.sleep(1.5)
            # One boot POST plus back-to-back heartbeats (30 s apart by default).
            self.assertGreater(len(lab.server.registrations), 5)
        rust = self.run_failure("rust", {"WITCHGRID_HEARTBEAT_SECONDS": "0"})
        self.assertEqual((rust["exit"], rust["files"]), (1, []))

    def run_leaderless(self, lab, engine):
        """Start `engine` as `setsid sh -c '"$BIN" >log 2>&1 & exit 0'` does
        (`nohup agent &` over ssh, cron/@reboot): the agent runs in a group
        whose leader, the shell, has exited. The background subshell execs
        the agent only once that shell is reaped, so the leader is gone for
        the whole startup instead of racing it. Returns (pid, pgid, log)."""
        lab.agent_port = available_port()
        env = lab.env() | {
            "WITCHGRID_CP_URL": f"http://127.0.0.1:{lab.cp_port}",
            "WITCHGRID_AGENT_URL": f"http://127.0.0.1:{lab.agent_port}",
            "WITCHGRID_AGENT_HOST": "127.0.0.1", "WITCHGRID_AGENT_PORT": str(lab.agent_port),
            "WITCHGRID_NODE_ID": NODE, "WITCHGRID_HEARTBEAT_SECONDS": "1",
            "WITCHGRID_DATA_DIR": str(lab.root / "state"),
            "WITCHGRID_LOCAL_SERVICES": str(lab.root / "declarations"),
            "WITCHGRID_MODEL_DIR": str(lab.root / "models"),
        }
        log = lab.root / f"leaderless-{engine}.log"
        pidfile = lab.root / f"leaderless-{engine}.pid"
        lab.logs.append(log)
        # Builtins only: the fixture PATH has no sleep. The wait is a few ms.
        script = ('leader=$$; (while kill -0 "$leader" 2>/dev/null; do :; done; '
                  'exec "$0" >"$1" 2>&1) </dev/null >/dev/null 2>&1 & echo $! >"$2"; exit 0')
        binary = lab.oracle if engine == "hemlock" else RUST
        shell = subprocess.Popen(["/usr/bin/setsid", "/bin/sh", "-c", script, binary, log, pidfile],
                                 env=env, cwd=lab.root, stdin=subprocess.DEVNULL,
                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.assertEqual(shell.wait(timeout=10), 0)
        pid = int(pidfile.read_text())
        return pid, shell.pid, log

    def test_agent_starts_after_its_group_leader_exits(self):
        # Decided parity (found 2026-12-21): the Rust preflight used to refuse
        # to start without a live leader of its own process group; v0.9.7
        # starts. Both must answer /healthz identically and register.
        results = {}
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                pid, leader, log = self.run_leaderless(lab, engine)
                pidfd = os.pidfd_open(pid)
                try:
                    # Pin the agent: it must be the exec'd binary in the
                    # shell's (now leaderless) group, not a recycled PID.
                    with open(f"/proc/{pid}/stat", "rb") as raw:
                        fields = raw.read().rsplit(b")", 1)[1].split()
                    self.assertEqual(int(fields[2]), leader)
                    self.assertFalse(Path(f"/proc/{leader}").exists())

                    def health():
                        if select.select([pidfd], [], [], 0)[0]:
                            raise AssertionError(f"{engine} exited early: {log.read_text(errors='replace')}")
                        return request(lab.agent_port, "GET", "/healthz", timeout=1)[0] == 200

                    deadline(health)
                    url = f"http://127.0.0.1:{lab.agent_port}"
                    deadline(lambda: any(r.get("agent_url") == url for r in lab.server.registrations))
                    results[engine] = request(lab.agent_port, "GET", "/healthz", raw_response=True)
                    self.assertNotIn("runtime process capability preflight", log.read_text(errors="replace"))
                finally:
                    with contextlib.suppress(ProcessLookupError):
                        signal.pidfd_send_signal(pidfd, signal.SIGTERM)
                    if not select.select([pidfd], [], [], 8)[0]:
                        signal.pidfd_send_signal(pidfd, signal.SIGKILL)
                        select.select([pidfd], [], [], 8)
                    os.close(pidfd)
        self.assertEqual(results["rust"], results["hemlock"])
        self.assertEqual(results["rust"], (200, b'{"status":"ok"}'))

    def run_netns(self, root, engine, env, *, cwd="cwd"):
        spec = {"binary": self.binary(root, engine), "cwd": str(root / cwd),
                "var_lib": str(root / "var-lib"), "path": str(root / "bin"),
                "log": str(root / f"{engine}.log"), "env": env}
        result = subprocess.run(
            ["/usr/bin/unshare", "--user", "--map-root-user", "--net", "--mount",
             sys.executable, "-I", str(Path(__file__).resolve()), NETNS_CHILD],
            input=json.dumps(spec), capture_output=True, text=True, timeout=60)
        if result.returncode != 0:
            raise AssertionError(f"netns child failed: {result.stderr[-3000:]}\n"
                                 f"{Path(spec['log']).read_text(errors='replace')[-3000:]}")
        return json.loads(result.stdout.splitlines()[-1])

    def compare_netns(self, env_for, check):
        """Run each runtime in its own private netns on fresh dirs; return
        results with the temp root replaced by <root> (it differs per run)."""
        results = {}
        for engine in ("hemlock", "rust"):
            with self.lab() as root:
                env = env_for(root)
                extra_setup = env.pop("__setup__", None)
                if extra_setup:
                    extra_setup(root)
                result = self.run_netns(root, engine, env)
                files = {name: tree_files(root / name) for name in ("home", "cwd", "var-lib")}
                text = json.dumps({"result": result, "files": files}).replace(str(root), "<root>")
                results[engine] = json.loads(text)
        check(results)
        return results

    def assert_rust_extra_files(self, results):
        # Rust's single-writer lock file sits next to the DB; it is the only
        # file Rust adds (the release has no lock).
        for name in ("home", "cwd", "var-lib"):
            rust = [f for f in results["rust"]["files"][name] if not f.endswith("rust-agent.lock")]
            self.assertEqual(rust, results["hemlock"]["files"][name], name)

    def test_defaults_in_a_private_netns(self):
        def env_for(root):
            return {"HOME": str(root / "home")}

        def check(results):
            for engine in ("hemlock", "rust"):
                result = results[engine]["result"]
                self.assertEqual(result["healthz"], [200, {"status": "ok"}])
                self.assertEqual(result["registration"],
                                 {"node_id": FAKE_HOSTNAME, "hostname": FAKE_HOSTNAME,
                                  "agent_url": "http://127.0.0.1:8766"})
                self.assertEqual(result["scan_dirs"]["canonical"], "<root>/home/.witchgrid/models")
                self.assertEqual(result["scan_dirs"]["extra"], [])
                files = results[engine]["files"]
                self.assertIn("witchgrid-agent.db", files["cwd"])
                self.assertIn(".witchgrid/models", files["home"])
            self.assertEqual(results["hemlock"]["result"]["scan_dirs"], results["rust"]["result"]["scan_dirs"])
            self.assertIn("rust-agent.lock", results["rust"]["files"]["cwd"])
            self.assert_rust_extra_files(results)

        self.compare_netns(env_for, check)

    def test_empty_home_falls_back_to_var_lib(self):
        def env_for(root):
            decl = root / "var-lib/witchgrid/local-services"
            def setup(root):
                decl.mkdir(parents=True)
                write_declaration(decl, root / "cwd")
            return {"HOME": "", "__setup__": setup}

        def check(results):
            for engine in ("hemlock", "rust"):
                result = results[engine]["result"]
                self.assertEqual(result["scan_dirs"]["canonical"], "/var/lib/witchgrid/models", engine)
                self.assertEqual(result["local"], ["fake"])
                self.assertEqual(result["local_registered"], ["fake"])
                self.assertIn("witchgrid/models", results[engine]["files"]["var-lib"])
                self.assertEqual(results[engine]["files"]["home"], [])
            self.assert_rust_extra_files(results)

        self.compare_netns(env_for, check)

    def test_relative_paths_and_extra_dirs(self):
        def env_for(root):
            def setup(root):
                (root / "cwd/rel/ls").mkdir(parents=True)
                write_declaration(root / "cwd/rel/ls", root / "cwd")
            return {"HOME": str(root / "home"), "WITCHGRID_DATA_DIR": "rel/data//",
                    "WITCHGRID_MODEL_DIR": "rel/models", "WITCHGRID_LOCAL_SERVICES": "rel/ls",
                    "WITCHGRID_MODEL_DIRS_EXTRA": " x : :/abs/extra:", "WITCHGRID_NODE_ID": "explicit-node",
                    "__setup__": setup}

        def check(results):
            hemlock, rust = results["hemlock"]["result"], results["rust"]["result"]
            for result in (hemlock, rust):
                self.assertEqual(result["registration"]["node_id"], "explicit-node")
                self.assertEqual(result["registration"]["hostname"], FAKE_HOSTNAME)
                self.assertEqual(result["local"], ["fake"])
            # Same directories: the DB lands in CWD/rel/data, the canonical dir
            # is created under CWD in both runtimes.
            for engine in ("hemlock", "rust"):
                files = results[engine]["files"]["cwd"]
                self.assertIn("rel/data/witchgrid-agent.db", files)
                self.assertIn("rel/models", files)
            self.assert_rust_extra_files(results)
            # Decided difference: v0.9.7 keeps the relative spelling; Rust
            # resolved it once against the startup CWD.
            self.assertEqual(hemlock["scan_dirs"], {"canonical": "rel/models", "extra": ["x", "/abs/extra"]})
            self.assertEqual(rust["scan_dirs"], {"canonical": "<root>/cwd/rel/models",
                                                 "extra": ["<root>/cwd/x", "/abs/extra"]})

        self.compare_netns(env_for, check)


def write_declaration(directory, cwd):
    path = directory / "fake.json"
    path.write_text(json.dumps({
        "name": "fake", "argv": [str(CRATE / "tests/fake_service.py"), "port={port}"],
        "cwd": str(cwd), "port": 40999, "health_path": "/ready-test"}))  # declared, never spawned
    path.chmod(0o600)
    directory.chmod(0o700)


def sqlite_dump(path):
    """sqlite_master (with root pages) and every row of every table."""
    with contextlib.closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=2)) as db:
        master = db.execute("select type, name, tbl_name, rootpage, sql from sqlite_master order by rowid").fetchall()
        rows = {}
        for (name,) in db.execute("select name from sqlite_master where type = 'table' order by name"):
            rows[name] = db.execute(f'select * from "{name}" order by rowid').fetchall()
        columns = {name: [c[1] for c in db.execute(f"pragma table_info('{name}')")] for name in rows}
        return {"master": master, "rows": rows, "columns": columns}


def schema_history():
    return {r["release"]: [s["sql"] for s in r["statements"]]
            for r in json.loads(SCHEMA_HISTORY.read_text())["releases"]}


# Unrelated state on every fixture DB: nothing either runtime manages or
# prunes (terminal rows on unused ports 1 and 2, inside the history window).
# Schemas before v0.7.0 have no `state` column: a row there migrates to
# 'running', i.e. a desired service, not unrelated state, so those fixtures
# carry only the unknown column and the other tables' rows.
UNKNOWN_COLUMN = "alter table services add column operator_note text"
UNRELATED_SERVICES = [
    """insert into services (id, profile, model_path, pid, port, log_path, args_json, started_at,
       state, operator_note) values ('whisper-history', 'audio', '/fixture/whisper.bin', 2147483000, 1,
       '/fixture/w.log', '["whisper-server"]', '{hour_ago}', 'dead', 'operator kept this')""",
    """insert into services (id, profile, model_path, pid, port, log_path, args_json, started_at,
       state, profile_json) values ('piper-history', 'tts', '/fixture/voice.onnx', 2147483001, 2,
       '/fixture/p.log', '["piper"]', '{two_hours_ago}', 'stopped', '{{"binary":"piper"}}')""",
]
UNRELATED_SETTINGS = [
    "insert or replace into agent_settings (key, value) values ('operator:note', 'keep')",
    "insert or replace into agent_settings (key, value) values ('auto_restart', 'false')",
]
UNRELATED_TRANSFERS = [
    """insert into model_transfers (id, alias, source_kind, target_path, status, bytes_downloaded,
       bytes_total, started_at, completed_at) values ('transfer-done', 'm', 'peer', '/fixture/m.gguf',
       'complete', 7, 7, '2026-01-01 00:00:00', '2026-01-01 00:00:01')""",
]
UNRELATED_INSTALL = """insert into {table} (id, tag, flavor, source_url, target_dir, status, started_at,
    completed_at) values ('install-done', 'b1', 'cpu', 'https://fixture.invalid/b1.zip', '/fixture/{table}',
    'complete', '2026-01-01 00:00:00', '2026-01-01 00:00:09')"""


class AgentDatabaseRelease(unittest.TestCase):
    """Both runtimes on identical DBs: empty, release-created (v0.9.7 and the
    earlier release ALTER chain), Rust-touched; plus a sequential handoff."""

    def setUp(self):
        # One recent time per test, inside the 7-day history window, so both
        # runtimes see byte-identical fixture rows.
        now = time.time()
        self.times = {key: time.strftime("%Y-%m-%d %H:%M:%S", time.gmtime(now - hours * 3600))
                      for key, hours in (("hour_ago", 1), ("two_hours_ago", 2))}

    def stage(self, lab, statements):
        path = lab.root / "state/witchgrid-agent.db"
        with contextlib.closing(sqlite3.connect(path)) as db:
            for sql in statements:
                if sql.startswith("PRAGMA"):
                    db.execute(sql).fetchall()
                else:
                    db.execute(sql)
            db.commit()
            tables = {name for (name,) in db.execute("select name from sqlite_master where type='table'")}
            columns = {c[1] for c in db.execute("pragma table_info('services')")}
            extra = [UNKNOWN_COLUMN]
            if "profile_json" in columns:
                extra += [sql.format(**self.times) for sql in UNRELATED_SERVICES]
            if "agent_settings" in tables:
                extra += UNRELATED_SETTINGS
            if "model_transfers" in tables:
                extra += UNRELATED_TRANSFERS
            extra += [UNRELATED_INSTALL.format(table=t) for t in sorted(tables) if t.endswith("_installs")]
            for sql in extra:
                db.execute(sql)
            db.commit()

    def boot_once(self, lab, engine):
        lab.agent(engine, heartbeat_seconds=1)
        before = len(lab.server.registrations)
        deadline(lambda: len(lab.server.registrations) >= before + 1)  # one heartbeat
        lab.handoff()
        return sqlite_dump(lab.root / "state/witchgrid-agent.db")

    def normalize(self, dump, lab):
        # live:* hold this boot's catalog/scan snapshot (temp paths and, for
        # caps, each runtime's JSON spelling of the same empty probes); the
        # values are compared by the catalog classes. Here: present or not.
        text = json.dumps(dump["rows"]).replace(str(lab.root), "<root>")
        rows = json.loads(text)
        rows["agent_settings"] = [[k, "<live>" if k.startswith("live:") else v]
                                  for k, v in rows.get("agent_settings", [])]
        return {"master": [list(m) for m in dump["master"]], "rows": rows, "columns": dump["columns"]}

    def run_case(self, statements):
        out = {}
        for engine in ("hemlock", "rust"):
            with fixture() as lab:
                if statements is not None:
                    self.stage(lab, statements)
                before = sqlite_dump(lab.root / "state/witchgrid-agent.db") if statements is not None else None
                out[engine] = (before, self.normalize(self.boot_once(lab, engine), lab))
        return out

    def assert_equal_except_identity(self, results, label):
        hemlock, rust = results["hemlock"][1], results["rust"][1]
        identity = [m for m in rust["master"] if "rust_local_identity" in m[2]]
        # The additive Rust table (and its primary-key index) is the only
        # schema difference, and it is created after every release table.
        self.assertEqual([m[1] for m in identity], ["rust_local_identity", "sqlite_autoindex_rust_local_identity_1"])
        self.assertEqual(rust["master"][:len(hemlock["master"])], hemlock["master"], label)
        self.assertEqual(len(rust["master"]), len(hemlock["master"]) + 2, label)
        self.assertEqual(rust["rows"].pop("rust_local_identity"), [])
        rust["columns"].pop("rust_local_identity")
        self.assertEqual(rust["rows"], hemlock["rows"], label)
        self.assertEqual(rust["columns"], hemlock["columns"], label)

    def assert_retained(self, results, label):
        # Every pre-existing row keeps its values in its original columns.
        for engine in ("hemlock", "rust"):
            before, (after) = results[engine][0], results[engine][1]
            for table, rows in before["rows"].items():
                now = after["rows"][table]
                for old in rows:
                    old = json.loads(json.dumps(old))
                    matching = [row for row in now if row[:len(old)] == old]
                    self.assertTrue(matching, f"{label} {engine}: {table} lost {old}")

    def test_empty_and_release_created_databases(self):
        history = schema_history()
        with self.subTest(db="empty"):
            results = self.run_case(None)
            self.assert_equal_except_identity(results, "empty")
            self.assertEqual(results["rust"][1]["rows"]["agent_settings"][:2],
                             [["auto_restart", "true"], ["node_id", NODE]])
        for release in ("v0.1.0", "v0.5.0", "v0.7.0", "v0.8.0", "v0.9.4", "v0.9.7", "rust-prototype-2dcb162"):
            with self.subTest(db=release):
                results = self.run_case(history[release])
                if release == "rust-prototype-2dcb162":
                    # Its services/agent_settings/identity SQL text is the old
                    # prototype's; both runtimes keep it (CREATE IF NOT EXISTS).
                    hemlock, rust = results["hemlock"][1], results["rust"][1]
                    self.assertEqual(rust["master"], hemlock["master"])
                    self.assertEqual(rust["rows"], hemlock["rows"])
                else:
                    self.assert_equal_except_identity(results, release)
                self.assert_retained(results, release)
                columns = results["rust"][1]["columns"]["services"]
                self.assertIn("operator_note", columns)
                if release not in ("v0.1.0", "v0.5.0"):
                    rows = results["rust"][1]["rows"]
                    note = [r for r in rows["services"] if r[0] == "whisper-history"][0]
                    self.assertIn("operator kept this", note)

    def test_rust_touched_database_and_sequential_handoff(self):
        history = schema_history()
        with fixture() as lab:
            self.stage(lab, history["v0.8.0"])
            dumps = []
            for engine in ("hemlock", "rust", "hemlock", "rust"):
                lab.agent(engine, heartbeat_seconds=1)
                self.assertEqual(lab.call("GET", "/healthz"), (200, {"status": "ok"}))
                # Unrelated rows are listed by neither and survive each owner.
                self.assertEqual(lab.call("GET", "/services"), (200, []))
                self.assertEqual(lab.call("GET", "/settings"), (200, {"auto_restart": False}))
                lab.handoff()
                dumps.append(self.normalize(sqlite_dump(lab.root / "state/witchgrid-agent.db"), lab))
            for dump in dumps:
                services = {r[0]: r for r in dump["rows"]["services"]}
                self.assertEqual(sorted(services), ["piper-history", "whisper-history"])
                self.assertIn("operator kept this", services["whisper-history"])
                self.assertIn(["operator:note", "keep"], dump["rows"]["agent_settings"])
                self.assertEqual(len(dump["rows"]["model_transfers"]), 1)
            # Rust adds only its identity table; v0.9.7 then boots on the DB
            # Rust touched and leaves it exactly as Rust left it, and back.
            rust_only = [m for m in dumps[1]["master"] if m not in dumps[0]["master"]]
            self.assertEqual([m[1] for m in rust_only],
                             ["rust_local_identity", "sqlite_autoindex_rust_local_identity_1"])
            self.assertEqual(dumps[1]["rows"] | {"rust_local_identity": []}, dumps[1]["rows"])
            self.assertEqual({k: v for k, v in dumps[1]["rows"].items() if k != "rust_local_identity"},
                             dumps[0]["rows"])
            self.assertEqual(dumps[2], dumps[1])
            self.assertEqual(dumps[3], dumps[1])
        # A DB the Rust agent created, booted by each runtime.
        out = {}
        for engine in ("hemlock", "rust"):
            with fixture() as lab:
                self.boot_once(lab, "rust")
                before = sqlite_dump(lab.root / "state/witchgrid-agent.db")
                out[engine] = (before, self.normalize(self.boot_once(lab, engine), lab))
        self.assertEqual(out["hemlock"][1]["master"], out["rust"][1]["master"])
        self.assertEqual(out["hemlock"][1]["rows"], out["rust"][1]["rows"])


    # ── backup/restore drill (operator procedure, docs/operations.md) ──
    #
    # docs/operations.md documents restore for the CP only: stop it, copy the
    # backup over the DB after removing stale -wal/-shm sidecars, start it.
    # The agent has no backup loop, so the drill is the same cold procedure:
    # stop the agent, copy witchgrid-agent.db (+ -wal when present), and on
    # restore stop the agent, delete db/-wal/-shm, copy the backup back.

    DRILL = ("local", "kept", "stopped", "replaced", "later")
    DB_FILES = ("witchgrid-agent.db", "witchgrid-agent.db-wal", "witchgrid-agent.db-shm")

    def cold_backup(self, lab, target):
        target.mkdir(mode=0o700)
        state = lab.root / "state"
        for name in self.DB_FILES[:2]:
            if (state / name).exists():
                shutil.copyfile(state / name, target / name)
        return sorted(p.name for p in target.iterdir())

    def cold_restore(self, lab, source):
        state = lab.root / "state"
        for name in self.DB_FILES:
            (state / name).unlink(missing_ok=True)
        for path in source.iterdir():
            shutil.copyfile(path, state / path.name)

    def backup_drill(self, maker, restorer):
        """Services + a setting under `maker`, cold backup, mutate (stop one,
        replace one on its port, start one more, flip the setting), stop,
        restore, start `restorer`. Returns the normalized outcome."""
        with fixture() as lab:
            stage_engines(lab, sd=False)
            models = lab.root / "models"
            norm = Normalizer(lab)
            ports = {label: norm.port(available_port(), label) for label in self.DRILL}
            lab.declare(ports["local"], "drill")
            lab.agent(maker, heartbeat_seconds=1)

            def start(label):
                if label == "local":
                    status, body = lab.call("POST", "/services", placement(ports["local"], []))
                else:
                    status, body = lab.call("POST", "/services", {
                        "profile_name": label, "port": ports[label], "model": str(models / "plain.gguf"),
                        "profile": {"binary": "llama-server", "intent": {"context": 4096}}})
                    wait_launch(lab, body["pid"])
                self.assertEqual(status, 201, (label, body))
                norm.ids.setdefault(body["id"], f"<id:{label}>")
                norm.pids.setdefault(body["pid"], f"<pid:{label}>")
                return body

            def stop(body):
                status, report = lab.call("POST", "/services/stop", {"id": body["id"], "grace_s": 2, "report": True})
                self.assertEqual((status, report["gone"]), (200, True), report)

            created = {label: start(label) for label in ("local", "kept", "stopped", "replaced")}
            self.assertEqual(lab.call("PUT", "/settings", {"auto_restart": True})[0], 200)
            lab.handoff()
            files = self.cold_backup(lab, lab.root / "backup")
            lab.agent(maker, heartbeat_seconds=1)
            stop(created["stopped"])
            stop(created["replaced"])
            norm.ids.pop(created["replaced"]["id"])
            replacement = start("replaced")
            norm.ids[created["replaced"]["id"]] = "<id:replaced>"
            norm.ids[replacement["id"]] = "<id:replacement>"
            norm.pids[replacement["pid"]] = "<pid:replacement>"
            later = start("later")
            self.assertEqual(lab.call("PUT", "/settings", {"auto_restart": False})[0], 200)
            mutated = sorted(norm([listing_view(e) for e in lab.call("GET", "/services")[1]]), key=lambda e: e["id"])
            lab.handoff()
            launches = len(launch_records(lab))
            self.cold_restore(lab, lab.root / "backup")
            lab.agent(restorer, heartbeat_seconds=1)
            time.sleep(3)  # watchdog ticks over the restored rows
            status, listing = lab.call("GET", "/services")
            self.assertEqual(status, 200)
            new = [r for pid, r in launch_records(lab).items()
                   if pid not in {b["pid"] for b in (*created.values(), replacement, later)}]
            respawns = {}
            for rec in new:
                port = int(rec["argv"][rec["argv"].index("--port") + 1])
                label = norm.ports[port].removeprefix("<port:").removesuffix(">")
                respawns[label] = respawns.get(label, 0) + 1
            alive = {}
            for label, body in (*created.items(), ("replacement", replacement), ("later", later)):
                try:
                    alive[label] = stat(body["pid"])[0] not in ("Z", "X")
                except (FileNotFoundError, ProcessLookupError):
                    alive[label] = False
            health = {label: request(ports[label], "GET", "/health")[0] if label != "local"
                      else request(ports[label], "GET", "/inspect")[0] for label in self.DRILL}
            outcome = {
                "backup_files": files, "mutated": mutated,
                "settings": lab.call("GET", "/settings"),
                "listing": sorted(norm([listing_view(e) for e in listing]), key=lambda e: e["id"]),
                "rows": sorted(norm(all_rows(lab)), key=lambda r: r["id"]),
                "respawns": respawns, "alive": alive, "health": health,
                "launches_before_restore": launches,
            }
            kill_marked_fakes(lab)
            return outcome

    @staticmethod
    def drill_comparable(outcome):
        """Everything except the restored row whose port a live replacement
        holds (the RA:50 decided difference, asserted on its own)."""
        out = json.loads(json.dumps(outcome))
        out["respawns"].pop("replaced", None)
        for key in ("listing", "rows"):
            for entry in out[key]:
                if entry["id"] == "<id:replaced>":
                    entry.pop("restart_count", None)
        return out

    def assert_replaced_row(self, restorer, outcome):
        row = next(r for r in outcome["rows"] if r["id"] == "<id:replaced>")
        listed = next(e for e in outcome["listing"] if e["id"] == "<id:replaced>")
        # Both list the stale row as running/not alive; the replacement keeps
        # the port and is never signalled.
        self.assertEqual((listed["state"], listed["alive"], row["state"]), ("running", False, "running"))
        self.assertTrue(outcome["alive"]["replacement"])
        self.assertEqual(outcome["health"]["replaced"], 200)
        if restorer == "hemlock":
            # v0.9.7 respawns the stale row onto the occupied port; each
            # attempt dies on the bound port and counts a restart.
            self.assertGreaterEqual(outcome["respawns"].get("replaced", 0), 1)
            self.assertEqual(row["restart_count"], outcome["respawns"]["replaced"])
        else:
            # Decided (RA:50): Rust launches nothing over a live listener; its
            # refused recovery attempts still count restarts.
            self.assertNotIn("replaced", outcome["respawns"])
            self.assertGreaterEqual(row["restart_count"], 1)

    def test_backup_restore_drill_same_and_cross_engine(self):
        """Cold backup and restore of the agent DB, made and restored by each
        runtime (v0.9.7/v0.9.7, Rust/Rust, v0.9.7/Rust, Rust/v0.9.7). The
        restored agent lists and runs exactly what the backup recorded:
        untouched services adopted with the same PID, the service stopped
        after the backup respawned once on its free port, services started
        after the backup left running but unlisted, the backup's setting."""
        base = self.backup_drill("hemlock", "hemlock")
        self.assertEqual(base["backup_files"], ["witchgrid-agent.db", "witchgrid-agent.db-wal"])
        self.assertEqual(base["settings"], (200, {"auto_restart": True}))
        self.assertEqual(base["alive"], {"local": True, "kept": True, "stopped": False, "replaced": False,
                                         "replacement": True, "later": True})
        self.assertEqual(set(base["health"].values()), {200})
        self.assertEqual(base["respawns"].get("stopped"), 1)
        listed = {e["profile"]: (e["id"], e["pid"], e["state"], e["alive"]) for e in base["listing"]}
        self.assertEqual(sorted(listed), ["fixture-pinned", "kept", "replaced", "stopped"])
        self.assertEqual(listed["fixture-pinned"], ("<id:local>", "<pid:local>", "running", True))
        self.assertEqual(listed["kept"], ("<id:kept>", "<pid:kept>", "running", True))
        # The respawn is a new row and process on the stopped service's port.
        self.assertNotEqual(listed["stopped"][:2], ("<id:stopped>", "<pid:stopped>"))
        self.assertEqual(listed["stopped"][2:], ("running", True))
        self.assertEqual([r["id"] for r in base["rows"]], [e["id"] for e in base["listing"]])
        self.assert_replaced_row("hemlock", base)
        expected = self.drill_comparable(base)
        for maker, restorer in (("rust", "rust"), ("hemlock", "rust"), ("rust", "hemlock")):
            with self.subTest(maker=maker, restorer=restorer):
                outcome = self.backup_drill(maker, restorer)
                self.assertEqual(self.drill_comparable(outcome), expected)
                self.assert_replaced_row(restorer, outcome)


class AgentDatabaseRobustnessRelease(unittest.TestCase):
    """A pre-existing DB file that is garbage, zero-length, valid but missing
    `services`, or half-migrated, and a WAL left by kill -9: exit status,
    startup, resulting schema and rows for both runtimes."""

    maxDiff = None
    DB = "state/witchgrid-agent.db"

    def boot(self, lab, engine):
        path = lab.root / self.DB
        before = hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else None
        out = {}
        try:
            lab.agent(engine, heartbeat_seconds=120)
            out["started"] = True
            out["services"] = lab.call("GET", "/services")
            lab.handoff()
        except AssertionError:
            out["started"] = False
            out["exit"] = lab.owner.wait(timeout=4)
            lab.owner = None
        out["file_unchanged"] = hashlib.sha256(path.read_bytes()).hexdigest() == before
        try:
            dump = sqlite_dump(path)
        except sqlite3.DatabaseError as exc:
            out["dump"] = f"unreadable: {exc}"
        else:
            dump.pop("columns")
            rows = json.loads(json.dumps(dump["rows"]).replace(str(lab.root), "<root>"))
            rows["agent_settings"] = [[k, "<live>" if k.startswith("live:") else v]
                                      for k, v in rows.get("agent_settings", [])]
            rows.pop("rust_local_identity", None)
            out["dump"] = {"master": [list(m) for m in dump["master"]
                                      if "rust_local_identity" not in m[2]], "rows": rows}
        return out

    def run_case(self, prepare):
        out = {}
        for engine in ("hemlock", "rust"):
            with fixture() as lab:
                prepare(lab)
                out[engine] = self.boot(lab, engine)
        return out

    def write(self, data):
        return lambda lab: (lab.root / self.DB).write_bytes(data)

    def statements(self, sql):
        def prepare(lab):
            with contextlib.closing(sqlite3.connect(lab.root / self.DB)) as db:
                for statement in sql:
                    db.execute(statement).fetchall()
                db.commit()
        return prepare

    def test_garbage_and_zero_length_files(self):
        garbage = self.run_case(self.write(b"this is not an sqlite database\n" * 200))
        # Neither runtime serves on a file that is not a database, and
        # neither rewrites it.
        for engine in ("hemlock", "rust"):
            self.assertFalse(garbage[engine]["started"], engine)
            self.assertTrue(garbage[engine]["file_unchanged"], engine)
        self.assertEqual(garbage["hemlock"]["exit"], 1)
        self.assertEqual(garbage["hemlock"]["dump"], "unreadable: file is not a database")
        self.assertEqual(garbage["rust"], garbage["hemlock"])
        empty = self.run_case(self.write(b""))
        self.assertTrue(empty["hemlock"]["started"])
        self.assertEqual(empty["rust"], empty["hemlock"])

    def test_missing_services_table_and_interrupted_migration(self):
        v097 = schema_history()["v0.9.7"]
        create_services = next(i for i, sql in enumerate(v097) if sql.startswith("create table if not exists services"))
        without_services = [sql for i, sql in enumerate(v097)
                            if i != create_services and not sql.startswith("alter table services")]
        missing = self.run_case(self.statements(without_services))
        self.assertTrue(missing["hemlock"]["started"])
        self.assertEqual(missing["rust"], missing["hemlock"])
        # The services CREATE plus the first four of the eleven ALTERs, and no
        # later table: an upgrade that died part-way through the migration.
        half = v097[:create_services + 1 + 4]
        # One timestamp for both runs (inside the history window).
        hour_ago = time.strftime("%Y-%m-%d %H:%M:%S", time.gmtime(time.time() - 3600))
        interrupted = self.run_case(self.statements(half + [
            "insert into services (id, profile, model_path, pid, port, log_path, args_json, started_at, "
            "state) values ('half-history', 'audio', '/fixture/w.bin', 2147483000, 1, '/fixture/w.log', "
            f"'[\"whisper-server\"]', '{hour_ago}', 'dead')"]))
        self.assertTrue(interrupted["hemlock"]["started"])
        self.assertEqual(interrupted["rust"], interrupted["hemlock"])
        self.assertEqual([r[0] for r in interrupted["hemlock"]["dump"]["rows"]["services"]], ["half-history"])

    def test_wal_left_by_kill_9(self):
        out = {}
        for writer, reader in (("hemlock", "hemlock"), ("hemlock", "rust"), ("rust", "rust"), ("rust", "hemlock")):
            with fixture() as lab:
                lab.agent(writer, heartbeat_seconds=120)
                self.assertEqual(lab.call("PUT", "/settings", {"auto_restart": False})[0], 200)
                wal = lab.root / (self.DB + "-wal")
                self.assertGreater(wal.stat().st_size, 0)
                lab.owner.kill()
                lab.owner.wait(timeout=4)
                lab.owner = None
                self.assertGreater(wal.stat().st_size, 0)
                result = self.boot(lab, reader)
                result.pop("file_unchanged")
                out[(writer, reader)] = result
        for writer in ("hemlock", "rust"):
            with self.subTest(writer=writer):
                self.assertEqual(out[(writer, "rust")], out[(writer, "hemlock")])
                self.assertTrue(out[(writer, "rust")]["started"])
                settings = dict(out[(writer, "rust")]["dump"]["rows"]["agent_settings"])
                self.assertEqual(settings["auto_restart"], "false")


def raw_exchange(port, data, *, half_close=False, timeout=6, settle=0.0):
    """Send raw bytes and read to EOF. Returns (status line or a transport
    outcome, headers dict, body)."""
    with socket.create_connection(("127.0.0.1", port), timeout=timeout) as conn:
        try:
            conn.sendall(data)
        except (BrokenPipeError, ConnectionResetError):
            return "reset during send", {}, b""
        if settle:
            time.sleep(settle)
        if half_close:
            conn.shutdown(socket.SHUT_WR)
        out = b""
        try:
            while chunk := conn.recv(65536):
                out += chunk
        except ConnectionResetError:
            if not out:
                return "reset", {}, b""
        except socket.timeout:
            return "timeout", {}, out
    if not out:
        return "closed", {}, b""
    head, _, body = out.partition(b"\r\n\r\n")
    line, *fields = head.decode("latin-1").split("\r\n")
    headers = {}
    for field in fields:
        name, _, value = field.partition(":")
        headers[name.strip().lower()] = value.strip()
    return line, headers, body


def raw_request(method, target, headers=(), body=b""):
    lines = [f"{method} {target} HTTP/1.1", "Host: 127.0.0.1"]
    lines += [f"{k}: {v}" for k, v in headers]
    return ("\r\n".join(lines) + "\r\n\r\n").encode() + body


JSON_CT = ("Content-Type", "application/json")


class HttpEnvelopeRelease(unittest.TestCase):
    """401, error texts, limits, framing, disconnects and concurrency, on the
    wire against both runtimes."""

    def settings(self, lab, auth=None):
        response, body = exchange(lab.agent_port, "GET", "/settings", authorization=auth)
        return json.loads(body)["auto_restart"]

    def test_unauthorized_status_line_headers_and_body(self):
        secret = secrets.token_hex(24)
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture(secret=secret) as lab:
                lab.agent(engine, heartbeat_seconds=120)
                for method, target, body in (("GET", "/settings", b""), ("POST", "/services", b"{}"),
                                             ("GET", "/models/m/blob", b""), ("GET", "/models/transfers", b"")):
                    raw = raw_http(lab.agent_port, raw_request(
                        method, target, [JSON_CT, ("Content-Length", len(body))], body), timeout=6)
                    # Status code, Content-Type, the challenge and the exact
                    # body; not the reason phrase (the release's status_text
                    # falls back to "401 OK") or Connection.
                    assert_json_wire(self, engine, method, raw, 401, b'{"error":"unauthorized"}',
                                     what=f"{engine} {method} {target}")
                    if engine == "rust":
                        # Kept: RFC 9110 requires an origin server with a clock to send Date.
                        self.assertRegex(parse_response(raw).header("Date"),
                                         r"^[A-Z][a-z]{2}, \d\d [A-Z][a-z]{2} \d{4} ")

    def test_error_texts_and_uncaught_handler_errors(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine, heartbeat_seconds=120)
                self.assertEqual(lab.call("POST", "/services", {"profile": {}}),
                                 (400, {"error": "profile+model required (CP must inline profile object since v0.7)"}))
                self.assertEqual(lab.call("POST", "/services/stop", {"id": "no-such-service"}),
                                 (404, {"error": "not found"}))
                # An uncaught failure inside a handler: the services table is gone.
                with contextlib.closing(sqlite3.connect(lab.root / "state/witchgrid-agent.db", timeout=5)) as db:
                    db.execute("alter table services rename to services_moved")
                    db.commit()
                line, headers, body = raw_exchange(lab.agent_port, raw_request("GET", "/services"))
                self.assertEqual(line, "HTTP/1.1 500 Internal Server Error")
                self.assertEqual(body, b'{"error":"internal"}')
                self.assertEqual(headers["content-type"], "application/json")
                with contextlib.closing(sqlite3.connect(lab.root / "state/witchgrid-agent.db", timeout=5)) as db:
                    db.execute("alter table services_moved rename to services")
                    db.commit()
                lab.handoff()
                self.assertIn("[error] ", lab.logs[-1].read_text(errors="replace"))

    def test_header_limits(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine, heartbeat_seconds=120)
                ok = raw_exchange(lab.agent_port, raw_request("GET", "/healthz", [("X-Pad", "a" * 65536)]))
                self.assertEqual((ok[0], ok[2]), ("HTTP/1.1 200 OK", b'{"status":"ok"}'))
                big = raw_exchange(lab.agent_port, raw_request("GET", "/healthz", [("X-Pad", "a" * 1048576)]))
                many = raw_exchange(lab.agent_port, raw_request("GET", "/healthz",
                                                                [(f"X-{i}", "v") for i in range(200)]))
                if engine == "hemlock":
                    # Unbounded header reads: 1 MiB and 200 fields are accepted.
                    self.assertEqual(big[0], "HTTP/1.1 200 OK")
                    self.assertEqual(many[0], "HTTP/1.1 200 OK")
                else:
                    # Kept: Hyper bounds the header buffer and field count.
                    self.assertEqual(big[0], "HTTP/1.1 431 Request Header Fields Too Large")
                    self.assertEqual(many[0], "HTTP/1.1 431 Request Header Fields Too Large")

    def test_body_framing_and_limits(self):
        restart = b'{"auto_restart":false}'
        big = restart.ljust(3 * 1048576)
        cases = (
            ("bad", [("Content-Length", "abc")], restart),
            ("negative", [("Content-Length", "-5")], restart),
            ("missing", [], restart),
            ("duplicate", [("Content-Length", "22"), ("Content-Length", "23")], restart + b" "),
            ("chunked", [("Transfer-Encoding", "chunked")], b"16\r\n" + restart + b"\r\n0\r\n\r\n"),
            ("3MiB", [("Content-Length", str(len(big)))], big),
        )
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine, heartbeat_seconds=120)
                status, applied, bodies = {}, {}, {}
                for name, headers, body in cases:
                    self.assertEqual(lab.call("PUT", "/settings", {"auto_restart": True})[0], 200)
                    line, _, data = raw_exchange(lab.agent_port, raw_request("PUT", "/settings", [JSON_CT] + headers, body))
                    status[name], bodies[name] = line, data
                    applied[name] = not self.settings(lab)
                if engine == "hemlock":
                    # The release's parser: i32("abc") throws (connection closed
                    # without a response), a negative or missing length reads no
                    # body, the last duplicate length wins, chunked framing is
                    # ignored, and one short recv of the 3 MiB body yields the
                    # JSON object plus padding, which it then applies.
                    self.assertEqual(status["bad"], "reset")
                    self.assertEqual(status["negative"], "HTTP/1.1 400 Bad Request")
                    self.assertEqual(status["missing"], "HTTP/1.1 400 Bad Request")
                    self.assertEqual(status["duplicate"], "HTTP/1.1 200 OK")
                    self.assertEqual(status["chunked"], "HTTP/1.1 400 Bad Request")
                    self.assertEqual(bodies["chunked"], b'{"error":"bad json"}')
                    self.assertEqual(applied, {"bad": False, "negative": False, "missing": False,
                                               "duplicate": True, "chunked": False, "3MiB": True})
                else:
                    # Kept: Hyper rejects unparseable or conflicting framing
                    # before any handler, decodes chunked bodies, and the JSON
                    # extractor caps bodies at 2 MiB.
                    self.assertEqual(status["bad"], "HTTP/1.1 400 Bad Request")
                    self.assertEqual(status["negative"], "HTTP/1.1 400 Bad Request")
                    self.assertEqual(status["missing"], "HTTP/1.1 400 Bad Request")
                    self.assertEqual(status["duplicate"], "HTTP/1.1 400 Bad Request")
                    self.assertEqual(status["chunked"], "HTTP/1.1 200 OK")
                    self.assertEqual(applied, {"bad": False, "negative": False, "missing": False,
                                               "duplicate": False, "chunked": True, "3MiB": False})
                self.assertIn(status["3MiB"], ("reset", "reset during send", "closed",
                                               "HTTP/1.1 400 Bad Request", "HTTP/1.1 413 Payload Too Large"))

    def test_disconnect_mid_body_and_slow_clients(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                lab.agent(engine, heartbeat_seconds=120)
                lab.call("PUT", "/settings", {"auto_restart": False})
                # 21 of 100 announced bytes, then the client goes away.
                partial = raw_request("PUT", "/settings", [JSON_CT, ("Content-Length", "100")],
                                      b'{"auto_restart":true}')
                with socket.create_connection(("127.0.0.1", lab.agent_port), timeout=4) as conn:
                    conn.sendall(partial)
                time.sleep(0.5)
                # v0.9.7 applies the truncated prefix as the whole body; Rust
                # never runs the handler on an incomplete body (kept).
                self.assertEqual(self.settings(lab), engine == "hemlock")
                # A client stalled mid-headers and one stalled mid-body hold
                # their connections; others are served meanwhile, in both.
                stalled = [socket.create_connection(("127.0.0.1", lab.agent_port), timeout=4) for _ in range(2)]
                try:
                    stalled[0].sendall(b"GET /healthz HTTP/1.1\r\nHost")
                    stalled[1].sendall(raw_request("PUT", "/settings", [JSON_CT, ("Content-Length", "100")], b"{"))
                    started = time.monotonic()
                    self.assertEqual(lab.call("GET", "/healthz"), (200, {"status": "ok"}))
                    self.assertEqual(lab.call("GET", "/services"), (200, []))
                    self.assertLess(time.monotonic() - started, 2)
                    # Neither runtime times out a client stalled mid-headers.
                    stalled[0].settimeout(3)
                    with self.assertRaises(socket.timeout):
                        stalled[0].recv(1)
                    stalled[1].settimeout(3)
                    if engine == "hemlock":
                        # One short read: it never waits for the announced
                        # length and answers the 1-byte prefix at once.
                        self.assertTrue(stalled[1].recv(128).startswith(b"HTTP/1.1 400 Bad Request\r\n"))
                    else:
                        # Kept: Rust waits for the whole announced body.
                        with self.assertRaises(socket.timeout):
                            stalled[1].recv(1)
                finally:
                    for conn in stalled:
                        conn.close()

    def test_requests_served_while_a_handler_blocks(self):
        for engine in ("hemlock", "rust"):
            with self.subTest(engine=engine), fixture() as lab:
                port = available_port()
                lab.declare(port, "envelope", drain=3)
                lab.agent("rust", workload_ports=(port,))
                status, record = lab.call("POST", "/services", placement(port, []))
                self.assertEqual(status, 201, record)
                if engine == "hemlock":
                    lab.handoff()
                    lab.agent(engine, heartbeat_seconds=180, workload_ports=(port,))
                lab.inspect(port)
                outcome = {}

                def stop():
                    outcome["stop"] = request(lab.agent_port, "POST", "/services/stop",
                                              {"id": record["id"], "grace_s": 10, "report": True}, timeout=20)

                blocker = threading.Thread(target=stop)
                blocker.start()
                deadline(lambda: (lab.root / "work/draining").exists())
                started = time.monotonic()
                answers = [lab.call("GET", "/healthz"), lab.call("GET", "/settings")[0]]
                listing = lab.call("GET", "/services")
                elapsed = time.monotonic() - started
                self.assertTrue(blocker.is_alive(), "stop must still be draining")
                blocker.join(timeout=20)
                self.assertEqual(answers, [(200, {"status": "ok"}), 200])
                self.assertEqual(listing[0], 200)
                self.assertLess(elapsed, 1.5)
                self.assertEqual(outcome["stop"][0], 200)
                self.assertTrue(outcome["stop"][1]["gone"])


INSTALL_SCRIPT = CRATE / "scripts/install-agent.sh"
UPGRADE_RUST_ENV = "WITCHGRID_UPGRADE_RUST_AGENT"


def file_sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


class UpgradeRollbackRelease(unittest.TestCase):
    """Install/upgrade/rollback through scripts/install-agent.sh on a scratch
    PREFIX: v0.9.7 Hemlock -> Rust -> rollback to Hemlock, each followed by a
    KillMode=process style agent-only restart (SIGTERM to the agent PID only).
    The same workloads must be adopted with the same PIDs and rows, nothing
    may be respawned, and the installed bytes and backups must be exactly the
    expected binaries at each step. The Rust binary is target/debug unless
    WITCHGRID_UPGRADE_RUST_AGENT names another (e.g. the packaged release)."""

    PAYLOADS = TakeoverRelease.PAYLOADS  # llama-server, sd-server and local paths

    def setUp(self):
        override = os.environ.get(UPGRADE_RUST_ENV)
        self.rust = Path(override) if override else RUST
        if not self.rust.is_absolute() or not self.rust.is_file():
            self.fail(f"Rust agent under test not found: {self.rust}")

    def run_install(self, lab, *args, fault=None):
        env = {"HOME": str(lab.root / "home"), "PATH": "/usr/bin:/bin", "LANG": "C"}
        if fault:
            env["WITCHGRID_INSTALL_FAULT"] = fault
        return subprocess.run(["/bin/bash", str(INSTALL_SCRIPT), "--prefix", str(lab.root / "prefix"),
                               "--no-inspect", *map(str, args)], env=env, capture_output=True,
                              text=True, stdin=subprocess.DEVNULL, timeout=30)

    def install(self, lab, *args):
        result = self.run_install(lab, *args)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result

    @staticmethod
    def installed(lab):
        return lab.root / "prefix/bin/witchgrid-agent"

    def assert_files(self, lab, current, previous, backups):
        dest = self.installed(lab)
        self.assertEqual(file_sha256(dest), current)
        prev = dest.with_name("witchgrid-agent.prev")
        self.assertEqual(file_sha256(prev) if prev.exists() else None, previous)
        self.assertEqual(sorted(file_sha256(p) for p in dest.parent.glob("witchgrid-agent.bak.*")),
                         sorted(backups))
        self.assertEqual([p.name for p in dest.parent.glob(".witchgrid-agent.tmp.*")], [])

    def start(self, lab, engine):
        lab.agent(engine, heartbeat_seconds=1, executable=self.installed(lab), new_session=True)
        pid = lab.owner.pid
        # The running agent is the installed file, as its own session leader
        # (systemd's main-process setup, which the Rust preflight relies on).
        self.assertTrue(os.path.samefile(f"/proc/{pid}/exe", self.installed(lab)))
        self.assertEqual((os.getsid(pid), os.getpgid(pid)), (pid, pid))

    def agent_only_restart(self, lab, created):
        """KillMode=process: TERM goes to the main PID only. The workloads
        live in their own sessions, so they are outside the agent's group."""
        agent = lab.owner.pid
        for body in created.values():
            self.assertNotEqual(os.getsid(body["pid"]), agent)
            self.assertNotEqual(os.getpgid(body["pid"]), agent)
        os.kill(agent, signal.SIGTERM)
        lab.owner.wait(timeout=8)
        lab.owner = None

    def create(self, lab):
        local_port = available_port()
        lab.declare(local_port, "installed-hemlock")
        created = {}
        for label, build in self.PAYLOADS:
            port = local_port if label == "local" else available_port()
            status, body = lab.call("POST", "/services", build(lab.root / "models", port))
            self.assertEqual(status, 201, (label, body))
            if label != "local":
                wait_launch(lab, body["pid"])
            body["port"] = port
            created[label] = body
        return created

    def assert_adopted(self, lab, created, before, rows, spawned, step):
        time.sleep(2.5)  # several watchdog ticks: nothing may relaunch
        TakeoverRelease.traffic(self, lab, created)
        self.assertEqual(TakeoverRelease.snapshot(self, lab, created), before, step)
        self.assertEqual(all_rows(lab), rows, step)
        self.assertEqual(TakeoverRelease.spawn_count(self, lab), spawned, step)
        status, listing = lab.call("GET", "/services")
        self.assertEqual(status, 200)
        self.assertEqual(sorted((e["id"], e["pid"], e["alive"]) for e in listing),
                         sorted((b["id"], b["pid"], True) for b in created.values()), step)
        self.assertEqual(lab.inspect(created["local"]["port"])["DEVICE"], "installed-hemlock")

    def test_hemlock_to_rust_upgrade_and_rollback_keep_workloads(self):
        with fixture() as lab:
            stage_engines(lab)
            hemlock_sha, rust_sha = SHA256, file_sha256(self.rust)
            self.assertNotEqual(hemlock_sha, rust_sha)

            self.install(lab, "--agent", lab.oracle)
            self.assert_files(lab, hemlock_sha, None, [])
            self.start(lab, "hemlock")
            created = self.create(lab)
            TakeoverRelease.traffic(self, lab, created)
            before = TakeoverRelease.snapshot(self, lab, created)
            rows = all_rows(lab)
            spawned = TakeoverRelease.spawn_count(self, lab)

            # Upgrade while the old agent runs (rename over a busy executable).
            self.install(lab, "--agent", self.rust)
            self.assert_files(lab, rust_sha, hemlock_sha, [hemlock_sha])
            self.agent_only_restart(lab, created)
            TakeoverRelease.traffic(self, lab, created)  # served with no agent at all
            self.start(lab, "rust")
            self.assert_adopted(lab, created, before, rows, spawned, "upgrade to rust")

            self.install(lab, "--rollback")
            self.assert_files(lab, hemlock_sha, None, [hemlock_sha, rust_sha])
            self.agent_only_restart(lab, created)
            self.start(lab, "hemlock")
            self.assert_adopted(lab, created, before, rows, spawned, "rollback to hemlock")

            # The backup was consumed: a second rollback fails and changes nothing.
            self.assertNotEqual(self.run_install(lab, "--rollback").returncode, 0)
            self.assert_files(lab, hemlock_sha, None, [hemlock_sha, rust_sha])
            TakeoverRelease.stop_all(self, lab, created)

    def test_interrupted_upgrade_leaves_old_binary_runnable(self):
        with fixture() as lab:
            stage_engines(lab)
            hemlock_sha, rust_sha = SHA256, file_sha256(self.rust)
            self.install(lab, "--agent", lab.oracle)
            self.start(lab, "hemlock")
            created = self.create(lab)
            before = TakeoverRelease.snapshot(self, lab, created)
            rows = all_rows(lab)
            spawned = TakeoverRelease.spawn_count(self, lab)
            dest = self.installed(lab)

            for fault in ("after-temp-write", "before-rename"):
                with self.subTest(fault=fault):
                    # The installer dies between writing the new bytes and the rename.
                    result = self.run_install(lab, "--agent", self.rust, fault=fault)
                    self.assertEqual(result.returncode, -signal.SIGKILL, result.stderr)
                    self.assertEqual(file_sha256(dest), hemlock_sha)
                    stale = list(dest.parent.glob(".witchgrid-agent.tmp.*"))
                    self.assertEqual([file_sha256(p) for p in stale], [rust_sha])
                    # The agent restarts from the intact old binary and adopts everything.
                    self.agent_only_restart(lab, created)
                    self.start(lab, "hemlock")
                    self.assert_adopted(lab, created, before, rows, spawned, fault)
                    for path in stale:
                        path.unlink()  # a rerun would sweep it; keep the next fault isolated

            # A clean rerun completes the upgrade and the workloads survive it.
            self.install(lab, "--agent", self.rust)
            self.assertEqual(file_sha256(dest), rust_sha)
            self.assertEqual(file_sha256(dest.with_name("witchgrid-agent.prev")), hemlock_sha)
            self.agent_only_restart(lab, created)
            self.start(lab, "rust")
            self.assert_adopted(lab, created, before, rows, spawned, "completed upgrade")
            TakeoverRelease.stop_all(self, lab, created)


def cuda_root_exec(usr_local, binary):
    """Exec `binary` in a private user+mount namespace (same uid/gid) where
    /usr/local is `usr_local`. Single-threaded on purpose: unshare(CLONE_NEWUSER)
    refuses a multithreaded caller."""
    libc = ctypes.CDLL(None, use_errno=True)
    uid, gid = os.getuid(), os.getgid()
    if libc.unshare(0x10000000 | 0x00020000) != 0:  # CLONE_NEWUSER | CLONE_NEWNS
        raise OSError(ctypes.get_errno(), "unshare")
    Path("/proc/self/setgroups").write_text("deny")
    Path("/proc/self/uid_map").write_text(f"{uid} {uid} 1")
    Path("/proc/self/gid_map").write_text(f"{gid} {gid} 1")
    ms_rec, ms_private, ms_bind = 0x4000, 0x40000, 0x1000
    if libc.mount(None, b"/", None, ms_rec | ms_private, None) != 0:
        raise OSError(ctypes.get_errno(), "make / private")
    if libc.mount(os.fsencode(usr_local), b"/usr/local", None, ms_bind | ms_rec, None) != 0:
        raise OSError(ctypes.get_errno(), "bind /usr/local")
    os.execv(binary, [binary])


SYS_SYSINFO_X86_64 = 99


def seccomp_errno_wrap(syscall_nr, error):
    """Fixture.agent `wrap`: the agent (and everything it spawns) gets
    `error` from syscall `syscall_nr` (x86-64 numbering)."""
    return [sys.executable, "-I", str(Path(__file__).resolve()), SECCOMP_ERRNO_EXEC, str(syscall_nr), str(error)]


def seccomp_errno_exec(syscall_nr, error, binary):
    """Install a seccomp filter failing one x86-64 syscall with `error`
    (every other syscall and architecture allowed), then exec `binary`.
    Unprivileged: needs only no_new_privs. The filter survives exec."""
    class Insn(ctypes.Structure):
        _fields_ = [("code", ctypes.c_ushort), ("jt", ctypes.c_ubyte), ("jf", ctypes.c_ubyte), ("k", ctypes.c_uint)]

    class Prog(ctypes.Structure):
        _fields_ = [("len", ctypes.c_ushort), ("filter", ctypes.POINTER(Insn))]

    ld_abs, jeq, ret = 0x20, 0x15, 0x06  # BPF_LD|BPF_W|BPF_ABS, BPF_JMP|BPF_JEQ|BPF_K, BPF_RET|BPF_K
    insns = (Insn * 6)(
        Insn(ld_abs, 0, 0, 4),                      # seccomp_data.arch
        Insn(jeq, 0, 3, 0xC000003E),                # AUDIT_ARCH_X86_64, else allow
        Insn(ld_abs, 0, 0, 0),                      # seccomp_data.nr
        Insn(jeq, 0, 1, syscall_nr),
        Insn(ret, 0, 0, 0x00050000 | (error & 0xFFFF)),  # SECCOMP_RET_ERRNO
        Insn(ret, 0, 0, 0x7FFF0000),                # SECCOMP_RET_ALLOW
    )
    prog = Prog(len(insns), insns)
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(38, 1, 0, 0, 0) != 0:  # PR_SET_NO_NEW_PRIVS
        raise OSError(ctypes.get_errno(), "no_new_privs")
    if libc.prctl(22, 2, ctypes.byref(prog), 0, 0) != 0:  # PR_SET_SECCOMP, SECCOMP_MODE_FILTER
        raise OSError(ctypes.get_errno(), "seccomp filter")
    os.execv(binary, [binary])


def enable_child_reaping():
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
        raise OSError(ctypes.get_errno(), "cannot enable fixture child reaping")


if __name__ == "__main__":
    if sys.argv[1:] == [NETNS_CHILD]:
        print(json.dumps(netns_child(json.load(sys.stdin))))
        sys.exit(0)
    if sys.argv[1:2] == [CUDA_ROOT_EXEC] and len(sys.argv) == 4:
        cuda_root_exec(sys.argv[2], sys.argv[3])
    if sys.argv[1:2] == [SECCOMP_ERRNO_EXEC] and len(sys.argv) == 5:
        seccomp_errno_exec(int(sys.argv[2]), int(sys.argv[3]), sys.argv[4])
    enable_child_reaping()
    unittest.main(verbosity=2)
