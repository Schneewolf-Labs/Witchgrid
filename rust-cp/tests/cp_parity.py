#!/usr/bin/python3
"""Differential CP suite: the v0.9.7 Hemlock CP release binary vs the Rust CP.

Every scenario runs once per engine against fresh fake agents, fake
workloads and a private data directory, then compares the two transcripts.
All state, sockets and traffic are disposable and loopback-only.

The comparison is SEMANTIC: feature parity with v0.9.7, not byte parity
(Nina, 2026-12-22). Every CP answer is recorded as a `Step` and compared by
rust-agent/tests/semantic_http.py (see `assert_steps`): the exact status
code; every application header (Content-Type, WWW-Authenticate,
X-Witchgrid-*, Allow, Cache-Control, ...) as a multiset; each side's
Content-Length against its own body; JSON field names, JSON types and
values (bool vs int is a difference). Not compared: the reason phrase,
header order and case, Date/Server/Connection/Content-Length/
Transfer-Encoding, JSON key order and whitespace, and error-message text
(a string under "error", "message" inside an "error" object) except in the
tests whose subject is that text (compare_error_text=True). Run-specific
values are normalized before comparing (ports and fake listeners to their
names, the lab root, SQLite timestamps, layout run ids, recorded
durations), so everything left is compared exactly (volatile={}).
Everything else in a transcript (SQLite rows, fake-agent request logs,
flags a scenario computes) is compared with == and the same JSON type.
HTML fragments and other text bodies compare as normalized text.
"""

import contextlib
import copy
import datetime
import hashlib
import http.client
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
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
# WITCHGRID_RUST_CP_BIN (absolute path) runs another build of the Rust CP,
# e.g. target/release/witchgrid-rust-cp; default is the debug build.
RUST = Path(os.environ.get("WITCHGRID_RUST_CP_BIN") or CRATE / "target/debug/witchgrid-rust-cp")
if not RUST.is_absolute():
    raise SystemExit(f"WITCHGRID_RUST_CP_BIN must be an absolute path, got {RUST}")
ENGINES = ("hemlock", "rust")
SECRET = "s3cret-parity"
TIMESTAMP = re.compile(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d$")


def crate_version(manifest):
    """[package] version of a Cargo.toml (Python 3.10: no tomllib)."""
    package = re.search(r"^\[package\]\n(.*?)(?=^\[|\Z)", Path(manifest).read_text(), re.M | re.S)
    return re.search(r'^version = "([^"]+)"$', package.group(1), re.M).group(1)


# The version each CP must report as its own (C30 reversed, issue #72):
# /healthz and /api/config `version`, MCP serverInfo.version and
# witchgrid_build_info. At receipt, Lab.own_version first asserts the
# reported value is that engine's own (v0.9.7: "0.9.7"; Rust: the crate
# version from rust-cp/Cargo.toml), and only then masks it to
# CP_VERSION_MASK for the semantic comparison.
RELEASE_VERSION = "0.9.7"
RUST_CP_VERSION = crate_version(CRATE / "Cargo.toml")
CP_VERSION_MASK = "<cp version>"
BUILD_INFO = re.compile(r'witchgrid_build_info\{version="([^"]*)"\}')


def _load_semantic_http():
    """rust-agent/tests/semantic_http.py by its path (the suite runs under
    `python3 -I`, which keeps the script directory off sys.path); one module
    for every suite that imports this one."""
    path = (CRATE.parent / "rust-agent/tests/semantic_http.py").resolve()
    module = sys.modules.get("semantic_http")
    if module is not None and Path(getattr(module, "__file__", "")).resolve() == path:
        return module
    spec = importlib.util.spec_from_file_location("semantic_http", path)
    module = importlib.util.module_from_spec(spec)
    sys.modules["semantic_http"] = module
    spec.loader.exec_module(module)
    return module


sem = _load_semantic_http()
# Options for every transcript comparison. Ports, the lab root, timestamps,
# run ids and durations are normalized at receipt, so what is left (fixed
# ports in fake listings, PIDs the fakes report, ...) is deterministic and
# compared exactly: nothing is volatile.
SEMANTIC = {"volatile": {}}
# The fan-out reads whose failed nodes Rust names in a header (C75, #54).
C75_MARKED = ("/api/capabilities", "/api/transfers")
# The members of a v0.9.7 GET /nodes entry (and MCP list_nodes): Rust adds
# `up` to exactly these (C95, #20; Lab.take_up).
NODE_ENTRY = frozenset({"node_id", "hostname", "role", "hardware", "agent_url", "registered_at", "last_seen_at",
                        "state", "runtime", "auto_restart", "agent_version", "local_services"})
# The CP's default WITCHGRID_STALE_NODE_SECONDS.
DEFAULT_STALE_S = 90
# Seconds either side of the stale boundary where Lab.take_up accepts
# either `up` (the CP's clock reads `now` a moment before or after ours).
UP_SLACK_S = 3


class Step(dict):
    """One CP answer in a transcript. A dict, so scenarios read and annotate
    it as before: step["request"] ("METHOD /path"), ["status"], ["headers"]
    (the compared headers by lower-case name, normalized), ["body"] (the
    normalized parsed JSON, else the text, else None) and any key a scenario
    adds ("case", "probes", ...). `wire` is the parsed response
    (semantic_http.HttpResponse, headers normalized) that `assert_steps`
    checks semantically, with whatever ["body"] holds by then as its body.
    Plain == is refused: compare with assert_steps."""

    __slots__ = ("wire", "parsed")
    __hash__ = None

    def __eq__(self, other):
        raise TypeError("compare Steps with assert_steps / step_differences, not ==")

    __ne__ = __eq__

    def remap(self, fn):
        """A Step with the same response and `fn` applied to every value."""
        out = Step({k: fn(v) for k, v in self.items()})
        out.wire, out.parsed = self.wire, self.parsed
        return out


def make_step(request_label, status, headers, data, *, norm, reason="", errors="replace", head_request=False):
    """A Step from one answer: `headers` as (name, value) pairs or a dict,
    `data` the (de-chunked) body bytes. Compared header values get `norm`
    (e.g. X-Witchgrid-Unreachable naming an agent); framing headers stay raw
    for the per-side Content-Length check. The body is parsed as JSON
    whatever its Content-Type (which is compared on its own), else kept as
    text, both through `norm`."""
    norm = norm or (lambda value: value)
    items = headers.items() if isinstance(headers, dict) else headers
    items = [(k, v if k.lower() in sem.IGNORED_HEADERS else norm(v)) for k, v in items]
    wire = sem.HttpResponse(status, items, data, reason=reason, head_request=head_request, errors=errors,
                            what=request_label)
    parsed = True
    try:
        body = norm(json.loads(data)) if data else None
    except ValueError:
        parsed, body = False, norm(data.decode("utf-8", errors))
    step = Step(request=request_label, status=status,
                headers={k.lower(): v for k, v in items if k.lower() not in sem.IGNORED_HEADERS}, body=body)
    step.wire, step.parsed = wire, parsed and data != b""
    return step


def response_view(step):
    """The semantic_http view of a Step: its status, every header it got and
    the raw body for framing, with the (possibly narrowed) ["body"] as the
    compared JSON or text."""
    wire = step.wire
    view = sem.HttpResponse(step["status"], wire.headers, wire.body, reason=wire.reason, interim=wire.interim,
                            head_request=wire.head_request, what=step["request"])
    body = step["body"]
    if step.parsed:
        view.json, view.text = body, ""
    else:
        view.json, view.text = sem._MISSING, body if isinstance(body, str) else ""
        if body is not None and not isinstance(body, str):
            view.json = body  # a scenario's own view of a non-JSON answer
    return view


def expand(value):
    """A transcript as semantic_http.assert_parity walks it: each Step as
    {"response": <HttpResponse>, "request": ..., <scenario keys>...}."""
    if isinstance(value, Step):
        out = {"response": response_view(value)}
        out.update((k, expand(v)) for k, v in value.items() if k not in ("status", "headers", "body"))
        return out
    if isinstance(value, dict):
        return {k: expand(v) for k, v in value.items()}
    if isinstance(value, list):
        return [expand(v) for v in value]
    if isinstance(value, tuple):
        return tuple(expand(v) for v in value)
    return value


def step_differences(expected, actual, **options):
    """{step index: reason} for each step of `actual` (a transcript, usually
    Rust's) not semantically equal to `expected`'s (v0.9.7's), plus "steps"
    when the lengths differ. Steps go through semantic_http.assert_parity
    with strict_types (True vs 1 fails) and SEMANTIC updated by `options`
    (e.g. compare_error_text=True)."""
    options = {**SEMANTIC, **options}
    failures = {}
    if len(expected) != len(actual):
        failures["steps"] = f"{len(expected)} steps != {len(actual)}"
    for index, (e, a) in enumerate(zip(expected, actual)):
        try:
            sem.assert_parity(expand(e), expand(a), path=f"[{index}]", strict_types=True, **options)
        except AssertionError as exc:
            failures[index] = str(exc)
    return failures


def show(value):
    """json.dumps default for failure reports."""
    if isinstance(value, bytes):
        return value.decode("latin-1")
    return repr(value)


def assert_steps(test, expected, actual, label, **options):
    """Fail unless the transcripts are semantically equal (step_differences);
    each differing step is printed with both sides first."""
    failures = step_differences(expected, actual, **options)
    for key, why in failures.items():
        sides = {}
        if isinstance(key, int):
            sides = {"expected": expected[key], "actual": actual[key]}
        print(json.dumps({"compare": label, "step": key, "difference": why.split("\nexpected ")[0], **sides},
                         sort_keys=True, default=show), flush=True)
    test.assertEqual(list(failures), [], f"{label}: steps differing semantically (printed above)")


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


# normalize() labels any value equal to a port picked this run, so a picked
# port must never equal a number the fixtures use for something else (VRAM
# MiB, a context size), or that value gets labelled on one CP's side only.
# Derived from this file's own source so a fixture added later is covered too.
_FIXTURE_NUMBERS = frozenset(
    int(n) for n in re.findall(r"(?<![\w.])(\d{5})(?![\w.])", Path(__file__).read_text()))


def fixture_number(port):
    return port in _FIXTURE_NUMBERS or port % 1024 == 0


def available_port():
    while True:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        if not fixture_number(port):
            return port


def exchange(port, method, path, body=None, headers=None, *, timeout=20):
    """One request over http.client (which enforces the answer's framing):
    (status, reason, [(header, value), ...] as sent, body bytes)."""
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        if body is not None and not isinstance(body, (bytes, str)):
            body = json.dumps(body)
        all_headers = {"Connection": "close"}
        all_headers.update(headers or {})
        connection.request(method, path, body, all_headers)
        response = connection.getresponse()
        data = response.read()
        return response.status, response.reason, response.getheaders(), data
    finally:
        connection.close()


def request(port, method, path, body=None, headers=None, *, timeout=20):
    """exchange() with the headers as a {lower-case name: value} dict."""
    status, reason, headers, data = exchange(port, method, path, body, headers, timeout=timeout)
    return status, reason, {k.lower(): v for k, v in headers}, data


class FakeHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def handle_any(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        path = self.path.split("?", 1)[0]
        server = self.server
        text = body.decode("utf-8", "replace")
        with server.lock:
            server.seen.append({
                "method": self.command, "path": path,
                "authorization": self.headers.get("Authorization"),
                "body": text,
            })
            route = server.routes.get((self.command, path), server.routes.get(path))
        content_type = "application/json"
        if route is None:
            status, payload = 404, b'{"error":"not found"}'
        elif callable(route):
            status, payload = route(text)
            if not isinstance(payload, (bytes, str)):
                payload = json.dumps(payload)
        else:
            status, payload, content_type = route
        if isinstance(payload, str):
            payload = payload.encode()
        self.send_response(status)
        if status not in (204, 304):
            if content_type is not None:  # None: no Content-Type at all
                self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.end_headers()
        if status not in (204, 304):
            self.wfile.write(payload)
        self.close_connection = True

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = handle_any

    def log_message(self, *args):
        pass


class FakeServer(ThreadingHTTPServer):
    """Every fake agent/workload lives in this one process: the default
    listen backlog (5) can leave a CP's connections queued behind a slow
    fake past the harness's waits. request_queue_size is read by
    server_activate() inside __init__, so it must be a class attribute."""
    request_queue_size = 128
    daemon_threads = True


class Fake:
    """A fake agent or workload HTTP server with settable routes."""

    def __init__(self, name, tls=None, port=0):
        self.name = name
        self.server = FakeServer(("127.0.0.1", port), FakeHandler)
        self.server.lock = threading.Lock()
        self.server.routes = {}
        self.server.seen = []
        if tls is not None:  # an ssl.SSLContext: serve https on loopback
            self.server.socket = tls.wrap_socket(self.server.socket, server_side=True)
        self.port = self.server.server_port
        self.url = f"{'https' if tls is not None else 'http'}://127.0.0.1:{self.port}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def set(self, path, status, body, method=None, content_type="application/json"):
        if not isinstance(body, (bytes, str)):
            body = json.dumps(body)
        with self.server.lock:
            self.server.routes[(method, path) if method else path] = (status, body, content_type)

    def answer(self, path, handler, method=None):
        """Route to a callable taking the request body text and returning
        (status, payload)."""
        with self.server.lock:
            self.server.routes[(method, path) if method else path] = handler

    def log(self):
        """Every request so far: method, path, bearer and parsed body."""
        with self.server.lock:
            seen = [dict(r) for r in self.server.seen]
        out = []
        for r in seen:
            try:
                body = json.loads(r["body"]) if r["body"] else None
            except ValueError:
                body = {"<raw>": r["body"]}
            out.append({"method": r["method"], "path": r["path"], "auth": r["authorization"], "body": body})
        return out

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
        self.version = RELEASE_VERSION if engine == "hemlock" else RUST_CP_VERSION
        # The x-witchgrid-unreachable header of the last C75_MARKED read.
        self.last_unreachable = None
        # node_id -> `up` of the node entries Rust last listed (Lab.take_up).
        self.last_up = {}
        self.stale_s = DEFAULT_STALE_S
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

    def fake(self, name, tls=None):
        fake = Fake(name, tls)
        self.fakes.append(fake)
        self.names[fake.port] = name
        return fake

    def start(self, port=None, **env):
        assert self.proc is None
        self.port = port or available_port()
        self.names[self.port] = "cp"
        environment = {
            "HOME": str(self.root / "home"), "PATH": "/usr/bin:/bin", "LANG": "C",
            "TMPDIR": str(self.root), "XDG_CONFIG_HOME": str(self.root / "home"),
            "WITCHGRID_DATA_DIR": str(self.root / "data"),
            "WITCHGRID_CP_HOST": "127.0.0.1", "WITCHGRID_CP_PORT": str(self.port),
        }
        environment.update(env)
        self.stale_s = int(environment.get("WITCHGRID_STALE_NODE_SECONDS", DEFAULT_STALE_S))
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
        if isinstance(value, Step):
            return value.remap(self.normalize)
        if isinstance(value, dict):
            value = self.take_up(value)
            out = {k: self.normalize(v) for k, v in value.items()}
            if self.is_version_report(value):
                out["version"] = self.own_version(value["version"], "a version report")
            return out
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
            value = value.replace(str(self.root), "<root>")
            value = self.mask_build_info(value)
            if value.startswith("agent unreachable: "):
                return "agent unreachable: <transport error>"
            for port, name in self.names.items():
                value = value.replace(f":{port}", f":<port:{name}>")
            return value
        return value

    def own_version(self, reported, where):
        """Assert `reported` is this engine's own real version (RELEASE_VERSION
        on hemlock, RUST_CP_VERSION on rust), then return the common mask."""
        if type(reported) is not str or reported != self.version:
            raise AssertionError(f"{self.engine} CP reports version {reported!r} in {where}; "
                                 f"its own version is {self.version!r}")
        return CP_VERSION_MASK

    @staticmethod
    def is_version_report(value):
        """Whether `value` has the shape of one of the CP's own version
        reports (by its other members, whatever the version says): a
        /healthz body, an /api/config body or an MCP serverInfo."""
        return "version" in value and (
            set(value) == {"status", "version"} and value.get("status") == "ok"
            or "auth_enabled" in value and "stale_node_seconds" in value
            or set(value) == {"name", "version"} and value.get("name") == "witchgrid-cp")

    def take_up(self, value):
        """Fixed release defect C95 (#20; rust-agent/DEVIATIONS.md): Rust's
        GET /nodes entries (so MCP list_nodes too) carry `up`, whether the
        node heartbeated within the stale window, next to the unchanged
        administrative `state`; the release's carry no liveness. The release
        must never send it. On Rust it must be a boolean that agrees with
        the entry's own raw `last_seen_at` by the CP's SQL rule (within
        UP_SLACK_S of the boundary either value passes); it is recorded in `last_up` for the
        tests that assert it, and `value` is returned without it, so every
        other member still compares. Already normalized entries
        (`last_seen_at` masked) pass through."""
        if not isinstance(value, dict) or set(value) - {"up"} != NODE_ENTRY:
            return value
        if self.engine == "hemlock":
            assert "up" not in value, f"the release sent `up` in a node entry: {value}"
            return value
        seen = value["last_seen_at"]
        if "up" not in value:
            assert seen == "<ts>", f"Rust node entry without `up`: {value}"
            return value
        up = value["up"]
        assert type(up) is bool, f"`up` is not a boolean: {value}"
        # SQLite's `last_seen_at > datetime('now', '-N seconds')`: text
        # compares as text, anything else (NULL, numbers) is never greater.
        now = datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None)

        def cutoff(seconds):
            return (now - datetime.timedelta(seconds=seconds)).strftime("%Y-%m-%d %H:%M:%S")
        if not isinstance(seen, str) or seen <= cutoff(self.stale_s + UP_SLACK_S):
            assert up is False, f"`up` true for last_seen_at {seen!r} (window {self.stale_s} s): {value}"
        elif seen > cutoff(self.stale_s - UP_SLACK_S):
            assert up is True, f"`up` false for last_seen_at {seen!r} (window {self.stale_s} s): {value}"
        self.last_up[value["node_id"]] = up
        return {k: v for k, v in value.items() if k != "up"}

    def mask_build_info(self, text):
        """`text` with each witchgrid_build_info version asserted to be this
        engine's own (own_version) and then masked."""
        return BUILD_INFO.sub(lambda m: f'witchgrid_build_info{{version="'
                              f'{self.own_version(m.group(1), "witchgrid_build_info")}"}}', text)

    def call(self, method, path, body=None, headers=None, *, timeout=20):
        """A Step, normalized by `normalize` at receipt (and, for the fan-out
        reads C75 marks, without the marker: see take_unreachable)."""
        status, reason, response_headers, data = exchange(self.port, method, path, body, headers, timeout=timeout)
        step = make_step(f"{method} {path}", status, response_headers, data, norm=self.normalize, reason=reason)
        if method == "GET" and path.split("?", 1)[0] in C75_MARKED:
            self.take_unreachable(step)
        return step

    def take_unreachable(self, step):
        """Fixed release defect C75 (#54; rust-agent/DEVIATIONS.md): Rust
        names the nodes GET /api/capabilities and /api/transfers left out in
        an x-witchgrid-unreachable header (v0.9.7's own marker on GET
        /services); the release answers the same body without it. The
        release must never send it here. Rust's value (None when absent) is
        kept in `last_unreachable` for the tests that assert it (Catalog)
        and taken off the step, so every other read of these routes still
        compares status, the other headers and the body."""
        values = [v for k, v in step.wire.headers if k.lower() == "x-witchgrid-unreachable"]
        if self.engine == "hemlock":
            assert not values, f"the release marked failed nodes on {step['request']}: {values}"
            return
        assert len(values) <= 1, values
        self.last_unreachable = values[0] if values else None
        if values:
            assert all(values[0].split(",")), f"empty node id in {values[0]!r}"
        step.wire.headers = [(k, v) for k, v in step.wire.headers if k.lower() != "x-witchgrid-unreachable"]
        step["headers"].pop("x-witchgrid-unreachable", None)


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


def mark_fixed(extra, steps, defect, *, release=500, contains=(), lacks=(), release_lacks=(),
               release_contains=(), content_type="text/html; charset=utf-8"):
    """Mark the last step of `steps` as one where the Rust CP fixes the
    release defect `defect` (a rust-agent/DEVIATIONS.md id): see
    Differential.run_fixed. `release` is the status the release must still
    answer there (500 also requires its `{"error":"internal"}` body)."""
    extra.setdefault("fixed", {})[len(steps) - 1] = {
        "defect": defect, "release": release, "contains": list(contains), "lacks": list(lacks),
        "release_lacks": list(release_lacks), "release_contains": list(release_contains),
        "content_type": content_type}


def mark_split(extra, steps, defect, *, release, rust, index=None):
    """Mark the last step of `steps` (or `steps[index]`) as one where the Rust CP fixes the
    release defect `defect` (a rust-agent/DEVIATIONS.md id, e.g. "C77 #37")
    and the two engines' answers are each pinned exactly: see
    Differential.run_split. `release` and `rust` are each engine's expected
    step: for an answer (a Step) a dict with its "status", "headers" (the
    whole compared header dict) and "body" (normalized); for any other step
    {"value": <the whole step>}."""
    at = len(steps) - 1 if index is None else index
    extra.setdefault("split", {})[at] = {"defect": defect, "release": release, "rust": rust}


def answer_of(step):
    """The part of a Step that mark_split pins (status, compared headers,
    normalized body): a Rust answer that must equal another request's."""
    return {k: step[k] for k in ("status", "headers", "body")}


C79_JSON = {"content-type": "application/json"}
# What both agents label a service log (and the Rust CP relays, C80 #34).
LOG_TYPE = "text/plain; charset=utf-8"
C80_LOG = {"content-type": LOG_TYPE}


def c79_query(error):
    """The release's answer where it took a query string as part of a name
    (C79 #21): the 404 naming `error`."""
    return {"status": 404, "headers": C79_JSON, "body": {"error": error}}


# C81 #19: the release's 500 where it cannot read a hardware sample or
# build a GPU entry of GET /nodes.
C81_INTERNAL = {"status": 500, "headers": C79_JSON, "body": {"error": "internal"}}
# Registrations whose hardware the release cannot read
# (Registry.test_register_validation).
C81_REGISTER = ("bad4", "bad6")


def c81_registered(node, catalog_count=0):
    """Rust's /register answer where the release fails on the hardware
    (C81 #19)."""
    return {"status": 200, "headers": C79_JSON,
            "body": {"catalog_count": catalog_count, "node_id": node, "registered_at": "<ts>",
                     "welcome": "joined the grid"}}


def c81_node(node, hardware, hostname="h"):
    """A normalized GET /nodes entry of a node registered with only
    node_id, hostname and hardware (C81 #19)."""
    return {"agent_url": None, "agent_version": None, "auto_restart": None, "hardware": hardware,
            "hostname": hostname, "last_seen_at": "<ts>", "local_services": [],
            "node_id": node, "registered_at": "<ts>", "role": "worker", "runtime": None, "state": "active"}


class Differential(unittest.TestCase):
    maxDiff = None

    def run_both(self, scenario, adjust=None, **semantic):
        """Run `scenario(lab, extra)` on each engine and compare the
        transcripts with assert_steps (options: `semantic`, e.g.
        compare_error_text=True). `adjust(case, hemlock, rust)`, if given,
        asserts a fixed release defect on the transcripts first and returns
        the release transcript with it taken out (c91_adjust). Returns
        (transcripts, extras) by engine."""
        transcripts = {}
        extras = {}
        for engine in ENGINES:
            with lab(engine) as instance:
                extra = {}
                transcripts[engine] = scenario(instance, extra)
                extras[engine] = extra
        name = self.id().rsplit(".", 1)[-1]
        for index, step in enumerate(transcripts["rust"]):
            print(json.dumps({"scenario": name, "step": index,
                              "rust": step, "hemlock": transcripts["hemlock"][index]
                              if index < len(transcripts["hemlock"]) else None}, sort_keys=True, default=show),
                  flush=True)
        hemlock = transcripts["hemlock"]
        if adjust is not None:
            hemlock = adjust(self, hemlock, transcripts["rust"])
        assert_steps(self, hemlock, transcripts["rust"], name, **semantic)
        return transcripts, extras

    def run_fixed(self, scenario, **semantic):
        """Like run_both for a scenario some of whose steps hit a fixed
        release defect (rust-cp/PARITY.md "Fixed release defects"; the C47
        pattern): `scenario` marks each such step with `mark_fixed`. At a
        marked step the release must still show its defect (a 500
        `{"error":"internal"}`, or a 200 missing `release_lacks` and showing
        `release_contains`; a mark
        whose `release` is another status, e.g. C61's 502, requires exactly
        that status) and Rust must answer 200 with the listed content; every
        other step must be equal between the engines (assert_steps). Returns
        (transcripts, extras) by engine."""
        transcripts, extras = {}, {}
        for engine in ENGINES:
            with lab(engine) as instance:
                extra = {}
                transcripts[engine] = scenario(instance, extra)
                extras[engine] = extra
        name = self.id().rsplit(".", 1)[-1]
        hemlock, rust = transcripts["hemlock"], transcripts["rust"]
        for index, step in enumerate(rust):
            print(json.dumps({"scenario": name, "step": index, "rust": step,
                              "hemlock": hemlock[index] if index < len(hemlock) else None},
                             sort_keys=True, default=show), flush=True)
        self.assertEqual(len(hemlock), len(rust))
        fixed = extras["rust"].get("fixed", {})
        self.assertTrue(fixed)
        self.assertEqual(fixed, extras["hemlock"].get("fixed"))
        for index, mark in fixed.items():
            release, ours = hemlock[index], rust[index]
            label = f"{name} step {index} ({mark['defect']}, {ours.get('request')})"
            # The release oracle keeps its defect.
            if mark["release"] == 500:
                self.assertEqual(release["status"], 500, label)
                self.assertIn(release["body"], ({"error": "internal"}, '{"error":"internal"}'), label)
            else:
                self.assertEqual(release["status"], mark["release"], label)
            for text in mark["release_lacks"]:
                self.assertNotIn(text, release["body"], label)
            for text in mark["release_contains"]:
                self.assertIn(text, release["body"], label)
            # Rust: the view is served, with the expected content.
            self.assertEqual(ours["status"], 200, label)
            if mark["content_type"] is not None:
                self.assertEqual(ours["headers"].get("content-type"), mark["content_type"], label)
            for text in mark["contains"]:
                self.assertIn(text, ours["body"], label)
            for text in mark["lacks"]:
                self.assertNotIn(text, ours["body"], label)
        # Everything else is the release's.
        rest = [i for i in range(len(rust)) if i not in fixed]
        assert_steps(self, [hemlock[i] for i in rest], [rust[i] for i in rest], name, **semantic)
        return transcripts, extras

    def run_split(self, scenario, **semantic):
        """Like run_both for a scenario some of whose steps hit a release
        defect the Rust CP fixes with an answer of its own (C77): `scenario`
        marks each such step with `mark_split`. At a marked step each
        engine's step must be exactly what the mark expects of it (the
        release keeps its defect, Rust shows the fix; a Step's framing is
        checked too); every other step must be equal between the engines
        (assert_steps). Returns (transcripts, extras) by engine."""
        transcripts, extras = {}, {}
        for engine in ENGINES:
            with lab(engine) as instance:
                extra = {}
                transcripts[engine] = scenario(instance, extra)
                extras[engine] = extra
        name = self.id().rsplit(".", 1)[-1]
        hemlock, rust = transcripts["hemlock"], transcripts["rust"]
        for index, step in enumerate(rust):
            print(json.dumps({"scenario": name, "step": index, "rust": step,
                              "hemlock": hemlock[index] if index < len(hemlock) else None},
                             sort_keys=True, default=show), flush=True)
        self.assertEqual(len(hemlock), len(rust))
        split = extras["rust"].get("split", {})
        self.assertTrue(split)
        self.assertEqual(split, extras["hemlock"].get("split"))
        for index, mark in split.items():
            for engine, side in (("hemlock", "release"), ("rust", "rust")):
                got, want = transcripts[engine][index], mark[side]
                label = f"{name} step {index} ({mark['defect']}, {engine})"
                if isinstance(got, Step):
                    sem.check_framing(got.wire)
                    self.assertEqual({k: got[k] for k in ("status", "headers", "body")}, want, label)
                else:
                    self.assertEqual({"value": got}, want, label)
        rest = [i for i in range(len(rust)) if i not in split]
        assert_steps(self, [hemlock[i] for i in rest], [rust[i] for i in rest], name, **semantic)
        return transcripts, extras

    def run_concurrently(self, scenarios, **semantic):
        """Like run_both for several named scenarios, with every (scenario,
        engine) pair in its own lab and thread at once: for scenarios that
        mostly wait on the release's real-time budgets. Returns each
        scenario's extras by engine."""
        results, errors = {}, []

        def one(name, engine, scenario):
            try:
                with lab(engine) as instance:
                    extra = {}
                    results[(name, engine)] = (scenario(instance, extra), extra)
            except BaseException as exc:  # reported below, with its engine
                errors.append((name, engine, exc))
        threads = [threading.Thread(target=one, args=(name, engine, scenario))
                   for name, scenario in scenarios.items() for engine in ENGINES]
        for t in threads:
            t.start()
        for t in threads:
            t.join(600)
        if errors:
            name, engine, exc = errors[0]
            raise AssertionError(f"{name} on {engine} failed: {exc!r}") from exc
        out = {}
        for name in scenarios:
            transcripts = {engine: results[(name, engine)][0] for engine in ENGINES}
            for index, step in enumerate(transcripts["rust"]):
                print(json.dumps({"scenario": name, "step": index, "rust": step,
                                  "hemlock": transcripts["hemlock"][index]
                                  if index < len(transcripts["hemlock"]) else None}, sort_keys=True, default=show),
                      flush=True)
            extras = {engine: results[(name, engine)][1] for engine in ENGINES}
            # Steps marked with mark_split are pinned per engine, exactly
            # as in run_split; every other step is compared.
            split = extras["rust"].get("split", {})
            self.assertEqual(split, extras["hemlock"].get("split", {}), name)
            self.assertEqual(len(transcripts["hemlock"]), len(transcripts["rust"]), name)
            for index, mark in split.items():
                for engine, side in (("hemlock", "release"), ("rust", "rust")):
                    got, want = transcripts[engine][index], mark[side]
                    label = f"{name} step {index} ({mark['defect']}, {engine})"
                    if isinstance(got, Step):
                        sem.check_framing(got.wire)
                        self.assertEqual({k: got[k] for k in ("status", "headers", "body")}, want, label)
                    else:
                        self.assertEqual({"value": got}, want, label)
            rest = [i for i in range(len(transcripts["rust"])) if i not in split]
            assert_steps(self, [transcripts["hemlock"][i] for i in rest],
                         [transcripts["rust"][i] for i in rest], name, **semantic)
            out[name] = extras
        return out


def order_registrations(l, *node_ids):
    """Give nodes distinct registered_at values, newest first in the given
    order. `GET /nodes` and path/local placement sort by registered_at desc,
    which has one-second resolution: nodes registered within the same
    second tie, and whether two registrations straddle a second boundary
    differs run to run (and engine to engine), so listings of several nodes
    must pin the order explicitly to compare deterministically. Fixed
    literals, not datetime('now', ...): each UPDATE would read the clock
    again, and a second boundary between two of them recreates the tie."""
    for age, node in enumerate(node_ids):
        l.execute("update nodes set registered_at = ? where node_id = ?",
                  (f"2000-01-01 00:00:{59 - age:02d}", node))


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
        # Error text kept: it is what tells a route miss from a handler's
        # own 404/405 here.
        self.run_both(scenario, compare_error_text=True)


class Registry(Differential):
    def test_register_validation(self):
        """Fixed release defect C81 #19 (rust-agent/DEVIATIONS.md): a
        `hardware` that is not an object (bad4) or a disk without `free_mb`
        (bad6) is a 500 on the release after the node row is written; Rust
        skips the unreadable sample and answers 200 (pinned per engine; the
        stored rows are compared)."""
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

        def scenario(l, extra):
            l.start()
            steps = []
            for body in bodies:
                steps.append(l.call("POST", "/register", body))
                node = json.loads(body).get("node_id") if body.startswith("{") else None
                if node in C81_REGISTER:
                    # C81 #19: unreadable hardware is a 500 after the node
                    # row is written on the release; Rust skips the sample.
                    mark_split(extra, steps, "C81 #19", release=C81_INTERNAL, rust=c81_registered(node))
            with l.db() as db:
                rows = [dict(r) for r in db.execute(
                    "select node_id, typeof(node_id) as t, hostname, role, hardware_json, agent_url, state, "
                    "runtime_json, auto_restart, agent_version, local_services_json from nodes order by node_id")]
            # The rows are written alike: the release fails after the upsert.
            steps.append({"nodes_table": l.normalize(rows)})
            return steps
        self.run_split(scenario)

    def test_agent_url_userinfo_and_connected_host(self):
        # Safety deviation (rust-cp difference 34): the release accepts these
        # (its LAN check reads `x@8.8.8.8` as a hostname); Rust refuses them.
        urls = {
            "http://x@8.8.8.8:8766": "userinfo",
            "http://user:pw@8.8.8.8": "userinfo",
            "http://x@10.0.0.1:8766": "userinfo",
            "http://8.8.8.8#@10.0.0.1": "lan",
            "http://8.8.8.8?x": "lan",
        }

        def scenario(l, extra):
            l.start()
            for index, url in enumerate(urls):
                extra[url] = l.call("POST", "/register", {"node_id": f"u{index}", "hostname": "h",
                                                          "agent_url": url})
            # Ordinary URLs still register the same way on both.
            return [l.call("POST", "/register", {"node_id": "ok", "hostname": "h",
                                                 "agent_url": "http://10.0.0.1:8766/a@b"}),
                    l.call("POST", "/register", {"node_id": "ok2", "hostname": "h",
                                                 "agent_url": "http://[::1]:8766"})]
        _, extras = self.run_both(scenario)
        errors = {"userinfo": {"error": "agent_url must not contain userinfo"},
                  "lan": {"error": "agent_url host must be a LAN address (private or loopback)"}}
        for url, kind in urls.items():
            hemlock, rust = extras["hemlock"][url], extras["rust"][url]
            self.assertEqual(hemlock["status"], 200, url)
            self.assertEqual(hemlock["body"]["welcome"], "joined the grid", url)
            self.assertEqual((rust["status"], rust["body"]), (400, errors[kind]), url)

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
            order_registrations(l, "cpu", "gpu")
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
        """Fixed release defect C79 #21 (rust-agent/DEVIATIONS.md): the
        release takes `n1?x=1` as the node id (404); Rust patches n1."""
        def scenario(l, extra):
            l.start()
            steps = [l.call("POST", "/register", register_body("n1", "http://10.0.0.1:8766"))]
            for path, body in (
                ("/api/nodes/", '{"state":"active"}'), ("/api/nodes/n1", "nope"), ("/api/nodes/n1", ""),
                ("/api/nodes/n1", "[1]"), ("/api/nodes/n1", '{"state":"gone"}'), ("/api/nodes/n1", '{"state":5}'),
                ("/api/nodes/ghost", '{"state":"active"}'), ("/api/nodes/n1?x=1", '{"state":"active"}'),
                ("/api/nodes/n1", '{"state":"disabled"}'),
            ):
                steps.append(l.call("PATCH", path, body))
                if "?" in path:
                    mark_split(extra, steps, "C79 #21", release=c79_query("no such node: n1?x=1"),
                               rust={"status": 200, "headers": C79_JSON,
                                     "body": {"node_id": "n1", "state": "active"}})
            # n1 was already active: the fixed PATCH changes nothing after it.
            steps.append(l.call("POST", "/register", register_body("n1", "http://10.0.0.1:8766")))
            steps.append(l.call("GET", "/nodes"))
            steps.append(l.call("GET", "/api/nodes/n1"))
            return steps
        self.run_split(scenario)

    def test_stale_nodes_stay_listed_with_operator_state(self):
        """Both list every node with its persisted operator `state`. Fixed
        release defect C95 (#20, handoff defect 2): Rust adds `up` (heartbeat
        within the window) per node, taken off and checked by Lab.take_up;
        here pinned per node: a stale node stays "active" but is not up, a
        disabled one that heartbeats is up."""
        def scenario(l, extra):
            l.start()
            agent = l.fake("agent")
            agent.set("/services", 200, [{"id": "s", "profile": "p", "alive": True, "port": 1}])
            steps = [l.call("POST", "/register", register_body(n, agent.url)) for n in ("fresh", "old", "off")]
            l.execute("update nodes set last_seen_at = datetime('now', '-91 seconds') where node_id = 'old'")
            l.execute("update nodes set state = 'disabled' where node_id = 'off'")
            order_registrations(l, "off", "old", "fresh")
            l.last_up = {}
            steps.append(l.call("GET", "/nodes"))
            extra["up"] = dict(l.last_up)
            steps.append(l.call("GET", "/services"))
            steps.append(l.call("GET", "/resolve/p"))
            return steps
        _, extras = self.run_both(scenario)
        self.assertEqual(extras["hemlock"]["up"], {})
        self.assertEqual(extras["rust"]["up"], {"fresh": True, "old": False, "off": True})


    def test_malformed_hardware_keeps_heartbeats_and_listing_on_rust_c81(self):
        """Fixed release defect C81 #19 (rust-agent/DEVIATIONS.md): on the
        release a GPU entry without `total_mb` is stored and then makes
        every GET /nodes a 500 for the whole fleet, one without `index` is a
        500 on /register after the node row is written, and a stored
        `hardware_json` that is not JSON is a 500 too. Rust answers the
        heartbeat 200, leaves the entries it cannot build out of that node's
        `gpus` (the other GPUs and nodes listed as on the release) and lists
        unparsable hardware as `{}`. Those steps are pinned per engine;
        the stored rows, samples and the listings after a clean heartbeat
        are compared."""
        good_hw = {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 4000}]}
        good_view = {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 4000, "used_mb": 20000,
                               "services": [{"id": "s1", "profile": "chat", "port": 18080, "mb": 15000,
                                             "state": "running"}],
                               "services_mb": 15000, "other_mb": 5000}]}
        good = {"node_id": "good", "hostname": "good-host", "hardware": good_hw,
                "service_vram": [{"id": "s1", "profile": "chat", "port": 18080, "state": "running",
                                  "vram_mb": {"0": 15000}, "vram_total_mb": 15000, "uptime_s": 1}],
                "gpu_usage": [{"index": 0, "used_mb": 20000}]}

        def listing(bad_hardware):
            return {"status": 200, "headers": C79_JSON,
                    "body": [c81_node("bad", bad_hardware, "bad-host"),
                             c81_node("good", good_view, "good-host")]}

        def scenario(l, extra):
            l.start()
            no_total = {"gpus": [{"index": 0, "free_mb": 1}, {"index": 1, "total_mb": 8, "free_mb": 2}]}
            steps = [l.call("POST", "/register", good),
                     # Readable samples: the release stores them and answers 200.
                     l.call("POST", "/register", {"node_id": "bad", "hostname": "bad-host",
                                                  "hardware": no_total})]
            order_registrations(l, "bad", "good")
            steps.append(l.call("GET", "/nodes"))
            mark_split(extra, steps, "C81 #19", release=C81_INTERNAL, rust=listing(
                {"gpus": [{"index": 1, "total_mb": 8, "free_mb": 2, "used_mb": 6}]}))
            # No index: the release throws on the sample after the upsert.
            no_index = {"gpus": [{"free_mb": 1}, "gpu"], "disks": [{"path": "/"}]}
            steps.append(l.call("POST", "/register", {"node_id": "bad", "hostname": "bad-host",
                                                      "hardware": no_index}))
            mark_split(extra, steps, "C81 #19", release=C81_INTERNAL, rust=c81_registered("bad"))
            steps.append(l.call("GET", "/nodes"))
            mark_split(extra, steps, "C81 #19", release=C81_INTERNAL,
                       rust=listing({"gpus": [], "disks": [{"path": "/"}]}))
            stored = tables(l, ("nodes", "select node_id, hardware_json from nodes order by node_id"),
                            ("node_samples", "select node_id, metric, series, value from node_samples "
                                             "order by node_id, metric, series"))
            for row in stored["nodes"]:
                row["hardware_json"] = json.loads(row["hardware_json"])  # member order is difference 2
            steps.append(stored)
            # A clean heartbeat: both list the node again, alike.
            steps.append(l.call("POST", "/register", {"node_id": "bad", "hostname": "bad-host",
                                                      "hardware": good_hw}))
            steps.append(l.call("GET", "/nodes"))
            # Unparsable stored hardware (a hand-edited or legacy row).
            l.execute("update nodes set hardware_json = 'not json' where node_id = 'bad'")
            steps.append(l.call("GET", "/nodes"))
            mark_split(extra, steps, "C81 #19", release=C81_INTERNAL, rust=listing({}))
            return steps
        self.run_split(scenario)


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
        """Fixed release defect C79 #21: `/resolve/{p}?q` and
        `/api/ready/{p}?q` name `p` on Rust; the release names `p?q`."""
        profiles = {
            "chat": {"binary": "llama-server"}, "image": {"binary": "sd-server"},
            "stt": {"binary": "whisper-server"}, "tts": {"binary": "piper"},
            "voice": {"binary": "local", "local_service": "riko-voice"},
            "nodecl": {"binary": "local", "local_service": "missing"},
            "nolocal": {"binary": "local"}, "nobin": {},
        }

        def scenario(l, extra):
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
                         "/resolve/image-niku", "/resolve/lily?x=1", "/resolve/lily/extra?a=/b"):
                steps.append(l.call("GET", path))
                if path.endswith("lily?x=1"):
                    # C79 #21: the release resolves the alias "lily?x=1";
                    # Rust resolves lily, as without the query. (After a
                    # "/" the query was never part of the name.)
                    name = path[len("/resolve/"):]
                    mark_split(extra, steps, "C79 #21", release={
                        "status": 404, "headers": C79_JSON,
                        "body": {"error": "no running service for profile", "profile": name, "alias": name}},
                        rust=answer_of(steps[3]))
            health = {"lily": "/health", "image": "/sdapi/v1/options", "stt": "/", "tts": "/",
                      "voice": "/ready-test", "nodecl": "/health", "nolocal": "/health",
                      "nobin": "/health", "unknown": "/health"}
            for profile, path in health.items():
                workload.set(path, 503, "loading")
                steps.append(l.call("GET", f"/api/ready/{profile}"))
                workload.set(path, 200, "ok")
                steps.append(l.call("GET", f"/api/ready/{profile}"))
                workload.set(path, 404, "")
            ready = l.call("GET", "/api/ready/lily")
            steps.append(ready)
            steps.append(l.call("GET", "/api/ready/lily?x=1"))
            mark_split(extra, steps, "C79 #21", release={"status": 200, "headers": C79_JSON,
                                                         "body": {"ready": False, "phase": "no-service"}},
                       rust=answer_of(ready))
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
        self.run_split(scenario)


def write_tiny_gguf(path):
    """A minimal GGUF v3 header: llama, 32 layers, 32 heads (8 KV), 4096
    wide, plus a string array and a float to exercise the skip paths."""
    import struct

    def s(text):
        raw = text.encode()
        return struct.pack("<Q", len(raw)) + raw
    out = b"GGUF" + struct.pack("<I", 3) + struct.pack("<Q", 0) + struct.pack("<Q", 7)
    out += s("general.architecture") + struct.pack("<I", 8) + s("llama")
    for key, value in (("llama.block_count", 32), ("llama.attention.head_count", 32),
                       ("llama.attention.head_count_kv", 8), ("llama.embedding_length", 4096)):
        out += s(key) + struct.pack("<I", 4) + struct.pack("<I", value)
    out += s("tokenizer.ggml.tokens") + struct.pack("<I", 9) + struct.pack("<I", 8) + struct.pack("<Q", 2)
    out += s("a") + s("bc")
    out += s("llama.rope.freq_base") + struct.pack("<I", 6) + struct.pack("<f", 10000.0)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(out)


def catalog_entry(alias, path, size_mb, **extra):
    entry = {"alias": alias, "path": path, "size_mb": size_mb, "architecture": "llama",
             "n_layers": 32, "n_heads": 32, "n_kv_heads": 8, "embedding_length": 4096}
    entry.update(extra)
    return entry


def tables(l, *queries):
    out = {}
    with l.db() as db:
        for name, sql in queries:
            out[name] = [dict(r) for r in db.execute(sql)]
    return l.normalize(out)


def agent_logs(l, *fakes):
    return {"agent_requests": {f.name: l.normalize(f.log()) for f in fakes}}


def c85_error(status, error):
    """A JSON error answer (C85 #32 pins)."""
    return {"status": status, "headers": C79_JSON, "body": {"error": error}}


# C85 #32: the release's 204 (empty body) where Rust now refuses.
C85_NO_CONTENT = {"status": 204, "headers": {}, "body": None}
C85_EMPTY_PROFILE = c85_error(400, "profile name must not be empty")


class Profiles(Differential):
    PROFILE_ROWS = ("profiles", "select name, typeof(name) as t, profile_json, version, created_at, updated_at "
                                "from profiles order by name")

    def test_crud_validation_versioning_and_seeding(self):
        sharing = {"binary": "llama-server", "share_group": "grp",
                   "intent": {"context": 8192, "parallel_slots": 2}, "lora": ["/l/a.gguf"]}
        bad_profiles = [
            [1], 5, "text", True, {"profile": {"binary": "x"}},
            {"binary": "vllm"}, {"binary": 5}, {"intent": [1]}, {"intent": "x"}, {"extra_flags": "--jinja"},
            {"pin": 5}, {"pin": []}, {"pin": {"gpus": [0]}}, {"pin": {"node_id": "", "gpus": [0]}},
            {"pin": {"node_id": 5, "gpus": [0]}}, {"pin": {"node_id": "n"}}, {"pin": {"node_id": "n", "gpus": 0}},
            {"pin": {"node_id": "n", "gpus": [0, 256]}}, {"pin": {"node_id": "n", "gpus": [1.5]}},
            {"pin": {"node_id": "n", "gpus": [], "port": 80}}, {"pin": {"node_id": "n", "gpus": [], "port": "9000"}},
            {"vram_mb": -1}, {"vram_mb": 1.5}, {"vram_mb": "1"},
            {"binary": "sd-server", "share_group": "g"}, {"share_group": "Bad Group"}, {"share_group": 5},
            {"share_group": "g"}, {"share_group": "g", "intent": {"context": 10}},
            {"share_group": "g", "intent": {"context": 10, "parallel_slots": 0}},
            {"share_group": "g", "intent": {"context": 10, "parallel_slots": 1}, "extra_flags": ["-c", "5"]},
            {"share_group": "g", "intent": {"context": 10, "parallel_slots": 1}, "extra_flags": ["--lora"]},
            {"share_group": "g", "intent": {"context": 10, "parallel_slots": 1}, "lora": 5},
            {"share_group": "g", "intent": {"context": 10, "parallel_slots": 1}, "lora": [5]},
            {"share_group": "g", "intent": {"context": 10, "parallel_slots": 1}, "lora": "/a,b"},
            {"share_group": "g", "intent": {"context": 10, "parallel_slots": 1}, "lora": "/a",
             "extra_flags": ["--lora-scaled", "/a:0.5"]},
            {"share_group": "g", "intent": {"context": 10, "parallel_slots": 1},
             "extra_flags": ["--lora-scaled", "/a"]},
            {"binary": "local"}, {"binary": "local", "local_service": "Bad"},
            {"binary": "local", "local_service": "v", "extra_flags": ["x"]},
            {"binary": "local", "local_service": "v", "default_port": 80},
            {"binary": "local", "local_service": "v", "default_port": 9000.5},
        ]

        def scenario(l, extra):
            l.start()
            agent, stale = l.fake("agent"), l.fake("stale")
            agent.set("/services", 200, [{"id": "s", "profile": "busy", "alive": True, "port": 1},
                                         {"id": "s2", "profile": "busy", "alive": True, "port": 2},
                                         {"id": "s3", "profile": "idle", "alive": False, "port": 3}])
            stale.set("/services", 200, [{"id": "s", "profile": "idle", "alive": True, "port": 1}])
            steps = [l.call("POST", "/register", register_body("box", agent.url)),
                     l.call("POST", "/register", register_body("old", stale.url))]
            l.execute("update nodes set last_seen_at = datetime('now', '-300 seconds') where node_id = 'old'")
            plain = len(steps)
            for path in ("/api/profiles/chat-mahou", "/api/profiles/", "/api/profiles/ghost",
                         "/api/profiles/chat-mahou?x=1", "/api/profiles/chat-mahou/x"):
                steps.append(l.call("GET", path))
                if "?" in path:
                    # C79 #21: the release looks up "chat-mahou?x=1"; Rust
                    # answers as for chat-mahou.
                    mark_split(extra, steps, "C79 #21", release=c79_query("no such profile: chat-mahou?x=1"),
                               rust=answer_of(steps[plain]))
            for body in ("nope", "", "null", "[1]", "5", '{"name":"a"}', '{"profile":{}}',
                         '{"name":null,"profile":{}}', '{"name":"a","profile":null}'):
                steps.append(l.call("POST", "/api/profiles", body))
            for profile in bad_profiles:
                steps.append(l.call("POST", "/api/profiles", {"name": "bad", "profile": profile}))
            ordered = ('{"name":"zeta","profile":{"zz":1,"binary":"llama-server","intent":{"gpu_layers":99,'
                       '"context":4096,"flash_attention":true},"aa":[1.5,2.0,1e20,"x\\u00e9"],'
                       '"extra_flags":["--jinja"],"context":4096,"kv_type":"f16","n":null}}')
            for body in (ordered, ordered,
                         {"name": "share", "profile": sharing},
                         {"name": "voice", "profile": {"binary": "local", "local_service": "riko-voice",
                                                       "default_port": 18093}},
                         {"name": "pinned", "profile": {"binary": "llama-server", "pin": {
                             "node_id": "box", "gpus": [0, 1], "port": 18080}, "vram_mb": 0}},
                         {"name": "", "profile": {}},
                         {"name": 5, "profile": {"intent": {}}},
                         {"name": {"x": 1}, "profile": {}},
                         {"name": "busy", "profile": {"binary": "piper", "extra": {"b": 1, "a": 2}}},
                         {"name": "idle", "profile": {}}):
                steps.append(l.call("POST", "/api/profiles", body))
                if body == {"name": "", "profile": {}}:
                    # C85 #32: the release stores a profile named ""; Rust
                    # refuses the name. The release's row is then dropped
                    # so the later listings and tables still compare.
                    mark_split(extra, steps, "C85 #32",
                               release={"status": 201, "headers": C79_JSON, "body": {"name": "", "version": 1}},
                               rust=C85_EMPTY_PROFILE)
                    if l.engine == "hemlock":
                        l.execute("delete from profiles where name = ''")
            for path, body in (
                ("/api/profiles/", "{}"), ("/api/profiles/zeta", "nope"), ("/api/profiles/zeta", ""),
                ("/api/profiles/zeta", "null"), ("/api/profiles/zeta", "[1]"),
                ("/api/profiles/zeta", '{"profile":{"binary":"llama-server"}}'),
                ("/api/profiles/zeta", '{"binary":"vllm"}'),
                ("/api/profiles/ghost", '{"binary":"piper"}'),
                ("/api/profiles/zeta", '{"binary":"sd-server","intent":{},"b":2,"a":1}'),
                ("/api/profiles/zeta", '{"binary":"sd-server","intent":{"x":true},"a":1}'),
                ("/api/profiles/chat-mahou", '{"binary":"llama-server","intent":{"context":2048},'
                                             '"context":2048,"kv_type":"f16","model_alias":"edited"}'),
                ("/api/profiles/5", "{}"),
            ):
                steps.append(l.call("PUT", path, body))
            steps.append(l.call("GET", "/api/profiles/zeta"))
            steps.append(l.call("GET", "/api/profiles/5"))
            steps.append(l.call("GET", "/api/profiles"))
            for path in ("/api/profiles/", "/api/profiles/ghost", "/api/profiles/busy", "/api/profiles/idle",
                         "/api/profiles/idle", "/api/profiles/5"):
                steps.append(l.call("DELETE", path))
            steps.append(tables(l, self.PROFILE_ROWS))
            # Restart: seeding is insert-or-ignore, so edits and versions survive.
            l.stop()
            l.start()
            steps.append(l.call("GET", "/api/profiles/chat-mahou"))
            steps.append(tables(l, self.PROFILE_ROWS))
            steps.append(agent_logs(l, agent, stale))
            return steps
        self.run_split(scenario)

    def test_runtime_conversion_messages(self):
        """share_group validation embeds the runtime's i32()/f64() errors."""
        cases = [
            {"lora": [{"path": "/a", "scale": "x"}]}, {"lora": [{"path": "/a", "scale": True}]},
            {"lora": [{"path": "/a", "scale": "0.5"}]}, {"extra_flags": ["--lora-scaled", "/a:x"]},
            {"extra_flags": ["--lora-scaled", " /a : 0.5 "]},
            {"intent": {"context": 10, "parallel_slots": "abc"}}, {"intent": {"context": "1e3", "parallel_slots": 1}},
            {"intent": {"context": [1], "parallel_slots": 1}}, {"intent": {"context": 10.7, "parallel_slots": 2.9}},
            {"intent": {"context": 10, "parallel_slots": " 2 "}},
        ]

        def scenario(l, _):
            l.start()
            steps = []
            for index, case in enumerate(cases):
                profile = {"share_group": "g", "intent": {"context": 10, "parallel_slots": 1}}
                profile.update(case)
                steps.append(l.call("POST", "/api/profiles", {"name": f"p{index}", "profile": profile}))
            steps.append(tables(l, ("profiles", "select name, profile_json from profiles "
                                                "where name like 'p%' order by name")))
            return steps
        # The embedded runtime messages are this test's subject: text kept.
        self.run_both(scenario, compare_error_text=True)

    def test_delete_with_live_services_names_each_node_once(self):
        """Fixed release defect C84 #31 (rust-agent/DEVIATIONS.md;
        rust-cp/PARITY.md): a profile live twice on one node makes the
        release's 409 list that node twice ("box, box"); Rust lists each
        node once. Both keep the 409 and the profile."""
        def scenario(l, extra):
            l.start()
            a = l.fake("a")
            a.set("/services", 200, [{"id": "s1", "profile": "chat", "port": 18080, "alive": True},
                                     {"id": "s2", "profile": "chat", "port": 18081, "alive": True},
                                     {"id": "s3", "profile": "chat", "port": 18082, "alive": False}])
            steps = [l.call("POST", "/register", register_body("box", a.url)),
                     l.call("POST", "/api/profiles", {"name": "chat", "profile": {"binary": "llama-server"}}),
                     l.call("DELETE", "/api/profiles/chat")]
            mark_split(extra, steps, "C84 #31", release={
                "status": 409, "headers": C79_JSON,
                "body": {"error": "profile 'chat' has live services on: box, box. Stop them first."}},
                rust={"status": 409, "headers": C79_JSON,
                      "body": {"error": "profile 'chat' has live services on: box. Stop them first."}})
            steps.append(l.call("GET", "/api/profiles/chat"))
            return steps
        self.run_split(scenario)

    def test_aliases_and_collisions(self):
        def scenario(l, extra):
            l.start()
            steps = [l.call("GET", "/api/profile-aliases")]
            for body in ("", "nope", "[1]", "null", "{}", '{"alias_name":"lily"}',
                         '{"alias_name":"","target_profile":"chat-mahou"}',
                         '{"alias_name":"lily","target_profile":""}',
                         '{"alias_name":"lily","target_profile":"ghost"}',
                         '{"alias_name":"chat-mahou","target_profile":"chat-mahou"}',
                         '{"alias_name":"designer-cpu","target_profile":"chat-mahou"}',
                         '{"alias_name":"lily","target_profile":"chat-mahou"}',
                         '{"alias_name":"lily","target_profile":"image-niku"}',
                         '{"alias_name":"zed","target_profile":"embed-nomic"}',
                         '{"alias_name":5,"target_profile":"embed-nomic"}',
                         '{"alias_name":"x","target_profile":5}',
                         '{"alias_name":"x","target_profile":["a"]}'):
                steps.append(l.call("PUT", "/api/profile-aliases", body))
            steps.append(l.call("GET", "/api/profile-aliases"))
            steps.append(l.call("GET", "/resolve/lily"))
            # C85 #32: the release lets a profile take a name an alias
            # already uses (the alias then still wins resolution and can no
            # longer be re-pointed: 422 "shadows"); Rust refuses the
            # profile (409), so the alias stays re-pointable.
            steps.append(l.call("POST", "/api/profiles", {"name": "lily", "profile": {"binary": "piper"}}))
            mark_split(extra, steps, "C85 #32",
                       release={"status": 201, "headers": C79_JSON, "body": {"name": "lily", "version": 1}},
                       rust=c85_error(409, "'lily' is already an alias; delete the alias or pick another "
                                           "profile name"))
            steps.append(l.call("PUT", "/api/profile-aliases", {"alias_name": "lily",
                                                                "target_profile": "chat-mahou"}))
            mark_split(extra, steps, "C85 #32",
                       release=c85_error(422, "alias 'lily' shadows an existing profile name"),
                       rust={"status": 200, "headers": C79_JSON,
                             "body": {"alias_name": "lily", "target_profile": "chat-mahou"}})
            # C85 #32: the release deletes a target and leaves its aliases
            # ("5", "zed") dangling; Rust refuses (409 naming them).
            steps.append(l.call("DELETE", "/api/profiles/embed-nomic"))
            mark_split(extra, steps, "C85 #32", release=C85_NO_CONTENT,
                       rust=c85_error(409, "profile 'embed-nomic' is the target of aliases: 5, zed. "
                                           "Delete or re-point them first."))
            lily = {"alias_name": "lily", "created_at": "<ts>", "target_profile": "image-niku", "updated_at": "<ts>"}
            five = {"alias_name": "5", "created_at": "<ts>", "target_profile": "embed-nomic", "updated_at": "<ts>"}
            zed = dict(five, alias_name="zed")
            rust_lily = dict(lily, target_profile="chat-mahou")
            steps.append(l.call("GET", "/api/profile-aliases"))
            # C85 #32: the same aliases on both (dangling on the release);
            # Rust re-pointed lily at chat-mahou above.
            mark_split(extra, steps, "C85 #32",
                       release={"status": 200, "headers": C79_JSON, "body": [five, lily, zed]},
                       rust={"status": 200, "headers": C79_JSON, "body": [five, rust_lily, zed]})
            for path in ("/api/profile-aliases/", "/api/profile-aliases/ghost", "/api/profile-aliases/zed",
                         "/api/profile-aliases/5?x"):
                steps.append(l.call("DELETE", path))
                if path.endswith("/ghost"):
                    # C85 #32: the release answers 204 for a missing alias.
                    mark_split(extra, steps, "C85 #32", release=C85_NO_CONTENT,
                               rust=c85_error(404, "no such alias: ghost"))
            # C79 #21: both answer 204, but the release deletes the alias
            # "5?x" (none) and keeps "5"; Rust deletes "5". C85 #32: Rust
            # re-pointed lily at chat-mahou above.
            steps.append(l.call("GET", "/api/profile-aliases"))
            mark_split(extra, steps, "C79 #21",
                       release={"status": 200, "headers": C79_JSON, "body": [five, lily]},
                       rust={"status": 200, "headers": C79_JSON, "body": [rust_lily]})
            steps.append(tables(l, ("aliases", "select alias_name, typeof(alias_name) as t, target_profile, "
                                               "created_at, updated_at from profile_aliases order by alias_name")))
            mark_split(extra, steps, "C79 #21",
                       release={"value": {"aliases": [dict(five, t="text"), dict(lily, t="text")]}},
                       rust={"value": {"aliases": [dict(rust_lily, t="text")]}})
            return steps
        self.run_split(scenario)


# C85 #32: names a profile or alias write refuses, with the rule each breaks.
C85_CHARS = "must not contain '/', '?', '#' or control characters"
C85_INVALID = [
    ("", "must not be empty"), (" lead", "must not start or end with whitespace"),
    ("trail ", "must not start or end with whitespace"), ("tab\t", "must not start or end with whitespace"),
    ("a/b", C85_CHARS), ("a?b", C85_CHARS), ("a#b", C85_CHARS), ("c\u0001c", C85_CHARS),
    ("d\u007fd", C85_CHARS), ("x" * 129, "must be at most 128 characters"),
    ("\u00e9" * 129, "must be at most 128 characters"),
]


class Names(Differential):
    """Fixed release defect C85 #32 (rust-agent/DEVIATIONS.md;
    rust-cp/PARITY.md): v0.9.7 stores any profile or alias name, answers
    204 for a missing alias, deletes a profile out from under its aliases
    and lets a profile take an alias's name. Each such step pins both
    engines (the release's answer is recorded); rows already stored under
    now-invalid names read, resolve and delete the same on both."""

    def test_invalid_names_missing_alias_and_collisions(self):
        def scenario(l, extra):
            l.start()
            steps = [l.call("POST", "/api/profiles", {"name": "chat", "profile": {"binary": "piper"}})]
            # Through the path: the release finds no such profile.
            for path in ("/api/profiles/a/b", "/api/profiles/a/b?x=1"):
                steps.append(l.call("PUT", path, '{"binary":"piper"}'))
                # (C79 #21: the release takes the query as part of the name.)
                mark_split(extra, steps, "C85 #32", release=c85_error(404, f"no such profile: {path[14:]}"),
                           rust=c85_error(400, f"profile name {C85_CHARS}"))
            for name, why in C85_INVALID:
                steps.append(l.call("PUT", "/api/profile-aliases", {"alias_name": name, "target_profile": "chat"}))
                if name:  # "" keeps the release's "required" 400 on both
                    mark_split(extra, steps, "C85 #32", release={
                        "status": 200, "headers": C79_JSON, "body": {"alias_name": name, "target_profile": "chat"}},
                        rust=c85_error(400, f"alias name {why}"))
                steps.append(l.call("POST", "/api/profiles", {"name": name, "profile": {"binary": "piper"}}))
                mark_split(extra, steps, "C85 #32",
                           release={"status": 201, "headers": C79_JSON, "body": {"name": name, "version": 1}},
                           rust=c85_error(400, f"profile name {why}"))
            # Boundaries both accept: 128 characters, inner spaces.
            for name in ("\u00e9" * 128, "two words"):
                steps.append(l.call("POST", "/api/profiles", {"name": name, "profile": {"binary": "piper"}}))
            steps.append(l.call("DELETE", "/api/profile-aliases/ghost"))
            mark_split(extra, steps, "C85 #32", release=C85_NO_CONTENT, rust=c85_error(404, "no such alias: ghost"))
            for alias in ("zed", "lily"):
                steps.append(l.call("PUT", "/api/profile-aliases", {"alias_name": alias, "target_profile": "chat"}))
            # An alias may not take a profile's name: 422 on both.
            steps.append(l.call("PUT", "/api/profile-aliases", {"alias_name": "two words",
                                                                "target_profile": "chat"}))
            steps.append(l.call("POST", "/api/profiles", {"name": "lily", "profile": {"binary": "piper"}}))
            mark_split(extra, steps, "C85 #32",
                       release={"status": 201, "headers": C79_JSON, "body": {"name": "lily", "version": 1}},
                       rust=c85_error(409, "'lily' is already an alias; delete the alias or pick another "
                                           "profile name"))
            steps.append(l.call("DELETE", "/api/profiles/chat"))
            mark_split(extra, steps, "C85 #32", release=C85_NO_CONTENT,
                       rust=c85_error(409, "profile 'chat' is the target of aliases: lily, zed. "
                                           "Delete or re-point them first."))
            with l.db() as db:
                extra["profiles"] = [r[0] for r in db.execute("select name from profiles order by name")]
                extra["aliases"] = [tuple(r) for r in db.execute(
                    "select alias_name, target_profile from profile_aliases order by alias_name")]
            return steps
        _, extras = self.run_split(scenario)
        invalid = sorted(name for name, _ in C85_INVALID)
        # The release stored every invalid name (and lily) and dropped chat.
        release, rust = extras["hemlock"], extras["rust"]
        self.assertTrue(set(invalid) <= set(release["profiles"]), release["profiles"])
        self.assertIn("lily", release["profiles"])
        self.assertNotIn("chat", release["profiles"])
        self.assertEqual(sorted(a for a, _ in release["aliases"]),
                         sorted([n for n in invalid if n] + ["lily", "zed"]))
        # Rust stored none of them and kept chat with its aliases.
        self.assertFalse(set(invalid) & set(rust["profiles"]))
        self.assertTrue({"chat", "\u00e9" * 128, "two words"} <= set(rust["profiles"]))
        self.assertNotIn("lily", rust["profiles"])
        self.assertEqual(rust["aliases"], [("lily", "chat"), ("zed", "chat")])

    def test_legacy_invalid_rows_stay_readable_and_deletable(self):
        """Rows stored under now-invalid names (as a v0.9.7 CP may have):
        compared in full, both engines list, get, resolve and delete them."""
        def scenario(l, _):
            l.start()
            for name in ("leg/acy", "legacy ", "", "x#y"):
                l.execute("insert into profiles (name, profile_json, version, created_at, updated_at) "
                          "values (?, '{\"binary\":\"piper\"}', 1, 'x', 'x')", (name,))
            l.execute("insert into profile_aliases values ('old/alias', 'leg/acy', 'x', 'x')")
            l.execute("insert into profile_aliases values (' spaced', 'legacy ', 'x', 'x')")
            l.execute("insert into profile_aliases values ('fine', 'legacy ', 'x', 'x')")
            steps = [l.call("GET", "/api/profiles"), l.call("GET", "/api/profile-aliases"),
                     l.call("GET", "/api/profiles/leg/acy"),
                     l.call("GET", "/resolve/fine"),
                     l.call("DELETE", "/api/profile-aliases/old/alias"),
                     l.call("DELETE", "/api/profiles/leg/acy"),
                     l.call("GET", "/api/profiles/leg/acy"),
                     tables(l, ("profiles", "select name, version from profiles where name in "
                                            "('leg/acy', 'legacy ', '', 'x#y') order by name"),
                            ("aliases", "select alias_name, target_profile from profile_aliases "
                                        "order by alias_name"))]
            return steps
        self.run_both(scenario)


PORT_TAKEN = {18081, 18201, 18094}


def port_check(body):
    port = json.loads(body).get("port")
    return 200, {"port": port, "available": port not in PORT_TAKEN}


def shared_server(**overrides):
    entry = {"id": "shr", "profile": "shared:grp", "alive": True, "port": 18500,
             "model_path": "/models/m7.gguf", "gpus": [0],
             "shared": {"role": "server", "group": "grp", "key": "k1", "adapters": ["/l/a.gguf"],
                        "slots": 4, "ctx_per_slot": 8192, "slots_in_use": 1, "ctx_per_slot_in_use": 8192,
                        "context": 32768}}
    entry.update(overrides)
    return entry


def build_fleet(l, *, secret=None):
    """Two GPU nodes, a CPU node, a dead agent and a URL-less node, with
    catalogs, local declarations and a set of profiles for spawn/preview."""
    l.start(**({"WITCHGRID_SHARED_SECRET": secret} if secret else {}))
    headers = {"Authorization": f"Bearer {secret}"} if secret else None
    a, b, c = l.fake("a"), l.fake("b"), l.fake("c")
    # The "selfport" profile defaults to a's own port, so pick_port moves
    # on to the next one. bind(0) hands out even ports, so this odd port
    # never names another listener.
    l.names.setdefault(a.port + 1, "a+1")
    tiny = l.root / "models/tiny.gguf"
    write_tiny_gguf(tiny)
    for fake in (a, b, c):
        fake.answer("/port_check", port_check)
        fake.set("/services", 200, {"id": "svc-new", "state": "starting"}, method="POST")
    a.set("/services", 200, [{"id": "s1", "profile": "x", "port": 18080, "alive": True}, shared_server()],
          method="GET")
    b.set("/services", 200, [], method="GET")
    c.set("/services", 200, [{"id": "s9", "profile": "y", "port": 18300, "alive": True}], method="GET")
    dead = available_port()
    l.names[dead] = "dead"
    steps = [
        l.call("POST", "/register", register_body(
            "gpu1", a.url,
            hardware={"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000},
                               {"index": 1, "total_mb": 16000, "free_mb": 12000}], "ram_free_mb": 64000},
            models=[catalog_entry("m7", "/models/m7.gguf", 5000), catalog_entry("mid", "/models/mid.gguf", 25000),
                    catalog_entry("big", "/models/big.gguf", 90000),
                    {"alias": "bare", "path": "/models/bare.gguf", "size_mb": 10}],
            local_services=[{"name": "voice", "port": 18093, "vram_mb": 2048},
                            {"name": "cpuvoice", "port": 18094},
                            {"name": "hugevoice", "port": 18095, "vram_mb": 900000}]), headers),
        l.call("POST", "/register", register_body(
            "gpu2", b.url, hardware={"gpus": [{"index": 0, "total_mb": 12000, "free_mb": 8000}],
                                     "ram_free_mb": 1000},
            models=[catalog_entry("m7", "/srv/m7.gguf", 5000)],
            local_services=[{"name": "voice", "port": 18093, "vram_mb": 2048}]), headers),
        l.call("POST", "/register", register_body(
            "cpu", c.url, hardware={"ram_free_mb": 32000},
            models=[catalog_entry("m7", "/cpu/m7.gguf", 5000)]), headers),
        l.call("POST", "/register", register_body("dead", f"http://127.0.0.1:{dead}"), headers),
        l.call("POST", "/register", register_body("nourl", None), headers),
    ]
    order_registrations(l, "cpu", "gpu2", "gpu1", "dead", "nourl")
    base = {"binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99, "kv_cache_k": "q8_0"},
            "extra_flags": [], "context": 8192, "kv_type": "q8_0", "default_port": 18080, "model_alias": "m7"}
    profiles = {
        "chat": base,
        "cpuchat": dict(base, intent={"context": 4096, "gpu_layers": 0}, kv_type="f16", default_port=18200),
        "nointent": {"binary": "llama-server", "context": 2048, "kv_type": "f16", "default_port": 18210,
                     "model_alias": "m7"},
        "devcpu": dict(base, default_device="cpu"),
        "devweird": dict(base, intent={"context": 8192}, default_device="tpu"),
        "pinned": dict(base, pin={"node_id": "gpu2", "gpus": [0], "port": 19000}),
        "pinned-noport": dict(base, pin={"node_id": "gpu1", "gpus": [1]}),
        "pinned-ghost": dict(base, pin={"node_id": "ghost", "gpus": [0]}),
        "pinned-dead": dict(base, pin={"node_id": "dead", "gpus": []}),
        "huge": dict(base, model_alias="big"),
        "split": dict(base, model_alias="mid"),
        "bare": dict(base, model_alias="bare"),
        "noalias": {"binary": "llama-server", "intent": {"gpu_layers": 99}, "context": 4096, "kv_type": "f16",
                    "default_port": 18300},
        "dflt": {"binary": "llama-server", "intent": {"gpu_layers": 99}, "context": 4096, "kv_type": "f16",
                 "default_port": 18300, "default_model": "/fixed/missing.gguf"},
        "gguf": {"binary": "llama-server", "intent": {"gpu_layers": 99}, "context": 8192, "kv_type": "q8_0",
                 "default_port": 18300, "default_model": str(tiny)},
        "gguf-huge": {"binary": "llama-server", "intent": {"gpu_layers": 99}, "context": 100000000,
                      "kv_type": "f16", "default_port": 18300, "default_model": str(tiny)},
        "gguf-cpu": {"binary": "llama-server", "intent": {"gpu_layers": 0}, "context": 8192, "kv_type": "q8_0",
                     "default_port": 18300, "default_model": str(tiny)},
        "selfport": dict(base, default_port=a.port),
        "local-voice": {"binary": "local", "local_service": "voice"},
        "local-cpu": {"binary": "local", "local_service": "cpuvoice", "default_port": 18201},
        "local-huge": {"binary": "local", "local_service": "hugevoice"},
        "local-missing": {"binary": "local", "local_service": "nothere"},
        "shared-a": {"binary": "llama-server", "share_group": "grp", "lora": "/l/a.gguf",
                     "intent": {"context": 8192, "parallel_slots": 1}, "context": 8192, "kv_type": "f16",
                     "default_port": 18400, "model_alias": "m7"},
        "shared-b": {"binary": "llama-server", "share_group": "grp", "lora": ["/l/b.gguf"],
                     "intent": {"context": 16384, "parallel_slots": 2}, "context": 16384, "kv_type": "f16",
                     "default_port": 18400, "model_alias": "m7"},
        "shared-big": {"binary": "llama-server", "share_group": "grp", "lora": "/l/c.gguf", "lora_mb": 50000,
                       "intent": {"context": 8192, "parallel_slots": 1}, "context": 8192, "kv_type": "f16",
                       "default_port": 18400, "model_alias": "m7"},
        "shared-other": {"binary": "llama-server", "share_group": "other", "lora": "/l/a.gguf",
                         "intent": {"context": 8192, "parallel_slots": 1}, "context": 8192, "kv_type": "f16",
                         "default_port": 18400, "model_alias": "m7"},
        "shared-pinned": {"binary": "llama-server", "share_group": "grp", "lora": "/l/a.gguf",
                          "intent": {"context": 8192, "parallel_slots": 1}, "context": 8192, "kv_type": "f16",
                          "default_port": 18400, "model_alias": "m7", "pin": {"node_id": "gpu1", "gpus": [1]}},
    }
    for name, profile in profiles.items():
        steps.append(l.call("POST", "/api/profiles", {"name": name, "profile": profile}, headers))
    return steps, (a, b, c), headers


class Spawn(Differential):
    def spawn_all(self, l, bodies, headers):
        return [l.call("POST", "/services", body, headers) for body in bodies]

    def spawn_all_split(self, l, extra, steps, bodies, headers, splits, fakes=(), captured=()):
        """spawn_all onto `steps`, marking each body found in `splits`
        (C82_*: body, defect, release step, Rust step) with mark_split. The
        agent requests of each body in `captured` go to
        extra["c82 agent"][<body as JSON>] instead of the agent log step
        (agent_logs_without)."""
        for body in bodies:
            seen = {f.name: len(f.log()) for f in fakes}
            steps.append(l.call("POST", "/services", body, headers))
            if body in captured:
                logs = {f.name: f.log() for f in fakes}
                extra.setdefault("c82 agent", {})[json.dumps(body, sort_keys=True)] = {
                    name: l.normalize(log[seen[name]:]) for name, log in logs.items()}
                extra.setdefault("c82 cuts", []).append(
                    {name: (seen[name], len(log)) for name, log in logs.items()})
            for split_body, defect, release, rust in splits:
                if body == split_body:
                    mark_split(extra, steps, defect, release=release, rust=rust)

    def test_validation_catalog_capacity_and_ports(self):
        bodies = [
            "nope", "", "[1]", "null", {}, {"profile": None}, {"profile": "ghost"}, {"profile": 5},
            {"profile": "chat", "device": "tpu"}, {"profile": "chat", "device": 7},
            {"profile": "chat"},
            {"profile": "chat", "device": ""},
            {"profile": "chat", "node_id": "gpu2"},
            {"profile": "chat", "gpus": [1]},
            {"profile": "chat", "port": 21000},
            {"profile": "chat", "node_id": "gpu2", "gpus": [0]},
            {"profile": "chat", "node_id": "gpu2", "gpus": [0], "model": "/x.gguf", "port": 19999,
             "tensor_split": [3, 1], "extra": "ignored"},
            {"profile": "chat", "node_id": "ghost", "gpus": [0]},
            {"profile": "dflt", "node_id": "ghost", "gpus": [0]},
            {"profile": "dflt", "node_id": "nourl", "gpus": [0]},
            {"profile": "chat", "node_id": "cpu", "gpus": []},
            {"profile": "huge"},
            {"profile": "split"},
            {"profile": "noalias"},
            {"profile": "selfport"},
        ]

        def scenario(l, extra):
            steps, fakes, headers = build_fleet(l, secret=SECRET)
            # C82 #23 (`huge`), #25 (explicit CPU node), C83 #26 (node_id or
            # gpus alone, unknown explicit node): pinned per engine. The agent
            # requests of C83_VALIDATION_CAPTURED are checked by
            # assert_explicit_spawns_reach_the_agent_c83.
            self.spawn_all_split(l, extra, steps, bodies, headers, C82_VALIDATION + C83_VALIDATION,
                                 fakes=fakes, captured=C83_VALIDATION_CAPTURED)
            steps.append(agent_logs_without(l, fakes, extra.get("c82 cuts", [])))
            # C78 #24: `bare` (a catalog row with only alias/path/size_mb).
            seen = {f.name: len(f.log()) for f in fakes}
            for body, rust_body in C78_BARE_SPAWNS:
                steps.append(l.call("POST", "/services", body, headers))
                mark_split(extra, steps, "C78 #24", release=C78_INTERNAL,
                           rust={"status": 200, "headers": {"content-type": "application/json"}, "body": rust_body})
            extra["c78 agent"] = {f.name: l.normalize(f.log()[seen[f.name]:]) for f in fakes}
            return steps
        _, extras = self.run_split(scenario)
        assert_bare_spawns_reach_the_agent_c78(self, extras)
        assert_explicit_spawns_reach_the_agent_c83(self, extras, C83_VALIDATION_SENT)

    def test_pins_and_devices(self):
        bodies = [
            {"profile": "cpuchat"}, {"profile": "cpuchat", "device": "gpu"}, {"profile": "chat", "device": "cpu"},
            {"profile": "chat", "device": "auto"}, {"profile": "nointent", "device": "cpu"},
            {"profile": "nointent", "device": "gpu"}, {"profile": "nointent"},
            {"profile": "devcpu"}, {"profile": "devcpu", "device": "gpu"}, {"profile": "devweird"},
            {"profile": "pinned"}, {"profile": "pinned", "port": 19500},
            {"profile": "pinned", "ignore_pin": True}, {"profile": "pinned", "ignore_pin": "yes"},
            {"profile": "pinned", "node_id": "gpu1", "gpus": [1]}, {"profile": "pinned", "gpus": [1]},
            {"profile": "pinned", "device": "cpu"},
            {"profile": "pinned-noport"},
            {"profile": "pinned-ghost"}, {"profile": "pinned-ghost", "ignore_pin": True},
            {"profile": "pinned-dead"},
        ]

        def scenario(l, extra):
            steps, fakes, headers = build_fleet(l)
            # C82 #25 (C82_PINS): replies pinned per engine; the agent
            # requests of `devweird` and forced-CPU `pinned` are captured and
            # checked by assert_pins_and_devices_reach_the_agent_c82.
            # C83 #26: a lone `gpus` is a 400; an explicit spawn without a
            # port gets a picked one (C83_PINS, C83_PINS_SENT).
            self.spawn_all_split(l, extra, steps, bodies[:-1], headers, C82_PINS + C83_PINS, fakes=fakes,
                                 captured=C82_PINS_CAPTURED + list(C83_PINS_SENT_BODIES))
            # A pinned node that is live but whose agent is down: 502.
            l.execute("update nodes set last_seen_at = datetime('now') where node_id = 'dead'")
            steps += self.spawn_all(l, bodies[-1:], headers)
            l.execute("update nodes set state = 'draining' where node_id = 'gpu2'")
            steps += self.spawn_all(l, [{"profile": "pinned"}, {"profile": "chat"}], headers)
            steps.append(agent_logs_without(l, fakes, extra.get("c82 cuts", [])))
            return steps
        _, extras = self.run_split(scenario)
        assert_pins_and_devices_reach_the_agent_c82(self, extras)
        assert_explicit_spawns_reach_the_agent_c83(self, extras, C83_PINS_SENT)

    def test_path_local_and_shared_placement(self):
        bodies = [
            {"profile": "dflt"}, {"profile": "gguf"}, {"profile": "gguf-cpu"}, {"profile": "gguf-huge"},
            {"profile": "gguf", "model": "/nonexistent/model.gguf"},
            {"profile": "local-voice"}, {"profile": "local-voice", "device": "cpu"},
            {"profile": "local-voice", "model": "/ignored.gguf", "port": 20001},
            {"profile": "local-voice", "node_id": "gpu2", "gpus": [0]},
            {"profile": "local-voice", "node_id": "gpu1", "gpus": []},
            {"profile": "local-cpu"}, {"profile": "local-cpu", "node_id": "gpu1", "gpus": []},
            {"profile": "local-huge"}, {"profile": "local-missing"},
            {"profile": "local-missing", "node_id": "gpu1", "gpus": [0]},
            {"profile": "shared-a"}, {"profile": "shared-b"}, {"profile": "shared-big"},
            {"profile": "shared-other"}, {"profile": "shared-pinned"},
            {"profile": "shared-a", "model": "/models/m7.gguf"},
            {"profile": "shared-a", "model": "/other.gguf"},
        ]

        def scenario(l, extra):
            steps, fakes, headers = build_fleet(l)
            steps += self.spawn_all(l, [dict(b, model=str(l.root / "models/tiny.gguf"))
                                        for b in ({"profile": "chat"}, {"profile": "noalias"})], headers)
            # C82 #25: shared-* profiles have no gpu_layers (C82_SHARED).
            # C83 #26: explicit local placement checks the node's
            # declarations and picks a port; #27: a pinned sharing profile
            # looks for a join on its pin (C83_LOCAL, C83_LOCAL_SENT).
            self.spawn_all_split(l, extra, steps, bodies, headers, C82_SHARED + C83_LOCAL, fakes=fakes,
                                 captured=list(C83_LOCAL_SENT_BODIES))
            steps.append(agent_logs_without(l, fakes, extra.get("c82 cuts", [])))
            return steps
        _, extras = self.run_split(scenario)
        assert_explicit_spawns_reach_the_agent_c83(self, extras, C83_LOCAL_SENT)

    def test_agent_replies_are_tagged_or_passed_through(self):
        """Object replies are tagged and non-2xx replies passed through, as
        in v0.9.7. Fixed release defect C78 #28 (rust-agent/DEVIATIONS.md;
        rust-cp/PARITY.md): a 2xx reply that is not a JSON object is a 502
        naming the agent's protocol error on Rust; the release calls the
        agent unreachable or tags the value by Hemlock's indexing rules.
        Those steps are pinned per engine (C78_SPAWN_REPLIES). Fixed release
        defect C80 #22: a text/plain refusal is application/json on the
        release and keeps its type on Rust (pinned per engine)."""
        def scenario(l, extra):
            steps, (a, b, c), headers = build_fleet(l, secret=SECRET)
            # C83 #26: with a port, so both engines send the same request
            # (without one Rust picks a free port; v0.9.7 sends null).
            body = {"profile": "chat", "node_id": "gpu2", "gpus": [0], "port": 18080}
            for status, reply in ((200, {"b": 1, "node_id": "spoof", "a": [2]}), (201, {"id": "x"}),
                                  (409, {"error": "port busy"}), (500, "plain text")):
                b.set("/services", status, reply, method="POST")
                steps.append(l.call("POST", "/services", body, headers))
            # C80 #22: a plain-text refusal keeps its type on Rust; the
            # release labels it application/json (the agent above said JSON).
            b.set("/services", 500, "plain text", method="POST", content_type=LOG_TYPE)
            steps.append(l.call("POST", "/services", body, headers))
            mark_split(extra, steps, "C80 #22", release={"status": 500, "headers": C79_JSON, "body": "plain text"},
                       rust={"status": 500, "headers": C80_LOG, "body": "plain text"})
            for status, reply, release_status, release_body, what in C78_SPAWN_REPLIES:
                b.set("/services", status, reply, method="POST")
                steps.append(l.call("POST", "/services", body, headers))
                mark_split(extra, steps, "C78 #28", release={
                    "status": release_status, "headers": {"content-type": "application/json"},
                    "body": release_body}, rust={
                        "status": 502, "headers": {"content-type": "application/json"},
                        "body": {"error": f"agent on node gpu2 accepted the spawn (HTTP {status}) but its reply is "
                                          f"not a JSON object (got {what}); the service may be running: "
                                          f"check GET /services",
                                 "node_id": "gpu2", "port": 18080, "agent_status": status}})
            steps.append(l.call("POST", "/services", {"profile": "dflt", "node_id": "dead", "gpus": [0]},
                                headers))
            steps.append(l.call("POST", "/services", {"profile": "chat"}))
            steps.append(agent_logs(l, a, b, c))
            return steps
        self.run_split(scenario)


# C78 (#24): spawns of `bare` (build_fleet's catalog row with only
# alias/path/size_mb on gpu1) and Rust's answer; the release 500s on each.
C78_INTERNAL = {"status": 500, "headers": {"content-type": "application/json"}, "body": {"error": "internal"}}
C78_BARE_SPAWNS = [
    ({"profile": "bare"},
     {"id": "svc-new", "state": "starting", "node_id": "gpu1", "placed_by": "cp", "gpus": [0], "device": "gpu"}),
    ({"profile": "bare", "device": "cpu"},
     {"id": "svc-new", "state": "starting", "node_id": "gpu1", "placed_by": "cp", "gpus": [], "device": "cpu"}),
]


# C78 (#28): 2xx spawn replies that are not a JSON object: (agent status,
# reply, the release's status and normalized body, what Rust names).
C78_SPAWN_REPLIES = [
    (200, "not json", 502, {"error": "agent unreachable: <transport error>"}, "invalid JSON"),
    (200, "[1]", 200, ["gpu"], "a JSON array"),
    (200, "[]", 200, ["gpu"], "a JSON array"),
    (200, "[1,2]", 200, ["gpu", 2], "a JSON array"),
    (200, "5", 200, 5, "a JSON number"),
    (200, "true", 200, True, "a JSON boolean"),
    (200, "null", 200, None, "JSON null"),
    (204, "", 502, {"error": "agent unreachable: <transport error>"}, "an empty body"),
    (202, '"str"', 502, {"error": "agent unreachable: <transport error>"}, "a JSON string"),
]


def c82_spawned(node, gpus, device, placed_by="cp"):
    """A tagged spawn reply of build_fleet's fake agents."""
    return {"status": 200, "headers": C79_JSON,
            "body": {"id": "svc-new", "state": "starting", "node_id": node, "placed_by": placed_by,
                     "gpus": gpus, "device": device}}


def c82_error(status, error):
    return {"status": status, "headers": C79_JSON, "body": {"error": error}}


# C82 (#23, #25): spawns where Rust fixes the release: (body, defect,
# release step, Rust step). #25: the reply's `device` follows the `gpus`
# sent (the release reads intent.gpu_layers alone); a forced `device: cpu`
# sends `gpus: []`; an unknown stored default_device is a 400. #23: a
# catalog alias no GPU can hold is a 503, not `400 no model resolved`.
C82_DEVWEIRD = ("profile devweird has an invalid default_device 'tpu' (expected auto|cpu|gpu); "
                "fix it with PUT /api/profiles/devweird or pass device in the request")
C82_VALIDATION = [
    ({"profile": "chat", "node_id": "cpu", "gpus": []}, "C82 #25",
     c82_spawned("cpu", [], "gpu"), c82_spawned("cpu", [], "cpu")),
    ({"profile": "huge"}, "C82 #23",
     c82_error(400, "no model resolved for huge (request had no model, profile has no model_alias in "
                    "catalog, and no default_model)"),
     c82_error(503, "no GPU has enough free VRAM for huge + this model at context 8192")),
]
C82_PINS = [
    ({"profile": "nointent"}, "C82 #25", c82_spawned("gpu1", [0], "cpu"), c82_spawned("gpu1", [0], "gpu")),
    ({"profile": "devweird"}, "C82 #25", c82_spawned("gpu1", [0], "gpu"), c82_error(400, C82_DEVWEIRD)),
    ({"profile": "pinned", "device": "cpu"}, "C82 #25",
     c82_spawned("gpu2", [0], "cpu", "pin"), c82_spawned("gpu2", [], "cpu", "pin")),
]
C82_PINS_CAPTURED = [{"profile": "devweird"}, {"profile": "pinned", "device": "cpu"}]
C82_SHARED = [
    (body, "C82 #25", c82_spawned("gpu1", gpus, "cpu", placed_by), c82_spawned("gpu1", gpus, "gpu", placed_by))
    for body, gpus, placed_by in (
        ({"profile": "shared-a"}, [0], "cp"), ({"profile": "shared-b"}, [0], "cp"),
        ({"profile": "shared-big"}, [0], "cp"), ({"profile": "shared-other"}, [0], "cp"),
        ({"profile": "shared-pinned"}, [1], "pin"), ({"profile": "shared-a", "model": "/models/m7.gguf"}, [0], "cp"))
]


# C83 (#26, #27): spawns where Rust fixes the release: (body, defect,
# release step, Rust step). A lone `gpus` is a 400 (the release ignores it);
# `node_id` alone places on that node (the release ignores it); an explicit
# spawn on an unknown node is the 404 `no agent` (the release's 400 first);
# an explicit local spawn on a node that does not declare the service is a
# 400 (the release sends it).
C83_GPUS_ALONE = ("gpus requires node_id: pass node_id with gpus to place explicitly, node_id alone to place "
                  "on that node, or neither")
C83_VALIDATION = [
    ({"profile": "chat", "node_id": "gpu2"}, "C83 #26", c82_spawned("gpu1", [0], "gpu"),
     c82_spawned("gpu2", [0], "gpu")),
    ({"profile": "chat", "gpus": [1]}, "C83 #26", c82_spawned("gpu1", [0], "gpu"), c82_error(400, C83_GPUS_ALONE)),
    ({"profile": "chat", "node_id": "ghost", "gpus": [0]}, "C83 #26",
     c82_error(400, "no model resolved for chat on node ghost (request had no model, profile's model_alias isn't "
                    "in that node's catalog, and no default_model)"),
     c82_error(404, "no agent for node_id: ghost")),
]
C83_PINS = [
    ({"profile": "pinned", "gpus": [1]}, "C83 #26", c82_spawned("gpu1", [0], "gpu"), c82_error(400, C83_GPUS_ALONE)),
]
C83_LOCAL = [
    ({"profile": "local-missing", "node_id": "gpu1", "gpus": [0]}, "C83 #26", c82_spawned("gpu1", [0], "gpu"),
     c82_error(400, "node gpu1 does not declare local service 'nothere' (add nothere.json to its "
                    "WITCHGRID_LOCAL_SERVICES dir, or omit node_id/gpus to place it)")),
]
# The POST /services each captured body makes, per engine: (fake, gpus,
# port) — the release forwards `port: null` for explicit spawns, Rust a
# probed port; the release places a lone node_id/gpus anywhere.
C83_VALIDATION_SENT = {
    json.dumps(body, sort_keys=True): sent for body, sent in (
        ({"profile": "chat", "node_id": "gpu2"}, ([("a", [0], 18082)], [("b", [0], 18080)])),
        ({"profile": "chat", "gpus": [1]}, ([("a", [0], 18082)], [])),
        ({"profile": "chat", "node_id": "gpu2", "gpus": [0]}, ([("b", [0], None)], [("b", [0], 18080)])),
        ({"profile": "chat", "node_id": "cpu", "gpus": []}, ([("c", [], None)], [("c", [], 18080)])),
    )}
C83_VALIDATION_CAPTURED = [json.loads(k) for k in C83_VALIDATION_SENT]
C83_PINS_SENT = {
    json.dumps(body, sort_keys=True): sent for body, sent in (
        ({"profile": "pinned", "node_id": "gpu1", "gpus": [1]}, ([("a", [1], None)], [("a", [1], 18082)])),
        ({"profile": "pinned", "gpus": [1]}, ([("a", [0], 18082)], [])),
    )}
C83_PINS_SENT_BODIES = [json.loads(k) for k in C83_PINS_SENT]
C83_LOCAL_SENT = {
    json.dumps(body, sort_keys=True): sent for body, sent in (
        ({"profile": "local-voice", "node_id": "gpu2", "gpus": [0]}, ([("b", [0], 18093)], [("b", [0], 18093)])),
        ({"profile": "local-voice", "node_id": "gpu1", "gpus": []}, ([("a", [], 18093)], [("a", [], 18093)])),
        ({"profile": "local-cpu", "node_id": "gpu1", "gpus": []}, ([("a", [], 18201)], [("a", [], 18202)])),
        ({"profile": "local-missing", "node_id": "gpu1", "gpus": [0]}, ([("a", [0], None)], [])),
        # #27: both spawn shared-pinned new on its pin (gpu1's shared
        # server is on GPU 0); only Rust looks for a join there first.
        ({"profile": "shared-pinned"}, ([("a", [1], None)], [("a", [1], None)])),
    )}
C83_LOCAL_SENT_BODIES = [json.loads(k) for k in C83_LOCAL_SENT]


def assert_explicit_spawns_reach_the_agent_c83(test, extras, expected):
    """C83 (#26, #27): the POST /services each captured body sent, per
    engine, as `expected` ({body JSON: (release, Rust)}, each a list of
    (fake, gpus, port)). A Rust explicit spawn probes the port it sends
    (POST /port_check on that agent first)."""
    for engine, side in (("hemlock", 0), ("rust", 1)):
        got = extras[engine]["c82 agent"]
        for key, want in expected.items():
            sent = [(name, r["body"]["gpus"], r["body"]["port"]) for name, log in sorted(got[key].items())
                    for r in log if (r["method"], r["path"]) == ("POST", "/services")]
            test.assertEqual(sent, want[side], f"{engine} {key}")
            if engine == "rust":
                for name, _, port in sent:
                    if port is not None:
                        test.assertIn(("POST", "/port_check"),
                                      [(r["method"], r["path"]) for r in got[key][name]], key)


def agent_logs_without(l, fakes, cuts):
    """agent_logs, leaving out the requests of each `cuts` entry ({fake name:
    (start, end)} indices into its log, from Spawn.spawn_all_split)."""
    out = {}
    for f in fakes:
        log = f.log()
        drop = set()
        for cut in cuts:
            drop.update(range(*cut[f.name]))
        out[f.name] = l.normalize([r for i, r in enumerate(log) if i not in drop])
    return {"agent_requests": out}


def assert_pins_and_devices_reach_the_agent_c82(test, extras):
    """C82 (#25): the agent requests of Spawn.test_pins_and_devices' captured
    spawns. `devweird` (stored default_device "tpu"): the release spawns it
    on gpu1 (`a`) as a GPU profile (gpu_layers 99, gpus [0]); Rust asks no
    agent anything. Forced-CPU `pinned`: both engines send gpu2 (`b`) one
    POST /services with gpu_layers 0; the release sends the pinned
    gpus [0], Rust gpus [] and nothing else differs."""
    release, rust = extras["hemlock"]["c82 agent"], extras["rust"]["c82 agent"]
    weird, pinned = (json.dumps(b, sort_keys=True) for b in C82_PINS_CAPTURED)
    test.assertEqual(rust[weird], {"a": [], "b": [], "c": []})
    test.assertEqual((release[weird]["b"], release[weird]["c"]), ([], []))
    spawns = [r["body"] for r in release[weird]["a"] if (r["method"], r["path"]) == ("POST", "/services")]
    test.assertEqual([(s["profile_name"], s["gpus"], s["profile"]["intent"]["gpu_layers"]) for s in spawns],
                     [("devweird", [0], 99)])
    for engine, gpus in (("hemlock", [0]), ("rust", [])):
        got = (release if engine == "hemlock" else rust)[pinned]
        test.assertEqual((got["a"], got["c"]), ([], []), engine)
        test.assertEqual([(r["method"], r["path"]) for r in got["b"]], [("POST", "/services")], engine)
        body = got["b"][0]["body"]
        test.assertEqual((body["profile_name"], body["gpus"], body["profile"]["intent"]["gpu_layers"],
                          body["port"], body["tensor_split"]), ("pinned", gpus, 0, 19000, None), engine)
    test.assertEqual(dict(release[pinned]["b"][0]["body"], gpus=[]), rust[pinned]["b"][0]["body"])


def assert_bare_spawns_reach_the_agent_c78(test, extras):
    """C78 (#24): only Rust asks gpu1's agent (`a`) to spawn `bare`, once per
    C78_BARE_SPAWNS entry, after its usual port probing; no other agent is
    asked anything."""
    release, rust = extras["hemlock"]["c78 agent"], extras["rust"]["c78 agent"]
    test.assertEqual(release, {"a": [], "b": [], "c": []})
    test.assertEqual((rust["b"], rust["c"]), ([], []))
    spawns = [r["body"] for r in rust["a"] if (r["method"], r["path"]) == ("POST", "/services")]
    test.assertEqual([(s["profile_name"], s["model"], s["gpus"]) for s in spawns],
                     [("bare", "/models/bare.gguf", [0]), ("bare", "/models/bare.gguf", [])])
    test.assertEqual({(r["method"], r["path"]) for r in rust["a"]},
                     {("GET", "/services"), ("POST", "/port_check"), ("POST", "/services")})


# C84 (#33): what the release answers a placement preview of these
# profiles (Preview.test_placement_preview_matrix); Rust's answers are
# c84_preview's, and `lily` (an alias of `chat`) previews as `chat` does.
C84_ONLY_CATALOG = {"status": 200, "headers": C79_JSON, "body": {
    "ok": False, "reason": "profile has no model_alias; placement preview only covers the catalog path. "
                           "Spawn will fall back to default_model resolution."}}
C84_PREVIEWS = {
    "noalias": C84_ONLY_CATALOG, "dflt": C84_ONLY_CATALOG, "gguf": C84_ONLY_CATALOG,
    "lily": {"status": 404, "headers": C79_JSON, "body": {"ok": False, "reason": "no profile named lily"}},
}


def c84_preview(name):
    """Rust's preview of the build_fleet default_model profiles (C84 #33):
    the placement POST /services would make, or its refusal as ok:false."""
    body = {
        "noalias": {"ok": False, "reason": "no model resolved for noalias (profile has no model_alias and "
                                           "no default_model)"},
        "dflt": {"ok": False, "reason": (
            "CP cannot read model file at '/fixed/missing.gguf'. This usually means the path exists on the "
            "agent's box but not on CP's box. Until agent-side model introspection lands, either (a) make "
            "the model accessible at the same path on CP's box (NFS / bind mount / scp), or (b) pin "
            "placement explicitly with node_id + gpus + port and skip auto-placement.")},
        # The tiny GGUF's weights + KV cache at 8192 q8_0, on the first
        # registered node with room (gpu2's 8000 MB card), as spawn picks.
        "gguf": {"cpu_only": False, "est_mb": 1600.0003118515015, "free_mb_on_picked_gpus": 8000,
                 "gpu_indices": [0], "model_path": "<root>/models/tiny.gguf", "node_id": "gpu2", "ok": True},
    }[name]
    return {"status": 200, "headers": C79_JSON, "body": body}


class Preview(Differential):
    def test_placement_preview_matrix(self):
        bodies = [
            "", "nope", "[1]", "{}", {"profile_name": ""}, {"profile_name": "ghost"},
            {"profile_name": "chat", "device": "tpu"},
            {"profile_name": "chat"}, {"profile_name": "chat", "device": "cpu"}, {"profile_name": "cpuchat"},
            {"profile_name": "cpuchat", "device": "gpu"}, {"profile_name": "devcpu"},
            {"profile_name": "devweird"}, {"profile_name": "pinned"}, {"profile_name": "pinned-ghost"},
            {"profile_name": "huge"}, {"profile_name": "split"}, {"profile_name": "noalias"},
            {"profile_name": "dflt"}, {"profile_name": "gguf"}, {"profile_name": "shared-a"},
            {"profile_name": "local-voice"}, {"profile_name": "local-voice", "device": "cpu"},
            {"profile_name": "local-cpu"}, {"profile_name": "local-huge"}, {"profile_name": "local-missing"},
            {"profile_name": "chat-mahou"}, {"profile_name": "image-niku"}, {"profile_name": "lily"},
            {"profile": "chat"},
        ]
        # C78 #24 (rust-agent/DEVIATIONS.md; rust-cp/PARITY.md): `bare` has
        # only alias/path/size_mb. The release 500s; Rust sizes it by its
        # weights (10 + 1024 MB overhead). Pinned per engine.
        bare = {"est_mb": 1034, "model_path": "/models/bare.gguf", "node_id": "gpu1", "ok": True}
        bare_previews = [
            ({"profile_name": "bare"},
             dict(bare, cpu_only=False, gpu_indices=[0], free_mb_on_picked_gpus=20000)),
            ({"profile_name": "bare", "device": "cpu"},
             dict(bare, cpu_only=True, gpu_indices=[], free_mb_on_picked_gpus=64000)),
        ]

        def scenario(l, extra):
            steps, fakes, headers = build_fleet(l)
            steps.append(l.call("PUT", "/api/profile-aliases", {"alias_name": "lily", "target_profile": "chat"}))
            for body in bodies:
                steps.append(l.call("POST", "/api/placement_preview", body))
                if body == {"profile_name": "devweird"}:
                    # C82 #25: the release previews a stored default_device
                    # "tpu" as a GPU placement; Rust refuses it as spawn does.
                    mark_split(extra, steps, "C82 #25", release={
                        "status": 200, "headers": C79_JSON,
                        "body": {"cpu_only": False, "est_mb": 6600, "free_mb_on_picked_gpus": 20000,
                                 "gpu_indices": [0], "model_path": "/models/m7.gguf", "node_id": "gpu1",
                                 "ok": True}}, rust=c82_error(400, C82_DEVWEIRD))
                if body == {"profile_name": "chat"}:
                    chat_preview = answer_of(steps[-1])
                if isinstance(body, dict) and body.get("profile_name") in C84_PREVIEWS:
                    # C84 #33: the release previews only model_alias
                    # profiles and 404s an alias name; Rust places a
                    # default_model-only profile as spawn does and previews
                    # an alias as its target.
                    name = body["profile_name"]
                    mark_split(extra, steps, "C84 #33", release=C84_PREVIEWS[name],
                               rust=chat_preview if name == "lily" else c84_preview(name))
            for body, rust_body in bare_previews:
                steps.append(l.call("POST", "/api/placement_preview", body))
                mark_split(extra, steps, "C78 #24", release=C78_INTERNAL,
                           rust={"status": 200, "headers": {"content-type": "application/json"}, "body": rust_body})
            l.execute("update nodes set state = 'disabled' where node_id = 'gpu1'")
            steps += [l.call("POST", "/api/placement_preview", body) for body in
                      ({"profile_name": "chat"}, {"profile_name": "split"}, {"profile_name": "cpuchat"},
                       {"profile_name": "local-voice"})]
            steps.append(agent_logs(l, *fakes))
            return steps
        self.run_split(scenario)

    def test_many_gpu_nodes_pick_the_same_subset(self):
        """Above 16 GPUs the Rust CP selects without enumerating 2^n masks;
        the answer (smallest set, most headroom, first mask on ties) must
        not change."""
        # v0.9.7 enumerates every GPU mask, so its previews here are slow but
        # finite. Measured on the pinned oracle (24-core x86-64 Linux, 3
        # runs, user CPU = wall time): p-m-g17 0.3 s, p-x-g17 1.7 s, p-m-g20
        # 2.8 s, p-x-g20 18.5-18.8 s, which is just under the 20 s default
        # and over it on a CI runner. 100 s per preview call is 5x the
        # slowest measurement. Both engines get the same budget.
        preview_timeout = 100

        def scenario(l, _):
            l.start()
            a = l.fake("a")
            steps = []
            for node, count in (("g17", 17), ("g20", 20)):
                gpus = [{"index": i, "total_mb": 24000, "free_mb": 1000 + (i * 7 % 5) * 1000}
                        for i in range(count)]
                steps.append(l.call("POST", "/register", register_body(
                    node, a.url, hardware={"gpus": gpus},
                    models=[catalog_entry(f"m-{node}", f"/{node}.gguf", 9000),
                            catalog_entry(f"x-{node}", f"/{node}-x.gguf", 60000)])))
                for alias in (f"m-{node}", f"x-{node}"):
                    name = f"p-{alias}"
                    steps.append(l.call("POST", "/api/profiles", {"name": name, "profile": {
                        "binary": "llama-server", "intent": {"gpu_layers": 99}, "context": 8192,
                        "kv_type": "q8_0", "default_port": 18080, "model_alias": alias}}))
                    steps.append(l.call("POST", "/api/placement_preview", {"profile_name": name},
                                        timeout=preview_timeout))
            return steps
        self.run_both(scenario)

    def test_preview_requires_bearer_only_when_reads_are_protected(self):
        def scenario(l, _):
            l.start(WITCHGRID_SHARED_SECRET=SECRET, WITCHGRID_AUTH_PROTECT_READ="1")
            bearer = {"Authorization": f"Bearer {SECRET}"}
            return [l.call("POST", "/api/placement_preview", {"profile_name": "chat-mahou"}),
                    l.call("POST", "/api/placement_preview", {"profile_name": "chat-mahou"}, bearer),
                    l.call("GET", "/api/profiles"), l.call("GET", "/api/profile-aliases", None, bearer),
                    l.call("POST", "/api/profiles", {"name": "x", "profile": {}}),
                    l.call("DELETE", "/api/profile-aliases/x"),
                    l.call("POST", "/services", {"profile": "x"}),
                    l.call("GET", "/services/log/n/x"),
                    l.call("POST", "/unmanaged/kill", {"pid": 1, "node_id": "n"}, bearer),
                    l.call("GET", "/api/nodes/n/llama_cpp/installed", None, bearer)]
        self.run_both(scenario)


def c79_sent(method, path, body):
    """One agent request as FakeServer.log records it (bearer always on)."""
    return [{"auth": f"Bearer {SECRET}", "body": body, "method": method, "path": path}]


C79_UNREACHABLE = {"status": 502, "headers": C79_JSON, "body": {"error": "agent unreachable: <transport error>"}}
C79_JOB = {"status": 202, "headers": C79_JSON, "body": {"job": "j1"}}
C79_LCPP_ACTION = {"PUT": "activate", "DELETE": "install", "POST": "install"}
# C79 #29: (method, body, release answer, Rust answer, what the release
# sends the agent, what Rust sends). The release posts everything, 502s
# what it cannot parse and writes the secret into arrays; Rust keeps the
# method, 400s non-JSON and forwards other JSON values as they are.
C79_LCPP = [
    ("PUT", '{"build":"b2"}', {"status": 409, "headers": C79_JSON, "body": "busy"},
     {"status": 409, "headers": C79_JSON, "body": "busy"},
     c79_sent("POST", "/llama_cpp/activate", {"_auth_token": SECRET, "build": "b2"}),
     c79_sent("PUT", "/llama_cpp/activate", {"_auth_token": SECRET, "build": "b2"})),
    ("DELETE", "null", C79_JOB, C79_JOB,
     c79_sent("POST", "/llama_cpp/install", None), c79_sent("DELETE", "/llama_cpp/install", None)),
    ("POST", "", C79_UNREACHABLE, C79_JOB, [], c79_sent("POST", "/llama_cpp/install", None)),
    ("POST", "nope", C79_UNREACHABLE,
     {"status": 400, "headers": C79_JSON, "body": {"error": "bad json: Unexpected character 'n' in JSON"}}, [], []),
    ("POST", "[1]", C79_JOB, C79_JOB,
     c79_sent("POST", "/llama_cpp/install", [SECRET]), c79_sent("POST", "/llama_cpp/install", [1])),
    ("POST", "[]", C79_JOB, C79_JOB,
     c79_sent("POST", "/llama_cpp/install", [SECRET]), c79_sent("POST", "/llama_cpp/install", [])),
    ("POST", "[1,2]", C79_JOB, C79_JOB,
     c79_sent("POST", "/llama_cpp/install", [SECRET, 2]), c79_sent("POST", "/llama_cpp/install", [1, 2])),
    ("POST", '"s"', C79_UNREACHABLE, C79_JOB, [], c79_sent("POST", "/llama_cpp/install", "s")),
]


def c79_405(method):
    return {"status": 405, "headers": dict(C79_JSON, allow="PUT"), "body": {"error": (
        f"method not allowed: {method} /api/nodes/{{id}}/auto-restart; "
        'use PUT with {"auto_restart": true|false}')}}


def c79_not_boolean(kind):
    return {"status": 400, "headers": C79_JSON,
            "body": {"error": f"auto_restart must be a JSON boolean, true or false (got {kind})"}}


C79_ON = {"status": 200, "headers": C79_JSON, "body": {"auto_restart": True}}
C79_AUTO_PATH = "/api/nodes/n1/auto-restart"
# C79 #30, from auto_restart 1 and an agent whose PUT /settings answers
# {"auto_restart": true}: (method, path, body, release answer, Rust answer,
# what the release sends the agent (Rust sends nothing), n1's stored flag
# after it on the release, on Rust).
C79_AUTO = [
    ("POST", C79_AUTO_PATH, '{"auto_restart":1}', C79_ON, c79_405("POST"),
     c79_sent("PUT", "/settings", {"_auth_token": SECRET, "auto_restart": False}), 0, 1),
    ("GET", C79_AUTO_PATH, None, {"status": 400, "headers": C79_JSON, "body": {"error": "bad json"}},
     c79_405("GET"), [], 0, 1),
    ("PUT", C79_AUTO_PATH, "[1]", {"status": 500, "headers": C79_JSON, "body": {"error": "internal"}},
     {"status": 400, "headers": C79_JSON, "body": {
         "error": 'body must be a JSON object {"auto_restart": true|false} (got an array)'}}, [], 0, 1),
    ("PUT", "/api/nodes/n1/x/auto-restart-y", '{"auto_restart":true}', C79_ON,
     {"status": 404, "headers": C79_JSON, "body": {"error": "not found"}},
     c79_sent("PUT", "/settings", {"_auth_token": SECRET, "auto_restart": True}), 1, 1),
    ("PUT", C79_AUTO_PATH, '{"auto_restart":1}', C79_ON, c79_not_boolean("a number"),
     c79_sent("PUT", "/settings", {"_auth_token": SECRET, "auto_restart": False}), 0, 1),
    ("PUT", C79_AUTO_PATH, '{"auto_restart":"true"}', C79_ON, c79_not_boolean("a string"),
     c79_sent("PUT", "/settings", {"_auth_token": SECRET, "auto_restart": False}), 0, 1),
]


class Proxies(Differential):
    def test_node_llama_cpp_and_auto_restart(self):
        """Fixed release defect C79 #29 (rust-agent/DEVIATIONS.md): the
        release sends every non-GET llama_cpp request as a POST, answers a
        body it cannot parse (empty, not JSON, a string) 502 "agent
        unreachable", and writes the secret over an array body's first
        element. Rust forwards the method, 400s a body that is not JSON,
        and forwards other JSON values untouched. Those requests run after
        the compared agent log; each answer and the agent request it causes
        is pinned per engine (C79_LCPP). Fixed release defect C79 #30: the
        release takes any method and any path containing /auto-restart
        after a node segment, and disables on anything but a literal true;
        Rust takes only PUT on the exact path (405 with Allow: PUT, or 404)
        and refuses a value that is not a boolean with a 400 (C79_AUTO:
        each answer, the agent request and the stored flag, per engine)."""
        def scenario(l, extra):
            l.start(WITCHGRID_SHARED_SECRET=SECRET)
            bearer = {"Authorization": f"Bearer {SECRET}"}
            agent = l.fake("agent")
            agent.set("/llama_cpp/installed", 200, {"installed": ["b1"]})
            agent.set("/llama_cpp/install", 202, {"job": "j1"})
            agent.set("/llama_cpp/activate", 409, "busy")
            agent.set("/settings", 200, {"auto_restart": True})
            dead = available_port()
            l.names[dead] = "dead"
            steps = [l.call("POST", "/register", register_body("n1", agent.url), bearer),
                     l.call("POST", "/register", register_body("dead", f"http://127.0.0.1:{dead}"), bearer),
                     l.call("POST", "/register", register_body("nourl", None), bearer)]
            for method, path, body in (
                ("GET", "/api/nodes/n1/llama_cpp/installed", None),
                ("GET", "/api/nodes/n1/llama_cpp/installed?all=1", None),
                ("POST", "/api/nodes/n1/llama_cpp/install", '{"build":"b2","x":[1]}'),
                # (PUT, DELETE, "", "nope", arrays and '"s"': C79_LCPP.)
                ("POST", "/api/nodes/n1/llama_cpp/install", "5"),
                ("POST", "/api/nodes/n1/llama_cpp/install", "true"),
                ("POST", "/api/nodes/n1/llama_cpp/", "{}"),
                ("POST", "/api/nodes/n1/x/llama_cpp/install", "{}"),
                ("GET", "/api/nodes/ghost/llama_cpp/installed", None),
                ("GET", "/api/nodes//llama_cpp/installed", None),
                ("GET", "/api/nodes/nourl/llama_cpp/installed", None),
                ("GET", "/api/nodes/dead/llama_cpp/installed", None),
                ("PATCH", "/api/nodes/n1/llama_cpp/install", '{"state":"active"}'),
                ("GET", "/api/nodes/n1/other", None),
                ("PUT", "/api/nodes/n1/auto-restart", '{"auto_restart":false}'),
                ("PUT", "/api/nodes/n1/auto-restart", '{"auto_restart":true}'),
                # (POST, GET, "[1]", the inexact path, non-booleans: C79_AUTO.)
                ("PUT", "/api/nodes/n1/auto-restart", "nope"),
                ("PUT", "/api/nodes/n1/auto-restart", "{}"),
                ("PUT", "/api/nodes/n1/auto-restart", '{"auto_restart":null}'),
                ("PUT", "/api/nodes/auto-restart", '{"auto_restart":true}'),
                ("PUT", "/api/nodes/ghost/auto-restart", '{"auto_restart":true}'),
                ("PUT", "/api/nodes/dead/auto-restart", '{"auto_restart":true}'),
            ):
                steps.append(l.call(method, path, body, bearer))
            steps.append(tables(l, ("auto", "select node_id, auto_restart, typeof(auto_restart) as t "
                                            "from nodes order by node_id")))
            agent.set("/settings", 500, {"error": "no"})
            steps.append(l.call("PUT", "/api/nodes/n1/auto-restart", '{"auto_restart":false}', bearer))
            steps.append(tables(l, ("auto", "select node_id, auto_restart from nodes order by node_id")))
            steps.append(l.call("GET", "/api/nodes/n1/llama_cpp/installed"))
            steps.append(agent_logs(l, agent))
            for method, body, release, rust, release_sent, rust_sent in C79_LCPP:
                seen = len(agent.log())
                steps.append(l.call(method, f"/api/nodes/n1/llama_cpp/{C79_LCPP_ACTION[method]}", body, bearer))
                mark_split(extra, steps, "C79 #29", release=release, rust=rust)
                steps.append({"agent": l.normalize(agent.log()[seen:])})
                mark_split(extra, steps, "C79 #29", release={"value": {"agent": release_sent}},
                           rust={"value": {"agent": rust_sent}})
            agent.set("/settings", 200, {"auto_restart": True})
            for method, path, body, release, rust, release_sent, release_db, rust_db in C79_AUTO:
                seen = len(agent.log())
                steps.append(l.call(method, path, body, bearer))
                mark_split(extra, steps, "C79 #30", release=release, rust=rust)
                steps.append({"agent": l.normalize(agent.log()[seen:])})
                mark_split(extra, steps, "C79 #30", release={"value": {"agent": release_sent}},
                           rust={"value": {"agent": []}})
                steps.append(tables(l, ("auto", "select auto_restart from nodes where node_id = 'n1'")))
                mark_split(extra, steps, "C79 #30", release={"value": {"auto": [{"auto_restart": release_db}]}},
                           rust={"value": {"auto": [{"auto_restart": rust_db}]}})
            return steps
        self.run_split(scenario)

    def test_kill_log_scan_dirs_and_model_delete(self):
        """Fixed release defect C79 #35 (rust-agent/DEVIATIONS.md): the
        release posts {"extra": null} to the agent, which refuses it (both
        agents: 400 "extra (array of paths) required"); Rust reads the dirs
        as without extra. Run after the compared agent log, its answer and
        the agent request it causes pinned per engine. Fixed release defects
        C80 #34 and #22: the log proxy's agent JSON 404s are text/plain on
        the release, JSON on Rust (C80_LOG_ERRORS), and passed-through
        plain-text, untyped and HTML replies are application/json on the
        release, relayed or sniffed on Rust (C80_PASS_THROUGH); pinned per
        engine."""
        def scenario(l, extra):
            l.start(WITCHGRID_SHARED_SECRET=SECRET)
            bearer = {"Authorization": f"Bearer {SECRET}"}
            agent = l.fake("agent")
            agent.set("/unmanaged/kill", 200, {"killed": True})
            # Both agents answer a log as text/plain (and errors as JSON).
            agent.set("/services/log/svc-1", 200, "line 1\nline 2\n", content_type=LOG_TYPE)
            agent.set("/services/log/missing", 404, '{"error":"no such service"}')
            agent.set("/scan-dirs", 200, {"dirs": ["/m"]})
            agent.set("/models/delete", 403, {"error": "outside scan dirs"})
            dead = available_port()
            l.names[dead] = "dead"
            steps = [l.call("POST", "/register", register_body("n1", agent.url), bearer),
                     l.call("POST", "/register", register_body("dead", f"http://127.0.0.1:{dead}"), bearer),
                     l.call("POST", "/register", register_body("nourl", None), bearer)]
            for path, body in (
                ("/unmanaged/kill", {"node_id": "n1", "pid": 4242, "signal": "KILL"}),
                ("/unmanaged/kill", {"node_id": "n1", "pid": "x"}),
                ("/unmanaged/kill", {"node_id": "n1"}), ("/unmanaged/kill", {"pid": 1}),
                ("/unmanaged/kill", "nope"), ("/unmanaged/kill", ""), ("/unmanaged/kill", "[1]"),
                ("/unmanaged/kill", {"node_id": "ghost", "pid": 1}),
                ("/unmanaged/kill", {"node_id": "nourl", "pid": 1}),
                ("/unmanaged/kill", {"node_id": "dead", "pid": 1}),
                ("/unmanaged/kill", {"node_id": 7, "pid": 1}),
                ("/api/scan-dirs", {"node_id": "n1"}),
                ("/api/scan-dirs", {"node_id": "n1", "extra": ["/a", "/b"]}),
                ("/api/scan-dirs", {"extra": []}), ("/api/scan-dirs", "{}"), ("/api/scan-dirs", ""),
                ("/api/scan-dirs", "nope"), ("/api/scan-dirs", {"node_id": "ghost"}),
                ("/api/scan-dirs", {"node_id": "dead"}),
                ("/models/delete", {"node_id": "n1", "path": "/m/a.gguf", "force": True}),
                ("/models/delete", {"node_id": "n1"}), ("/models/delete", {"path": "/x"}),
                ("/models/delete", ""), ("/models/delete", "nope"),
                ("/models/delete", {"node_id": "ghost", "path": "/x"}),
                ("/models/delete", {"node_id": "dead", "path": "/x"}),
            ):
                steps.append(l.call("POST", path, body, bearer))
            for path in ("/services/log/n1/svc-1", "/services/log/n1/missing", "/services/log/n1/",
                         "/services/log/n1/a/b?tail=5", "/services/log/n1", "/services/log//x",
                         "/services/log/", "/services/log/ghost/x", "/services/log/nourl/x",
                         "/services/log/dead/x"):
                steps.append(l.call("GET", path))
                if path in C80_LOG_ERRORS:
                    # The agent's JSON 404: the release labels it text/plain.
                    answer = {"status": 404, "body": C80_LOG_ERRORS[path]}
                    mark_split(extra, steps, "C80 #34", release=dict(answer, headers=C80_LOG),
                               rust=dict(answer, headers=C79_JSON))
            steps.append(agent_logs(l, agent))
            # The agents' own answer to {"extra": null}.
            required = {"error": "extra (array of paths) required"}
            agent.set("/scan-dirs", 400, required, method="POST")
            seen = len(agent.log())
            steps.append(l.call("POST", "/api/scan-dirs", {"node_id": "n1", "extra": None}, bearer))
            mark_split(extra, steps, "C79 #35", release={"status": 400, "headers": C79_JSON, "body": required},
                       rust={"status": 200, "headers": C79_JSON, "body": {"dirs": ["/m"]}})
            steps.append({"agent": l.normalize(agent.log()[seen:])})
            mark_split(extra, steps, "C79 #35",
                       release={"value": {"agent": c79_sent("POST", "/scan-dirs",
                                                            {"_auth_token": SECRET, "extra": None})}},
                       rust={"value": {"agent": c79_sent("GET", "/scan-dirs", None)}})
            # C80 #22: replies the CP passes through keep the agent's type
            # (sniffed without one, never an active type); the release
            # labels them all application/json. A JSON body without a type
            # is application/json on both (compared).
            for route, path, body, status, reply, content_type, rust_type in C80_PASS_THROUGH:
                agent.set(route, status, reply, content_type=content_type)
                steps.append(l.call("POST", path, body, bearer))
                if rust_type is not None:
                    answer = {"status": status, "body": reply}
                    mark_split(extra, steps, "C80 #22", release=dict(answer, headers=C79_JSON),
                               rust=dict(answer, headers={"content-type": rust_type}))
            return steps
        self.run_split(scenario)


# C80 #34: the log proxy's agent 404s (fake routes: `missing`, else the
# fake's own 404) and their normalized bodies.
C80_LOG_ERRORS = {
    "/services/log/n1/missing": {"error": "no such service"},
    "/services/log/n1/": {"error": "not found"},
    "/services/log/n1/a/b?tail=5": {"error": "not found"},
}
# C80 #22: (agent route, CP path, CP body, agent status, reply, agent
# Content-Type or None for none, Rust's Content-Type or None when the
# engines agree and the step is compared).
C80_PASS_THROUGH = [
    ("/unmanaged/kill", "/unmanaged/kill", {"node_id": "n1", "pid": 1}, 500, "kaputt", "text/plain",
     "text/plain"),
    ("/models/delete", "/models/delete", {"node_id": "n1", "path": "/m/a.gguf"}, 409, "in use", None, LOG_TYPE),
    ("/models/delete", "/models/delete", {"node_id": "n1", "path": "/m/a.gguf"}, 409, {"error": "in use"}, None,
     None),
    ("/scan-dirs", "/api/scan-dirs", {"node_id": "n1"}, 500, "<b>x</b>", "text/html", LOG_TYPE),
]


class Database(unittest.TestCase):
    maxDiff = None
    SLICE_TABLES = ("nodes", "profile_vram", "node_services_cache", "layout_runs", "node_models",
                    "node_samples", "node_unmanaged_procs", "bench_runs", "profiles", "profile_aliases",
                    "cp_settings", "hf_card_cache")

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
        assert_steps(self, before, after, f"{first} DB read by {second}")
        self.assertEqual(kept["body"][0]["state"], "draining")
        self.assertEqual(kept["body"][0]["agent_version"], "0.9.7")

    def test_rust_created_db_opens_in_hemlock(self):
        self.check_handoff("rust", "hemlock")

    def test_hemlock_created_db_opens_in_rust(self):
        self.check_handoff("hemlock", "rust")


class RawWorkload:
    """A fake inference workload on a raw socket, so the exact upstream
    request bytes and the response framing and timing are under control.
    `act(path, request_bytes, conn)` answers non-health requests; health
    paths answer 200 once `ready_at` (monotonic) has passed, else 503."""

    def __init__(self, name, health=("/health", "/sdapi/v1/options", "/", "/ready-x")):
        self.name = name
        self.health = health
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(32)
        self.port = self.sock.getsockname()[1]
        self.lock = threading.Lock()
        self.requests = []
        # Per request, the client fields the Rust CP forwarded (C77, #43;
        # filled by upstream_log), and how many requests it has logged.
        self.forwarded = []
        self.logged = 0
        self.probes = 0
        self.ready_at = None
        self.act = json_act(200, b'{"answer":42}')
        self.events = []
        self.closed = False
        threading.Thread(target=self.loop, daemon=True).start()

    def loop(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self.one, args=(conn,), daemon=True).start()

    def one(self, conn):
        conn.settimeout(30)
        data = b""
        try:
            while b"\r\n\r\n" not in data:
                piece = conn.recv(65536)
                if not piece:
                    return
                data += piece
            head, _, rest = data.partition(b"\r\n\r\n")
            length = 0
            for line in head.split(b"\r\n")[1:]:
                key, _, value = line.partition(b":")
                if key.strip().lower() == b"content-length":
                    length = int(value)
            while len(rest) < length:
                piece = conn.recv(65536)
                if not piece:
                    break
                rest += piece
            path = head.split(b" ")[1].decode()
            if path in self.health:
                with self.lock:
                    self.probes += 1
                    ready = self.ready_at is not None and time.monotonic() >= self.ready_at
                send(conn, 200 if ready else 503, b'{"status":"ok"}' if ready else b'{"error":"Loading model"}')
                return
            with self.lock:
                self.requests.append(head + b"\r\n\r\n" + rest)
                act = self.act
            act(self, conn)
        except OSError as exc:
            with self.lock:
                self.events.append(f"socket error: {exc.__class__.__name__}")
        finally:
            with contextlib.suppress(OSError):
                conn.close()

    def ready_in(self, seconds):
        with self.lock:
            self.ready_at = None if seconds is None else time.monotonic() + seconds
            self.probes = 0

    def seen(self):
        with self.lock:
            return [r.decode("utf-8", "backslashreplace") for r in self.requests]

    def close(self):
        self.closed = True
        with contextlib.suppress(OSError):
            self.sock.close()


def send(conn, status, body, content_type=b"application/json", extra=b""):
    conn.sendall(b"HTTP/1.1 %d X\r\nContent-Type: %s\r\nContent-Length: %d\r\n%sConnection: close\r\n\r\n"
                 % (status, content_type, len(body), extra) + body)


def json_act(status, body, content_type=b"application/json", extra=b""):
    return lambda w, conn: send(conn, status, body, content_type, extra)


def raw_act(data):
    return lambda w, conn: conn.sendall(data)


def sse_act(events, delay, *, chunked=False, die_after=None, record=None):
    def act(w, conn):
        te = b"Transfer-Encoding: chunked\r\n" if chunked else b""
        conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n%s\r\n" % te)
        sent = 0
        try:
            for index, event in enumerate(events):
                if die_after is not None and index == die_after:
                    conn.shutdown(socket.SHUT_RDWR)
                    return
                frame = b"%x\r\n%s\r\n" % (len(event), event) if chunked else event
                conn.sendall(frame)
                sent += 1
                time.sleep(delay)
            if chunked:
                conn.sendall(b"0\r\n\r\n")
            if record is not None:
                record.append("upstream drained every event")
        except OSError:
            if record is not None:
                record.append("upstream closed by the CP" if sent < len(events) else "late error")
    return act


def workload(l, name, **options):
    w = RawWorkload(name, **options)
    l.fakes.append(w)
    l.names[w.port] = name
    return w


def raw_exchange(port, method, path, body=b"", headers=b"", *, timeout=120):
    """Send one request and return (status, headers, framing, pieces): the
    decoded body as (arrival seconds, bytes) pieces, headers as a
    {lower-case name: value} dict."""
    status, _, pairs, framing, pieces = raw_exchange_full(port, method, path, body, headers, timeout=timeout)
    return status, {k.lower(): v for k, v in pairs}, framing, pieces


def raw_exchange_full(port, method, path, body=b"", headers=b"", *, timeout=120):
    """raw_exchange, returning (status, reason, [(header, value), ...] as
    sent, framing, pieces)."""
    sock = socket.create_connection(("127.0.0.1", port))
    sock.settimeout(timeout)
    if isinstance(body, str):
        body = body.encode()
    sock.sendall(b"%s %s HTTP/1.1\r\nHost: 127.0.0.1\r\n%sContent-Length: %d\r\nConnection: close\r\n\r\n"
                 % (method.encode(), path.encode(), headers, len(body)) + body)
    started = time.monotonic()
    # A bytearray: `bytes += piece` copies everything received so far on
    # every recv, quadratic in the body (seconds per 65 MiB answer here,
    # far more on a 2-CPU runner).
    buffer, arrivals = bytearray(), []
    while True:
        piece = sock.recv(65536)
        if not piece:
            break
        buffer += piece
        arrivals.append((time.monotonic() - started, len(buffer)))
    sock.close()
    raw = bytes(buffer)
    head, _, rest = raw.partition(b"\r\n\r\n")
    lines = head.decode("latin-1").split("\r\n")
    status = int(lines[0].split(" ")[1])
    reason = lines[0].split(" ", 2)[2] if lines[0].count(" ") >= 2 else ""
    pairs = []
    for line in lines[1:]:
        key, _, value = line.partition(":")
        pairs.append((key.strip(), value.strip()))
    response_headers = {k.lower(): v for k, v in pairs}
    offset = len(head) + 4

    def when(end):
        return next(t for t, total in arrivals if total >= end)
    pieces = []
    if "chunked" in response_headers.get("transfer-encoding", ""):
        # "chunked, cut": the connection ended without the terminating
        # chunk (C77, #38: how the Rust CP aborts a stream cut upstream).
        framing = "chunked, cut"
        while rest:
            size_line, _, after = rest.partition(b"\r\n")
            size = int(size_line, 16)
            offset += len(size_line) + 2
            if size == 0:
                framing = "chunked"
                break
            pieces.append((when(offset + size), after[:size]))
            offset += size + 2
            rest = after[size + 2:]
    elif "content-length" in response_headers:
        framing = "length"
        if rest:
            pieces.append((when(offset + len(rest)), rest))
    else:
        framing = "close"
        previous = offset
        for t, total in arrivals:
            if total > previous:
                pieces.append((t, raw[previous:total]))
                previous = total
    return status, reason, pairs, framing, pieces


def llama_step(l, method, path, body=b"", headers=b"", *, timeout=120):
    """A Step for one raw-socket exchange (the request bytes as given): the
    de-chunked body, so close-delimited and chunked answers compare alike;
    undecodable bytes kept as escapes."""
    status, reason, pairs, _, pieces = raw_exchange_full(l.port, method, path, body, headers, timeout=timeout)
    data = b"".join(p for _, p in pieces)
    return make_step(f"{method} {path}", status, pairs, data, norm=l.normalize, reason=reason,
                     errors="backslashreplace")


def app_headers(pairs, norm=None):
    """The compared (application) headers of an answer recorded field by
    field: sorted (lower-case name, value) pairs, framing headers dropped,
    Content-Type normalized, values through `norm`."""
    norm = norm or (lambda value: value)
    return [(k, norm(v)) for k, v in sem.application_headers(sem.HttpResponse(0, pairs))]


def check_length(pairs, data, what):
    """A Content-Length an answer carries must equal its body's length."""
    sem.check_framing(sem.HttpResponse(200, pairs, data, what=what))


def sse_events(pieces):
    """Split a streamed body into SSE events with the arrival time of each."""
    events, buffer = [], b""
    for t, piece in pieces:
        buffer += piece
        while b"\n\n" in buffer:
            event, _, buffer = buffer.partition(b"\n\n")
            events.append((t, event.decode("utf-8", "backslashreplace")))
    if buffer:
        events.append((pieces[-1][0], buffer.decode("utf-8", "backslashreplace")))
    return events


RELEASE_STREAM_HEAD = ["User-Agent: hemlock/1.0", "Accept: text/event-stream, application/json, */*"]
# Client fields the Rust CP must never send upstream (C77, #43).
NEVER_FORWARDED = ("host", "connection", "keep-alive", "proxy-connection", "transfer-encoding", "te", "trailer",
                   "upgrade", "content-length", "expect", "authorization", "origin")


def release_stream_flag(body):
    try:
        payload = json.loads(body)
    except ValueError:
        return False
    return isinstance(payload, dict) and payload.get("stream") is True


def check_upstream_head(test_engine, raw):
    """Check one request as a workload received it against its engine's
    head shape and return (request line, body bytes, forwarded client
    fields). v0.9.7 sends its fixed libwebsockets head whatever the client
    sent (the defect C77 #43 fixes); Rust sends Host with the port, the
    client's end-to-end fields as hyper lowercased them, then its own
    capitalized Content-Type (only for a typeless body), Connection and
    Content-Length."""
    head, _, body = raw.partition(b"\r\n\r\n")
    lines = head.decode("latin-1").split("\r\n")
    request_line, fields = lines[0], lines[1:]
    what = f"{test_engine} upstream request {raw[:200]!r}"
    if test_engine == "hemlock":
        host = fields[2].removeprefix("Host: ") if len(fields) > 2 else ""
        expected = (["Pragma: no-cache", "Cache-Control: no-cache", f"Host: {host}", f"Origin: http://{host}",
                     "connection: close"] + (RELEASE_STREAM_HEAD if release_stream_flag(body) else [])
                    + ["Content-Type: application/json"] + ([f"Content-Length: {len(body)}"] if body else []))
        if ":" in host or fields != expected:
            raise AssertionError(f"{what}: not the release head {expected}")
        return request_line, body, None
    if not fields or not re.fullmatch(r"Host: [^:]+:\d+", fields[0]):
        raise AssertionError(f"{what}: Host must name the workload with its port")
    tail = fields[1:]
    length = None
    if tail and tail[-1].startswith("Content-Length: "):
        length = int(tail.pop().removeprefix("Content-Length: "))
    if not tail or tail.pop() != "Connection: close":
        raise AssertionError(f"{what}: Connection: close missing")
    default_type = bool(tail) and tail[-1] == "Content-Type: application/json"
    if default_type:
        tail.pop()
    forwarded = [tuple(f.split(": ", 1)) for f in tail]
    names = [n for n, _ in forwarded]
    if (length is None and body) or (length is not None and length != len(body)):
        raise AssertionError(f"{what}: Content-Length {length} for {len(body)} body bytes")
    if default_type != (bool(body) and "content-type" not in names):
        raise AssertionError(f"{what}: the default Content-Type only for a typeless body")
    for name, value in forwarded:
        if name != name.lower() or name in NEVER_FORWARDED or name.startswith("proxy-") or SECRET in value:
            raise AssertionError(f"{what}: {name!r} must not be forwarded")
    return request_line, body, forwarded


def upstream_log(l, w, *, proxied=True):
    """The requests `w` received since the last upstream_log, each checked
    against its engine's head (check_upstream_head) and compared as its
    request line and body: the heads differ by design (C77 #43), what goes
    upstream must not. Rust's forwarded client fields go to w.forwarded.
    `proxied=False` for requests the CP makes itself (the bench), which
    both engines send with the release head."""
    with w.lock:
        new, w.logged = w.requests[w.logged:], len(w.requests)
    out = []
    for raw in new:
        line, body, forwarded = check_upstream_head(l.engine if proxied else "hemlock", raw)
        if forwarded is not None:
            w.forwarded.append(forwarded)
        out.append(l.normalize(line + "\r\n\r\n" + body.decode("utf-8", "backslashreplace")))
    return {"upstream": out}


def llama_fleet(l, *, env=None, headers=None):
    """One GPU node whose agent lists no services, with a catalog alias, a
    local declaration and a shared-LoRA server, and profiles for every
    auto-spawn branch. The workload `work` is every profile's port."""
    l.start(**(env or {}))
    agent = l.fake("agent")
    work = workload(l, "work")
    agent.answer("/port_check", port_check)
    agent.set("/services", 200, [shared_server()], method="GET")
    agent.set("/services", 200, {"id": "svc-new", "port": work.port}, method="POST")
    l.call("POST", "/register", register_body(
        "gpu1", agent.url,
        hardware={"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000}]},
        models=[catalog_entry("m7", "/models/m7.gguf", 5000)],
        local_services=[{"name": "voice", "port": work.port, "health_path": "/ready-x",
                         "startup_timeout_s": 2}]), headers)
    base = {"binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99}, "context": 8192,
            "kv_type": "f16", "default_port": work.port, "model_alias": "m7"}
    profiles = {
        "chat": base,
        "img": dict(base, binary="sd-server"),
        "stt": dict(base, binary="whisper-server"),
        "devcpu": dict(base, default_device="cpu"),
        "pinned": dict(base, pin={"node_id": "gpu1", "gpus": [0], "port": work.port}),
        "pinned-dead": dict(base, pin={"node_id": "ghost", "gpus": [0]}),
        "voice": {"binary": "local", "local_service": "voice"},
        "pinvoice": {"binary": "local", "local_service": "voice", "pin": {"node_id": "gpu1", "gpus": []}},
        "nolocal": {"binary": "local", "local_service": "nothere"},
        "shared-a": {"binary": "llama-server", "share_group": "grp", "lora": "/l/a.gguf",
                     "intent": {"context": 8192, "parallel_slots": 1}, "context": 8192, "kv_type": "f16",
                     "default_port": work.port, "model_alias": "m7"},
        "nomodel": {"binary": "llama-server", "context": 512, "kv_type": "f16", "default_port": work.port},
        "elsewhere": dict(base, model_alias="nowhere", hf_source={"repo": "org/r", "file": "f.gguf"}),
        "missing": {"binary": "llama-server", "intent": {"gpu_layers": 0}, "context": 512, "kv_type": "f16",
                    "default_port": work.port, "default_model": "/nonexistent/m.gguf"},
    }
    for name, profile in profiles.items():
        l.call("POST", "/api/profiles", {"name": name, "profile": profile}, headers)
    l.call("PUT", "/api/profile-aliases", {"alias_name": "lily", "target_profile": "chat"}, headers)
    return agent, work


class LlamaProxy(Differential):
    """`/v1/llama/{profile}/{suffix}`: routing, forwarding, streaming,
    auto-spawn, readiness and auth against the v0.9.7 binary."""

    def test_existing_service_buffered_forwarding(self):
        """Routing and buffered forwarding against v0.9.7. Fixed release
        defects C77 (rust-agent/DEVIATIONS.md; rust-cp/PARITY.md "Fixing
        reproduced v0.9.7 defects"), each marked step pinned per engine:
        the release keeps its defect, Rust shows the fix.
        - #37: the release relabels every answer application/json (none
          for a 204) and drops the upstream's headers; Rust relays them.
        - #38: the release passes a body cut short as complete; Rust 502s.
        - #39: the release cuts request and response bodies at the first
          NUL; Rust forwards them whole.
        - #40: the release takes "chat?x=1" as the profile name and answers
          every unknown name 503; Rust routes chat with "/?x=1" and answers
          an unknown name 404.
        - #43: the release sends its own fixed head upstream; Rust forwards
          the client's end-to-end fields (checked in upstream_log, and the
          forwarded ones per request below)."""
        plain = {"content-type": "text/plain", "x-upstream": "1"}
        json_type = {"content-type": "application/json"}

        def scenario(l, extra):
            l.start()
            agent = l.fake("agent")
            # Nothing is a health path here, so "/" is forwarded like any suffix.
            work = workload(l, "work", health=())
            agent.set("/services", 200, [{"profile": "chat", "alive": False, "port": 1},
                                         {"profile": "chat", "alive": True, "port": work.port}])
            steps = [l.call("POST", "/register", register_body("box", agent.url))]
            l.execute("insert into profile_aliases values ('lily', 'chat', 'x', 'x')")
            work.act = json_act(201, b"plain-text", b"text/plain", b"X-Upstream: 1\r\n")

            def relabelled(issue):
                mark_split(extra, steps, f"C77 {issue}",
                           release={"status": 201, "headers": json_type, "body": "plain-text"},
                           rust={"status": 201, "headers": plain, "body": "plain-text"})
            steps.append(llama_step(l, "POST", "/v1/llama/lily/v1/chat/completions?a=1&b=2", b'{"x":1}',
                                    b"Authorization: Bearer zz\r\nX-Custom: y\r\nAccept: text/foo\r\n"))
            relabelled("#37")
            steps.append(llama_step(l, "GET", "/v1/llama/chat"))
            relabelled("#37")
            steps.append(llama_step(l, "DELETE", "/v1/llama/chat/", b"not json"))
            relabelled("#37")
            steps.append(llama_step(l, "PATCH", "/v1/llama/chat/x", b'{"a":1}'))
            relabelled("#37")
            steps.append(upstream_log(l, work))
            # Authorization is the CP's field (never forwarded, C77 #43);
            # the client's other fields go on in order.
            extra["forwarded"] = work.forwarded
            for path in ("/v1/llama/", "/v1/llama//x"):
                steps.append(llama_step(l, "POST", path, b"{}"))
            steps.append(llama_step(l, "POST", "/v1/llama/chat?x=1", b"{}"))
            mark_split(extra, steps, "C77 #40",
                       release={"status": 503, "headers": json_type,
                                "body": {"error": "no agent advertises profile: chat?x=1"}},
                       rust={"status": 201, "headers": plain, "body": "plain-text"})
            steps.append(upstream_log(l, work))
            mark_split(extra, steps, "C77 #40", release={"value": {"upstream": []}},
                       rust={"value": {"upstream": ["POST /?x=1 HTTP/1.1\r\n\r\n{}"]}})
            steps.append(llama_step(l, "POST", "/v1/llama/ghost/x", b"{}"))
            mark_split(extra, steps, "C77 #40",
                       release={"status": 503, "headers": json_type,
                                "body": {"error": "no agent advertises profile: ghost"}},
                       rust={"status": 404, "headers": json_type,
                             "body": {"error": "unknown profile: ghost", "profile": "ghost"}})
            cut = "sent an incomplete response: the connection closed before the body was complete"
            for name, act, release, rust in (
                ("204", json_act(204, b""), {"status": 204, "headers": {}, "body": None},
                 {"status": 204, "headers": json_type, "body": None}),
                ("chunked", raw_act(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                                    b"Transfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4\r\n\":1}\r\n0\r\n\r\n"),
                 None, None),
                ("close-delimited", raw_act(b"HTTP/1.1 500 Boom\r\nContent-Type: text/html\r\n\r\n<b>x</b>"),
                 {"status": 500, "headers": json_type, "body": "<b>x</b>"},
                 {"status": 500, "headers": {"content-type": "text/html"}, "body": "<b>x</b>"}),
                ("truncated", raw_act(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial"),
                 {"status": 200, "headers": json_type, "body": "partial"},
                 {"status": 502, "headers": json_type,
                  "body": {"error": f"llama-server at http://127.0.0.1:<port:work>/x {cut}"}}),
                ("nul", json_act(200, b"abc\x00def"),
                 {"status": 200, "headers": json_type, "body": "abc"},
                 {"status": 200, "headers": json_type, "body": "abc\x00def"}),
                ("utf8", json_act(200, "é✓".encode()), None, None),
                ("not-utf8", json_act(200, b"\xff\xfe"), None, None),
            ):
                work.act = act
                step = llama_step(l, "POST", "/v1/llama/chat/x", b'{"stream":false,"t":"\xc3\xa9"}')
                step["case"] = name
                steps.append(step)
                if release is not None:
                    issue = {"204": "#37", "close-delimited": "#37", "truncated": "#38", "nul": "#39"}[name]
                    mark_split(extra, steps, f"C77 {issue}", release=release, rust=rust)
            steps.append(upstream_log(l, work))
            # Request bodies: the release ends them at the first NUL, Rust
            # forwards them whole (C77 #39); other bytes pass as sent.
            work.act = json_act(200, b"{}")
            steps.append(llama_step(l, "POST", "/v1/llama/chat/x", b'{"a":"b\x00c"}'))
            steps.append(upstream_log(l, work))
            mark_split(extra, steps, "C77 #39", release={"value": {"upstream": ['POST /x HTTP/1.1\r\n\r\n{"a":"b']}},
                       rust={"value": {"upstream": ['POST /x HTTP/1.1\r\n\r\n{"a":"b\x00c"}']}})
            steps.append(llama_step(l, "POST", "/v1/llama/chat/x", b'{"a":"\xff\xfe"}'))
            steps.append(upstream_log(l, work))
            steps.append(agent_logs(l, agent))
            return steps
        _, extras = self.run_split(scenario)
        self.assertEqual(extras["hemlock"]["forwarded"], [])
        self.assertEqual(extras["rust"]["forwarded"][:4],
                         [[("x-custom", "y"), ("accept", "text/foo")], [], [], []])

    def test_unreachable_workloads_and_listing_shapes(self):
        def scenario(l, _):
            l.start()
            agent = l.fake("agent")
            dead = available_port()
            l.names[dead] = "dead"
            silent = workload(l, "silent")
            silent.act = raw_act(b"")
            agent.set("/services", 200, [
                {"profile": "chat", "alive": True, "port": dead},
                {"profile": "odd", "alive": True, "port": "abc"},
                {"profile": "nul", "alive": True, "port": None},
                {"profile": "hangup", "alive": True, "port": silent.port},
                {"profile": "truthy", "alive": 1, "port": dead},
            ])
            steps = [l.call("POST", "/register", register_body("box", agent.url))]
            for path in ("/v1/llama/chat/x", "/v1/llama/odd/x", "/v1/llama/nul/x", "/v1/llama/hangup/x",
                         "/v1/llama/truthy/x"):
                for body in (b"{}", b'{"stream":true}'):
                    steps.append(llama_step(l, "POST", path, body))
            steps.append(agent_logs(l, agent))
            return steps
        self.run_both(scenario)

    def test_sse_streaming_order_framing_and_disconnect(self):
        """Streaming against v0.9.7. Fixed release defects C77 (rust-agent/
        DEVIATIONS.md), pinned per engine at the marked steps: #37, the
        release labels any answer to a stream request text/event-stream (a
        JSON 400, a 204) where Rust relays the upstream's type and headers;
        #38, a chunked upstream that dies mid-stream ends the release's
        answer as if complete, where Rust cuts the connection without the
        terminating chunk. A close-delimited upstream that dies cannot be
        told from one that finished, on either engine."""
        events = [b'data: {"i":%d}\n\n' % i for i in range(4)]
        sse_headers = [("cache-control", "no-cache"), ("content-type", "text/event-stream")]

        def scenario(l, extra):
            l.start()
            agent = l.fake("agent")
            work = workload(l, "work")
            agent.set("/services", 200, [{"profile": "chat", "alive": True, "port": work.port}])
            steps = [l.call("POST", "/register", register_body("box", agent.url))]
            for name, act in (
                ("close-delimited", sse_act(events, 0.4)),
                ("chunked", sse_act(events, 0.4, chunked=True)),
                ("dies", sse_act(events, 0.2, die_after=2)),
                ("chunked-dies", sse_act(events, 0.2, chunked=True, die_after=2)),
                ("json-400", json_act(400, b'{"error":"bad"}', extra=b"X-Upstream: 1\r\n")),
                ("204", json_act(204, b"")),
                ("binary", raw_act(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n"
                                   b"data: a\x00b\xff\n\n")),
                ("no-response", raw_act(b"")),
            ):
                work.act = act
                status, _, pairs, framing, pieces = raw_exchange_full(
                    l.port, "POST", "/v1/llama/chat/completion", b'{"stream":true}')
                response_headers = {k.lower(): v for k, v in pairs}
                received = sse_events(pieces)
                # Flushed as produced: with 0.4 s between events the last
                # one arrives at least ~1.2 s after the first.
                flushed = None
                if name in ("close-delimited", "chunked"):
                    flushed = received[-1][0] - received[0][0] >= 1.0 and received[0][0] < 0.3
                body = b"".join(p for _, p in pieces)
                check_length(pairs, body, f"{l.engine} {name}")
                if body and sem.is_json_type(response_headers.get("content-type")):
                    events_out = l.normalize(json.loads(body))
                else:
                    # The SSE frames as a client splits them, exact text.
                    events_out = [e for _, e in received]
                # Whether the answer ended as its framing says (a release
                # stream is close-delimited, so always).
                step = {"case": name, "status": status, "headers": app_headers(pairs, l.normalize),
                        "events": events_out, "flushed": flushed, "complete": framing != "chunked, cut"}
                steps.append(step)
                if name == "json-400":
                    mark_split(extra, steps, "C77 #37", release={"value": dict(
                        step, headers=sse_headers, events=['{"error":"bad"}'])}, rust={"value": dict(
                            step, headers=[("cache-control", "no-cache"), ("content-type", "application/json"),
                                           ("x-upstream", "1")], events={"error": "bad"})})
                elif name == "204":
                    mark_split(extra, steps, "C77 #37", release={"value": dict(step, headers=sse_headers)},
                               rust={"value": dict(step, headers=[("cache-control", "no-cache"),
                                                                  ("content-type", "application/json")])})
                elif name == "chunked-dies":
                    mark_split(extra, steps, "C77 #38", release={"value": dict(step, complete=True)},
                               rust={"value": dict(step, complete=False)})
            steps.append(upstream_log(l, work))
            # Client disconnect mid-stream: what happens to the upstream.
            record = []
            work.act = sse_act([b"data: %d\n\n" % i for i in range(40)], 0.1, record=record)
            sock = socket.create_connection(("127.0.0.1", l.port))
            sock.sendall(b"POST /v1/llama/chat/c HTTP/1.1\r\nHost: x\r\nContent-Length: 15\r\n\r\n"
                         b'{"stream":true}')
            sock.settimeout(10)
            assert sock.recv(4096)
            sock.close()
            deadline(lambda: record, limit=15)
            extra["disconnect"] = record[0]
            return steps
        transcripts, extras = self.run_split(scenario)
        # At the marked steps everything but what C77 fixes is the same.
        for case in ("json-400", "204", "chunked-dies"):
            release, rust = (next(s for s in transcripts[e] if s.get("case") == case) for e in ENGINES)
            self.assertEqual({k: v for k, v in release.items() if k not in ("headers", "events", "complete")},
                             {k: v for k, v in rust.items() if k not in ("headers", "events", "complete")}, case)
        chunked_dies = next(s for s in transcripts["rust"] if s.get("case") == "chunked-dies")
        self.assertEqual(chunked_dies["events"], [e.decode().removesuffix("\n\n") for e in events[:2]])
        # Observed difference 15 (framing: the release delimits the stream by
        # closing the connection, hyper uses chunked transfer coding) is not
        # compared: clients see the same frames in the same order, which the
        # steps above compare.
        # Observed difference 16 (safety): when the client goes away the
        # release keeps reading the upstream to the end (a workload keeps
        # generating for nobody); Rust closes the upstream connection.
        self.assertEqual(extras["hemlock"]["disconnect"], "upstream drained every event")
        self.assertEqual(extras["rust"]["disconnect"], "upstream closed by the CP")

    def test_auto_spawn_branches_and_readiness(self):
        """Auto-spawn against v0.9.7. Fixed release defect C78 #44
        (rust-agent/DEVIATIONS.md; rust-cp/PARITY.md): a pinned auto-spawn
        whose agent reply has no `port` is a 500 on the release after the
        agent has started the service; Rust waits on the port the agent
        binds (the pin's, else the profile's `default_port`) and proxies.
        Those steps and the upstream requests they cause are pinned per
        engine (mark_split); everything else is compared."""
        def scenario(l, extra):
            agent, work = llama_fleet(l)
            steps = []

            def timed(path, *, ready_in=None, case=None):
                work.ready_in(ready_in)
                started = time.monotonic()
                step = llama_step(l, "POST", path, b'{"q":1}')
                elapsed = time.monotonic() - started
                step.update(case=case or path, probes=work.probes,
                            waited_s=round(elapsed) if elapsed >= 0.8 else 0)
                return step
            # Cold start through an alias: catalog placement, then /health
            # every second until 200.
            steps.append(timed("/v1/llama/lily/v1/chat/completions", ready_in=1.5))
            steps.append(timed("/v1/llama/img/x", ready_in=0.5))
            steps.append(timed("/v1/llama/stt/x", ready_in=0))
            steps.append(timed("/v1/llama/devcpu/x", ready_in=0))
            steps.append(timed("/v1/llama/pinned/x", ready_in=0))
            steps.append(timed("/v1/llama/pinned-dead/x", ready_in=0))
            steps.append(timed("/v1/llama/voice/x", ready_in=0))
            steps.append(timed("/v1/llama/nolocal/x", ready_in=0))
            steps.append(timed("/v1/llama/shared-a/x", ready_in=0))
            steps.append(timed("/v1/llama/nomodel/x", ready_in=0))
            steps.append(timed("/v1/llama/elsewhere/x", ready_in=0))
            steps.append(timed("/v1/llama/missing/x", ready_in=0))
            # Never ready: the local declaration's 2 s budget, pinned or not.
            steps.append(timed("/v1/llama/voice/x", case="voice never ready"))
            steps.append(timed("/v1/llama/pinvoice/x", case="pinvoice never ready"))
            # The agent refusing or garbling a spawn.
            agent.set("/services", 409, {"error": "port busy"}, method="POST")
            steps.append(timed("/v1/llama/chat/x", ready_in=0, case="refused"))
            steps.append(timed("/v1/llama/pinned/x", ready_in=0, case="refused pinned"))
            agent.set("/services", 200, {"id": "svc"}, method="POST")
            steps.append(upstream_log(l, work))
            l.call("POST", "/api/profiles", {"name": "pinned-noport", "profile": {
                "binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99}, "context": 8192,
                "kv_type": "f16", "default_port": work.port, "model_alias": "m7",
                "pin": {"node_id": "gpu1", "gpus": [0]}}})
            for path, case in (("/v1/llama/pinned/x", "pinned reply without port"),
                               ("/v1/llama/pinned-noport/x", "pinned reply and pin without port")):
                steps.append(timed(path, ready_in=0, case=case))
                mark_split(extra, steps, "C78 #44",
                           release={"status": 500, "headers": {"content-type": "application/json"},
                                    "body": {"error": "internal"}},
                           rust={"status": 200, "headers": {"content-type": "application/json"},
                                 "body": {"answer": 42}})
            steps.append(upstream_log(l, work))
            mark_split(extra, steps, "C78 #44", release={"value": {"upstream": []}},
                       rust={"value": {"upstream": ['POST /x HTTP/1.1\r\n\r\n{"q":1}'] * 2}})
            steps.append(agent_logs(l, agent))
            return steps
        transcripts, _ = self.run_split(scenario)
        for engine, probes in (("hemlock", 0), ("rust", 1)):
            for case in ("pinned reply without port", "pinned reply and pin without port"):
                step = next(s for s in transcripts[engine] if isinstance(s, dict) and s.get("case") == case)
                self.assertEqual(step["probes"], probes, (engine, case))

    def test_auto_spawn_never_ready_uses_the_60_second_budget(self):
        def scenario(l, _):
            agent, work = llama_fleet(l)
            work.ready_in(None)
            started = time.monotonic()
            step = llama_step(l, "POST", "/v1/llama/chat/x", b"{}")
            elapsed = time.monotonic() - started
            step.update(probes=work.probes, waited_60s=59 <= elapsed < 66)
            return [step, upstream_log(l, work), agent_logs(l, agent)]
        self.run_both(scenario)

    def test_concurrent_cold_start_spawns_once(self):
        """Fixed release defect (C47, rust-cp/PARITY.md "Fixed release
        defects"): v0.9.7 does not coalesce cold starts, so two requests
        that find no service both place and spawn. The Rust CP spawns once
        and answers both requests from that service. Same scenario on both
        engines, compared per engine."""
        def scenario(l):
            agent, work = llama_fleet(l)
            agent.set("/services", 200, [], method="GET")
            spawned = []
            both = threading.Event()

            def spawn(body):
                with agent.server.lock:
                    spawned.append(json.loads(body))
                    if len(spawned) >= 2:
                        both.set()
                both.wait(5)
                return 200, {"id": f"svc-{len(spawned)}", "port": work.port}
            agent.answer("/services", spawn, method="POST")
            work.ready_in(1.5)
            results = [None, None]

            def one(i):
                results[i] = llama_step(l, "POST", "/v1/llama/chat/x", b"{}")
            threads = [threading.Thread(target=one, args=(i,)) for i in range(2)]
            for t in threads:
                t.start()
            for t in threads:
                t.join(60)
            spawns = [l.normalize(s) for s in spawned]
            return [results[0], results[1], {"spawn_count": len(spawns), "spawns": spawns}]
        transcripts = {}
        for engine in ENGINES:
            with lab(engine) as instance:
                transcripts[engine] = scenario(instance)
        print(json.dumps(transcripts, sort_keys=True, default=show), flush=True)
        hemlock, rust = transcripts["hemlock"], transcripts["rust"]
        # The release oracle keeps its defect: both requests placed and spawned.
        self.assertEqual(hemlock[2]["spawn_count"], 2, hemlock[2])
        # Rust: one spawn, both requests answered by it, with the same answer.
        self.assertEqual(rust[2]["spawn_count"], 1, rust[2])
        self.assertEqual([step["status"] for step in rust[:2]], [200, 200], rust[:2])
        self.assertEqual(rust[0]["body"], rust[1]["body"])
        # Everything else is the release's: each answer, and the spawn
        # payload (same placement, port and profile as the release's first).
        assert_steps(self, hemlock[:2] + [{"spawns": hemlock[2]["spawns"][:1]}],
                     rust[:2] + [{"spawns": rust[2]["spawns"]}], "concurrent cold start")

    def test_slow_headers_and_long_stream_gaps(self):
        """Fixed release defect C61 (rust-cp/PARITY.md "Fixed release
        defects"): v0.9.7 answers 502 when the workload has not sent response
        headers within 20 s (its source asks for 600 s) and ends a stream
        60 s after its last chunk. The Rust CP waits 600 s for both. The
        release must still show each defect at the marked steps, Rust must
        relay the workload's answer there, and the quick steps around them
        must be equal."""
        ok = (b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 16\r\n"
              b"Connection: close\r\n\r\n{\"content\":\"ok\"}")
        sse_head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n"
        ev = [b'data: {"i":%d}\n\n' % i for i in range(3)]

        def script_act(*parts):
            # Bytes are sent, numbers are pauses (seconds). A send after the
            # CP gave up on the upstream may fail; that ends the script.
            def act(_w, conn):
                with contextlib.suppress(OSError):
                    for part in parts:
                        if isinstance(part, bytes):
                            conn.sendall(part)
                        else:
                            time.sleep(part)
            return act

        def scenario(l, extra):
            l.start()
            agent = l.fake("agent")
            work = workload(l, "work")
            agent.set("/services", 200, [{"profile": "chat", "alive": True, "port": work.port}])
            steps = [l.call("POST", "/register", register_body("box", agent.url))]
            timing = extra.setdefault("timing", {})

            def exchange(case, act, body):
                work.act = act
                started = time.monotonic()
                status, reason, pairs, _, pieces = raw_exchange_full(
                    l.port, "POST", "/v1/llama/chat/completion", body, timeout=200)
                timing[case] = {"ended": time.monotonic() - started, "pieces": [t for t, _ in pieces]}
                step = make_step("POST /v1/llama/chat/completion", status, pairs,
                                 b"".join(p for _, p in pieces), norm=l.normalize, reason=reason,
                                 errors="backslashreplace")
                step["case"] = case
                steps.append(step)
            # Compared: headers after 3 s, and a 3 s gap in a stream.
            exchange("buffered headers at 3 s", script_act(3, ok), b"{}")
            exchange("stream gap 3 s", script_act(sse_head, ev[0], 3, ev[1]), b'{"stream":true}')
            # C61: headers after 25 s, buffered and streamed.
            exchange("buffered headers at 25 s", script_act(25, ok), b"{}")
            mark_fixed(extra, steps, "C61", release=502, content_type="application/json")
            exchange("stream headers at 25 s", script_act(25, sse_head, ev[0]), b'{"stream":true}')
            mark_fixed(extra, steps, "C61", release=502, content_type="text/event-stream",
                       contains=[ev[0].decode()])
            # C61: a 70 s gap between two chunks of an established stream.
            exchange("stream gap 70 s", script_act(sse_head, ev[0], 70, ev[1], ev[2]), b'{"stream":true}')
            mark_fixed(extra, steps, "C61", release=200, content_type="text/event-stream",
                       contains=[e.decode() for e in ev], release_lacks=[ev[1].decode()])
            steps.append(upstream_log(l, work))
            return steps
        transcripts, extras = self.run_fixed(scenario)
        by_case = {engine: {step.get("case"): step for step in transcripts[engine]} for engine in ENGINES}
        timing = {engine: extras[engine]["timing"] for engine in ENGINES}
        print(json.dumps(timing, sort_keys=True), flush=True)
        # The release oracle keeps its defect: the 502 at its 20 s, and the
        # stream ended 60 s after its first chunk without the later ones.
        for case, failure in (("buffered headers at 25 s", "HTTP request failed or timed out"),
                              ("stream headers at 25 s", "Streaming HTTP connection failed or timed out")):
            release = by_case["hemlock"][case]
            self.assertEqual(release["status"], 502, release)
            self.assertTrue(release["body"]["error"].startswith("llama-server unreachable at http://"), release)
            self.assertTrue(release["body"]["error"].endswith(failure), release)
            self.assertTrue(19 <= timing["hemlock"][case]["ended"] < 24, timing["hemlock"][case])
        gap = by_case["hemlock"]["stream gap 70 s"]
        self.assertEqual(gap["body"], ev[0].decode(), gap)
        self.assertTrue(58 <= timing["hemlock"]["stream gap 70 s"]["ended"] < 66, timing["hemlock"])
        # Rust relays what the workload sent, when it sent it.
        self.assertEqual(by_case["rust"]["buffered headers at 25 s"]["body"], {"content": "ok"})
        self.assertGreaterEqual(timing["rust"]["buffered headers at 25 s"]["ended"], 25)
        self.assertEqual(by_case["rust"]["stream headers at 25 s"]["body"], ev[0].decode())
        self.assertEqual(by_case["rust"]["stream gap 70 s"]["body"], b"".join(ev).decode())
        pieces = timing["rust"]["stream gap 70 s"]["pieces"]
        self.assertLess(pieces[0], 5, pieces)
        self.assertGreaterEqual(pieces[-1], 70, pieces)

    def test_inference_auth_tier(self):
        """The inference tier's auth is the release's, the body
        `_auth_token` included: it still admits the request on both engines.
        Fixed release defect C73 (#42; rust-cp/PARITY.md "Fixed release
        defects"): v0.9.7 forwards that token to the workload inside the
        body, and Rust cuts the member out first. Fixed release defect C77
        #43: Rust forwards the client's own fields but never Authorization
        (the CP's credential field) or the secret; and #37: a stream
        request answered with JSON keeps its JSON type on Rust (the marked
        steps). The workload's request log is asserted per engine: the
        release's must still carry the token, Rust's must not carry it, the
        secret or an Authorization field at all, and with the member removed
        from the release's requests the two logs (request lines and bodies)
        are equal."""
        def scenario(l, extra):
            steps = []
            bearer = {"Authorization": f"Bearer {SECRET}"}
            agent, work = llama_fleet(l, env={"WITCHGRID_SHARED_SECRET": SECRET}, headers=bearer)
            agent.set("/services", 200, [{"profile": "chat", "alive": True, "port": work.port}], method="GET")
            for env in ({"WITCHGRID_SHARED_SECRET": SECRET},
                        {"WITCHGRID_SHARED_SECRET": SECRET, "WITCHGRID_AUTH_PROTECT_INFERENCE": "1"},
                        {"WITCHGRID_AUTH_PROTECT_INFERENCE": "1"}):
                l.stop()
                l.start(**env)
                l.call("POST", "/register", register_body("gpu1", agent.url), bearer)
                steps.append({"env": sorted(env)})
                steps.append(llama_step(l, "POST", "/v1/llama/chat/x", b"{}"))
                steps.append(llama_step(l, "POST", "/v1/llama/chat/x", b"{}",
                                        f"Authorization: Bearer {SECRET}\r\n".encode()))
                steps.append(llama_step(l, "POST", "/v1/llama/chat/x", b"{}", b"Authorization: Bearer wrong\r\n"))
                steps.append(llama_step(l, "POST", "/v1/llama/chat/x",
                                        json.dumps({"_auth_token": SECRET}).encode()))
                steps.append(llama_step(l, "POST", "/v1/llama/chat/x", b'{"stream":true}'))
                if steps[-1]["status"] == 200:
                    body = {"answer": 42}
                    mark_split(extra, steps, "C77 #37",
                               release={"status": 200, "body": body, "headers": {
                                   "cache-control": "no-cache", "content-type": "text/event-stream"}},
                               rust={"status": 200, "body": body, "headers": {
                                   "cache-control": "no-cache", "content-type": "application/json"}})
            with work.lock:
                extra["raw"] = [r.decode("utf-8", "backslashreplace") for r in work.requests]
            extra["upstream"] = upstream_log(l, work)["upstream"]
            steps.append(agent_logs(l, agent))
            return steps
        _, extras = self.run_split(scenario)
        token_body = json.dumps({"_auth_token": SECRET})
        release, rust = extras["hemlock"]["raw"], extras["rust"]["raw"]
        forwarded = [r for r in release if r.endswith("\r\n\r\n" + token_body)]
        # The release oracle keeps its defect: the credential reaches the
        # workload in each of the three envs (it is what admits the request
        # in the second; the first and third do not protect inference).
        self.assertEqual(len(forwarded), 3, release)
        self.assertEqual(len(rust), len(release), (release, rust))
        for request in rust:
            self.assertNotIn(SECRET, request)
            self.assertNotIn("_auth_token", request)
            self.assertNotIn("authorization", request.lower())
        # Everything else is the release's request: the token-only body
        # arrives as `{}`.
        stripped = [r.removesuffix(token_body) + "{}" if r.endswith("\r\n\r\n" + token_body) else r
                    for r in extras["hemlock"]["upstream"]]
        self.assertEqual(extras["rust"]["upstream"], stripped)


class HangingAgent:
    """An agent port that accepts connections and never answers. Records
    each connection's request line, when it was accepted and when the CP
    gave up on it (seconds since `mark()`)."""

    def __init__(self, port):
        self.sock = socket.socket()
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", port))
        self.sock.listen(64)
        self.lock = threading.Lock()
        self.conns = []
        self.open = []
        self.mark()
        threading.Thread(target=self.loop, daemon=True).start()

    def mark(self):
        with self.lock:
            self.t0 = time.monotonic()
            self.conns = []

    def loop(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with self.lock:
                record = {"accepted": time.monotonic() - self.t0, "request": None, "closed": None}
                self.conns.append(record)
                self.open.append(conn)
            threading.Thread(target=self.one, args=(conn, record), daemon=True).start()

    def one(self, conn, record):
        conn.settimeout(600)
        data = b""
        try:
            while True:
                piece = conn.recv(65536)
                if not piece:
                    break
                data += piece
                if record["request"] is None and b"\r\n" in data:
                    record["request"] = data.split(b"\r\n", 1)[0].decode("latin-1")
        except OSError:
            pass
        with self.lock:
            record["closed"] = time.monotonic() - self.t0

    def timeline(self):
        """(request line, seconds the CP waited) per connection, rounded."""
        with self.lock:
            return [(c["request"], None if c["closed"] is None else round(c["closed"] - c["accepted"]))
                    for c in self.conns]

    def close(self):
        # shutdown wakes the accept() blocked in loop(); a bare close leaves
        # the port bound until it returns.
        with contextlib.suppress(OSError):
            self.sock.shutdown(socket.SHUT_RDWR)
        with contextlib.suppress(OSError):
            self.sock.close()
        for conn in self.open:
            with contextlib.suppress(OSError):
                conn.close()


OUTAGE_ANSWER = b'{"answer":42}'
OUTAGE_UPSTREAM_TYPE = "application/json"


def mark_outage_stream(extra, steps, start):
    """C77 #37 at the "stream" read of the outage_reads block starting at
    steps[start] (a proxied 200): the release labels it text/event-stream
    because the request asked to stream; Rust relays the upstream's own
    Content-Type."""
    index = start + 1
    assert steps[index]["case"].endswith(": stream"), steps[index]["case"]
    answer = {"status": 200, "body": json.loads(OUTAGE_ANSWER)}
    mark_split(extra, steps, "C77 #37", index=index,
               release=dict(answer, headers={"cache-control": "no-cache", "content-type": "text/event-stream"}),
               rust=dict(answer, headers={"cache-control": "no-cache", "content-type": OUTAGE_UPSTREAM_TYPE}))


def outage_fleet(l):
    """One GPU node whose agent lists a live `chat` service on the workload,
    with a catalog entry so a cold start can place on it."""
    l.start()
    agent = l.fake("agent")
    work = workload(l, "work")
    # RawWorkload's own answer, spelled out: OUTAGE_UPSTREAM_TYPE is what
    # the Rust CP relays for a streamed request (C77 #37).
    work.act = json_act(200, OUTAGE_ANSWER, OUTAGE_UPSTREAM_TYPE.encode())
    work.ready_in(0)
    agent.answer("/port_check", port_check)
    agent.set("/services", 200, [{"id": "s1", "profile": "chat", "alive": True, "port": work.port}], method="GET")
    agent.set("/services", 200, {"id": "svc-new", "port": work.port}, method="POST")
    heartbeat = register_body("box", agent.url,
                              hardware={"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000}]},
                              models=[catalog_entry("m7", "/models/m7.gguf", 5000)])
    l.call("POST", "/register", heartbeat)
    l.call("POST", "/api/profiles", {"name": "chat", "profile": {
        "binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99}, "context": 8192,
        "kv_type": "f16", "default_port": work.port, "model_alias": "m7"}})
    return agent, work, heartbeat


def outage_reads(l, label):
    """What a client sees for `chat`: routing (buffered and streamed), the
    services listing, resolve and readiness."""
    steps = []
    for request, step in (
        ("buffered", lambda: llama_step(l, "POST", "/v1/llama/chat/x", b"{}")),
        ("stream", lambda: llama_step(l, "POST", "/v1/llama/chat/x", b'{"stream":true}')),
        ("services", lambda: l.call("GET", "/services")),
        ("resolve", lambda: l.call("GET", "/resolve/chat")),
        ("ready", lambda: l.call("GET", "/api/ready/chat")),
    ):
        result = transport_error(step(), "auto-spawn: agent unreachable: ")
        result["case"] = f"{label}: {request}"
        steps.append(result)
    return steps


class AgentOutage(Differential):
    """A10 (1): routing through an agent outage. The workload stays up the
    whole time; only the agent (the CP's source of truth for what runs
    where) goes away, hangs, comes back while its node is stale, and
    heartbeats again."""

    def test_routing_while_the_agent_is_down_hung_stale_and_back(self):
        """The proxied streamed reads (live, after the heartbeat) are pinned
        per engine for the fixed release defect C77 #37 (mark_outage_stream);
        every other step is compared."""
        def scenario(l, extra):
            agent, work, heartbeat = outage_fleet(l)
            steps = outage_reads(l, "live")
            mark_outage_stream(extra, steps, 0)
            routed = len(work.seen())
            # 1. The agent's port is closed; its node is still fresh. The
            #    CP cannot see the live workload, so it tries a cold start on
            #    the same agent, which fails; the listing serves the cache.
            agent.close()
            steps += outage_reads(l, "agent down")
            steps.append({"workload_requests_while_down": len(work.seen()) - routed})
            # 2. The agent accepts and never answers (node kept fresh).
            hung = HangingAgent(agent.port)
            try:
                l.call("POST", "/register", heartbeat)
                hung.mark()
                started = time.monotonic()
                step = transport_error(llama_step(l, "POST", "/v1/llama/chat/x", b"{}", timeout=300),
                                       "auto-spawn: agent unreachable: ")
                extra["hung_route_s"] = round(time.monotonic() - started)
                extra["hung_timeline"] = hung.timeline()
                step["case"] = "agent hung: buffered"
                steps.append(step)
                l.call("POST", "/register", heartbeat)
                hung.mark()
                started = time.monotonic()
                step = l.call("GET", "/services")
                step.update(case="agent hung: services", within_7s=time.monotonic() - started < 7)
                steps.append(step)
            finally:
                hung.close()
            # 3. The agent answers again, but the node has not heartbeated
            #    for longer than the stale window.
            back = Fake("agent", port=agent.port)
            l.fakes.append(back)
            back.answer("/port_check", port_check)
            back.set("/services", 200, [{"id": "s1", "profile": "chat", "alive": True, "port": work.port}],
                     method="GET")
            back.set("/services", 200, {"id": "svc-new", "port": work.port}, method="POST")
            l.execute("update nodes set last_seen_at = datetime('now', '-91 seconds') where node_id = 'box'")
            steps += outage_reads(l, "agent back, node stale")
            # 4. The next heartbeat makes it routable again.
            l.call("POST", "/register", heartbeat)
            back_at = len(steps)
            steps += outage_reads(l, "heartbeat")
            mark_outage_stream(extra, steps, back_at)
            steps.append({"workload_requests_total": len(work.seen())})
            steps.append(agent_logs(l, back))
            return steps
        extras = self.run_concurrently({"outage": scenario})["outage"]
        for engine in ENGINES:
            print(json.dumps({"engine": engine, "hung": extras[engine]}), flush=True)
        # Kept (C44): with an agent that accepts and never answers, each of
        # the release's agent RPCs (libwebsockets, 60 s in the source) gives
        # up after 20 s without response headers, Rust's after the
        # source's 60 s; the listing probe (curl in the release, 6 s) is the
        # same. So a cold start through a hung agent fails after ~66 s on
        # v0.9.7 and ~186 s on Rust, with the same requests in the same order.
        requests = ["GET /services HTTP/1.1", "GET /services HTTP/1.1", "POST /port_check HTTP/1.1",
                    "POST /services HTTP/1.1"]
        self.assertEqual(extras["hemlock"]["hung_timeline"], list(zip(requests, [6, 20, 20, 20])))
        self.assertEqual(extras["rust"]["hung_timeline"], list(zip(requests, [6, 60, 60, 60])))
        self.assertTrue(64 <= extras["hemlock"]["hung_route_s"] <= 70, extras["hemlock"])
        self.assertTrue(184 <= extras["rust"]["hung_route_s"] <= 192, extras["rust"])


class SseBackpressure(Differential):
    """A10 (2), rust-cp difference 17: a streamed (`stream: true`) proxied
    response whose upstream writes 64 MiB as fast as it can to a client
    that reads nothing for 6 s and then drains."""

    TOTAL = 64 * 1048576

    def test_slow_client_on_a_fast_stream(self):
        def rss_mib(pid):
            with open(f"/proc/{pid}/status") as status:
                for line in status:
                    if line.startswith("VmRSS:"):
                        return int(line.split()[1]) // 1024
            return 0

        def scenario(l, extra):
            l.start()
            agent = l.fake("agent")
            work = workload(l, "work")
            agent.set("/services", 200, [{"profile": "chat", "alive": True, "port": work.port}])
            steps = [l.call("POST", "/register", register_body("box", agent.url))]
            event = b"data: " + b"x" * (65536 - 8) + b"\n\n"
            state = {"sent": 0, "finished": False, "error": None}

            def act(_w, conn):
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                try:
                    while state["sent"] < self.TOTAL:
                        conn.sendall(event)
                        state["sent"] += len(event)
                    state["finished"] = True
                except OSError as exc:
                    state["error"] = exc.__class__.__name__
            work.act = act
            baseline = rss_mib(l.proc.pid)
            sock = socket.create_connection(("127.0.0.1", l.port))
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 65536)
            sock.settimeout(60)
            sock.sendall(b"POST /v1/llama/chat/c HTTP/1.1\r\nHost: x\r\nContent-Length: 15\r\n"
                         b"Connection: close\r\n\r\n{\"stream\":true}")
            raw = sock.recv(4096)
            time.sleep(6)
            extra["stalled"] = {"upstream_sent_mib": state["sent"] // 1048576, "upstream_finished": state["finished"],
                                "cp_rss_growth_mib": rss_mib(l.proc.pid) - baseline}
            while True:
                piece = sock.recv(1 << 20)
                if not piece:
                    break
                raw += piece
            sock.close()
            deadline(lambda: state["finished"] or state["error"], limit=30)
            head, _, body = raw.partition(b"\r\n\r\n")
            if b"transfer-encoding: chunked" in head.lower():
                decoded, rest = b"", body
                while rest:
                    size_line, _, rest = rest.partition(b"\r\n")
                    size = int(size_line, 16)
                    if size == 0:
                        break
                    decoded, rest = decoded + rest[:size], rest[size + 2:]
                body = decoded
            steps.append({"status": int(head.split(b" ")[1]), "delivered_all": body == event * (self.TOTAL // len(event)),
                          "upstream_finished": state["finished"], "upstream_error": state["error"]})
            steps.append(upstream_log(l, work))
            return steps
        _, extras = self.run_both(scenario)
        print(json.dumps({"backpressure": extras}), flush=True)
        # Kept (C43, safety): the release reads the upstream as fast as it
        # comes and holds what the client has not taken in memory (the whole
        # 64 MiB is read during the stall, and the CP grows by about that);
        # Rust forwards through a one-slot channel, so the upstream waits on
        # the client (a few MiB of socket buffers) and memory stays flat.
        self.assertEqual(extras["hemlock"]["stalled"]["upstream_sent_mib"], 64)
        self.assertTrue(extras["hemlock"]["stalled"]["upstream_finished"])
        self.assertGreaterEqual(extras["hemlock"]["stalled"]["cp_rss_growth_mib"], 48, extras["hemlock"])
        self.assertLess(extras["rust"]["stalled"]["upstream_sent_mib"], 16, extras["rust"])
        self.assertFalse(extras["rust"]["stalled"]["upstream_finished"])
        self.assertLess(extras["rust"]["stalled"]["cp_rss_growth_mib"], 16, extras["rust"])


# ── declarative layout and measured VRAM ─────────────────────────────

FP_FIELDS = ("binary", "intent", "extra_flags", "model_alias", "default_model", "lora", "share_group",
             "local_service", "context", "kv_type")
RUN_ID = re.compile(r"\b[0-9a-f]{16}\b")
EMBEDDED_TS = re.compile(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d")
# Wall-clock durations a run records; compared as "present".
TIMINGS = ("seconds", "startup_s")


def fingerprint(profile):
    """agent/fingerprint.hml profile_fingerprint for integer/string/bool
    profiles (what a v0.9.7 agent stamps on each /services row)."""
    sub = {}
    for name in FP_FIELDS:
        value = profile.get(name)
        if value is None or (name == "extra_flags" and value == []) or (name == "intent" and value == {}):
            continue
        sub[name] = value
    canonical = json.dumps(sub, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(canonical.encode()).hexdigest()[:16]


def scrub(value):
    """Normalize what differs run to run: run ids, timestamps inside
    strings and recorded durations."""
    if isinstance(value, Step):
        return value.remap(scrub)
    if isinstance(value, dict):
        return {k: ("<timing>" if k in TIMINGS and v is not None else scrub(v)) for k, v in value.items()}
    if isinstance(value, list):
        return [scrub(v) for v in value]
    if isinstance(value, str):
        return EMBEDDED_TS.sub("<ts>", RUN_ID.sub("<run>", value))
    return value


class FleetAgent:
    """A stateful fake agent: GET /services lists what it runs, GET /vram
    attributes memory per GPU, POST /services starts (listing the requested
    port, stamping the inline profile's fingerprint), POST /services/stop
    removes and reports. `sizes` maps profile → MB per GPU."""

    def __init__(self, l, name, gpus, sizes):
        self.fake = l.fake(name)
        self.name = name
        self.gpus = gpus
        self.sizes = sizes
        self.services = []
        self.count = 0
        self.refuse = set()
        self.lock = threading.Lock()
        self.fake.answer("/services", lambda _: (200, self.listing()), method="GET")
        self.fake.answer("/vram", lambda _: (200, self.vram()), method="GET")
        self.fake.answer("/services", self.spawn, method="POST")
        self.fake.answer("/services/stop", self.stop, method="POST")
        self.fake.answer("/port_check", port_check, method="POST")

    @property
    def url(self):
        return self.fake.url

    def run(self, profile_name, profile, port, gpus, mb=None, **extra):
        size = self.sizes.get(profile_name, 1000) if mb is None else mb
        with self.lock:
            self.count += 1
            entry = {"id": f"{self.name}-{profile_name}-{self.count}", "profile": profile_name, "port": port,
                     "gpus": gpus, "state": "running", "alive": True, "profile_fp": fingerprint(profile),
                     "binary": profile.get("binary", "llama-server"), "model_path": extra.pop("model", None),
                     "vram_mb": {str(g): size for g in gpus}, "vram_total_mb": size * len(gpus)}
            entry.update(extra)
            self.services.append(entry)
            return entry

    def listing(self):
        with self.lock:
            return json.loads(json.dumps(self.services))

    def vram(self):
        with self.lock:
            out = []
            for g in self.gpus:
                held = sum(int(e["vram_mb"].get(str(g["index"]), 0)) for e in self.services)
                used = g["other_mb"] + held
                out.append({"index": g["index"], "name": "fake", "total_mb": g["total_mb"], "used_mb": used,
                            "free_mb": g["total_mb"] - used, "other_mb": g["other_mb"]})
            return {"gpus": out}

    def spawn(self, text):
        body = json.loads(text)
        if body["profile_name"] in self.refuse:
            return 500, {"error": "spawn died"}
        entry = self.run(body["profile_name"], body["profile"], body["port"], body["gpus"], model=body.get("model"))
        return 200, {"id": entry["id"], "port": entry["port"], "state": "starting"}

    def stop(self, text):
        wanted = json.loads(text).get("id")
        with self.lock:
            for e in self.services:
                if e["id"] == wanted:
                    self.services.remove(e)
                    return 200, {"found": True, "gone": True, "id": wanted, "signal": "TERM"}
        return 404, {"error": "not found"}


def healthy_workload(l, name):
    fake = l.fake(name)
    fake.set("/health", 200, {"status": "ok"})
    return fake


LAYOUT_PROFILES = {
    "chat": {"binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99}, "context": 8192,
             "kv_type": "f16", "model_alias": "m7"},
    "embed": {"binary": "llama-server", "intent": {"context": 2048}, "vram_mb": 2000, "model_alias": "m7"},
    "img": {"binary": "sd-server", "vram_mb": 6000},
    "noport": {"binary": "llama-server", "vram_mb": 10},
}


def layout_fleet(l, headers=None, **env):
    """Node `a` (two 24 GB cards) running `chat` on GPU 0, node `b` (one
    12 GB card), healthy workloads for every profile's default port, and
    one workload that never answers /health (`sick`). `headers` go on the
    setup calls (a bearer when `env` sets a secret)."""
    l.start(**env)
    a = FleetAgent(l, "a", [{"index": 0, "total_mb": 24000, "other_mb": 500},
                            {"index": 1, "total_mb": 24000, "other_mb": 400}],
                   {"chat": 7000, "embed": 2000, "img": 6000, "sick": 1000})
    b = FleetAgent(l, "b", [{"index": 0, "total_mb": 12000, "other_mb": 300}],
                   {"chat": 7000, "embed": 2000, "img": 6000, "sick": 1000})
    work = {name: healthy_workload(l, f"w-{name}") for name in ("chat", "chat2", "embed", "img")}
    sick = l.fake("w-sick")
    profiles = dict(LAYOUT_PROFILES)
    for name in ("chat", "embed", "img"):
        profiles[name] = dict(profiles[name], default_port=work[name].port)
    profiles["sick"] = {"binary": "llama-server", "vram_mb": 1000, "default_port": sick.port}
    for name, profile in profiles.items():
        l.call("POST", "/api/profiles", {"name": name, "profile": profile}, headers)
    hw = {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 16500}, {"index": 1, "total_mb": 24000,
                                                                         "free_mb": 23600}]}
    l.call("POST", "/register", register_body("a", a.url, hardware=hw,
                                              models=[catalog_entry("m7", "/models/m7.gguf", 5000)]), headers)
    l.call("POST", "/register", register_body("b", b.url, hardware={
        "gpus": [{"index": 0, "total_mb": 12000, "free_mb": 11700}]},
        models=[catalog_entry("m7", "/srv/m7.gguf", 5000)]), headers)
    a.run("chat", profiles["chat"], work["chat"].port, [0], model="/models/m7.gguf")
    return a, b, work, sick, profiles


def entry(profile, node, gpus, port=None, **extra):
    out = {"profile": profile, "node_id": node, "gpus": gpus}
    if port is not None:
        out["port"] = port
    out.update(extra)
    return out


def name_ports(l, value):
    """Ports written as "port N" (not ":N") in layout messages."""
    if isinstance(value, Step):
        return value.remap(lambda v: name_ports(l, v))
    if isinstance(value, dict):
        return {k: name_ports(l, v) for k, v in value.items()}
    if isinstance(value, list):
        return [name_ports(l, v) for v in value]
    if isinstance(value, str):
        for port, name in l.names.items():
            value = value.replace(f"port {port} ", f"port <port:{name}> ")
    return value


def layout_call(l, method, path, body=None):
    # An apply waits for its run (up to the request's wait_s).
    step = l.call(method, path, body, timeout=150)
    step["request"] = scrub(step["request"])
    step["body"] = name_ports(l, scrub(step["body"]))
    if step["status"] == 202 and isinstance(step["body"], dict):
        # Whether the background run has written its plan or first log
        # entry by the first poll is a race in both engines.
        step["body"] = {k: v for k, v in step["body"].items() if k in ("run_id", "status", "note")}
    return step


def run_rows(l):
    rows = []
    with l.db() as db:
        for r in db.execute("select * from layout_runs order by started_at, rowid"):
            r = dict(r)
            for k in ("request_json", "plan_json", "log_json", "result_json"):
                if r[k] is not None:
                    r[k] = json.loads(r[k])
            r["finished"] = r.pop("finished_at") is not None
            rows.append(r)
    return scrub(l.normalize(rows))


def wait_for_run(l, run_id, limit=90):
    def finished():
        status, _, _, data = request(l.port, "GET", f"/api/layout/runs/{run_id}")
        return status == 200 and json.loads(data)["status"] != "running"
    deadline(finished, limit=limit)


class Layout(Differential):
    def test_document_and_plan_golden_cases(self):
        def scenario(l, _):
            a, b, work, sick, profiles = layout_fleet(l)
            steps = [layout_call(l, "GET", "/api/layout")]
            chat_here = entry("chat", "a", [0], work["chat"].port)
            plans = [
                # No-op: already there, pins left alone.
                {"desired": [chat_here], "pin": False},
                # The same layout writes the pin (a profile patch only).
                {"desired": [chat_here]},
                # Port defaults to the running instance's on the same node.
                {"desired": [entry("chat", "a", [0])], "pin": False},
                # Move to the other card (same port: stop, then start).
                {"desired": [entry("chat", "a", [1])], "pin": False},
                # Move to another node (new copy first).
                {"desired": [entry("chat", "b", [0], work["chat2"].port)], "pin": False},
                # Start more; sd-server's default startup is 20 s.
                {"desired": [chat_here, entry("img", "a", [1]), entry("embed", "b", [0])]},
                # Infeasible: request vram_mb on top of what runs.
                {"desired": [chat_here, entry("img", "a", [0], vram_mb=20000)]},
                {"desired": [chat_here, entry("img", "a", [0, 1], vram_mb={"0": 15000, "1": 9000})]},
                # A smaller margin makes it fit.
                {"desired": [chat_here, entry("img", "a", [0], vram_mb=15000)], "margin_mb": 0},
                {"desired": [chat_here, entry("img", "a", [0], vram_mb=15000)], "margin_mb": 1500},
                # A profile patch that changes the process restarts it.
                {"desired": [chat_here], "profile_patches": {"chat": {"intent": {"context": 4096}}}},
                # A patch that only edits bookkeeping does not.
                {"desired": [chat_here], "profile_patches": {"chat": {"description": "x", "pin": None}},
                 "pin": False},
                # Patches for unlisted profiles, and a "full profile" patch.
                {"desired": [], "profile_patches": {"img": {"vram_mb": 5000}, "embed": profiles["embed"]}},
                # keep_unlisted false stops what is not listed.
                {"desired": [entry("embed", "b", [0])], "keep_unlisted": False},
                {"desired": [], "keep_unlisted": False, "pin": False},
                # Two services swapping onto each other's ports park one.
                {"desired": [entry("chat", "a", [1], work["img"].port), entry("img", "a", [0], work["chat"].port)],
                 "pin": False},
            ]
            for body in plans:
                steps.append(layout_call(l, "POST", "/api/layout/plan", body))
            invalid = [
                "nope", "", "null", "[1]", "5", {}, {"desired": {}}, {"desired": [5]},
                {"desired": [{"node_id": "a", "gpus": []}]},
                {"desired": [entry("chat", "a", [0]), entry("chat", "b", [0])]},
                {"desired": [{"profile": "chat", "node_id": "", "gpus": []}]},
                {"desired": [{"profile": "chat", "node_id": "a"}]},
                {"desired": [entry("chat", "a", [-1])]},
                {"desired": [entry("chat", "a", [0], 80)]},
                {"desired": [entry("chat", "a", [0], 9000), entry("img", "a", [1], 9000)]},
                {"desired": [entry("chat", "a", [0], vram_mb="x")]},
                {"desired": [], "profile_patches": []},
                {"desired": [], "margin_mb": -1},
                {"desired": [entry("ghost", "a", [0])]},
                {"desired": [], "profile_patches": {"ghost": {}}},
                {"desired": [entry("chat", "zz", [0])]},
                {"desired": [entry("chat", "a", [5])]},
                {"desired": [entry("noport", "a", [0])]},
                {"desired": [entry("chat", "a", [0], a.fake.port)]},
                {"desired": [chat_here], "profile_patches": {"chat": 5}},
                {"desired": [chat_here], "profile_patches": {"chat": {"binary": "vllm"}}},
                {"desired": [chat_here], "profile_patches": {"chat": {"pin": {"node_id": "a"}}}, "pin": False},
            ]
            for body in invalid:
                steps.append(layout_call(l, "POST", "/api/layout/plan", body))
            # A live node whose agent does not answer makes plans unsafe; the
            # document still lists its cached services.
            dead = available_port()
            l.names[dead] = "dead"
            l.call("POST", "/register", register_body("c", f"http://127.0.0.1:{dead}"))
            l.execute("insert into node_services_cache values ('c', ?, datetime('now'))",
                      (json.dumps([{"id": "c1", "profile": "img", "port": 1, "gpus": [0],
                                    "vram_mb": {"0": 5}}]),))
            steps.append(layout_call(l, "GET", "/api/layout"))
            steps.append(layout_call(l, "POST", "/api/layout/plan", {"desired": [chat_here]}))
            steps.append(tables(l, ("profiles", "select name, profile_json, version from profiles "
                                                "where name in ('chat', 'embed', 'img') order by name")))
            steps.append(agent_logs(l, a.fake, b.fake))
            return steps
        self.run_both(scenario)

    def test_document_shapes_shared_servers_and_stopping_processes(self):
        def scenario(l, _):
            a, b, work, sick, profiles = layout_fleet(l)
            shared = {"binary": "llama-server", "share_group": "grp", "lora": "/l/a.gguf",
                      "intent": {"context": 8192, "parallel_slots": 1}, "context": 8192, "kv_type": "f16",
                      "model_alias": "m7", "default_port": work["embed"].port}
            shared_b = dict(shared, lora="/l/b.gguf", default_port=work["img"].port)
            l.call("POST", "/api/profiles", {"name": "sa", "profile": shared})
            l.call("POST", "/api/profiles", {"name": "sb", "profile": shared_b})
            b.run("shared:grp", {}, 18500, [0], mb=6000, model="/srv/m7.gguf",
                  shared={"role": "server", "group": "grp", "adapters": ["/l/a.gguf"], "slots": 1,
                          "ctx_per_slot": 8192, "members": [{"profile": "sa", "fp": fingerprint(shared)}]})
            server_id = b.services[-1]["id"]
            b.run("sa", shared, work["embed"].port, [0], mb=0,
                  shared={"role": "member", "group": "grp", "server_id": server_id, "adapters": ["/l/a.gguf"]})
            a.run("img", profiles["img"], 18600, [1], mb=3000, state="stopping")
            a.run("embed", profiles["embed"], 18601, [], mb=0, state="failed")
            a.run("chat", profiles["chat"], work["chat2"].port, [1], mb=500)
            steps = [layout_call(l, "GET", "/api/layout")]
            for body in (
                {"desired": [entry("sa", "b", [0]), entry("sb", "b", [0])], "pin": False},
                {"desired": [entry("sa", "b", [0]), entry("sb", "b", [0])],
                 "profile_patches": {"sa": {"intent": {"context": 4096}}}, "pin": False},
                {"desired": [entry("chat", "a", [0])], "pin": False},
                {"desired": [entry("img", "a", [1], 18600)], "pin": False},
                {"desired": [entry("chat", "a", [0])], "keep_unlisted": False, "pin": False},
            ):
                steps.append(layout_call(l, "POST", "/api/layout/plan", body))
            steps.append(agent_logs(l, a.fake, b.fake))
            return steps
        self.run_both(scenario)

    def test_apply_happy_path_pins_and_runs(self):
        def scenario(l, _):
            a, b, work, sick, profiles = layout_fleet(l)
            target = [entry("chat", "a", [1]), entry("embed", "b", [0])]
            steps = [
                layout_call(l, "POST", "/api/layout/apply", "nope"),
                layout_call(l, "POST", "/api/layout/apply", {"desired": target}),
                layout_call(l, "POST", "/api/layout/apply", {"desired": target, "confirm": 1}),
                layout_call(l, "POST", "/api/layout/apply", {"desired": {}, "confirm": True}),
                layout_call(l, "POST", "/api/layout/apply", "[1]"),
                layout_call(l, "GET", "/api/layout/runs/"),
                layout_call(l, "GET", "/api/layout/runs/nope"),
            ]
            applied = layout_call(l, "POST", "/api/layout/apply",
                                  {"desired": target, "confirm": True, "health_timeout_s": 5, "wait_s": 60})
            steps.append(applied)
            # Already there: a no-op run.
            steps.append(layout_call(l, "POST", "/api/layout/apply",
                                     {"desired": target, "confirm": True, "wait_s": 60}))
            # A plan that fails before changing anything.
            steps.append(layout_call(l, "POST", "/api/layout/apply",
                                     {"desired": [entry("ghost", "a", [0])], "confirm": True, "wait_s": 60}))
            steps.append(layout_call(l, "GET", "/api/layout/runs/"))
            steps.append(layout_call(l, "GET", "/api/layout"))
            steps.append(tables(l, ("profiles", "select name, profile_json, version from profiles "
                                                "where name in ('chat', 'embed') order by name"),
                                ("startup", "select key, fp, total_mb, startup_s is not null as timed "
                                            "from profile_vram order by key")))
            steps.append({"runs": run_rows(l)})
            steps.append(agent_logs(l, a.fake, b.fake))
            return steps
        self.run_both(scenario)

    def test_apply_rolls_back_when_health_never_comes(self):
        def scenario(l, _):
            a, b, work, sick, profiles = layout_fleet(l)
            # sick starts but never answers /health: the run stops it and
            # reverts the chat patch and both pins.
            body = {"desired": [entry("chat", "a", [0], work["chat"].port), entry("sick", "a", [1])],
                    "profile_patches": {"chat": {"description": "patched"}}, "confirm": True,
                    "health_timeout_s": 2, "wait_s": 60}
            steps = [layout_call(l, "POST", "/api/layout/apply", body)]
            # A refused spawn also rolls back.
            b.refuse.add("embed")
            steps.append(layout_call(l, "POST", "/api/layout/apply",
                                     {"desired": [entry("embed", "b", [0])], "confirm": True, "wait_s": 60}))
            steps.append(tables(l, ("profiles", "select name, profile_json, version from profiles "
                                                "where name in ('chat', 'sick', 'embed') order by name")))
            steps.append({"runs": run_rows(l)})
            steps.append({"sick_probes": len(sick.seen("/health"))})
            steps.append(agent_logs(l, a.fake, b.fake))
            return steps
        self.run_both(scenario)

    def test_apply_cross_node_move_converges_on_rust_c66(self):
        """Fixed release defect (C66, issue #46; rust-cp/PARITY.md "Fixed
        release defects"): the v0.9.7 planner treats a profile's first listed
        instance (nodes in node_id order) as current and later ones as
        extras. After a make-before-break move to a node sorting after the
        old one, the next plan stops the new copy, the one after starts it
        again, and so on until LAYOUT_MAX_ITERATIONS, then the run rolls
        back ("did not converge"). The Rust planner treats the instance
        already where the layout wants it as current: start on b, health
        check, stop the old copy on a, a no-op plan, done. Same scenario on
        both engines, asserted per engine; the apply's 202 answer must still
        be the release's."""
        def scenario(l):
            a, b, work, sick, profiles = layout_fleet(l)
            body = {"desired": [entry("chat", "b", [0], work["chat2"].port)], "confirm": True,
                    "health_timeout_s": 2, "wait_s": 0}
            steps = [layout_call(l, "POST", "/api/layout/apply", body)]
            with l.db() as db:
                run_id = db.execute("select id from layout_runs").fetchone()[0]
            wait_for_run(l, run_id, limit=400)
            with l.db() as db:
                profile = json.loads(db.execute("select profile_json from profiles where name = 'chat'")
                                     .fetchone()[0])
            runs = run_rows(l)
            for run in runs:
                log = run.pop("log_json")
                run["ops"] = [(e.get("op"), e.get("node_id"), e.get("ok")) for e in log]
                run["last_error"] = log[-1].get("error") if log else None
                result = run.pop("result_json")
                run["result"] = {k: result.get(k) for k in ("ok", "error", "rollback")}
            chat = {name: [(e["port"], e["state"]) for e in agent.listing() if e["profile"] == "chat"]
                    for name, agent in (("a", a), ("b", b))}
            return {"apply": steps, "pin": profile.get("pin"), "runs": runs, "chat": chat,
                    "chat2_port": work["chat2"].port}
        transcripts = {}
        for engine in ENGINES:
            with lab(engine) as instance:
                transcripts[engine] = scenario(instance)
        print(json.dumps(transcripts, sort_keys=True, default=show), flush=True)
        hemlock, rust = transcripts["hemlock"], transcripts["rust"]
        # The apply's own answer (202 + run id) is the release's.
        assert_steps(self, hemlock["apply"], rust["apply"], "cross-node move apply")
        # The release oracle keeps its defect: the b copy is stopped and
        # started again until the 60-step cap, then the run rolls back.
        self.assertEqual(len(hemlock["runs"]), 1, hemlock["runs"])
        h = hemlock["runs"][0]
        self.assertEqual(h["status"], "rolled_back", h)
        self.assertTrue(h["finished"], h)
        self.assertEqual(h["result"]["ok"], False, h)
        self.assertEqual(h["result"]["error"], "did not converge", h)
        self.assertEqual(len(h["ops"]), 61, h["ops"])
        self.assertIn("gave up after", h["last_error"] or "", h)
        self.assertGreaterEqual(h["ops"].count(("start", "b", True)), 2, h["ops"])
        self.assertGreaterEqual(h["ops"].count(("stop", "b", True)), 2, h["ops"])
        # Rust converges: new copy started on b, old copy on a stopped, done.
        self.assertEqual(len(rust["runs"]), 1, rust["runs"])
        r = rust["runs"][0]
        self.assertEqual(r["status"], "done", r)
        self.assertTrue(r["finished"], r)
        self.assertEqual(r["result"]["ok"], True, r)
        self.assertIsNone(r["result"]["error"], r)
        self.assertIsNone(r["last_error"], r)
        moves = [op for op in r["ops"] if op[0] != "patch_profile"]
        self.assertEqual(moves, [("start", "b", True), ("stop", "a", True)], r["ops"])
        self.assertLessEqual(len(r["ops"]), 3, r["ops"])
        self.assertTrue(all(ok for _, _, ok in r["ops"]), r["ops"])
        self.assertEqual(rust["chat"], {"a": [], "b": [(rust["chat2_port"], "running")]}, rust["chat"])
        self.assertEqual(rust["pin"], {"node_id": "b", "gpus": [0], "port": rust["chat2_port"]}, rust)

    def test_apply_in_background_and_busy_runs(self):
        """Background runs, the busy guard and the run reads are the
        release's, but for `GET /api/layout/runs/{id}?x=1` (fixed release
        defect C79 #21: the release looks up `id?x=1`). Fixed release defect (C67, issue #47; rust-cp/PARITY.md
        "Fixed release defects"): v0.9.7 reads `wait_s` with i32() only
        after it has created and started the run, so `"soon"` answers 500
        while the run goes ahead. Rust refuses it with a 400 before any run
        row exists: no second run, no agent traffic. Same scenario on both
        engines, the refused apply asserted per engine."""
        def scenario(l):
            a, b, work, sick, profiles = layout_fleet(l)
            body = {"desired": [entry("sick", "a", [1])], "confirm": True, "health_timeout_s": 3,
                    "wait_s": 0, "pin": False}
            first = layout_call(l, "POST", "/api/layout/apply", body)
            steps = [first, layout_call(l, "POST", "/api/layout/apply", dict(body, wait_s=1))]
            with l.db() as db:
                run_id = db.execute("select id from layout_runs").fetchone()[0]
            wait_for_run(l, run_id)
            steps.append(layout_call(l, "GET", f"/api/layout/runs/{run_id}"))
            # C79 #21, asserted per engine below.
            query = layout_call(l, "GET", f"/api/layout/runs/{run_id}?x=1")
            steps.append({"runs": run_rows(l)})
            steps.append(agent_logs(l, a.fake, b.fake))
            marks = [len(a.fake.log()), len(b.fake.log())]
            soon = layout_call(l, "POST", "/api/layout/apply",
                               {"desired": [entry("chat", "a", [0])], "confirm": True, "pin": False,
                                "wait_s": "soon"})
            with l.db() as db:
                ids = [r[0] for r in db.execute("select id from layout_runs order by rowid")]
            if len(ids) > 1:
                wait_for_run(l, ids[-1])
            # Settle: a run the release started in the background gets to
            # its agent calls.
            time.sleep(1)
            traffic = agent_traffic(l, [a.fake, b.fake], marks)
            return {"steps": steps, "soon": soon, "runs": run_rows(l), "traffic": traffic,
                    "query": query, "plain": steps[2]}
        transcripts = {}
        for engine in ENGINES:
            with lab(engine) as instance:
                transcripts[engine] = scenario(instance)
        print(json.dumps(transcripts, sort_keys=True, default=show), flush=True)
        hemlock, rust = transcripts["hemlock"], transcripts["rust"]
        # Everything up to the refused apply is the release's.
        assert_steps(self, hemlock["steps"], rust["steps"], "background runs and busy guard")
        first_run = hemlock["steps"][-2]["runs"]
        self.assertEqual(len(first_run), 1, first_run)
        # The release oracle keeps its defect: a 500, and the run it had
        # already started finishes on its own.
        self.assertEqual(hemlock["soon"]["status"], 500, hemlock["soon"])
        self.assertEqual(len(hemlock["runs"]), 2, hemlock["runs"])
        self.assertEqual(hemlock["runs"][1]["request_json"]["wait_s"], "soon", hemlock["runs"])
        self.assertNotEqual(hemlock["runs"][1]["status"], "running", hemlock["runs"])
        self.assertTrue(hemlock["runs"][1]["finished"], hemlock["runs"])
        # Rust (C67): a 400 in the CP's error shape, no run row, no agent call.
        self.assertEqual(rust["soon"]["status"], 400, rust["soon"])
        self.assertEqual(rust["soon"]["body"], {"error": "wait_s must be an integer (seconds)"}, rust["soon"])
        self.assertEqual(len(rust["runs"]), 1, rust["runs"])
        assert_steps(self, [{"runs": hemlock["runs"][:1]}], [{"runs": rust["runs"]}], "runs after the refusal")
        self.assertEqual(rust["traffic"], {"a": [], "b": []}, rust["traffic"])
        # C79 #21: the release looks up the run "<id>?x=1" (404); Rust
        # answers as without the query.
        self.assertEqual(answer_of(hemlock["query"]), c79_query("no such run: <run>?x=1"))
        self.assertEqual(answer_of(rust["plain"])["status"], 200, rust["plain"])
        self.assertEqual(answer_of(rust["query"]), answer_of(rust["plain"]))

    def test_apply_refuses_out_of_range_health_timeout_on_rust_c69(self):
        """Fixed release defect (C69, issue #49; rust-cp/PARITY.md "Fixed
        release defects"): v0.9.7 takes any `health_timeout_s`, so a huge
        one holds the run (and the busy guard) for as long as it says, and
        a negative one fails every start. Rust answers 400 before a run
        exists for anything outside 1-3600 s; the bound itself is accepted.
        The release is only asserted to start a run (it is not waited for:
        a run with health_timeout_s 10**9 never finishes)."""
        bound = {"error": "health_timeout_s must be an integer 1-3600 (seconds)"}
        def scenario(l):
            a, b, work, sick, profiles = layout_fleet(l)
            # First, while the fleet is as layout_fleet left it: the bound
            # itself is accepted and the run goes to its end.
            ok = layout_call(l, "POST", "/api/layout/apply",
                             {"desired": [entry("chat", "a", [0])], "confirm": True, "pin": False,
                              "wait_s": 60, "health_timeout_s": 3600})
            out = []
            for value in (10 ** 9, 3601, -1):
                # A release run still waiting out its timeout would hold the
                # busy guard: finish it by hand.
                l.execute("update layout_runs set status = 'failed' where status = 'running'")
                body = {"desired": [entry("sick", "a", [1])], "confirm": True, "pin": False, "wait_s": 0,
                        "health_timeout_s": value}
                step = layout_call(l, "POST", "/api/layout/apply", body)
                with l.db() as db:
                    count = db.execute("select count(*) from layout_runs").fetchone()[0]
                out.append((value, step, count))
            return {"refused": out, "bound": ok}
        transcripts = {}
        for engine in ENGINES:
            with lab(engine) as instance:
                transcripts[engine] = scenario(instance)
        print(json.dumps(transcripts, sort_keys=True, default=show), flush=True)
        hemlock, rust = transcripts["hemlock"], transcripts["rust"]
        # At the bound both engines run the apply to the same end.
        assert_steps(self, [hemlock["bound"]], [rust["bound"]], "health_timeout_s 3600")
        self.assertEqual(rust["bound"]["status"], 200, rust["bound"])
        for index, (value, step, count) in enumerate(hemlock["refused"]):
            # The release oracle keeps its defect: it creates and starts a
            # run whatever the value.
            self.assertNotEqual(step["status"], 400, (value, step))
            self.assertEqual(count, index + 2, value)
        for value, step, count in rust["refused"]:
            # Rust (C69): a 400 in the CP's error shape, before any run row.
            self.assertEqual(step["status"], 400, (value, step))
            self.assertEqual(step["body"], bound, value)
            self.assertEqual(count, 1, value)

    def test_apply_health_wait_is_wall_clock_bounded_on_rust_c70(self):
        """Fixed release defect (C70, issue #45; rust-cp/PARITY.md "Fixed
        release defects"): v0.9.7 counts `health_timeout_s` probes, not
        seconds, and each probe may take its whole 5 s client timeout. Against
        a workload that accepts the connection and never answers, a 3 s
        health wait lasts ~3 x (5 s + 1 s) on the release. Rust ends it at
        3 s. Same scenario on both engines, the run's outcome compared and
        its duration asserted per engine."""
        budget, probe = 3, 5

        def scenario(l):
            a, b, work, sick, profiles = layout_fleet(l)
            # Accepted by the kernel (listen backlog), never read or answered.
            hang = socket.socket()
            hang.bind(("127.0.0.1", 0))
            hang.listen(32)
            l.names[hang.getsockname()[1]] = "w-hang"
            try:
                l.call("POST", "/api/profiles", {"name": "hang", "profile": {
                    "binary": "llama-server", "vram_mb": 1000, "model_alias": "m7",
                    "default_port": hang.getsockname()[1]}})
                body = {"desired": [entry("chat", "a", [0], work["chat"].port), entry("hang", "a", [1])],
                        "confirm": True, "pin": False, "health_timeout_s": budget, "wait_s": 120}
                started = time.monotonic()
                step = layout_call(l, "POST", "/api/layout/apply", body)
                elapsed = time.monotonic() - started
            finally:
                hang.close()
            return {"apply": step, "runs": run_rows(l), "elapsed": elapsed}
        transcripts = {}
        for engine in ENGINES:
            with lab(engine) as instance:
                transcripts[engine] = scenario(instance)
        print(json.dumps(transcripts, sort_keys=True, default=show), flush=True)
        hemlock, rust = transcripts["hemlock"], transcripts["rust"]
        # The outcome is the release's: the start never became healthy and
        # the run rolled back.
        assert_steps(self, [hemlock["apply"], {"runs": hemlock["runs"]}],
                     [rust["apply"], {"runs": rust["runs"]}], "hanging health wait")
        self.assertEqual(len(rust["runs"]), 1, rust["runs"])
        self.assertNotEqual(rust["runs"][0]["status"], "completed", rust["runs"])
        self.assertIn(f"did not become healthy within {budget}s", json.dumps(rust["runs"]))
        # The release oracle keeps its defect: the wait outlasts the budget
        # plus a whole probe timeout.
        self.assertGreater(hemlock["elapsed"], budget + probe, hemlock["elapsed"])
        # Rust (C70): the wait ends at its budget; the apply (spawn, wait,
        # rollback) ends within budget + one probe timeout.
        self.assertGreaterEqual(rust["elapsed"], budget, rust["elapsed"])
        self.assertLess(rust["elapsed"], budget + probe, rust["elapsed"])


class ProfileVram(Differential):
    def test_measurements_est_mb_refresh_and_sizing(self):
        def scenario(l, _):
            l.start(WITCHGRID_MEASURE_MIN_UPTIME_S="10")
            a = FleetAgent(l, "a", [{"index": 0, "total_mb": 24000, "other_mb": 500},
                                    {"index": 1, "total_mb": 24000, "other_mb": 400}], {})
            work = healthy_workload(l, "w-chat")
            chat = dict(LAYOUT_PROFILES["chat"], default_port=work.port)
            gguf = l.root / "models/tiny.gguf"
            write_tiny_gguf(gguf)
            path_profile = {"binary": "llama-server", "intent": {"context": 4096}, "kv_type": "f16",
                            "default_model": str(gguf), "default_port": 18300}
            profiles = {"chat": chat, "img": dict(LAYOUT_PROFILES["img"], default_port=18301),
                        "pathy": path_profile, "cpu": dict(chat, intent={"gpu_layers": 0}),
                        "sa": {"binary": "llama-server", "share_group": "grp", "lora": "/l/a.gguf",
                               "intent": {"context": 4096, "parallel_slots": 1}, "model_alias": "m7",
                               "default_port": 18400}}
            for name, profile in profiles.items():
                l.call("POST", "/api/profiles", {"name": name, "profile": profile})
            hw = {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 10000},
                           {"index": 1, "total_mb": 24000, "free_mb": 20000}]}

            def svram(chat_mb, uptime=100, chat_fp=None):
                return [
                    {"id": "s1", "profile": "chat", "port": work.port, "state": "running", "gpus": [0],
                     "vram_mb": {"0": chat_mb}, "vram_total_mb": chat_mb, "uptime_s": uptime,
                     "profile_fp": chat_fp or fingerprint(chat)},
                    {"id": "s2", "profile": "pathy", "port": 18300, "state": "running", "gpus": [1],
                     "vram_mb": {"1": 900}, "vram_total_mb": 900, "uptime_s": uptime,
                     "profile_fp": fingerprint(path_profile)},
                    {"id": "s3", "profile": "img", "port": 18301, "state": "running", "gpus": [1],
                     "vram_mb": {"1": 4000}, "vram_total_mb": 4000, "uptime_s": uptime,
                     "profile_fp": fingerprint(profiles["img"])},
                    {"id": "s4", "profile": "shared:grp", "port": 18500, "state": "running", "gpus": [1],
                     "vram_mb": {"1": 3000}, "vram_total_mb": 3000, "uptime_s": uptime,
                     "members": [{"profile": "sa", "fp": fingerprint(profiles["sa"])}]},
                    {"id": "s5", "profile": "ghost", "port": 1, "state": "running", "gpus": [0],
                     "vram_mb": {"0": 10}, "vram_total_mb": 10, "uptime_s": uptime, "profile_fp": "f"},
                ]
            query = ("profile_vram", "select key, fp, node_id, gpus_json, vram_json, total_mb, startup_s, "
                                     "est_mb, measured_at from profile_vram order by key")
            # pathy's default_model is under each lab's private root, so its
            # fingerprint differs per engine; name it instead.
            path_fp = fingerprint(path_profile)

            def vram_rows():
                out = tables(l, query)
                for row in out["profile_vram"]:
                    if row["fp"] == path_fp:
                        row["fp"] = "<fingerprint of pathy>"
                return out
            # First register: no catalog yet when measurements are recorded,
            # so only the path profile (GGUF readable by the CP) gets est_mb.
            steps = [l.call("POST", "/register", register_body(
                "a", a.url, hardware=hw, service_vram=svram(6800),
                models=[catalog_entry("m7", "/models/m7.gguf", 5000)]))]
            steps.append(vram_rows())
            # Heartbeat: the catalog is there now; a smaller reading keeps the peak.
            steps.append(l.call("POST", "/register", register_body(
                "a", a.url, hardware=hw, service_vram=svram(6500),
                models=[catalog_entry("m7", "/models/m7.gguf", 5000)])))
            steps.append(vram_rows())
            # A larger one raises it; too young and fingerprint-less are skipped.
            steps.append(l.call("POST", "/register", register_body(
                "a", a.url, hardware=hw, service_vram=svram(7200) + [
                    {"id": "s6", "profile": "img", "state": "running", "vram_total_mb": 1, "uptime_s": 1,
                     "profile_fp": "young"},
                    {"id": "s7", "profile": "nofp", "state": "running", "vram_total_mb": 1, "uptime_s": 100}],
                models=[catalog_entry("m7", "/models/m7.gguf", 5000)])))
            steps.append(vram_rows())
            # Sizing: the listing shows chat below its recorded peak.
            a.run("chat", chat, work.port, [0], mb=5000, model="/models/m7.gguf")
            for body in (
                {"desired": [entry("chat", "a", [0])], "pin": False},
                {"desired": [entry("chat", "a", [0, 1])], "pin": False},
                {"desired": [entry("chat", "a", [1])], "pin": False,
                 "profile_patches": {"chat": {"intent": {"context": 4096}}}},
                {"desired": [entry("pathy", "a", [0]), entry("img", "a", [1]), entry("cpu", "a", [])],
                 "pin": False},
                {"desired": [entry("sa", "a", [1])], "pin": False},
                {"desired": [entry("sa", "a", [0])], "pin": False},
                {"desired": [entry("chat", "a", [1], vram_mb=100)], "pin": False},
            ):
                steps.append(layout_call(l, "POST", "/api/layout/plan", body))
            # Spawn sizing stays GGUF-only in v0.9.7, measurements or not.
            steps.append(l.call("POST", "/api/placement_preview", {"profile_name": "chat"}))
            steps.append(scrub(vram_rows()))
            steps.append(agent_logs(l, a.fake))
            return steps
        self.run_both(scenario)


# ── settings, catalog, distribution and HuggingFace ──────────────────

FAKE_CURL = r"""#!/usr/bin/python3 -I
import json, sys
from pathlib import Path
here = Path(__file__).resolve().parent
args = sys.argv[1:]
with open(here / "argv.log", "a") as log:
    log.write(json.dumps(args) + "\n")
routes = json.loads((here / "routes.json").read_text())
url = args[-1] if args else ""
fmt = args[args.index("-w") + 1] if "-w" in args else ""
route = next((r for r in routes if r.get("match", "") in url), {"status": 404, "body": "{}"})
if "stderr" in route:
    sys.stderr.write(route["stderr"])
out = sys.stdout
if route.get("pad"):
    chunk = " " * (1 << 20)
    for _ in range(route["pad"]):
        out.write(chunk)
if "stdout" in route:
    out.write(route["stdout"])
else:
    out.write(route.get("body", "") + fmt.replace("%{http_code}", str(route.get("status", 200))))
out.flush()
sys.exit(route.get("exit", 0))
"""


class FakeCurl:
    """A fake `curl` first on the CP's PATH. It records its argv and answers
    from routes: the first route whose `match` is a substring of the URL
    (its last argument). `body` + `status` are written as
    `-w "\n%{http_code}"` would; `stdout`, `stderr`, `exit` and `pad`
    (MiB of leading spaces) give raw control. Nothing reaches the network."""

    def __init__(self, l):
        self.dir = l.root / "fakebin"
        self.dir.mkdir(mode=0o700)
        script = self.dir / "curl"
        script.write_text(FAKE_CURL)
        script.chmod(0o700)
        self.routes([])
        # Hard guard: the CPs must find this script, never a real curl.
        if shutil.which("curl", path=self.path) != str(script):
            raise AssertionError(f"fake curl does not shadow curl on {self.path}")

    @property
    def path(self):
        return f"{self.dir}:/usr/bin:/bin"

    def routes(self, routes):
        (self.dir / "routes.json").write_text(json.dumps(routes))

    def argv(self):
        log = self.dir / "argv.log"
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []


def transport_error(step, prefix):
    """The transport failure text differs (Hemlock's HTTP client vs Rust's);
    keep the prefix, mask the rest."""
    error = (step.get("body") or {}).get("error", "") if isinstance(step.get("body"), dict) else ""
    if error.startswith(prefix):
        step["body"]["error"] = prefix + "<transport error>"
    return step


SETTINGS_ROWS = ("settings", "select key, value, typeof(value) as t, updated_at from cp_settings order by rowid")


SETTINGS_INTERVAL = "db_backup_interval_min must be an integer 0-2147483647 (minutes; 0 disables backups)"
SETTINGS_KEEP = "db_backup_keep must be an integer 1-2147483647"
SETTINGS_DIR = "db_backup_dir must be 1-256 characters of A-Z a-z 0-9 / . - _"
# Fixed release defect C72 (issue #50; rust-cp/PARITY.md "Fixed release
# defects"): `PUT /api/settings` bodies v0.9.7 takes (200, storing each
# allowed member's JSON text, a duplicate twice) or throws on (500), and
# Rust refuses whole with 400 {"error": …}, writing nothing. (body, release
# status, Rust error).
SETTINGS_C72 = [
    ('{"hf_trusted_authors":" Other , ,x","db_backup_keep":5,"bogus":1,'
     '"db_backup_dir":{"a":[1,2.5]},"db_backup_interval_min":null}', 200, SETTINGS_DIR),
    ('{"db_backup_keep":true,"db_backup_dir":1.5,"db_backup_interval_min":[1,"a"]}', 200, SETTINGS_KEEP),
    ('{"db_backup_keep":"1","db_backup_keep":"2","db_backup_last_at":"x"}', 200,
     "duplicate setting: db_backup_keep"),
    ('{"db_backup_interval_min":-1e400,"db_backup_dir":"\\u00e9\\n"}', 200, SETTINGS_INTERVAL),
    ('{"db_backup_interval_min":"-1"}', 200, SETTINGS_INTERVAL),
    ('{"db_backup_interval_min":"soon"}', 200, SETTINGS_INTERVAL),
    ('{"db_backup_keep":"0"}', 200, SETTINGS_KEEP),
    ('{"db_backup_dir":"bad dir!"}', 200, SETTINGS_DIR),
    ('{"hf_trusted_authors":5}', 200, "hf_trusted_authors must be a string"),
    ("[1]", 500, "body must be a JSON object"), ('"s"', 500, "body must be a JSON object"),
    ("5", 500, "body must be a JSON object"), ("null", 500, "body must be a JSON object"),
    ("true", 500, "body must be a JSON object"), ("", 500, "bad json"), ("x", 500, "bad json"),
    ('{"bogus":1,"bogus":2}', 200, "duplicate setting: bogus"),
]
# C72, the unknown-key half: both engines skip keys they do not know (the
# dashboard's import promises it) and write the same values; Rust's reply
# adds `ignored`, the unknown keys in body order. (body, updated, ignored).
SETTINGS_IGNORED_C72 = [
    # dashboard_browser.py `a_settings_import`'s file, as importConfig() PUTs it.
    ('{"db_backup_keep":"9","db_backup_dir":"./bk-import","unknown_key":"x"}',
     ["db_backup_keep", "db_backup_dir"], ["unknown_key"]),
    ('{"bogus":1,"hf_trusted_authors":"q","zz":{"a":[1]}}', ["hf_trusted_authors"], ["bogus", "zz"]),
    ('{"db_backup_last_at":"x","nope":null}', [], ["nope"]),
]


def settings_values(l):
    with l.db() as db:
        return dict(db.execute("select key, value from cp_settings"))


class Settings(Differential):
    def test_seed_list_update_config_and_restart(self):
        """Settings are the release's except where Rust fixes C72 (#50):
        the SETTINGS_C72 bodies are asserted per engine (the release keeps
        its defect, Rust answers 400 and writes nothing), and so are the
        SETTINGS_IGNORED_C72 replies (same writes, Rust adds `ignored`);
        a PUT of every
        writable key then brings both engines to the same values and the
        rest is compared. The dashboard's exact bodies (dashboard/
        settings.html save(), saveTrusted(), importConfig() of an
        exportConfig() file) are compared steps."""
        def scenario(l, extra):
            env = {"WITCHGRID_SHARED_SECRET": SECRET, "WITCHGRID_AUTH_PROTECT_INFERENCE": "1"}
            l.start(**env)
            bearer = {"Authorization": f"Bearer {SECRET}"}
            steps = [tables(l, SETTINGS_ROWS), l.call("GET", "/api/settings"), l.call("GET", "/api/config"),
                     l.call("PUT", "/api/settings", {"db_backup_keep": "1"}),
                     l.call("PUT", "/api/settings", {"db_backup_keep": "1", "_auth_token": "wrong"})]
            for body in (
                '{"hf_trusted_authors":" Other , ,x","db_backup_keep":5}',
                # save(): String(parseInt(…)) for the integers.
                '{"db_backup_interval_min":"0","db_backup_dir":"./backups","db_backup_keep":"24"}',
                # saveTrusted(): the trimmed, comma-joined list.
                '{"hf_trusted_authors":"bartowski,mradermacher,unsloth"}',
                "{}",
                f'{{"_auth_token":"{SECRET}","hf_trusted_authors":"a"}}',
            ):
                steps.append(l.call("PUT", "/api/settings", body, bearer))
            # importConfig() of an exportConfig() file: `GET /api/config`
            # `settings` (every row, the backup stamps included) PUT back.
            exported = l.call("GET", "/api/config", headers=bearer)["body"]["settings"]
            steps.append(l.call("PUT", "/api/settings", json.dumps(exported, indent=2), bearer))
            ignored = []
            for body, _, _ in SETTINGS_IGNORED_C72:
                step = l.call("PUT", "/api/settings", body, bearer)
                ignored.append((body, step, settings_values(l)))
            extra["c72_ignored"] = ignored
            refused = []
            for body, _, _ in SETTINGS_C72:
                before = settings_values(l)
                step = l.call("PUT", "/api/settings", body, bearer)
                refused.append((body, step, before, settings_values(l)))
            extra["c72"] = refused
            # Same values on both engines again.
            steps.append(l.call("PUT", "/api/settings", '{"hf_trusted_authors":" Other , ,x","db_backup_keep":5,'
                                '"db_backup_dir":"./backups","db_backup_interval_min":"0"}', bearer))
            steps += [l.call("GET", "/api/settings"), l.call("GET", "/api/config"), tables(l, SETTINGS_ROWS),
                      l.call("POST", "/api/settings", "{}", bearer), l.call("GET", "/api/settings?x=1")]
            # Edits survive a restart: seeding is insert-or-ignore.
            l.stop()
            l.start(WITCHGRID_STALE_NODE_SECONDS="33")
            steps += [tables(l, SETTINGS_ROWS), l.call("GET", "/api/config"),
                      l.call("PUT", "/api/settings", {"db_backup_keep": "9"})]
            l.stop()
            l.start(WITCHGRID_SHARED_SECRET=SECRET, WITCHGRID_AUTH_PROTECT_READ="yes")
            steps += [l.call("GET", "/api/settings"), l.call("GET", "/api/config"),
                      l.call("GET", "/api/catalog"), l.call("GET", "/api/transfers"),
                      l.call("GET", "/api/capabilities"),
                      l.call("GET", "/api/config", headers=bearer)]
            return steps
        transcripts, extras = self.run_both(scenario)
        imported = transcripts["rust"][10]
        self.assertEqual(imported["body"], {"updated": ["db_backup_dir", "db_backup_interval_min",
                                                        "db_backup_keep", "hf_trusted_authors"]}, imported)
        for (body, updated, ignored), theirs, ours in zip(SETTINGS_IGNORED_C72, extras["hemlock"]["c72_ignored"],
                                                          extras["rust"]["c72_ignored"], strict=True):
            # The release skips unknown keys without a word; Rust lists them.
            self.assertEqual((theirs[1]["status"], theirs[1]["body"]), (200, {"updated": updated}), body)
            self.assertEqual((ours[1]["status"], ours[1]["body"]), (200, {"updated": updated, "ignored": ignored}),
                             body)
            # The same values written on both, the unknown keys on neither.
            self.assertEqual(ours[2], theirs[2], body)
            for key in ignored:
                self.assertNotIn(key, ours[2], body)
        # A fully known body gets the release's reply on Rust: no `ignored`
        # (the compared steps above, e.g. the export re-import).
        self.assertNotIn("ignored", imported["body"])
        hemlock, rust = extras["hemlock"]["c72"], extras["rust"]["c72"]
        self.assertEqual(len(hemlock), len(SETTINGS_C72))
        for (body, release_status, error), theirs, ours in zip(SETTINGS_C72, hemlock, rust):
            # The release oracle keeps its defect.
            self.assertEqual(theirs[1]["status"], release_status, (body, theirs[1]))
            if release_status == 500:
                self.assertIn(theirs[1]["body"], ({"error": "internal"}, '{"error":"internal"}'), body)
            # Rust: a 400 with the reason, nothing written.
            self.assertEqual(ours[1]["status"], 400, (body, ours[1]))
            self.assertEqual(ours[1]["body"], {"error": error}, body)
            self.assertEqual(ours[3], ours[2], body)
        # What the release wrote: JSON text, duplicates twice (first value),
        # unknown keys dropped.
        first, dup = hemlock[0], hemlock[2]
        self.assertEqual(first[1]["body"], {"updated": ["hf_trusted_authors", "db_backup_keep", "db_backup_dir",
                                                        "db_backup_interval_min"]})
        self.assertEqual({k: first[3][k] for k in ("db_backup_dir", "db_backup_interval_min", "db_backup_keep")},
                         {"db_backup_dir": '{"a":[1,2.5]}', "db_backup_interval_min": "null",
                          "db_backup_keep": "5"})
        self.assertNotIn("bogus", first[3])
        self.assertEqual(dup[1]["body"], {"updated": ["db_backup_keep", "db_backup_keep"]})
        self.assertEqual(dup[3]["db_backup_keep"], "1")
        self.assertEqual(dup[3]["db_backup_last_at"], "")


class Catalog(Differential):
    def test_catalog_capabilities_and_transfers(self):
        """Fixed release defects C75 #54 and #56 (rust-cp/PARITY.md "Fixed
        release defects"). The steps they touch are kept out of the compared
        transcript (in `extra["c75"]`) and asserted per engine below; every
        other step is compared as before.
        #56: v0.9.7 lists the models of the stale node `old` and the
        URL-less `nourl` in /api/catalog; Rust lists the same document
        without them (the fresh `dead` node, whose agent is down but whose
        heartbeat is current, stays: the placement window decides).
        #54: v0.9.7 merges an /models/transfers answer that is not an array
        (an object's values, a string's characters: a 500) and drops a
        node's entries after its first string or null element; Rust treats
        a non-array answer as that node failing and skips non-object
        elements. Both routes keep v0.9.7's body shape; Rust names the nodes
        left out in x-witchgrid-unreachable (Lab.take_unreachable), the
        release never does. The capabilities bodies are compared."""
        def scenario(l, extra):
            l.start(WITCHGRID_SHARED_SECRET=SECRET)
            bearer = {"Authorization": f"Bearer {SECRET}"}
            a, b, c, stale = l.fake("a"), l.fake("b"), l.fake("c"), l.fake("stale")
            dead = available_port()
            l.names[dead] = "dead"
            c75 = extra["c75"] = {}

            def fixed(name, path):
                c75[name] = (l.call("GET", path), l.last_unreachable)

            def compared(name, path):
                steps.append(l.call("GET", path))
                c75[name] = l.last_unreachable
            steps = [l.call("GET", "/api/catalog")]
            compared("empty capabilities", "/api/capabilities")
            compared("empty transfers", "/api/transfers")
            for node, url, models in (
                ("n1", a.url, [catalog_entry("b", "/m/b1.gguf", 21, claimed_context=8192, general_name="B",
                                             source_url="https://hf.co/x"),
                               catalog_entry("a", "/m/a.gguf", 10)]),
                ("n2", b.url, [{"alias": "b", "path": "/m/b2.gguf", "size_mb": 20}]),
                ("n3", c.url, []),
                ("dead", f"http://127.0.0.1:{dead}", [{"alias": "z", "path": "/z", "size_mb": 1}]),
                ("old", stale.url, [{"alias": "a", "path": "/old/a.gguf", "size_mb": 9}]),
                ("nourl", None, [{"alias": "y", "path": "/y", "size_mb": 2}]),
            ):
                steps.append(l.call("POST", "/register", register_body(node, url, models=models), bearer))
            l.execute("update nodes set last_seen_at = datetime('now', '-1 hour') where node_id = 'old'")
            a.set("/capabilities", 200, {"llama-server": {"--ctx-size": {"short": "-c", "longs": ["--ctx-size"],
                                                                         "value": "N", "description": "ctx"}},
                                         "sd-server": {}})
            b.set("/capabilities", 500, {"error": "x"})
            c.set("/capabilities", 200, "not json")
            stale.set("/capabilities", 200, {"never": True})
            a.set("/models/transfers", 200, [{"id": "t1", "state": "running", "bytes": 5},
                                             {"id": "t2", "node_id": "spoof"}])
            b.set("/models/transfers", 200, [{"id": "t3"}, "s", {"id": "t4"}])
            c.set("/models/transfers", 200, {"k": {"id": "t5"}})
            stale.set("/models/transfers", 200, [{"id": "t9"}])
            fixed("catalog", "/api/catalog")
            compared("capabilities", "/api/capabilities")
            fixed("transfers object", "/api/transfers")
            for name, body in (("mixed", [7, None, {"id": "t6"}]), ("not json", "not json"), ("number", 5),
                               ("empty", []), ("solo", {"id": "solo"}), ("string", "\"str\"")):
                c.set("/models/transfers", 200, body)
                fixed(f"transfers {name}", "/api/transfers")
            c.set("/models/transfers", 404, [{"id": "x"}])
            c.set("/capabilities", 200, [1, 2])
            fixed("transfers 404", "/api/transfers")
            compared("capabilities list", "/api/capabilities")
            steps += [l.call("GET", "/api/catalog?x=1"), l.call("POST", "/api/catalog")]
            steps.append(agent_logs(l, a, b, c, stale))
            return steps
        _, extras = self.run_both(scenario)
        release, rust = extras["hemlock"]["c75"], extras["rust"]["c75"]
        self.assertEqual(sorted(release), sorted(rust))

        # Capabilities: compared bodies; the marker on Rust only (n2: 500,
        # n3: not JSON, dead: no answer; old and nourl are never asked).
        for name, marked in (("empty capabilities", None), ("empty transfers", None),
                             ("capabilities", "n2,n3,dead"), ("capabilities list", "n2,dead")):
            self.assertEqual((release[name], rust[name]), (None, marked), name)

        # #56: Rust's catalog is the release's without the unreachable nodes.
        step, marked = release["catalog"]
        self.assertEqual(marked, None)
        held = {(e["alias"], n["node_id"]) for e in step["body"] for n in e["on_nodes"]}
        self.assertTrue({("a", "old"), ("y", "nourl"), ("z", "dead")} <= held, held)
        reachable = []
        for e in step["body"]:
            on = [n for n in e["on_nodes"] if n["node_id"] not in ("old", "nourl")]
            if on:
                reachable.append({**e, "on_nodes": on})
        self.assertEqual([e["alias"] for e in reachable], ["a", "b", "z"])
        assert_steps(self, [step.remap(lambda v: reachable if v is step["body"] else v)], [rust["catalog"][0]],
                     "catalog without unreachable nodes")

        # #54: transfers per engine.
        t1, t2 = {"id": "t1", "state": "running", "bytes": 5, "node_id": "n1"}, {"id": "t2", "node_id": "n1"}
        t3, t4 = {"id": "t3", "node_id": "n2"}, {"id": "t4", "node_id": "n2"}
        common_release, common_rust = [t1, t2, t3], [t1, t2, t3, t4]
        want = {  # name: (release body, Rust body, Rust marker)
            "transfers object": (common_release + [{"id": "t5", "node_id": "n3"}], common_rust, "n3,dead"),
            # (The release merges 7 and null as they are: only a string
            # element stops its loop.)
            "transfers mixed": (common_release + [7, None, {"id": "t6", "node_id": "n3"}],
                                common_rust + [{"id": "t6", "node_id": "n3"}], "dead"),
            "transfers not json": (common_release, common_rust, "n3,dead"),
            "transfers number": (common_release, common_rust, "n3,dead"),
            "transfers empty": (common_release, common_rust, "dead"),
            "transfers solo": (common_release, common_rust, "n3,dead"),
            "transfers 404": (common_release, common_rust, "n3,dead"),
        }
        for name, (release_body, rust_body, marked) in want.items():
            (theirs, none), (ours, mark) = release[name], rust[name]
            self.assertEqual((theirs["status"], theirs["body"], none), (200, release_body, None), name)
            self.assertEqual((ours["status"], ours["body"], mark), (200, rust_body, marked), name)
            assert_steps(self, [theirs.remap(lambda v: rust_body if v is theirs["body"] else v)], [ours], name)
        # A string answer: the release 500s (its characters cannot be
        # serialized); Rust answers the other nodes' transfers.
        (theirs, _), (ours, mark) = release["transfers string"], rust["transfers string"]
        self.assertEqual(theirs["status"], 500)
        self.assertIn(theirs["body"], ({"error": "internal"}, '{"error":"internal"}'))
        self.assertEqual((ours["status"], ours["body"], mark), (200, common_rust, "n3,dead"))
        self.assertEqual(ours["headers"].get("content-type"), "application/json")


# Agent /models/pull replies (status, body, Content-Type) both distribute
# and pull_hf are driven through. The release answers the compared ones
# like Rust; the rest are fixed release defect C75 (#55).
C75_PULL_REPLIES = (
    (409, "busy", "application/json"), (500, {"error": "disk full"}, "application/json"),
    (409, "busy", "text/plain; charset=utf-8"), (503, "<h1>down</h1>", "text/html"),
    (409, "<script>x</script>", "text/html"),
    (204, "", "application/json"), (200, "not json", "application/json"), (200, [1, 2], "application/json"),
    (200, [], "application/json"), (201, {"a": 1, "target_node": "x", "alias": "y"}, "application/json"),
    (200, "5", "application/json"), (200, "null", "application/json"), (200, '"s"', "application/json"),
    (200, "", "application/json"),
)
# The Content-Type Rust answers each non-2xx reply above with (C80 #22).
C80_PULL_TYPES = {
    (409, "busy", "text/plain; charset=utf-8"): "text/plain; charset=utf-8",
    (503, "<h1>down</h1>", "text/html"): "text/plain; charset=utf-8",
    (409, "<script>x</script>", "text/html"): "text/plain; charset=utf-8",
}
C75_COMPARED_PULL_REPLIES = (
    (409, "busy", "application/json"), (500, {"error": "disk full"}, "application/json"),
    (201, {"a": 1, "target_node": "x", "alias": "y"}, "application/json"),
)


def assert_pull_targets_and_replies_c75(test, extras, tags, extra_pulls, disabled):
    """The per-engine half of Distribute / PullHf (C75, #55). `tags`: the
    request fields the CP adds to an accepted reply; `extra_pulls`: fake
    name → the /models/pull requests the release sends to the stale (`old`)
    and disabled (`disabled`) targets that Rust refuses."""
    release, rust = extras["hemlock"]["c75"], extras["rust"]["c75"]
    test.assertEqual(sorted(release), sorted(rust))
    print(json.dumps({"c75": {k: [release[k], rust[k]] for k in sorted(release) if k != "agent logs"}},
                     sort_keys=True, default=show), flush=True)
    for target, release_status in (("5", 404), ("true", 404), ("[]", 500)):
        name = f"target {target}"
        # The release looks 5 and true up as text and throws on [].
        test.assertEqual(release[name]["status"], release_status, name)
        if release_status == 404:
            test.assertEqual(release[name]["body"], {"error": f"no agent for target_node: {target}"}, name)
        test.assertEqual((rust[name]["status"], rust[name]["body"]),
                         (400, {"error": "target_node must be a string"}), name)
    for name, node, reason in (("stale target", "old", "is stale (no heartbeat in the last 90 s)"),
                               ("disabled target", disabled, "is disabled (set it active to pull models to it)")):
        test.assertIn(release[name]["status"], (200, 201, 202), name)
        test.assertEqual(release[name]["body"]["target_node"], node, name)
        test.assertEqual((rust[name]["status"], rust[name]["body"]),
                         (404, {"error": f"target_node {node} {reason}"}), name)
    # Only the release asked the stale and disabled agents to pull.
    theirs, ours = release["agent logs"]["agent_requests"], rust["agent logs"]["agent_requests"]
    test.assertEqual(sorted(theirs), sorted(ours))
    for fake in theirs:
        pulls = extra_pulls.get(fake, 0)
        extra = theirs[fake][len(theirs[fake]) - pulls:]
        test.assertEqual([(e["method"], e["path"]) for e in extra], [("POST", "/models/pull")] * pulls, fake)
        assert_steps(test, [theirs[fake][:len(theirs[fake]) - pulls]], [ours[fake]], f"{fake} requests")
    for status, reply, content_type in C75_PULL_REPLIES:
        if (status, reply, content_type) in C75_COMPARED_PULL_REPLIES:
            continue
        name = f"reply {status} {reply!r} {content_type}"
        theirs, ours = release[name], rust[name]
        if status >= 300:
            # Same status and body. The release labels it application/json
            # whatever the agent sent; Rust relays the agent's JSON or
            # text/plain type and sniffs anything else, so an agent's
            # text/html is never served on the CP's origin (C75 review;
            # fixed release defect C80 #22).
            test.assertEqual(theirs["headers"].get("content-type"), "application/json", name)
            test.assertEqual(ours["headers"].get("content-type"), C80_PULL_TYPES[(status, reply, content_type)],
                             name)
            test.assertEqual((theirs["status"], theirs["body"]), (ours["status"], ours["body"]), name)
            test.assertEqual(ours["status"], status, name)
            continue
        # A 2xx is the agent accepting: wrapped on Rust, nothing overwritten.
        text = reply if isinstance(reply, str) else json.dumps(reply)
        try:
            agent_reply = json.loads(text)
        except ValueError:
            agent_reply = text
        test.assertEqual(ours["status"], 200 if status == 204 else status, name)
        test.assertEqual(sorted(ours["body"]), sorted(tags + ("agent_reply",)), name)
        test.assertEqual(ours["body"]["agent_reply"], agent_reply, name)
        test.assertEqual(ours["body"]["target_node"], "target", name)
        if isinstance(agent_reply, list):
            # The release sets each tag on index 0: the last one (source)
            # overwrites the first element (or becomes it).
            test.assertEqual((theirs["status"], theirs["body"]),
                             (status, [ours["body"]["source"]] + agent_reply[1:]), name)
        elif isinstance(agent_reply, int) or agent_reply is None:
            # Passed through without any tag: target_node and source lost.
            test.assertEqual((theirs["status"], theirs["body"]), (status, agent_reply), name)
        else:
            # Not JSON, empty (also the 204) or a string: the release's
            # caught throw, although the agent accepted the pull.
            test.assertEqual(theirs["status"], 502, name)
            test.assertTrue(theirs["body"]["error"].startswith("target agent unreachable: "), name)


class Distribute(Differential):
    def test_sources_validation_and_agent_replies(self):
        """Fixed release defect C75 #55 (rust-cp/PARITY.md "Fixed release
        defects"): the steps it touches are kept out of the compared
        transcript (`extra["c75"]`) and asserted per engine by
        assert_pull_targets_and_replies_c75; every other step is compared.
        v0.9.7 looks a non-string target_node up as text (5 and true are
        404 `no agent for target_node`, [] is a 500), forwards to a stale or disabled
        target, answers 502 `target agent unreachable` to a 2xx reply that
        is not a JSON object (or overwrites an array's first element), and
        loses the tags of a 2xx number or null. Rust: 400, 404 with the
        reason (a draining target is still accepted, on both), the 2xx
        reply wrapped as {target_node, source, agent_reply}. A non-2xx
        reply keeps the agent's status and body with the CP's own
        application/json on both: the agent's Content-Type is never
        copied."""
        def scenario(l, extra):
            l.start(WITCHGRID_SHARED_SECRET=SECRET)
            bearer = {"Authorization": f"Bearer {SECRET}"}
            peer, target, old = l.fake("peer"), l.fake("target"), l.fake("old")
            dead = available_port()
            l.names[dead] = "dead"
            steps = []
            c75 = extra["c75"] = {}
            for node, url, models in (
                ("peer", peer.url, [{"alias": "m", "path": "/m/m.gguf", "size_mb": 1},
                                    {"alias": "both", "path": "/m/both.gguf", "size_mb": 1}]),
                ("target", target.url, [{"alias": "own", "path": "/m/own.gguf", "size_mb": 1}]),
                ("old", old.url, [{"alias": "gone", "path": "/m/gone.gguf", "size_mb": 1}]),
                ("dead", f"http://127.0.0.1:{dead}", []),
                ("nourl", None, []),
            ):
                steps.append(l.call("POST", "/register", register_body(node, url, models=models), bearer))
            l.execute("update nodes set last_seen_at = datetime('now', '-1 hour') where node_id = 'old'")
            for name, profile in (
                ("hf-a", {"binary": "llama-server", "model_alias": "hfm",
                          "hf_source": {"repo": "o/n", "file": "q.gguf", "extra": 1}}),
                ("hf-b", {"binary": "llama-server", "model_alias": "both",
                          "hf_source": {"repo": "o/b", "file": "b.gguf"}}),
                ("hf-c", {"binary": "llama-server", "model_alias": "hfm",
                          "hf_source": {"repo": "o/second", "file": "s.gguf"}}),
                ("hf-own", {"binary": "llama-server", "model_alias": "own",
                            "hf_source": {"repo": "o/own", "file": "own.gguf"}}),
            ):
                steps.append(l.call("POST", "/api/profiles", {"name": name, "profile": profile}, bearer))
            target.set("/models/pull", 202, {"transfer_id": "t1", "source": "agent"})
            for body in (
                {"alias": "m", "target_node": "target"},
                {"alias": "hfm", "target_node": "target"},
                {"alias": "both", "target_node": "target"},
                {"alias": "both", "target_node": "target", "source_kind": "huggingface"},
                {"alias": "both", "target_node": "target", "source_kind": "peer"},
                {"alias": "hfm", "target_node": "target", "source_kind": "peer"},
                {"alias": "own", "target_node": "target"},
                {"alias": "gone", "target_node": "target"},
                {"alias": "nothing", "target_node": "target"},
                {"alias": "nothing", "target_node": "target", "source_kind": "huggingface"},
                {"alias": "m", "target_node": "target", "source_kind": "ftp"},
                {"alias": "m", "target_node": "target", "source_kind": 5},
                {"alias": "m", "target_node": "peer"},
                {"alias": "m"}, {"target_node": "target"}, {"alias": None, "target_node": "target"},
                {"alias": "a/b", "target_node": "target"}, {"alias": "a..b", "target_node": "target"},
                {"alias": "-a", "target_node": "target"}, {"alias": "", "target_node": "target"},
                {"alias": "a" * 129, "target_node": "target"}, {"alias": [], "target_node": "target"},
                {"alias": {}, "target_node": "target"}, {"alias": 5, "target_node": "target"},
                {"alias": "m", "target_node": "ghost"}, {"alias": "m", "target_node": "nourl"},
                "", "nope", "[1]", "null",
            ):
                steps.append(l.call("POST", "/models/distribute", body, bearer))
            for target_node in (5, True, []):
                c75[f"target {json.dumps(target_node)}"] = l.call(
                    "POST", "/models/distribute", {"alias": "m", "target_node": target_node}, bearer)
            steps.append(transport_error(
                l.call("POST", "/models/distribute", {"alias": "m", "target_node": "dead"}, bearer),
                "target agent unreachable: "))
            for status, reply, content_type in C75_PULL_REPLIES:
                target.set("/models/pull", status, reply, content_type=content_type)
                step = l.call("POST", "/models/distribute", {"alias": "m", "target_node": "target"}, bearer)
                if (status, reply, content_type) in C75_COMPARED_PULL_REPLIES:
                    steps.append(step)
                else:
                    c75[f"reply {status} {reply!r} {content_type}"] = step
            steps.append(l.call("POST", "/models/distribute", {"alias": "m", "target_node": "target"}))
            steps.append(agent_logs(l, peer, target, old))
            # Stale (old), disabled (peer) and draining (target) targets.
            old.set("/models/pull", 202, {"transfer_id": "o1"})
            peer.set("/models/pull", 202, {"transfer_id": "p1"})
            target.set("/models/pull", 202, {"transfer_id": "t1", "source": "agent"})
            l.execute("update nodes set state = 'disabled' where node_id = 'peer'")
            l.execute("update nodes set state = 'draining' where node_id = 'target'")
            steps.append(l.call("POST", "/models/distribute", {"alias": "m", "target_node": "target"}, bearer))
            c75["stale target"] = l.call("POST", "/models/distribute", {"alias": "own", "target_node": "old"},
                                         bearer)
            c75["disabled target"] = l.call("POST", "/models/distribute", {"alias": "own", "target_node": "peer"},
                                            bearer)
            c75["agent logs"] = agent_logs(l, peer, target, old)
            return steps
        _, extras = self.run_both(scenario)
        assert_pull_targets_and_replies_c75(self, extras, ("target_node", "source"), {"peer": 1, "old": 1}, "peer")


# A non-200 HF body over the C74 bound (#53): 4095 ASCII bytes, then a
# 2-byte character straddling the 4096-byte cut, then more.
HF_LONG_BODY = "a" * 4095 + "é" + "z" * 5000
HF_ERROR_BODY_BOUND = 4096
# The card both engines build when the fetches give nothing usable.
def hf_empty_card(repo):
    return {"id": repo, "downloads": 0, "likes": 0, "pipeline_tag": None, "license": "", "tags": [],
            "summary": "", "image": ""}


class HfDiscovery(Differential):
    def routes(self):
        tree = [{"type": "file", "path": "a/Q4-00001-of-00002.gguf", "size": 10},
                {"type": "directory", "path": "x.gguf"}, {"type": "file", "path": "README.md"},
                {"type": "file", "path": "b.GGUF"}, {"type": "file", "path": "c.gguf", "size": None},
                {"type": "file"}, {"path": "d.gguf"}, None]
        readme = ("---\nlicense: mit\n---\n# Title\n\n![logo](https://huggingface.co/o/n/resolve/main/x.PNG?raw=1 "
                  "\"t\")\n<img src='https://evil.com/a.png'>\n| table row long enough to be skipped by the "
                  "picker |\n  This <b>model</b> is a fine-tuned quantization with plenty of text to pass. \n")
        return [
            {"match": "search=err", "stdout": "partial-out", "stderr": "curl: (6) Could not resolve host\n",
             "exit": 6},
            {"match": "search=timeout", "stdout": "", "stderr": "curl: (28) timed out", "exit": 28},
            {"match": "search=badjson", "body": "not json", "status": 200},
            {"match": "search=trail", "body": "[] x", "status": 200},
            {"match": "search=empty", "body": "", "status": 200},
            {"match": "search=obj", "body": '{"a":{"id":"x"},"b":{"id":"y"}}', "status": 200},
            {"match": "search=ints", "body": "[1]", "status": 200},
            {"match": "search=big", "body": "[3000000000]", "status": 200},
            {"match": "search=float", "body": "[1.5]", "status": 200},
            {"match": "search=bool", "body": "[true]", "status": 200},
            {"match": "search=nest", "body": "[[1]]", "status": 200},
            {"match": "search=strs", "body": '["s"]', "status": 200},
            {"match": "search=text", "body": '"ab"', "status": 200},
            {"match": "search=num", "body": "5", "status": 200},
            {"match": "search=nul", "body": "null", "status": 200},
            {"match": "search=nonl", "stdout": "[]"},
            {"match": "search=s500", "body": '{"error":"x"}', "status": 500},
            {"match": "search=s404", "body": "Not Found", "status": 404},
            {"match": "search=sbig", "body": HF_LONG_BODY, "status": 503},
            {"match": "search=sabc", "stdout": "[]\nabc"},
            {"match": "search=spaces", "stdout": "[]\n 200 \n"},
            {"match": "search=multi", "stdout": '[\n{"id":"q"}\n]\n200'},
            {"match": "search=types", "body": '[{"id":7,"downloads":null,"likes":"x","lastModified":5},'
                                              '{"id":"d","id":"e"},null,{}]', "status": 200},
            {"match": "search=", "body": json.dumps([{"id": "a/b", "downloads": 5, "likes": 1,
                                                      "lastModified": "2024-01-01T00:00:00.000Z",
                                                      "private": False}, {"id": "c/d"}]), "status": 200},
            {"match": "/api/models/o/n/tree/main", "body": json.dumps(tree), "status": 200},
            {"match": "/api/models/o/bad/tree/main", "body": '[{"type":"file","path":5}]', "status": 200},
            {"match": "/api/models/o/down/tree/main", "body": "gone", "status": 410},
            {"match": "/api/models/o/big/tree/main", "body": HF_LONG_BODY, "status": 503},
            {"match": "/api/models/o/fail/tree/main", "stdout": "x", "exit": 7},
            {"match": "/api/models/o/n", "status": 200, "body": json.dumps(
                {"id": "o/n", "downloads": 12, "likes": 3, "pipeline_tag": "text-generation",
                 "tags": ["gguf", "license:apache-2.0", "a", "b", 5, "c", "d", "e", "f", "g", "h", "i"]})},
            {"match": "huggingface.co/o/n/raw/main/README.md", "body": readme, "status": 200},
            {"match": "/api/models/o/m", "status": 200, "body": json.dumps({"tags": "xy"})},
            {"match": "huggingface.co/o/m/raw/main/README.md", "status": 200,
             "body": "ünï intro " * 3 + "\n<img src=\"/assets/pic.jpg\" alt=x>\n![a](rel/b.svg)\n"
                     + "é" * 200 + " Some words here to make it long enough.\r\n"},
            {"match": "/api/models/o/f", "stdout": "", "exit": 7},
            {"match": "huggingface.co/o/f/raw", "body": "nf", "status": 404},
            {"match": "/api/models/o/arr", "body": "[1]", "status": 200},
            {"match": "/api/models/o/tagnum", "body": '{"tags":5}', "status": 200},
            {"match": "/api/models/o/badmeta", "body": "oops", "status": 200},
            {"match": "/api/models/o/nullmeta", "body": "null", "status": 200},
            {"match": "huggingface.co/q/long/raw", "body": "  " + "ü" * 300 + "\n", "status": 200},
            {"match": "huggingface.co/q/tags/raw", "status": 200,
             "body": "\t\x0b" + "x" * 39 + "\n<a>" + "z" * 50 + "\na<b " + "w" * 50
                     + "> visible text >> that is long enough to be picked ok"},
            {"match": "huggingface.co/q/imgs/raw", "status": 200,
             "body": "<img src=\"https://huggingface.co.evil.com/a.png\"> ![x](https://huggingface.co/a.gif)"},
            {"match": "huggingface.co/q/cdn/raw", "status": 200,
             "body": "![](https://cdn-lfs.huggingface.co:443/a/b.webp) ![x](http://huggingface.co/a.png)"},
            {"match": "huggingface.co/q/space/raw", "status": 200,
             "body": "<img src=x.png> ![x]( https://huggingface.co/q.jpeg )\n---\nThe front matter marker "
                     "is not at the start so this line counts."},
            {"match": "huggingface.co/q/fm/raw", "status": 200,
             "body": "---\nno end\nThis line is long enough to be the summary of the model card text."},
            {"match": "/api/models/q/", "body": "{}", "status": 200},
            {"match": "sort=likes", "status": 200, "body": json.dumps(
                [{"id": "Bartowski/x", "downloads": 3, "likes": 2, "lastModified": "t"}, {"id": "/y"},
                 {"id": "noslash"}, {}, {"id": "ÉCOLE/b"}, {"id": "école/a"}])},
            {"match": "sort=downloads", "body": "[]", "status": 503},
            {"match": "sort=createdAt", "body": '[{"id":5}]', "status": 200},
            {"match": "author=fail", "stdout": "", "exit": 35},
            {"match": "filter=gguf", "status": 200, "body": json.dumps(
                [{"id": "bartowski/a", "downloads": 1}, {"id": "other/b", "likes": 4}])},
        ]

    def test_search_files_card_and_discover(self):
        """Fixed release defects C74 (#51-#53; rust-cp/PARITY.md "Fixed
        release defects"). The steps they touch are kept out of the compared
        transcript (in `extra["c74"]`) and asserted per engine below: the
        release must still show each defect and Rust the fix; every other
        step is compared between the engines as before.
        #51: v0.9.7 caches a card built from a failed fetch (o/f: metadata
        curl exit 7; o/badmeta: an unparsable 200) for 14 days; Rust
        answers the same card but does not write the row (it serves it from
        memory for 5 min, so the second o/f is answered without curl on
        both). #52: metadata that is not an object (o/arr) or `tags` that
        cannot be iterated (o/tagnum) is a 500 on v0.9.7; Rust answers 200
        from what is valid and caches it; `tags` that is not an array (o/m's
        "xy", which v0.9.7 iterates by character) is absent and non-string
        tags (o/n's 5) are skipped. #53: a non-200 discover answer drops the
        upstream body on v0.9.7; Rust quotes it like search and files, all
        three cut to 4 KiB on a UTF-8 boundary."""
        def scenario(l, extra):
            curl = FakeCurl(l)
            l.start(WITCHGRID_SHARED_SECRET=SECRET, PATH=curl.path)
            curl.routes(self.routes())
            bearer = {"Authorization": f"Bearer {SECRET}"}
            steps = []
            c74 = extra["c74"] = {}
            call = lambda path, body, headers=bearer: steps.append(l.call("POST", path, body, headers))

            def fixed(name, path, body):
                c74[name] = l.call("POST", path, body, bearer)
            for q in ("hello", "a b+c&d/é~*!'()_.-%", "err", "timeout", "badjson", "trail", "empty", "obj",
                      "ints", "big", "float", "bool", "nest", "strs", "text", "num", "nul", "nonl", "s500",
                      "s404", "sabc", "spaces", "multi", "types"):
                call("/api/hf/search", {"q": q})
            fixed("search sbig", "/api/hf/search", {"q": "sbig"})
            for body in ({}, {"q": ""}, {"q": None}, {"q": 5}, {"q": []}, {"q": {}}, "", "nope", "[1]", "null"):
                call("/api/hf/search", body)
            call("/api/hf/search", {"q": "x"}, {})
            for repo in ("o/n", "o/bad", "o/down", "o/fail", "o/.n", "", "org", "-o/n", "o/..", "./n", "/n",
                         "o/n/x", "o/n?x", "o/n é", "o/" + "n" * 119, "o/" + "n" * 118, None, 5, [], {}, ["a"],
                         True):
                call("/api/hf/files", {"repo": repo})
            fixed("files o/big", "/api/hf/files", {"repo": "o/big"})
            call("/api/hf/files", "")
            for repo in ("o/n", "o/n", "o/m", "o/f", "o/arr", "o/tagnum", "o/badmeta", "o/nullmeta",
                         "q/long", "q/tags", "q/imgs", "q/cdn", "q/space", "q/fm", "x", "5", None, 5, []):
                if repo in ("o/n", "o/m", "o/arr", "o/tagnum", "o/nullmeta"):
                    fixed(f"card {repo} {len(c74)}", "/api/hf/card", {"repo": repo})
                else:
                    call("/api/hf/card", {"repo": repo})
            call("/api/hf/card", "{}")
            # A cached card older than 14 days is fetched again.
            l.execute("update hf_card_cache set fetched_at = datetime('now', '-15 days') where repo = 'o/m'")
            l.execute("update hf_card_cache set fetched_at = datetime('now', '-13 days') where repo = 'o/f'")
            fixed("card o/m refetched", "/api/hf/card", {"repo": "o/m"})
            call("/api/hf/card", {"repo": "o/f"})
            c74["cards"] = tables(l, ("cards", "select repo, card_json, fetched_at from hf_card_cache "
                                               "order by repo"))["cards"]
            for body in ({}, {"sort": "newest"}, {"sort": "likes"}, {"sort": "downloads"},
                         {"sort": "bogus", "author": "TheBloke"}, {"sort": 5}, {"author": ""},
                         {"author": "a b"}, {"author": "a" * 61}, {"author": "x.y_z-1"}, {"author": "fail"},
                         {"author": []}, {"author": {}}, {"author": 5}, "", "[1]"):
                if body == {"sort": "downloads"}:
                    fixed("discover 503", "/api/hf/discover", body)
                else:
                    call("/api/hf/discover", body)
            steps.append(l.call("PUT", "/api/settings", {"hf_trusted_authors": "ÉCOLE, BARTOWSKI ,,other"},
                                bearer))
            call("/api/hf/discover", {"sort": "likes"})
            call("/api/hf/discover", {})
            extra["curl_argv"] = curl.argv()
            return steps
        _, extras = self.run_both(scenario)
        release, rust = extras["hemlock"]["c74"], extras["rust"]["c74"]
        self.assertEqual(sorted(release), sorted(rust))

        # #53: search and files quote the upstream body on both, discover
        # only on Rust; Rust cuts each to 4 KiB on a character boundary.
        cut = HF_LONG_BODY.encode()[:HF_ERROR_BODY_BOUND].decode("utf-8", "ignore")
        self.assertEqual(cut, "a" * 4095)
        for name, label in (("search sbig", "HF search 503"), ("files o/big", "HF tree 503")):
            self.assertEqual((release[name]["status"], release[name]["body"]),
                             (502, {"error": label, "body": HF_LONG_BODY}), name)
            self.assertEqual((rust[name]["status"], rust[name]["body"]),
                             (502, {"error": label, "body": cut}), name)
        self.assertEqual((release["discover 503"]["status"], release["discover 503"]["body"]),
                         (502, {"error": "HF discover 503"}))
        self.assertEqual((rust["discover 503"]["status"], rust["discover 503"]["body"]),
                         (502, {"error": "HF discover 503", "body": "[]"}))
        # Small bodies (s500, s404, o/down) stay in the compared transcript.

        # #52: o/arr (metadata `[1]`) and o/tagnum (`{"tags":5}`): 500 on
        # the release, the empty card on Rust.
        cards = {}
        for name in release:
            if name.startswith("card ") and name != "card o/m refetched":
                cards.setdefault(name.split()[1], []).append(name)
        for repo in ("o/arr", "o/tagnum"):
            (name,) = cards[repo]
            self.assertEqual(release[name]["status"], 500, name)
            self.assertIn(release[name]["body"], ({"error": "internal"}, '{"error":"internal"}'), name)
            self.assertEqual((rust[name]["status"], rust[name]["body"]), (200, hf_empty_card(repo)), name)
            self.assertEqual(rust[name]["headers"].get("content-type"), "application/json", name)
        # Tags: o/n's non-string 5 skipped (release: "5"), o/m's string
        # "xy" absent (release: its characters); the rest of the card equal.
        # (o/nullmeta's metadata URL also matches the o/n route.)
        n_release = ["gguf", "a", "b", "5", "c", "d", "e", "f"]
        n_rust = ["gguf", "a", "b", "c", "d", "e", "f", "g"]
        for name in cards["o/n"] + cards["o/nullmeta"] + cards["o/m"] + ["card o/m refetched"]:
            want = (["x", "y"], []) if "o/m" in name else (n_release, n_rust)
            self.assertEqual(release[name]["status"], 200, name)
            self.assertEqual(release[name]["body"]["tags"], want[0], name)
            self.assertEqual(rust[name]["body"]["tags"], want[1], name)
            self.assertEqual(rust[name]["body"]["license"], release[name]["body"]["license"], name)
            untagged = lambda step: step.remap(lambda v: {**v, "tags": None} if isinstance(v, dict)
                                               and "summary" in v else v)
            assert_steps(self, [untagged(release[name])], [untagged(rust[name])], name)
        self.assertEqual((len(cards["o/n"]), len(cards["o/m"]), len(cards["o/nullmeta"])), (2, 1, 1))

        # #51 (and #52's now-cached cards): the cache table per engine.
        rows = {engine: {r["repo"]: r for r in extras[engine]["c74"]["cards"]} for engine in ENGINES}
        only_release, only_rust = set(rows["hemlock"]) - set(rows["rust"]), set(rows["rust"]) - set(rows["hemlock"])
        self.assertEqual(only_release, {"o/f", "o/badmeta"})
        self.assertEqual(only_rust, {"o/arr", "o/tagnum"})
        for repo in only_release:
            # The release keeps the card built from the failure for 14 days.
            self.assertEqual(json.loads(rows["hemlock"][repo]["card_json"]), hf_empty_card(repo), repo)
        for repo in only_rust:
            self.assertEqual(json.loads(rows["rust"][repo]["card_json"]), hf_empty_card(repo), repo)
        for repo in ("o/n", "o/m", "o/nullmeta"):
            for engine in ENGINES:
                last = extras[engine]["c74"]["card o/m refetched" if repo == "o/m" else cards[repo][0]]
                self.assertEqual(json.loads(rows[engine][repo]["card_json"]), last["body"], (engine, repo))
        common = sorted(set(rows["rust"]) & set(rows["hemlock"]) - {"o/n", "o/m", "o/nullmeta"})
        self.assertIn("q/long", common)
        assert_steps(self, [[rows["hemlock"][r] for r in common]], [[rows["rust"][r] for r in common]],
                     "hf_card_cache rows")

        # curl: the same calls in the same order, except that Rust also
        # fetches the README of o/arr and o/tagnum (v0.9.7 throws on the
        # metadata first).
        readmes = [f"https://huggingface.co/{r}/raw/main/README.md" for r in ("o/arr", "o/tagnum")]
        rust_argv = extras["rust"]["curl_argv"]
        for url in readmes:
            self.assertIn(url, [a[-1] for a in rust_argv])
            self.assertNotIn(url, [a[-1] for a in extras["hemlock"]["curl_argv"]])
        self.assertEqual([a for a in rust_argv if a[-1] not in readmes], extras["hemlock"]["curl_argv"])

    def test_card_image_authority_tricks(self):
        """SAFETY DEVIATION (rust-cp difference 35, review r31 #9): the
        release's `hf_host_ok` ends the authority only at `/`, so a README
        image like `https://evil.com#.huggingface.co/a.png` passes as an HF
        host and is cached and shown on the dashboard; `:pw@`, `\\` and
        (with an image-like host) `?` tricks pass the same way. Rust ends the authority at `/`, `?` or
        `#` and refuses `@` and `\\`. Real HF hosts (and a `?` case the
        release also refuses) give the same card on both."""
        # `https://evil.com?.huggingface.co/a.png` (the review's example) is
        # refused by both: the release's `raster_ext_ok` cuts at the `?`.
        # The `?` trick passes the release when the host itself ends in an
        # image extension.
        tricks = {
            "qmpng": "https://evil.png?.huggingface.co/a",
            "hash": "https://evil.com#.huggingface.co/a.png",
            "at": "https://huggingface.co:pw@evil.com/a.png",
            "at2": "https://x@evil.com\\@cdn.huggingface.co/a.png",
            "bs": "https://evil.com\\.huggingface.co/a.png",
        }
        fine = {
            "qm": "https://evil.com?.huggingface.co/a.png",
            "plain": "https://huggingface.co/o/n/resolve/main/x.png",
            "cdn": "https://cdn-lfs.huggingface.co:443/a/b.webp?x=@y#z",
        }
        summary = " Some words here so that this line is long enough to be the summary."

        def scenario(l, extra):
            curl = FakeCurl(l)
            l.start(PATH=curl.path)
            routes = [{"match": f"huggingface.co/t/{name}/raw", "status": 200, "body": f"![]({url}){summary}"}
                      for name, url in {**tricks, **fine}.items()]
            curl.routes(routes + [{"match": "/api/models/t/", "body": "{}", "status": 200}])
            for name in tricks:
                extra[name] = l.call("POST", "/api/hf/card", {"repo": f"t/{name}"})
            return [l.call("POST", "/api/hf/card", {"repo": f"t/{name}"}) for name in fine]
        transcripts, extras = self.run_both(scenario)
        self.assertEqual([step["body"]["image"] for step in transcripts["rust"]],
                         ["", fine["plain"], fine["cdn"]])
        for name, url in tricks.items():
            hemlock, rust = extras["hemlock"][name], extras["rust"][name]
            self.assertEqual((hemlock["status"], hemlock["body"]["image"]), (200, url), name)
            self.assertEqual((rust["status"], rust["body"]["image"]), (200, ""), name)
            self.assertEqual({**hemlock["body"], "image": ""}, rust["body"], name)

    def test_curl_output_scan_time_and_size_bound(self):
        """SAFETY DEVIATION: v0.9.7 `hf_get` finds the status line by calling
        `substr(i, 1)` on every character of curl's output, which is
        quadratic (measured: 16 KiB 0.1 s, 64 KiB 1.7 s, 128 KiB 6.8 s,
        1 MiB not answered within 300 s) and buffers without limit. Rust
        scans once and stops at 64 MiB. At 128 KiB both answer the same
        body; the oracle needs seconds, Rust milliseconds. The 64 MiB cap is
        asserted for Rust only: the oracle would need weeks for that input."""
        def scenario(l, extra):
            curl = FakeCurl(l)
            l.start(PATH=curl.path)
            pad = " " * (128 << 10)
            curl.routes([{"match": "search=huge", "pad": 65, "body": "[]", "status": 200},
                         {"match": "search=", "stdout": pad + '[{"id":"o/n"}]\n200'}])
            started = time.monotonic()
            step = l.call("POST", "/api/hf/search", {"q": "wide"}, timeout=120)
            extra["elapsed"] = time.monotonic() - started
            argv = curl.argv()
            if l.engine == "rust":
                extra["huge"] = l.call("POST", "/api/hf/search", {"q": "huge"}, timeout=120)
            return [step, {"curl_argv": argv}]
        _, extras = self.run_both(scenario)
        print(json.dumps({"scan_seconds": {k: round(v["elapsed"], 3) for k, v in extras.items()}}), flush=True)
        self.assertGreater(extras["hemlock"]["elapsed"], 2.0)
        self.assertLess(extras["rust"]["elapsed"], 1.5)
        self.assertEqual((extras["rust"]["huge"]["status"], extras["rust"]["huge"]["body"]),
                         (502, {"error": "HF unreachable: curl output exceeds 64 MiB"}))


class PullHf(Differential):
    def test_validation_aliases_and_agent_replies(self):
        """Fixed release defect C75 #55, as in Distribute (per engine:
        assert_pull_targets_and_replies_c75; everything else compared). The
        stale target `old` and the disabled `off` are registered with the
        target fake's URL, so the release's extra pulls land there."""
        def scenario(l, extra):
            curl = FakeCurl(l)
            l.start(WITCHGRID_SHARED_SECRET=SECRET, PATH=curl.path)
            bearer = {"Authorization": f"Bearer {SECRET}"}
            target = l.fake("target")
            dead = available_port()
            l.names[dead] = "dead"
            c75 = extra["c75"] = {}
            steps = [l.call("POST", "/register", register_body("target", target.url), bearer),
                     l.call("POST", "/register", register_body("dead", f"http://127.0.0.1:{dead}"), bearer),
                     l.call("POST", "/register", register_body("nourl", None), bearer),
                     l.call("POST", "/register", register_body("old", target.url), bearer)]
            l.execute("update nodes set last_seen_at = datetime('now', '-1 hour') where node_id = 'old'")
            target.set("/models/pull", 202, {"transfer_id": "t1", "alias": "agent-side"})
            ok = {"repo": "o/n", "file": "f.gguf", "target_node": "target"}
            for body in (
                ok,
                {**ok, "file": "dir/Q4_K_M-00001-of-00003.gguf"},
                {**ok, "file": "Q.GGUF", "alias": ""},
                {**ok, "file": "A-00002-of-00003.gguf"},
                {**ok, "file": "-00001-of-2.gguf"},
                {**ok, "alias": "Custom.Alias_1"},
                {**ok, "alias": None},
                {**ok, "extra": True, "source": "ignored"},
                {"file": "f.gguf", "target_node": "target"}, {"repo": "o/n", "target_node": "target"},
                {"repo": "o/n", "file": "f.gguf"}, {**ok, "repo": None},
                {**ok, "repo": "o"}, {**ok, "repo": "o/.."}, {**ok, "repo": []}, {**ok, "repo": 5},
                {**ok, "file": "../f.gguf"}, {**ok, "file": "-f.gguf"}, {**ok, "file": "a b.gguf"},
                {**ok, "file": ""}, {**ok, "file": "f" * 257}, {**ok, "file": []}, {**ok, "file": {}},
                {**ok, "file": "x/.gguf"}, {**ok, "alias": "a/b"}, {**ok, "alias": "a..b"},
                {**ok, "alias": "-a"}, {**ok, "alias": "a" * 129}, {**ok, "alias": []}, {**ok, "alias": 5},
                {**ok, "target_node": "ghost"}, {**ok, "target_node": "nourl"},
                "", "nope", "[1]", "null", "5",
            ):
                steps.append(l.call("POST", "/models/pull_hf", body, bearer))
            for target_node in (5, True, []):
                c75[f"target {json.dumps(target_node)}"] = l.call(
                    "POST", "/models/pull_hf", {**ok, "target_node": target_node}, bearer)
            steps.append(transport_error(l.call("POST", "/models/pull_hf", {**ok, "target_node": "dead"}, bearer),
                                         "target agent unreachable: "))
            for status, reply, content_type in C75_PULL_REPLIES:
                target.set("/models/pull", status, reply, content_type=content_type)
                step = l.call("POST", "/models/pull_hf", ok, bearer)
                if (status, reply, content_type) in C75_COMPARED_PULL_REPLIES:
                    steps.append(step)
                else:
                    c75[f"reply {status} {reply!r} {content_type}"] = step
            steps.append(l.call("POST", "/models/pull_hf", ok))
            steps.append(agent_logs(l, target))
            steps.append({"curl_argv": curl.argv()})
            # Stale (old), disabled (off) and draining (target) targets.
            target.set("/models/pull", 202, {"transfer_id": "t1", "alias": "agent-side"})
            steps.append(l.call("POST", "/register", register_body("off", target.url), bearer))
            l.execute("update nodes set state = 'disabled' where node_id = 'off'")
            l.execute("update nodes set state = 'draining' where node_id = 'target'")
            steps.append(l.call("POST", "/models/pull_hf", ok, bearer))
            c75["stale target"] = l.call("POST", "/models/pull_hf", {**ok, "target_node": "old"}, bearer)
            c75["disabled target"] = l.call("POST", "/models/pull_hf", {**ok, "target_node": "off"}, bearer)
            c75["agent logs"] = agent_logs(l, target)
            return steps
        _, extras = self.run_both(scenario)
        assert_pull_targets_and_replies_c75(self, extras, ("target_node", "alias", "source"), {"target": 2}, "off")


# ── A17: the two GGUF VRAM estimators ────────────────────────────────────

# (alias, catalog ingredients) for estimate_vram_from_ingredients. The
# ingredients are what an agent ships in its catalog; None drops the key.
EST_INGREDIENTS = [
    ("gqa", {"size_mb": 5000, "n_layers": 32, "n_heads": 32, "n_kv_heads": 8, "embedding_length": 4096}),
    ("mha-no-kv", {"size_mb": 4000, "n_layers": 28, "n_heads": 16, "n_kv_heads": None, "embedding_length": 2048}),
    ("odd-width", {"size_mb": 7, "n_layers": 3, "n_heads": 7, "n_kv_heads": 3, "embedding_length": 1000}),
    ("big", {"size_mb": 140000, "n_layers": 80, "n_heads": 64, "n_kv_heads": 8, "embedding_length": 8192}),
    ("heads-zero", {"size_mb": 100, "n_layers": 4, "n_heads": 0, "n_kv_heads": 0, "embedding_length": 512}),
    ("heads-missing", {"size_mb": 100, "n_layers": 4, "n_heads": None, "n_kv_heads": None,
                       "embedding_length": 512}),
    ("layers-missing", {"size_mb": 100, "n_layers": None, "n_heads": 8, "n_kv_heads": 8, "embedding_length": 512}),
]
# (context, kv_type) per profile. kv_type is the profile's top-level
# field (what placement reads); "q2_k" is not a KV type the CP knows.
# EST_INGREDIENTS rows v0.9.7 cannot estimate (500) and Rust sizes by their
# weights (C78, #24).
EST_NO_INGREDIENTS_C78 = ("heads-zero", "heads-missing", "layers-missing")


def weights_only_preview_c78(alias, layers):
    """Rust's preview of an EST_NO_INGREDIENTS_C78 alias on the GPU-less
    node `cpu`: placed for gpu_layers 0, else no fit; size_mb + 1024 MB."""
    est = dict(EST_INGREDIENTS)[alias]["size_mb"] + 1024
    if layers == 0:
        return {"cpu_only": True, "est_mb": est, "free_mb_on_picked_gpus": 0, "gpu_indices": [],
                "model_path": f"/models/{alias}.gguf", "node_id": "cpu", "ok": True}
    return {"est_mb": est, "ok": False,
            "reason": f"no node has free VRAM to fit the model (~{est} MB needed; the catalog entry has "
                      f"no architecture metadata, so the KV cache is not counted)"}


EST_SHAPES = [(8192, "f16"), (131072, "q8_0"), (1, "q4_0"), (0, "q5_0"), (4096, "f32"), (2048, "fp16"),
              (100000000, "q4_0"), (4096, "q2_k")]


def est_gguf(path, *, arch="llama", layers=32, heads=32, kv_heads=8, width=4096, size=None, kinds=None):
    """A GGUF v3 header for estimate_vram_mb (file size = weights). A None
    shape value drops the key; `kinds` overrides a key's GGUF value type."""
    import struct

    def s(text):
        raw = text.encode()
        return struct.pack("<Q", len(raw)) + raw
    kvs = []
    if arch is not None:
        kvs.append(s("general.architecture") + struct.pack("<I", 8) + s(arch))
    a = arch or "llama"
    for suffix, value in (("block_count", layers), ("attention.head_count", heads),
                          ("attention.head_count_kv", kv_heads), ("embedding_length", width)):
        if value is None:
            continue
        kind = (kinds or {}).get(suffix, "u32")
        if kind == "u32":
            kvs.append(s(f"{a}.{suffix}") + struct.pack("<I", 4) + struct.pack("<I", value))
        else:  # u64
            kvs.append(s(f"{a}.{suffix}") + struct.pack("<I", 10) + struct.pack("<Q", value))
    out = b"GGUF" + struct.pack("<I", 3) + struct.pack("<Q", 0) + struct.pack("<Q", len(kvs)) + b"".join(kvs)
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("wb") as f:
        f.write(out)
        if size is not None:
            f.truncate(size)  # sparse


EST_FILES = [
    ("gqa", {}),
    ("mha-no-kv", {"kv_heads": None, "heads": 16, "width": 2048, "layers": 28}),
    ("odd-width", {"layers": 3, "heads": 7, "kv_heads": 3, "width": 1000, "size": 7 * 1048576 + 12345}),
    ("sparse-70g", {"layers": 80, "heads": 64, "width": 8192, "size": 70 * 1024 ** 3 + 1}),
    ("qwen2-u64", {"arch": "qwen2", "layers": 24, "heads": 14, "kv_heads": 2, "width": 896,
                   "kinds": {"block_count": "u64", "embedding_length": "u64"}}),
    ("heads-zero", {"heads": 0, "kv_heads": 0}),
    ("no-layers", {"layers": None}),
    ("no-arch", {"arch": None}),
]
EST_FILE_SHAPES = [(8192, "f16"), (131072, "q8_0"), (1000, "q4_0"), (4096, "q2_k")]


class VramEstimates(Differential):
    """A17. estimate_vram_from_ingredients is observable at full precision
    through POST /api/placement_preview: a catalog alias on a node with no
    GPUs answers ok:false with est_mb = total_mb, and a gpu_layers:0
    profile answers ok:true with the same est_mb. estimate_vram_mb (the
    GGUF-path variant) has no full-precision output in v0.9.7: preview
    covers only the alias path, and path placement (spawn) exposes only
    the fit decision. Its observable output is POST /api/layout/plan's
    estimate for a profile whose default_model the CP can read and no
    catalog row names: i32(total_mb) (times 1 + the multi-GPU overhead
    for several GPUs) spread over the GPUs, or source "unknown" with 0 MB
    when the estimator throws."""

    def test_ingredients_through_placement_preview(self):
        """Fixed release defect C78 #24 (rust-agent/DEVIATIONS.md;
        rust-cp/PARITY.md): a row whose n_heads is 0 or missing, or whose
        n_layers is missing (EST_NO_INGREDIENTS_C78), makes the release
        500; Rust sizes it by its weights (size_mb + 1024 MB, KV cache not
        counted). Pinned per engine except under the unknown KV type q2_k,
        which is still a 500 on both (the profile's error) and compared."""
        def scenario(l, extra):
            l.start()
            a = l.fake("a")
            models = []
            for alias, ing in EST_INGREDIENTS:
                entry_ = {"alias": alias, "path": f"/models/{alias}.gguf", "architecture": "llama"}
                entry_.update({k: v for k, v in ing.items() if v is not None})
                models.append(entry_)
            steps = [l.call("POST", "/register", register_body("cpu", a.url, hardware={"gpus": []},
                                                                models=models))]
            for alias, _ in EST_INGREDIENTS:
                for i, (ctx, kv) in enumerate(EST_SHAPES):
                    for layers in (99, 0):
                        name = f"e-{alias}-{i}-{layers}"
                        steps.append(l.call("POST", "/api/profiles", {"name": name, "profile": {
                            "binary": "llama-server", "intent": {"gpu_layers": layers}, "context": ctx,
                            "kv_type": kv, "default_port": 18080, "model_alias": alias}})["status"])
                        steps.append(l.call("POST", "/api/placement_preview", {"profile_name": name}))
                        if alias in EST_NO_INGREDIENTS_C78 and kv != "q2_k":
                            mark_split(extra, steps, "C78 #24", release=C78_INTERNAL,
                                       rust={"status": 200, "headers": {"content-type": "application/json"},
                                             "body": weights_only_preview_c78(alias, layers)})
            return steps
        transcripts, _ = self.run_split(scenario)
        previews = [s for s in transcripts["hemlock"] if isinstance(s, dict) and "placement_preview" in s["request"]]
        # Not parity of nothing: real estimates on both paths.
        self.assertTrue(any(p["body"].get("ok") is False and "est_mb" in p["body"] for p in previews))
        self.assertTrue(any(p["body"].get("ok") is True and "est_mb" in p["body"] for p in previews))
        gqa = previews[0]["body"]
        # 2 * 32 * 8 * 128 * 2 B * 8192 / 2^20 = 1024 MB KV + 5000 + 1024.
        self.assertEqual(gqa["est_mb"], 7048)

    def test_gguf_path_through_layout_plan(self):
        def scenario(l, _):
            a, b, work, sick, profiles = layout_fleet(l)
            steps = []
            for stem, shape in EST_FILES:
                path = l.root / f"est/{stem}.gguf"
                est_gguf(path, **shape)
                for i, (ctx, kv) in enumerate(EST_FILE_SHAPES):
                    name = f"g-{stem}-{i}"
                    steps.append(l.call("POST", "/api/profiles", {"name": name, "profile": {
                        "binary": "llama-server", "intent": {"context": ctx, "gpu_layers": 99},
                        "kv_type": kv, "default_port": 19555, "default_model": str(path)}})["status"])
                    for gpus in ([1], [0, 1]):
                        step = layout_call(l, "POST", "/api/layout/plan", {
                            "desired": [entry("chat", "a", [0], work["chat"].port), entry(name, "a", gpus)],
                            "pin": False, "margin_mb": 0})
                        body = step["body"]
                        if step["status"] == 200 and isinstance(body, dict):
                            body = {"estimates": [e for e in body.get("estimates", []) if name in e.get("profiles", [])],
                                    "notes": [n for n in body.get("notes", []) if name in json.dumps(n)]}
                        steps.append({"status": step["status"], "body": body, "gpus": gpus, "profile": name})
            return steps
        transcripts, _ = self.run_both(scenario)
        plans = [s for s in transcripts["hemlock"] if isinstance(s, dict) and "profile" in s]
        gqa = next(p for p in plans if p["profile"] == "g-gqa-0" and p["gpus"] == [1])
        # weights = header bytes / 2^20 (~0), KV 1024 MB, overhead 1024 -> i32 2048.
        self.assertEqual(gqa["body"]["estimates"][0]["mb"], {"1": 2048}, gqa)
        self.assertTrue(any("GGUF estimate" in json.dumps(p) for p in plans))
        # A throwing estimator (zero/missing heads or layers, no arch, unknown
        # KV type) is -1, which the plan reports as source "unknown", 0 MB.
        thrown = next(p for p in plans if p["profile"] == "g-gqa-3" and p["gpus"] == [1])
        self.assertEqual((thrown["body"]["estimates"][0]["source"], thrown["body"]["estimates"][0]["total_mb"]),
                         ("unknown", 0), thrown)


def raw_http(port, data, *, timeout=60):
    """Send raw bytes and return every byte that came back. A reset after
    the response (the release closes with unread request bytes) ends the
    read."""
    sock = socket.create_connection(("127.0.0.1", port))
    sock.settimeout(timeout)
    out = b""
    try:
        try:
            sock.sendall(data)
        except (BrokenPipeError, ConnectionResetError):
            pass  # answered and closed before the whole body was read
        while True:
            piece = sock.recv(65536)
            if not piece:
                break
            out += piece
    except ConnectionResetError:
        pass
    finally:
        sock.close()
    return out


def wire_answer(raw, *, head_request=False, what="answer"):
    """A raw answer as the difference-4/14 pins compare it, by
    semantic_http's rules but for status numbers parse_response refuses
    (0, 1000, a 1xx as the final answer): (view, complete). The view is the
    status code from the status line (None without one), the application
    headers (app_headers) and the body text, chunked coding removed.
    `complete` says the whole answer arrived: a terminated head and the
    whole body by its framing. A Content-Length must not be shorter than
    the body sent after it (where a body is allowed); the reason phrase,
    header order and case and framing headers are not compared."""
    head, sep, rest = raw.partition(b"\r\n\r\n")
    lines = head.decode("latin-1").split("\r\n")
    match = re.match(r"HTTP/\d\.\d (\d+)(?: |$)", lines[0])
    status = int(match.group(1)) if match else None
    pairs = [(name.strip(), value.strip()) for name, _, value in (line.partition(":") for line in lines[1:]
                                                                  if ":" in line)]
    fields = {k.lower(): v for k, v in pairs}
    body, complete = rest, bool(sep) and status is not None
    bodiless = head_request or status is None or 100 <= status < 200 or status in (204, 304)
    if "chunked" in fields.get("transfer-encoding", "").lower():
        decoded = sem.dechunk(rest)
        complete = complete and decoded is not None
        body = rest if decoded is None else decoded
    elif "content-length" in fields and not bodiless:
        length = int(fields["content-length"])
        if len(rest) > length:
            raise AssertionError(f"{what}: Content-Length {length} but {len(rest)} body bytes: {raw[:400]!r}")
        complete = complete and len(rest) == length
    return {"status": status, "headers": app_headers(pairs), "body": body.decode("latin-1")}, complete


def put_settings_raw(head, body=b""):
    return b"PUT /api/settings HTTP/1.1\r\nHost: x\r\n%sConnection: close\r\n\r\n%s" % (head, body)


INVENTORY_SHAPES = [
    # Objects are walked by value; strings by character (the first
    # property access throws, "" walks nothing); numbers throw.
    '{"node_id":"m1","hostname":"h","models":{"a":{"alias":"a","path":"/p","size_mb":1}}}',
    '{"node_id":"m2","hostname":"h","models":"ab"}',
    '{"node_id":"m3","hostname":"h","models":""}',
    '{"node_id":"m4","hostname":"h","models":5}',
    '{"node_id":"u1","hostname":"h","unmanaged_processes":{"x":{"pid":3,"process_name":"x","vram_mb":1}}}',
    '{"node_id":"u2","hostname":"h","unmanaged_processes":"ab"}',
    '{"node_id":"u3","hostname":"h","unmanaged_processes":""}',
    '{"node_id":"g1","hostname":"h","hardware":{"gpus":{"a":{"index":0,"total_mb":10,"free_mb":5}}}}',
    # Keys already in sorted order: member order is difference 2.
    '{"node_id":"g2","hostname":"h","hardware":{"gpus":{"a":{"index":0,"total_mb":10,"free_mb":5},'
    '"b":{"index":1,"total_mb":20,"free_mb":5,"used_mb":3}}}}',
    '{"node_id":"g3","hostname":"h","hardware":{"gpus":"ab"}}',
    '{"node_id":"g4","hostname":"h","hardware":{"gpus":""}}',
    '{"node_id":"d1","hostname":"h","hardware":{"disks":{"a":{"path":"/","role":"r","free_mb":5}}}}',
    '{"node_id":"d2","hostname":"h","hardware":{"disks":"ab"}}',
    '{"node_id":"s1","hostname":"h","service_vram":[{"id":"s","profile":"shared:g","state":"running",'
    '"vram_mb":{"0":1},"vram_total_mb":1,"uptime_s":100,"members":{"a":{"profile":"a","fp":"1"}}}]}',
    '{"node_id":"s2","hostname":"h","service_vram":[{"id":"s","profile":"shared:g","state":"running",'
    '"vram_mb":{"0":1},"vram_total_mb":1,"uptime_s":100,"members":"ab"}]}',
    '{"node_id":"s3","hostname":"h","service_vram":[{"id":"s","profile":"shared:g","state":"running",'
    '"vram_mb":{"0":1},"vram_total_mb":1,"uptime_s":100,"members":""}]}',
    '{"node_id":"s4","hostname":"h","service_vram":[{"id":"s","profile":"shared:g","state":"running",'
    '"vram_mb":{"0":1},"vram_total_mb":1,"uptime_s":100,"members":null}]}',
    '{"node_id":"s5","hostname":"h","service_vram":[{"id":"s","profile":"shared:g","state":"running",'
    '"vram_mb":{"0":1},"vram_total_mb":1,"uptime_s":100,"members":5}]}',
    '{"node_id":"v1","hostname":"h","service_vram":{"a":{"id":"s","profile":"p","state":"running",'
    '"vram_mb":{"0":1},"vram_total_mb":1,"uptime_s":100,"profile_fp":"f"}}}',
    '{"node_id":"v2","hostname":"h","service_vram":"ab"}',
]

NUL_BODIES = [
    ("PUT", "/api/settings", b'{"db_backup_keep":"5"}\x00junk'),
    ("PUT", "/api/settings", b'{"db_backup_keep":"6"\x00}'),
    ("PUT", "/api/settings", b'\x00{"db_backup_keep":"6"}'),
    ("POST", "/api/profiles", b'{"name":"p1","profile":{"binary":"llama-server"}}\x00{'),
    ("POST", "/register", b'{"node_id":"n1","hostname":"h"}\x00xx'),
    ("POST", "/register", b'{"node_id":"n2","hostname":"h\x00x"}'),
    ("PUT", "/api/profile-aliases", b'{"alias_name":"a","target_profile":"p1"}\x00x'),
    ("POST", "/mcp", b'{"jsonrpc":"2.0","id":1,"method":"ping"}\x00x'),
    ("POST", "/api/placement_preview", b'{"profile_name":"p1"}\x00x'),
    ("PATCH", "/api/nodes/n1", b'{"state":"draining"}\x00x'),
    ("POST", "/services/stop", b'{"id":"s","node_id":"zz"}\x00x'),
    ("POST", "/api/bench", b'{"target_node":"n1"}\x00x'),
    ("POST", "/models/distribute", b'{"alias":"a"}\x00x'),
    ("POST", "/api/layout/plan", b'{"services":[]}\x00x'),
]
# NUL_BODIES entries cut to invalid JSON at the NUL (C72: 500 → 400).
NUL_SETTINGS_C72 = (1, 2)

# Arguments that match the tool's inputSchema but make the release's
# handler throw: the thrown texts are compared.
MCP_THROWS = [
    ("spawn_service", {"profile": "p-str"}), ("spawn_service", {"profile": "p-null"}),
    ("spawn_service", {"profile": "p-arr"}), ("spawn_service", {"profile": "p-big"}),
    ("get_layout_run", {"run_id": None}),
]
# Off the advertised inputSchema, but v0.9.7 acts on them as POST /services
# does (the string is forwarded to the agent): Rust's checked schema accepts
# them too (C76 `accepted_schema`), compared.
MCP_SCHEMA_ACCEPTED = [
    ("spawn_service", {"profile": "chat", "gpus": "0", "node_id": "gpu1"}),
]
# Arguments that do not match the inputSchema: the release's handler throws
# or refuses them (a tool result, isError true), Rust refuses them with
# -32602 before the tool runs (C76, #57).
MCP_SCHEMA_REFUSED = [
    ("spawn_service", {"profile": "chat", "node_id": {"a": 1}, "gpus": [0]}),
    ("spawn_service", {"profile": "chat", "node_id": [1], "gpus": [0]}),
    ("spawn_service", {"profile": {"a": 1}}), ("spawn_service", {"profile": ["chat"]}),
    ("spawn_service", {"profile": "chat", "device": 5}), ("spawn_service", {"profile": "chat", "device": {"x": 1}}),
    ("stop_service", {"id": {"a": 1}, "node_id": "gpu1"}), ("stop_service", {"id": "s", "node_id": {"a": 1}}),
    ("stop_service", {"id": "s", "node_id": [1, 2]}),
    ("get_layout_run", {"run_id": {"a": 1}}), ("get_layout_run", {"run_id": [1]}),
    ("plan_layout", {"desired": "x"}),
    ("plan_layout", {"desired": [{"profile": "chat", "node_id": "gpu1", "gpus": "x"}]}),
    ("plan_layout", {"desired": [{"profile": "chat", "node_id": "gpu1", "gpus": [0], "port": "abc"}]}),
    ("plan_layout", {"desired": [], "margin_mb": "x"}), ("plan_layout", {"desired": [], "margin_mb": {"a": 1}}),
    ("plan_layout", {"desired": [{"profile": {"a": 1}, "node_id": "gpu1", "gpus": [0]}]}),
    ("plan_layout", {"desired": [{"profile": "chat", "node_id": 5, "gpus": [0]}]}),
    ("plan_layout", {"desired": [5]}),
    ("plan_layout", {"desired": [{"profile": "chat", "node_id": "gpu1", "gpus": [{"a": 1}]}]}),
    ("resolve_profile", {"profile": None}), ("resolve_profile", {}),
]
# Not a GPU index: the release forwards it and the agent spawns with
# CUDA_VISIBLE_DEVICES "0,x" (isError false); Rust refuses it with -32602.
MCP_SCHEMA_REFUSED_RELEASE_SPAWNS = [
    ("spawn_service", {"profile": "chat", "gpus": [0, "x"], "node_id": "gpu1"}),
]


def assert_explicit_mcp_spawns_probe_the_port_c83(test, extras):
    """C83 (#26): the agent requests of each MCP_SCHEMA_ACCEPTED spawn
    (node_id + gpus, no port), cut from RcDifferences.test_diff_28's
    compared logs. The release asks no agent for a /port_check and sends
    `port: null`; Rust's pick_port asks the agent it spawns on for its
    GET /services (the ports already claimed) and one or more POST
    /port_check, then sends that agent a POST /services whose port is the
    last one probed. Every other request, and every other member of the POST
    /services bodies, is the same on both engines."""
    probe = ("POST", "/port_check")
    release_all, rust_all = extras["hemlock"]["c83 mcp spawns"], extras["rust"]["c83 mcp spawns"]
    test.assertEqual((len(release_all), len(rust_all)), (len(MCP_SCHEMA_ACCEPTED),) * 2)

    def same_elsewhere(log):
        # The log without pick_port's requests (a GET /services right before
        # the first probe, and the probes), each POST /services port blanked.
        out = []
        for i, r in enumerate(log):
            if (r["method"], r["path"]) == probe:
                continue
            if ((r["method"], r["path"]) == ("GET", "/services") and i + 1 < len(log)
                    and (log[i + 1]["method"], log[i + 1]["path"]) == probe
                    and probe not in [(q["method"], q["path"]) for q in log[:i]]):
                test.assertEqual(r["body"], None, r)
                continue
            if (r["method"], r["path"]) == ("POST", "/services"):
                r = dict(r, body=dict(r["body"], port="<split C83 #26>"))
            out.append(r)
        return out
    for case, release, rust in zip(MCP_SCHEMA_ACCEPTED, release_all, rust_all):
        label = f"C83 #26 {case}"
        test.assertEqual(sorted(release), sorted(rust), label)
        spawned = 0
        for name in sorted(release):
            test.assertNotIn(probe, [(r["method"], r["path"]) for r in release[name]], f"{label} hemlock {name}")
            for engine, log in (("hemlock", release[name]), ("rust", rust[name])):
                for r in log:
                    if (r["method"], r["path"]) == ("POST", "/services"):
                        test.assertIn("port", r["body"], f"{label} {engine} {name}")
            sent = [r["body"]["port"] for r in release[name] if (r["method"], r["path"]) == ("POST", "/services")]
            test.assertEqual(sent, [None] * len(sent), f"{label} hemlock {name}")
            ours = [r["body"]["port"] for r in rust[name] if (r["method"], r["path"]) == ("POST", "/services")]
            probes = [r["body"]["port"] for r in rust[name] if (r["method"], r["path"]) == probe]
            if ours:
                test.assertEqual(len(ours), 1, f"{label} rust {name}")
                test.assertTrue(probes, f"{label} rust {name}")
                test.assertIs(type(ours[0]), int, f"{label} rust {name}")
                test.assertEqual(ours[0], probes[-1], f"{label} rust {name}")
            else:
                test.assertEqual(probes, [], f"{label} rust {name}")
            test.assertEqual(same_elsewhere(release[name]), same_elsewhere(rust[name]), f"{label} {name}")
            spawned += len(ours)
        test.assertEqual(spawned, 1, label)


DELETE = object()


def set_stored_profile(l, name, **members):
    """Rewrite a stored profile's JSON directly, past `validate_profile`
    (a value no API write can store, as an older or hand-edited DB can)."""
    with l.db() as db:
        profile = json.loads(db.execute("select profile_json from profiles where name = ?", (name,)).fetchone()[0])
    for key, value in members.items():
        if value is DELETE:
            profile.pop(key, None)
        else:
            profile[key] = value
    l.execute("update profiles set profile_json = ? where name = ?", (json.dumps(profile), name))


# Application headers of the pinned answers below.
JSON = [("content-type", "application/json")]
SSE = [("cache-control", "no-cache"), ("content-type", "text/event-stream")]

# Observed on the v0.9.7 binary and the Rust CP (difference 4): the
# release's lenient request parser (any request line with a space, header
# lines without a colon ignored, any HTTP version, the last Content-Length
# wins, no chunked decoding, a body read with one ~128 KiB read) against
# hyper's strict HTTP/1.1 parser and the 32 MiB cap. Kept: C27. Each answer
# as `wire_answer` reads it: status code, application headers, body.
DIFF_04_HEMLOCK = {
    '1 MiB body': {"status": 500, "headers": JSON, "body": '{"error":"internal"}'},
    'HTTP/9.9': {"status": 200, "headers": JSON, "body": '{"status":"ok","version":"0.9.7"}'},
    'chunked body': {"status": 500, "headers": JSON, "body": '{"error":"internal"}'},
    'duplicate content-length': {"status": 200, "headers": JSON, "body": '{"updated":[]}'},
    'garbage request line': {"status": 400, "headers": JSON, "body": '{"error":"bad request"}'},
    'header without colon': {"status": 200, "headers": JSON, "body": '{"status":"ok","version":"0.9.7"}'},
    'method only': {"status": 400, "headers": JSON, "body": '{"error":"bad request"}'},
    'nodes': [],
    'stored': {'db_backup_keep': 2, 'hf_trusted_authors': 71},
}

# The difference-4 requests the release closes on with request bytes unread
# (cp/http_server.hml: the request line or body is not consumed, then
# stream.close()); see test_diff_04_malformed_requests_and_body_sizes.
DIFF_04_HEMLOCK_RESETS = ("garbage request line", "method only", "chunked body", "1 MiB body")

DIFF_04_RUST = {
    '1 MiB body': {"status": 200, "headers": JSON, "body": '{"updated":["hf_trusted_authors"]}'},
    '33 MiB body': {"status": 413, "headers": JSON, "body": '{"error":"request body too large or unreadable"}'},
    'HTTP/9.9': {"status": 400, "headers": [], "body": ''},
    'chunked body': {"status": 200, "headers": JSON, "body": '{"updated":["db_backup_keep"]}'},
    'duplicate content-length': {"status": 400, "headers": [], "body": ''},
    'garbage request line': {"status": 400, "headers": [], "body": ''},
    'header without colon': {"status": 400, "headers": [], "body": ''},
    'method only': {"status": 400, "headers": [], "body": ''},
    'nodes': [],
    'stored': {'db_backup_keep': 1, 'hf_trusted_authors': 1048550},
}

# Difference 14: the release writes any upstream status number and a body
# on HEAD, 1xx, 204 and 304 answers; hyper writes no body there and answers
# 500 for a status it cannot represent (below 100 or above 999, and 1xx from
# an upstream). Kept: C27. Framing (Content-Length on 204/304/1xx, chunked
# coding) is not compared; each side's Content-Length is checked against
# its own body by `wire_answer`.
DIFF_14_HEMLOCK = {
    'DELETE alias': {"status": 204, "headers": [], "body": ''},
    'DELETE profile': {"status": 204, "headers": [], "body": ''},
    'HEAD /healthz': {"status": 404, "headers": JSON, "body": '{"error":"not found"}'},
    'HEAD /v1/llama': {"status": 200, "headers": JSON, "body": '{"answer":42}'},
    'upstream 0': {"status": 0, "headers": JSON, "body": '{"s":1}'},
    'upstream 0 stream': {"status": 0, "headers": SSE, "body": '{"s":1}'},
    'upstream 100': {"status": 100, "headers": JSON, "body": '{"s":1}'},
    'upstream 100 stream': {"status": 100, "headers": SSE, "body": '{"s":1}'},
    'upstream 1000': {"status": 1000, "headers": JSON, "body": '{"s":1}'},
    'upstream 1000 stream': {"status": 1000, "headers": SSE, "body": '{"s":1}'},
    'upstream 101': {"status": 101, "headers": JSON, "body": '{"s":1}'},
    'upstream 101 stream': {"status": 101, "headers": SSE, "body": '{"s":1}'},
    'upstream 204': {"status": 204, "headers": JSON, "body": '{"s":1}'},
    'upstream 204 stream': {"status": 204, "headers": SSE, "body": '{"s":1}'},
    'upstream 304': {"status": 304, "headers": JSON, "body": '{"s":1}'},
    'upstream 304 stream': {"status": 304, "headers": SSE, "body": '{"s":1}'},
    'upstream 600': {"status": 600, "headers": JSON, "body": '{"s":1}'},
    'upstream 600 stream': {"status": 600, "headers": SSE, "body": '{"s":1}'},
    'upstream 99': {"status": 99, "headers": JSON, "body": '{"s":1}'},
    'upstream 99 stream': {"status": 99, "headers": SSE, "body": '{"s":1}'},
    'upstream 999': {"status": 999, "headers": JSON, "body": '{"s":1}'},
    'upstream 999 stream': {"status": 999, "headers": SSE, "body": '{"s":1}'},
}

# The Rust side also relays the upstream's own Content-Type (fixed release
# defect C77 #37: the release labels every relayed answer application/json,
# text/event-stream for a stream request) and marks a relayed stream
# no-cache when the upstream sets no Cache-Control, as the release does.
CC_JSON = [("cache-control", "no-cache"), ("content-type", "application/json")]
DIFF_14_RUST = {
    'DELETE alias': {"status": 204, "headers": [], "body": ''},
    'DELETE profile': {"status": 204, "headers": [], "body": ''},
    'HEAD /healthz': {"status": 404, "headers": JSON, "body": ''},
    'HEAD /v1/llama': {"status": 200, "headers": JSON, "body": ''},
    'upstream 0': {"status": 500, "headers": JSON, "body": ''},
    'upstream 0 stream': {"status": 500, "headers": CC_JSON, "body": ''},
    'upstream 100': {"status": 500, "headers": [], "body": ''},
    'upstream 100 stream': {"status": 500, "headers": [], "body": ''},
    'upstream 1000': {"status": 500, "headers": JSON, "body": '{"s":1}'},
    'upstream 1000 stream': {"status": 500, "headers": CC_JSON, "body": '{"s":1}'},
    'upstream 101': {"status": 101, "headers": JSON, "body": ''},
    'upstream 101 stream': {"status": 101, "headers": CC_JSON, "body": ''},
    'upstream 204': {"status": 204, "headers": JSON, "body": ''},
    'upstream 204 stream': {"status": 204, "headers": CC_JSON, "body": ''},
    'upstream 304': {"status": 304, "headers": JSON, "body": ''},
    'upstream 304 stream': {"status": 304, "headers": CC_JSON, "body": ''},
    'upstream 600': {"status": 600, "headers": JSON, "body": '{"s":1}'},
    'upstream 600 stream': {"status": 600, "headers": CC_JSON, "body": '{"s":1}'},
    'upstream 99': {"status": 500, "headers": JSON, "body": ''},
    'upstream 99 stream': {"status": 500, "headers": CC_JSON, "body": ''},
    'upstream 999': {"status": 999, "headers": JSON, "body": '{"s":1}'},
    'upstream 999 stream': {"status": 999, "headers": CC_JSON, "body": '{"s":1}'},
}

# Difference 20: the release's curl inherits a blocked SIGTERM, so a
# TERMed curl that printed "partial" goes on and its output is parsed.
DIFF_20_HEMLOCK_SIGTERM = {"error": "HF unreachable: Unexpected character 'p' in JSON"}


class RcDifferences(Differential):
    """A12: rust-cp/PARITY.md differences 4, 9, 11, 12, 13, 14, 18, 20 and
    28 against the v0.9.7 binary. Matched ones compare full transcripts;
    kept ones pin the release's and Rust's behaviour explicitly
    (rust-agent/DEVIATIONS.md C27)."""

    def test_diff_09_inventory_shapes_no_agent_sends(self):
        """Fixed release defect C81 #19: a `gpus` or `disks` string the
        release cannot walk (g3, d2) is a 500 on its /register, and g3's
        stored `gpus` a 500 on every later GET /nodes; Rust stores no sample
        for it, answers 200 and lists `gpus: []` (pinned per engine; the
        tables are compared)."""
        def scenario(l, extra):
            l.start(WITCHGRID_MEASURE_MIN_UPTIME_S="10")
            steps = []
            for body in INVENTORY_SHAPES:
                node = json.loads(body)["node_id"]
                steps.append(l.call("POST", "/register", body))
                if node in ("g3", "d2"):
                    mark_split(extra, steps, "C81 #19", release=C81_INTERNAL, rust=c81_registered(node))
                steps.append(l.call("GET", "/nodes"))
                if node == "g3":
                    mark_split(extra, steps, "C81 #19", release=C81_INTERNAL,
                               rust={"status": 200, "headers": C79_JSON,
                                     "body": [c81_node("g3", {"gpus": []})]})
                dump = tables(l, *((t, f"select * from {t} order by 1, 2") for t in (
                    "nodes", "node_models", "node_unmanaged_procs", "node_samples", "profile_vram")))
                for rows in dump.values():
                    for row in rows:
                        for key, value in row.items():
                            if key.endswith("_json") and isinstance(value, str):
                                row[key] = json.loads(value)  # member order is difference 2
                steps.append(dump)
                for table in ("nodes", "node_models", "node_unmanaged_procs", "node_samples", "profile_vram"):
                    l.execute(f"delete from {table}")
            return steps
        transcripts, _ = self.run_split(scenario)
        # Not parity of nothing: object values are walked (rows inserted)
        # before the release's `models.length` fails.
        first = transcripts["hemlock"][2]
        self.assertEqual([r["alias"] for r in first["node_models"]], ["a"])
        self.assertEqual(transcripts["hemlock"][0]["status"], 500)

    def test_diff_11_request_bodies_end_at_the_first_nul(self):
        """Fixed release defect C72 (#50): the two settings bodies cut to
        invalid JSON at the NUL are a 500 in the release and a 400
        `bad json` in Rust (asserted per engine, the rest compared). The
        preview of p1 is a C84 #33 split."""
        def scenario(l, extra):
            l.start()
            steps, extra["c72"] = [], []
            for index, (method, path, body) in enumerate(NUL_BODIES):
                (extra["c72"] if index in NUL_SETTINGS_C72 else steps).append(l.call(method, path, body))
                if path == "/api/placement_preview":
                    # C84 #33: p1 has neither model_alias nor
                    # default_model; Rust says so, as spawn does.
                    mark_split(extra, steps, "C84 #33", release=C84_ONLY_CATALOG, rust={
                        "status": 200, "headers": C79_JSON, "body": {
                            "ok": False,
                            "reason": "no model resolved for p1 (profile has no model_alias and no default_model)"}})
            steps += [l.call("GET", "/api/settings"), l.call("GET", "/nodes"), l.call("GET", "/api/profile-aliases")]
            return steps
        transcripts, extras = self.run_split(scenario)
        self.assertEqual(transcripts["hemlock"][0]["status"], 200)
        self.assertEqual(transcripts["hemlock"][5]["body"], {"jsonrpc": "2.0", "id": 1, "result": {}})
        for theirs, ours in zip(extras["hemlock"]["c72"], extras["rust"]["c72"], strict=True):
            self.assertEqual(theirs["status"], 500, theirs)
            self.assertIn(theirs["body"], ({"error": "internal"}, '{"error":"internal"}'), theirs)
            self.assertEqual((ours["status"], ours["body"]), (400, {"error": "bad json"}), ours)
        self.assertEqual(len(extras["rust"]["c72"]), len(NUL_SETTINGS_C72))

    def test_diff_12_typed_ports_and_odd_listings_in_placement(self):
        def scenario(l, _):
            _, (a, b, c), _ = build_fleet(l)
            steps = []
            for port in ("abc", "18085", None, 18085.5, True, [1], {"a": 1}, -5, 70000, 5000000000, DELETE):
                set_stored_profile(l, "chat", default_port=port)
                step = l.call("POST", "/services", {"profile": "chat"})
                step["case"] = f"default_port {'<absent>' if port is DELETE else port!r}"
                steps.append(step)
            for port in ("19001", "x", 1.5, True, None, 0):
                for body in ({"profile": "cpuchat", "port": port},
                             {"profile": "chat", "node_id": "gpu1", "gpus": [0], "port": port}):
                    step = l.call("POST", "/services", body)
                    step["case"] = f"request port {port!r}"
                    steps.append(step)
            for listing in ({"s": {"port": 18200, "alive": True}}, "abc", 5, [5], [{"port": "18200"}],
                            [{"port": None}], [{"nope": 1}]):
                c.set("/services", 200, listing, method="GET")
                step = l.call("POST", "/services", {"profile": "cpuchat", "device": "cpu"})
                step["case"] = f"listing {listing!r}"
                steps.append(step)
            l.execute("update nodes set state = 'disabled' where node_id = 'gpu1'")
            for gpus in ({"x": {"index": 0, "total_mb": 24000, "free_mb": 20000}}, "ab",
                         [{"index": "0", "total_mb": "24000", "free_mb": "20000"}],
                         [{"index": 0, "total_mb": 24000, "free_mb": None}]):
                l.execute("update nodes set hardware_json = ? where node_id = 'gpu2'",
                          (json.dumps({"gpus": gpus, "ram_free_mb": 1}),))
                for path, body in (("/api/placement_preview", {"profile_name": "split"}),
                                   ("/api/placement_preview", {"profile_name": "chat"}),
                                   ("/services", {"profile": "cpuchat"})):
                    step = l.call("POST", path, body)
                    step["case"] = f"gpus {gpus!r}"
                    steps.append(step)
            steps.append(agent_logs(l, a, b, c))
            return steps
        transcripts, _ = self.run_both(scenario)
        # The typed `default_port: i32` parameter throws before any agent call.
        self.assertEqual(transcripts["hemlock"][0]["status"], 500)
        self.assertEqual(transcripts["hemlock"][3]["status"], 200)

    def test_diff_13_truncated_gguf_files(self):
        import struct

        def scenario(l, _):
            _, (a, b, c), _ = build_fleet(l)
            full = l.root / "models/full.gguf"
            write_tiny_gguf(full)
            data = full.read_bytes()
            # The same header with the string array last (6 KVs, no f32).
            array_last = data[:16] + struct.pack("<Q", 6) + data[24:len(data) - 36]
            files = [(f"cut-{n}", data[:n]) for n in range(len(data) + 1)]
            files += [(f"arr-{n}", array_last[:n]) for n in range(len(array_last) - 12, len(array_last) + 1)]
            files.append(("magic", b"XXXX" + data[4:]))
            steps = [{"sizes": [len(data), len(array_last)]}]
            for stem, content in files:
                path = l.root / f"models/{stem}.gguf"
                path.write_bytes(content)
                layer_choices = (0, 99) if stem.startswith("arr") or len(content) >= len(data) - 40 else (0,)
                for layers in layer_choices:
                    name = f"{stem}-{layers}"
                    l.call("POST", "/api/profiles", {"name": name, "profile": {
                        "binary": "llama-server", "intent": {"gpu_layers": layers}, "context": 8192,
                        "kv_type": "q8_0", "default_port": 18300, "default_model": str(path)}})
                    steps.append([name, l.call("POST", "/services", {"profile": name})["status"]])
            steps.append(agent_logs(l, a, b, c))
            return steps
        transcripts, _ = self.run_both(scenario)
        statuses = dict(s for s in transcripts["hemlock"] if isinstance(s, list))
        # A cut inside the trailing (skipped, never indexed) f32 is read as
        # complete; one byte earlier, inside its type tag, fails.
        size = transcripts["hemlock"][0]["sizes"][0]
        self.assertEqual((statuses[f"cut-{size - 4}-0"], statuses[f"cut-{size - 5}-0"]), (200, 500))
        self.assertEqual(statuses[f"cut-{size}-0"], 200)

    def test_diff_28_mcp_thrown_texts(self):
        def scenario(l, extra):
            _, (a, b, c), _ = build_fleet(l)
            for name, port in (("p-str", "abc"), ("p-null", None), ("p-arr", [1]), ("p-big", 5000000000)):
                l.call("POST", "/api/profiles", {"name": name, "profile": {
                    "binary": "llama-server", "intent": {"context": 4096, "gpu_layers": 0}, "context": 4096,
                    "kv_type": "f16", "default_port": 18200, "model_alias": "m7"}})
                set_stored_profile(l, name, default_port=port)
            steps = []
            # C83 #26: the agent requests of each MCP_SCHEMA_ACCEPTED spawn
            # (explicit, no port) are cut from the compared logs and checked
            # by assert_explicit_mcp_spawns_probe_the_port_c83.
            cuts, extra["c83 mcp spawns"] = [], []
            for index, (tool, arguments) in enumerate(MCP_THROWS + MCP_SCHEMA_ACCEPTED):
                seen = {f.name: len(f.log()) for f in (a, b, c)}
                step = tool_call(l, index, tool, arguments)
                step["case"] = [tool, arguments]
                steps.append(step)
                if index >= len(MCP_THROWS):
                    logs = {f.name: f.log() for f in (a, b, c)}
                    cuts.append({name: (seen[name], len(log)) for name, log in logs.items()})
                    extra["c83 mcp spawns"].append(
                        {name: l.normalize(log[seen[name]:]) for name, log in logs.items()})
            steps.append(agent_logs_without(l, (a, b, c), cuts))
            # C76, asserted per engine below: after the logs, since the
            # release's tools may reach agents before they throw.
            refused = []
            for index, (tool, arguments) in enumerate(MCP_SCHEMA_REFUSED + MCP_SCHEMA_REFUSED_RELEASE_SPAWNS,
                                                      start=len(MCP_THROWS) + len(MCP_SCHEMA_ACCEPTED)):
                step = tool_call(l, index, tool, arguments)
                step["case"] = [tool, arguments]
                refused.append(step)
            extra["refused"] = refused
            # Asserted per engine below (C67): the release starts a
            # background apply that re-snapshots the fleet, so last, after
            # the logs, and outside the compared transcript.
            step = tool_call(l, 99, "apply_layout", {"confirm": True, "desired": [], "wait_s": "soon"})
            step["case"] = "apply wait_s soon"
            with l.db() as db:
                runs = db.execute("select count(*) from layout_runs").fetchone()[0]
            extra["apply_soon"] = (step, runs)
            return steps
        # The thrown texts are this test's subject: error text kept.
        transcripts, extras = self.run_both(scenario, compare_error_text=True)
        assert_explicit_mcp_spawns_probe_the_port_c83(self, extras)
        # Fixed release defect (C67, issue #47; rust-cp/PARITY.md "Fixed
        # release defects"): the release throws on wait_s "soon" (a tool
        # error naming the throw) after it has created and started the run;
        # Rust refuses it before any run row exists.
        for engine in ENGINES:
            step, runs = extras[engine]["apply_soon"]
            self.assertEqual(step["status"], 200, (engine, step))
        hemlock_step, hemlock_runs = extras["hemlock"]["apply_soon"]
        self.assertIs(hemlock_step["body"]["result"]["isError"], True, hemlock_step)
        self.assertEqual(hemlock_runs, 1, hemlock_step)
        self.assertIn("tool 'apply_layout' failed: ", json.dumps(tool_block(hemlock_step)["text"]), hemlock_step)
        # Since C76 (#57) a wait_s that is not an integer is refused by the
        # tool's inputSchema (-32602) before the route is reached; still no run.
        rust_step, rust_runs = extras["rust"]["apply_soon"]
        self.assertEqual(rust_runs, 0, rust_step)
        self.assertEqual(rust_step["body"]["error"]["code"], -32602, rust_step)
        self.assertIn("arguments.wait_s must be an integer", rust_step["body"]["error"]["message"], rust_step)
        # C76: schema-refused arguments (the release throws in the tool).
        self.assertEqual(len(extras["hemlock"]["refused"]),
                         len(MCP_SCHEMA_REFUSED) + len(MCP_SCHEMA_REFUSED_RELEASE_SPAWNS))
        for index, (release, rust) in enumerate(zip(extras["hemlock"]["refused"], extras["rust"]["refused"])):
            self.assertEqual(release["status"], 200, release)
            spawns = index >= len(MCP_SCHEMA_REFUSED)
            self.assertIs(release["body"]["result"]["isError"], not spawns, release)
            if spawns:
                self.assertEqual(tool_block(release)["text"]["state"], "starting", release)
            self.assertEqual((rust["status"], rust["body"]["error"]["code"]), (200, -32602), rust)
            self.assertNotIn("result", rust["body"], rust)
        release_steps = transcripts["hemlock"] + extras["hemlock"]["refused"]
        texts = [tool_block(s)["text"] for s in release_steps if isinstance(s, Step) and tool_block(s)]
        self.assertIn({"error": "tool 'spawn_service' failed: Cannot convert string to i32 via type annotation. "
                                'Use i32("...") instead.'}, texts)
        self.assertIn({"error": "tool 'stop_service' failed: Cannot convert object to string"}, texts)

    def test_diff_20_curl_exec_failures_and_signal_mask(self):
        def scenario(l, extra):
            fakebin = l.root / "fakebin"
            fakebin.mkdir()
            curl = fakebin / "curl"
            # No real curl on this PATH: nothing can reach the network.
            l.start(PATH=str(fakebin))
            steps = []
            search = ("/api/hf/search", {"q": "x"})
            for case, setup in (
                ("missing", lambda: None),
                ("not executable", lambda: (curl.write_text("#!/bin/sh\nexit 0\n"), curl.chmod(0o600))),
                ("bad interpreter", lambda: (curl.write_text("#!/nonexistent/sh\n"), curl.chmod(0o700))),
                ("exec format", lambda: (curl.write_text("not a script"), curl.chmod(0o700))),
                ("directory", lambda: (curl.unlink(), curl.mkdir())),
            ):
                setup()
                for path, body in (search, ("/api/hf/files", {"repo": "a/b"}), ("/api/hf/discover", {})):
                    step = l.call("POST", path, body)
                    step["case"] = case
                    steps.append(step)
            curl.rmdir()
            curl.write_text("#!/bin/sh\nkill -9 $$\n")
            curl.chmod(0o700)
            step = l.call("POST", *search)
            step["case"] = "SIGKILL"
            steps.append(step)
            # The signal mask curl inherits (kept difference).
            curl.write_text("#!/bin/sh\nm=$(/usr/bin/grep -E '^Sig(Blk|Ign)' /proc/self/status | /usr/bin/tr '\\n\\t' '  ')"
                            "\nprintf '[{\"id\":\"%s\"}]\\n200' \"$m\"\n")
            mask = l.call("POST", *search)["body"][0]["id"]
            extra["blocked"] = re.search(r"SigBlk: ([0-9a-f]+)", mask).group(1)
            # SIGTERM to a curl that has printed part of its answer.
            curl.write_text("#!/bin/sh\nprintf 'partial'\nkill -TERM $$\nprintf '\\n200'\n")
            extra["sigterm"] = l.call("POST", *search)["body"]
            return steps
        # Every case answers 502; the curl exit status inside the error text
        # is the only thing telling them apart: text kept.
        transcripts, extras = self.run_both(scenario, compare_error_text=True)
        self.assertEqual(transcripts["hemlock"][0]["body"], {"error": "HF unreachable: curl exit 127: "})
        self.assertEqual(transcripts["hemlock"][-1]["body"], {"error": "HF unreachable: curl exit -1: "})
        # Kept (C27): the release's exec_argv starts curl with every
        # blockable signal blocked except SIGINT and SIGCHLD..., so a SIGTERM
        # does not stop it and its printed output is read as an answer with
        # status 0; Rust starts curl with an empty mask, so the SIGTERM ends
        # it (exit -1).
        self.assertEqual(int(extras["hemlock"]["blocked"], 16) & (1 << (signal.SIGTERM - 1)), 1 << (signal.SIGTERM - 1))
        self.assertEqual(extras["hemlock"]["blocked"], "fffffffe7ffbfeff")
        self.assertEqual(extras["hemlock"]["sigterm"], DIFF_20_HEMLOCK_SIGTERM)
        self.assertEqual(int(extras["rust"]["blocked"], 16), 0)
        self.assertEqual(extras["rust"]["sigterm"], {"error": "HF unreachable: curl exit -1: partial"})

    def test_diff_04_malformed_requests_and_body_sizes(self):
        one_mib = b'{"hf_trusted_authors":"' + b"a" * (1048576 - 26) + b'"}'
        big = b'{"node_id":"big","hostname":"h","pad":"' + b"x" * (33 * 1048576) + b'"}'
        chunked = b'{"db_backup_keep":"7"}'
        cases = [
            ("garbage request line", b"GARBAGE\r\n\r\n"),
            ("method only", b"GET\r\n\r\n"),
            ("header without colon", b"GET /healthz HTTP/1.1\r\nbadheader\r\nConnection: close\r\n\r\n"),
            ("HTTP/9.9", b"GET /healthz HTTP/9.9\r\nConnection: close\r\n\r\n"),
            ("duplicate content-length", put_settings_raw(b"Content-Length: 2\r\nContent-Length: 3\r\n", b"{}")),
            ("chunked body", put_settings_raw(b"Transfer-Encoding: chunked\r\n",
                                              b"%x\r\n%s\r\n0\r\n\r\n" % (len(chunked), chunked))),
            ("1 MiB body", put_settings_raw(b"Content-Length: %d\r\n" % len(one_mib), one_mib)),
            ("33 MiB body", b"POST /register HTTP/1.1\r\nHost: x\r\nContent-Length: %d\r\nConnection: close\r\n\r\n"
             % len(big) + big),
        ]

        def scenario(l, extra):
            l.start()
            for name, data in cases:
                extra[name] = raw_http(l.port, data)
            with l.db() as db:
                extra["stored"] = dict(db.execute(
                    "select key, length(value) from cp_settings where key in ('db_backup_keep', 'hf_trusted_authors')"))
            extra["nodes"] = [n["node_id"] for n in l.call("GET", "/nodes")["body"]]
            return [l.call("GET", "/healthz")]
        _, extras = self.run_both(scenario)
        answers, complete = {}, {}
        for engine, extra in extras.items():
            answers[engine], complete[engine] = {"stored": extra["stored"], "nodes": extra["nodes"]}, {}
            for name, _ in cases:
                view, complete[engine][name] = wire_answer(extra[name], what=f"{engine} {name}")
                view["body"] = view["body"][:200]
                answers[engine][name] = view
        print(json.dumps({"diff_04": answers, "complete": complete}, sort_keys=True), flush=True)
        # The release answers a 33 MiB body after its first read and closes
        # with the rest unread, so the reset can overtake the 500.
        huge = answers["hemlock"].pop("33 MiB body")
        self.assertIn(huge["status"], (500, None), huge)
        # These four leave request bytes unread when the release closes, so
        # the kernel resets the connection and drops whatever of the answer
        # it has not sent yet. The release writes the answer with one write()
        # per line (write_response), and Nagle holds each small write until
        # the one before it is acknowledged, so a loaded host can lose
        # anything after the status line. The status line always arrives and
        # must carry the release's status; only a complete answer is
        # compared header by header and by body.
        for name in DIFF_04_HEMLOCK_RESETS:
            self.assertEqual(answers["hemlock"][name]["status"], DIFF_04_HEMLOCK[name]["status"], name)
            if not complete["hemlock"][name]:
                answers["hemlock"][name] = DIFF_04_HEMLOCK[name]
        self.assertEqual([n for n, done in complete["rust"].items() if not done], [])
        self.assertEqual(answers["hemlock"], DIFF_04_HEMLOCK)
        self.assertEqual(answers["rust"], DIFF_04_RUST)

    def test_diff_14_response_extras(self):
        def scenario(l, extra):
            l.start()
            agent = l.fake("agent")
            work = workload(l, "work", health=())
            agent.set("/services", 200, [{"profile": "chat", "alive": True, "port": work.port}])
            steps = [l.call("POST", "/register", register_body("box", agent.url))]
            l.call("POST", "/api/profiles", {"name": "zz", "profile": {"binary": "llama-server", "default_port": 1}})

            def raw(method, path, body=b""):
                data = raw_http(l.port, b"%s %s HTTP/1.1\r\nHost: x\r\nContent-Length: %d\r\nConnection: close"
                                b"\r\n\r\n%s" % (method, path, len(body), body))
                view, complete = wire_answer(data, head_request=method == b"HEAD",
                                             what=f"{l.engine} {method} {path} {body!r}")
                if not complete:
                    raise AssertionError(f"{l.engine}: incomplete answer to {method} {path}: {data[:400]!r}")
                return view
            extra["HEAD /healthz"] = raw(b"HEAD", b"/healthz")
            extra["DELETE profile"] = raw(b"DELETE", b"/api/profiles/zz")
            # C85 #32: Rust 404s a missing alias, so the alias exists here
            # and both engines answer the 204 whose framing this checks.
            l.call("PUT", "/api/profile-aliases", {"alias_name": "zz", "target_profile": "chat-mahou"})
            extra["DELETE alias"] = raw(b"DELETE", b"/api/profile-aliases/zz")
            extra["HEAD /v1/llama"] = raw(b"HEAD", b"/v1/llama/chat/x")
            for status in (0, 99, 100, 101, 204, 304, 600, 999, 1000):
                work.act = json_act(status, b'{"s":1}')
                extra[f"upstream {status}"] = raw(b"POST", b"/v1/llama/chat/x", b"{}")
                extra[f"upstream {status} stream"] = raw(b"POST", b"/v1/llama/chat/x", b'{"stream":true}')
            work.act = json_act(200, b'{"s":1}')
            steps.append(upstream_log(l, work))
            steps.append(agent_logs(l, agent))
            return steps
        _, extras = self.run_both(scenario)
        print(json.dumps({"diff_14": extras}, sort_keys=True), flush=True)
        self.assertEqual(extras["hemlock"], DIFF_14_HEMLOCK)
        self.assertEqual(extras["rust"], DIFF_14_RUST)

    def test_diff_18_buffered_body_bound(self):
        def scenario(l, extra):
            # The fake agent registers once and never heartbeats. Four
            # 63-65 MiB exchanges can outlast the default 90 s stale window
            # on a slow runner, and a stale node drops out of
            # find_service_for_profile, so the last request falls through to
            # auto_spawn's 503 "no agent advertises profile". This test is
            # about the buffered-body bound, so keep the node fresh for the
            # whole scenario.
            l.start(WITCHGRID_STALE_NODE_SECONDS="86400")
            agent = l.fake("agent")
            work = workload(l, "work", health=())
            agent.set("/services", 200, [{"profile": "chat", "alive": True, "port": work.port}])
            steps = [l.call("POST", "/register", register_body("box", agent.url))]
            for mib in (63, 65):
                body = b'{"x":"' + b"a" * (mib * 1048576 - 8) + b'"}'
                for stream in (False, True):
                    if stream:
                        work.act = raw_act(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n" + body)
                    else:
                        work.act = json_act(200, body)
                    status, _, _, pieces = raw_exchange(l.port, "POST", "/v1/llama/chat/x",
                                                        b'{"stream":true}' if stream else b"{}")
                    data = b"".join(p for _, p in pieces)
                    seen = {"status": status, "complete": data == body, "mib": mib, "stream": stream}
                    if data != body:
                        seen["body"] = l.normalize(json.loads(data))
                    if mib == 65 and not stream:
                        extra["65"] = [seen]
                    else:
                        steps.append(seen)
            return steps
        transcripts, extras = self.run_both(scenario)
        self.assertTrue(all(s["complete"] for s in transcripts["hemlock"][1:]))
        # Kept (C27): the release buffers any size; Rust refuses an upstream
        # body over 64 MiB with the transport 502.
        self.assertEqual(extras["hemlock"]["65"], [{"status": 200, "complete": True, "mib": 65, "stream": False}])
        self.assertEqual(extras["rust"]["65"], [{"status": 502, "complete": False, "mib": 65, "stream": False, "body": {
            "error": "llama-server unreachable at http://127.0.0.1:<port:work>/x: HTTP request failed or timed out"}}])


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


class SemanticCompareSelfTest(unittest.TestCase):
    """assert_steps / step_differences / wire_answer without processes:
    transcripts must PASS when only incidental bytes differ (reason phrase,
    header order and case, Date/Server/Connection, Content-Length of a
    longer body, chunked vs length framing, JSON key order and whitespace,
    error text) and FAIL on every client-visible difference (status code,
    an application header, a field, a JSON type, a value, list order, an
    error code, a port or PID left exact, a scenario key, the step count,
    a lying Content-Length)."""

    names = {41234: "work", 41236: "agent"}

    def norm(self, value):
        lab = Lab.__new__(Lab)  # no processes: only the normalizer
        lab.root, lab.names = Path("/tmp/witchgrid-cp-parity-selftest"), self.names
        return lab.normalize(value)

    def answer(self, *, status=200, body=None, headers=None, incidental=False, reason="OK", request="GET /nodes"):
        body = {"nodes": [{"node_id": "a", "alive": True, "port": 18080, "pid": 901,
                           "url": "http://127.0.0.1:41236"}], "error": "agent unreachable"} if body is None else body
        if incidental:
            body = dict(reversed(list(body.items()))) if isinstance(body, dict) else body
            body = dict(body, error="a different message") if isinstance(body, dict) and "error" in body else body
        data = body if isinstance(body, bytes) else json.dumps(
            body, separators=(",", ":") if incidental else (", ", ": ")).encode()
        if headers is None:
            headers = [("Content-Type", "application/json"), ("X-Witchgrid-Unreachable", "a 127.0.0.1:41236")]
        headers = list(headers) + [("Content-Length", str(len(data))), ("Connection", "close")]
        if incidental:
            headers = [(k.lower(), v) for k, v in reversed(headers)] + [
                ("date", "Tue, 22 Dec 2026 10:00:07 GMT"), ("server", "x")]
            headers = [(k, "keep-alive" if k == "connection" else v) for k, v in headers]
            reason = "Unauthorized" if status == 401 else "Fine"
        return make_step(request, status, headers, data, norm=self.norm, reason=reason)

    def test_incidental_differences_pass(self):
        base = [self.answer(), self.answer(status=401, body={"error": "unauthorized"},
                                           headers=[("Content-Type", "application/json"),
                                                    ("WWW-Authenticate", 'Bearer realm="witchgrid"')]),
                {"agent_requests": [{"method": "GET", "path": "/services"}]}]
        other = [self.answer(incidental=True),
                 self.answer(status=401, body={"error": "missing or invalid bearer token"}, incidental=True,
                             headers=[("Content-Type", "application/json"),
                                      ("WWW-Authenticate", 'Bearer realm="witchgrid"')]),
                 {"agent_requests": [{"method": "GET", "path": "/services"}]}]
        self.assertEqual(step_differences(base, other), {})
        assert_steps(self, base, other, "selftest")
        # A chunked, close-delimited or length-framed answer is the same
        # answer once de-chunked (llama_step); only the framing header differs.
        framed = make_step("POST /v1/llama/chat/x", 200, [("Content-Type", "text/event-stream")], b"data: 1\n\n",
                           norm=self.norm)
        chunked = make_step("POST /v1/llama/chat/x", 200, [("Transfer-Encoding", "chunked"),
                                                           ("Content-Type", "text/event-stream")], b"data: 1\n\n",
                            norm=self.norm)
        self.assertEqual(step_differences([framed], [chunked]), {})
        # A scenario's narrowed body is what is compared; remap keeps the answer.
        a, b = self.answer(), self.answer(body={"nodes": [], "error": "agent unreachable"})
        a["body"], b["body"] = {"n": 1}, {"n": 1}
        self.assertEqual(step_differences([a.remap(lambda v: v)], [b]), {})

    def test_client_visible_differences_fail(self):
        def nodes(**change):
            node = {"node_id": "a", "alive": True, "port": 18080, "pid": 901, "url": "http://127.0.0.1:41236"}
            node.update(change)
            return {"nodes": [node], "error": "agent unreachable"}
        base = self.answer()
        cases = {
            "status": (self.answer(status=500), {}, r"status 200 != 500"),
            "content type": (self.answer(headers=[("Content-Type", "text/plain"),
                                                  ("X-Witchgrid-Unreachable", "a 127.0.0.1:41236")]), {},
                             r"headers: expected-only"),
            "unreachable header": (self.answer(headers=[("Content-Type", "application/json"),
                                                        ("X-Witchgrid-Unreachable", "b 127.0.0.1:41236")]), {},
                                   r"x-witchgrid-unreachable"),
            "missing field": (self.answer(body={"nodes": [{"node_id": "a", "alive": True, "port": 18080,
                                                           "pid": 901}], "error": "agent unreachable"}), {},
                              r"url: missing"),
            "extra field": (self.answer(body=dict(nodes(), extra=1)), {}, r"extra: unexpected field"),
            "bool vs int": (self.answer(body=nodes(alive=1)), {}, r"alive: type bool != int"),
            "value": (self.answer(body=nodes(node_id="b")), {}, r"'a' != 'b'"),
            "fixed port": (self.answer(body=nodes(port=18081)), {}, r"port: 18080 != 18081"),
            "named port": (self.answer(body=nodes(url="http://127.0.0.1:41234")), {},
                           r"<port:agent>' != .*<port:work>"),
            "pid": (self.answer(body=nodes(pid=902)), {}, r"pid: 901 != 902"),
            "error text where kept": (self.answer(body=dict(nodes(), error="other")), {"compare_error_text": True},
                                      r"error: 'agent unreachable' != 'other'"),
            "request": (self.answer(request="GET /nodes?x=1"), {}, r"\[0\]\.request"),
        }
        for label, (other, options, pattern) in cases.items():
            with self.subTest(case=label):
                failures = step_differences([base], [other], **options)
                self.assertEqual(list(failures), [0])
                self.assertRegex(failures[0], pattern)
        # Lists are ordered.
        self.assertRegex(step_differences([self.answer(body={"nodes": [1, 2]})],
                                          [self.answer(body={"nodes": [2, 1]})])[0], r"nodes\.0: 1 != 2")
        # A machine-readable error code stays exact; its message does not.
        coded = self.answer(body={"jsonrpc": "2.0", "id": 1, "error": {"code": -32600, "message": "a"}})
        self.assertEqual(step_differences([coded], [self.answer(body={"jsonrpc": "2.0", "id": 1, "error": {
            "code": -32600, "message": "b"}})]), {})
        self.assertRegex(step_differences([coded], [self.answer(body={"jsonrpc": "2.0", "id": 1, "error": {
            "code": -32700, "message": "a"}})])[0], r"error\.code: -32600 != -32700")
        # Scenario keys, the step count and non-response steps.
        annotated, other = self.answer(), self.answer()
        annotated["case"], other["case"] = "cold start", "warm"
        self.assertRegex(step_differences([annotated], [other])[0], r"case: 'cold start' != 'warm'")
        self.assertEqual(list(step_differences([base, base], [base])), ["steps"])
        self.assertRegex(step_differences([{"n": True}], [{"n": 1}])[0], r"type bool != int")
        # A Content-Length that lies about its own body.
        liar = make_step("GET /nodes", 200, [("Content-Type", "application/json"), ("Content-Length", "3")],
                         b'{"a":1}', norm=self.norm)
        self.assertRegex(step_differences([liar], [liar])[0], r"framing: .*Content-Length '3'")
        with contextlib.redirect_stdout(io.StringIO()) as report:
            with self.assertRaisesRegex(AssertionError, r"steps differing semantically"):
                assert_steps(self, [base], [self.answer(status=500)], "selftest")
        self.assertIn('"step": 0', report.getvalue())
        with self.assertRaises(TypeError):
            _ = base == self.answer()  # plain equality would hide the comparison

    def test_wire_answer_and_tool_block(self):
        hemlock = (b"HTTP/1.1 1000 OK\r\ncontent-type: application/json\r\ncontent-length: 7\r\n"
                   b"connection: close\r\n\r\n{\"s\":1}")
        rust = (b"HTTP/1.1 500 Internal Server Error\r\nTransfer-Encoding: chunked\r\nCache-Control: no-cache\r\n"
                b"Content-Type: text/event-stream\r\ndate: x\r\n\r\n7\r\n{\"s\":1}\r\n0\r\n\r\n")
        self.assertEqual(wire_answer(hemlock), ({"status": 1000, "headers": [("content-type", "application/json")],
                                                 "body": '{"s":1}'}, True))
        self.assertEqual(wire_answer(rust), ({"status": 500, "headers": [("cache-control", "no-cache"),
                                                                         ("content-type", "text/event-stream")],
                                              "body": '{"s":1}'}, True))
        # Bodies where none is allowed are kept as sent (difference 14).
        self.assertEqual(wire_answer(b"HTTP/1.1 100 OK\r\ncontent-length: 7\r\n\r\n{\"s\":1}")[0]["body"], '{"s":1}')
        self.assertEqual(wire_answer(b"HTTP/1.1 0 OK\r\n\r\n")[0]["status"], 0)
        # An answer cut by a reset: the status line, then not complete.
        cut = b"HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\n"
        self.assertEqual(wire_answer(cut), ({"status": 400, "headers": [("content-type", "application/json")],
                                             "body": ""}, False))
        self.assertFalse(wire_answer(hemlock[:-2])[1])
        self.assertFalse(wire_answer(rust[:-5])[1])
        self.assertEqual(wire_answer(b""), ({"status": None, "headers": [], "body": ""}, False))
        with self.assertRaisesRegex(AssertionError, r"Content-Length 3 but 7 body bytes"):
            wire_answer(hemlock.replace(b"content-length: 7", b"content-length: 3"))
        # MCP: the text block of a tools/call result, nothing else.
        envelope = {"jsonrpc": "2.0", "id": 3, "result": {"content": [{"type": "text", "text": "{}"}],
                                                          "isError": False}}
        self.assertEqual(tool_block(self.answer(body=envelope)), {"type": "text", "text": "{}"})
        for body in ({"jsonrpc": "2.0", "id": 3, "result": {}}, {"jsonrpc": "2.0", "id": 3,
                                                                 "error": {"code": -32601, "message": "x"}}, b""):
            self.assertIsNone(tool_block(self.answer(body=body)))



# ── observability, bench and backup ──────────────────────────────────


def unescape_labels(text):
    """Undo the Rust CP's Prometheus label escaping (the release writes
    label values raw), so both expositions can be compared."""
    return re.sub(r'\\(["n\\])', lambda m: {"n": "\n", '"': '"', "\\": "\\"}[m.group(1)], text)


def age_buckets(text):
    """Heartbeat ages are pinned to 30 s and 500 s; a second boundary
    between the UPDATE and the scrape may add one."""
    text = re.sub(r" (30|31)$", " <age 30>", text, flags=re.M)
    return re.sub(r" (500|501)$", " <age 500>", text, flags=re.M)


CONTENT_TYPE_METRICS = "text/plain; version=0.0.4; charset=utf-8"
# The release's samples for the reported `cpu_cores: "8"` and `temp_c`
# `true`/`"hot"` in Metrics: not numbers, so Rust omits them (C63).
NON_NUMERIC = ('witchgrid_node_cpu_cores{node="gpu"} 8',
               'witchgrid_gpu_temp_celsius{node="gpu",gpu="0"} true',
               'witchgrid_gpu_temp_celsius{node="gpu",gpu="2"} hot')


class Metrics(Differential):
    def test_exposition_numbers_staleness_and_label_injection(self):
        """Fixed release defects (rust-cp/PARITY.md "Fixed release
        defects"): a GPU entry without `free_mb`, or one whose `free_mb`
        cannot be subtracted, makes the release's whole scrape 500; Rust
        skips that entry and emits every other series (C60). The release
        prints non-numeric reported values (`"8"`, `true`, `"hot"`) as
        sample values; Rust omits those samples (C63). An unparsable stored
        report makes the release's scrape 500; Rust exports that node
        without hardware series (C64)."""
        hardware = {"ram_free_mb": 1.0, "ram_total_mb": 1.5, "cpu_cores": "8", "cpu_temp_c": 1e20,
                    "gpus": [{"index": 0, "free_mb": 0.5, "total_mb": 250.5, "power_draw_w": 0.1, "temp_c": True},
                             {"index": "x", "free_mb": 10.0, "total_mb": 20, "power_draw_w": None},
                             {"index": 2, "free_mb": 9007199254740993, "total_mb": 3, "temp_c": "hot"}]}
        nodes = [("gpu", {"hardware": hardware, "auto_restart": True}),
                 ('q"x', {"hardware": {"gpus": []}, "auto_restart": False}),
                 ("inj\nwitchgrid_up 0", {}),
                 ("cpu", {"hardware": {"ram_free_mb": 1000, "cpu_cores": 4}}),
                 ("old", {"hardware": {"gpus": [{"index": 0, "free_mb": 1, "total_mb": 2}], "ram_total_mb": None}})]

        def scrape(l, headers=None):
            status, _, response_headers, data = request(l.port, "GET", "/metrics", headers=headers)
            # Each CP's own build_info version, asserted then masked (C30
            # reversed), as Lab.normalize does for l.call.
            text = l.mask_build_info(data.decode())
            return status, response_headers, text

        def scenario(l, extra):
            l.start(WITCHGRID_STALE_NODE_SECONDS="60")
            steps = [scrape(l)[2]]
            for node, fields in nodes:
                steps.append(l.call("POST", "/register", register_body(node, None, **fields)))
            order_registrations(l, *(n for n, _ in nodes))
            # A shape the registry refuses in Rust (difference 9), stored directly.
            l.execute("update nodes set hardware_json = ? where node_id = 'cpu'",
                      ('{"ram_free_mb":1000,"cpu_cores":4,"gpus":{"k":{"index":7,"free_mb":1,"total_mb":3}}}',))
            l.execute("update nodes set last_seen_at = datetime('now', '-30 seconds')")
            l.execute("update nodes set last_seen_at = datetime('now', '-500 seconds') where node_id = 'old'")
            status, response_headers, text = scrape(l)
            extra["raw"] = text
            if l.engine == "rust":
                text = unescape_labels(text)
            steps.append({"status": status, "content-type": response_headers.get("content-type"),
                          "body": age_buckets(text)})
            # The release prints the reported strings and bool as samples.
            mark_fixed(extra, steps, "C63", release=200, content_type=None,
                       release_contains=[f"\n{line}\n" for line in NON_NUMERIC],
                       lacks=[f"\n{line}\n" for line in NON_NUMERIC],
                       contains=['witchgrid_node_ram_total_mb{node="gpu"} 1.5\n',
                                 'witchgrid_gpu_used_mb{node="gpu",gpu="0"} 250.0\n',
                                 'witchgrid_gpu_power_watts{node="gpu",gpu="0"} 0.1\n'])
            steps += [l.call("GET", "/metrics?x=1"), l.call("POST", "/metrics")]
            # A GPU entry the release cannot subtract (or without free_mb)
            # fails its whole scrape; Rust skips that entry (C60).
            gone = '{node="old",gpu='
            for hardware in ('{"gpus":[{"index":0,"free_mb":"5","total_mb":10}]}',
                             '{"gpus":[{"index":0,"total_mb":10}]}'):
                l.execute("update nodes set hardware_json = ? where node_id = 'old'", (hardware,))
                steps.append(l.call("GET", "/metrics"))
                mark_fixed(extra, steps, "C60", content_type=CONTENT_TYPE_METRICS, lacks=[gone], contains=[
                    'witchgrid_node_up{node="old"} 0\n', 'witchgrid_gpu_used_mb{node="gpu",gpu="0"} 250.0\n',
                    'witchgrid_gpu_free_mb{node="cpu",gpu="7"} 1\n'])
            # An unparsable stored report fails the release's scrape; Rust
            # exports that node without hardware series (C64).
            l.execute("update nodes set hardware_json = 'not json' where node_id = 'old'")
            steps.append(l.call("GET", "/metrics"))
            mark_fixed(extra, steps, "C64", content_type=CONTENT_TYPE_METRICS, lacks=[gone], contains=[
                'witchgrid_node_up{node="old"} 0\n', 'witchgrid_gpu_used_mb{node="gpu",gpu="0"} 250.0\n',
                'witchgrid_gpu_free_mb{node="cpu",gpu="7"} 1\n'])
            l.execute("delete from nodes where node_id = 'old'")
            # Read tier: a bearer only when reads are protected.
            l.stop()
            l.start(WITCHGRID_SHARED_SECRET=SECRET, WITCHGRID_AUTH_PROTECT_READ="1")
            steps += [l.call("GET", "/metrics"),
                      scrape(l, {"Authorization": f"Bearer {SECRET}"})[0]]
            l.stop()
            l.start(WITCHGRID_SHARED_SECRET=SECRET)
            steps.append(scrape(l)[0])
            return steps

        transcripts, extras = self.run_fixed(scenario)
        # Rust's full scrape is the release's without the non-numeric
        # samples (C63), and nothing else differs.
        release_full = transcripts["hemlock"][6]["body"].splitlines()
        numeric = [line for line in release_full if line not in NON_NUMERIC]
        self.assertEqual(len(numeric), len(release_full) - len(NON_NUMERIC))
        self.assertEqual(transcripts["rust"][6]["body"].splitlines(), numeric)
        # Rust's other fixed scrapes are that scrape without the skipped
        # entry's (C60) or the unparsable report's (C64) series: every
        # other series is emitted.
        full = [line for line in numeric if '{node="old",gpu=' not in line]
        self.assertEqual(sorted(m["defect"] for m in extras["rust"]["fixed"].values()),
                         ["C60", "C60", "C63", "C64"])
        for index in extras["rust"]["fixed"]:
            if index == 6:
                continue
            body = transcripts["rust"][index]["body"]
            self.assertEqual(age_buckets(unescape_labels(body)).splitlines(), full, index)
        hemlock, rust = extras["hemlock"]["raw"], extras["rust"]["raw"]
        # Safety deviation: the release writes ids into labels raw, so a
        # node id can inject series; Rust escapes them.
        self.assertIn('witchgrid_node_up{node="q"x"} 1\n', hemlock)
        self.assertIn('witchgrid_node_up{node="inj\nwitchgrid_up 0"} 1\n', hemlock)
        self.assertIn("\nwitchgrid_up 0\"} 1\n", hemlock)
        self.assertIn('witchgrid_node_up{node="q\\"x"} 1\n', rust)
        self.assertIn('witchgrid_node_up{node="inj\\nwitchgrid_up 0"} 1\n', rust)
        self.assertNotIn("\nwitchgrid_up 0", rust)
        # Same second-boundary normalization as the per-step body above,
        # with the release's non-numeric samples (C63) taken out.
        for line in NON_NUMERIC:
            self.assertIn(f"\n{line}\n", hemlock)
            self.assertNotIn(line, rust)
            hemlock = hemlock.replace(f"\n{line}\n", "\n")
        self.assertEqual(age_buckets(hemlock.replace('"q"x"', "").replace("inj\nwitchgrid_up 0", "")),
                         age_buckets(rust.replace('"q\\"x"', "").replace("inj\\nwitchgrid_up 0", "")))


class SlowAgent:
    """An agent whose /services answers only after `delay` seconds."""

    def __init__(self, delay, listing):
        self.delay, self.listing = delay, listing

    def __call__(self, _body):
        time.sleep(self.delay)
        return 200, self.listing


def state_fleet(l):
    l.start(WITCHGRID_SHARED_SECRET=SECRET)
    bearer = {"Authorization": f"Bearer {SECRET}"}
    fakes = {name: l.fake(name) for name in ("a", "b", "c", "d", "e", "slow", "stale")}
    fakes["a"].set("/services", 200, [
        {"id": "s1", "profile": "p", "port": 18080, "alive": True, "device": "gpu", "state": "ready", "extra": 1},
        {"id": "s2", "profile": "q", "port": 1.5, "alive": 1},
        {"id": "bad", "port": 3, "alive": True},
        {"id": "s3", "profile": "r", "port": 4, "alive": True}])
    fakes["b"].set("/services", 500, [{"id": "x", "profile": "p", "port": 1, "alive": True}])
    fakes["c"].set("/services", 200, "not json")
    fakes["d"].set("/services", 200, {"k": {"id": 5, "profile": None, "port": None, "alive": None, "device": 1}})
    fakes["e"].set("/services", 200, [])
    fakes["slow"].answer("/services", SlowAgent(7, [{"id": "late", "profile": "p", "port": 1, "alive": True}]))
    fakes["stale"].set("/services", 200, [{"id": "never", "profile": "p", "port": 1, "alive": True}])
    dead = available_port()
    l.names[dead] = "dead"
    steps = []
    for name, fake in fakes.items():
        steps.append(l.call("POST", "/register", register_body(name, fake.url, role="gpu" if name == "a" else "worker"),
                            bearer))
    steps.append(l.call("POST", "/register", register_body("dead", f"http://127.0.0.1:{dead}"), bearer))
    steps.append(l.call("POST", "/register", register_body("nourl", None), bearer))
    l.execute("update nodes set last_seen_at = datetime('now', '-500 seconds') where node_id = 'stale'")
    return steps, fakes, bearer


class State(Differential):
    def test_snapshot_shapes_unreachable_slow_and_stale_agents(self):
        def scenario(l, extra):
            steps, fakes, bearer = state_fleet(l)
            started = time.monotonic()
            steps.append(l.call("GET", "/api/state"))
            extra["elapsed"] = time.monotonic() - started
            steps += [l.call("GET", "/api/state?x=1"), l.call("POST", "/api/state"),
                      agent_logs(l, *fakes.values())]
            l.stop()
            l.start(WITCHGRID_SHARED_SECRET=SECRET, WITCHGRID_AUTH_PROTECT_READ="1")
            steps += [l.call("GET", "/api/state"), l.call("GET", "/events")]
            return steps

        _, extras = self.run_both(scenario)
        # cp_get_fast's 6 s budget bounds the slow agent in both engines.
        for engine in ENGINES:
            self.assertGreater(extras[engine]["elapsed"], 5.5, engine)
            self.assertLess(extras[engine]["elapsed"], 9.0, engine)


class SseReader:
    """Reads a GET /events response on a raw socket, recording arrivals."""

    def __init__(self, port):
        self.sock = socket.create_connection(("127.0.0.1", port))
        self.sock.sendall(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        self.started = time.monotonic()
        self.lock = threading.Lock()
        self.raw, self.arrivals = b"", []
        self.thread = threading.Thread(target=self.loop, daemon=True)
        self.thread.start()

    def loop(self):
        while True:
            try:
                piece = self.sock.recv(65536)
            except OSError:
                return
            if not piece:
                return
            with self.lock:
                self.raw += piece
                self.arrivals.append((time.monotonic() - self.started, len(self.raw)))

    def close(self):
        with contextlib.suppress(OSError):
            self.sock.shutdown(socket.SHUT_RDWR)
        self.sock.close()

    def decoded(self):
        """(head bytes, [(arrival seconds, frame text)])."""
        with self.lock:
            raw, arrivals = self.raw, list(self.arrivals)
        head, _, rest = raw.partition(b"\r\n\r\n")
        offset = len(head) + 4

        def when(end):
            return next(t for t, total in arrivals if total >= end)
        pieces = []
        if b"transfer-encoding: chunked" in head.lower():
            while rest:
                size_line, sep, after = rest.partition(b"\r\n")
                if not sep:
                    break
                size = int(size_line, 16)
                if size == 0 or len(after) < size + 2:
                    break
                offset += len(size_line) + 2
                pieces.append((when(offset + size), after[:size]))
                offset += size + 2
                rest = after[size + 2:]
        else:
            previous = offset
            for t, total in arrivals:
                if total > previous:
                    pieces.append((t, raw[previous:total]))
                    previous = total
        return head, sse_events(pieces)


class Counter:
    """A listing that changes on every call."""

    def __init__(self):
        self.n = 0
        self.lock = threading.Lock()

    def __call__(self, _body):
        with self.lock:
            self.n += 1
            return 200, [{"id": f"tick-{self.n}", "profile": "p", "port": 1, "alive": True}]


class Events(Differential):
    def test_preamble_changes_keepalive_and_client_disconnect(self):
        def frame(l, text):
            if text.startswith("event: state\ndata: "):
                return {"event": "state", "data": l.normalize(json.loads(text[len("event: state\ndata: "):]))}
            return text

        def scenario(l, extra):
            l.start()
            a = l.fake("a")
            a.set("/services", 200, [{"id": "s1", "profile": "p", "port": 18080, "alive": True}])
            steps = [l.call("POST", "/register", register_body("n1", a.url))]
            reader = SseReader(l.port)
            time.sleep(20)
            a.set("/services", 200, [{"id": "s2", "profile": "p", "port": 18081, "alive": False, "device": "cpu"}])
            time.sleep(3.5)
            head, events = reader.decoded()
            extra["head"] = head
            steps.append([frame(l, text) for _, text in events])
            times = [t for t, _ in events]
            # retry at once, the first snapshot at once, a keepalive after 8
            # unchanged 2 s ticks, the change on the next tick.
            steps.append({"first_two_immediate": times[1] < 1.5,
                          "keepalive_window": 14 < times[2] < 20,
                          "change_window": 20 < times[3] < 23.5})
            # Client goes away while the state changes every tick: both
            # engines stop polling the agent once a write fails.
            a.answer("/services", Counter())
            reader.close()
            time.sleep(8)
            polled = len(a.seen("/services"))
            time.sleep(5)
            steps.append({"polling_stopped_after_disconnect": len(a.seen("/services")) == polled})
            return steps

        _, extras = self.run_both(scenario)
        # The stream's status and application headers, as an EventSource
        # (and any proxy honoring X-Accel-Buffering) acts on them. Framing
        # (the release's close-delimited stream vs hyper's chunked coding,
        # Connection, Date) and header order and case are not compared.
        heads = {engine: wire_answer(extra["head"] + b"\r\n\r\n", what=f"{engine} GET /events")[0]
                 for engine, extra in extras.items()}
        want = {"status": 200, "body": "", "headers": [("cache-control", "no-cache"),
                                                      ("content-type", "text/event-stream"),
                                                      ("x-accel-buffering", "no")]}
        self.assertEqual(heads["hemlock"], want)
        self.assertEqual(heads["rust"], want)


BENCH_ROWS = ("bench_runs", "select id, node_id, typeof(node_id) as t_node, profile_name, build_hash, "
              "typeof(build_hash) as t_build, prompt, n_predict, typeof(n_predict) as t_np, repetitions, "
              "typeof(repetitions) as t_reps, ttft_ms_median, typeof(ttft_ms_median) as t_ttft, "
              "tok_per_sec_median, typeof(tok_per_sec_median) as t_toks, total_ms_median, "
              "typeof(total_ms_median) as t_total, tokens_predicted_median, "
              "typeof(tokens_predicted_median) as t_tokens, output_excerpt, status, error, started_at, "
              "completed_at from bench_runs order by rowid")
BENCH_ID = re.compile(r"^[0-9A-F]{16}$")


def scrub_bench(value):
    """Random ids and wall-clock totals are replaced by their shape."""
    if isinstance(value, Step):
        return value.remap(scrub_bench)
    if isinstance(value, dict):
        out = {}
        for k, v in value.items():
            if k in ("id", "bench_id") and isinstance(v, str):
                out[k] = "<id>" if BENCH_ID.match(v) else v
            elif k == "total_ms_median" and isinstance(v, (int, float)) and not isinstance(v, bool):
                out[k] = "<ms>" if v >= 0 else v
            else:
                out[k] = scrub_bench(v)
        return out
    if isinstance(value, list):
        return [scrub_bench(v) for v in value]
    if isinstance(value, str) and BENCH_ID.match(value):
        return "<id>"
    return value


def bench_fleet(l):
    l.start(WITCHGRID_SHARED_SECRET=SECRET)
    bearer = {"Authorization": f"Bearer {SECRET}"}
    a = l.fake("a")
    w = workload(l, "w")
    w.ready_in(0)
    a.set("/services", 200, [], method="GET")
    a.answer("/port_check", lambda _b: (200, {"available": True}))
    a.set("/services", 201, {"id": "svc-b", "port": w.port}, method="POST")
    a.set("/services/stop", 200, {"ok": True})
    hw = {"gpus": [{"index": 0, "free_mb": 20000, "total_mb": 24000}, {"index": 1, "free_mb": 9000, "total_mb": 12000}]}
    models = [catalog_entry("m7", "/m/m7.gguf", 5000)]
    dead = available_port()
    l.names[dead] = "dead"
    steps = []
    for node, url, fields in [
        ("n1", a.url, {"hardware": hw, "runtime": {"llama_server": {"build_hash": 7}}, "models": models}),
        ("cpu", a.url, {"hardware": {}, "models": models}),
        ("nomodels", a.url, {"hardware": hw}),
        ("rtz", a.url, {"hardware": hw, "runtime": "zz", "models": models}),
        ("rts", a.url, {"hardware": hw, "runtime": {"llama_server": "x"}, "models": models}),
        ("dead", f"http://127.0.0.1:{dead}", {"hardware": hw, "models": models}),
    ]:
        steps.append(l.call("POST", "/register", register_body(node, url, **fields), bearer))
    base = {"binary": "llama-server", "intent": {"gpu_layers": 99}, "context": 4096, "kv_type": "f16",
            "default_port": w.port, "model_alias": "m7"}
    profiles = {
        "b1": base,
        "nodp": {k: v for k, v in base.items() if k != "default_port"},
        "noctx": {k: v for k, v in base.items() if k != "context"},
        "nomodel": {"binary": "llama-server", "context": 4096, "kv_type": "f16", "default_port": w.port},
        "dm": {"binary": "llama-server", "context": 4096, "kv_type": "f16", "default_port": w.port,
               "default_model": "/x.gguf"},
        "big": dict(base, context=100000000),
        "split": dict(base, context=120000),
    }
    for name, profile in profiles.items():
        steps.append(l.call("POST", "/api/profiles", {"name": name, "profile": profile}, bearer))
    return steps, a, w, bearer


def settle(l, bench_id, *, limit=6.0, quiet=2.0):
    """Wait until a run is complete or errored, or has stopped changing."""
    started = time.monotonic()
    last, since = None, time.monotonic()
    while time.monotonic() - started < limit:
        with l.db() as db:
            row = db.execute("select status, error from bench_runs where id = ?", (bench_id,)).fetchone()
        current = tuple(row) if row else None
        if current and current[0] in ("complete", "error"):
            return
        if current != last:
            last, since = current, time.monotonic()
        elif time.monotonic() - since > quiet:
            return
        time.sleep(0.05)


# Fixed release defects C71 (#65, #66) in Bench.test_validation_lifecycle_
# error_paths_and_cleanup, by case label: (kind, the release's reproduced
# value, what Rust must show). Kinds:
#   refused   - the release answers 202 (or a 500 for a body), its row is
#               left as given; Rust answers 400 {"error": text}, no row, no
#               agent or upstream traffic.
#   terminal  - both rows end `error` with the same text; the release's
#               completed_at stays null, Rust's is set.
#   aborted   - the release's task throws and leaves the row as given; Rust
#               ends it `error` ("bench aborted: …") with completed_at.
#   unusable  - #66: a 2xx spawn reply without an id leaves the release's
#               row `spawning`; Rust ends it `error` with the text and
#               stops the service listed on the bench's port by its id.
#   cpu_c88   - C88 (#67): the release ends the run on a node with no GPUs
#               `error` with the text, asking nothing of the agent; Rust
#               spawns it with no GPUs and the run completes.
BODY_OBJECT = {"error": "body must be a JSON object"}
BENCH_C71 = {
    "body []": ("refused", 500, BODY_OBJECT),
    'body "s"': ("refused", 500, BODY_OBJECT),
    "body 5": ("refused", 500, BODY_OBJECT),
    "body prompt object": ("refused", 500, {"error": "prompt must be a string"}),
    "n_predict string": ("refused", "queued", {"error": "n_predict must be an integer 1-131072"}),
    "n_predict 3e9": ("refused", "queued", {"error": "n_predict must be an integer 1-131072"}),
    "profile_name 5": ("refused", "error", {"error": "unknown profile: 5"}),
    "target_node 5": ("terminal", None, "no agent for node: 5"),
    "target_node ghost": ("terminal", None, "no agent for node: ghost"),
    # C88 (#67): a node with no GPUs benches on CPU on Rust.
    "target_node cpu": ("cpu_c88", None, "bench: no GPU subset on cpu fits this profile"),
    "target_node nomodels": ("terminal", None, "no model resolvable for profile b1 on node nomodels"),
    "target_node rtz": ("aborted", "queued", None),
    "target_node rts": ("aborted", "queued", None),
    "target_node dead": ("terminal", None, "spawn failed: HTTP request failed or timed out"),
    "profile zz": ("refused", "error", {"error": "unknown profile: zz"}),
    "profile nodp": ("refused", "spawning", {"error": "profile nodp has no default_port (bench spawns on it)"}),
    "profile noctx": ("refused", "queued", "profile noctx cannot be sized on node n1 (needs context and kv_type): "),
    "profile nomodel": ("terminal", None, "no model resolvable for profile nomodel on node n1"),
    "profile big": ("terminal", None, "bench: no GPU subset on n1 fits this profile"),
    "repetitions 0": ("refused", "complete", {"error": "repetitions must be an integer 1-1000"}),
    "repetitions -1": ("refused", "complete", {"error": "repetitions must be an integer 1-1000"}),
    "spawn 500": ("terminal", None, "spawn HTTP 500: boom"),
    "spawn 409": ("terminal", None, 'spawn HTTP 409: {"error": "busy"}'),
    "spawn 200 notjson": ("unusable", "spawning", "reply is not JSON"),
    "spawn 200 no id": ("unusable", "spawning", "reply has no id"),
    "spawn 200 array": ("unusable", "spawning", "reply is a JSON array"),
    "completion notjson": ("aborted", "running", None),
    "completion array": ("aborted", "running", None),
    "completion content 5": ("aborted", "running", None),
    "completion timings string": ("aborted", "running", None),
}
# Row members that may differ under C71 (everything else must be equal).
C71_ROW_KEYS = ("status", "error", "completed_at")


class Bench(Differential):
    def test_validation_lifecycle_error_paths_and_cleanup(self):
        """The bench API, lifecycle and error paths are the release's except
        where Rust fixes C71 (issues #65, #66; rust-cp/PARITY.md "Fixed
        release defects"): bad input is a 400 before any row exists, every
        error ends its row `error` with completed_at, and a 2xx spawn reply
        without an id is an error whose service is found by port and
        stopped. Those steps (BENCH_C71) are asserted per engine: the
        release keeps its reproduced value, Rust the fixed one. So are
        `GET /api/bench/{id}?x=1` (C79 #21: the release looks up `id?x=1`,
        Rust answers as without the query)."""
        def scenario(l, extra):
            steps, a, w, bearer = bench_fleet(l)
            extra["leak_stops"] = []
            extra["cases"] = {}
            extra["w_port"] = w.port
            mode = {"reply": b'{"content":"hello","tokens_predicted":10,"timings":{"prompt_ms":12.7,'
                             b'"predicted_ms":500.0}}'}
            # GET /services lists the bench's service once a 2xx spawn
            # reply without an id came back (the agent did spawn it), until
            # the next run starts.
            leaked = {"on": False}
            a.answer("/services", lambda _t: (200, [{"id": "svc-leak", "profile": "b1", "port": w.port,
                                                      "alive": True}] if leaked["on"] else []), method="GET")

            def act(_w, conn):
                reply = mode["reply"]
                if callable(reply):
                    reply(conn)
                else:
                    send(conn, 200, reply)
            w.act = act
            for body, label in [("x", None), ("", None), ("[]", "body []"), ("null", None), ("{}", None),
                                ('{"target_node":"n1","profile_name":"b1"}', None), ('"s"', 'body "s"'),
                                ("5", "body 5"),
                                ('{"target_node":"n1","profile_name":"b1","prompt":{"a":1}}',
                                 "body prompt object"),
                                ('{"target_node":"n1","profile_name":"b1","prompt":null}', None)]:
                steps.append(l.call("POST", "/api/bench", body, bearer))
                if label:
                    extra["cases"][len(steps) - 1] = label
            steps.append(l.call("POST", "/api/bench", {"target_node": "n1", "profile_name": "b1", "prompt": "p"}))

            def run(body, *, leak=False, label=None):
                leaked["on"] = False
                before = len(a.log())
                upstream_before = len(w.seen())
                r = l.call("POST", "/api/bench", body, bearer)
                bench_id = None
                if isinstance(r["body"], dict) and isinstance(r["body"].get("bench_id"), str):
                    bench_id = r["body"]["bench_id"]
                    settle(l, bench_id)
                    if label and BENCH_C71[label][0] == "unusable":
                        # The cleanup stop comes after the row ends `error`.
                        deadline(lambda: any(e["path"] == "/services/stop" for e in a.log()[before:])
                                 or l.engine == "hemlock", limit=5)
                log = a.log()[before:]
                if leak:
                    extra["leak_stops"].append(sum(1 for e in log if e["path"] == "/services/stop"))
                    log = [e for e in log if e["path"] != "/services/stop"]
                rows = []
                if bench_id:
                    with l.db() as db:
                        rows = [dict(x) for x in db.execute(BENCH_ROWS[1].replace(
                            "order by rowid", "where id = ?"), (bench_id,))]
                step = scrub_bench(r)
                step.update(scrub_bench({"sent": body, "row": l.normalize(rows), "agent": l.normalize(log),
                                         "upstream": [l.normalize(x) for x in w.seen()[upstream_before:]]}))
                steps.append(step)
                if label:
                    extra["cases"][len(steps) - 1] = label

            def b(**k):
                return dict({"target_node": "n1", "profile_name": "b1", "prompt": "p", "repetitions": 1}, **k)
            answers = iter([
                b'{"content":"hello","tokens_predicted":10,"timings":{"prompt_ms":12.7,"predicted_ms":500.0}}',
                b'{"content":"x","tokens_predicted":20,"timings":{"prompt_ms":3,"predicted_ms":1000}}',
                b'{"content":"y","tokens_predicted":5.5,"timings":{"prompt_ms":100.9,"predicted_ms":250}}',
                b'{"content":"z","tokens_predicted":8,"timings":{"prompt_ms":7,"predicted_ms":400}}',
            ])
            mode["reply"] = lambda conn: send(conn, 200, next(answers))
            run(b(prompt="hi", n_predict=7, repetitions=4))
            mode["reply"] = (b'{"content":"hello","tokens_predicted":10,"timings":{"prompt_ms":12.7,'
                             b'"predicted_ms":500.0}}')
            for body, label in [
                    (b(n_predict="7"), "n_predict string"), (b(n_predict=True), None),
                    (b(n_predict=2.9, repetitions=2.9), None), (b(n_predict=3000000000), "n_predict 3e9"),
                    (b(prompt=True), None), (b(prompt=5), None), (b(prompt="é\n\"q\""), None),
                    (b(profile_name=5), "profile_name 5"), (b(target_node=5), "target_node 5"),
                    (b(target_node="ghost"), "target_node ghost"), (b(target_node="cpu"), "target_node cpu"),
                    (b(target_node="nomodels"), "target_node nomodels"), (b(target_node="rtz"), "target_node rtz"),
                    (b(target_node="rts"), "target_node rts"), (b(target_node="dead"), "target_node dead"),
                    (b(profile_name="zz"), "profile zz"), (b(profile_name="nodp"), "profile nodp"),
                    (b(profile_name="noctx"), "profile noctx"), (b(profile_name="nomodel"), "profile nomodel"),
                    (b(profile_name="dm"), None), (b(profile_name="big"), "profile big"),
                    (b(profile_name="split"), None), (b(repetitions=0), "repetitions 0"),
                    (b(repetitions=-1), "repetitions -1")]:
                run(body, label=label)
            # Spawn replies.
            for status, reply, label in [(500, "boom", "spawn 500"), (409, {"error": "busy"}, "spawn 409"),
                                         (200, "notjson", "spawn 200 notjson"), (200, {"x": 1}, "spawn 200 no id"),
                                         (200, [1], "spawn 200 array"), (200, {"id": 42}, None)]:
                def spawned(_t, status=status, reply=reply):
                    leaked["on"] = status == 200
                    return status, reply
                a.answer("/services", spawned, method="POST")
                run(b(), label=label)
            a.set("/services", 201, {"id": "svc-b", "port": w.port}, method="POST")
            # Completion replies.
            for reply, reps, leak, label in [
                (lambda conn: send(conn, 500, b'{"e":1}'), 2, False, None),
                (lambda conn: conn.close(), 2, False, None),
                (b'{"tokens_predicted": 3, "timings": {"prompt_ms": null, "predicted_ms": -5}}', 4, False, None),
                (b'{"content": "' + ("é" * 600).encode() + b'", "tokens_predicted": "3", '
                 b'"timings": {"prompt_ms": "4", "predicted_ms": 0}}', 1, False, None),
                (b'{"content":"a\\u0000b","tokens_predicted":2,"timings":{"predicted_ms":4}}', 1, False, None),
                (b'{"content":"a"}\x00trailing', 1, False, None),
                (b"notjson", 2, True, "completion notjson"),
                (b"[1]", 1, True, "completion array"),
                (b'{"content": 5, "tokens_predicted": 3}', 1, True, "completion content 5"),
                (b'{"timings": "x"}', 1, True, "completion timings string"),
            ]:
                mode["reply"] = reply
                run(b(repetitions=reps), leak=leak, label=label)
            listing = l.call("GET", "/api/bench")
            listing["body"] = sorted((scrub_bench(x) for x in listing["body"]), key=lambda x: json.dumps(x, sort_keys=True))
            extra["listing"] = len(steps)
            with l.db() as db:
                extra["excerpts"] = {r[0]: r[1] for r in db.execute(
                    "select id, output_excerpt from bench_runs where output_excerpt is not null")}
                # The release stores a row for `repetitions` 0 and -1; Rust
                # refuses them (C71) and stores none.
                extra["bad_reps"] = {r[0] for r in db.execute(
                    "select id from bench_runs where repetitions in (0, -1)")}
            extra["served"] = {x["id"]: x["output_excerpt"] for x in l.call("GET", "/api/bench")["body"]
                               if x["output_excerpt"] is not None}
            steps += [listing, scrub_bench(l.call("GET", "/api/bench/")), l.call("GET", "/api/bench/nope"),
                      l.call("GET", "/api/bench/nope?x=1"), l.call("PUT", "/api/bench"),
                      l.call("DELETE", "/api/bench/x")]
            # C79 #21: query index -> (the same request without the query,
            # the release's answer); asserted per engine below.
            extra["c79"] = {len(steps) - 3: (len(steps) - 4, c79_query("no such bench: nope?x=1"))}
            with l.db() as db:
                some = db.execute("select id from bench_runs where status = 'complete' limit 1").fetchone()[0]
            assert BENCH_ID.match(some), some

            def by_id(path):
                # The id is random per run: name it in the request and in
                # error text, exactly where it was interpolated.
                return scrub_bench(l.call("GET", path)).remap(
                    lambda v: json.loads(json.dumps(v).replace(some, "<id>")))

            steps += [by_id(f"/api/bench/{some}"), by_id(f"/api/bench/{some}?x=1")]
            extra["c79"][len(steps) - 1] = (len(steps) - 2, c79_query("no such bench: <id>?x=1"))
            l.stop()
            l.start(WITCHGRID_SHARED_SECRET=SECRET, WITCHGRID_AUTH_PROTECT_READ="1")
            steps += [l.call("GET", "/api/bench"), by_id(f"/api/bench/{some}")]
            return steps

        transcripts, extras = {}, {}
        for engine in ENGINES:
            with lab(engine) as instance:
                extra = {}
                transcripts[engine] = scenario(instance, extra)
                extras[engine] = extra
        name = self.id().rsplit(".", 1)[-1]
        hemlock, rust = transcripts["hemlock"], transcripts["rust"]
        for index, step in enumerate(rust):
            print(json.dumps({"scenario": name, "step": index, "rust": step,
                              "hemlock": hemlock[index] if index < len(hemlock) else None},
                             sort_keys=True, default=show), flush=True)
        self.assertEqual(len(hemlock), len(rust))
        cases = extras["rust"]["cases"]
        self.assertEqual(cases, extras["hemlock"]["cases"])
        self.assertEqual(sorted(cases.values()), sorted(BENCH_C71))
        listing = extras["rust"]["listing"]
        self.assertEqual(listing, extras["hemlock"]["listing"])
        w_port = extras["rust"]["w_port"]

        def without(value, keys=C71_ROW_KEYS):
            if isinstance(value, Step):
                out = value.remap(lambda v: v)
                for key in keys:
                    out.pop(key, None)
                return out
            return {k: v for k, v in value.items() if k not in keys}
        for index, label in cases.items():
            kind, release_value, fixed = BENCH_C71[label]
            ours, theirs = rust[index], hemlock[index]
            where = f"{label} (step {index})"
            if kind == "refused":
                # The release oracle keeps its defect: a 500 for the body,
                # or a 202 and a row left as given.
                if release_value == 500:
                    self.assertEqual(theirs["status"], 500, where)
                    self.assertIn(theirs["body"], ({"error": "internal"}, '{"error":"internal"}'), where)
                else:
                    self.assertEqual(theirs["status"], 202, where)
                    self.assertEqual([r["status"] for r in theirs["row"]], [release_value], where)
                # Rust: a 400, no row, nothing asked of the agent.
                self.assertEqual(ours["status"], 400, where)
                if isinstance(fixed, str):
                    self.assertTrue(ours["body"]["error"].startswith(fixed), (where, ours["body"]))
                else:
                    self.assertEqual(ours["body"], fixed, where)
                if release_value != 500:
                    self.assertEqual((ours["row"], ours["agent"], ours["upstream"]), ([], [], []), where)
                continue
            if kind == "cpu_c88":
                self.assertEqual((theirs["status"], ours["status"]), (202, 202), where)
                [h_row], [r_row] = theirs["row"], ours["row"]
                self.assertEqual((h_row["status"], h_row["error"], theirs["agent"]),
                                 ("error", fixed, []), where)
                self.assertEqual((r_row["status"], r_row["error"], r_row["build_hash"]),
                                 ("complete", None, None), where)
                spawns = [e for e in ours["agent"] if (e["method"], e["path"]) == ("POST", "/services")]
                self.assertEqual(len(spawns), 1, where)
                self.assertEqual((spawns[0]["body"]["gpus"], spawns[0]["body"].get("tensor_split")),
                                 ([], None), where)
                continue
            # A row on both; the 202 itself is the release's.
            self.assertEqual(ours["status"], 202, where)
            assert_steps(self, [without(theirs, ("row", "agent"))], [without(ours, ("row", "agent"))], where)
            [h_row], [r_row] = theirs["row"], ours["row"]
            assert_steps(self, [without(h_row)], [without(r_row)], where)
            self.assertEqual(r_row["status"], "error", where)
            self.assertEqual(r_row["completed_at"], "<ts>", where)
            self.assertIsNone(h_row["completed_at"], where)
            if kind == "terminal":
                self.assertEqual(h_row["status"], "error", where)
                self.assertEqual(h_row["error"], fixed, where)
                self.assertEqual(r_row["error"], fixed, where)
                assert_steps(self, [theirs["agent"]], [ours["agent"]], where)
            elif kind == "aborted":
                self.assertEqual(h_row["status"], release_value, where)
                self.assertTrue(str(r_row["error"]).startswith("bench aborted: "), (where, r_row))
                assert_steps(self, [theirs["agent"]], [ours["agent"]], where)
            else:  # unusable (#66)
                self.assertEqual(h_row["status"], release_value, where)
                self.assertEqual(r_row["error"], f"spawn reply has no service id ({fixed}); "
                                                 f"stopped service svc-leak on port {w_port}", where)
                n = len(theirs["agent"])
                assert_steps(self, [theirs["agent"]], [ours["agent"][:n]], where)
                self.assertEqual([(e["method"], e["path"], e["body"]) for e in ours["agent"][n:]],
                                 [("GET", "/services", None),
                                  ("POST", "/services/stop", {"id": "svc-leak", "_auth_token": SECRET})], where)
        # C79 #21: the release looks up the bench "<id>?x=1"; Rust answers
        # as without the query.
        c79 = extras["rust"]["c79"]
        self.assertEqual(c79, extras["hemlock"]["c79"])
        for index, (plain, release) in c79.items():
            self.assertEqual(answer_of(hemlock[index]), release, index)
            self.assertEqual(answer_of(rust[index]), answer_of(rust[plain]), index)
        # Every other step is the release's, the listing aside.
        rest = [i for i in range(len(rust)) if i not in cases and i != listing and i not in c79]
        assert_steps(self, [hemlock[i] for i in rest], [rust[i] for i in rest], name)
        # The listing: complete runs are equal; Rust lists no refused run,
        # and every other one ended `error` with completed_at.
        h_list, r_list = hemlock[listing]["body"], rust[listing]["body"]
        refused = sum(1 for label in cases.values()
                      if BENCH_C71[label][0] == "refused" and BENCH_C71[label][1] != 500)
        self.assertEqual(len(r_list), len(h_list) - refused)

        # C88 (#67): a stored excerpt with a NUL is served whole by Rust
        # (`\u0000` in the JSON), cut at the NUL by the release. The stored
        # text is the same on both; the listings are compared without it.
        def nul_cut(text):
            return text.split("\0", 1)[0]
        for engine, served_as in (("rust", lambda t: t), ("hemlock", nul_cut)):
            stored, served = extras[engine]["excerpts"], extras[engine]["served"]
            self.assertEqual(served, {k: served_as(v) for k, v in stored.items()}, engine)
            self.assertTrue(any("\0" in v for v in stored.values()), engine)
        self.assertEqual(extras["rust"]["bad_reps"], set())
        self.assertEqual(len(extras["hemlock"]["bad_reps"]), 2)
        release_kept = [v for k, v in extras["hemlock"]["excerpts"].items()
                        if k not in extras["hemlock"]["bad_reps"]]
        self.assertEqual(sorted(nul_cut(v) for v in extras["rust"]["excerpts"].values()),
                         sorted([nul_cut(v) for v in release_kept] + ["hello"]))

        def complete(entries, rust_side):
            out = [{k: v for k, v in x.items() if k != "output_excerpt"} for x in entries
                   if x["status"] == "complete" and x["repetitions"] not in (0, -1)
                   and not (rust_side and x["node_id"] == "cpu")]
            return sorted(out, key=lambda x: json.dumps(x, sort_keys=True))
        # C88 (#67): Rust's one extra complete run is the CPU node's.
        self.assertEqual([x["node_id"] for x in r_list if x["status"] == "complete"].count("cpu"), 1)
        assert_steps(self, [{"complete": complete(h_list, False)}],
                     [{"complete": complete(r_list, True)}], "listing")
        for entry in r_list:
            self.assertIn(entry["status"], ("complete", "error"), entry)
            self.assertEqual(entry["completed_at"], "<ts>", entry)
        # Safety deviation (C35): when the release's task throws during the
        # repetitions it never stops the service it spawned; Rust does.
        self.assertEqual(extras["hemlock"]["leak_stops"], [0, 0, 0, 0])
        self.assertEqual(extras["rust"]["leak_stops"], [1, 1, 1, 1])

    def test_slow_completion_headers(self):
        """Fixed release defect C61 (rust-cp/PARITY.md "Fixed release
        defects"): v0.9.7 fails a bench repetition whose `/completion` sends
        no response headers within 20 s (llama-server sends nothing on a
        non-streaming completion until it has finished), so a large
        `n_predict` benches as nothing. The Rust CP waits for them within the
        repetition's 120 s. The release must still show the failed
        repetition at the marked step, Rust must record the answer there,
        and a run whose headers come after 3 s must be equal."""
        answer = (b'{"content":"slow","tokens_predicted":10,"timings":{"prompt_ms":12,'
                  b'"predicted_ms":500}}')

        def scenario(l, extra):
            steps, a, w, bearer = bench_fleet(l)
            timing = extra.setdefault("timing", {})

            def run(case, delay):
                def act(_w, conn):
                    time.sleep(delay)
                    with contextlib.suppress(OSError):
                        send(conn, 200, answer)
                w.act = act
                r = l.call("POST", "/api/bench", {"target_node": "n1", "profile_name": "b1", "prompt": "p",
                                                  "n_predict": 4, "repetitions": 1}, bearer)
                steps.append(scrub_bench(r))
                bench_id = r["body"]["bench_id"]
                started = time.monotonic()
                status = None
                while time.monotonic() - started < 90:
                    with l.db() as db:
                        status = db.execute("select status from bench_runs where id = ?",
                                            (bench_id,)).fetchone()[0]
                    if status in ("complete", "error"):
                        break
                    time.sleep(0.1)
                timing[case] = time.monotonic() - started
                with l.db() as db:
                    rows = [dict(x) for x in db.execute(BENCH_ROWS[1].replace(
                        "order by rowid", "where id = ?"), (bench_id,))]
                steps.append({"request": f"bench row ({case})", "status": 200, "headers": {},
                              "body": scrub_bench(l.normalize(rows))})
            run("headers at 3 s", 3)
            run("headers at 25 s", 25)
            mark_fixed(extra, steps, "C61", release=200, content_type=None)
            steps.append(agent_logs(l, a))
            steps.append(upstream_log(l, w, proxied=False))
            return steps
        transcripts, extras = self.run_fixed(scenario)
        timing = {engine: extras[engine]["timing"] for engine in ENGINES}
        print(json.dumps(timing, sort_keys=True), flush=True)
        rows = {engine: {s["request"]: s["body"][0] for s in transcripts[engine]
                         if isinstance(s, dict) and str(s.get("request", "")).startswith("bench row")}
                for engine in ENGINES}
        quick, slow = "bench row (headers at 3 s)", "bench row (headers at 25 s)"
        for engine in ENGINES:
            self.assertEqual(rows[engine][quick]["status"], "complete", rows[engine])
            self.assertEqual(rows[engine][quick]["output_excerpt"], "slow", rows[engine])
            self.assertEqual(rows[engine][quick]["tokens_predicted_median"], 10, rows[engine])
        # The release oracle keeps its defect: the repetition failed at its
        # 20 s and the run completed with nothing measured.
        release = rows["hemlock"][slow]
        self.assertEqual(release["status"], "complete", release)
        self.assertEqual(release["tokens_predicted_median"], 0, release)
        self.assertIn(release["output_excerpt"], ("", None), release)
        self.assertTrue(19 <= timing["hemlock"]["headers at 25 s"] < 24, timing["hemlock"])
        # Rust records the answer that came after 25 s.
        ours = rows["rust"][slow]
        self.assertEqual(ours["status"], "complete", ours)
        self.assertEqual(ours["output_excerpt"], "slow", ours)
        self.assertEqual(ours["tokens_predicted_median"], 10, ours)
        self.assertEqual(ours["ttft_ms_median"], 12, ours)
        self.assertGreaterEqual(timing["rust"]["headers at 25 s"], 25, timing["rust"])
        # The quick run is the same in all but its wall-clock total.
        self.assertEqual({k: v for k, v in ours.items() if k not in ("id", "started_at", "completed_at")},
                         {k: v for k, v in rows["rust"][quick].items()
                          if k not in ("id", "started_at", "completed_at")})

    def test_readiness_timeout_stops_the_service(self):
        """The 120 s readiness budget, the stop and the error text are the
        release's. Fixed release defect (C71, #65): the release leaves the
        error row's completed_at null; Rust sets it. The rows are compared
        without completed_at and it is asserted per engine."""
        def scenario(l, extra):
            steps, a, w, bearer = bench_fleet(l)
            w.ready_in(None)
            r = l.call("POST", "/api/bench", {"target_node": "n1", "profile_name": "b1", "prompt": "p"}, bearer)
            bench_id = r["body"]["bench_id"]
            started = time.monotonic()
            while time.monotonic() - started < 150:
                with l.db() as db:
                    status = db.execute("select status from bench_runs where id = ?", (bench_id,)).fetchone()[0]
                if status != "spawning":
                    break
                time.sleep(0.5)
            elapsed = time.monotonic() - started
            rows = scrub_bench(tables(l, BENCH_ROWS))
            extra["completed_at"] = [row.pop("completed_at") for row in rows["bench_runs"]]
            steps += [scrub_bench(r), {"elapsed_118_to_135": 118 < elapsed < 135, "probes": w.probes},
                      rows, agent_logs(l, a), upstream_log(l, w, proxied=False)]
            return steps
        _, extras = self.run_both(scenario)
        # The release oracle keeps its defect; Rust's error row is finished.
        self.assertEqual(extras["hemlock"]["completed_at"], [None])
        self.assertEqual(extras["rust"]["completed_at"], ["<ts>"])

    def test_rows_left_in_flight_are_finished_at_startup_on_rust_c72(self):
        """Fixed release defect C72 (#68 stale rows): v0.9.7 reaps only
        `running` rows older than ten minutes ("crashed mid-run during CP
        restart") and leaves younger running, queued and spawning rows in
        flight forever; Rust finishes all of them (`error`, "interrupted by
        a CP restart", completed_at). Asserted per engine with `unreap`,
        then compared; finished rows are untouched by both."""
        def scenario(l, _):
            l.start()
            l.stop()
            for row in [("old", "running", "-11 minutes"), ("new", "running", "-9 minutes"),
                        ("q", "queued", "-60 minutes"), ("s", "spawning", "-61 minutes"),
                        ("s2", "spawning", "-0 minutes"), ("done", "complete", "-62 minutes")]:
                # Distinct ages: `GET /api/bench` orders by started_at alone.
                l.execute("insert into bench_runs (id, node_id, profile_name, prompt, n_predict, repetitions, "
                          "status, started_at) values (?, 'n', 'p', 'x', 1, 1, ?, datetime('now', ?))", row)
            l.execute("insert into bench_runs (id, node_id, profile_name, prompt, n_predict, repetitions, "
                      "status, error, started_at, completed_at) values ('bad', 'n', 'p', 'x', 1, 1, 'error', "
                      "'spawn HTTP 500: boom', '2026-01-01 00:00:00', '2026-01-01 00:00:09')")
            l.start()
            return [tables(l, BENCH_ROWS), l.call("GET", "/api/bench/old"), l.call("GET", "/api/bench/s"),
                    l.call("GET", "/api/bench")]
        def compare(transcripts):
            hemlock, rust = transcripts["hemlock"], transcripts["rust"]
            by_id = {r["id"]: (r["status"], r["error"], r["completed_at"]) for r in hemlock[0]["bench_runs"]}
            # The release oracle keeps its defect.
            self.assertEqual(by_id, {"old": ("error", RELEASE_REAPED, "<ts>"), "new": ("running", None, None),
                                     "q": ("queued", None, None), "s": ("spawning", None, None),
                                     "s2": ("spawning", None, None), "done": ("complete", None, None),
                                     "bad": ("error", "spawn HTTP 500: boom", "<ts>")})
            unreap(self, "bench startup (rust)", {
                "old": ("error", RELEASE_REAPED, True), "new": ("running", None, False),
                "q": ("queued", None, False), "s": ("spawning", None, False), "s2": ("spawning", None, False),
            }, rust)
            assert_steps(self, hemlock, rust, "bench startup")
        transcripts = {}
        for engine in ENGINES:
            with lab(engine) as instance:
                transcripts[engine] = scenario(instance, {})
        print(json.dumps(transcripts, sort_keys=True, default=show), flush=True)
        compare(transcripts)


# C87 #69: when each engine's backup passes come, in seconds after the CP
# (re)starts with a one-minute interval: the release waits a whole interval
# before its first pass; Rust takes it Tuning::backup_first_delay (10 s)
# after startup, then one an interval (60 s) apart, as the release does.
C87_PASS_WINDOWS = {"hemlock": ((55, 80), (115, 140), (175, 200)),
                    "rust": ((5, 25), (65, 85), (125, 145))}


def c87_on_time(l, at, n):
    """Whether pass `n` (1-based) came at `at` within this engine's window
    (C87 #69)."""
    low, high = C87_PASS_WINDOWS[l.engine][n - 1]
    return low < at < high


class Backup(Differential):
    def test_interval_naming_stamps_and_pruning(self):
        """Two backup passes (about 70 s on Rust, two minutes on the
        release). The unsafe-directory refusal, unparsable settings and
        mkdir failures are BackupEdges'. C87 #69: the passes come at each
        engine's times (C87_PASS_WINDOWS), and pruning differs: the release
        counts every `witchgrid.db.bak.*` name, Rust only the stamps it
        writes."""
        def scenario(l, extra):
            l.start()
            steps = [l.call("PUT", "/api/settings", {"db_backup_interval_min": "1", "db_backup_keep": "2",
                                                     "db_backup_dir": "./bk"})]
            l.stop()
            bk = l.root / "cwd/bk"
            bk.mkdir()
            (bk / "other").write_text("x")
            # Foreign to Rust (a stamp never has a leading zero) and sorting
            # before every stamp.
            (bk / "witchgrid.db.bak.0000000000001").write_text("old")
            # A real, old backup (a 13-digit stamp the CP could have written).
            (bk / "witchgrid.db.bak.1000000000000").write_text("old")
            # Foreign, sorting after the stamps: the release keeps it as
            # the newest backup.
            (bk / "witchgrid.db.bak.zzz").write_text("foreign")
            started = time.monotonic()
            l.start()
            l.call("POST", "/register", register_body("n1", None))
            # A 13-digit stamp as the CPs write it (no leading zero, so the
            # 0000000000001 fixture is shown by name).
            stamp = re.compile(r"^witchgrid\.db\.bak\.[1-9]\d{12}$")

            def fresh():
                return sorted(n for n in os.listdir(bk) if stamp.match(n) and n != "witchgrid.db.bak.1000000000000")

            def shape(names):
                return [("<stamp>" if stamp.match(n) else n) for n in names]
            first = deadline(lambda: fresh() and time.monotonic() - started, limit=100)
            time.sleep(2)
            after_first, first_set = sorted(os.listdir(bk)), fresh()
            second = deadline(lambda: fresh() != first_set and time.monotonic() - started, limit=100)
            time.sleep(2)
            after_second = sorted(os.listdir(bk))
            steps.append({"after_first_pass": shape(after_first), "after_second_pass": shape(after_second)})
            mark_split(extra, steps, "C87 #69", release={"value": {
                # Keep 2 of [0000…1, 1000…, <new>, zzz]: the new one and zzz.
                "after_first_pass": ["other", "<stamp>", "witchgrid.db.bak.zzz"],
                # Keep 2 of [<first>, <second>, zzz]: one real backup left.
                "after_second_pass": ["other", "<stamp>", "witchgrid.db.bak.zzz"]}},
                rust={"value": {
                    # Two real backups (1000… and the new one): none pruned.
                    "after_first_pass": ["other", "witchgrid.db.bak.0000000000001", "<stamp>", "<stamp>",
                                         "witchgrid.db.bak.zzz"],
                    # Three real backups, keep 2: 1000… goes; foreign stay.
                    "after_second_pass": ["other", "witchgrid.db.bak.0000000000001", "<stamp>", "<stamp>",
                                          "witchgrid.db.bak.zzz"]}})
            steps.append({"first_pass_on_time": c87_on_time(l, first, 1),
                          "second_pass_on_time": c87_on_time(l, second, 2)})
            backups = fresh()
            with l.db() as db:
                last = dict(db.execute("select key, value from cp_settings where key like 'db_backup_last%'"
                                       ).fetchall())
            steps.append({"last_path_is_newest": last["db_backup_last_path"] == f"./bk/{backups[-1]}",
                          "last_at": l.normalize(last["db_backup_last_at"])})
            with contextlib.closing(sqlite3.connect(bk / backups[-1])) as copy:
                steps.append({"tables": sorted(r[0] for r in copy.execute(
                    "select name from sqlite_master where type = 'table'")),
                    "nodes": [r[0] for r in copy.execute("select node_id from nodes")],
                    "integrity": copy.execute("pragma integrity_check").fetchone()[0]})
            return steps
        self.run_split(scenario)


BACKUP_STAMP = re.compile(r"^witchgrid\.db\.bak\.\d{13}$")


def backup_lines(l):
    """The CP's `[backup]` log lines (stdout and stderr share the log)."""
    text = l.log.read_text(errors="replace") if l.log is not None and l.log.exists() else ""
    return [line.replace(str(l.root), "<root>") for line in text.splitlines() if line.startswith("[backup]")]


def backup_settings(l):
    with l.db() as db:
        rows = dict(db.execute("select key, value from cp_settings where key like 'db_backup%'").fetchall())
    rows["db_backup_last_path"] = re.sub(r"\.bak\.\d{13}$", ".bak.<stamp>", rows["db_backup_last_path"])
    return l.normalize(rows)


def wait_backup_line(l, prefix, started, limit):
    """Wait for the first `[backup]` line starting with prefix; return it
    and the seconds since `started` when it was seen."""
    line = deadline(lambda: next((x for x in backup_lines(l) if x.startswith(prefix)), None), limit=limit)
    return line, time.monotonic() - started


def store_settings(l, settings):
    """Write settings straight into cp_settings. The values these scenarios
    feed the backup loop (unsafe directories, unparsable integers) are ones
    v0.9.7's `PUT /api/settings` stores and Rust's refuses (C72, #50), and
    a database a v0.9.7 CP wrote can still hold them: how each loop handles
    them is compared on values stored this way."""
    for key, value in settings.items():
        l.execute("update cp_settings set value = ?, updated_at = datetime('now') where key = ?", (value, key))
    return {"stored": settings}


def backup_boot(l, settings, prepare=None):
    """Store the settings (`store_settings`) after a first boot, stop,
    prepare the working directory, then boot again: the loop's first read
    of the interval happens at this second boot, so passes come at about
    60, 120, 180 s after `started` on the release and 10, 70, 130 s on Rust
    (C87 #69, C87_PASS_WINDOWS)."""
    l.start()
    store_settings(l, settings)
    l.stop()
    if prepare is not None:
        prepare(l.root / "cwd")
    started = time.monotonic()
    l.start()
    l.call("POST", "/register", register_body("n1", None))
    return started


class BackupEdges(Differential):
    """A13: the backup loop's edges at the release's one-minute
    granularity, several passes per CP. The oracle has no tunable minute,
    so each engine runs real minutes; the three scenarios and both engines
    run concurrently (about 4.5 minutes in all). Settings are changed
    between passes, which the loop re-reads on every pass: through `PUT
    /api/settings` when the value is valid, else with `store_settings`
    (C72: Rust's PUT refuses it). C87 #69: each engine's passes come at its
    own times (C87_PASS_WINDOWS); an unparsable setting ends the release's
    loop silently, while Rust warns, uses the default and carries on."""

    def test_unsafe_dir_mkdir_failure_and_unparsable_settings(self):
        # Older entries under names that sort before every millisecond
        # stamp (foreign to Rust: a stamp has no leading zero).
        old = [f"witchgrid.db.bak.000{i}" for i in (1, 2, 3)]

        def stamped(directory):
            return sorted(n for n in os.listdir(directory) if BACKUP_STAMP.match(n))

        def shape(names):
            return ["<stamp>" if BACKUP_STAMP.match(n) else n for n in names]

        def warnings(l):
            return [line for line in backup_lines(l) if line.startswith("[backup] warning")]

        def chain(l, extra):
            """Pass 1: unsafe directory. Pass 2: mkdir fails (a path under
            a regular file). Pass 3: a good directory but an unparsable
            keep, which the loop reads only after writing the backup: the
            file and stamps are written and nothing is pruned. The release's
            loop then ends (no pass 4, though the CP keeps serving); Rust's
            used keep 24 with a warning (C87 #69) and goes on with keep 2."""
            def prepare(cwd):
                (cwd / "f").write_text("a regular file")
                (cwd / "bk").mkdir()
                for name in old:
                    (cwd / "bk" / name).write_text("old")
            started = backup_boot(l, {"db_backup_interval_min": "1", "db_backup_dir": "bad dir!",
                                      "db_backup_keep": "24"}, prepare)
            cwd = l.root / "cwd"
            steps = []
            line, at = wait_backup_line(l, "[backup] refused:", started, 90)
            steps.append({"pass": 1, "line": line, "on_time": c87_on_time(l, at, 1), "cwd": sorted(os.listdir(cwd)),
                          "settings": backup_settings(l)})
            steps.append(l.call("PUT", "/api/settings", {"db_backup_dir": "./f/sub"}))
            line, at = wait_backup_line(l, "[backup] mkdir ./f/sub failed:", started, 90)
            # The error text after "failed:" is the runtime's (pinned below).
            extra["mkdir_error"] = line
            steps.append({"pass": 2, "line": line.split(" failed:")[0] + " failed:", "on_time": c87_on_time(l, at, 2),
                          "f_is_a_file": (cwd / "f").is_file(), "cwd": sorted(os.listdir(cwd)),
                          "settings": backup_settings(l)})
            steps.append(l.call("PUT", "/api/settings", {"db_backup_dir": "./bk"}))
            steps.append(store_settings(l, {"db_backup_keep": "x"}))
            deadline(lambda: stamped(cwd / "bk"), limit=90)
            at = time.monotonic() - started
            time.sleep(2)
            written = stamped(cwd / "bk")
            settings = backup_settings(l)
            steps.append({"pass": 3, "on_time": c87_on_time(l, at, 3), "bk": shape(sorted(os.listdir(cwd / "bk"))),
                          "old_kept": all((cwd / "bk" / n).exists() for n in old),
                          "last_path_is_the_backup": settings["db_backup_last_path"] == f"./bk/{written[0]}",
                          "last_at": settings["db_backup_last_at"]})
            steps.append({"warnings": warnings(l)})
            mark_split(extra, steps, "C87 #69", release={"value": {"warnings": []}}, rust={"value": {"warnings": [
                '[backup] warning: db_backup_keep is not an integer: "x"; using the default 24 until it is fixed']}})
            # A parsable keep: the release's loop is gone, so nothing
            # changes; Rust's next passes keep the 2 newest backups, and
            # the foreign names stay.
            steps.append(l.call("PUT", "/api/settings", {"db_backup_keep": "2"}))
            while time.monotonic() - started < 262:
                time.sleep(0.5)
            steps.append({"bk_after_pass_4_window": shape(sorted(os.listdir(cwd / "bk")))})
            mark_split(extra, steps, "C87 #69", release={"value": {"bk_after_pass_4_window": old + ["<stamp>"]}},
                       rust={"value": {"bk_after_pass_4_window": old + ["<stamp>", "<stamp>"]}})
            settings = backup_settings(l)
            newest = stamped(cwd / "bk")[-1]
            steps.append({"cp_alive": l.proc.poll() is None, "healthz": l.call("GET", "/healthz")["status"],
                          "nodes": [n["node_id"] for n in l.call("GET", "/nodes")["body"]],
                          "last_path_is_the_newest": settings["db_backup_last_path"] == f"./bk/{newest}",
                          "settings": dict(settings, db_backup_last_path="<newest>")})
            extra["lines"] = backup_lines(l)
            return steps

        def bad_interval(l, extra):
            """An unparsable interval at boot. The release's loop ends
            before its first sleep: a valid interval set afterwards never
            produces a backup. Rust warns once, treats it as 0 (off) and
            reads the interval again a minute later: the valid one gets a
            first backup 10 s after that (C87 #69)."""
            started = backup_boot(l, {"db_backup_interval_min": "x", "db_backup_dir": "./bk2"})
            steps = [l.call("PUT", "/api/settings", {"db_backup_interval_min": "1"})]
            while time.monotonic() - started < 140:
                time.sleep(0.5)
            cwd = l.root / "cwd"
            steps.append({"cwd_besides_bk2": sorted(n for n in os.listdir(cwd) if n != "bk2"),
                          "cp_alive": l.proc.poll() is None, "healthz": l.call("GET", "/healthz")["status"]})
            settings = backup_settings(l)
            steps.append({"bk2_has_a_backup": (cwd / "bk2").is_dir() and bool(stamped(cwd / "bk2")),
                          "last_path_in_bk2": settings["db_backup_last_path"].startswith("./bk2/witchgrid.db.bak."),
                          "warnings": warnings(l)})
            mark_split(extra, steps, "C87 #69", release={"value": {
                "bk2_has_a_backup": False, "last_path_in_bk2": False, "warnings": []}},
                rust={"value": {"bk2_has_a_backup": True, "last_path_in_bk2": True, "warnings": [
                    '[backup] warning: db_backup_interval_min is not an integer: "x"; using the default 0 '
                    '(backups off) until it is fixed']}})
            steps.append({"settings": dict(settings, db_backup_last_at="<ts or empty>",
                                           db_backup_last_path="<path or empty>")})
            extra["lines"] = backup_lines(l)
            return steps

        def bounds(l, extra):
            """safe_dir_path's bounds: 257 characters and a non-ASCII
            letter are refused, 256 characters are written."""
            long_ok = "./" + "a" * 254
            started = backup_boot(l, {"db_backup_interval_min": "1", "db_backup_dir": "b" * 257})
            cwd = l.root / "cwd"
            steps = []
            line, at = wait_backup_line(l, "[backup] refused:", started, 90)
            steps.append({"pass": 1, "line": line, "on_time": c87_on_time(l, at, 1)})
            steps.append(store_settings(l, {"db_backup_dir": "./bké"}))
            line, at = deadline(lambda: next(((x, time.monotonic() - started) for x in backup_lines(l)
                                              if x.startswith("[backup] refused:") and "bk" in x and "bbb" not in x),
                                             None), limit=90)
            steps.append({"pass": 2, "line": line, "on_time": c87_on_time(l, at, 2), "cwd": sorted(os.listdir(cwd))})
            steps.append(l.call("PUT", "/api/settings", {"db_backup_dir": long_ok}))
            deadline(lambda: (cwd / long_ok).is_dir() and stamped(cwd / long_ok), limit=90)
            at = time.monotonic() - started
            time.sleep(1)
            settings = backup_settings(l)
            steps.append({"pass": 3, "on_time": c87_on_time(l, at, 3), "dir": shape(sorted(os.listdir(cwd / long_ok))),
                          "last_path_is_the_backup":
                              settings["db_backup_last_path"] == f"{long_ok}/{stamped(cwd / long_ok)[0]}"})
            extra["lines"] = backup_lines(l)
            return steps

        extras = self.run_concurrently({"chain": chain, "bad_interval": bad_interval, "bounds": bounds})
        self.backup_extras = extras
        for name, by_engine in extras.items():
            for engine, extra in by_engine.items():
                print(json.dumps({"scenario": name, "engine": engine, "extra": extra}), flush=True)

# ── MCP ───────────────────────────────────────────────────────────────

MCP_FRAMING = [
    # Answered the same by both CPs.
    b"", b" ", b"null", b'{"id":1}', b'{"id":1,"method":null}', b'{"jsonrpc":"2.0","id":1,"method":"ping"}',
    b'{"jsonrpc":"2.0","id":null,"method":"ping"}', b'{"jsonrpc":"2.0","method":"ping"}',
    b'{"method":"nope","params":5}', b'{"jsonrpc":"2.0","method":"notifications/initialized"}',
    b'{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}',
    b'{"jsonrpc":"2.0","method":"notifications/no_such_thing"}',
    b'{"jsonrpc":"2.0","id":"x","method":"initialize"}',
    b'{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}',
    b'{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}',
    b'{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}',
    b'{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":null}}',
    b'{"jsonrpc":"2.0","id":2.5,"method":"nope"}', b'{"id":1,"method":"ping","id":2}',
    b'{"id":1.0,"method":"ping"}', b'{"id":12345678901234,"method":"ping"}',
    b'{"id":"\\u00e9\\n","method":"ping"}', b'{"id":1,"method":"ping"} x',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/list"}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call"}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":null}}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"zzz"}}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":5}}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":1.5}}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":true}}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":{"a":1}}}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_layout_run","arguments":null}}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"resolve_profile","arguments":{"profile":"x"}}}',
    # Schema-valid, but not representable: both throw in stringify.
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"plan_layout","arguments":{"desired":[],"x":1e400}}}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"spawn_service","arguments":{"profile":"nope"}}}',
    b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stop_service","arguments":{"id":"s","node_id":"ghost"}}}',
]

# Fixed release defects (C76, issue #57; rust-agent/DEVIATIONS.md C76): the
# Rust CP follows JSON-RPC 2.0 / MCP 2025-06-18 where v0.9.7 answers 500,
# 202 or a result. Each entry: (body, Rust status, Rust JSON-RPC error code,
# what v0.9.7 still answers): "internal" = 500 {"error":"internal"},
# "silent" = 202, "result" = a 200 result (a tool result for tools/call),
# ("error", code) = a 200 JSON-RPC error with that code.
MCP_FRAMING_C76 = [
    # Rule 1: non-objects, batches included, are -32600 (never a 500).
    (b"5", 200, -32600, "internal"), (b'"abc"', 200, -32600, "internal"), (b"true", 200, -32600, "internal"),
    (b"[]", 200, -32600, "internal"), (b'[{"jsonrpc":"2.0","id":1,"method":"ping"}]', 200, -32600, "internal"),
    # Rule 2: no method and no id is a 400.
    (b"{}", 400, -32600, "silent"), (b'{"id":null}', 400, -32600, "silent"),
    # Bad ids and methods are invalid requests.
    (b'{"jsonrpc":"2.0","id":[1],"method":"ping"}', 200, -32600, "result"),
    (b'{"id":1e400,"method":"ping"}', 200, -32600, "internal"),
    (b'{"jsonrpc":"2.0","id":2,"method":5}', 200, -32600, ("error", -32601)),
    (b'{"jsonrpc":"2.0","id":2,"method":{"a":1}}', 200, -32600, ("error", -32601)),
    (b'{"id":1,"method":true}', 200, -32600, ("error", -32601)),
    # Rule 4: a non-string protocolVersion and non-object params are -32602.
    (b'{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":5}}', 200, -32602, "result"),
    (b'{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":{"x":[1,"a"]}}}', 200, -32602,
     "result"),
    (b'{"jsonrpc":"2.0","id":2,"method":"initialize","params":5}', 200, -32602, "internal"),
    (b'{"jsonrpc":"2.0","id":2,"method":"initialize","params":[1]}', 200, -32602, "internal"),
    (b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":"x"}', 200, -32602, "internal"),
] + [
    # Rule 5: arguments that do not match the tool's inputSchema are -32602
    # before the tool runs; v0.9.7 runs the tool (a tool result).
    (b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"%s","arguments":%s}}' % (name, args),
     200, -32602, "result")
    for name, args in [
        (b"list_nodes", b"[1,2]"), (b"get_layout_run", b'{"run_id":5}'), (b"get_layout_run", b"[1]"),
        (b"resolve_profile", b'{"profile":5}'), (b"resolve_profile", b'{"profile":{"a":1}}'),
        (b"resolve_profile", b"[1]"), (b"resolve_profile", b'"str"'),
        (b"apply_layout", b"[1]"), (b"apply_layout", b'"s"'), (b"apply_layout", b"{}"),
        (b"plan_layout", b"{}"), (b"plan_layout", b"[]"), (b"plan_layout", b'"x"'),
        # No desired: refused before the release's stringify throw on 1e400.
        (b"plan_layout", b'{"x":1e400}'),
        (b"spawn_service", b"{}"), (b"spawn_service", b'"x"'), (b"spawn_service", b"7"),
        (b"spawn_service", b"5000000000"),
        (b"stop_service", b"{}"), (b"stop_service", b'"x"'), (b"stop_service", b"[1]"), (b"stop_service", b"2.5"),
    ]
]


def assert_mcp_c76(test, label, release, rust, rust_status, rust_code, release_kind):
    """One MCP_FRAMING_C76 case: Rust's JSON-RPC error (status, code, no
    result, JSON content type) and v0.9.7's own answer, asserted apart."""
    test.assertEqual(rust["status"], rust_status, label)
    test.assertEqual(rust["headers"].get("content-type"), "application/json", label)
    test.assertIsInstance(rust["body"], dict, label)
    test.assertEqual(rust["body"].get("jsonrpc"), "2.0", label)
    test.assertNotIn("result", rust["body"], label)
    test.assertEqual(rust["body"]["error"]["code"], rust_code, label)
    if release_kind == "internal":
        test.assertEqual(release["status"], 500, label)
        test.assertIn(release["body"], ({"error": "internal"}, '{"error":"internal"}'), label)
    elif release_kind == "silent":
        test.assertEqual(release["status"], 202, label)
    elif release_kind == "result":
        test.assertEqual(release["status"], 200, label)
        test.assertIsInstance(release["body"].get("result"), dict, label)
    else:
        test.assertEqual(release["status"], 200, label)
        test.assertEqual(release["body"]["error"]["code"], release_kind[1], label)


def mcp_step(l, body, headers=None, *, timeout=150):
    """POST /mcp as a Step. The JSON-RPC envelope is compared as JSON as
    sent (no normalization: ids, codes and result members exact; error
    `message` text not). A tool result's text block (JSON inside a JSON
    string) is parsed and normalized (ports, timestamps, run ids,
    durations), since member order inside the wrapped handler's JSON is
    difference 2."""
    raw = body if isinstance(body, bytes) else json.dumps(body).encode()
    status, reason, response_headers, data = exchange(l.port, "POST", "/mcp", raw, headers, timeout=timeout)
    shown = scrub(raw.decode("utf-8", "replace"))
    for port, name in l.names.items():
        shown = re.sub(rf"\b{port}\b", f"<port:{name}>", shown)
    step = make_step("POST /mcp " + shown[:300], status, response_headers, data, norm=None, reason=reason)
    result = step["body"].get("result") if step.parsed and isinstance(step["body"], dict) else None
    info = result.get("serverInfo") if isinstance(result, dict) else None
    if isinstance(info, dict) and l.is_version_report(info):
        # Each CP's own version (C30 reversed), asserted then masked: the
        # only envelope member masked.
        info["version"] = l.own_version(info["version"], "MCP serverInfo")
    block = tool_block(step)
    if block is not None:
        try:
            parsed = json.loads(block["text"]) if block["text"] else None
        except ValueError:
            parsed = {"<raw>": block["text"]}
        parsed = name_ports(l, scrub(l.normalize(parsed)))
        if isinstance(parsed, dict) and parsed.get("status") == "running":
            parsed = {k: v for k, v in parsed.items() if k in ("run_id", "status", "note")}
        block["text"] = parsed
    return step


def tool_block(step):
    """The single text content block of an MCP tools/call result envelope
    (its "text" parsed by mcp_step), or None for any other answer."""
    body = step["body"] if step.parsed else None
    result = body.get("result") if isinstance(body, dict) else None
    content = result.get("content") if isinstance(result, dict) else None
    if isinstance(content, list) and len(content) == 1 and isinstance(content[0], dict) \
            and content[0].get("type") == "text" and "text" in content[0] and "isError" in result:
        return content[0]
    return None


def tool_call(l, request_id, name, arguments=None, headers=None):
    params = {"name": name}
    if arguments is not None:
        params["arguments"] = arguments
    return mcp_step(l, {"jsonrpc": "2.0", "id": request_id, "method": "tools/call", "params": params}, headers)


class Mcp(Differential):
    def auth_requests(self, l):
        bearer = {"Authorization": f"Bearer {SECRET}"}
        ping = {"jsonrpc": "2.0", "id": 1, "method": "ping"}
        steps = [l.call("GET", "/mcp"), l.call("GET", "/mcp", None, bearer),
                 l.call("GET", "/mcp", None, {"Authorization": "Bearer wrong"}),
                 l.call("GET", "/mcp?x=1", None, bearer), l.call("PUT", "/mcp", ping, bearer)]
        for step in steps:
            step["allow"] = None
        steps[1]["allow"] = request(l.port, "GET", "/mcp", None, bearer)[2].get("allow")
        steps += [mcp_step(l, ping), mcp_step(l, ping, {"Authorization": "Bearer wrong"}),
                  mcp_step(l, ping, bearer), mcp_step(l, dict(ping, _auth_token=SECRET)),
                  mcp_step(l, dict(ping, _auth_token="nope")),
                  mcp_step(l, {"jsonrpc": "2.0", "method": "notifications/initialized"}),
                  mcp_step(l, b"", bearer), mcp_step(l, b"{", bearer)]
        # A tool that calls an agent forwards the CP's own bearer.
        steps.append(tool_call(l, 3, "list_services", headers=bearer))
        steps.append(tool_call(l, 4, "resolve_profile", {"profile": "chat"}, headers=bearer))
        return steps

    def auth_fleet(self, l, env):
        l.start(**env)
        agent = l.fake("agent")
        agent.set("/services", 200, [{"id": "s1", "profile": "chat", "alive": True, "port": 18080}])
        bearer = {"Authorization": f"Bearer {SECRET}"}
        l.call("POST", "/register", register_body("n", agent.url), bearer)
        steps = self.auth_requests(l)
        steps.append(agent_logs(l, agent))
        return steps

    def test_auth_tiers_with_and_without_a_secret(self):
        def scenario(l, _):
            steps = self.auth_fleet(l, {"WITCHGRID_SHARED_SECRET": SECRET})
            l.stop()
            for fake in l.fakes:
                fake.close()
            l.fakes = []
            steps += self.auth_fleet(l, {"WITCHGRID_SHARED_SECRET": SECRET, "WITCHGRID_AUTH_PROTECT_READ": "1"})
            l.stop()
            for fake in l.fakes:
                fake.close()
            l.fakes = []
            steps += self.auth_fleet(l, {"WITCHGRID_AUTH_PROTECT_READ": "1"})
            return steps
        self.run_both(scenario)

    def test_framing_errors_and_tool_argument_shapes(self):
        def scenario(l, extra):
            l.start()
            steps = [mcp_step(l, body) for body in MCP_FRAMING]
            extra["c76"] = [mcp_step(l, case[0]) for case in MCP_FRAMING_C76]
            extra["unsupported"] = mcp_step(l, {"jsonrpc": "2.0", "id": 3, "method": "initialize",
                                                "params": {"protocolVersion": "1999-01-01"}})
            # The CP is still up and answering after every refusal.
            steps.append(mcp_step(l, {"jsonrpc": "2.0", "id": 4, "method": "ping"}))
            return steps
        _, extras = self.run_both(scenario)
        # Fixed release defects (C76, #57): asserted per engine.
        for (body, rust_status, rust_code, release_kind), release, rust in zip(
                MCP_FRAMING_C76, extras["hemlock"]["c76"], extras["rust"]["c76"]):
            assert_mcp_c76(self, body.decode(), release, rust, rust_status, rust_code, release_kind)
        # An unsupported protocol version: the release echoes it, Rust
        # answers its latest supported one (MCP version negotiation).
        release, rust = extras["hemlock"]["unsupported"], extras["rust"]["unsupported"]
        self.assertEqual(release["body"]["result"]["protocolVersion"], "1999-01-01", release)
        self.assertEqual((rust["status"], rust["body"]["result"]["protocolVersion"]), (200, "2025-06-18"), rust)

    def test_client_replay_every_tool(self):
        """An offline replay of what an MCP client sends: initialize,
        notifications/initialized, tools/list, then tools/call for every
        tool, against the stateful layout fleet."""
        def scenario(l, extra):
            a, b, work, sick, profiles = layout_fleet(l)
            order_registrations(l, "a", "b")
            steps = [
                mcp_step(l, {"jsonrpc": "2.0", "id": 0, "method": "initialize",
                             "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                                        "clientInfo": {"name": "replay", "version": "1.0"}}}),
                mcp_step(l, {"jsonrpc": "2.0", "method": "notifications/initialized"}),
                mcp_step(l, {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
                tool_call(l, 2, "list_nodes"), tool_call(l, 3, "list_services", {}),
                tool_call(l, 4, "list_profiles"), tool_call(l, 5, "list_catalog"),
                tool_call(l, 6, "fleet_status"), tool_call(l, 7, "resolve_profile", {"profile": "chat"}),
                tool_call(l, 8, "resolve_profile", {"profile": "embed"}), tool_call(l, 9, "get_layout"),
                tool_call(l, 10, "plan_layout", {"desired": [entry("chat", "a", [1])], "pin": False}),
                tool_call(l, 11, "plan_layout", {"desired": [entry("chat", "a", [0]),
                                                             entry("img", "a", [0], vram_mb=20000)]}),
            ]
            # C76: no confirm is refused by the inputSchema on Rust, by the
            # route (before any agent call) on the release; asserted below.
            extra["no_confirm"] = tool_call(l, 12, "apply_layout", {"desired": [entry("chat", "a", [1])]})
            steps += [
                # No wait_s: the tool adds wait_s 120 (stored in request_json).
                tool_call(l, 13, "apply_layout", {"desired": [entry("chat", "a", [1]), entry("embed", "b", [0])],
                                                  "confirm": True, "health_timeout_s": 5}),
                tool_call(l, 14, "apply_layout", {"desired": [entry("chat", "a", [1]), entry("embed", "b", [0])],
                                                  "confirm": True, "wait_s": None}),
                tool_call(l, 15, "get_layout_run"),
            ]
            with l.db() as db:
                first = db.execute("select id from layout_runs order by started_at, rowid").fetchone()[0]
            steps.append(tool_call(l, 16, "get_layout_run", {"run_id": first}))
            steps.append(tool_call(l, 17, "spawn_service", {"profile": "img", "node_id": "b", "gpus": [0],
                                                            "model": "/srv/img.gguf",
                                                            "port": work["img"].port}))
            # C82 #25: explicit gpus sent, so the reply's device is "gpu" (the
            # release reads intent.gpu_layers alone: "cpu").
            mark_split(extra, steps, "C82 #25", release=c82_mcp_spawned(17, "b-img-2", "cp", "w-img", [0], "cpu"),
                       rust=c82_mcp_spawned(17, "b-img-2", "cp", "w-img", [0], "gpu"))
            # C76: a device outside the schema's enum is refused before the
            # tool runs (asserted per engine below; the release's handler
            # refuses it without calling an agent, so the logs still match).
            extra["tpu"] = tool_call(l, 18, "spawn_service", {"profile": "sick", "device": "tpu"})
            # C82 #25: a forced `device: cpu` sends gpus [] (the release sends
            # the pin's [0]). Pinned here; its agent requests are cut from the
            # agent log step and asserted by assert_mcp_cpu_spawn_c82.
            seen = {f.name: len(f.log()) for f in (a.fake, b.fake)}
            steps.append(tool_call(l, 19, "spawn_service", {"profile": "embed", "device": "cpu"}))
            logs = {f.name: f.log() for f in (a.fake, b.fake)}
            extra["c82 agent"] = {name: l.normalize(log[seen[name]:]) for name, log in logs.items()}
            extra["c82 cuts"] = [{name: (seen[name], len(log)) for name, log in logs.items()}]
            mark_split(extra, steps, "C82 #25", release=c82_mcp_spawned(19, "b-embed-3", "pin", "w-embed", [0], "cpu"),
                       rust=c82_mcp_spawned(19, "b-embed-3", "pin", "w-embed", [], "cpu"))
            spawned = [e["id"] for e in b.listing() if e["profile"] == "img"]
            steps.append(tool_call(l, 20, "stop_service", {"id": spawned[0] if spawned else "none",
                                                           "node_id": "b"}))
            steps.append(tool_call(l, 21, "stop_service", {"id": "ghost", "node_id": "b"}))
            steps.append(tool_call(l, 22, "list_services"))
            # C82 #25: the forced-CPU embed (b-embed-3) holds no GPU on Rust.
            mark_split(extra, steps, "C82 #25", release=c82_mcp_listing({"gpus": [0], "vram_mb": {"0": 2000},
                                                                         "vram_total_mb": 2000}),
                       rust=c82_mcp_listing({"gpus": [], "vram_mb": {}, "vram_total_mb": 0}))
            steps.append(mcp_step(l, {"jsonrpc": "2.0", "method": "notifications/cancelled",
                                      "params": {"requestId": 22}}))
            steps.append(mcp_step(l, {"jsonrpc": "2.0", "id": 23, "method": "ping"}))
            steps.append(tables(l, ("profiles", "select name, profile_json, version from profiles "
                                                "where name in ('chat', 'embed', 'img') order by name")))
            steps.append({"runs": run_rows(l)})
            steps.append(agent_logs_without(l, (a.fake, b.fake), extra["c82 cuts"]))
            return steps
        _, extras = self.run_split(scenario)
        assert_mcp_cpu_spawn_c82(self, extras)
        release, rust = extras["hemlock"]["no_confirm"], extras["rust"]["no_confirm"]
        self.assertIs(release["body"]["result"]["isError"], True, release)
        self.assertIn("send confirm: true", json.dumps(tool_block(release)["text"]), release)
        self.assertEqual((rust["status"], rust["body"]["error"]["code"]), (200, -32602), rust)
        self.assertIn("arguments.confirm is required", rust["body"]["error"]["message"], rust)
        release, rust = extras["hemlock"]["tpu"], extras["rust"]["tpu"]
        self.assertIsNotNone(tool_block(release), release)
        self.assertIs(release["body"]["result"]["isError"], True, release)
        self.assertEqual((rust["status"], rust["body"]["error"]["code"]), (200, -32602), rust)
        self.assertIn("arguments.device must be one of", rust["body"]["error"]["message"], rust)


def c82_mcp_spawned(request_id, service, placed_by, port, gpus, device):
    """The spawn_service tool result of Mcp.test_client_replay_every_tool on b."""
    return {"status": 200, "headers": C79_JSON,
            "body": {"id": request_id, "jsonrpc": "2.0", "result": {"isError": False, "content": [
                {"type": "text", "text": {"device": device, "gpus": gpus, "id": service, "node_id": "b",
                                          "placed_by": placed_by, "port": f"<port:{port}>",
                                          "state": "starting"}}]}}}


def c82_mcp_listing(cpu_embed):
    """The list_services tool result (id 22) of
    Mcp.test_client_replay_every_tool; `cpu_embed` is the gpus/vram of the
    forced-CPU b-embed-3 (C82 #25)."""
    def service(sid, node, profile, model, port, gpus, vram_mb, total):
        return {"alive": True, "binary": "llama-server", "gpus": gpus, "id": sid, "model_path": model,
                "node_id": node, "port": f"<port:{port}>", "profile": profile, "profile_fp": "<run>",
                "state": "running", "vram_mb": vram_mb, "vram_total_mb": total}
    listing = [service("a-chat-2", "a", "chat", "/models/m7.gguf", "w-chat", [1], {"1": 7000}, 7000),
               service("b-embed-1", "b", "embed", "/srv/m7.gguf", "w-embed", [0], {"0": 2000}, 2000),
               dict(service("b-embed-3", "b", "embed", "/srv/m7.gguf", "w-embed", None, None, None),
                    **cpu_embed)]
    return {"status": 200, "headers": C79_JSON,
            "body": {"id": 22, "jsonrpc": "2.0", "result": {"isError": False, "content": [
                {"type": "text", "text": listing}]}}}


def assert_mcp_cpu_spawn_c82(test, extras):
    """C82 (#25): the agent requests of Mcp.test_client_replay_every_tool's
    forced-CPU embed spawn (id 19). Both engines ask only b, with one POST
    /services (gpu_layers 0, the pin's port); the release sends the pinned
    gpus [0], Rust gpus [] and nothing else differs."""
    release, rust = extras["hemlock"]["c82 agent"], extras["rust"]["c82 agent"]
    for engine, got, gpus in (("hemlock", release, [0]), ("rust", rust, [])):
        test.assertEqual(got["a"], [], engine)
        posts = [r for r in got["b"] if r["method"] != "GET"]
        test.assertEqual([(r["method"], r["path"]) for r in posts], [("POST", "/services")], engine)
        body = posts[0]["body"]
        test.assertEqual((body["profile_name"], body["gpus"], body["profile"]["intent"], body["port"],
                          body["tensor_split"]),
                         ("embed", gpus, {"context": 2048, "gpu_layers": 0}, "<port:w-embed>", None), engine)
    test.assertEqual([dict(r, body=dict(r["body"], gpus=[])) if r["method"] == "POST" else r
                      for r in release["b"]], rust["b"])


MCP_CLIENT_ENV = "WITCHGRID_MCP_CLIENT_PYTHON"
MCP_CLIENT = Path(__file__).resolve().parent / "mcp_sdk_client.py"
# Every tool without side effects, plus error cases. spawn_service,
# stop_service and apply_layout change the fleet and stay in the replay.
SDK_CALLS = [
    {"tool": "list_nodes"}, {"tool": "list_services", "args": {}}, {"tool": "list_profiles"},
    {"tool": "list_catalog"}, {"tool": "fleet_status"},
    {"tool": "resolve_profile", "args": {"profile": "chat"}},
    {"tool": "resolve_profile", "args": {"profile": "embed"}},
    {"tool": "get_layout"},
    {"tool": "plan_layout", "args": {"desired": [{"profile": "chat", "node_id": "a", "gpus": [1]}], "pin": False}},
    {"tool": "plan_layout", "args": {"desired": [{"profile": "chat", "node_id": "a", "gpus": [0]},
                                                 {"profile": "img", "node_id": "a", "gpus": [0],
                                                  "vram_mb": 20000}]}},
    {"tool": "get_layout_run"}, {"tool": "get_layout_run", "args": {"run_id": "nope"}},
    # Unknown tool and bad arguments.
    {"tool": "no_such_tool", "args": {}}, {"tool": "list_nodes", "args": {"extra": 1}},
]
# Arguments that do not match the tool's inputSchema: Rust refuses them
# with -32602 before the tool runs (C76, #57), the release runs the tool (a
# tool result). Their own session, after the compared agent logs (the
# release's tools may reach agents), asserted per engine.
SDK_CALLS_C76 = [
    {"tool": "resolve_profile", "args": {}}, {"tool": "resolve_profile", "args": {"profile": 7}},
    {"tool": "plan_layout", "args": {"desired": "x"}}, {"tool": "plan_layout", "args": {}},
    {"tool": "get_layout_run", "args": {"run_id": ["a"]}},
]


def mask_negotiated(test, transcript, engine):
    """Assert and mask the negotiated protocol version of an authorized SDK
    transcript (C76): the release echoes whatever the SDK asks for; Rust
    echoes it only if supported, else answers 2025-06-18. Either way the SDK
    must send the negotiated version on every later request."""
    negotiated = transcript["initialize"]["protocolVersion"]
    if engine == "rust":
        test.assertIn(negotiated, ("2025-06-18", "2025-03-26", "2024-11-05"))
    sent = {w["mcp-protocol-version"] for w in transcript["wire"]} - {None}
    test.assertLessEqual(sent, {negotiated}, transcript["wire"])
    transcript["initialize"]["protocolVersion"] = "<negotiated>"
    for w in transcript["wire"]:
        if w["mcp-protocol-version"] is not None:
            w["mcp-protocol-version"] = "<negotiated>"
    return transcript


def sdk_session(l, bearer, calls=None):
    """One official-SDK client session against l's CP (`calls`, default
    SDK_CALLS), run in the venv named by WITCHGRID_MCP_CLIENT_PYTHON;
    returns the normalized transcript."""
    plan = json.dumps({"bearer": bearer, "calls": SDK_CALLS if calls is None else calls})
    environment = {"HOME": str(l.root / "home"), "PATH": "/usr/bin:/bin", "LANG": "C", "TMPDIR": str(l.root)}
    done = subprocess.run([os.environ[MCP_CLIENT_ENV], "-I", str(MCP_CLIENT), f"http://127.0.0.1:{l.port}/mcp"],
                          input=plan, capture_output=True, text=True, env=environment, cwd=l.root / "cwd",
                          timeout=150, check=False)
    if done.returncode != 0:
        raise AssertionError(f"SDK client exited {done.returncode}: {done.stderr[-3000:]}")
    out = json.loads(done.stdout)
    for call in out.get("calls", []):
        for block in call.get("result", {}).get("content", []):
            try:
                parsed = json.loads(block["text"]) if block.get("text") else None
            except ValueError:
                parsed = {"<raw>": block["text"]}
            block["text"] = name_ports(l, scrub(l.normalize(parsed)))
    return l.normalize(out)


class McpSdkClient(Differential):
    """The official MCP Python SDK (streamable HTTP client) against both
    CPs. The release answers every POST with buffered application/json,
    sets no Mcp-Session-Id and refuses GET with 405; the SDK therefore never
    opens the GET stream or sends DELETE, which the wire log pins."""

    def setUp(self):
        python = os.environ.get(MCP_CLIENT_ENV, "")
        if not python:
            self.skipTest(f"set {MCP_CLIENT_ENV} to the python of a venv with the pinned `mcp` SDK installed")
        if not Path(python).is_absolute() or not Path(python).is_file():
            raise ValueError(f"{MCP_CLIENT_ENV} must be the absolute path of a python interpreter")

    def check_wire(self, transcript, authorized=True):
        wire = transcript["wire"]
        self.assertTrue(wire)
        self.assertEqual({w["method"] for w in wire}, {"POST"})
        self.assertTrue(all(w["response-mcp-session-id"] is None for w in wire))
        if authorized:
            self.assertNotIn("failure", transcript)
            self.assertIsNone(transcript["session_id"])

    def test_sdk_session_with_and_without_a_secret(self):
        def scenario(l, extra):
            a, b, _work, _sick, _profiles = layout_fleet(l)
            order_registrations(l, "a", "b")
            open_session = mask_negotiated(self, sdk_session(l, None), l.engine)
            self.check_wire(open_session)
            steps = [open_session, agent_logs(l, a.fake, b.fake)]
            refused = sdk_session(l, None, SDK_CALLS_C76)
            self.check_wire(refused)
            extra["c76"] = refused["calls"]
            l.stop()
            for fake in l.fakes:
                fake.close()
            l.fakes = []
            a, b, _work, _sick, _profiles = layout_fleet(l, {"Authorization": f"Bearer {SECRET}"}, WITCHGRID_SHARED_SECRET=SECRET)
            order_registrations(l, "a", "b")
            for bearer in (SECRET, None, "wrong"):
                session = sdk_session(l, bearer)
                if bearer == SECRET:
                    session = mask_negotiated(self, session, l.engine)
                self.check_wire(session, authorized=bearer == SECRET)
                if bearer != SECRET:
                    self.assertEqual(session["failure"], [{"type": "HTTPStatusError", "status": 401}])
                steps.append(session)
            steps.append(agent_logs(l, a.fake, b.fake))
            return steps
        _, extras = self.run_both(scenario)
        for call, release, rust in zip(SDK_CALLS_C76, extras["hemlock"]["c76"], extras["rust"]["c76"]):
            self.assertIn("result", release, (call, release))
            self.assertEqual(rust.get("error", {}).get("type"), "McpError", (call, rust))
            self.assertEqual(rust["error"]["code"], -32602, (call, rust))


PAGES = ("/", "/catalog", "/transfers", "/profiles", "/bench", "/utilities", "/deploy", "/settings",
         "/assets/styles.css", "/assets/dashboard.js", "/assets/logo.svg")
FRAGMENTS = ("/ui/nodes", "/ui/services", "/ui/layout", "/ui/profiles", "/ui/capabilities", "/ui/catalog",
             "/ui/bench", "/ui/transfers", "/ui/missing", "/ui/stats")
# The repo files the Rust CP serves. The release embeds the same files as of
# 3e6919c; C91 changed some of them since (C91_RELEASE_ASSETS).
ASSET_FILES = {"/": "dashboard/index.html", "/catalog": "dashboard/catalog.html",
               "/transfers": "dashboard/transfers.html", "/profiles": "dashboard/profiles.html",
               "/bench": "dashboard/bench.html", "/utilities": "dashboard/bench.html",
               "/deploy": "dashboard/deploy.html", "/settings": "dashboard/settings.html",
               "/assets/styles.css": "dashboard/styles.css", "/assets/dashboard.js": "dashboard/dashboard.js",
               "/assets/logo.svg": "assets/logo.svg"}
AGE = re.compile(r"\b\d+s ago\b")
HTML_TIMESTAMP = re.compile(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d")


def page_step(l, method, path, headers=None):
    """A static page: status, the headers a browser acts on, and the body's
    length and SHA-256 (bodies are compared whole, by digest)."""
    status, _, response_headers, data = request(l.port, method, path, None, headers)
    return {"request": f"{method} {path}", "status": status,
            "headers": {k: response_headers.get(k) for k in ("content-type", "cache-control", "www-authenticate")},
            "length": len(data), "sha256": hashlib.sha256(data).hexdigest()}


def html_step(l, path, headers=None):
    """A `/ui/*` fragment, compared as exact text. Normalized: CP/fake ports
    (to their names), the lab root, `YYYY-MM-DD HH:MM:SS` timestamps and
    the `<n>s ago` node ages (which tick between the two engines' runs);
    nothing else."""
    status, _, response_headers, data = request(l.port, "GET", path, None, headers)
    text = data.decode("utf-8", "replace").replace(str(l.root), "<root>")
    for port, name in l.names.items():
        text = re.sub(rf"\b{port}\b", f"<port:{name}>", text)
    text = AGE.sub("<n>s ago", HTML_TIMESTAMP.sub("<ts>", text))
    return {"request": f"GET {path}", "status": status,
            "headers": {k: response_headers.get(k) for k in ("content-type", "cache-control", "www-authenticate")},
            "body": text}


# Fixed release defect C91 (#61; rust-agent/DEVIATIONS.md, rust-cp/PARITY.md):
# the dashboard offers as targets only the nodes the CP accepts for the
# action; v0.9.7 offers every registered node. Spawn targets: an agent URL,
# state active, a heartbeat within the stale window (the planner's
# node_is_live). Pull/copy targets (/ui/catalog, /ui/missing, the HF pull and
# copy-to pickers): the same with draining allowed (hf::pull_target, C75).
# Of dashboard_fleet's nodes the release alone offers the stale `old` and the
# URL-less `bare` as pull targets, and those and the draining `cpu` as spawn
# targets; the rows still draw every holder.
C91_TARGET_FRAGMENTS = ("GET /ui/catalog", "GET /ui/missing")
C91_NOT_TARGETS = ("old", "bare")
C91_NOT_SPAWN_TARGETS = ("cpu", "old", "bare")
# GET /ui/targets (for the pickers; not a release route), dashboard_fleet.
C91_TARGETS = "GET /ui/targets"
C91_LIVE = {"pull": ["cpu", "dead", "gpu"], "spawn": ["dead", "gpu"]}


def c91_option(node):
    return f'<option value="{node}">{node}</option>'


def c91_drop_non_targets(case, release, rust):
    """Assert C91 #61 on one /ui/catalog or /ui/missing pair (the release
    offers each of C91_NOT_TARGETS, Rust none) and return the release's
    step with those options taken out, to compare with Rust's exactly."""
    label = (release["request"], "C91 #61")
    case.assertEqual(rust["request"], release["request"], label)
    case.assertEqual((release["status"], rust["status"]), (200, 200), label)
    body = release["body"]
    for node in C91_NOT_TARGETS:
        case.assertIn(c91_option(node), body, label)
        case.assertNotIn(c91_option(node), rust["body"], label)
        body = body.replace(c91_option(node), "")
    return dict(release, body=body)


def c91_adjust(case, hemlock, rust):
    """run_both `adjust` for dashboard_fleet scenarios: c91_drop_non_targets
    on every /ui/catalog and /ui/missing step (there must be both)."""
    case.assertEqual(len(hemlock), len(rust))
    out, seen = [], set()
    for release, ours in zip(hemlock, rust):
        if release.get("request") == C91_TARGETS:
            # The release has no such route; Rust lists the live nodes.
            case.assertEqual(release["status"], 404, C91_TARGETS)
            case.assertEqual(ours["status"], 200, C91_TARGETS)
            case.assertEqual(ours["headers"].get("content-type"), "application/json", C91_TARGETS)
            case.assertEqual({k: sorted(v) for k, v in ours["body"].items()}, C91_LIVE, C91_TARGETS)
            out.append(ours)
            continue
        if isinstance(release, dict) and release.get("request") in C91_TARGET_FRAGMENTS:
            seen.add(release["request"])
            release = c91_drop_non_targets(case, release, ours)
        out.append(release)
    case.assertEqual(seen, set(C91_TARGET_FRAGMENTS))
    return out


def dashboard_fleet(l, hostile=False):
    """Register a GPU node (two heartbeats, so sparklines have points), a
    CPU node, a node whose agent is down, a stale node and one without an
    agent URL; serve listings, capabilities and transfers from fakes; add
    bench rows and a profile whose model no node holds."""
    gpu, cpu, stale = l.fake("gpu-agent"), l.fake("cpu-agent"), l.fake("stale-agent")
    dead = available_port()
    l.names[dead] = "dead"
    odd = "<i>x</i>\"&'" if hostile else "plain"
    gpu_hw = {"gpus": [{"index": 0, "name": f"RTX {odd}", "total_mb": 24576, "free_mb": 4096,
                        "power_draw_w": 210.5, "temp_c": 71, "util_pct": 93},
                       {"index": 1, "name": "RTX B", "total_mb": 16384, "free_mb": 16000, "temp_c": 45}],
              "cpu_cores": "<b>8</b>" if hostile else 8, "cpu_temp_c": 55.5, "ram_total_mb": 64000,
              "ram_free_mb": 32000, "disks": [{"path": "/models", "role": "canonical", "total_mb": 100000, "free_mb": 2500},
                        {"path": "/scratch", "role": "scan", "total_mb": 50000, "free_mb": 40000}]}
    models = [catalog_entry("mahou", "/m/mahou.gguf", 7340, general_name=f"Mahou {odd}",
                            source_url="javascript:alert(1)" if hostile else "https://hf.co/flammen/mahou",
                            claimed_context=8192),
              catalog_entry("phoenix", "/m/phoenix.gguf", 4100.5)]
    body = register_body("gpu", gpu.url, agent_version="0.9.7", auto_restart=True,
                         runtime={"llama_server": {"version": "b4000", "build_hash": f"abc{odd}"}},
                         hardware=gpu_hw, models=models,
                         unmanaged_processes=[{"pid": 4242, "process_name": f"python {odd}", "vram_mb": 2048,
                                               "gpu_index": 0, "ports": [7860], "cmdline": f"python app.py {odd}",
                                               "owner_uid": 1000, "owner_name": "nb"}],
                         service_vram=[{"id": "svc1", "profile": "chat-mahou", "port": 18080, "state": "running",
                                        "vram_mb": {"0": 15000}, "vram_total_mb": 15000, "uptime_s": 500,
                                        "gpus": [0]},
                                       {"id": "svc2", "profile": "shared:grp", "port": 18081, "state": "starting",
                                        "vram_mb": {"0": 1000, "1": 600}, "vram_total_mb": 1600, "uptime_s": 9,
                                        "members": [{"profile": "a", "fp": "1"}, {"profile": "b", "fp": "2"}],
                                        "gpus": [0, 1]}],
                         gpu_usage=[{"index": 0, "used_mb": 20480}, {"index": 1, "used_mb": 384}],
                         local_services=[{"name": "riko-voice", "port": 18093, "health_path": "/healthz",
                                          "vram_mb": 2048, "description": f"voice {odd}"}])
    steps = [l.call("POST", "/register", body)]
    second = json.loads(json.dumps(body))
    second["hardware"]["gpus"][0]["free_mb"] = 3000
    second["hardware"]["gpus"][0]["temp_c"] = 73
    second["hardware"]["cpu_temp_c"] = 57
    steps.append(l.call("POST", "/register", second))
    steps.append(l.call("POST", "/register", register_body(
        "cpu", cpu.url, agent_version="0.9.5", auto_restart=False,
        hardware={"cpu_cores": 16, "ram_total_mb": 32000, "ram_free_mb": 1000},
        models=[catalog_entry("mahou", "/data/mahou.gguf", 7340, source_url=models[0]["source_url"])])))
    steps.append(l.call("POST", "/register", register_body(
        "dead", f"http://127.0.0.1:{dead}",
        hardware={"gpus": [{"index": 0, "name": "Dead", "total_mb": 8192, "free_mb": 8000}]})))
    steps.append(l.call("POST", "/register", register_body(
        "old", stale.url, agent_version="0.9.7",
        hardware={"gpus": [{"index": 0, "name": "Old", "total_mb": 8192, "free_mb": 100}]},
        models=[catalog_entry("relic", "/m/relic.gguf", 300)])))
    steps.append(l.call("POST", "/register", register_body("bare", None)))
    l.execute("update nodes set last_seen_at = datetime('now', '-200 seconds') where node_id = 'old'")
    l.execute("update nodes set state = 'draining' where node_id = 'cpu'")
    order_registrations(l, "gpu", "cpu", "dead", "old", "bare")
    gpu.set("/services", 200, [
        {"id": "svc1", "profile": "chat-mahou", "alive": True, "port": 18080, "pid": 999, "gpus": [0],
         "model_path": "/m/mahou.gguf", "started_at": "2026-12-20 10:00:00", "profile_version": 1,
         "restart_count": 2},
        {"id": "x');alert(1);//" if hostile else "svc3", "profile": "designer-cpu", "alive": False,
         "port": "1);alert(2);//" if hostile else 18082, "pid": None, "model_path": "/m/phoenix.gguf",
         "exit_code": 1},
    ])
    cpu.set("/services", 200, [])
    # Asked only where `old` is fresh (dashboard_browser.py's 900 s window).
    stale.set("/services", 200, [{"id": "never", "profile": "p", "alive": True, "port": 1,
                                  "model_path": "/m/relic.gguf"}])
    for fake in (gpu, cpu):
        fake.set("/capabilities", 200, {"llama-server": {
            "--ctx-size": {"short": "-c", "longs": ["--ctx-size"], "value": "N",
                           "description": f"size of the prompt context {odd}"},
            "--flash-attn": {"short": "-fa", "longs": ["--flash-attn"], "value": "[on|off|auto]",
                             "description": "flash attention"}}})
    gpu.set("/models/transfers", 200, [
        {"id": "t1", "alias": "mahou", "status": "downloading", "bytes_downloaded": 1048576,
         "bytes_total": 4194304, "source_kind": "peer", "source_url": f"http://10.0.0.2:8766/{odd}",
         "started_at": "2026-12-20 10:00:00"},
        {"id": "t2", "alias": "phoenix", "status": "error", "error": f"disk full {odd}" + "x" * 300,
         "bytes_downloaded": 0, "bytes_total": 0, "source_kind": "huggingface", "hf_repo": f"org/{odd}",
         "hf_file": "p.gguf", "started_at": "2026-12-20 09:00:00"},
        {"id": "t3", "alias": "relic", "status": "complete", "bytes_downloaded": 5242880, "bytes_total": 0,
         "source_kind": "other", "started_at": "2026-12-20 08:00:00"}])
    cpu.set("/models/transfers", 200, [])
    # The profiles fragment reads the legacy top-level context/kv_type/
    # default_port keys the seeded profiles carry.
    steps.append(l.call("POST", "/api/profiles", {"name": "ghost-chat", "profile": {
        "binary": "llama-server", "model_alias": "relic", "context": 4096, "kv_type": "q8_0",
        "default_port": 18200, "default_model": f"/m/{odd}.gguf"}}))
    steps.append(l.call("POST", "/api/profiles", {"name": f"nowhere-{'x' if hostile else 'y'}", "profile": {
        "binary": "llama-server", "model_alias": "unheld", "context": 2048, "kv_type": "f16",
        "default_port": 18201}}))
    with l.db() as db:
        db.executemany(
            "insert into bench_runs (id, node_id, profile_name, build_hash, prompt, n_predict, repetitions, "
            "ttft_ms_median, tok_per_sec_median, total_ms_median, tokens_predicted_median, output_excerpt, "
            "status, error, started_at, completed_at) values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            [("b1", "gpu", "chat-mahou", "abc", "hi", 128, 3, 41.5, 87.25, 1500.0, 128, "Hello", "complete",
              None, "2026-12-20 10:00:00", "2026-12-20 10:00:05"),
             ("b2", "gpu", "chat-mahou", None, "hi", 64, 1, None, None, None, None, None, "running", None,
              "2026-12-20 10:01:00", None),
             ("b3", "cpu", f"designer {odd}", "def", "p", 32, 2, None, None, None, None, None, "error",
              f"boom {odd}", "2026-12-20 09:59:00", "2026-12-20 09:59:01")])
        db.commit()
    return steps, (gpu, cpu, stale)


# Rows the fragments could touch. Samples are ordered by value, not by
# sampled_at: two heartbeats may or may not share a second.
FRAGMENT_ROWS = (
    ("services_cache", "select node_id, body from node_services_cache order by node_id"),
    ("samples", "select node_id, metric, series, value from node_samples order by node_id, metric, series, value"),
    ("nodes", "select node_id, state, agent_version, auto_restart from nodes order by node_id"),
    ("unmanaged", "select node_id, pid, process_name, gpu_index from node_unmanaged_procs order by node_id, pid"),
    ("profiles", "select name, version from profiles order by name"),
    ("bench", "select id, status from bench_runs order by id"),
)


# C87 #63: pages and assets requested with a query. The first two are the
# links the catalog and deploy pages build to the profile editor.
C87_PAGE_QUERIES = ("/profiles?prefill_alias=x",
                    "/profiles?prefill_alias=bartowski%2FMahou-GGUF&prefill_hf_repo=bartowski%2FMahou-GGUF"
                    "&prefill_hf_file=Mahou-Q4_K_M.gguf",
                    "/?x=1", "/catalog?", "/assets/styles.css?v=2")
C87_NOT_FOUND = b'{"error":"not found"}'


# Fixed release defects C91 (#61, #62; rust-agent/DEVIATIONS.md): the pages
# whose node pickers now fill from GET /ui/targets (live nodes only) and
# whose live panels refresh on a `wg-refresh` trigger the scripts fire.
# What v0.9.7 serves on each such route: (length, SHA-256), the repo files
# at 3e6919c (rust-cp/src/dashboard.rs pins the same digests).
C91_RELEASE_ASSETS = {
    "/": (14064, "807c1b89b25f95830613c16e92b34decff1c6440b55eedd64b3632ab0a99b461"),
    "/catalog": (35239, "790353b5f92d1615de6bf01b0dc989ce8949d5afbaf9cd447e9d9dce740b496a"),
    "/transfers": (2414, "c6e3c140e3c0624e06801177bf382d3643b53566726cd54e1f5fda1b1e15857d"),
    "/profiles": (19119, "0b32cf5eb1843b399999bc30455a99b36cb0a043e4b3fefb35d0f7f06adbb3ca"),
    "/bench": (8132, "fa226d23de0e028747d7559392ee9745f41b87ac7e6060cef8e4ed2b3e4393d6"),
    "/utilities": (8132, "fa226d23de0e028747d7559392ee9745f41b87ac7e6060cef8e4ed2b3e4393d6"),
    "/deploy": (11795, "896cab17e8fae5875c903dc0e9a576f63982fd36ce02b5ed25058a0f538d47ca"),
    "/assets/dashboard.js": (58671, "7be50e38db7c706f04d6bef9457abedda454f57a09ad188c8de8c03e96b86f19"),
}


def c91_release_page(path):
    """page_step of the release's answer on a page C91 changed: its own
    bytes, otherwise as Rust's (c87_page)."""
    length, digest = C91_RELEASE_ASSETS[path]
    return {**c87_page(path), "length": length, "sha256": digest}


def c87_release_page_404(path):
    """page_step of the release's 404 for a page with a query (C87 #63)."""
    return {"request": f"GET {path}", "status": 404,
            "headers": {"content-type": "application/json", "cache-control": None, "www-authenticate": None},
            "length": len(C87_NOT_FOUND), "sha256": hashlib.sha256(C87_NOT_FOUND).hexdigest()}


def c87_page(path):
    """page_step of Rust's answer for a page with a query (C87 #63): the
    page itself, exactly as without the query."""
    data = (CRATE.parent / ASSET_FILES[path.split("?", 1)[0]]).read_bytes()
    content_type = {"/assets/styles.css": "text/css; charset=utf-8",
                    "/assets/dashboard.js": "application/javascript; charset=utf-8",
                    "/assets/logo.svg": "image/svg+xml"}.get(path.split("?", 1)[0], "text/html; charset=utf-8")
    return {"request": f"GET {path}", "status": 200,
            "headers": {"content-type": content_type, "cache-control": "public, max-age=60",
                        "www-authenticate": None},
            "length": len(data), "sha256": hashlib.sha256(data).hexdigest()}


class DashboardPages(Differential):
    """Stage 2: the static dashboard pages and assets (`/`, `/catalog`, ...,
    `/assets/*`): bytes, content types, cache headers and auth tier."""

    def test_pages_and_assets_match_the_repo_files(self):
        repo = CRATE.parent
        for path, file in ASSET_FILES.items():
            with self.subTest(path=path):
                self.assertTrue((repo / file).is_file(), file)

        def scenario(l, extra):
            steps = []
            for env in ({}, {"WITCHGRID_SHARED_SECRET": SECRET},
                        {"WITCHGRID_SHARED_SECRET": SECRET, "WITCHGRID_AUTH_PROTECT_READ": "1"}):
                l.start(**env)
                for path in PAGES:
                    steps.append(page_step(l, "GET", path))
                    if path in C91_RELEASE_ASSETS:
                        mark_split(extra, steps, "C91 #61 #62", release={"value": c91_release_page(path)},
                                   rust={"value": c87_page(path)})
                steps.append(page_step(l, "GET", "/", {"Authorization": "Bearer wrong"}))
                mark_split(extra, steps, "C91 #61 #62", release={"value": c91_release_page("/")},
                           rust={"value": c87_page("/")})
                for method, path in (("POST", "/"), ("GET", "/index.html"), ("GET", "/assets/nope.css"),
                                     ("GET", "/assets/"), ("GET", "/catalog/"), ("DELETE", "/assets/logo.svg"),
                                     ("GET", "/ui/nope"), ("GET", "/nope?prefill_alias=x"),
                                     ("GET", "/profiles/?prefill_alias=x"), ("POST", "/profiles?prefill_alias=x"),
                                     ("GET", "/api/profiles?x=1")):
                    steps.append(l.call(method, path))
                # C87 #63: the release answers a page with a query 404 (its
                # page routes match the raw target), so the profile
                # editor's prefill links are dead; Rust serves the page.
                for path in C87_PAGE_QUERIES:
                    steps.append(page_step(l, "GET", path))
                    mark_split(extra, steps, "C87 #63", release={"value": c87_release_page_404(path)},
                               rust={"value": c87_page(path)})
                l.stop()
            return steps
        transcripts, _ = self.run_split(scenario)
        repo = CRATE.parent
        for step in transcripts["rust"]:
            path = step["request"].split(" ", 1)[1].split("?", 1)[0]
            if "sha256" in step and step["status"] == 200:
                self.assertEqual(step["sha256"], hashlib.sha256((repo / ASSET_FILES[path]).read_bytes()).hexdigest())

class UiFragments(Differential):
    """Stage 2: the `/ui/*` HTML fragments: exact HTML, escaping, empty and
    error states, stale and unreachable nodes, auth tiers."""

    def test_fragments_empty_and_auth_tiers(self):
        bearer = {"Authorization": f"Bearer {SECRET}"}

        def scenario(l, _):
            steps = []
            for env in ({}, {"WITCHGRID_SHARED_SECRET": SECRET},
                        {"WITCHGRID_SHARED_SECRET": SECRET, "WITCHGRID_AUTH_PROTECT_READ": "1"}):
                l.start(**env)
                for path in FRAGMENTS:
                    steps.append(html_step(l, path))
                for path in ("/ui/stats", "/ui/nodes"):
                    steps.append(html_step(l, path, bearer))
                    steps.append(html_step(l, path, {"Authorization": "Bearer wrong"}))
                l.stop()
            return steps
        self.run_both(scenario)

    def test_fragments_for_a_realistic_fleet(self):
        def scenario(l, _):
            l.start()
            steps, fakes = dashboard_fleet(l)
            steps.append(tables(l, *FRAGMENT_ROWS))
            for path in FRAGMENTS:
                steps.append(html_step(l, path))
            steps.append(l.call("GET", "/ui/targets"))
            # The fragments only read, except the /services listing cache
            # that /ui/services refreshes (as GET /services does).
            steps.append(tables(l, *FRAGMENT_ROWS))
            # A node whose agent stops answering drops out of the listings.
            fakes[0].set("/services", 500, {"error": "down"})
            fakes[0].set("/models/transfers", 200, "not json")
            fakes[0].set("/capabilities", 200, [1])
            for path in ("/ui/nodes", "/ui/services", "/ui/stats", "/ui/transfers", "/ui/capabilities"):
                steps.append(html_step(l, path))
            steps.append(tables(l, *FRAGMENT_ROWS))
            steps.append(agent_logs(l, *fakes))
            return steps
        self.run_both(scenario, adjust=c91_adjust)

    def test_fragment_edge_values_and_release_errors(self):
        """Edge values, and fixed release defects (rust-cp/PARITY.md "Fixed
        release defects"; each marked step names its rust-agent/
        DEVIATIONS.md row): where one malformed agent or profile value makes
        the release answer 500 for a fleet-wide fragment, Rust renders it
        with placeholders. `/ui/profiles` with intent-only profiles (C55);
        `/ui/nodes` with a GPU without `name`, a disk without `role` or a
        service without `port` (C56); `/ui/services` with a service without
        `port`/`model_path` and non-list listings (C57); a null `profile`
        no longer drops the node's services from its card (C58);
        `/ui/transfers` with a transfer without `status` and sizes (C59).
        Every other step must match the release."""
        dash = '<span class="empty">—</span>'
        edge_card = 'data-detail-key="node-edge"'

        def scenario(l, extra):
            l.start()
            agent = l.fake("agent")
            steps = []
            hw = {"gpus": [{"index": 0, "name": "A", "total_mb": 1000, "free_mb": 2000, "temp_c": 95,
                            "power_draw_w": 0},
                           {"index": 1, "name": "", "total_mb": 0, "free_mb": 0}],
                  "ram_total_mb": 0, "disks": []}
            steps.append(l.call("POST", "/register", register_body(
                "edge", agent.url, hardware=hw, agent_version=None,
                service_vram=[{"id": "z", "profile": "p", "port": 1, "vram_mb": {"0": 0}},
                              {"id": "big", "profile": "q", "port": 2, "vram_mb": {"0": 5000}}],
                gpu_usage=[{"index": 0, "used_mb": 100}])))
            agent.set("/services", 200, [{"id": "s", "profile": "never-defined", "alive": True, "port": 3},
                                         {"id": "s2", "profile": "chat-mahou", "alive": True}])
            agent.set("/models/transfers", 200, [{"id": "t"}, {}])
            fixed = {
                "/ui/nodes": ("C56", [edge_card, '<code class="proc-port">:3</code>',
                                      '<code class="proc-port">—</code>', "<code>s2…</code>"]),
                "/ui/services": ("C57", ["<td><strong>never-defined</strong></td>",
                                         f"<td><strong>chat-mahou</strong></td><td>edge</td><td>"
                                         f'<span class="meta">—</span></td><td>{dash}</td>']),
                "/ui/transfers": ("C59", [f"<td><strong>edge</strong></td><td>?</td><td>{dash}</td><td>{dash}</td>"]),
            }
            for path in FRAGMENTS:
                steps.append(html_step(l, path))
                if path in fixed:
                    defect, contains = fixed[path]
                    mark_fixed(extra, steps, defect, contains=contains)
            # Listings the release drops whole from the node cards (a null
            # profile) or renders from (non-list bodies).
            null_row = f"<td><strong>{dash}</strong></td><td>edge</td>"
            for listing in ([{"id": "n", "alive": True}], {"k": {"id": "o", "profile": "chat-mahou"}}, "x", 5):
                agent.set("/services", 200, listing)
                for path in ("/ui/nodes", "/ui/services", "/ui/stats"):
                    steps.append(html_step(l, path))
                    if path == "/ui/nodes" and isinstance(listing, list):
                        mark_fixed(extra, steps, "C58", release=200, release_lacks=["proc-item"],
                                   contains=[edge_card, f'<strong class="proc-name">{dash}</strong>',
                                             "<code>n…</code>"])
                    elif path == "/ui/nodes" and isinstance(listing, dict):
                        mark_fixed(extra, steps, "C56", contains=[
                            edge_card, '<strong class="proc-name">chat-mahou</strong>',
                            '<code class="proc-port">—</code>', "<code>o…</code>"])
                    elif path == "/ui/services" and isinstance(listing, list):
                        mark_fixed(extra, steps, "C57", contains=[null_row, '<td class="id">n…</td>'])
                    elif path == "/ui/services":
                        # Not a list: a warning line for the node, as for an
                        # unreachable agent, with its last good listing.
                        mark_fixed(extra, steps, "C57", contains=[
                            '<p class="warn">No answer from edge;', null_row, '<td class="id">n…</td>'])
            # Profile shapes the profiles fragment reads.
            for name, profile, cells in (
                    ("no-ctx", {"binary": "llama-server", "intent": {}},
                     f"<td>{dash}</td><td>{dash}</td><td>{dash}</td>"),
                    ("sd", {"binary": "sd-server", "default_port": 7861},
                     f"<td>{dash}</td><td>{dash}</td><td><code>7861</code></td>"),
                    ("pinned", {"binary": "llama-server", "intent": {"context": 1024},
                                "pin": {"node_id": "edge", "gpus": [0, 1], "port": 18300}},
                     f"<td><code>1024</code></td><td>{dash}</td><td>{dash}</td>")):
                steps.append(l.call("POST", "/api/profiles", {"name": name, "profile": profile}))
                steps.append(html_step(l, "/ui/profiles"))
                mark_fixed(extra, steps, "C55", contains=[
                    f"<strong>{name}</strong> <span class=\"meta\">v1</span></td>{cells}",
                    "<strong>chat-mahou</strong>", "<td><code>131072</code></td><td><code>q4_0</code></td>"])
            l.execute("insert into bench_runs (id, node_id, profile_name, prompt, n_predict, repetitions, status, "
                      "started_at) values ('e', 'edge', 'p', 'x', 1, 1, 'queued', '2026-12-20 00:00:00')")
            steps.append(html_step(l, "/ui/bench"))
            # Hardware the release's node cards cannot render (a GPU without
            # a name, a disk without a role): 500 for the whole fleet.
            for node, hardware, shown in (
                    ("noname", {"gpus": [{"index": 0, "total_mb": 1, "free_mb": 1}]},
                     'GPU 0 <span class="meta"></span>'),
                    ("norole", {"disks": [{"path": "/", "total_mb": 1, "free_mb": 1}]},
                     '<span class="badge badge-scan">scan</span> <code class="meta">/</code>')):
                steps.append(l.call("POST", "/register", register_body(node, None, hardware=hardware)))
                steps.append(html_step(l, "/ui/nodes"))
                mark_fixed(extra, steps, "C56", contains=[f'data-detail-key="node-{node}"', shown, edge_card])
                steps.append(html_step(l, "/ui/stats"))
                l.execute("delete from nodes where node_id = ?", (node,))
            steps.append(agent_logs(l, agent))
            return steps
        self.run_fixed(scenario)

    def test_stats_and_nodes_survive_bad_gpu_numbers_and_unparsable_hardware(self):
        """Fixed release defects (rust-cp/PARITY.md "Fixed release
        defects"): a stored GPU entry without usable `free_mb`/`total_mb`
        (missing, null or not a number), or a `gpus` that cannot be
        iterated, makes the release's `/ui/stats` 500; Rust counts the GPU
        and leaves it out of the VRAM sums (C62). An unparsable stored
        hardware report makes the release's `/ui/nodes` and `/ui/stats` 500;
        Rust draws that node without hardware data (C64). Every other step
        must match the release."""
        def tile(label, value):
            return f'<p class="stat-label">{label}</p><p class="stat-value">{value}</p>'
        vram = tile("VRAM free", '1000 MB<span class="unit">33%</span>')

        def scenario(l, extra):
            l.start()
            steps = []
            for node, hardware in (
                    ("good", {"ram_free_mb": 7,
                              "gpus": [{"index": 0, "name": "RTX", "total_mb": 3000, "free_mb": 1000}]}),
                    ("odd", {"gpus": [{"index": 0, "name": "B", "total_mb": 10, "free_mb": 5}]})):
                steps.append(l.call("POST", "/register", register_body(node, None, hardware=hardware)))
            order_registrations(l, "good", "odd")
            # Well-formed: both GPUs summed, equal between the engines.
            steps.append(html_step(l, "/ui/stats"))
            for hardware, gpus in (
                    ('{"gpus":[{"index":0,"total_mb":10}]}', 2),
                    ('{"gpus":[{"index":0,"free_mb":10}]}', 2),
                    ('{"gpus":[{"index":0,"free_mb":null,"total_mb":null}]}', 2),
                    ('{"gpus":[{"index":0,"free_mb":true,"total_mb":10}]}', 2),
                    ('{"gpus":[{"index":0,"free_mb":"5","total_mb":"10"}]}', 2),
                    ('{"gpus":[{"index":0,"free_mb":[1],"total_mb":10}]}', 2),
                    ('{"gpus":[{"index":0,"total_mb":10},{"index":1,"free_mb":{},"total_mb":5}]}', 3),
                    ('{"gpus":7}', 1)):
                l.execute("update nodes set hardware_json = ? where node_id = 'odd'", (hardware,))
                steps.append(html_step(l, "/ui/stats"))
                mark_fixed(extra, steps, "C62", contains=[tile("GPUs", gpus), vram,
                                                          tile("nodes live", '0<span class="unit">/ 2</span>')])
            l.execute("update nodes set hardware_json = 'not json' where node_id = 'odd'")
            steps.append(html_step(l, "/ui/nodes"))
            mark_fixed(extra, steps, "C64", lacks=["unreadable report", "GPU 0 <span class=\"meta\">B</span>"],
                       contains=['data-detail-key="node-odd"', "odd-host", 'data-detail-key="node-good"',
                                 'GPU 0 <span class="meta">RTX</span>'])
            steps.append(html_step(l, "/ui/stats"))
            mark_fixed(extra, steps, "C64", contains=[tile("GPUs", 1), vram])
            # Back to a parsable report: equal again.
            l.execute("update nodes set hardware_json = '{}' where node_id = 'odd'")
            steps += [html_step(l, "/ui/nodes"), html_step(l, "/ui/stats")]
            return steps
        self.run_fixed(scenario)

    def test_hostile_agent_strings(self):
        """Agent-reported strings the release interpolates unsafely. The
        Rust CP escapes them (PARITY.md "Observed differences"); both
        renderings are asserted, then everything else must match exactly."""
        def scenario(l, _):
            l.start()
            steps, fakes = dashboard_fleet(l, hostile=True)
            for path in FRAGMENTS:
                steps.append(html_step(l, path))
            steps.append(agent_logs(l, *fakes))
            return steps
        self.run_hostile(scenario, HOSTILE_RENDERINGS, adjust=c91_adjust)

    def test_hostile_numeric_and_operator_slots(self):
        """Strings in slots the release prints raw because it expects
        numbers (GPU index, pid, port, shared member port, profile context
        and default_port): markup in v0.9.7, escaped text in Rust."""
        def scenario(l, _):
            l.start()
            agent = l.fake("agent")
            steps = [l.call("POST", "/register", register_body(
                "h", agent.url, agent_version="0.9.7",
                hardware={"gpus": [{"index": "<i>g0</i>", "name": "G", "total_mb": 24000, "free_mb": 12000}]},
                unmanaged_processes=[{"pid": "1);alert(3);//", "process_name": "python", "vram_mb": 100,
                                      "gpu_index": 0, "ports": [], "cmdline": "python x.py", "owner_uid": 7,
                                      "owner_name": "nb"}],
                service_vram=[{"id": "v", "profile": "chat-mahou", "port": "<b>18080</b>",
                               "vram_mb": {"<i>g0</i>": 5000}, "state": "running"}],
                gpu_usage=[{"index": "<i>g0</i>", "used_mb": 12000}],
                models=[catalog_entry("q'x.v1", "/m/q.gguf", 100)]))]
            # A second live node without the model, so the catalog row offers
            # a pull (C91 #61: Rust offers only live nodes as targets).
            agent2 = l.fake("agent2")
            agent2.set("/services", 200, [])
            steps.append(l.call("POST", "/register", register_body("h2", agent2.url)))
            order_registrations(l, "h", "h2")
            agent.set("/services", 200, [
                {"id": "svc-h", "profile": "chat-mahou", "alive": True, "port": 18080, "pid": "<b>77</b>",
                 "device": "gpu", "gpus": ["<i>1</i>"], "model_path": "/m/x.gguf",
                 "shared": {"role": "server", "members": [{"profile": "a", "port": "<b>18090</b>"}],
                            "adapters": ["a.gguf"], "slots": 2, "ctx_per_slot": 4096}}])
            steps.append(l.call("POST", "/api/profiles", {"name": "odd-shape", "profile": {
                "binary": "llama-server", "context": "<img src=x onerror=alert(4)>", "kv_type": "f16",
                "default_port": "<b>18300</b>"}}))
            # A model alias with a quote, fetchable from HuggingFace.
            steps.append(l.call("POST", "/api/profiles", {"name": "quoted-alias", "profile": {
                "binary": "llama-server", "model_alias": "m'x.v2", "context": 2048, "kv_type": "f16",
                "default_port": 18301, "hf_source": {"repo": "org/r", "file": "f.gguf"}}}))
            for path in ("/ui/nodes", "/ui/services", "/ui/layout", "/ui/profiles", "/ui/catalog", "/ui/missing"):
                steps.append(html_step(l, path))
            steps.append(agent_logs(l, agent))
            return steps
        self.run_hostile(scenario, HOSTILE_SLOT_RENDERINGS)

    def run_hostile(self, scenario, renderings, adjust=None):
        """Run `scenario` on both engines. Every step must match exactly once
        each (v0.9.7, Rust) pair in `renderings` is substituted back into
        the Rust body; every pair must occur, the unsafe form only in the
        release's body. `adjust`: as for run_both, applied first."""
        transcripts = {}
        for engine in ENGINES:
            with lab(engine) as instance:
                transcripts[engine] = scenario(instance, {})
        for index, step in enumerate(transcripts["rust"]):
            print(json.dumps({"scenario": self.id().rsplit(".", 1)[-1], "step": index, "rust": step,
                              "hemlock": transcripts["hemlock"][index]}, sort_keys=True), flush=True)
        self.assertEqual(len(transcripts["rust"]), len(transcripts["hemlock"]))
        if adjust is not None:
            transcripts["hemlock"] = adjust(self, transcripts["hemlock"], transcripts["rust"])
        seen = set()
        for index, (release, rust) in enumerate(zip(transcripts["hemlock"], transcripts["rust"])):
            if not step_differences([release], [rust]):
                continue
            if isinstance(rust, Step) or not isinstance(rust.get("body"), str):
                # Only html_step fragments carry renderings; anything else
                # must match semantically.
                assert_steps(self, [release], [rust], f"step {index}")
            body = rust["body"]
            for index, (unsafe, safe) in enumerate(renderings):
                if safe in body:
                    self.assertIn(unsafe, release["body"], rust["request"])
                    self.assertNotIn(unsafe, body, rust["request"])
                    body = body.replace(safe, unsafe)
                    seen.add(index)
            self.assertEqual(dict(rust, body=body), release)
        self.assertEqual(seen, set(range(len(renderings))))
        # Independently of the release: no injected tag, javascript: link or
        # unquoted payload survives in any Rust fragment.
        for rust in transcripts["rust"]:
            if isinstance(rust, dict) and isinstance(rust.get("body"), str):
                self.assertNotRegex(rust["body"], r"<(i|b|img)[ >]|javascript:|[,(]1\);alert", rust["request"])


# (v0.9.7 rendering, Rust rendering) of strings in slots the release prints
# raw because it expects numbers (PARITY.md "Observed differences").
HOSTILE_SLOT_RENDERINGS = [
    # Heartbeat GPU index: node card and layout bars.
    ('<span class="hw-name">GPU <i>g0</i> ', '<span class="hw-name">GPU &lt;i&gt;g0&lt;/i&gt; '),
    ('<div class="layout-label">GPU <i>g0</i><span', '<div class="layout-label">GPU &lt;i&gt;g0&lt;/i&gt;<span'),
    ('aria-label="GPU <i>g0</i> 12000', 'aria-label="GPU &lt;i&gt;g0&lt;/i&gt; 12000'),
    # Agent listing: GPU ids of a service, its pid, a shared member's port.
    ('badge-state-active">GPU <i>1</i></span>', 'badge-state-active">GPU &lt;i&gt;1&lt;/i&gt;</span>'),
    ('<span class="dk">pid</span><code><b>77</b></code>',
     '<span class="dk">pid</span><code>&lt;b&gt;77&lt;/b&gt;</code>'),
    ('a:<b>18090</b></div>', 'a:&lt;b&gt;18090&lt;/b&gt;</div>'),
    # Heartbeat unmanaged pid, written into onclick JavaScript as code.
    ("killUnmanaged('h',1);alert(3);//)", "killUnmanaged('h','1);alert(3);//')"),
    # Operator profile fields the profiles table prints raw.
    ('<code><img src=x onerror=alert(4)></code>', '<code>&lt;img src=x onerror=alert(4)&gt;</code>'),
    ('<code><b>18300</b></code>', '<code>&lt;b&gt;18300&lt;/b&gt;</code>'),
    # A quote in an agent catalog alias / a profile model_alias ends the
    # onclick JavaScript string of the pull controls.
    ("getElementById('tgt-q&#39;x-v1')", "getElementById('tgt-q\\&#39;x-v1')"),
    ("{alias:'q&#39;x.v1',", "{alias:'q\\&#39;x.v1',"),
    ("getElementById('miss-m&#39;x-v2')", "getElementById('miss-m\\&#39;x-v2')"),
    ("{alias:'m&#39;x.v2',", "{alias:'m\\&#39;x.v2',"),
]


# (v0.9.7 rendering, Rust rendering) of agent-reported strings the release
# interpolates unescaped into markup or JavaScript (PARITY.md "Observed
# differences"). Every pair must occur; everything else must match exactly.
HOSTILE_RENDERINGS = [
    # A string in a numeric slot (cpu_cores) is markup in the release.
    ('<span class="hw-fill"><b>8</b> cores', '<span class="hw-fill">&lt;b&gt;8&lt;/b&gt; cores'),
    # A quote in a service id ends the onclick JavaScript string.
    ("('x&#39;);alert(1);//'", "('x\\&#39;);alert(1);//'"),
    # A non-numeric port is written into onclick JavaScript as code.
    ("'127.0.0.1',1);alert(2);//,'llama-server')", "'127.0.0.1','1);alert(2);//','llama-server')"),
    # Any source_url scheme becomes a link.
    ('<td><a href="javascript:alert(1)" target="_blank">link</a></td><td><div class="distribute-row">'
     '<select id="tgt-mahou">',
     '<td><span class="empty">—</span></td><td><div class="distribute-row"><select id="tgt-mahou">'),
]

# ── persistence, rollback and CP-only swaps ──────────────────────────
#
# Engine A writes a database through its API, stops (or is killed), and
# engine B boots on a byte copy. Every read and the full table dump must
# equal what A itself shows on another copy ("A→B" == "A→A"). Fake agents
# and workloads keep running across the hand-off.

# Nodes stay fresh across the stages (a stage can take a minute), and
# heartbeats count as measurements after 10 s of uptime.
PERSIST_ENV = {"WITCHGRID_STALE_NODE_SECONDS": "86400", "WITCHGRID_MEASURE_MIN_UPTIME_S": "10"}
DB_FILES = ("witchgrid.db", "witchgrid.db-wal", "witchgrid.db-shm")
# Rows a CP must carry over byte for byte (timestamps included) when it
# only boots and serves reads. bench_runs (the reaper) and
# node_services_cache (refreshed by fan-out reads) are compared normalized.
PRESERVED = ("nodes", "node_models", "node_samples", "node_unmanaged_procs", "profiles", "profile_aliases",
             "cp_settings", "hf_card_cache", "profile_vram", "layout_runs")
AGENT_WRITES = {("POST", "/services"), ("POST", "/services/stop"), ("POST", "/unmanaged/kill"),
                ("POST", "/models/pull"), ("POST", "/models/delete")}
LEGACY = json.loads((CRATE / "tests/legacy_schemas.json").read_text())


def dump_db(data_dir, scratch, files=DB_FILES):
    """sqlite_master, columns and every row (rowid order) of a CP database,
    read from a private copy so sqlite's close-time checkpoint never changes
    the files under test."""
    scratch.mkdir(mode=0o700)
    try:
        for name in files:
            if (data_dir / name).exists():
                shutil.copy2(data_dir / name, scratch / name)
        with contextlib.closing(sqlite3.connect(scratch / "witchgrid.db")) as db:
            master = [list(r) for r in db.execute(
                "select type, name, tbl_name, sql from sqlite_master order by rowid")]
            out = {"master": master, "journal_mode": db.execute("pragma journal_mode").fetchone()[0],
                   "integrity": db.execute("pragma integrity_check").fetchone()[0], "columns": {}, "rows": {}}
            for kind, name, _, _ in master:
                if kind == "table":
                    out["columns"][name] = [list(r) for r in db.execute(f'pragma table_info("{name}")')]
                    out["rows"][name] = [list(r) for r in db.execute(f'select * from "{name}" order by rowid')]
        return out
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


class Chain:
    """Labs handing one database along: each boots an engine on a byte copy
    of an earlier lab's files under its own private root. Fakes belong to
    whichever lab created them; the port names are shared."""

    def __init__(self, root):
        self.root = root
        self.labs = []
        self.names = {}
        self.dumps = 0

    def lab(self, name, engine, source=None, files=DB_FILES):
        root = self.root / name
        root.mkdir(mode=0o700)
        instance = Lab(root, engine)
        instance.names = self.names
        self.labs.append(instance)
        if source is not None:
            for file in files:
                if (source.root / "data" / file).exists():
                    shutil.copy2(source.root / "data" / file, root / "data" / file)
        return instance

    def dump(self, l, files=DB_FILES):
        self.dumps += 1
        return dump_db(l.root / "data", self.root / f"dump-{self.dumps}", files)

    def close(self):
        for instance in reversed(self.labs):
            with contextlib.suppress(Exception):
                instance.close()


@contextlib.contextmanager
def chain():
    with tempfile.TemporaryDirectory(prefix="witchgrid-cp-persist-", dir="/tmp") as directory:
        c = Chain(Path(directory))
        try:
            yield c
        except Exception:
            for instance in c.labs:
                if instance.log is not None and instance.log.exists():
                    print(f"--- {instance.root.name} ({instance.engine}) log ---\n"
                          f"{instance.log.read_text(errors='replace')[-3000:]}", flush=True)
            raise
        finally:
            c.close()


class LoopbackCurl(FakeCurl):
    """FakeCurl that hands loopback URLs to the real /usr/bin/curl: the
    release's agent fan-out (`cp_get_fast`) and agent POSTs shell out to
    curl, and they must reach the fake agents on 127.0.0.1 while HF
    fetches stay fake. Only fake answers are logged."""

    def __init__(self, l):
        super().__init__(l)
        script = self.dir / "curl"
        script.write_text(FAKE_CURL.replace(
            "args = sys.argv[1:]\n",
            "args = sys.argv[1:]\n"
            "import os\n"
            "if args and args[-1].startswith('http://127.0.0.1:'):\n"
            "    os.execv('/usr/bin/curl', ['curl'] + args)\n", 1))
        if "os.execv" not in script.read_text():
            raise AssertionError("loopback pass-through missing from the fake curl")


def agent_traffic(l, fakes, marks):
    """Requests each fake received since `marks` (normalized)."""
    return {f.name: l.normalize(f.log()[m:]) for f, m in zip(fakes, marks)}


def writes_in(traffic):
    return [(name, e["method"], e["path"]) for name, log in traffic.items() for e in log
            if (e["method"], e["path"]) in AGENT_WRITES]


def boot_quietly(l, fakes, **env):
    """Start `l` and return what the fakes received while it booted (plus a
    1.5 s settle): a CP-only restart must not call the agents."""
    marks = [len(f.log()) for f in fakes]
    l.start(**env)
    time.sleep(1.5)
    return agent_traffic(l, fakes, marks)


class Comparing(unittest.TestCase):
    maxDiff = None

    def same(self, label, got, want):
        """Semantically equal transcripts (assert_steps, `want` as the
        expected side); on a mismatch each differing step is printed."""
        assert_steps(self, want, got, label)

    def same_dump(self, label, l, got, want):
        self.assertEqual(got["integrity"], "ok", label)
        self.assertEqual(want["integrity"], "ok", label)
        for key in ("master", "columns", "journal_mode"):
            self.assertEqual(got[key], want[key], f"{label}: {key}")
        for table in want["rows"]:
            self.same(f"{label}: rows of {table}", l.normalize(got["rows"][table]),
                      l.normalize(want["rows"][table]))


def wait_bench_status(l, bench_id, status, limit=30):
    def reached():
        with l.db() as db:
            row = db.execute("select status from bench_runs where id = ?", (bench_id,)).fetchone()
        return row is not None and row[0] == status
    deadline(reached, limit=limit)


def persist_populate(l):
    """Write every kind of persistent CP state through `l`'s API: nodes
    (hardware, samples, catalog, runtime, local and unmanaged processes,
    measured VRAM, operator state), profiles with version bumps, pins and a
    delete, an edited seeded profile, aliases, settings, HF cards, a finished
    layout apply (pins, startup_s) and a finished bench. Then leave two
    bench runs `running`, one `spawning` and a layout apply mid-run, and
    stop. In-flight bench rows started 11 minutes earlier than recorded
    except `bslow2`, as if the CP had been down that long."""
    curl = LoopbackCurl(l)
    a, b, work, sick, profiles = layout_fleet(l, PATH=curl.path, **PERSIST_ENV)
    curl.routes(HfDiscovery.routes(None))
    steps = []
    hw = {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 16500, "power_draw_w": 70, "temp_c": 40},
                   {"index": 1, "total_mb": 24000, "free_mb": 23600}], "ram_free_mb": 9000, "cpu_temp_c": 50}
    svram = [{"id": "a-chat-1", "profile": "chat", "port": work["chat"].port, "state": "running", "gpus": [0],
              "vram_mb": {"0": 7000}, "vram_total_mb": 7000, "uptime_s": 100,
              "profile_fp": fingerprint(profiles["chat"])}]
    steps.append(l.call("POST", "/register", register_body(
        "a", a.url, hardware=hw, models=[catalog_entry("m7", "/models/m7.gguf", 5000)], service_vram=svram,
        gpu_usage=[{"index": 0, "total_mb": 24000, "used_mb": 7500, "services_mb": 7000, "other_mb": 500}],
        agent_version="0.9.7", auto_restart=True, runtime={"llama_server": {"build_hash": 7}},
        local_services=[{"name": "v", "port": 9}],
        unmanaged_processes=[{"pid": 4242, "process_name": "jupyter", "vram_mb": 300, "gpu_index": 0,
                              "owner_uid": 1000, "owner_name": "u", "ports": [8888], "cmdline": "jupyter lab"}])))
    steps.append(l.call("POST", "/register", register_body("c", None, hardware={})))
    steps.append(l.call("PATCH", "/api/nodes/c", {"state": "disabled"}))
    extra = {"binary": "llama-server", "intent": {"context": 2048}, "model_alias": "m7", "vram_mb": 100}
    for method, path, body in (
        ("POST", "/api/profiles", {"name": "extra", "profile": extra}),
        ("PUT", "/api/profiles/extra", dict(extra, description="v2")),
        ("PUT", "/api/profiles/extra", dict(extra, description="v3")),
        ("POST", "/api/profiles", {"name": "pinned", "profile": {
            "binary": "llama-server", "pin": {"node_id": "b", "gpus": [0], "port": 18080}, "vram_mb": 0}}),
        ("POST", "/api/profiles", {"name": "gone", "profile": {}}),
        ("DELETE", "/api/profiles/gone", None),
        ("PUT", "/api/profiles/chat-mahou", {"binary": "llama-server", "intent": {"context": 2048},
                                             "context": 2048, "kv_type": "f16", "model_alias": "edited"}),
        ("PUT", "/api/profile-aliases", {"alias_name": "lily", "target_profile": "chat"}),
        ("PUT", "/api/profile-aliases", {"alias_name": "rose", "target_profile": "embed"}),
        ("PUT", "/api/profile-aliases", {"alias_name": "tmp", "target_profile": "img"}),
        ("PUT", "/api/profile-aliases", {"alias_name": "lily", "target_profile": "img"}),
        ("DELETE", "/api/profile-aliases/tmp", None),
        ("PUT", "/api/settings", {"db_backup_keep": "5", "hf_trusted_authors": "x,y"}),
        ("POST", "/api/hf/card", {"repo": "o/n"}),
        ("POST", "/api/hf/card", {"repo": "o/m"}),
    ):
        steps.append(l.call(method, path, body))
    target = [entry("chat", "a", [1]), entry("embed", "b", [0])]
    steps.append(layout_call(l, "POST", "/api/layout/apply",
                             {"desired": target, "confirm": True, "health_timeout_s": 5, "wait_s": 60}))
    # Bench: one finished run, two left running, one left spawning.
    bench = l.fake("bench")
    quick, slow, never = workload(l, "w-bench"), workload(l, "w-slow"), workload(l, "w-never")
    quick.ready_in(0)
    slow.ready_in(0)
    never.ready_in(None)
    quick.act = json_act(200, b'{"content":"hi","tokens_predicted":10,"timings":{"prompt_ms":12,'
                              b'"predicted_ms":500}}')
    release = threading.Event()

    def hang(_w, conn):
        release.wait(120)
    slow.act = hang
    bench.set("/services", 200, [], method="GET")
    bench.answer("/port_check", lambda _b: (200, {"available": True}))
    bench.answer("/services", lambda text: (201, {"id": f"svc-{json.loads(text)['port']}",
                                                  "port": json.loads(text)["port"]}), method="POST")
    bench.set("/services/stop", 200, {"ok": True})
    steps.append(l.call("POST", "/register", register_body(
        "bn", bench.url, hardware={"gpus": [{"index": 0, "free_mb": 20000, "total_mb": 24000}]},
        runtime={"llama_server": {"build_hash": 7}}, models=[catalog_entry("m7", "/m/m7.gguf", 5000)])))
    base = {"binary": "llama-server", "intent": {"gpu_layers": 99}, "context": 4096, "kv_type": "f16",
            "model_alias": "m7"}
    for name, w in (("bquick", quick), ("bslow", slow), ("bslow2", slow), ("bnever", never)):
        steps.append(l.call("POST", "/api/profiles", {"name": name, "profile": dict(base, default_port=w.port)}))
    ids = {}
    for name, status in (("bquick", "complete"), ("bslow", "running"), ("bslow2", "running"),
                         ("bnever", "spawning")):
        r = l.call("POST", "/api/bench", {"target_node": "bn", "profile_name": name, "prompt": "p",
                                          "n_predict": 4, "repetitions": 2})
        steps.append(scrub_bench(r))
        ids[name] = r["body"]["bench_id"]
        wait_bench_status(l, ids[name], status)
    # A layout apply waiting (up to 120 s) for a service that never answers.
    steps.append(l.call("POST", "/api/profiles", {"name": "hang", "profile": {
        "binary": "llama-server", "model_alias": "m7", "vram_mb": 1000, "default_port": sick.port}}))
    marks = len(a.fake.log())
    steps.append(layout_call(l, "POST", "/api/layout/apply", {
        "desired": target + [entry("hang", "a", [0])], "confirm": True, "health_timeout_s": 120, "wait_s": 0,
        "pin": False}))
    try:
        deadline(lambda: any(e["method"] == "POST" and e["path"] == "/services"
                             and (e["body"] or {}).get("profile_name") == "hang" for e in a.fake.log()[marks:]))
    except AssertionError as exc:
        raise AssertionError(f"the hanging apply never spawned: {json.dumps(run_rows(l)[-1])[:3000]}") from exc
    time.sleep(1)
    l.stop()
    release.set()
    l.execute("update bench_runs set started_at = datetime(started_at, '-11 minutes') "
              "where status in ('running', 'spawning') and id != ?", (ids["bslow2"],))
    with l.db() as db:
        runs = [r[0] for r in db.execute("select id from layout_runs order by rowid")]
        states = dict(db.execute("select profile_name, status from bench_runs"))
    assert [r for r in runs], runs
    assert states == {"bquick": "complete", "bslow": "running", "bslow2": "running", "bnever": "spawning"}, states
    return {"curl": curl, "fakes": [a.fake, b.fake, bench], "runs": runs, "bench": ids, "steps": steps,
            "workloads": {"chat": work["chat"], "embed": work["embed"]}}


def persist_reads(l, ctx, *, writes=False):
    """Boot `l` on its copy, read every persistent surface, optionally write
    more state, and stop. The fakes' traffic during boot and reads is part
    of the transcript."""
    argv_before = len(ctx["curl"].argv())
    boot = boot_quietly(l, ctx["fakes"], PATH=ctx["curl"].path, **PERSIST_ENV)
    marks = [len(f.log()) for f in ctx["fakes"]]
    steps = [{"agent_requests_at_boot": boot}]
    for path in ("/nodes", "/api/profiles", "/api/profiles/chat", "/api/profiles/extra", "/api/profiles/pinned",
                 "/api/profiles/chat-mahou", "/api/profiles/gone", "/api/profile-aliases", "/api/settings",
                 "/api/config", "/resolve/lily", "/resolve/rose", "/api/layout/runs/", "/api/catalog",
                 "/api/capabilities", "/api/transfers", "/services", "/api/state", "/api/layout"):
        steps.append(l.call("GET", path))
    for run_id in ctx["runs"]:
        steps.append(l.call("GET", f"/api/layout/runs/{run_id}"))
    steps.append(l.call("GET", "/api/bench"))
    for name, bench_id in sorted(ctx["bench"].items()):
        steps.append(l.call("GET", f"/api/bench/{bench_id}"))
    steps.append(tables(l, BENCH_ROWS))
    steps.append({"runs": run_rows(l)})
    steps.append(l.call("POST", "/api/layout/plan", {"desired": [entry("chat", "a", [1]),
                                                                 entry("embed", "b", [0])]}))
    steps.append(l.call("POST", "/api/placement_preview", {"profile_name": "chat"}))
    # A card younger than 14 days comes from the cache, without curl.
    steps.append(l.call("POST", "/api/hf/card", {"repo": "o/n"}))
    steps.append({"curl_calls": len(ctx["curl"].argv()) - argv_before})
    # Whether the apply left running at shutdown still holds the layout
    # lock is busy_probe's (C68), on a copy: a run it starts would change
    # this database.
    # Inference reaches the running workload through the new CP.
    steps.append(l.call("GET", "/v1/llama/chat/health"))
    steps.append(l.call("GET", "/v1/llama/lily/health"))
    if writes:
        steps += [
            l.call("POST", "/register", register_body("c", None, hardware={"ram_free_mb": 5})),
            l.call("PATCH", "/api/nodes/c", {"state": "active"}),
            l.call("PATCH", "/api/nodes/b", {"state": "draining"}),
            l.call("PUT", "/api/profiles/extra", {"binary": "llama-server", "vram_mb": 200}),
            l.call("POST", "/api/profiles", {"name": "added", "profile": {"binary": "piper"}}),
            l.call("DELETE", "/api/profiles/pinned"),
            l.call("PUT", "/api/profile-aliases", {"alias_name": "lily", "target_profile": "added"}),
            l.call("DELETE", "/api/profile-aliases/rose"),
            l.call("PUT", "/api/settings", {"db_backup_keep": "7"}),
            l.call("POST", "/api/hf/card", {"repo": "o/f"}),
        ]
    traffic = agent_traffic(l, ctx["fakes"], marks)
    steps.append({"agent_requests_during_reads": traffic})
    l.stop()
    return steps, traffic


def busy_probe(c, l, ctx):
    """Boot a throwaway copy of `l`'s database and try an apply: 409 while
    a run is still `running` there (v0.9.7 never finishes one orphaned by a
    restart), else a new run, waited for. Returns the apply's Step."""
    probe = c.lab(f"{l.root.name}-busy-probe", l.engine, l)
    boot_quietly(probe, ctx["fakes"], PATH=ctx["curl"].path, **PERSIST_ENV)
    step = probe.call("POST", "/api/layout/apply", {"desired": [], "confirm": True, "wait_s": 0})
    if step["status"] in (200, 202):
        wait_for_run(probe, step["body"]["run_id"])
    probe.stop()
    return step


# C68: what the Rust CP writes, at startup, into a layout run left running.
INTERRUPTED = {"ok": False, "error": "interrupted by a CP restart"}


# C72: what the Rust CP writes, at startup, into a bench run left queued,
# spawning or running; and what v0.9.7's own reaper writes into a running
# row older than ten minutes (the only kind it takes).
BENCH_INTERRUPTED = "interrupted by a CP restart"
RELEASE_REAPED = "crashed mid-run during CP restart"


def unreap(test, label, release, steps=(), dumps=()):
    """Fixed release defect C72 (issue #68 stale rows; rust-cp/PARITY.md
    "Fixed release defects"): the Rust CP finishes, at startup, every bench
    run left `queued`, `spawning` or `running` (`error`, BENCH_INTERRUPTED,
    completed_at set); v0.9.7 reaps only `running` rows older than ten
    minutes. `release` maps each such run's id to what v0.9.7 leaves it as,
    `(status, error, completed_at is set)`. For transcripts and dumps that
    went through such a startup, assert every place one of those rows shows
    up (bench rows in any step, as objects carrying id/status/error, and the
    dumps' bench_runs) holds exactly the swept values, then put the
    release's values back, in place, so everything else is compared with
    the release as before. Each id must show up in each dump, and in the
    steps when steps are given."""
    test.assertTrue(release, label)
    seen = set()

    def restore(run_id, status, error, completed):
        test.assertEqual((status, error), ("error", BENCH_INTERRUPTED), (label, run_id))
        test.assertIsNotNone(completed, (label, run_id))
        want_status, want_error, want_completed = release[run_id]
        return want_status, want_error, completed if want_completed else None

    def walk(value):
        if isinstance(value, list):
            for item in value:
                walk(item)
        elif isinstance(value, dict) or isinstance(value, Step):
            if value.get("id") in release and {"status", "error", "completed_at"} <= set(value.keys()):
                value["status"], value["error"], value["completed_at"] = restore(
                    value["id"], value["status"], value["error"], value["completed_at"])
                seen.add(value["id"])
            for key in list(value.keys()):
                walk(value[key])
    for step in steps:
        walk(step)
    if steps:
        test.assertEqual(seen, set(release), label)
    for dump in dumps:
        names = [c[1] for c in dump["columns"]["bench_runs"]]
        at = {name: names.index(name) for name in ("id", "status", "error", "completed_at")}
        found = set()
        for row in dump["rows"]["bench_runs"]:
            if row[at["id"]] in release:
                row[at["status"]], row[at["error"]], row[at["completed_at"]] = restore(
                    row[at["id"]], row[at["status"]], row[at["error"]], row[at["completed_at"]])
                found.add(row[at["id"]])
        test.assertEqual(found, set(release), label)


def running_run_ids(dump):
    """Ids of the `layout_runs` rows still `running` in a dump."""
    names = [c[1] for c in dump["columns"]["layout_runs"]]
    return [dict(zip(names, r))["id"] for r in dump["rows"]["layout_runs"]
            if dict(zip(names, r))["status"] == "running"]


def uncached_card(test, label, rust_dump, release_dump, repo="o/f"):
    """Fixed release defect C74 (issue #51; rust-cp/PARITY.md "Fixed
    release defects"): a card built from a failed HF fetch (persist_reads'
    write of o/f: metadata curl exit 7) is cached by v0.9.7 for 14 days and
    not written by Rust. Assert the release dump holds that row (the empty
    card) and the Rust dump does not, and return a copy of the release dump
    without it, so the rest is compared as before."""
    cards = release_dump["rows"]["hf_card_cache"]
    release_rows = [r for r in cards if r[0] == repo]
    test.assertEqual(len(release_rows), 1, (label, cards))
    test.assertEqual(json.loads(release_rows[0][1]), hf_empty_card(repo), label)
    test.assertEqual([r for r in rust_dump["rows"]["hf_card_cache"] if r[0] == repo], [], label)
    out = copy.deepcopy(release_dump)
    out["rows"]["hf_card_cache"] = [r for r in cards if r[0] != repo]
    return out


# Each CP's answer to persist_reads' `POST /api/placement_preview`
# {"profile_name": "chat"} (alias m7, est 7048 MB). C89 (#70, rust-cp/
# PARITY.md): unpinned catalog placement takes the first node that fits,
# Rust by first registration then node_id, v0.9.7 by node_models rowid.
# The fixture registers `a`, then `b`, then re-registers `a` (its catalog
# row re-inserted after b's); `bn` comes last in both orders. So Rust picks
# `a`, on GPU 1 (23600 MiB free vs GPU 0's 16500), and v0.9.7 picks `b`,
# whose one GPU (11700 MiB free) fits 7048 MB.
PREVIEW_BY_ENGINE = {
    "rust": {"cpu_only": False, "est_mb": 7048, "free_mb_on_picked_gpus": 23600, "gpu_indices": [1],
             "model_path": "/models/m7.gguf", "node_id": "a", "ok": True},
    "hemlock": {"cpu_only": False, "est_mb": 7048, "free_mb_on_picked_gpus": 11700, "gpu_indices": [0],
                "model_path": "/srv/m7.gguf", "node_id": "b", "ok": True},
}


def own_placement(test, label, engine, steps):
    """C89: assert the one `POST /api/placement_preview` step in a
    persist_reads transcript `steps` read by `engine` is exactly that
    engine's pick (PREVIEW_BY_ENGINE), then put the release's pick in its
    place, in place, so the rest of the step and the transcript are still
    compared with the release byte for byte. For transcripts compared
    across engines only; same-engine pairs are compared as they are."""
    previews = [s for s in steps if isinstance(s, dict) and s.get("request") == "POST /api/placement_preview"]
    test.assertEqual(len(previews), 1, (label, engine, previews))
    step = previews[0]
    test.assertEqual(step["status"], 200, (label, engine, step))
    test.assertEqual(step["body"], PREVIEW_BY_ENGINE[engine], (label, engine, step))
    step["body"] = copy.deepcopy(PREVIEW_BY_ENGINE["hemlock"])


def unsweep(test, label, ids, steps=(), dumps=()):
    """Fixed release defect C68 (issue #48; rust-cp/PARITY.md "Fixed
    release defects"): the Rust CP finishes, at startup, every layout run
    left `running` (`failed`, finished, result INTERRUPTED, log and plan
    kept); v0.9.7 leaves them `running`. For transcripts and dumps that
    went through such a startup (a Rust boot, or a release boot on a
    database Rust swept), assert every place run `ids` shows up holds
    exactly the swept values, then put the release's unswept values back,
    in place, so everything else is compared with the release as before.
    Each id must show up in each dump and in each transcript's run list."""
    ids = set(ids)
    test.assertTrue(ids, label)
    seen = {}

    def mark(where, run_id):
        seen.setdefault(where, set()).add(run_id)
    for step in steps:
        if not isinstance(step, dict):
            continue
        request = step.get("request")
        if request == "GET /api/layout/runs/":
            for entry in step["body"]:
                if entry["run_id"] in ids:
                    test.assertEqual(entry["status"], "failed", (label, entry))
                    test.assertIsNotNone(entry["finished_at"], (label, entry))
                    entry["status"], entry["finished_at"] = "running", None
                    mark("list", entry["run_id"])
        elif isinstance(request, str) and request.startswith("GET /api/layout/runs/") \
                and request[len("GET /api/layout/runs/"):] in ids:
            body = step["body"]
            test.assertEqual(step["status"], 200, (label, step))
            test.assertEqual(body["status"], "failed", (label, body))
            test.assertIsNotNone(body["finished_at"], (label, body))
            test.assertEqual(body.pop("result"), INTERRUPTED, (label, body))
            body["status"], body["finished_at"] = "running", None
            mark("get", body["run_id"])
        elif "runs" in step and request is None:
            # run_rows scrubs ids: the swept rows are the ones holding the
            # result only the sweep writes, one per id.
            swept = [row for row in step["runs"] if row["result_json"] == INTERRUPTED]
            test.assertEqual(len(swept), len(ids), (label, step["runs"]))
            for row in swept:
                test.assertEqual(row["status"], "failed", (label, row))
                test.assertTrue(row["finished"], (label, row))
                row["status"], row["finished"], row["result_json"] = "running", False, None
    for where, got in seen.items():
        test.assertEqual(got, ids, (label, where))
    if steps:
        test.assertIn("list", seen, label)
    for dump in dumps:
        names = [c[1] for c in dump["columns"]["layout_runs"]]
        at = {name: names.index(name) for name in ("id", "status", "result_json", "finished_at")}
        found = set()
        for row in dump["rows"]["layout_runs"]:
            if row[at["id"]] in ids:
                test.assertEqual(row[at["status"]], "failed", (label, row))
                test.assertEqual(json.loads(row[at["result_json"]]), INTERRUPTED, (label, row))
                test.assertIsNotNone(row[at["finished_at"]], (label, row))
                row[at["status"]], row[at["result_json"]], row[at["finished_at"]] = "running", None, None
                found.add(row[at["id"]])
        test.assertEqual(found, ids, label)


class Handoff(Comparing):
    """CP persistence and rollback: a database populated by one engine,
    with work in flight at shutdown, opened by the other. The work in
    flight is the one difference: Rust finishes the layout run (C68, see
    `unsweep`) and the bench runs (C72, see `unreap`) at startup; the
    release leaves the run `running`, and of the bench runs reaps only the
    one running for over ten minutes."""

    def boot_both(self, c, source, ctx, engines, **options):
        out = {}
        for engine in engines:
            l = c.lab(f"{source.root.name}-{engine}", engine, source)
            steps, traffic = persist_reads(l, ctx, **options)
            dump = c.dump(l)
            out[engine] = (l, steps, traffic, dump, busy_probe(c, l, ctx))
        return out

    def check_pair(self, label, source_dump, other, same):
        """`other` (A→B) against `same` (A→A): reads, the dump, and the
        preserved tables byte for byte against the source."""
        l = other[0]
        print(json.dumps({"pair": label, "reads": [(s.get("request"), s.get("status")) if "request" in s
                                                   else sorted(s)[0] for s in other[1]],
                          "rows": {t: len(r) for t, r in other[3]["rows"].items()}}), flush=True)
        if other[0].engine != same[0].engine:
            # C89: each reader's placement preview follows its own rule.
            for result in (other, same):
                own_placement(self, label, result[0].engine, result[1])
        self.same(f"{label} reads", other[1], same[1])
        self.same_dump(f"{label} dump", l, other[3], same[3])
        for result in (other, same):
            self.assertEqual(result[1][0], {"agent_requests_at_boot": {f: [] for f in result[1][0][
                "agent_requests_at_boot"]}}, label)
            self.assertEqual(writes_in(result[2]), [], label)
            if source_dump is not None:
                for table in PRESERVED:
                    self.assertEqual(result[3]["rows"][table], source_dump["rows"][table],
                                     f"{label}: {result[0].engine} changed {table}")
            self.assertEqual(result[3]["journal_mode"], "wal", label)

    def check_pending(self, label, result, swept):
        """What every engine does with the work in flight at shutdown.
        `swept`: the layout run in flight was finished at startup (C68)."""
        bench = next(s for s in result[1] if isinstance(s, dict) and "bench_runs" in s)["bench_runs"]
        by_name = {r["profile_name"]: (r["status"], r["error"], r["completed_at"] is not None) for r in bench}
        if swept:
            # C72: every row left in flight is finished at a Rust startup.
            self.assertEqual(by_name, {
                "bquick": ("complete", None, True),
                "bslow": ("error", BENCH_INTERRUPTED, True),
                "bslow2": ("error", BENCH_INTERRUPTED, True),
                "bnever": ("error", BENCH_INTERRUPTED, True),
            }, label)
        else:
            self.assertEqual(by_name, {
                "bquick": ("complete", None, True),
                # running for 11 minutes: reaped at boot.
                "bslow": ("error", RELEASE_REAPED, True),
                # v0.9.7: running, but younger than 10 minutes: left alone.
                "bslow2": ("running", None, False),
                # v0.9.7: spawning is never reaped, however old.
                "bnever": ("spawning", None, False),
            }, label)
        busy = result[4]
        if swept:
            # C68: nothing is running any more, so the next apply goes ahead.
            self.assertIn(busy["status"], (200, 202), (label, busy))
            self.assertIsInstance(busy["body"]["run_id"], str, (label, busy))
        else:
            # v0.9.7: the run left running at shutdown holds the layout
            # lock (for two hours).
            self.assertEqual(busy["status"], 409, (label, busy))
            self.assertEqual(busy["body"]["error"], "a layout apply is already running", (label, busy))

    def unsweep_result(self, label, ids, result, ctx):
        unsweep(self, label, ids, result[1], [result[3]])
        bench = ctx["bench"]
        unreap(self, label, {bench["bslow"]: ("error", RELEASE_REAPED, True),
                             bench["bslow2"]: ("running", None, False),
                             bench["bnever"]: ("spawning", None, False)}, result[1], [result[3]])

    def handoff(self, first, second):
        with chain() as c:
            source = c.lab("populate", first)
            ctx = persist_populate(source)
            source_dump = c.dump(source)
            result = self.boot_both(c, source, ctx, (second, first))
        label = f"{first}->{second} vs {first}->{first}"
        # The run in flight at shutdown, in the source: left running there
        # by both engines (the sweep is at startup).
        in_flight = running_run_ids(source_dump)
        self.assertEqual(len(in_flight), 1, in_flight)
        for engine in (second, first):
            self.check_pending(f"{label} ({engine})", result[engine], swept=engine == "rust")
        self.unsweep_result(f"{label} (rust)", in_flight, result["rust"], ctx)
        self.check_pair(label, source_dump, result[second], result[first])

    def test_hemlock_db_opens_in_rust(self):
        self.handoff("hemlock", "rust")

    def test_rust_db_opens_in_hemlock(self):
        self.handoff("rust", "hemlock")

    def test_hemlock_rust_hemlock_round_trip(self):
        """Upgrade to Rust, keep writing, roll back to the release: the
        release then sees exactly what it would have after writing the same
        things itself (hemlock→rust→hemlock == hemlock→hemlock→hemlock)."""
        with chain() as c:
            source = c.lab("populate", "hemlock")
            ctx = persist_populate(source)
            in_flight = running_run_ids(c.dump(source))
            self.assertEqual(len(in_flight), 1, in_flight)
            middle = self.boot_both(c, source, ctx, ("rust", "hemlock"), writes=True)
            self.check_pending("hemlock->rust (with writes)", middle["rust"], swept=True)
            self.check_pending("hemlock->hemlock (with writes)", middle["hemlock"], swept=False)
            # Compared on copies: the middle dumps are compared again below.
            rust_middle = (middle["rust"][0], middle["rust"][1], None, copy.deepcopy(middle["rust"][3]))
            self.unsweep_result("hemlock->rust (with writes)", in_flight, rust_middle, ctx)
            # C89: each reader's placement preview follows its own rule (on
            # copies, like the sweep).
            hemlock_middle_steps = copy.deepcopy(middle["hemlock"][1])
            own_placement(self, "hemlock->rust (with writes)", "rust", rust_middle[1])
            own_placement(self, "hemlock->hemlock (with writes)", "hemlock", hemlock_middle_steps)
            self.same("hemlock->rust vs hemlock->hemlock (with writes)", rust_middle[1], hemlock_middle_steps)
            # C74: the o/f card written through Rust (a failed fetch) has no row.
            self.same_dump("middle dump", middle["rust"][0], rust_middle[3],
                           uncached_card(self, "middle dump", rust_middle[3], middle["hemlock"][3]))
            final = {}
            for engine in ("rust", "hemlock"):
                back = c.lab(f"back-from-{engine}", "hemlock", middle[engine][0])
                steps, traffic = persist_reads(back, ctx)
                final[engine] = (back, steps, traffic, c.dump(back), busy_probe(c, back, ctx))
        # Rollback after Rust swept the run (C68): the release reads the
        # finished row as Rust left it, and is not blocked by it.
        self.check_pending("hemlock->rust->hemlock", final["rust"], swept=True)
        self.check_pending("hemlock->hemlock->hemlock", final["hemlock"], swept=False)
        self.unsweep_result("hemlock->rust->hemlock", in_flight, final["rust"], ctx)
        # C74: nor after the rollback; the release reads the rest as its own.
        release_final = final["hemlock"][:3] + (
            uncached_card(self, "final dump", final["rust"][3], final["hemlock"][3]),) + final["hemlock"][4:]
        self.check_pair("hemlock->rust->hemlock vs hemlock->hemlock->hemlock", None, final["rust"],
                        release_final)
        # What was written under Rust is there after the rollback.
        listing = next(s for s in final["rust"][1] if s.get("request") == "GET /api/profiles")
        self.assertIn('"added"', json.dumps(listing["body"]))
        self.assertNotIn('"pinned"', json.dumps(listing["body"]))


def small_fleet(l):
    """One fake agent listing a running `x` on a healthy workload."""
    agent = l.fake("agent")
    w = healthy_workload(l, "w-x")
    agent.set("/services", 200, [{"id": "s1", "profile": "x", "alive": True, "state": "running", "port": w.port,
                                  "gpus": [0]}], method="GET")
    return agent


def small_writes(l, agent):
    """Synchronous writes of each kind, no background work."""
    hw = {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000}], "ram_free_mb": 9000}
    steps = [l.call("POST", "/register", register_body(
        "n1", agent.url, hardware=hw, agent_version="0.9.7", models=[catalog_entry("m7", "/m/m7.gguf", 5000)],
        runtime={"llama_server": {"build_hash": 3}}))]
    steps.append(l.call("POST", "/register", register_body("n2", None, hardware={})))
    for method, path, body in (
        ("PATCH", "/api/nodes/n2", {"state": "draining"}),
        ("POST", "/api/profiles", {"name": "x", "profile": {"binary": "llama-server", "model_alias": "m7",
                                                            "vram_mb": 10}}),
        ("PUT", "/api/profiles/x", {"binary": "llama-server", "model_alias": "m7", "vram_mb": 20,
                                    "pin": {"node_id": "n1", "gpus": [0]}}),
        ("PUT", "/api/profiles/chat-mahou", {"binary": "llama-server", "model_alias": "m7"}),
        ("PUT", "/api/profile-aliases", {"alias_name": "lily", "target_profile": "x"}),
        ("PUT", "/api/settings", {"db_backup_keep": "4", "hf_trusted_authors": "q"}),
        # The last write: the WAL test checks it is only in the WAL.
        ("POST", "/api/profiles", {"name": "last", "profile": {"binary": "piper"}}),
    ):
        steps.append(l.call(method, path, body))
    return steps


SMALL_READS = ("/nodes", "/api/profiles", "/api/profiles/x", "/api/profiles/last", "/api/profiles/chat-mahou",
               "/api/profile-aliases", "/api/settings", "/api/config", "/resolve/lily", "/resolve/x", "/services",
               "/api/catalog", "/api/state", "/api/bench", "/api/layout/runs/", "/api/layout",
               "/v1/llama/x/health")


def small_reads(l, fakes, paths=SMALL_READS):
    boot = boot_quietly(l, fakes, **PERSIST_ENV)
    marks = [len(f.log()) for f in fakes]
    steps = [{"agent_requests_at_boot": boot}] + [l.call("GET", path) for path in paths]
    steps.append(l.call("POST", "/api/layout/plan", {"desired": []}))
    traffic = agent_traffic(l, fakes, marks)
    steps.append({"agent_requests_during_reads": traffic})
    l.stop()
    return steps, traffic


class Recovered(Comparing):
    def check_recovered(self, label, results, other, same):
        self.same(f"{label} reads", results[other][1], results[same][1])
        self.same_dump(f"{label} dump", results[other][0], results[other][3], results[same][3])
        for engine in (other, same):
            boot = results[engine][1][0]["agent_requests_at_boot"]
            self.assertEqual(boot, {name: [] for name in boot}, label)
            self.assertEqual(writes_in(results[engine][2]), [], label)
            self.assertEqual(results[engine][3]["journal_mode"], "wal", label)
            names = [r[0] for r in results[engine][3]["rows"]["profiles"]]
            self.assertIn("last", names, f"{label}: {engine} lost the last write")


class WalRecovery(Recovered):
    """The CP is SIGKILLed right after its writes, leaving -wal and -shm;
    the other engine opens the three files and replays the WAL."""

    def check(self, first, second):
        with chain() as c:
            source = c.lab("killed", first)
            agent = small_fleet(source)
            source.start(**PERSIST_ENV)
            small_writes(source, agent)
            source.proc.kill()
            source.proc.wait(timeout=10)
            source.proc = None
            data = source.root / "data"
            sizes = {name: (data / name).stat().st_size for name in DB_FILES if (data / name).exists()}
            main_only = c.dump(source, files=("witchgrid.db",))
            results = {}
            for engine in (second, first):
                l = c.lab(f"recover-{engine}", engine, source)
                steps, traffic = small_reads(l, [agent])
                results[engine] = (l, steps, traffic, c.dump(l))
        self.assertGreater(sizes.get("witchgrid.db-wal", 0), 0, sizes)
        self.assertIn("witchgrid.db-shm", sizes)
        # Without the WAL the last write is lost, so the replay is what counts.
        self.assertNotIn("last", [r[0] for r in main_only["rows"].get("profiles", [])])
        self.check_recovered(f"killed {first}: {first}->{second} vs {first}->{first}", results, second, first)

    def test_killed_hemlock_wal_replays_in_rust(self):
        self.check("hemlock", "rust")

    def test_killed_rust_wal_replays_in_hemlock(self):
        self.check("rust", "hemlock")


BACKUP_STAMP = re.compile(r"^witchgrid\.db\.bak\.\d{13}$")


class BackupRestore(Recovered):
    """A backup written by one engine's backup loop (one-minute interval, as
    in `Backup`) restored as the primary database of the other."""

    def check(self, first, second):
        with chain() as c:
            source = c.lab("backup", first)
            agent = small_fleet(source)
            source.start(**PERSIST_ENV)
            small_writes(source, agent)
            source.call("PUT", "/api/settings", {"db_backup_interval_min": "1", "db_backup_keep": "2",
                                                 "db_backup_dir": "./bk"})
            # As in `Backup`: restart so the loop's first pass is a minute
            # out (10 s on Rust, C87 #69).
            source.stop()
            bk = source.root / "cwd/bk"
            bk.mkdir()
            source.start(**PERSIST_ENV)

            def made():
                return bk.is_dir() and sorted(n for n in os.listdir(bk) if BACKUP_STAMP.match(n))
            backups = deadline(made, limit=100)
            time.sleep(2)
            source.stop()
            backup = bk / backups[0]
            results = {}
            for engine in (second, first):
                l = c.lab(f"restore-{engine}", engine)
                shutil.copy2(backup, l.root / "data/witchgrid.db")
                steps, traffic = small_reads(l, [agent])
                results[engine] = (l, steps, traffic, c.dump(l))
        self.check_recovered(f"{first} backup: restored in {second} vs {first}", results, second, first)

    def test_hemlock_backup_restores_in_rust(self):
        self.check("hemlock", "rust")

    def test_rust_backup_restores_in_hemlock(self):
        self.check("rust", "hemlock")


def legacy_variants():
    schemas = dict(LEGACY["schemas"])
    # Between v0.9.5 and v0.9.6 profile_vram briefly existed without est_mb
    # (v0.9.6+ keep an `add column est_mb` migration for it).
    schemas["v0.9.6-pre-est_mb"] = [
        s.replace("est_mb real,", "") for s in schemas["v0.9.6"] if s != "alter table profile_vram add column est_mb real"]
    return schemas


def legacy_rows(agent_url, now):
    old = "2025-01-02 03:04:05"
    return {
        "nodes": [
            {"node_id": "old", "hostname": "old-host", "role": "worker", "agent_url": agent_url,
             "hardware_json": json.dumps({"gpus": [{"index": 0, "name": "RTX", "total_mb": 24000, "free_mb": 20000}]}),
             "registered_at": old, "last_seen_at": now, "state": "draining",
             "runtime_json": json.dumps({"llama_server": {"build_hash": 5}}), "auto_restart": 1,
             "agent_version": "0.9.5", "local_services_json": json.dumps([{"name": "v", "port": 9}]),
             "service_vram_json": "[]", "gpu_usage_json": "[]"},
            {"node_id": "gone", "hostname": "gone-host", "role": "worker", "hardware_json": "{}", "agent_url": None,
             "registered_at": "2025-01-01 00:00:00", "last_seen_at": "2025-01-01 00:00:00"},
        ],
        "node_models": [{"node_id": "old", "alias": "m7", "path": "/m/m7.gguf", "size_mb": 5000,
                         "architecture": "llama", "n_layers": 32, "n_heads": 32, "n_kv_heads": 8,
                         "embedding_length": 4096, "claimed_context": 8192, "general_name": "M7",
                         "source_url": "https://huggingface.co/o/n"}],
        "node_samples": [{"node_id": "old", "metric": "gpu_free_mb", "series": "0", "value": 20000, "sampled_at": now},
                         {"node_id": "old", "metric": "ram_free_mb", "series": None, "value": 9000, "sampled_at": now}],
        "node_unmanaged_procs": [{"node_id": "old", "pid": 77, "process_name": "jupyter", "vram_mb": 300,
                                  "gpu_index": 0, "owner_uid": 1000, "owner_name": "u", "ports": "[8888]",
                                  "cmdline": "jupyter lab", "observed_at": now}],
        "bench_runs": [
            {"id": "00000000000000A1", "node_id": "old", "profile_name": "legacy-chat", "build_hash": "5",
             "prompt": "p", "n_predict": 8, "repetitions": 2, "ttft_ms_median": 12.5, "tok_per_sec_median": 20.0,
             "total_ms_median": 400.0, "tokens_predicted_median": 8, "output_excerpt": "hi", "status": "complete",
             "error": None, "started_at": old, "completed_at": old},
            {"id": "00000000000000A2", "node_id": "old", "profile_name": "legacy-chat", "prompt": "p",
             "n_predict": 8, "repetitions": 1, "status": "running", "started_at": old},
            {"id": "00000000000000A3", "node_id": "old", "profile_name": "legacy-chat", "prompt": "p",
             "n_predict": 8, "repetitions": 1, "status": "queued", "started_at": old},
        ],
        "profiles": [
            {"name": "legacy-chat", "profile_json": json.dumps({"binary": "llama-server", "intent": {"context": 4096},
                                                                "model_alias": "m7", "default_port": 18080}),
             "version": 3, "created_at": old, "updated_at": "2025-02-03 04:05:06"},
            {"name": "chat-mahou", "profile_json": json.dumps({"binary": "llama-server", "model_alias": "old"}),
             "version": 4, "created_at": old, "updated_at": old},
        ],
        "profile_aliases": [{"alias_name": "lily", "target_profile": "legacy-chat", "created_at": old,
                             "updated_at": old}],
        "cp_settings": [{"key": "db_backup_keep", "value": "3", "updated_at": old}],
        "hf_card_cache": [{"repo": "o/n", "card_json": json.dumps({"id": "o/n", "summary": "cached"}),
                           "fetched_at": old}],
        "profile_vram": [{"key": "legacy-chat", "fp": "abc", "node_id": "old", "gpus_json": "[0]",
                          "vram_json": json.dumps({"0": 6000}), "total_mb": 6000, "startup_s": 12.5, "est_mb": 5500.0,
                          "measured_at": old}],
        "node_services_cache": [{"node_id": "old", "fetched_at": old, "body": json.dumps(
            [{"id": "s0", "profile": "legacy-chat", "port": 18080, "alive": True}])}],
        "layout_runs": [
            {"id": "0123456789abcdef", "status": "done", "request_json": json.dumps({"desired": []}),
             "plan_json": json.dumps({"ok": True, "noop": True}), "log_json": "[]",
             "result_json": json.dumps({"ok": True}), "started_at": old, "finished_at": old},
            {"id": "fedcba9876543210", "status": "running", "request_json": json.dumps({"desired": []}),
             "started_at": old},
        ],
    }


def synthesize_legacy(path, ddl, rows):
    """Run a release's init_db DDL (alters that find their column already
    there fail harmlessly, as in the release) and insert rows into whatever
    columns that schema has."""
    with contextlib.closing(sqlite3.connect(path)) as db:
        for statement in ddl:
            try:
                db.execute(statement)
            except sqlite3.OperationalError as exc:
                if "duplicate column" not in str(exc):
                    raise
        for table, entries in rows.items():
            columns = [r[1] for r in db.execute(f'pragma table_info("{table}")')]
            for e in entries if columns else []:
                keys = [k for k in e if k in columns]
                db.execute(f'insert into "{table}" ({", ".join(keys)}) values ({", ".join("?" * len(keys))})',
                           [e[k] for k in keys])
        db.commit()


LEGACY_READS = ("/nodes", "/api/profiles", "/api/profiles/legacy-chat", "/api/profiles/chat-mahou",
                "/api/profiles/chat-phoenix", "/api/profile-aliases", "/api/settings", "/api/config",
                "/resolve/lily", "/services", "/api/catalog", "/api/state", "/api/bench",
                "/api/bench/00000000000000A1", "/api/bench/00000000000000A2", "/api/bench/00000000000000A3",
                "/api/layout/runs/", "/api/layout/runs/fedcba9876543210", "/api/layout")


class LegacySchema(Comparing):
    """Databases in the schema of every older CP release whose init_db
    differs, with rows in every table that release had, opened by each
    engine: identical migrations (sqlite_master, columns and defaults,
    seeded rows), identical reads, and a second boot changes nothing."""

    def migrate(self, tag):
        ddl = legacy_variants()[tag]
        with chain() as c:
            source = c.lab("legacy", "rust")
            agent = source.fake("agent")
            w = healthy_workload(source, "w-legacy")
            agent.set("/services", 200, [{"id": "s1", "profile": "legacy-chat", "alive": True, "state": "running",
                                          "port": w.port, "gpus": [0]}], method="GET")
            now = time.strftime("%Y-%m-%d %H:%M:%S", time.gmtime())
            synthesize_legacy(source.root / "data/witchgrid.db", ddl, legacy_rows(agent.url, now))
            before = c.dump(source)
            results = {}
            for engine in ("rust", "hemlock"):
                l = c.lab(f"migrated-{engine}", engine, source)
                steps, traffic = small_reads(l, [agent], LEGACY_READS)
                first_boot = c.dump(l)
                l.start(**PERSIST_ENV)
                l.stop()
                results[engine] = (l, steps, traffic, first_boot, c.dump(l))
        self.assertEqual(before["journal_mode"], "delete")
        rust, hemlock = results["rust"], results["hemlock"]
        print(json.dumps({"legacy": tag, "tables_before": sorted(before["rows"]),
                          "rows_after": {t: len(r) for t, r in rust[3]["rows"].items()}}), flush=True)
        # C68: the legacy run left `running` is finished by Rust's first
        # boot (and stays so: the second boot has nothing to finish); the
        # release leaves it running. Asserted, then compared as the release's.
        if "layout_runs" in before["rows"]:
            self.assertEqual(rust[4]["rows"]["layout_runs"], rust[3]["rows"]["layout_runs"],
                             f"{tag}: the second Rust boot changed layout_runs")
            unsweep(self, f"{tag} (rust)", running_run_ids(before), rust[1], [rust[3], rust[4]])
            self.assertEqual(running_run_ids(hemlock[3]), running_run_ids(before), tag)
        # C72: so are the legacy bench runs left running (A2, which the
        # release reaps itself) and queued (A3, which it leaves queued).
        if "bench_runs" in before["rows"]:
            self.assertEqual(rust[4]["rows"]["bench_runs"], rust[3]["rows"]["bench_runs"],
                             f"{tag}: the second Rust boot changed bench_runs")
            unreap(self, f"{tag} (rust)", {"00000000000000A2": ("error", RELEASE_REAPED, True),
                                           "00000000000000A3": ("queued", None, False)},
                   rust[1], [rust[3], rust[4]])
        self.same(f"{tag} reads", rust[1], hemlock[1])
        self.same_dump(f"{tag} migrated dump", rust[0], rust[3], hemlock[3])
        for engine, result in results.items():
            self.assertEqual(writes_in(result[2]), [], engine)
            boot = result[1][0]["agent_requests_at_boot"]
            self.assertEqual(boot, {name: [] for name in boot}, engine)
            # Idempotent: a second boot leaves every row and the schema as is.
            self.assertEqual({k: v for k, v in result[4].items() if k != "rows"},
                             {k: v for k, v in result[3].items() if k != "rows"}, engine)
            for table, rows in result[3]["rows"].items():
                if table != "node_services_cache":
                    self.assertEqual(result[4]["rows"][table], rows, f"{engine}: second boot changed {table}")
            # Legacy rows survive with their timestamps.
            for table, rows in before["rows"].items():
                if table not in ("bench_runs", "node_services_cache"):
                    width = len(before["columns"][table])
                    after = [r[:width] for r in result[3]["rows"][table]]
                    for row in rows:
                        self.assertIn(row, after, f"{engine}: {table} lost {row}")

    def test_fixture_matches_the_release_tags(self):
        """legacy_schemas.json is what each tag's init_db runs."""
        repo = CRATE.parent
        if shutil.which("git") is None:
            self.skipTest("git not available")
        tags = subprocess.run(["git", "-C", str(repo), "tag", "--list", "v0.*"], capture_output=True, text=True)
        wanted = set(LEGACY["schemas"]) | set(LEGACY["identical_to"])
        if tags.returncode != 0 or not wanted <= set(tags.stdout.split()):
            self.skipTest("release tags not available in this checkout")
        for tag in sorted(wanted):
            source = subprocess.run(["git", "-C", str(repo), "show", f"{tag}:cp/cp.hml"], capture_output=True,
                                    text=True, check=True).stdout
            body = re.search(r"^fn init_db\(db\): null \{\n(.*?)^\}", source, re.S | re.M).group(1)
            body = re.sub(r"//[^\n]*", "", body)
            ddl = ["".join(re.findall(r'"((?:[^"\\]|\\.)*)"', m.group(1))) for m in re.finditer(
                r'exec\(db,\s*((?:"(?:[^"\\]|\\.)*"\s*\+?\s*)+),\s*\[\]\)', body)]
            expected = LEGACY["schemas"][LEGACY["identical_to"].get(tag, tag)]
            self.assertEqual(ddl, expected, tag)
        # The current release is v0.9.7: its init_db is the v0.9.6 one.
        self.assertEqual(LEGACY["identical_to"].get("v0.9.7"), "v0.9.6")


for _tag in legacy_variants():
    setattr(LegacySchema, "test_" + re.sub(r"[^0-9a-z]+", "_", _tag),
            lambda self, tag=_tag: self.migrate(tag))


class CpSwap(Comparing):
    """Workload continuity during a CP-only upgrade or rollback: the old CP
    stops, its workloads keep answering directly, the new CP starts on the
    same database and port, makes no agent calls while booting and no spawn
    or stop while serving, and routes to the same running services."""

    def swap(self, first, second):
        with tempfile.TemporaryDirectory(prefix="witchgrid-cp-swap-", dir="/tmp") as directory:
            root = Path(directory)
            old, new = Lab(root, first), Lab(root, second)
            new.names = old.names
            try:
                port = available_port()
                a, b, work, sick, profiles = layout_fleet(old, port=port, **PERSIST_ENV)
                a.run("img", profiles["img"], work["img"].port, [1])
                b.run("embed", profiles["embed"], work["embed"].port, [0])
                fakes = [a.fake, b.fake]
                reads = (("GET", "/v1/llama/chat/health"), ("GET", "/resolve/embed"), ("GET", "/resolve/chat"),
                         ("GET", "/services"), ("GET", "/v1/llama/embed/health"))
                steps = [old.call(m, p) for m, p in reads]
                marks = [len(f.log()) for f in fakes]
                old.stop()
                gap = {name: request(w.port, "GET", "/health")[0] for name, w in sorted(work.items())}
                try:
                    request(port, "GET", "/healthz", timeout=2)
                    cp = "answering"
                except OSError:
                    cp = "down"
                new.start(port=port, **PERSIST_ENV)
                time.sleep(1.5)
                steps.append({"workloads_during_gap": gap, "cp_during_gap": cp,
                              "agent_requests_at_boot": agent_traffic(new, fakes, marks)})
                steps += [new.call(m, p) for m, p in reads]
                steps.append(new.call("GET", "/api/layout"))
                traffic = agent_traffic(new, fakes, marks)
                steps.append({"agent_requests": traffic, "same_port": new.port == port})
            finally:
                new.close()
                old.close()
        return steps, traffic

    def check(self, first, second):
        other, other_traffic = self.swap(first, second)
        same, same_traffic = self.swap(first, first)
        self.same(f"{first}->{second} vs {first}->{first} swap", other, same)
        for steps, traffic in ((other, other_traffic), (same, same_traffic)):
            gap = next(s for s in steps if "workloads_during_gap" in s)
            self.assertEqual(gap["cp_during_gap"], "down")
            self.assertEqual(set(gap["workloads_during_gap"].values()), {200})
            self.assertEqual(gap["agent_requests_at_boot"], {"a": [], "b": []})
            self.assertEqual(writes_in(traffic), [])
            self.assertEqual([s["status"] for s in steps if s.get("request", "").startswith("GET /v1/llama/")],
                             [200, 200, 200, 200])

    def test_upgrade_hemlock_to_rust(self):
        self.check("hemlock", "rust")

    def test_rollback_rust_to_hemlock(self):
        self.check("rust", "hemlock")



# ── stable diffusion readiness (compiled fake sd-server) ─────────────────

def agent_parity():
    """rust-agent/tests/hemlock_parity.py, loaded by path for its fake
    engine builder (reused, not forked)."""
    import importlib.util
    import sys
    module = sys.modules.get("hemlock_parity")
    if module is None:
        spec = importlib.util.spec_from_file_location("hemlock_parity",
                                                      CRATE.parent / "rust-agent/tests/hemlock_parity.py")
        module = importlib.util.module_from_spec(spec)
        sys.modules["hemlock_parity"] = module
        spec.loader.exec_module(module)
    return module


class SdServer:
    """The compiled fake sd-server (rust-agent/tests/fake_engine.c with
    -DSD=1 -DLORA=1): `--listen-port`, answers GET /sdapi/v1/options with
    the checkpoint name (and GET /health), and records every request it
    receives under <lab>/work. Started directly or a delay after a spawn."""

    def __init__(self, l):
        self.root = l.root  # build_fake_engine compiles RECORD_DIR=<root>/work
        (self.root / "work").mkdir(mode=0o700, exist_ok=True)
        self.binary = self.root / "bin/sd-server"
        agent_parity().build_fake_engine(self, self.binary, sd=True, lora=True)
        self.port = available_port()
        l.names[self.port] = "sd"
        self.proc = None
        self.timer = None
        self.lock = threading.Lock()
        self.read = set()

    def launch(self):
        with self.lock:
            if self.proc is None:
                self.proc = subprocess.Popen(
                    [self.binary, "--listen-port", str(self.port), "-m", str(self.root / "models/sdxl-tiny.gguf")],
                    cwd=self.root, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def start(self, delay=0.0):
        if delay:
            self.timer = threading.Timer(delay, self.launch)
            self.timer.start()
        else:
            self.launch()
            deadline(lambda: socket.create_connection(("127.0.0.1", self.port), timeout=1).close() or True)

    def stop(self):
        if self.timer is not None:
            self.timer.cancel()
            self.timer.join(timeout=5)
            self.timer = None
        with self.lock:
            proc, self.proc = self.proc, None
        if proc is not None:
            proc.terminate()
            proc.wait(timeout=5)

    def requests(self):
        """Requests received since the last call: method, target and
        whether they carried an Authorization header (readiness probes are
        unauthenticated in the release)."""
        out = []
        for path in sorted((self.root / "work").glob("request-*.json")):
            if path.name in self.read:
                continue
            self.read.add(path.name)
            rec = json.loads(path.read_text())
            out.append((rec["t"], {"method": rec["method"], "target": rec["target"],
                                   "authorization": "\r\nauthorization:" in rec["head"].lower()}))
        return [r for _, r in sorted(out, key=lambda item: item[0])]


class SdReadiness(Differential):
    """sd-server profiles are ready when GET /sdapi/v1/options answers 200
    (`health_path_for`): `/api/ready`, the auto-spawn wait, the pinned
    auto-spawn wait and the layout apply's health wait, against the compiled
    fake sd-server, whose request log shows each probe path."""

    def test_ready_autospawn_pinned_and_layout_probe_sdapi_options(self):
        def scenario(l, _):
            bearer = {"Authorization": f"Bearer {SECRET}"}
            l.start(WITCHGRID_SHARED_SECRET=SECRET)
            sd = SdServer(l)
            try:
                return self.steps(l, sd, bearer)
            finally:
                sd.stop()
        self.run_both(scenario)

    def steps(self, l, sd, bearer):
        agent = FleetAgent(l, "a", [{"index": 0, "total_mb": 24000, "other_mb": 500}],
                           {"image": 3000, "imgpin": 3000})
        spawn = agent.spawn

        def spawn_then_serve(text):
            # The agent answers at once; the workload comes up 1.5 s later.
            reply = spawn(text)
            sd.start(delay=1.5)
            return reply
        agent.fake.answer("/services", spawn_then_serve, method="POST")
        l.call("POST", "/register", register_body(
            "a", agent.url, hardware={"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 23500}]},
            models=[catalog_entry("sdm", "/models/sdm.gguf", 2000)]), bearer)
        image = {"binary": "sd-server", "intent": {}, "model_alias": "sdm", "default_port": sd.port,
                 "context": 512, "kv_type": "f16"}
        profiles = {"image": image, "imgpin": dict(image, pin={"node_id": "a", "gpus": [0], "port": sd.port})}
        steps = [l.call("POST", "/api/profiles", {"name": n, "profile": p}, bearer) for n, p in profiles.items()]

        def reset():
            sd.stop()
            with agent.lock:
                agent.services.clear()
            sd.requests()

        def timed(label, method, path, body=None, *, layout=False):
            started = time.monotonic()
            step = l.call(method, path, body, bearer, timeout=150)
            if layout:  # layout_call's normalization, with the bearer
                step["body"] = name_ports(l, scrub(step["body"]))
            step["case"] = label
            step["waited_1s_or_more"] = time.monotonic() - started >= 1
            step["sd_requests"] = sd.requests()
            return step
        steps.append(timed("no service", "GET", "/api/ready/image"))
        agent.run("image", image, sd.port, [0])
        steps.append(timed("listed, workload down", "GET", "/api/ready/image"))
        sd.start()
        steps.append(timed("listed, workload up", "GET", "/api/ready/image"))
        steps.append(timed("another sd profile, not listed", "GET", "/api/ready/imgpin"))
        reset()
        steps.append(timed("auto-spawn", "GET", "/v1/llama/image/sdapi/v1/options"))
        reset()
        steps.append(timed("pinned auto-spawn", "GET", "/v1/llama/imgpin/sdapi/v1/options"))
        reset()
        steps.append(timed("layout apply start", "POST", "/api/layout/apply",
                           {"desired": [{"profile": "image", "node_id": "a", "gpus": [0]}], "confirm": True,
                            "health_timeout_s": 10, "wait_s": 60}, layout=True))
        steps.append({"runs": run_rows(l)})
        steps.append(agent_logs(l, agent.fake))
        for step in steps:
            if "sd_requests" in step and step["case"] in ("auto-spawn", "pinned auto-spawn", "layout apply start"):
                probes = [r for r in step["sd_requests"] if r["target"] == "/sdapi/v1/options"]
                self.assertTrue(probes and not any(r["authorization"] for r in step["sd_requests"]), step)
                self.assertNotIn("/health", [r["target"] for r in step["sd_requests"]], step)
        return steps



# ── agent transport: curl_auth.cfg and https agent URLs ──────────────────

def self_signed(directory):
    """A throwaway loopback certificate from the openssl CLI: (cert, key,
    server context)."""
    import ssl
    directory.mkdir(mode=0o700, exist_ok=True)
    cert, key = directory / "cert.pem", directory / "key.pem"
    subprocess.run(["/usr/bin/openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", str(key),
                    "-out", str(cert), "-days", "1", "-subj", "/CN=127.0.0.1",
                    "-addext", "subjectAltName=IP:127.0.0.1"],
                   check=True, capture_output=True, env={"PATH": "/usr/bin:/bin", "HOME": str(directory)})
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    return cert, key, context


def openssl(directory, *args):
    subprocess.run(["/usr/bin/openssl", *args], check=True, capture_output=True, cwd=directory,
                   env={"PATH": "/usr/bin:/bin", "HOME": str(directory)})


def signed_leaf(directory, *, self_signed_leaf=False):
    """Throwaway TLS material for a loopback agent: (trust bundle, server
    context). Default: a CA (CA:TRUE, keyCertSign) issuing a CA:FALSE
    serverAuth leaf for IP 127.0.0.1; the bundle is the CA. With
    `self_signed_leaf`, the leaf signs itself (CA:FALSE, same extensions)
    and is its own bundle."""
    import ssl
    directory.mkdir(mode=0o700, exist_ok=True)
    (directory / "leaf.ext").write_text(
        "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\n"
        "extendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.1\n")
    openssl(directory, "req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", "key.pem",
            "-out", "leaf.csr", "-subj", "/CN=127.0.0.1")
    if self_signed_leaf:
        openssl(directory, "x509", "-req", "-in", "leaf.csr", "-signkey", "key.pem", "-days", "1",
                "-set_serial", "7", "-extfile", "leaf.ext", "-out", "cert.pem")
        bundle = directory / "cert.pem"
    else:
        openssl(directory, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key",
                "-out", "ca.pem", "-days", "1", "-subj", "/CN=witchgrid-parity-ca",
                "-addext", "keyUsage=critical,keyCertSign,cRLSign")
        openssl(directory, "x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
                "-days", "1", "-set_serial", "7", "-extfile", "leaf.ext", "-out", "cert.pem")
        bundle = directory / "ca.pem"
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(directory / "cert.pem", directory / "key.pem")
    return bundle, context


class AgentTransport(unittest.TestCase):
    """How the CP carries the shared secret to agents (v0.9.7 `curl_auth.cfg`
    for its curl fan-outs) and what it does with `https://` agent URLs."""
    maxDiff = None
    TRICKY = 's3"cr\\et'  # curl config escaping: \ and " are backslash-escaped

    def test_curl_auth_cfg_is_written_by_the_release_only(self):
        seen = {}
        for engine in ENGINES:
            with lab(engine) as l:
                cfg = l.root / "data/curl_auth.cfg"
                agent = l.fake("agent")
                agent.set("/services", 200, [])
                steps = []

                def boot(secret, *, stale):
                    if stale:
                        cfg.write_text('header = "Authorization: Bearer old-secret"\n')
                        cfg.chmod(0o644)
                    env = {"WITCHGRID_SHARED_SECRET": secret} if secret else {}
                    l.start(**env)
                    state = {"secret": bool(secret), "stale": stale, "exists": cfg.exists()}
                    if cfg.exists():
                        state["mode"] = oct(cfg.stat().st_mode & 0o777)
                        state["text"] = cfg.read_text()
                    headers = {"Authorization": f"Bearer {secret}"} if secret else {}
                    l.call("POST", "/register", register_body("n1", agent.url), headers)
                    # GET /services and /api/state are the release's curl fan-outs.
                    state["services"] = l.call("GET", "/services", headers=headers)["status"]
                    state["state"] = l.call("GET", "/api/state", headers=headers)["status"]
                    state["agent_auth"] = sorted({r["auth"] for r in agent.log()}, key=str)
                    with agent.server.lock:
                        agent.server.seen.clear()
                    l.stop()
                    steps.append(state)
                boot(self.TRICKY, stale=True)
                boot(None, stale=False)
                boot(None, stale=True)
                boot(self.TRICKY, stale=False)
                seen[engine] = steps
        print(json.dumps(seen, sort_keys=True), flush=True)
        bearer = f"Bearer {self.TRICKY}"
        written = {"exists": True, "mode": "0o600",
                   "text": 'header = "Authorization: Bearer s3\\"cr\\\\et"\n'}
        for engine, steps in seen.items():
            for step in steps:
                # Same agent-facing behavior: the fan-outs carry the bearer
                # exactly when a secret is set.
                self.assertEqual((step["services"], step["state"]), (200, 200), (engine, step))
                self.assertEqual(step["agent_auth"], [bearer] if step["secret"] else [None], (engine, step))
                if engine == "hemlock" and step["secret"]:
                    # v0.9.7 rewrites the file (rm, then umask 077) on every boot with a secret.
                    self.assertEqual({k: step.get(k) for k in written}, written, step)
                else:
                    # Without a secret both engines remove it; the Rust CP never
                    # writes it and removes a stale copy (safer deviation,
                    # rust-cp/PARITY.md difference 7).
                    self.assertFalse(step["exists"], (engine, step))

    def https_fleet(self, l, *, trust, fixture="self-signed", variables=("SSL_CERT_FILE", "CURL_CA_BUNDLE")):
        """`fixture`: "self-signed" (openssl req -x509: CA:TRUE, used
        directly as the server certificate), "ca" (CA + CA:FALSE leaf) or
        "self-signed-leaf" (CA:FALSE leaf signing itself)."""
        if fixture == "self-signed":
            cert, _, context = self_signed(l.root / "tls")
        else:
            cert, context = signed_leaf(l.root / "tls", self_signed_leaf=fixture == "self-signed-leaf")
        env = {"WITCHGRID_SHARED_SECRET": SECRET}
        if trust:  # OpenSSL (libwebsockets) and curl both honor these
            env.update({name: str(cert) for name in variables})
        l.start(**env)
        agent = l.fake("tls-agent", tls=context)
        agent.set("/services", 200, [{"id": "s1", "profile": "chat", "alive": True, "port": 4444}])
        agent.set("/capabilities", 200, {"llama_server": {}})
        agent.set("/services/stop", 200, {"found": True})
        bearer = {"Authorization": f"Bearer {SECRET}"}
        steps = [l.call("POST", "/register", register_body("tls", agent.url), bearer)]
        for method, path, body in (("GET", "/nodes", None), ("GET", "/services", None), ("GET", "/api/state", None),
                                   ("GET", "/api/capabilities", None), ("GET", "/resolve/chat", None),
                                   ("GET", "/api/ready/chat", None),
                                   ("POST", "/services/stop", {"id": "s1", "node_id": "tls"})):
            steps.append(l.call(method, path, body, bearer, timeout=30))
        steps.append({"agent_requests": [(r["method"], r["path"], r["auth"]) for r in agent.log()]})
        return steps

    def test_https_agent_with_an_untrusted_certificate(self):
        """Self-signed and not trusted: v0.9.7 verifies certificates (curl
        and libwebsockets), so the agent is registered but unreachable;
        the Rust CP verifies too (rustls), so the outcome is identical."""
        transcripts = {}
        for engine in ENGINES:
            with lab(engine) as l:
                transcripts[engine] = self.https_fleet(l, trust=False)
        print(json.dumps(transcripts, sort_keys=True), flush=True)
        assert_steps(self, transcripts["hemlock"], transcripts["rust"], "untrusted")
        steps = transcripts["hemlock"]
        self.assertEqual(steps[0]["status"], 200)
        self.assertEqual(steps[2]["headers"].get("x-witchgrid-unreachable"), "tls")
        self.assertEqual(steps[-2]["status"], 502)
        self.assertEqual(steps[-1], {"agent_requests": []})

    def test_https_agent_with_a_trusted_certificate(self):
        """A CA-issued leaf, the CA trusted through SSL_CERT_FILE and
        CURL_CA_BUNDLE: v0.9.7 reaches the agent with the bearer for GETs
        (fan-out, /api/state, capabilities, resolve, readiness lookup) and
        the Rust CP's GET transcript is identical. The release's
        libwebsockets POST (stop) fails with 502 and never arrives; the
        Rust CP's stop reaches the agent with the bearer and returns its
        answer (decided deviation, rust-cp/PARITY.md difference 3)."""
        transcripts = {}
        for engine in ENGINES:
            with lab(engine) as l:
                transcripts[engine] = self.https_fleet(l, trust=True, fixture="ca")
        print(json.dumps(transcripts, sort_keys=True), flush=True)
        hemlock, rust = transcripts["hemlock"], transcripts["rust"]
        auth = f"Bearer {SECRET}"
        self.assertEqual(hemlock[2]["body"], [{"id": "s1", "profile": "chat", "alive": True, "port": 4444,
                                              "node_id": "tls"}])
        self.assertNotIn("x-witchgrid-unreachable", hemlock[2]["headers"])
        self.assertEqual(hemlock[4]["body"], {"tls": {"llama_server": {}}})
        self.assertEqual(hemlock[5]["status"], 200)
        self.assertEqual(hemlock[-2]["status"], 502)
        self.assertTrue(hemlock[-1]["agent_requests"])
        self.assertEqual({(m, a) for m, _, a in hemlock[-1]["agent_requests"]}, {("GET", auth)})
        # Rust: every step before the stop is the release's (semantically),
        # and the same GETs reach the agent with the bearer.
        assert_steps(self, hemlock[:-2], rust[:-2], "trusted CA, before the stop")
        gets = [r for r in rust[-1]["agent_requests"] if r[0] == "GET"]
        self.assertEqual(sorted(gets), sorted(hemlock[-1]["agent_requests"]))
        # Deviation: the Rust stop arrives (once, with the bearer) and the
        # agent's answer is returned.
        self.assertEqual([r for r in rust[-1]["agent_requests"] if r[0] != "GET"],
                         [("POST", "/services/stop", auth)])
        self.assertEqual((rust[-2]["status"], rust[-2]["body"]), (200, {"found": True}))

    def test_https_trust_variables_one_at_a_time(self):
        """Only one of CURL_CA_BUNDLE / SSL_CERT_FILE set. The Rust CP
        builds one trust store from the first existing of CURL_CA_BUNDLE,
        SSL_CERT_FILE, then the system bundle, so either variable trusts
        the CA for every call."""
        seen = {}
        for variable in ("CURL_CA_BUNDLE", "SSL_CERT_FILE"):
            for engine in ENGINES:
                with lab(engine) as l:
                    steps = self.https_fleet(l, trust=True, fixture="ca", variables=(variable,))
                    seen[(variable, engine)] = steps
        print(json.dumps({f"{v}/{e}": t for (v, e), t in seen.items()}, sort_keys=True), flush=True)
        auth = f"Bearer {SECRET}"
        for variable in ("CURL_CA_BUNDLE", "SSL_CERT_FILE"):
            rust = seen[(variable, "rust")]
            self.assertNotIn("x-witchgrid-unreachable", rust[2]["headers"], variable)
            self.assertEqual(rust[4]["body"], {"tls": {"llama_server": {}}}, variable)
            self.assertEqual(rust[5]["status"], 200, variable)
            self.assertEqual(rust[-2]["status"], 200, variable)
            self.assertEqual({(m, a) for m, _, a in rust[-1]["agent_requests"]},
                             {("GET", auth), ("POST", auth)}, variable)
        # v0.9.7 with SSL_CERT_FILE alone: curl and OpenSSL both trust the
        # CA, so every GET matches the Rust CP's (the stop deviates as above).
        hemlock, rust = seen[("SSL_CERT_FILE", "hemlock")], seen[("SSL_CERT_FILE", "rust")]
        assert_steps(self, hemlock[:-2], rust[:-2], "SSL_CERT_FILE alone, before the stop")
        self.assertEqual(hemlock[-2]["status"], 502)
        self.assertEqual(sorted(r for r in rust[-1]["agent_requests"] if r[0] == "GET"),
                         sorted(hemlock[-1]["agent_requests"]))
        # v0.9.7 with CURL_CA_BUNDLE alone: only its curl GETs (fan-out,
        # /api/state) trust the CA; the libwebsockets capabilities GET
        # never arrives. The Rust CP's single trust store reaches it too
        # (decided deviation, rust-cp/PARITY.md difference 3).
        hemlock, rust = seen[("CURL_CA_BUNDLE", "hemlock")], seen[("CURL_CA_BUNDLE", "rust")]
        self.assertNotIn("x-witchgrid-unreachable", hemlock[2]["headers"])
        self.assertEqual(hemlock[4]["body"], {})
        self.assertEqual({(m, p, a) for m, p, a in hemlock[-1]["agent_requests"]}, {("GET", "/services", auth)})
        self.assertEqual(hemlock[-2]["status"], 502)
        assert_steps(self, hemlock[:4], rust[:4], "CURL_CA_BUNDLE alone, before capabilities")
        assert_steps(self, hemlock[5:-2], rust[5:-2], "CURL_CA_BUNDLE alone, after capabilities")

    def test_https_agent_with_a_trusted_self_signed_certificate(self):
        """Self-signed certificates, trusted through SSL_CERT_FILE and
        CURL_CA_BUNDLE. `openssl req -x509` marks its certificate CA:TRUE;
        v0.9.7 (OpenSSL, curl) accepts it as the server's own certificate,
        rustls/webpki rejects a CA certificate used as an end entity, so the
        Rust CP finds the agent unreachable exactly as if it were untrusted
        (decided deviation, rust-cp/PARITY.md difference 3). A self-signed
        CA:FALSE leaf is accepted by both."""
        transcripts = {}
        for fixture in ("self-signed", "self-signed-leaf"):
            for engine in ENGINES:
                with lab(engine) as l:
                    transcripts[f"{fixture}/{engine}"] = self.https_fleet(l, trust=True, fixture=fixture)
        print(json.dumps(transcripts, sort_keys=True), flush=True)
        auth = f"Bearer {SECRET}"
        hemlock, rust = transcripts["self-signed/hemlock"], transcripts["self-signed/rust"]
        # The release reaches the agent for GETs, as with a CA-issued leaf.
        self.assertNotIn("x-witchgrid-unreachable", hemlock[2]["headers"])
        self.assertEqual(hemlock[4]["body"], {"tls": {"llama_server": {}}})
        self.assertEqual({(m, a) for m, _, a in hemlock[-1]["agent_requests"]}, {("GET", auth)})
        # Rust: the untrusted transcript, nothing reaches the agent.
        with lab("rust") as l:
            untrusted = self.https_fleet(l, trust=False)
        assert_steps(self, untrusted, rust, "trusted self-signed CA:TRUE vs untrusted")
        self.assertEqual(rust[2]["headers"].get("x-witchgrid-unreachable"), "tls")
        self.assertEqual(rust[-1], {"agent_requests": []})
        # A self-signed CA:FALSE leaf: GETs identical, the stop deviates as
        # in test_https_agent_with_a_trusted_certificate.
        hemlock, rust = transcripts["self-signed-leaf/hemlock"], transcripts["self-signed-leaf/rust"]
        self.assertNotIn("x-witchgrid-unreachable", hemlock[2]["headers"])
        assert_steps(self, hemlock[:-2], rust[:-2], "self-signed CA:FALSE leaf, before the stop")
        self.assertEqual(hemlock[-2]["status"], 502)
        self.assertEqual((rust[-2]["status"], rust[-2]["body"]), (200, {"found": True}))
        self.assertEqual(sorted(r for r in rust[-1]["agent_requests"] if r[0] == "GET"),
                         sorted(hemlock[-1]["agent_requests"]))


if __name__ == "__main__":
    unittest.main(verbosity=2)
