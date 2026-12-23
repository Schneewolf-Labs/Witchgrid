#!/usr/bin/python3
"""Mixed-fleet interop: real CPs x real agents, fake workloads.

Matrix: CP in {v0.9.7, Rust} x agents in {v0.9.7 only, Rust only, one of
each}. Every cell runs the same end-to-end scenario with real agent
processes registering to a real CP process; the workloads are the compiled
fake llama-server / sd-server from rust-agent/tests/fake_engine.c, the GPUs
come from the fake nvidia-smi of hemlock_parity.py. Each Rust-containing
cell is compared to the all-v0.9.7 cell after normalization (ports, temp
roots, timestamps, PIDs, service IDs, build labels).

The comparison is SEMANTIC (feature parity with v0.9.7, not byte parity):
every HTTP answer is recorded as a `Reply` and checked by
rust-agent/tests/semantic_http.py (exact status code, application headers
such as Content-Type / WWW-Authenticate / X-Witchgrid-*, JSON field names,
types and values; not Date/Server/Connection/Content-Length, header order,
JSON key order or error-message text). The structured views the steps build
(node and service rows, agent rows, metrics lines, argv) are compared with
== after normalization; see `compare`.

Oracles (SHA-256 checked, copied to a private path before use):
  WITCHGRID_HEMLOCK_CP_ORACLE  v0.9.7 witchgrid-cp-linux-x86_64
  WITCHGRID_HEMLOCK_ORACLE     v0.9.7 witchgrid-agent-linux-x86_64
Build both Rust crates first (target/debug). Linux only, loopback only;
every process gets a private HOME and data dir under /tmp. Needs gcc for
the fake engine. Run:
  env -i HOME="$(mktemp -d)" PATH=/usr/bin:/bin LANG=C \
    WITCHGRID_HEMLOCK_CP_ORACLE=... WITCHGRID_HEMLOCK_ORACLE=... \
    /usr/bin/python3 -I rust-cp/tests/fleet_interop.py [Class[.test]]

It lives next to cp_parity.py because the CP is the system under test in
every cell (the agents are the peers), and it imports that suite and
rust-agent/tests/hemlock_parity.py by path instead of forking their
helpers. It cannot run in CI: it needs both pinned release binaries.
"""

import contextlib
import copy
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


cpp = _load("cp_parity", HERE / "cp_parity.py")
agp = _load("hemlock_parity", REPO / "rust-agent/tests/hemlock_parity.py")
# Feature parity, not byte parity (Nina, 2026-12-22): every HTTP answer a
# step records is compared semantically (see that module's docstring). The
# instance cp_parity loaded from rust-agent/tests/semantic_http.py (the suite
# runs under `python3 -I`), so both suites share one HttpResponse class.
sem = cpp.sem

SECRET = cpp.SECRET
RUST_AGENT = agp.RUST
RUST_CP = cpp.RUST
NODES = ("node-a", "node-b")
CELLS = {
    # label: (cp engine, (node-a agent, node-b agent))
    "cp-hemlock/agents-hemlock": ("hemlock", ("hemlock", "hemlock")),
    "cp-rust/agents-hemlock": ("rust", ("hemlock", "hemlock")),
    "cp-hemlock/agents-rust": ("hemlock", ("rust", "rust")),
    "cp-rust/agents-rust": ("rust", ("rust", "rust")),
    "cp-hemlock/agents-mixed": ("hemlock", ("hemlock", "rust")),
    "cp-rust/agents-mixed": ("rust", ("hemlock", "rust")),
}
BASELINE = "cp-hemlock/agents-hemlock"
HEARTBEAT_S = 1
MODEL_BYTES = 600 * 1048576
# Stale window for the CP (strict on purpose). Every agent's heartbeat age
# at the CP must stay below HEARTBEAT_BOUND_S while all processes are up:
# v0.9.7 agents measure 2.0-2.2 s worst case (1 s heartbeat plus the
# one-second resolution of last_seen_at). Before the fix in rust-agent
# (heartbeat no longer waits behind a start's 2 s readiness check, see
# rust-agent/PARITY.md "Heartbeat behind spawn"), Rust agents reached 5 s
# here and /api/layout/plan intermittently answered 400 "not live".
STALE_S = 4
HEARTBEAT_BOUND_S = 3.5
CP_ENV = {"WITCHGRID_STALE_NODE_SECONDS": str(STALE_S), "WITCHGRID_MEASURE_MIN_UPTIME_S": "1"}
TIMESTAMP = re.compile(r"\d{4}-\d\d-\d\d[ T]\d\d:\d\d:\d\d(\.\d+)?Z?")
# A digit run, or a placeholder already written by norm_text (left as is,
# so the digits of "<id:chatx#1>" are never read as a PID or port).
DIGITS = re.compile(r"<(?:id|pid|port):[^<>]*>|(?<!\d)\d+(?!\d)")
# Text just before a number that makes it a PID ("pid 41", "pid=41",
# "\"pid\": 41", "server_pid 41", "pgid 41"). Searched with an end bound at
# the number, so `$` anchors to the number's start.
PID_CONTEXT = re.compile(r"(?:pid|pgid)\W{0,4}$", re.I)
AGE = re.compile(r"\b\d+(\.\d+)?\s?(s|m|h|d)( ago)?\b")
LIVE_BAR = re.compile(r'(<div class="bar-)\w+" style="width: [\d.]+%;"></div></div><span class="gpu-mem">'
                      r'(?:\d+ \u00b0C|[\d.]+ GB / [\d.]+ GB)</span>')
# node-a: the hemlock_parity two-GPU sample. node-b: the same cards mostly
# full, so `chat` (65536 context, about 8.8 GB estimated) fits only on
# node-a. v0.9.7 places an unpinned profile on the first fitting node in
# node_models rowid order, and every heartbeat rewrites its node's rows, so
# between two nodes that both fit the choice follows heartbeat phase. The
# Rust CP ranks nodes by registered_at, then node_id (C89, #70); the small
# `chatm` profile of Run.cross_node_move fits on both nodes and checks that.
NODE_GPUS = {
    "node-a": agp.INVENTORY_GPUS,
    "node-b": ("0, Fake GPU, 24576, 3000, GPU-fake-0, 100.5, 350.0, 45\n"
               "1, Fake GPU Two, 12288, 2500, GPU-fake-1, [N/A], [N/A], [N/A]\n"),
}
AGENT_LABEL = re.compile(r"agent (0\.9\.7|witchgrid-rust-agent/[\d.]+)</span>")
DRIFT_BADGE = re.compile(r'<span class="badge badge-state-draining" title="agent [^"]*version drift">'
                         r'drift: agent [^<]*</span>')
HEX_ID = re.compile(r"\b[0-9a-f]{16,32}\b")
TIME_KEYS = {"started_at", "stopped_at", "uptime_s", "last_seen_at", "registered_at", "measured_at",
             "vram_measured_at", "fetched_at", "updated_at", "created_at", "age_s", "last_seen_s",
             "finished_at", "seconds", "startup_s", "elapsed_s", "waited_s", "ts", "time", "at"}
LIVE_KEYS = {"ram_free_mb", "cpu_temp_c", "ram_used_mb", "load", "load_avg", "cpu_pct", "uptime"}
BUILD_KEYS = {"agent_version", "version", "build", "build_hash", "cp_version"}


def gguf_bytes():
    return agp.gguf_file(agp.llama_kvs("Tiny"))


class Reply(sem.HttpResponse):
    """One HTTP answer recorded as a step value. `compare` checks it with
    sem.assert_semantically_equal: exact status code and application
    headers, JSON fields/types/values after `norm` (Cell.norm: labelled PIDs,
    ports and service IDs, so the identity of a service is still compared),
    non-JSON bodies as normalized text. Item access keeps the scenario's
    dict view: reply["status"], reply["body"] (the normalized JSON, else the
    text, else None) and reply["body"] = narrowed view."""

    __slots__ = ("request",)

    def __init__(self, request, status, headers, data, *, norm=None, reason=""):
        items = headers.items() if isinstance(headers, dict) else headers
        # Compared header values (e.g. X-Witchgrid-Unreachable naming an
        # agent's port) get the same normalizer as the body; the ignored
        # framing headers stay raw so each side's framing check sees them.
        items = [(k, v if k.lower() in sem.IGNORED_HEADERS or norm is None else norm(v)) for k, v in items]
        super().__init__(status, items, data, reason=reason, norm=norm, what=request)
        self.request = request

    def has_json(self):
        return self.json is not sem._MISSING

    def __getitem__(self, key):
        if key == "status":
            return self.status
        if key == "body":
            return self.json if self.has_json() else (self.text or None)
        if key == "content-type":
            return self.header("content-type")
        if key == "request":
            return self.request
        raise KeyError(key)

    def __setitem__(self, key, value):
        if key != "body" or not self.has_json():
            raise KeyError(key)
        self.json = value


def describe(value):
    """json.dumps default for failure reports."""
    if isinstance(value, sem.HttpResponse):
        return {"request": getattr(value, "request", value.what), "status": value.status,
                "headers": sem._header_view(value, sem.IGNORED_HEADERS),
                "body": value.json if value.json is not sem._MISSING else value.text}
    raise TypeError(f"not JSON serializable: {value!r}")


def port_open(port):
    try:
        status, _ = agp.request(port, "GET", "/health", timeout=2)
        return status
    except OSError:
        return None


# ── processes ─────────────────────────────────────────────────────────────

class Node:
    """One agent host: private HOME/state/models/bin, a fake nvidia-smi with
    two GPUs, the fake llama-server on PATH and a managed fake sd-server."""

    def __init__(self, cell, name):
        self.cell = cell
        self.name = name
        self.root = cell.root / name
        self.root.mkdir(mode=0o700)
        for sub in ("state", "home", "declarations", "work", "models", "bin"):
            (self.root / sub).mkdir(mode=0o700)
        for tool in ("id", "stat", "ps", "find"):
            utility = Path("/usr/bin") / tool
            if utility.is_file():
                (self.root / "bin" / tool).symlink_to(utility)
        self.stage()
        self.port = cell.port(f"agent-{name}")
        self.url = f"http://127.0.0.1:{self.port}"
        self.proc = None
        self.engine = None
        self.secret = None
        self.logs = []
        self.vram_rows = []

    def stage(self):
        """Engines, GPUs and models (real_workload.py overrides this)."""
        agp.build_fake_engine(self, self.root / "bin/llama-server", lora=True)
        install = self.root / "home/.witchgrid/sd-server"
        agp.build_fake_engine(self, install / "v1/bin/sd-server", sd=True, lora=True)
        (install / "current").symlink_to(install / "v1")
        agp.stage_inventory(self)
        agp.write_inventory(self, "nvidia.gpus", NODE_GPUS[self.name])
        with (self.root / "models/tiny.gguf").open("wb") as model:
            model.write(gguf_bytes())
            model.truncate(MODEL_BYTES)  # sparse: sized for placement, no disk
        # The fake engine's SSE second frame waits for this gate.
        (self.root / "work/sse-gate").write_text("open")

    def env(self, secret):
        env = {
            "HOME": str(self.root / "home"), "PATH": str(self.root / "bin"),
            "XDG_CONFIG_HOME": str(self.root / "home"), "XDG_DATA_HOME": str(self.root / "home"),
            "TMPDIR": str(self.root), "LANG": "C",
            "WITCHGRID_CP_URL": f"http://127.0.0.1:{self.cell.cp_port}",
            "WITCHGRID_AGENT_URL": self.url,
            "WITCHGRID_AGENT_HOST": "127.0.0.1", "WITCHGRID_AGENT_PORT": str(self.port),
            "WITCHGRID_NODE_ID": self.name, "WITCHGRID_HEARTBEAT_SECONDS": str(HEARTBEAT_S),
            "WITCHGRID_DATA_DIR": str(self.root / "state"),
            "WITCHGRID_LOCAL_SERVICES": str(self.root / "declarations"),
            "WITCHGRID_MODEL_DIR": str(self.root / "models"),
        }
        if secret is not None:
            env["WITCHGRID_SHARED_SECRET"] = secret
        return env

    def start(self, engine, secret=None):
        assert self.proc is None
        self.engine = engine
        self.secret = secret
        binary = self.cell.agent_oracle if engine == "hemlock" else RUST_AGENT
        path = self.root / f"{len(self.logs)}-{engine}.log"
        self.logs.append(path)
        with path.open("wb") as log:
            # Its own session, as systemd starts it: the Rust agent's preflight
            # needs a live process-group leader (rust-agent/README.md), which a
            # detached test runner may not have.
            self.proc = subprocess.Popen([binary], env=self.env(secret), cwd=self.root, stdin=subprocess.DEVNULL,
                                         stdout=log, stderr=log, start_new_session=True)

        def health():
            if self.proc.poll() is not None:
                raise AssertionError(f"{self.name} {engine} agent exited early with {self.proc.returncode}")
            return agp.request(self.port, "GET", "/healthz")[0] == 200
        agp.deadline(health, limit=20)

    def stop(self, *, kill=False):
        if self.proc is None:
            return
        if self.proc.poll() is None:
            if kill:
                self.proc.kill()
            else:
                self.proc.terminate()
            try:
                self.proc.wait(timeout=8)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        self.proc = None

    def call(self, method, path, payload=None):
        headers = {"Authorization": f"Bearer {self.secret}"} if self.secret else {}
        status, _, _, data = cpp.request(self.port, method, path, payload, headers)
        try:
            return status, json.loads(data) if data else None
        except ValueError:
            return status, data.decode("utf-8", "replace")

    def markers(self):
        for marker in (self.root / "work").glob("process-*.json"):
            with contextlib.suppress(FileNotFoundError, ValueError):
                yield json.loads(marker.read_text())

    def launches(self):
        return agp.launch_records(self)

    def rows(self):
        path = self.root / "state/witchgrid-agent.db"
        if not path.exists():
            return []
        db = sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=5)
        try:
            db.row_factory = sqlite3.Row
            return [dict(r) for r in db.execute("select * from services order by rowid")]
        finally:
            db.close()

    def set_vram(self, pids_mb):
        """Fake compute apps: (pid, MB, gpu index) rows for the next probe.
        Rows of processes that have exited are dropped."""
        self.vram_rows = list(pids_mb)
        rows = [(pid, mb, f"GPU-fake-{gpu}") for pid, mb, gpu in pids_mb if Path(f"/proc/{pid}").exists()]
        agp.write_inventory(self, "nvidia.apps", "".join(f"{p}, {mb}, {g}\n" for p, mb, g in rows))
        agp.write_inventory(self, "nvidia.procs", "".join(f"{p}, llama-server, {mb}, {g}\n" for p, mb, g in rows))

    def kill_workloads(self):
        for rec in self.markers():
            with contextlib.suppress(ProcessLookupError, FileNotFoundError, OSError):
                pidfd = os.pidfd_open(rec["pid"])
                try:
                    if agp.stat(rec["pid"])[1:] == agp.marker_identity(rec):
                        signal.pidfd_send_signal(pidfd, signal.SIGKILL)
                finally:
                    os.close(pidfd)
            if re.fullmatch(r"/tmp/witchgrid-[0-9A-F]{32}\.log", rec.get("log") or ""):
                Path(rec["log"]).unlink(missing_ok=True)


class Cell:
    """One matrix cell: a CP (cp_parity.Lab) and one real agent per entry
    of `agent_engines` (two here), on NODES in order."""

    node_class = Node

    def __init__(self, root, cp_engine, agent_engines):
        self.root = root
        self.cp_engine = cp_engine
        self.agent_engines = agent_engines
        self.names = {}
        self.ids = {}
        self.pids = {}
        self.fps = {}
        self.generation = {}
        self.secret = None
        self.agent_oracle = root / "hemlock-agent"
        agp.copy_verified_oracle(self.agent_oracle)
        (root / "cp").mkdir(mode=0o700)
        self.cp = cpp.Lab(root / "cp", "hemlock")  # copies and verifies the CP oracle
        self.cp_oracle = self.cp.binary
        self.cp_port = self.port("cp")
        self.nodes = {name: self.node_class(self, name) for name in NODES[:len(agent_engines)]}

    def port(self, label):
        port = agp.available_port()
        self.names[port] = label
        return port

    # CP lifecycle (cp_parity.Lab owns the process).
    def start_cp(self, engine, secret=None):
        self.cp.engine = engine
        self.cp.binary = self.cp_oracle if engine == "hemlock" else RUST_CP
        env = dict(CP_ENV)
        if secret is not None:
            env["WITCHGRID_SHARED_SECRET"] = secret
        self.cp.start(port=self.cp_port, **env)

    def start(self, secret=None):
        self.secret = secret
        self.start_cp(self.cp_engine, secret)
        for name, engine in zip(NODES, self.agent_engines):
            self.nodes[name].start(engine, secret)

    def close(self):
        with contextlib.ExitStack() as stack:
            stack.callback(self.reap)
            for node in self.nodes.values():
                stack.callback(node.kill_workloads)
            for node in self.nodes.values():
                stack.callback(node.stop)
            stack.callback(self.cp.close)

    def reap(self):
        # We are the subreaper: orphaned workloads become our children.
        expires = time.monotonic() + 5
        while time.monotonic() < expires:
            try:
                pid, _ = os.waitpid(-1, os.WNOHANG)
            except ChildProcessError:
                return
            if pid == 0:
                time.sleep(0.05)

    # HTTP against the CP.
    def headers(self):
        return {"Authorization": f"Bearer {self.secret}"} if self.secret else {}

    def raw(self, method, path, body=None, headers=None, *, timeout=60):
        all_headers = self.headers()
        all_headers.update(headers or {})
        return cpp.request(self.cp_port, method, path, body, all_headers, timeout=timeout)

    def call(self, method, path, body=None, *, timeout=60, headers=None, norm=None):
        """A Reply normalized by `norm` (default Cell.norm) at receipt, so
        label what it names before calling."""
        status, reason, response_headers, data = self.raw(method, path, body, headers, timeout=timeout)
        return Reply(f"{method} {self.norm(path)}", status, response_headers, data, reason=reason,
                     norm=norm or self.norm)

    def scrubbed(self, value):
        """Cell.norm then cp_parity.scrub (layout run ids, durations)."""
        return cpp.scrub(self.norm(value))

    def json(self, method, path, body=None, **kw):
        status, _, _, data = self.raw(method, path, body, **kw)
        return status, json.loads(data) if data else None

    # Normalization.
    def label_service(self, service_id, label, pid=None):
        if service_id:
            self.ids[service_id] = f"<id:{label}>"
        if pid:
            self.pids[pid] = f"<pid:{label}>"

    def norm_text(self, text):
        text = text.replace(str(self.root), "<root>")
        for sid, label in self.ids.items():
            text = text.replace(sid, label)
        text = TIMESTAMP.sub("<ts>", text)
        # One pass over every digit run, resolved by context: a raw PID can
        # equal an allocated port number (CI run 51197571470: "pid
        # <port:wl-image>"), so substitution order must not decide it, and
        # a label already written (e.g. "<pid:chatx#1>") is never rescanned.
        ports = {str(port): f"<port:{name}>" for port, name in self.names.items()}
        pids = {str(pid): label for pid, label in self.pids.items()}

        def number(m):
            digits = m.group(0)
            if digits.startswith("<"):
                return digits
            if PID_CONTEXT.search(text, max(0, m.start() - 16), m.start()):
                order = (pids, ports)  # "pid N", "pid=N", "\"pid\": N", "pgid N"
            else:
                order = (ports, pids)  # "host:N", "--port N", bare numbers
            return next((names[digits] for names in order if digits in names), digits)
        return DIGITS.sub(number, text)

    def norm(self, value, key=None):
        if isinstance(value, dict):
            return {k: self.norm(v, k) for k, v in value.items()}
        if isinstance(value, list):
            return [self.norm(v) for v in value]
        if key in TIME_KEYS and value is not None:
            return "<time>"
        if key in LIVE_KEYS and value is not None:
            return "<live>"
        if key in BUILD_KEYS and isinstance(value, str):
            return "<build>"
        if isinstance(value, bool) or value is None:
            return value
        if key in ("pid", "pgid", "server_pid") and isinstance(value, int):
            return self.pids.get(value, "<pid>")
        if key in ("port", "default_port", "agent_port") and isinstance(value, int):
            return f"<port:{self.names[value]}>" if value in self.names else value
        if isinstance(value, float) and value.is_integer():
            return int(value)
        if isinstance(value, str):
            if key == "log_path":
                return "<log>"
            if key in ("id", "service_id") and value in self.ids:
                return self.ids[value]
            if key in ("profile_fp", "fp") and value in self.fps:
                return self.fps[value]
            return self.norm_text(value)
        return value


@contextlib.contextmanager
def cell(label, cells=CELLS, cell_class=Cell, prefix="witchgrid-interop"):
    cp_engine, agent_engines = cells[label]
    safe = label.replace("/", "_")
    with tempfile.TemporaryDirectory(prefix=f"{prefix}-{safe}-", dir="/tmp") as directory:
        instance = cell_class(Path(directory), cp_engine, agent_engines)
        try:
            yield instance
        except BaseException:
            for path in [instance.cp.log] + [p for n in instance.nodes.values() for p in n.logs]:
                if path is not None and path.exists():
                    print(f"--- {label} {path.name} ---\n{path.read_text(errors='replace')[-3000:]}", flush=True)
            raise
        finally:
            instance.close()


# ── scenario ──────────────────────────────────────────────────────────────

def log_lines(c):
    """A Reply normalizer for a service log body: Cell.norm, then the
    sorted set of lines."""
    def norm(value):
        value = c.norm(value)
        return "\n".join(sorted(set(value.splitlines()))) if isinstance(value, str) else value
    return norm


def must(condition, message):
    if not condition:
        raise AssertionError(message)


def wait(check, message, limit=30):
    try:
        return agp.deadline(check, limit=limit)
    except AssertionError as exc:
        raise AssertionError(f"{message}: {exc}") from None


class HeartbeatMonitor:
    """Worst age of each node's last_seen_at at the CP, sampled every 0.1 s
    while every agent is meant to be up."""

    def __init__(self, c):
        self.c = c
        self.worst = {}
        self.stop_event = threading.Event()
        self.thread = threading.Thread(target=self.sample, daemon=True)

    def sample(self):
        while not self.stop_event.wait(0.1):
            with contextlib.suppress(sqlite3.Error):
                with self.c.cp.db() as db:
                    for row in db.execute("select node_id, (julianday('now') - julianday(last_seen_at)) "
                                          "* 86400 as age from nodes"):
                        node = row["node_id"]
                        self.worst[node] = max(self.worst.get(node, 0.0), row["age"])

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.stop_event.set()
        self.thread.join(timeout=5)
        engines = {name: node.engine for name, node in self.c.nodes.items()}
        print(json.dumps({"heartbeat_worst_age_s": {n: [engines.get(n), round(a, 2)]
                                                    for n, a in self.worst.items()}}), flush=True)
        if exc[0] is None:
            late = {n: a for n, a in self.worst.items() if a >= HEARTBEAT_BOUND_S}
            must(not late, f"heartbeat age reached {HEARTBEAT_BOUND_S} s: {late}")
        return False


class Run:
    """The end-to-end scenario on one cell. Every step appends normalized
    (label, value) pairs; absolute expectations are asserted inline so two
    cells failing the same way never compare equal."""

    def __init__(self, c):
        self.c = c
        self.steps = []
        self.profiles = {}

    def record(self, label, value):
        self.steps.append((label, value))
        return value

    # Listing helpers.
    def services(self):
        status, body = self.c.json("GET", "/services")
        must(status == 200 and isinstance(body, list), f"GET /services: {status} {body}")
        for entry in body:
            self.learn(entry)
        return body

    def learn(self, entry):
        """Label a service by profile and generation the first time it is
        seen, so labels do not depend on agent-generated IDs or PIDs."""
        sid = entry.get("id")
        if isinstance(sid, str) and sid not in self.c.ids:
            profile = entry.get("profile", "?")
            n = self.c.generation[profile] = self.c.generation.get(profile, 0) + 1
            self.c.label_service(sid, f"{profile}#{n}")
        pid = entry.get("pid")
        if isinstance(pid, int) and pid not in self.c.pids and sid in self.c.ids:
            self.c.pids[pid] = self.c.ids[sid].replace("<id:", "<pid:")

    def running(self, profile):
        return [e for e in self.services() if e.get("profile") == profile and e.get("alive")]

    def view(self, entries, keys=("id", "profile", "node_id", "port", "pid", "gpus", "state", "alive",
                                    "binary", "profile_fp", "vram_mb", "vram_total_mb", "stale")):
        rows = [{k: e.get(k, "<absent>") for k in keys} for e in entries]
        return sorted((self.c.norm(r) for r in rows), key=lambda r: json.dumps(r, sort_keys=True))

    def nodes(self):
        status, body = self.c.json("GET", "/nodes")
        must(status == 200, f"GET /nodes: {status}")
        return body

    def node_view(self):
        out = []
        for n in sorted(self.nodes(), key=lambda n: n["node_id"]):
            hw = n.get("hardware") or {}
            out.append(self.c.norm({
                "node_id": n["node_id"], "role": n.get("role"), "agent_url": n.get("agent_url"),
                "state": n.get("state"), "auto_restart": n.get("auto_restart"),
                "local_services": n.get("local_services"), "runtime": n.get("runtime"),
                "gpus": hw.get("gpus"), "disks": hw.get("disks"), "cpu_cores": hw.get("cpu_cores"),
                "ram_total_mb": hw.get("ram_total_mb"), "hostname": n.get("hostname"),
                "agent_version_kind": type(n.get("agent_version")).__name__,
            }))
        return out

    def metrics_nodes(self):
        status, _, _, data = self.c.raw("GET", "/metrics")
        must(status == 200, f"/metrics {status}")
        lines = [ln for ln in data.decode().splitlines()
                 if ln.startswith(("witchgrid_node", "witchgrid_nodes")) and not ln.startswith("#")]
        out = []
        for line in lines:
            name, _, value = line.rpartition(" ")
            if "age" in name or "seconds" in name or "last_seen" in name:
                value = "<age>"
            if "cpu_temp" in name or "ram_free" in name:
                value = "<live>"  # host readings, sampled at different moments
            out.append(f"{self.c.norm_text(name)} {value}")
        return sorted(out)

    def html(self, path):
        """A dashboard fragment: status, Content-Type and the HTML HTMX swaps
        in, compared as text after normalizing ages and live readings."""
        def norm(text):
            text = AGE.sub("<age>", self.c.norm_text(text))
            # Host CPU temperature and free RAM bars: live readings.
            text = re.sub(r'class="spark spark-\w+"', 'class="spark <live>"', text)  # host CPU/RAM history
            return LIVE_BAR.sub(r'\1<live>"></div></div><span class="gpu-mem"><live></span>', text)
        return self.c.call("GET", path, norm=lambda v: norm(v) if isinstance(v, str) else self.c.norm(v))

    # Steps.
    def boot(self):
        c = self.c
        wait(lambda: sorted(n["node_id"] for n in self.nodes()) == list(NODES), "both agents register")
        wait(lambda: all(n.get("runtime") for n in self.nodes()), "runtime advertised")
        # GET /nodes sorts by registered_at (1 s resolution): pin the order.
        for age, node in enumerate(("node-a", "node-b")):
            c.cp.execute("update nodes set registered_at = ? where node_id = ?",
                         (f"2000-01-01 00:00:{59 - age:02d}", node))
        self.record("1.nodes", self.node_view())
        self.record("1.node-order", [n["node_id"] for n in self.nodes()])
        self.record("1.state", c.call("GET", "/api/state"))
        self.record("1.metrics", self.metrics_nodes())
        ui = self.html("/ui/nodes")
        # A Rust agent reports its own build (witchgrid-rust-agent/x.y.z).
        # v0.9.7 badges it as version drift against 0.9.7; the Rust CP
        # compares it with its own version (same crates, same version), so
        # neither a Rust agent nor a v0.9.7 one is badged there (C88, #70).
        # Asserted per CP engine; the recorded value is the same on both.
        drift = len(DRIFT_BADGE.findall(ui.text))
        rust_agents = sum(node.engine == "rust" for node in c.nodes.values())
        expected = rust_agents if c.cp_engine == "hemlock" else 0
        self.record("1.ui-drift-badges-as-expected-per-cp-c88", drift == expected)
        ui.text = AGENT_LABEL.sub("agent <build></span>", DRIFT_BADGE.sub("", ui.text))
        self.record("1.ui-nodes", ui)

    def define_profiles(self):
        c = self.c
        ports = {n: c.port(f"wl-{n}") for n in ("chat", "chatx", "image", "chat-moved")}
        self.ports = ports
        self.profiles = {
            "chat": {"binary": "llama-server", "intent": {"context": 65536, "gpu_layers": 99},
                     "model_alias": "tiny", "default_port": ports["chat"], "context": 65536, "kv_type": "f16"},
            "chatx": {"binary": "llama-server", "intent": {"context": 2048, "flash_attention": True},
                      "extra_flags": ["--jinja"], "model_alias": "tiny", "default_port": ports["chatx"],
                      "context": 2048, "kv_type": "f16"},
            "image": {"binary": "sd-server", "model_alias": "tiny", "default_port": ports["image"],
                      "context": 512, "kv_type": "f16"},
        }
        for name, profile in self.profiles.items():
            self.record(f"2.create-{name}", c.call("POST", "/api/profiles", {"name": name, "profile": profile}))
            c.fps[cpp.fingerprint(profile)] = f"<fp:{name}>"
        wait(lambda: len(c.json("GET", "/api/catalog")[1] or []) == 1 and
             len(c.json("GET", "/api/catalog")[1][0]["on_nodes"]) == 2, "catalog from both agents")
        catalog = c.call("GET", "/api/catalog")
        for item in catalog["body"]:
            item["on_nodes"] = sorted(item["on_nodes"], key=lambda n: n["node_id"])
        self.record("2.catalog", catalog)
        self.record("2.capabilities", c.call("GET", "/api/capabilities"))
        self.record("2.profile-chatx", c.call("GET", "/api/profiles/chatx"))

    def spawn(self):
        c = self.c
        bodies = {"chat": {"profile": "chat"},
                  "chatx": {"profile": "chatx", "node_id": "node-a", "gpus": [1]},
                  "image": {"profile": "image", "node_id": "node-b", "gpus": [0]}}
        self.ids = {}
        for name, body in bodies.items():
            status, reply = c.json("POST", "/services", body)
            must(status == 201, f"spawn {name}: {status} {reply}")
            self.ids[name] = (reply["node_id"], reply["id"])
            c.label_service(reply["id"], f"{name}#1", reply.get("pid"))
            c.generation[name] = 1
            self.record(f"3.spawn-{name}", c.norm(reply))
        # sd-server is ready when GET /sdapi/v1/options answers (both CPs'
        # health_path_for); the fake sd-server records the probe.
        for name in ("chat", "chatx", "image"):
            ready = wait(lambda: (r := c.json("GET", f"/api/ready/{name}"))[1].get("ready") and r, f"{name} ready")
            self.record(f"3.ready-{name}", c.norm(ready[1]))
        self.record("3.image-requests", self.workload_requests("image"))
        for name in self.profiles:
            self.record(f"3.resolve-{name}", c.call("GET", f"/resolve/{name}"))
        chat = {"messages": [{"role": "user", "content": "hi"}]}
        for name in ("chat", "chatx"):
            buffered = c.call("POST", f"/v1/llama/{name}/v1/chat/completions", chat)
            must(buffered["status"] == 200, f"buffered chat via CP: {buffered}")
            self.record(f"3.chat-{name}", buffered)
            # The SSE frames as the client parses them: exact text, not
            # normalized (the fake engine's frames hold no run-specific value).
            sse = c.call("POST", f"/v1/llama/{name}/v1/chat/completions", dict(chat, stream=True),
                         norm=lambda v: v)
            must(sse.status == 200 and sse.body.endswith(b"data: [DONE]\n\n"), f"SSE via CP: {sse!r}")
            self.record(f"3.sse-{name}", sse)
        for name in self.profiles:
            status, body = agp.request(self.ports[name], "GET", "/health")
            must(status == 200, f"direct {name}: {status}")
            self.record(f"3.direct-{name}", [status, body])
        status, data = agp.request(self.ports["chat"], "POST", "/v1/chat/completions", chat)
        self.record("3.direct-chat-completion", [status, data])
        self.record("3.services", self.view(self.services()))
        launches = {name: sorted(self.c.norm_text(json.dumps(rec["argv"])) for rec in node.launches().values())
                    for name, node in c.nodes.items()}
        self.record("3.launch-argv", launches)

    def workload_requests(self, name):
        """Distinct (method, target) pairs the running `name` workload has
        received, from the fake engine's per-request records."""
        node, sid = self.ids[name]
        pid = self.pid_of(name)
        seen = set()
        for path in (self.c.nodes[node].root / "work").glob(f"request-{pid}-*.json"):
            with contextlib.suppress(FileNotFoundError, ValueError):
                rec = json.loads(path.read_text())
                seen.add(f"{rec['method']} {rec['target']}")
        return sorted(seen)

    def pid_of(self, name):
        node, sid = self.ids[name]
        for entry in self.services():
            if entry.get("id") == sid:
                return entry["pid"]
        raise AssertionError(f"{name} not listed")

    def heartbeat(self):
        c = self.c
        sizes = {"chat": (2048, 0), "chatx": (1024, 1), "image": (3072, 0)}
        per_node = {n: [] for n in NODES}
        for name, (mb, gpu) in sizes.items():
            per_node[self.ids[name][0]].append((self.pid_of(name), mb, gpu))
        for name, rows in per_node.items():
            c.nodes[name].set_vram(rows)

        def measured():
            listing = {e["id"]: e for e in self.services()}
            return all((listing.get(self.ids[n][1]) or {}).get("vram_total_mb") == mb for n, (mb, _) in sizes.items())
        wait(measured, "measured VRAM reaches the CP listing", limit=30)
        self.record("4.services", self.view(self.services()))

        def rows():
            with c.cp.db() as db:
                return [dict(r) for r in db.execute(
                    "select key, fp, node_id, gpus_json, vram_json, total_mb, est_mb from profile_vram order by key")]
        wait(lambda: len(rows()) == 3, "profile_vram rows for the three profiles", limit=30)
        out = c.norm(rows())
        for r in out:
            r["fp"] = c.fps.get(r["fp"], r["fp"]) if isinstance(r["fp"], str) else r["fp"]
        self.record("4.profile_vram", out)
        # Wait a heartbeat so every node's GPU view reflects the samples.
        wait(lambda: all(any(g.get("services_mb") for g in (n.get("hardware") or {}).get("gpus", []))
                         for n in self.nodes()), "per-GPU services_mb on both nodes")
        self.record("4.nodes", self.node_view())

    def settings(self):
        c = self.c
        node = c.nodes["node-b"]
        for value in (False, True):
            self.record(f"5.put-{value}", c.call("PUT", "/api/nodes/node-b/auto-restart", {"auto_restart": value}))
            status, settings = node.call("GET", "/settings")
            must(status == 200, f"agent settings {status}")
            self.record(f"5.agent-settings-{value}", c.norm({"auto_restart": settings.get("auto_restart")}))
            wait(lambda: [n for n in self.nodes() if n["node_id"] == "node-b"][0].get("auto_restart") is value,
                 "node auto_restart refreshed by heartbeat")
            # The toggle is PUT-only. Fixed release defect C79 #30
            # (rust-agent/DEVIATIONS.md): the release answers this GET 400
            # "bad json" (#70), the Rust CP 405 with Allow: PUT. Asserted
            # per CP here; the step records what both share: refused,
            # nothing changed.
            reply = c.call("GET", "/api/nodes/node-b/auto-restart")
            if c.cp_engine == "rust":
                must((reply["status"], reply.header("allow")) == (405, "PUT")
                     and reply["body"]["error"].startswith("method not allowed: GET "),
                     f"Rust CP GET auto-restart: {reply['status']} {reply['body']}")
            else:
                must((reply["status"], reply["body"]) == (400, {"error": "bad json"}),
                     f"v0.9.7 CP GET auto-restart: {reply['status']} {reply['body']}")
            kept = [n for n in self.nodes() if n["node_id"] == "node-b"][0].get("auto_restart")
            self.record(f"5.get-{value}", {"refused": 400 <= reply["status"] < 500, "auto_restart": kept})

    def logs_and_stop(self):
        c = self.c
        node, sid = self.ids["chatx"]
        # The log tail as the dashboard shows it: status, Content-Type and
        # the set of normalized lines (the PID resolves by context to the
        # chatx label, so a PID equal to a port number cannot flip it; CI run
        # 51197571470). Line order and repeats between the engine's own
        # writes are incidental.
        self.record("6.log", c.call("GET", f"/services/log/{node}/{sid}", norm=log_lines(c)))
        reply = c.call("POST", "/services/stop", {"id": sid, "node_id": node, "grace_s": 2})
        must(reply["status"] in (200, 204), f"stop: {reply}")
        self.record("6.stop", reply)
        wait(lambda: port_open(self.ports["chatx"]) is None, "chatx workload gone")
        self.refresh_vram()
        self.record("6.services", self.view(self.services()))
        self.record("6.agent-rows", self.agent_rows())

    def refresh_vram(self):
        for node in self.c.nodes.values():
            node.set_vram(node.vram_rows)

    def agent_rows(self, *, running_only=False):
        # running_only: a v0.9.7 agent prunes stopped rows on its own
        # schedule, so only running rows are stable across a swap window.
        out = {}
        for name, node in self.c.nodes.items():
            rows = [r for r in node.rows() if not running_only or r.get("state") == "running"]
            out[name] = sorted((self.c.norm({"id": r["id"], "profile": r.get("profile"), "state": r.get("state"),
                                             "port": r.get("port")}) for r in rows),
                               key=lambda r: json.dumps(r, sort_keys=True))
        return out

    def autospawn(self):
        c = self.c
        node, sid = self.ids["chat"]
        reply = c.call("POST", "/services/stop", {"id": sid, "node_id": node})
        must(reply["status"] in (200, 204), f"stop chat: {reply}")
        self.record("7.stop-chat", reply)
        wait(lambda: port_open(self.ports["chat"]) is None, "chat workload gone")
        self.refresh_vram()
        self.record("7.ready-before", c.call("GET", "/api/ready/chat"))
        served = c.call("POST", "/v1/llama/chat/v1/chat/completions",
                        {"messages": [{"role": "user", "content": "again"}]}, timeout=120)
        must(served["status"] == 200, f"auto-spawn serve: {served}")
        self.record("7.autospawn-served", served)
        fresh = self.running("chat")
        must(len(fresh) == 1, f"one auto-spawned chat: {fresh}")
        self.ids["chat"] = (fresh[0]["node_id"], fresh[0]["id"])
        self.record("7.services", self.view(self.services()))

    def layout(self):
        """One same-node move (chat to its node's other GPU, same port:
        stop, then start) and one start on the other node (chatx), applied
        with confirm. Then the duplicate-instance plan (a defect shared by
        both CPs, see rust-cp/PARITY.md "Fleet interop")."""
        c = self.c
        home = self.ids["chat"][0]
        other = "node-b" if home == "node-a" else "node-a"
        must(home == "node-a", f"auto-spawn placed chat on {home}")
        self.record("8.layout", c.call("GET", "/api/layout", norm=c.scrubbed))
        desired = [{"profile": "chat", "node_id": home, "gpus": [1]},
                   {"profile": "image", "node_id": "node-b", "gpus": [0]},
                   {"profile": "chatx", "node_id": other, "gpus": [1]}]
        plan = c.call("POST", "/api/layout/plan", {"desired": desired}, norm=c.scrubbed)
        must(plan["status"] == 200 and plan["body"].get("ok"), f"plan: {plan!r}")
        self.record("8.plan", plan)
        # Normalized (not scrubbed) first: the raw run id is needed below.
        apply = c.call("POST", "/api/layout/apply", {"desired": desired, "confirm": True, "wait_s": 1,
                                                     "health_timeout_s": 30}, timeout=150)
        must(apply["status"] in (200, 202), f"apply: {apply!r}")
        run_id = apply["body"].get("run_id") if isinstance(apply["body"], dict) else None
        must(run_id, f"apply run id: {apply!r}")
        apply["body"] = cpp.scrub({k: v for k, v in apply["body"].items() if k in ("run_id", "status", "note", "ok")})
        self.record("8.apply", apply)
        last = []

        def finished():
            status, body = c.json("GET", f"/api/layout/runs/{run_id}")
            last[:] = [status, body]
            return status == 200 and body.get("status") != "running" and body
        run = wait(finished, f"layout run finishes (last {last})", limit=150)
        must(run.get("status") == "done", f"layout run: {json.dumps(run)}")
        self.services()  # label the services the run started
        steps = [{k: e.get(k) for k in ("n", "op", "profile", "node_id", "gpus", "port", "ok", "error")}
                 for e in run.get("log", [])]
        self.record("8.run", cpp.scrub(c.norm({"status": run.get("status"), "log": steps,
                                                "plan": run.get("plan")})))
        wait(lambda: port_open(self.ports["chat"]) == 200 and port_open(self.ports["chatx"]) == 200,
             "moved chat and started chatx serve")
        for entry in self.running("chat") + self.running("chatx"):
            self.ids[entry["profile"]] = (entry["node_id"], entry["id"])
        self.record("8.services", self.view(self.services()))
        self.record("8.chat-via-cp", c.call("POST", "/v1/llama/chat/v1/chat/completions",
                                            {"messages": [{"role": "user", "content": "moved"}]}))
        # Two live instances of one profile on one node, one of them already
        # at the target: both CPs plan to stop the other (agents list the
        # newest instance first). Recorded and compared; the cross-node case
        # follows in cross_node_move (C89).
        moved = self.ports["chat-moved"]
        dup = c.json("POST", "/services", {"profile": "chat", "node_id": home, "gpus": [0], "port": moved,
                                           "ignore_pin": True})
        must(dup[0] == 201, f"duplicate chat: {dup}")
        wait(lambda: port_open(moved) == 200, "duplicate chat serves")
        self.services()
        target = [{"profile": "chat", "node_id": home, "gpus": [0], "port": moved}]
        plan = c.call("POST", "/api/layout/plan", {"desired": target, "pin": False})
        self.record("8.duplicate-plan", cpp.scrub({"status": plan["status"], "error": plan["body"].get("error"),
                                                   "steps": [
            {k: s.get(k) for k in ("op", "profile", "node_id", "gpus", "port", "service_id", "reason")}
            for s in plan["body"].get("steps", [])]}))
        stop = c.call("POST", "/services/stop", {"id": dup[1]["id"], "node_id": home})
        must(stop["status"] in (200, 204), f"stop duplicate: {stop}")
        wait(lambda: port_open(moved) is None, "duplicate chat gone")
        self.refresh_vram()
        self.cross_node_move(home, other)

    def cross_node_move(self, home, other):
        """C89 (#70), with a small profile (chatm) that fits on either node.

        Unpinned catalog placement: v0.9.7 takes the first fitting node in
        node_models rowid order, which every heartbeat rewrites, so with two
        fitting nodes its choice follows heartbeat phase. The Rust CP ranks
        nodes by registered_at (never touched by a heartbeat; boot pins
        node-b as the first registered), then node_id: the preview names the
        same node across heartbeats and the spawn lands where it said. Asserted on Rust; on v0.9.7 the
        choices are only printed.

        Cross-node move with two live instances: two chatm copies on `home`,
        layout wants one on `other`. The Rust apply stops the extra copy,
        starts the new one on `other` before stopping the last old one
        (make before break) and ends `done`, after which the plan is a
        no-op. v0.9.7 keys the profile to its first listed instance, so once
        the new copy serves it plans to stop that copy as an extra and start
        it again (its apply loops until the 60-step cap, then rolls back):
        that plan is recorded in the mid-move state instead of applied.

        Every chatm instance is stopped before the step ends, so later steps
        see the same fleet on both CPs."""
        c = self.c
        ports = {n: c.port(f"wl-{n}") for n in ("chatm-a0", "chatm-a1", "chatm-b")}
        profile = {"binary": "llama-server", "intent": {"context": 2048}, "model_alias": "tiny",
                   "default_port": ports["chatm-a0"], "context": 2048, "kv_type": "f16"}
        created = c.call("POST", "/api/profiles", {"name": "chatm", "profile": profile})
        must(created["status"] == 201, f"create chatm: {created!r}")
        c.fps[cpp.fingerprint(profile)] = "<fp:chatm>"
        self.record("8c.create-chatm", created)

        # (a) Both nodes fit: preview across heartbeats, then spawn.
        def rowid_order():
            with c.cp.db() as db:
                return [r["node_id"] for r in db.execute(
                    "select node_id from node_models where alias = 'tiny' order by rowid")]
        previews, orders = [], []
        for _ in range(4):
            status, body = c.json("POST", "/api/placement_preview", {"profile_name": "chatm"})
            must(status == 200 and body.get("ok") is True, f"chatm preview: {status} {body}")
            previews.append(body["node_id"])
            orders.append(rowid_order())
            time.sleep(HEARTBEAT_S * 1.5)
        status, spawned = c.json("POST", "/services", {"profile": "chatm"})
        must(status == 201, f"unpinned chatm spawn: {status} {spawned}")
        wait(lambda: port_open(ports["chatm-a0"]) == 200, "unpinned chatm serves")
        print(json.dumps({"cell_cp": c.cp_engine, "c89_previews": previews, "c89_spawned_on": spawned["node_id"],
                          "c89_node_models_rowid_orders": orders}), flush=True)
        if c.cp_engine == "rust":
            with c.cp.db() as db:
                oldest = db.execute("select node_id from nodes order by registered_at, node_id").fetchone()[0]
            must(oldest == "node-b", f"boot pins node-b as registered first: {oldest}")
            must(previews == [oldest] * len(previews), f"Rust preview follows heartbeats: {previews} {orders}")
            must(spawned["node_id"] == previews[-1], f"Rust spawn {spawned['node_id']} != preview {previews}")
        self.record("8c.unpinned-both-fit-as-expected-per-cp-c89", True)
        self.stop_all("chatm")

        # (b) Two live instances on `home`, moved to `other`.
        sids = {}
        for gpu, key in ((0, "chatm-a0"), (1, "chatm-a1")):
            status, reply = c.json("POST", "/services", {"profile": "chatm", "node_id": home, "gpus": [gpu],
                                                         "port": ports[key], "ignore_pin": True})
            must(status == 201, f"chatm on {home} GPU {gpu}: {status} {reply}")
            sids[key] = reply["id"]
            wait(lambda: port_open(ports[key]) == 200, f"chatm {key} serves")
        self.services()
        target = [{"profile": "chatm", "node_id": other, "gpus": [0], "port": ports["chatm-b"]}]

        def plan_steps():
            plan = c.json("POST", "/api/layout/plan", {"desired": target, "pin": False})
            must(plan[0] == 200 and plan[1].get("ok"), f"chatm plan: {plan}")
            return plan[1]
        if c.cp_engine == "rust":
            first = plan_steps()
            moves = [(s["op"], s["node_id"], s.get("service_id"), s.get("reason")) for s in first["steps"]]
            status, apply = c.json("POST", "/api/layout/apply", {"desired": target, "pin": False, "confirm": True,
                                                                 "wait_s": 1, "health_timeout_s": 30}, timeout=150)
            must(status in (200, 202) and apply.get("run_id"), f"chatm apply: {status} {apply}")
            last = []

            def finished():
                status, body = c.json("GET", f"/api/layout/runs/{apply['run_id']}")
                last[:] = [status, body]
                return status == 200 and body.get("status") != "running" and body
            run = wait(finished, f"chatm layout run finishes (last {last})", limit=150)
            log = [(e.get("op"), e.get("node_id"), e.get("ok")) for e in run.get("log", [])]
            must(run.get("status") == "done" and (run.get("result") or {}).get("ok", True) is not False,
                 f"Rust cross-node move did not converge: {json.dumps(run)}")
            must(log == [("stop", home, True), ("start", other, True), ("stop", home, True)],
                 f"Rust cross-node move steps: {log} (first plan {moves})")
            must(not any("error" in e for e in run.get("log", [])), f"Rust run errors: {run.get('log')}")
            starts = [s for s in run.get("plan", {}).get("steps", []) if s.get("op") == "start"]
            must(len(starts) == 1 and starts[0].get("make_before_break") is True,
                 f"Rust move is make-before-break: {run.get('plan')}")
            left = self.running("chatm")
            must([(e["node_id"], e["gpus"], e["port"]) for e in left] == [(other, [0], ports["chatm-b"])],
                 f"Rust leaves one chatm on {other}: {left}")
            after = plan_steps()
            must(after.get("noop") is True and after.get("steps") == [] and after.get("unchanged") == ["chatm"],
                 f"Rust plan after the move: {after}")
        else:
            # The mid-move state: the new copy serves on `other`.
            status, reply = c.json("POST", "/services", {"profile": "chatm", "node_id": other, "gpus": [0],
                                                         "port": ports["chatm-b"], "ignore_pin": True})
            must(status == 201, f"chatm on {other}: {status} {reply}")
            wait(lambda: port_open(ports["chatm-b"]) == 200, "chatm on the target serves")
            self.services()
            plan = plan_steps()
            steps = [{k: s.get(k) for k in ("op", "node_id", "gpus", "port", "service_id", "reason")}
                     for s in plan.get("steps", [])]
            print(json.dumps({"cell_cp": c.cp_engine, "c89_mid_move_plan": c.norm(steps)}), flush=True)
        self.record("8c.cross-node-move-as-expected-per-cp-c89", True)
        self.stop_all("chatm")

    def stop_all(self, profile):
        """Stop every running instance of `profile` and wait for its ports."""
        c = self.c
        for entry in self.running(profile):
            reply = c.call("POST", "/services/stop", {"id": entry["id"], "node_id": entry["node_id"]})
            must(reply["status"] in (200, 204), f"stop {profile}: {reply!r}")
            wait(lambda: port_open(entry["port"]) is None, f"{profile} on {entry['port']} gone")
        wait(lambda: not self.running(profile), f"no {profile} listed")
        self.refresh_vram()

    def image_autospawn(self):
        """The sd-server profile, pinned by the layout apply, stopped and
        brought back by an inference request: the pinned auto-spawn waits
        on /sdapi/v1/options before proxying."""
        c = self.c
        status, profile = c.json("GET", "/api/profiles/image")
        must(status == 200 and (profile.get("pin") or {}).get("node_id") == "node-b", f"image pin: {profile}")
        self.record("8b.image-pin", c.norm(profile["pin"]))
        node, sid = self.ids["image"]
        stop = c.call("POST", "/services/stop", {"id": sid, "node_id": node})
        must(stop["status"] in (200, 204), f"stop image: {stop}")
        wait(lambda: port_open(self.ports["image"]) is None, "image workload gone")
        self.refresh_vram()
        self.record("8b.ready-before", c.call("GET", "/api/ready/image"))
        served = c.call("GET", "/v1/llama/image/sdapi/v1/options", timeout=120)
        must(served["status"] == 200 and served["body"] == {"sd_model_checkpoint": "tiny.gguf"},
             f"image auto-spawn: {served}")
        self.record("8b.autospawn-served", served)
        fresh = self.running("image")
        must(len(fresh) == 1 and fresh[0]["node_id"] == "node-b", f"one auto-spawned image: {fresh}")
        self.ids["image"] = ("node-b", fresh[0]["id"])
        self.record("8b.ready-after", c.call("GET", "/api/ready/image"))
        requests = self.workload_requests("image")
        must(requests == ["GET /sdapi/v1/options"], f"image probes: {requests}")
        self.record("8b.image-requests", requests)
        self.record("8b.services", self.view(self.services()))

    def workloads(self):
        out = {}
        for entry in self.services():
            if entry.get("alive"):
                out[self.c.ids.get(entry["id"], "?")] = port_open(entry["port"])
        return out

    def launch_count(self):
        return {name: len(node.launches()) for name, node in self.c.nodes.items()}

    def converged(self, before):
        def same():
            return self.view(self.services()) == before and all(
                n.get("state") == "active" for n in self.nodes())
        return same

    def swap_agent(self):
        c = self.c
        node = c.nodes["node-b"]
        first = node.engine
        other = "rust" if first == "hemlock" else "hemlock"
        before = self.view(self.services())
        launches = self.launch_count()
        rows = self.agent_rows(running_only=True)
        for engine in (other, first):
            node.stop()
            reachable = self.workloads()
            must(all(v == 200 for v in reachable.values()), f"direct traffic with no agent: {reachable}")
            node.start(engine, c.secret)
            wait(self.converged(before), f"CP view converges after node-b -> {engine}", limit=40)
            time.sleep(2.5)  # several watchdog ticks: nothing may relaunch
            must(self.launch_count() == launches, f"no relaunch after swap to {engine}")
            now = self.agent_rows(running_only=True)
            must(now == rows, f"agent rows unchanged after swap to {engine}: before {rows} after {now}")
            self.record(f"9.agent-{engine == first and 'back' or 'swapped'}",
                        {"services": self.view(self.services()), "workloads": self.workloads()})

    def swap_cp(self):
        c = self.c
        first = c.cp_engine
        other = "rust" if first == "hemlock" else "hemlock"
        before = self.view(self.services())
        launches = self.launch_count()
        rows = self.agent_rows(running_only=True)
        for engine in (other, first):
            c.cp.stop()
            c.start_cp(engine, c.secret)
            wait(self.converged(before), f"CP view converges after CP -> {engine}", limit=40)
            time.sleep(2.5)
            must(self.launch_count() == launches, f"no spawn after CP swap to {engine}")
            must(self.agent_rows(running_only=True) == rows, f"no stop after CP swap to {engine}")
            self.record(f"9.cp-{engine == first and 'back' or 'swapped'}",
                        {"services": self.view(self.services()), "workloads": self.workloads(),
                         "nodes": self.node_view()})

    def agent_down(self):
        c = self.c
        c.nodes["node-a"].stop(kill=True)
        # Still live (seen < STALE_S ago) but unreachable: cached rows.
        status, _, headers, data = c.raw("GET", "/services")
        live = [n for n in c.json("GET", "/api/state")[1]["nodes"] if n["node_id"] == "node-a"][0]["up"]
        self.record("10.services-unreachable", {
            "status": status, "node-a-up": live, "stale-header": headers.get("x-witchgrid-stale"),
            "unreachable-header": c.norm_text(headers.get("x-witchgrid-unreachable") or ""),
            "rows": self.view(json.loads(data))})

        def stale():
            state = c.json("GET", "/api/state")[1]
            return any(n["node_id"] == "node-a" and not n.get("up") for n in state.get("nodes", []))
        wait(stale, "node-a goes stale", limit=STALE_S + 20)
        self.record("10.state", c.call("GET", "/api/state"))
        self.record("10.nodes", self.node_view())
        status, _, headers, data = c.raw("GET", "/services")
        self.record("10.services", {"status": status, "stale-header": headers.get("x-witchgrid-stale"),
                                    "rows": self.view(json.loads(data))})
        self.record("10.metrics", self.metrics_nodes())

    def scenario(self, *, through=10):
        steps = [self.boot, self.define_profiles, self.spawn, self.heartbeat, self.settings,
                 self.logs_and_stop, self.autospawn, lambda: (self.layout(), self.image_autospawn()),
                 lambda: (self.swap_agent(), self.swap_cp()),
                 self.agent_down]
        self.c.start(SECRET)
        # Steps 1-8 keep every agent and the CP up: monitor heartbeats there.
        with HeartbeatMonitor(self.c):
            for step in steps[:min(through, 8)]:
                step()
        for step in steps[8:through]:
            step()
        return self.steps


def run_cell(label, **kw):
    with cell(label) as c:
        return Run(c).scenario(**kw)


# Intentional fixes (rust-agent/DEVIATIONS.md) where a Rust CP answers a
# step differently from v0.9.7 on purpose, as cp_parity.py's mark_split:
# each side's value of `field` is pinned exactly (the release keeps its
# defect, Rust shows the fix) and every other part of the step is still
# compared. C82 #25: a spawn reply's `device` follows the `gpus` sent
# (non-empty => "gpu"); v0.9.7 reads intent.gpu_layers alone and answers
# "cpu" for chatx (gpus [1]) and image (gpus [0]), which have none. The
# split holds only when both replies' `gpus` (what the CP sent the agent)
# are the same non-empty list; otherwise the step is compared whole.
C82_DEVICE = {"defect": "C82 #25", "request": "POST /services", "field": "device",
              "release": "cpu", "rust": "gpu"}
# Steps of the Matrix scenario a Rust CP splits (cells whose CP is Rust).
MATRIX_SPLITS = {"3.spawn-chatx": C82_DEVICE, "3.spawn-image": C82_DEVICE}


def split_body(value):
    """The JSON object a split pins a field of: a Reply's parsed body or a
    recorded dict; None for anything else."""
    if isinstance(value, sem.HttpResponse):
        return value.json if isinstance(value.json, dict) else None
    return value if isinstance(value, dict) else None


def without_field(value, field):
    """`value` (a Reply or a dict) with `field` dropped from its JSON body."""
    if isinstance(value, sem.HttpResponse):
        out = copy.copy(value)
        out.json = {k: v for k, v in value.json.items() if k != field}
        return out
    return {k: v for k, v in value.items() if k != field}


def split_step(key, base, value, mark):
    """(baseline, other) for comparing the rest of a split step, after
    checking the pinned pair; raises AssertionError naming the defect when
    either side is not exactly what the mark expects."""
    where = f"{key} ({mark['defect']} split)"
    field = mark["field"]
    for side, step in (("release", base), ("rust", value)):
        if isinstance(step, sem.HttpResponse) and not str(step.request).startswith(mark["request"]):
            raise AssertionError(f"{where}: {side} step is {step.request}, not {mark['request']}")
    want_body, got_body = split_body(base), split_body(value)
    if want_body is None or got_body is None:
        raise AssertionError(f"{where}: no JSON object to split: {base!r} vs {value!r}")
    gpus = want_body.get("gpus")
    if not (isinstance(gpus, list) and gpus and got_body.get("gpus") == gpus):
        return base, value  # no non-empty gpus sent on both sides: compared whole
    for side, body in (("release", want_body), ("rust", got_body)):
        got, want = body.get(field, "<absent>"), mark[side]
        if type(got) is not type(want) or got != want:
            raise AssertionError(f"{where}: {side} {field} {got!r} != {want!r} (gpus sent {gpus})")
    return without_field(base, field), without_field(value, field)


def step_differences(baseline, other, splits=None):
    """{step label: reason} for every step of `other` not semantically equal
    to the baseline's. sem.assert_parity walks the recorded trees: Reply
    leaves go through sem.assert_semantically_equal (default options: PIDs,
    ports and timestamps left unlabelled by Cell.norm only need the right
    type; error-message text is not compared), every other leaf must have
    the same type and be == (strict_types: True vs 1 fails as in JSON).
    `splits` maps a step label to an intentional-fix mark (C82_DEVICE):
    that step's pinned field must be exactly the mark's per-side value and
    the rest of the step is compared as above (split_step)."""
    base = dict(baseline)
    splits = splits or {}
    failures = {}
    for key, value in other:
        try:
            want = base[key]
            if key in splits:
                want, value = split_step(key, want, value, splits[key])
            sem.assert_parity(want, value, path=str(key), strict_types=True)
        except AssertionError as exc:
            failures[key] = str(exc)
    return failures


def compare(test, baseline, other, label, splits=None):
    base = dict(baseline)
    test.assertEqual([k for k, _ in other], [k for k, _ in baseline], f"{label}: step labels")
    if splits:
        test.assertLessEqual(set(splits), set(base), f"{label}: split steps recorded")
    failures = step_differences(baseline, other, splits)
    for key, value in other:
        if key in failures:
            print(json.dumps({"cell": label, "step": key, "difference": failures[key].split("\nexpected ")[0],
                              "baseline": base[key], "cell_value": value}, sort_keys=True, default=describe),
                  flush=True)
    test.assertEqual(list(failures), [], f"{label}: steps differing from {BASELINE}")
    return dict(other)


class Matrix(unittest.TestCase):
    """Each Rust-containing cell runs all ten steps and must equal the
    all-v0.9.7 baseline step by step (see compare)."""
    maxDiff = None
    baseline = None

    @classmethod
    def base(cls):
        if Matrix.baseline is None:
            Matrix.baseline = run_cell(BASELINE)
        return Matrix.baseline

    def check(self, label):
        splits = MATRIX_SPLITS if CELLS[label][0] == "rust" else None
        compare(self, self.base(), run_cell(label), label, splits)

    def test_0_baseline_all_v097(self):
        steps = dict(self.base())
        self.assertEqual(steps["1.node-order"], ["node-a", "node-b"])
        self.assertTrue(steps["1.ui-drift-badges-as-expected-per-cp-c88"])

    def test_cp_rust_agents_v097(self):
        self.check("cp-rust/agents-hemlock")

    def test_cp_v097_agents_rust(self):
        self.check("cp-hemlock/agents-rust")

    def test_cp_rust_agents_rust(self):
        self.check("cp-rust/agents-rust")

    def test_cp_v097_agents_mixed(self):
        # node-a: v0.9.7 agent, node-b: Rust agent (CELLS).
        self.check("cp-hemlock/agents-mixed")

    def test_cp_rust_agents_mixed(self):
        self.check("cp-rust/agents-mixed")


def bare_cell():
    c = Cell.__new__(Cell)  # no oracles, no processes
    c.root = Path("/tmp/witchgrid-interop-selftest")
    c.names, c.ids, c.pids, c.fps = {}, {}, {}, {}
    return c


class NormalizerSelfTest(unittest.TestCase):
    """Cell.norm_text / Cell.norm without processes: a raw PID that equals
    an allocated port number must still normalize as the PID in PID
    contexts and as the port in port contexts (CI run 51197571470, step
    6.log: "fake engine pid <port:wl-image> starting")."""

    def cell(self):
        return bare_cell()

    def test_pid_equal_to_a_port_resolves_by_context(self):
        c = self.cell()
        c.names.update({41234: "wl-image", 4123: "short", 412345: "long"})
        c.label_service("svc-chatx-1", "chatx#1", pid=41234)
        c.ids["svc-wl-4123"] = "<id:wl#4123>"  # a label's own digits are never rescanned
        cases = {
            "fake engine pid 41234 starting": "fake engine pid <pid:chatx#1> starting",
            "PID=41234": "PID=<pid:chatx#1>",
            '{"pid": 41234, "port": 41234}': '{"pid": <pid:chatx#1>, "port": <port:wl-image>}',
            '{"server_pid":41234}': '{"server_pid":<pid:chatx#1>}',
            "listening on 127.0.0.1:41234": "listening on 127.0.0.1:<port:wl-image>",
            '["--port", "41234", "-a", "x"]': '["--port", "<port:wl-image>", "-a", "x"]',
            "ports 4123 41234 412345 0412": "ports <port:short> <port:wl-image> <port:long> 0412",
            "svc-chatx-1 pid 41234 on :4123 at 2026-01-02 03:04:05Z":
                "<id:chatx#1> pid <pid:chatx#1> on :<port:short> at <ts>",
            "svc-wl-4123 on 4123": "<id:wl#4123> on <port:short>",
        }
        for raw, want in cases.items():
            with self.subTest(raw=raw):
                self.assertEqual(c.norm_text(raw), want)
        self.assertEqual(c.norm({"pid": 41234, "port": 41234, "line": "pid 41234 bound :41234"}),
                         {"pid": "<pid:chatx#1>", "port": "<port:wl-image>",
                          "line": "pid <pid:chatx#1> bound :<port:wl-image>"})


class FleetCompareSelfTest(unittest.TestCase):
    """compare / step_differences without processes: a cell must PASS
    against the baseline when only incidental bytes differ (header order and
    case, Date/Server/Connection, Content-Length of a longer PID, JSON key
    order, raw PIDs/ports/IDs, error text, log line order) and FAIL on every
    client-visible difference (a node field, a status code, a GPU set, an
    alive flag or its type, a missing field, which process a PID is, the
    auth outcome and challenge, a Content-Type)."""

    def side(self, *, pid, port, sid, incidental=False, **change):
        c = bare_cell()
        c.names[port] = "wl-chatx"
        c.label_service(sid, "chatx#1", pid=pid)
        node = {"node_id": "node-a", "state": "active", "auto_restart": True,
                "gpus": [{"index": 1, "total_mb": 12288, "services_mb": 1024}]}
        node.update(change.get("node", {}))
        spawn = {"id": sid, "profile": "chatx", "node_id": "node-a", "pid": change.get("reply_pid", pid), "port": port,
                 "gpus": [1], "state": "running", "alive": True, "device": "cpu"}
        spawn.update(change.get("spawn", {}))
        for key in change.get("drop", ()):
            del spawn[key]
        if incidental:
            spawn = dict(reversed(list(spawn.items())))
        body = json.dumps(spawn, separators=(",", ":") if incidental else (", ", ": ")).encode()
        headers = [("Content-Type", "application/json"), ("Content-Length", str(len(body))),
                   ("Connection", "close"), ("Date", "Tue, 22 Dec 2026 10:00:00 GMT")]
        if incidental:
            headers = [("server", "witchgrid-rust-cp"), ("date", "Tue, 22 Dec 2026 10:00:07 GMT"),
                       ("content-length", str(len(body))), ("content-type", "Application/JSON"),
                       ("connection", "keep-alive")]
        lines = [f"fake engine pid {change.get('log_pid', pid)} starting", f"listening on 127.0.0.1:{port}"]
        if incidental:
            lines = lines[::-1] + lines[1:]  # another order, one line twice
        log = ("\n".join(lines) + "\n").encode()
        status, challenge = change.get("auth", (401, [("WWW-Authenticate", 'Bearer realm="witchgrid"')]))
        denied = b'{"error":"missing or invalid bearer token"}' if incidental else b'{"error":"unauthorized"}'
        return [
            ("1.nodes", [c.norm(node)]),
            ("3.spawn-chatx", Reply("POST /services", change.get("status", 201), headers, body, norm=c.norm)),
            ("6.log", Reply("GET /services/log/node-a/<id:chatx#1>", 200,
                            [("Content-Type", change.get("log_type", "text/plain; charset=utf-8"))], log,
                            norm=log_lines(c))),
            ("auth", Reply("GET /nodes", status, [("Content-Type", "application/json")] + challenge, denied,
                           norm=c.norm)),
        ]

    def baseline(self):
        return self.side(pid=4242, port=41234, sid="svc-0123456789abcdef")

    def test_incidental_differences_pass(self):
        # The other side's PID equals its own port number (the CI 51197571470
        # 6.log flake) and has another digit count (another Content-Length).
        other = self.side(pid=51234, port=51234, sid="svc-fedcba9876543210", incidental=True)
        self.assertEqual(step_differences(self.baseline(), other), {})
        compare(self, self.baseline(), other, "selftest")

    def test_client_visible_differences_fail(self):
        same = dict(pid=51234, port=51234, sid="svc-fedcba9876543210", incidental=True)
        cases = {
            "node state": ({"node": {"state": "stale"}}, "1.nodes", r"'active' != 'stale'"),
            "node GPU usage": ({"node": {"gpus": [{"index": 1, "total_mb": 12288, "services_mb": 0}]}},
                               "1.nodes", r"1024 != 0"),
            "auto_restart type": ({"node": {"auto_restart": 1}}, "1.nodes", r"type bool != int"),
            "spawn status": ({"status": 200}, "3.spawn-chatx", r"status 201 != 200"),
            "gpu assignment": ({"spawn": {"gpus": [0]}}, "3.spawn-chatx", r"gpus.0: 1 != 0"),
            "alive flag": ({"spawn": {"alive": False}}, "3.spawn-chatx", r"alive: True != False"),
            "alive type": ({"spawn": {"alive": 1}}, "3.spawn-chatx", r"alive: type bool != int"),
            "missing field": ({"drop": ("state",)}, "3.spawn-chatx", r"state: missing"),
            "pid of another process": ({"reply_pid": 999}, "3.spawn-chatx", r"'<pid:chatx#1>' .* '<pid>'"),
            "log of another process": ({"log_pid": 999}, "6.log", r"body text"),
            "log content type": ({"log_type": "text/html"}, "6.log", r"headers: expected-only"),
            "auth outcome": ({"auth": (200, [])}, "auth", r"status 401 != 200"),
            "auth challenge": ({"auth": (401, [])}, "auth", r"www-authenticate"),
        }
        for label, (change, step, pattern) in cases.items():
            with self.subTest(case=label):
                failures = step_differences(self.baseline(), self.side(**same, **change))
                self.assertEqual(list(failures), [step])
                self.assertRegex(failures[step], pattern)
        with contextlib.redirect_stdout(io.StringIO()) as report:
            with self.assertRaisesRegex(AssertionError, r"steps differing"):
                compare(self, self.baseline(), self.side(**same, status=200), "selftest")
        self.assertIn('"step": "3.spawn-chatx"', report.getvalue())

    def test_c82_device_split_pins_both_sides(self):
        """MATRIX_SPLITS (C82 #25): with gpus sent, the release side must say
        "cpu" and the Rust side "gpu", exactly; with the split every other
        client-visible difference on the step still fails; without it a
        `device` difference fails like any field."""
        split = {"3.spawn-chatx": MATRIX_SPLITS["3.spawn-chatx"]}  # the steps side() records
        same = dict(pid=51234, port=51234, sid="svc-fedcba9876543210", incidental=True)
        fixed = {"spawn": {"device": "gpu"}}
        self.assertEqual(step_differences(self.baseline(), self.side(**same, **fixed), split), {})
        with contextlib.redirect_stdout(io.StringIO()):
            compare(self, self.baseline(), self.side(**same, **fixed), "selftest", split)
        no_split = step_differences(self.baseline(), self.side(**same, **fixed))
        self.assertEqual(list(no_split), ["3.spawn-chatx"])
        self.assertRegex(no_split["3.spawn-chatx"], r"device: 'cpu' != 'gpu'")
        cases = {
            "rust keeps the release defect": ({"spawn": {"device": "cpu"}}, r"C82 #25 split.*rust device 'cpu' != 'gpu'"),
            "rust device absent": ({"drop": ("device",)}, r"C82 #25 split.*rust device '<absent>' != 'gpu'"),
            "rust device of another type": ({"spawn": {"device": ["gpu"]}}, r"rust device \['gpu'\] != 'gpu'"),
            "no gpus sent: compared whole": ({"spawn": {"device": "gpu", "gpus": []}}, r"gpus: 1 items != 0"),
            "another gpu set": ({"spawn": {"device": "gpu", "gpus": [0]}}, r"gpus.0: 1 != 0"),
            "status still compared": ({"spawn": {"device": "gpu"}, "status": 200}, r"status 201 != 200"),
            "alive still compared": ({"spawn": {"device": "gpu", "alive": False}}, r"alive: True != False"),
            "pid still compared": ({"spawn": {"device": "gpu"}, "reply_pid": 999}, r"'<pid:chatx#1>' .* '<pid>'"),
            "missing field still fails": ({"spawn": {"device": "gpu"}, "drop": ("state",)}, r"state: missing"),
        }
        for label, (change, pattern) in cases.items():
            with self.subTest(case=label):
                failures = step_differences(self.baseline(), self.side(**same, **change), split)
                self.assertEqual(list(failures), ["3.spawn-chatx"])
                self.assertRegex(failures["3.spawn-chatx"], pattern)
        # The release side is pinned too: a baseline that already says "gpu"
        # (the defect gone) fails the split.
        gpu_base = self.side(pid=4242, port=41234, sid="svc-0123456789abcdef", spawn={"device": "gpu"})
        failures = step_differences(gpu_base, self.side(**same, **fixed), split)
        self.assertRegex(failures["3.spawn-chatx"], r"release device 'gpu' != 'cpu'")
        # Only on POST /services replies.
        other = self.side(**same, **fixed)
        other[1] = (other[1][0], Reply("POST /api/profiles", 201, [("Content-Type", "application/json")],
                                       other[1][1].body, norm=bare_cell().norm))
        self.assertRegex(step_differences(self.baseline(), other, split)["3.spawn-chatx"],
                         r"rust step is POST /api/profiles")


# ── model distribution between real agents ───────────────────────────────

# Cells for the peer pull: both CPs with one agent of each kind (node-a
# v0.9.7, node-b Rust), so each mixed cell pulls Rust<-v0.9.7 and
# v0.9.7<-Rust; the all-v0.9.7 cell is the baseline and the all-Rust cell
# the other corner.
DIST_CELLS = (BASELINE, "cp-hemlock/agents-mixed", "cp-rust/agents-mixed", "cp-rust/agents-rust")
DIST_MODELS = {"node-a": ("dist-a", 4 * 1048576 + 3), "node-b": ("dist-b", 3 * 1048576 + 129)}
TRANSFER_STATES = {"queued", "downloading", "complete"}


def dist_bytes(alias, pad):
    """Deterministic, non-sparse model bytes: a GGUF header then a pattern
    that differs per alias."""
    seed = alias.encode()
    block = bytes((i * 7 + seed[-1]) % 256 for i in range(4096))
    return gguf_bytes() + (block * (pad // len(block) + 1))[:pad]


def distribute_cell(label):
    """Each node pulls the other's model through POST /models/distribute,
    with /api/transfers polled until both rows complete. Returns the
    normalized steps plus raw observations for the on-disk checks."""
    with cell(label) as c:
        data = {}
        for name, (alias, pad) in DIST_MODELS.items():
            data[alias] = dist_bytes(alias, pad)
            (c.nodes[name].root / f"models/{alias}.gguf").write_bytes(data[alias])
        c.start(SECRET)
        wait(lambda: sorted(n["node_id"] for n in c.json("GET", "/nodes")[1]) == list(NODES),
             "both agents register")

        def advertised(alias, node):
            catalog = c.json("GET", "/api/catalog")[1]
            entry = next((e for e in catalog if e.get("alias") == alias), None) if isinstance(catalog, list) \
                else (catalog or {}).get(alias)
            return entry is not None and node in json.dumps(entry)
        for name, (alias, _) in DIST_MODELS.items():
            wait(lambda: advertised(alias, name), f"{name} advertises {alias}")

        steps = [("unknown-alias", c.call("POST", "/models/distribute",
                                          {"alias": "dist-none", "target_node": "node-a"}))]
        snapshots, pulls = [], {}
        for source, target in (("node-a", "node-b"), ("node-b", "node-a")):
            alias = DIST_MODELS[source][0]
            status, reply = c.json("POST", "/models/distribute", {"alias": alias, "target_node": target})
            must(status == 202, f"{label}: distribute {alias} -> {target}: {status} {reply}")
            c.ids[reply["transfer_id"]] = f"<transfer:{alias}>"
            pulls[alias] = (target, reply)
            steps.append((f"distribute:{alias}->{target}", c.norm(reply)))

        def done():
            status, rows = c.json("GET", "/api/transfers")
            must(status == 200 and isinstance(rows, list), f"{label}: /api/transfers {status} {rows}")
            snapshots.append(rows)
            mine = {r["alias"]: r for r in rows if r.get("alias") in pulls}
            return len(mine) == len(pulls) and all(r["status"] == "complete" for r in mine.values()) and mine
        final = wait(done, "both transfers complete")
        steps.append(("transfers:final", [c.norm(final[a]) for a in sorted(final)]))
        # The shape seen while polling: every row of ours has the final row's
        # keys and a forward state, and the byte counters never exceed the size.
        shapes, states = set(), set()
        for rows in snapshots:
            for row in rows:
                if row.get("alias") not in pulls:
                    continue
                shapes.add(tuple(sorted(row)))
                states.add(row["status"])
                size = len(data[row["alias"]])
                must(0 <= (row.get("bytes_downloaded") or 0) <= size, f"{label}: progress counter {row}")
        steps.append(("transfers:shapes", sorted(shapes)))
        steps.append(("transfers:states-forward", states <= TRANSFER_STATES))
        for alias, (target, _) in pulls.items():
            wait(lambda: advertised(alias, target), f"{target} advertises pulled {alias}")
        catalog = c.json("GET", "/api/catalog")[1]
        entries = catalog if isinstance(catalog, list) else list((catalog or {}).values())
        steps.append(("catalog", c.norm(sorted((e for e in entries if e.get("alias") in pulls),
                                               key=lambda e: e["alias"]))))
        # The pulled alias now has a peer on both nodes: redistribute is 202 or
        # the agent's own answer, compared as-is.
        on_disk = {}
        for alias, (target, reply) in pulls.items():
            path = c.nodes[target].root / f"models/{alias}.gguf"
            body = path.read_bytes()
            on_disk[alias] = {"target": target, "size": len(body),
                              "sha256": hashlib.sha256(body).hexdigest(),
                              "want_sha256": hashlib.sha256(data[alias]).hexdigest(),
                              "target_path": reply.get("target_path") == str(path),
                              "partials": sorted(p.name for p in path.parent.glob("*.partial"))}
        steps.append(("on-disk", [(a, {k: v for k, v in on_disk[a].items() if k not in ("sha256", "want_sha256")})
                                  for a in sorted(on_disk)]))
        return steps, on_disk, {a: len(d) for a, d in data.items()}


class ModelDistribute(unittest.TestCase):
    """A11: real-agent peer pulls through each CP. Every cell must equal the
    all-v0.9.7 cell step by step, and the pulled bytes must be identical."""
    maxDiff = None
    baseline = None

    @classmethod
    def base(cls):
        if ModelDistribute.baseline is None:
            ModelDistribute.baseline = distribute_cell(BASELINE)
        return ModelDistribute.baseline

    def check(self, label):
        steps, on_disk, sizes = distribute_cell(label) if label != BASELINE else self.base()
        for alias, seen in on_disk.items():
            with self.subTest(cell=label, alias=alias):
                self.assertEqual(seen["sha256"], seen["want_sha256"])
                self.assertEqual(seen["size"], sizes[alias])
                self.assertTrue(seen["target_path"])
                self.assertEqual(seen["partials"], [])
        values = dict(steps)
        self.assertTrue(values["transfers:states-forward"])
        self.assertEqual(len(values["transfers:shapes"]), 1, values["transfers:shapes"])
        for row in values["transfers:final"]:
            self.assertEqual((row["status"], row["source_kind"], row["bytes_downloaded"]),
                             ("complete", "peer", row["bytes_total"]))
        self.assertEqual(values["unknown-alias"]["status"], 422)
        if label != BASELINE:
            compare(self, self.base()[0], steps, label)
        return values

    def test_0_baseline_all_v097(self):
        values = self.check(BASELINE)
        self.assertEqual([r["node_id"] for r in values["transfers:final"]], ["node-b", "node-a"])

    def test_cp_v097_agents_mixed(self):
        self.check("cp-hemlock/agents-mixed")

    def test_cp_rust_agents_mixed(self):
        self.check("cp-rust/agents-mixed")

    def test_cp_rust_agents_rust(self):
        self.check("cp-rust/agents-rust")


# ── auth at boot ──────────────────────────────────────────────────────────

# phase: (CP secret, {node: agent secret}). "wrong-agent-secret" keeps
# node-a on the CP's secret so one cell shows both outcomes side by side.
AUTH_PHASES = {
    "no-secret": (None, {"node-a": None, "node-b": None}),
    "wrong-agent-secret": (SECRET, {"node-a": SECRET, "node-b": "wrong-" + SECRET}),
}
# A refused register as each agent logs it: v0.9.7 boot `[agent] CP returned
# 401: <body>`, v0.9.7 heartbeat `[heartbeat] CP 401: <body>`, Rust agent
# `[register] CP returned 401` (boot and heartbeat). Success is logged by
# v0.9.7 only (`[agent] registered OK`), so the outcome compared is the set
# of refusal statuses.
REGISTER_REFUSED = re.compile(r"\[(?:agent\] CP returned|heartbeat\] CP|register\] CP returned) (\d{3})\b")


def register_refusals(node):
    statuses = []
    for path in node.logs:
        statuses += REGISTER_REFUSED.findall(path.read_text(errors="replace"))
    return statuses


def auth_boot(label, phase):
    """Boot one cell under an auth phase and record what the CP shows and
    what each agent was told."""
    cp_secret, agent_secrets = AUTH_PHASES[phase]
    with cell(label) as c:
        c.secret = cp_secret
        c.start_cp(c.cp_engine, cp_secret)
        for name, engine in zip(NODES, c.agent_engines):
            c.nodes[name].start(engine, agent_secrets[name])
        run = Run(c)
        accepted = [n for n in NODES if agent_secrets[n] == cp_secret]
        refused = [n for n in NODES if n not in accepted]
        wait(lambda: sorted(n["node_id"] for n in run.nodes()) == accepted, f"{phase}: {accepted} register")
        wait(lambda: all(n.get("runtime") for n in run.nodes()), "runtime advertised")
        # Boot register plus at least two heartbeats refused.
        wait(lambda: all(len(register_refusals(c.nodes[n])) >= 3 for n in refused), "refusals logged")
        time.sleep(2 * HEARTBEAT_S)
        for age, node in enumerate(accepted):
            c.cp.execute("update nodes set registered_at = ? where node_id = ?",
                         (f"2000-01-01 00:00:{59 - age:02d}", node))
        run.record("nodes", run.node_view())
        run.record("node-order", [n["node_id"] for n in run.nodes()])
        run.record("nodes-anonymous", c.call("GET", "/nodes", headers={"Authorization": ""})["status"])
        run.record("state", c.call("GET", "/api/state"))
        status, _, headers, data = c.raw("GET", "/services")
        run.record("services", {"status": status, "unreachable": headers.get("x-witchgrid-unreachable"),
                                "stale": headers.get("x-witchgrid-stale"), "body": c.norm(json.loads(data))})
        run.record("metrics", run.metrics_nodes())
        with c.cp.db() as db:
            run.record("db-nodes", sorted(r[0] for r in db.execute("select node_id from nodes")))
        # Every refusal is a 401, and accepted agents were never refused.
        outcome = {n: sorted(set(register_refusals(c.nodes[n]))) for n in NODES}
        run.record("agent-register-refusals", outcome)
        must(outcome == {n: (["401"] if n in refused else []) for n in NODES}, f"{phase} refusals: {outcome}")
        must([n["node_id"] for n in run.nodes()] == accepted, f"{phase} visibility")
        return run.steps


class AuthBoot(unittest.TestCase):
    """Boot without a secret on either side, and with node-b's agent on a
    wrong secret: every cell must show the same nodes, state, /services
    fan-out, metrics and agent-side register outcome as the all-v0.9.7
    cell."""
    maxDiff = None

    def check_phase(self, phase):
        baseline = auth_boot(BASELINE, phase)
        for label in CELLS:
            if label != BASELINE:
                compare(self, baseline, auth_boot(label, phase), f"{phase} {label}")

    def test_no_secret_anywhere(self):
        self.check_phase("no-secret")

    def test_wrong_agent_secret(self):
        self.check_phase("wrong-agent-secret")


# ── v0.9.2 peers ──────────────────────────────────────────────────────────
# No v0.9.2 tag or artifact exists locally; the shapes below are read from
# the release commit 8122282 ("release: v0.9.2", version.hml 0.9.2):
# agent/agent.hml register_with_cp + heartbeat_loop, agent/hardware.hml
# probe/probe_gpus_nvidia, agent/services.hml list_services and the
# create/stop handlers, cp/cp.hml cp_post_json/cp_get and its agent calls.
# rust-cp/PARITY.md "v0.9.2 peers" lists the differences.

V092_GPUS = [  # probe_gpus_nvidia: no used_mb (added after v0.9.2)
    {"index": 0, "name": "Fake GPU", "total_mb": 24576, "free_mb": 20000, "uuid": "GPU-fake-0",
     "power_draw_w": 100.5, "power_limit_w": 350.0, "temp_c": 45},
    {"index": 1, "name": "Fake GPU Two", "total_mb": 12288, "free_mb": 12000, "uuid": "GPU-fake-1",
     "power_draw_w": None, "power_limit_w": None, "temp_c": None},
]


def v092_register(url, *, auto_restart=True):
    """The v0.9.2 heartbeat body, member order as heartbeat_loop builds it
    (the CP's `_auth_token` is added by the caller)."""
    return {
        "node_id": "old", "hostname": "old-host", "role": "gpu",
        "hardware": {"role": "gpu", "cpu_cores": 8, "cpu_temp_c": 51, "ram_total_mb": 32000,
                     "ram_free_mb": 16000, "gpus": copy.deepcopy(V092_GPUS),
                     "disks": [{"path": "/models", "role": "canonical", "total_mb": 100000, "free_mb": 50000}]},
        "agent_url": url, "agent_version": "0.9.2",
        "models": [cpp.catalog_entry("tiny", "/models/tiny.gguf", 600, claimed_context=4096,
                                     general_name="Tiny", source_url=None)],
        "runtime": {"llama_server": {"version": "4242", "build_hash": "fakehash"}},
        "unmanaged_processes": [], "auto_restart": auto_restart,
    }


def v097_register(url):
    """The same node as a v0.9.7 agent reports it (measured VRAM, per-GPU
    usage, local services), to check what a downgrade back to a v0.9.2
    heartbeat leaves behind."""
    body = v092_register(url)
    body = {"service_vram": [{"id": "svc-92", "profile": "chat92", "port": 4321, "gpus": [0],
                              "vram_mb": {"0": 2048}, "vram_total_mb": 2048, "uptime_s": 999,
                              "profile_fp": "fp-x"}],
            "gpu_usage": [{"index": 0, "total_mb": 24576, "used_mb": 4576},
                          {"index": 1, "total_mb": 12288, "used_mb": 288}], **body}
    for gpu in body["hardware"]["gpus"]:
        gpu["used_mb"] = gpu["total_mb"] - gpu["free_mb"]
    body["agent_version"] = "0.9.7"
    body["local_services"] = [{"name": "tool", "description": "", "port": 9300, "health_path": "/health",
                               "vram_mb": 0, "startup_timeout_s": 60}]
    return body


def v092_listing(port):
    """agent/services.hml list_services at v0.9.2: no profile_fp, vram,
    binary, restart or share fields."""
    return [{"id": "svc-92", "profile": "chat92", "model_path": "/models/tiny.gguf", "pid": 4242, "port": port,
             "log_path": "/tmp/witchgrid-svc-92.log", "started_at": "2026-06-17 12:00:00", "profile_version": 1,
             "device": "gpu", "gpus": [0], "state": "running", "alive": True}]


def json_columns(rows):
    """Parse *_json columns: hardware_json member order differs by engine
    (rust-cp/PARITY.md difference 2)."""
    out = []
    for row in rows:
        row = dict(row)
        for key, value in row.items():
            if key.endswith("_json") and isinstance(value, str):
                row[key] = json.loads(value)
        out.append(row)
    return out


class V092PeerCp(cpp.Differential):
    """A v0.9.2-shaped agent (fake, loopback) against both CPs: register and
    heartbeats in the v0.9.2 shape, a downgrade from a v0.9.7 heartbeat, the
    reads that consume them, the layout's missing /vram, and the requests
    each CP sends that agent (explicit spawn with a model, stop). Compared
    step by step with `compare` (CP answers as Replies; the requests the
    fake agent received as parsed JSON, from cp_parity.Fake.log)."""

    # Step 9 is the explicit POST /services (gpus [0], profile without
    # gpu_layers): C82 #25.
    splits = {9: C82_DEVICE}

    def run_both(self, scenario):
        transcripts = {}
        for engine in cpp.ENGINES:
            with cpp.lab(engine) as instance:
                transcripts[engine] = list(enumerate(scenario(instance, {})))
        compare(self, transcripts["hemlock"], transcripts["rust"], "v0.9.2 peer vs CPs", self.splits)

    def test_v092_register_heartbeat_and_agent_calls(self):
        def scenario(l, _):
            bearer = {"Authorization": f"Bearer {SECRET}"}

            def call(method, path, body=None, headers=None):
                status, reason, response_headers, data = cpp.request(l.port, method, path, body, headers)
                return Reply(f"{method} {path}", status, response_headers, data, reason=reason,
                             norm=lambda v: cpp.scrub(l.normalize(v)))
            l.call = call  # this lab only
            l.start(WITCHGRID_SHARED_SECRET=SECRET, WITCHGRID_STALE_NODE_SECONDS="60")
            agent = l.fake("v092")
            work_port = agp.available_port()
            l.names[work_port] = "workload"
            agent.set("/services", 200, v092_listing(work_port), method="GET")
            agent.set("/services", 201, {"id": "svc-92b", "profile": "chat92", "port": work_port, "pid": 4243,
                                         "gpus": [0], "state": "running"}, method="POST")
            agent.set("/services/stop", 204, "")
            agent.set("/capabilities", 200, {"llama_server": {"--port": {"value": True}}, "sd_server": {}})
            agent.set("/models/transfers", 200, [])
            steps = []

            def register(body):
                body = dict(body, _auth_token=SECRET)  # cp_post_json: body token and bearer
                return l.call("POST", "/register", body, bearer)

            def view():
                out = {}
                for path in ("/nodes", "/api/state", "/services", "/api/catalog", "/api/capabilities",
                             "/api/transfers", "/api/layout"):
                    out[path] = l.call("GET", path, headers=bearer)
                status, _, _, data = cpp.request(l.port, "GET", "/metrics", headers=bearer)
                out["/metrics"] = sorted(ln for ln in data.decode().splitlines()
                                         if ln.startswith("witchgrid_") and "last_seen" not in ln
                                         and "ram_free" not in ln and "build_info" not in ln)
                status, _, _, data = cpp.request(l.port, "GET", "/ui/nodes", headers=bearer)
                html = AGE.sub("<age>", data.decode())
                out["/ui/nodes"] = {"status": status, "drift": "drift: agent 0.9.2" in html,
                                    "ver": "agent 0.9.2" in html, "gpu-names": html.count("Fake GPU Two")}
                with l.db() as db:
                    rows = db.execute("select node_id, hostname, role, hardware_json, agent_url, state, "
                                      "runtime_json, auto_restart, typeof(auto_restart) as ar_type, "
                                      "agent_version, local_services_json, service_vram_json, gpu_usage_json "
                                      "from nodes order by node_id")
                    out["nodes-table"] = json_columns(rows)
                    out["node_models"] = [dict(r) for r in db.execute(
                        "select node_id, alias, path, size_mb, claimed_context from node_models")]
                    out["profile_vram"] = [dict(r) for r in db.execute("select key, node_id from profile_vram")]
                return l.normalize(out)

            steps.append(register(v092_register(agent.url)))
            steps.append(register(v092_register(agent.url, auto_restart=None)))  # coalesced, kept 1
            steps.append(view())
            # A v0.9.7 heartbeat, then the node downgraded back to v0.9.2.
            steps.append(register(v097_register(agent.url)))
            steps.append(view())
            steps.append(register(v092_register(agent.url)))
            steps.append(view())
            profile = {"binary": "llama-server", "intent": {"context": 2048}, "model_alias": "tiny",
                       "default_port": work_port, "context": 2048, "kv_type": "f16"}
            steps.append(l.call("POST", "/api/profiles", {"name": "chat92", "profile": profile}, bearer))
            steps.append(l.call("POST", "/api/layout/plan",
                                {"desired": [{"profile": "chat92", "node_id": "old", "gpus": [1]}]}, bearer))
            steps.append(l.call("POST", "/services", {"profile": "chat92", "node_id": "old", "gpus": [0],
                                                      "model": "/models/tiny.gguf", "port": work_port}, bearer))
            steps.append(l.call("POST", "/services/stop", {"id": "svc-92", "node_id": "old"}, bearer))
            steps.append(l.call("GET", "/resolve/chat92", headers=bearer))
            steps.append(cpp.agent_logs(l, agent))
            return [cpp.scrub(s) for s in steps]
        self.run_both(scenario)


def v092_cp_requests(engine):
    """Requests in the exact shape a v0.9.2 CP sends an agent (cp/cp.hml at
    8122282: POST bodies carry `_auth_token` and the bearer header, GETs
    the bearer only; explicit spawn always has a model path; stop is
    `{id}` only), against one real agent."""
    label = "cp-hemlock/agents-hemlock" if engine == "hemlock" else "cp-hemlock/agents-rust"
    with cell(label) as c:
        node = c.nodes["node-a"]
        c.secret = SECRET
        node.start(engine, SECRET)  # no CP: its register retries in the background
        port = c.port("wl-chat92")
        bearer = {"Authorization": f"Bearer {SECRET}", "Content-Type": "application/json"}
        out = []

        def send(method, path, body=None):
            """The raw answer; record() normalizes it once labels are known."""
            if body is not None:
                body = dict(body, _auth_token=SECRET)
            status, reason, headers, data = cpp.request(
                node.port, method, path, body,
                bearer if body is not None else {"Authorization": bearer["Authorization"]})
            return f"{method} {path}", status, headers, data, reason

        def parsed(raw):
            return json.loads(raw[3]) if raw[3] else None

        def record(label, raw, view=None):
            request, status, headers, data, reason = raw
            reply = Reply(request, status, headers, data, reason=reason, norm=c.norm)
            if view is not None:
                reply["body"] = view(reply["body"])
            out.append((label, reply))

        def keys(*names):
            return lambda body: {k: body.get(k, "<absent>") for k in names} if isinstance(body, dict) else body

        record("port_check", send("POST", "/port_check", {"port": port}))
        profile = {"binary": "llama-server", "intent": {"context": 2048, "gpu_layers": 99}, "model_alias": "tiny",
                   "default_port": port, "context": 2048, "kv_type": "f16", "__name": "chat92", "__version": 1}
        model = str(node.root / "models/tiny.gguf")
        spawn = send("POST", "/services", {"profile_name": "chat92", "profile": profile, "model": model,
                                           "port": port, "gpus": [0], "tensor_split": None})
        svc = parsed(spawn)
        must(spawn[1] == 201, f"{engine}: v0.9.2-shaped spawn {spawn[1]} {svc}")
        c.label_service(svc["id"], "chat92#1", svc.get("pid"))
        record("spawn", spawn, keys("id", "profile", "model_path", "port", "gpus", "state", "alive", "pid"))
        wait(lambda: port_open(port) == 200, "v0.9.2-spawned workload serves")
        one = keys("id", "profile", "model_path", "port", "gpus", "state", "alive", "pid", "profile_version")
        record("list", send("GET", "/services"), lambda listing: [one(e) for e in listing])
        record("settings-put", send("PUT", "/settings", {"auto_restart": False}))
        record("settings-get", send("GET", "/settings"), keys("auto_restart"))
        out.append(("capabilities-kinds", sorted(parsed(send("GET", "/capabilities")))))
        record("stop", send("POST", "/services/stop", {"id": svc["id"]}))
        wait(lambda: port_open(port) is None, "stopped")
        record("stop-again", send("POST", "/services/stop", {"id": svc["id"]}))
        launches = [c.norm_text(json.dumps(r["argv"])) for r in node.launches().values()]
        out.append(("argv", launches))
        return out


class V092PeerAgent(unittest.TestCase):
    """What a v0.9.2 CP sends an agent, against the v0.9.7 and Rust agents."""
    maxDiff = None

    def test_v092_cp_request_shapes(self):
        compare(self, v092_cp_requests("hemlock"), v092_cp_requests("rust"), "v0.9.2 CP vs agents")


if __name__ == "__main__":
    agp.enable_child_reaping()
    unittest.main(verbosity=2)
