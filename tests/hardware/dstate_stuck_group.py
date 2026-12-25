#!/usr/bin/python3
"""B8: a managed service's process group held present by a member in true
uninterruptible sleep (D state), Rust agent vs the v0.9.7 release.

Opt-in: skipped unless WITCHGRID_HW_DSTATE=1.

    WITCHGRID_HW_DSTATE=1 [WITCHGRID_ORACLE_DIR=/tmp/wg-c91-oracle] \
        python3 tests/hardware/dstate_stuck_group.py -v

`StopStuckGroupRelease` (rust-agent/tests/hemlock_parity.py) checks the
stuck-stop contract with a zombie stand-in. This test checks the same
contract with a real D-state member. No sudo, no libfuse: fuse_stall.py
mounts a one-file FUSE filesystem through fusermount3 and reads the file's
READ request without ever answering it. The service leader forks a reader
into its own process group, the test sends it a harmless SIGUSR1 (the
kernel queues FUSE_INTERRUPT and moves it to the killable wait, 'D'), and
the agent's SIGTERM/SIGKILL then leave it in the uninterruptible wait, 'D',
unkillable until the request is answered or /dev/fuse is closed.

The test checks:
  * the stand-in: a bare reader is 'D' before SIGKILL and still 'D' >= 1 s
    after it (printed), and dies once the READ is answered;
  * per engine: POST /services/stop answers 202 with the same report shape
    as for the zombie, within its documented wait (Rust: grace 1 s + 2 s
    KILL wait; v0.9.7 15 s); row `stopped`, listing `stopping`/not alive;
    the member is still 'D' after the agent's SIGKILL and after ours; the
    agent stays responsive (/healthz sampled during the stop, GET /services
    over six watchdog ticks); the watchdog re-sends SIGKILL to the group on
    ticks 15 s+ after stopped_at; once the READ is answered the group
    empties, the row leaves the listing, the stuck service's port takes
    another service, and a new service starts and stops cleanly.
    Rust keeps the port reserved (409) while the group is stuck.
  * Rust vs v0.9.7 (when the release binary is available from
    WITCHGRID_ORACLE_DIR or WITCHGRID_HEMLOCK_ORACLE, SHA-256 pinned):
    the same fields as StopStuckGroupRelease compares. Differences are
    printed as FINDING lines: stop timing (decided: Rust 3 s, v0.9.7 16 s)
    and v0.9.7 letting another service take the stuck port (201).

Each engine runs in its own mktemp dir under /tmp (HOME, TMPDIR, data,
declarations), on loopback ports, with a stub CP. Cleanup runs on success,
failure, SIGINT/SIGTERM/SIGHUP and at exit: answer/abort the FUSE server
(closing /dev/fuse releases any D-state reader), SIGKILL every process
carrying this run's marker in its environment (agent and services), lazily
unmount, then remove the dir (never while still mounted). If the harness
itself is SIGKILLed (or `timeout` kills its group), a detached guardian
(fuse_stall.py guard, own session, waits on the harness pidfd) does the same
sweep; the agents and service processes also carry PR_SET_PDEATHSIG and the
FUSE server exits with its parent. On start a run sweeps any
/tmp/witchgrid-b8-* dir whose recorded owner (owner.json: pid + start time)
is gone. Only processes carrying a run's marker and fuse.wgb8 mounts under
those dirs are ever touched.

The Rust agent's group-signalling mode is recorded (`group_signalling`).
The verified kill(-pgid) fallback that pre-6.9 kernels use can be forced
with WITCHGRID_RUST_FORCE_PGID_FALLBACK=1, which is forwarded but honoured
only by debug builds, so pair it with
WITCHGRID_RUST_AGENT_BIN=$PWD/rust-agent/target/debug/witchgrid-rust-agent.

Not covered: a real disk/NFS hang (the kernel paths differ, the contract
does not), and an actual pre-6.9 kernel (merlin, 6.8).
"""

import atexit
import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import random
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

import fuse_stall  # this directory (the script's own dir is on sys.path)

ENABLED = os.environ.get("WITCHGRID_HW_DSTATE") == "1"
REPO = Path(__file__).resolve().parents[2]
HELPER = Path(__file__).resolve().with_name("fuse_stall.py")
RUST_AGENT_ENV = os.environ.get("WITCHGRID_RUST_AGENT_BIN")
RUST_AGENT = Path(RUST_AGENT_ENV or REPO / "rust-agent/target/release/witchgrid-rust-agent")
ORACLE = ("witchgrid-agent-linux-x86_64", "WITCHGRID_HEMLOCK_ORACLE",
          "9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb")  # scripts/ci-oracle.sh
FORCE_PGID_FALLBACK_ENV = "WITCHGRID_RUST_FORCE_PGID_FALLBACK"
FUSERMOUNT = "/usr/bin/fusermount3"
RUN_PREFIX = "witchgrid-b8-"
MARKER = "WG_B8_RUN"
WATCHDOG_KILL = re.compile(r"\[watchdog\] local service (\S+) \(pgid (\d+)\) still running (\d+)s after SIGTERM; "
                           r"sending SIGKILL to the group")


def log(msg):
    print(f"[b8] {msg}", flush=True)


def deadline(check, limit=30, what="condition"):
    expires = time.monotonic() + limit
    last = None
    while time.monotonic() < expires:
        try:
            value = check()
            if value:
                return value
        except (OSError, http.client.HTTPException, ValueError) as exc:
            last = exc
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {what} (last error: {last})")


def free_port():
    """A free loopback port below the ephemeral range (as hemlock_parity)."""
    for _ in range(200):
        port = random.randrange(10000, 18000)
        with socket.socket() as s:
            try:
                s.bind(("127.0.0.1", port))
            except OSError:
                continue
            return port
    raise AssertionError("no free port")


def call(port, method, path, body=None, timeout=10):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        headers = {"Connection": "close"}
        data = None
        if body is not None:
            data = json.dumps(body)
            headers["Content-Type"] = "application/json"
        conn.request(method, path, data, headers)
        resp = conn.getresponse()
        raw = resp.read()
        try:
            parsed = json.loads(raw) if raw else None
        except ValueError:
            parsed = raw.decode("utf-8", "replace")
        return resp.status, parsed
    finally:
        conn.close()


def proc_state(pid):
    """(state letter, wchan) of a live pid, or None once it is gone."""
    try:
        state = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0]
        wchan = Path(f"/proc/{pid}/wchan").read_text()
    except (FileNotFoundError, ProcessLookupError):
        return None
    return state, wchan


def group_present(pgid):
    try:
        os.killpg(pgid, 0)
        return True
    except ProcessLookupError:
        return False


# --- cleanup -----------------------------------------------------------------
# Everything this run started is registered here; cleanup() is idempotent and
# runs from finally blocks, atexit and the signal handlers.

RUNS = []      # run dirs (all under /tmp/witchgrid-b8-*)
SERVERS = []   # FuseServer instances
PROCS = []     # Popen of agents and bare readers


def mounts_under(prefix):
    out = []
    for line in Path("/proc/mounts").read_text().splitlines():
        fields = line.split()
        if len(fields) >= 3 and fields[0] == "wgb8" and fields[2] == "fuse.wgb8":
            point = fields[1].replace("\\040", " ")
            if point.startswith(prefix):
                out.append(point)
    return out


def marked_pids(run_dir):
    needle = f"{MARKER}={run_dir}".encode()
    found = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or int(entry.name) == os.getpid():
            continue
        with contextlib.suppress(OSError):
            if needle in (entry / "environ").read_bytes().split(b"\0"):
                found.append(int(entry.name))
    return found


def unmount(point):
    subprocess.run([FUSERMOUNT, "-u", "-z", "--", point], env={"PATH": "/usr/bin:/bin"},
                   stdin=subprocess.DEVNULL, capture_output=True, timeout=20)


def sweep_stale_runs():
    """Leftovers of earlier runs whose harness died (SIGKILL, timeout): only
    /tmp/witchgrid-b8-* dirs whose recorded owner is gone, the processes
    carrying their marker and their fuse.wgb8 mounts (fuse_stall.sweep)."""
    stale = fuse_stall.stale_runs()
    if stale:
        log(f"sweeping stale runs {stale}")
        left = fuse_stall.sweep(stale)
        if left:
            raise AssertionError(f"could not clean stale runs {left}")


GUARD = []


def ensure_guard():
    """A detached guardian (own session, so `timeout` and a SIGKILL of this
    process do not reach it) that waits on our pidfd and sweeps our runs once
    we exit, however we exit. It carries no run marker."""
    if not GUARD:
        me = os.getpid()
        GUARD.append(subprocess.Popen(
            [sys.executable, "-I", str(HELPER), "guard", str(me), str(fuse_stall.start_ticks(me))],
            env={"PATH": "/usr/bin:/bin", "LANG": "C"}, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, start_new_session=True))


def cleanup():
    for server in list(SERVERS):
        server.kill()  # closes /dev/fuse: aborts the connection, releases D waiters
    for proc in list(PROCS):
        with contextlib.suppress(ProcessLookupError, PermissionError):
            os.killpg(proc.pid, signal.SIGKILL)
        with contextlib.suppress(ProcessLookupError):
            proc.kill()
    for run in list(RUNS):
        for pid in marked_pids(run):
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.killpg(os.getpgid(pid), signal.SIGKILL)
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGKILL)
    for proc in list(PROCS):
        with contextlib.suppress(subprocess.TimeoutExpired):
            proc.wait(timeout=10)
        PROCS.remove(proc)
    for run in list(RUNS):
        for point in mounts_under(str(run) + "/"):
            unmount(point)
        with contextlib.suppress(AssertionError):
            deadline(lambda: not marked_pids(run), limit=10, what="marked processes to exit")
        leftovers = marked_pids(run)
        if leftovers:
            log(f"WARNING: processes of {run} still present: "
                f"{[(p, proc_state(p)) for p in leftovers]}")
        if mounts_under(str(run) + "/"):
            log(f"WARNING: {run} still has a mount; not removing it")
            continue
        shutil.rmtree(run, ignore_errors=True)
        RUNS.remove(run)


def _on_signal(signum, _frame):
    raise SystemExit(128 + signum)


def new_run_dir():
    ensure_guard()
    run = Path(tempfile.mkdtemp(prefix=RUN_PREFIX, dir="/tmp")).resolve()
    home = Path(os.path.expanduser("~")).resolve()
    if not str(run).startswith(f"/tmp/{RUN_PREFIX}") or run == home or home.is_relative_to(run) \
            or run.is_relative_to(home):
        raise SystemExit(f"[b8] refusing run dir {run}")
    fuse_stall.write_owner(run, os.getpid(), fuse_stall.start_ticks(os.getpid()))
    RUNS.append(run)
    return run


# --- FUSE server ---------------------------------------------------------------

class FuseServer:
    def __init__(self, mountpoint):
        self.mountpoint = mountpoint
        self.proc = subprocess.Popen([sys.executable, "-I", str(HELPER), "serve", str(mountpoint)],
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                                     env={"PATH": "/usr/bin:/bin", "LANG": "C", MARKER: str(mountpoint.parent)})
        SERVERS.append(self)
        self.events = []
        self.lock = threading.Lock()
        threading.Thread(target=self._pump, daemon=True).start()
        deadline(lambda: self.find("mounted"), limit=15, what="FUSE mount")
        assert mounts_under(str(mountpoint)), "mounted event but no /proc/mounts entry"

    def _pump(self):
        for line in self.proc.stdout:
            with contextlib.suppress(ValueError):
                with self.lock:
                    self.events.append(json.loads(line))

    def find(self, event, **match):
        with self.lock:
            return next((e for e in self.events if e["event"] == event
                         and all(e.get(k) == v for k, v in match.items())), None)

    def release(self):
        self.proc.stdin.write("release\n")
        self.proc.stdin.flush()

    def kill(self):
        if self.proc.poll() is None:
            self.proc.kill()
        with contextlib.suppress(subprocess.TimeoutExpired):
            self.proc.wait(timeout=10)
        with contextlib.suppress(OSError):
            self.proc.stdin.close()
        if self in SERVERS:
            SERVERS.remove(self)


def stall_until_dstate(server, pid):
    """Wait for `pid`'s READ to reach the server, poke it into the killable
    wait and return (state before the poke, state after)."""
    deadline(lambda: server.find("read", pid=pid), limit=15, what=f"READ from pid {pid}")
    time.sleep(0.2)
    before_poke = proc_state(pid)
    os.kill(pid, signal.SIGUSR1)
    deadline(lambda: server.find("interrupt"), limit=10, what="FUSE_INTERRUPT")
    deadline(lambda: (proc_state(pid) or ("?",))[0] == "D", limit=10, what=f"pid {pid} in D")
    return before_poke, proc_state(pid)


def sigkill_and_hold(pid, hold=1.2):
    """SIGKILL `pid`, wait (<= 1 s) until it is back in D, then sample its
    state every 0.1 s for `hold` seconds. The SIGKILL wakes the killable
    wait, so the task runs ('R') for an instant before the kernel parks it
    in the uninterruptible wait for the reply that never comes."""
    os.kill(pid, signal.SIGKILL)
    killed = time.monotonic()
    while time.monotonic() - killed < 1 and (proc_state(pid) or ("?",))[0] != "D":
        time.sleep(0.005)
    samples = []
    start = time.monotonic()
    while time.monotonic() - start < hold:
        samples.append(proc_state(pid))
        time.sleep(0.1)
    return samples


# --- agent -------------------------------------------------------------------

class StubCp(BaseHTTPRequestHandler):
    def _ok(self):
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"{}")

    do_GET = do_POST = do_PUT = _ok

    def log_message(self, *a):
        pass


def private_oracle(run_dir):
    asset, env_name, digest = ORACLE
    source = os.environ.get(env_name)
    if not source and os.environ.get("WITCHGRID_ORACLE_DIR"):
        source = str(Path(os.environ["WITCHGRID_ORACLE_DIR"]) / asset)
    if not source or not Path(source).is_file():
        return None, f"no v0.9.7 agent binary (set WITCHGRID_ORACLE_DIR or {env_name})"
    target = run_dir / f"oracle-{asset}"
    shutil.copyfile(source, target)
    target.chmod(0o700)
    got = hashlib.sha256(target.read_bytes()).hexdigest()
    if got != digest:
        raise AssertionError(f"v0.9.7 {asset} SHA-256 mismatch: {got} != {digest}")
    return target, None


class Lab:
    """One engine's agent in its own run dir, with the stall mount."""

    def __init__(self, engine, binary, cp_port):
        self.engine = engine
        self.root = new_run_dir()
        for sub in ("home", "state", "models", "declarations", "bin", "mnt", "work-stuck", "work-other"):
            (self.root / sub).mkdir(mode=0o700)  # declarations refuse group/world-writable dirs
        (self.root / "bin/find").symlink_to(shutil.which("find", path="/usr/bin:/bin"))
        self.fuse = FuseServer(self.root / "mnt")
        self.port = free_port()
        self.log_path = self.root / "agent.log"
        env = {
            "HOME": str(self.root / "home"), "TMPDIR": str(self.root), "PATH": str(self.root / "bin"),
            "XDG_CONFIG_HOME": str(self.root / "home"), "XDG_DATA_HOME": str(self.root / "home"), "LANG": "C",
            MARKER: str(self.root),
            "WITCHGRID_CP_URL": f"http://127.0.0.1:{cp_port}",
            "WITCHGRID_AGENT_URL": f"http://127.0.0.1:{self.port}", "WITCHGRID_AGENT_HOST": "127.0.0.1",
            "WITCHGRID_AGENT_PORT": str(self.port), "WITCHGRID_NODE_ID": f"b8-{engine}",
            "WITCHGRID_HEARTBEAT_SECONDS": "1", "WITCHGRID_DATA_DIR": str(self.root / "state"),
            "WITCHGRID_MODEL_DIR": str(self.root / "models"),
            "WITCHGRID_LOCAL_SERVICES": str(self.root / "declarations"),
        }
        if engine == "rust" and os.environ.get(FORCE_PGID_FALLBACK_ENV) == "1":
            env[FORCE_PGID_FALLBACK_ENV] = "1"
        with self.log_path.open("wb") as out:
            self.proc = subprocess.Popen([str(binary)], env=env, cwd=self.root, stdin=subprocess.DEVNULL,
                                         stdout=out, stderr=out, start_new_session=True,
                                         preexec_fn=fuse_stall.pdeathsig)  # dies with this harness
        PROCS.append(self.proc)

        def up():
            if self.proc.poll() is not None:
                raise AssertionError(f"{engine} agent exited: {self.log_path.read_text()[-3000:]}")
            return call(self.port, "GET", "/healthz", timeout=2)[0] == 200
        deadline(up, what=f"{engine} agent /healthz")

    def declare(self, name, mode, port):
        path = self.root / f"declarations/{name}.json"
        path.write_text(json.dumps({
            "name": name, "argv": [sys.executable, "-I", str(HELPER), mode], "port": port,
            "cwd": str(self.root / f"work-{'stuck' if mode == 'service' else 'other'}"), "health_path": "/",
            "env": {"WG_B8_STALL": str(self.root / "mnt/stall"), MARKER: str(self.root)},
        }))
        path.chmod(0o600)

    def start(self, name, port):
        return call(self.port, "POST", "/services", {
            "profile_name": name, "port": port, "profile": {"binary": "local", "local_service": name}}, timeout=40)

    def row(self, service_id):
        path = self.root / "state/witchgrid-agent.db"
        with contextlib.closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=5)) as db:
            db.row_factory = sqlite3.Row
            return dict(db.execute("select * from services where id = ?", (service_id,)).fetchone())

    def listing(self, service_id):
        status, rows = call(self.port, "GET", "/services")
        assert status == 200, (status, rows)
        return [(e["state"], e["alive"]) for e in rows if e["id"] == service_id]

    def escalations(self):
        return [m.groups() for m in WATCHDOG_KILL.finditer(self.log_path.read_text(errors="replace"))]

    def close(self):
        self.fuse.kill()
        if self.proc.poll() is None:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(self.proc.pid, signal.SIGTERM)
            with contextlib.suppress(subprocess.TimeoutExpired):
                self.proc.wait(timeout=8)


class Sampler:
    """Polls GET `path` on the agent in a thread; records the latency of
    every answer and every failure (timeouts included)."""

    def __init__(self, port, path):
        self.port, self.path = port, path
        self.samples = []
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def run(self):
        while not self.stop.is_set():
            start = time.monotonic()
            try:
                status = call(self.port, "GET", self.path, timeout=20)[0]
            except (OSError, http.client.HTTPException) as exc:
                status = type(exc).__name__
            self.samples.append((status, time.monotonic() - start))
            time.sleep(0.1)

    def finish(self):
        self.stop.set()
        self.thread.join(timeout=25)
        statuses = sorted({str(s) for s, _ in self.samples})
        return {"n": len(self.samples), "statuses": statuses,
                "max_s": round(max((d for _, d in self.samples), default=0), 3)}


def scenario(engine, binary, cp_port):
    lab = Lab(engine, binary, cp_port)
    out = {"engine": engine}
    try:
        stuck_port, other_port = free_port(), free_port()
        while other_port == stuck_port:
            other_port = free_port()
        lab.declare("stuck", "service", stuck_port)
        lab.declare("reuse", "plain", stuck_port)
        lab.declare("other", "plain", other_port)
        status, created = lab.start("stuck", stuck_port)
        assert status == 201, (engine, status, created, lab.log_path.read_text()[-3000:])
        group = created["pid"]
        reader = deadline(lambda: json.loads((lab.root / "work-stuck/reader.json").read_text()),
                          what="reader.json")["pid"]
        assert os.getpgid(reader) == group, (os.getpgid(reader), group)
        out["state_before_poke"], out["state_before_sigkill"] = stall_until_dstate(lab.fuse, reader)

        # The stop, with /healthz sampled while it runs.
        health = Sampler(lab.port, "/healthz")
        started = time.monotonic()
        status, report = call(lab.port, "POST", "/services/stop",
                              {"id": created["id"], "grace_s": 1, "report": True}, timeout=60)
        out["elapsed"] = time.monotonic() - started
        out["healthz_during_stop"] = health.finish()
        out["status"], out["report"] = status, report
        out["state_after_agent_kill"] = proc_state(reader)
        out["group_present_after_stop"] = group_present(group)
        out["row_after_202"] = lab.row(created["id"])["state"]
        out["listing_after_202"] = lab.listing(created["id"])
        # Our own SIGKILL on top of the agent's: still there, still D.
        out["after_our_sigkill"] = sigkill_and_hold(reader)

        # The slot: another declared service on the stuck service's port.
        status, reuse = lab.start("reuse", stuck_port)
        out["reuse_port_while_stuck"] = status
        if status == 201:
            out["reuse_stop"] = call(lab.port, "POST", "/services/stop", {"id": reuse["id"], "grace_s": 1})[0]
        else:
            out["reuse_error"] = reuse

        # Watchdog escalation on ticks, with /services latency sampled.
        listing = Sampler(lab.port, "/services")
        # Six escalation ticks (1 s apart, from 15 s after stopped_at) sampled.
        deadline(lambda: len(lab.escalations()) >= 6, limit=60, what=f"{engine} watchdog escalations")
        out["services_during_escalation"] = listing.finish()
        hits = lab.escalations()
        out["escalation_count"] = len(hits)
        out["escalation"] = [(i == created["id"], int(p) == group, int(s) >= 15) for i, p, s in hits]
        out["state_after_escalations"] = proc_state(reader)
        out["healthz_while_stuck"] = call(lab.port, "GET", "/healthz", timeout=5)[0]

        # Release: answer the READ; the killed reader exits and the group empties.
        lab.fuse.release()
        deadline(lambda: proc_state(reader) is None and not group_present(group), limit=20,
                 what="group to empty after release")
        time.sleep(2.5)  # ticks after the group emptied
        out["row_final"] = lab.row(created["id"])["state"]
        out["listing_final"] = lab.listing(created["id"])
        out["report_shape"] = {k: v for k, v in report.items() if k not in ("id", "pid", "waited_s")}
        out["report_ids"] = (report.get("id") == created["id"], report.get("pid") == group)

        # The stuck service's port is free again for another service.
        status, reuse = lab.start("reuse", stuck_port)
        out["reuse_port_after_release"] = status
        if status == 201:
            out["reuse_stop_after_release"] = call(lab.port, "POST", "/services/stop",
                                                   {"id": reuse["id"], "grace_s": 1})[0]
        # A later start of a different service works.
        status, other = lab.start("other", other_port)
        out["later_start"] = status
        if status == 201:
            out["later_stop"] = call(lab.port, "POST", "/services/stop",
                                     {"id": other["id"], "grace_s": 1, "report": True}, timeout=20)[0]
        out["healthz_final"] = call(lab.port, "GET", "/healthz", timeout=5)[0]
        mode = re.search(r"process-group signalling: (.*)", lab.log_path.read_text(errors="replace"))
        out["group_signalling"] = mode.group(1) if mode else "(not logged)"
        out["agent_alive"] = lab.proc.poll() is None
        return out
    except BaseException:
        log(f"--- {engine} agent log ---\n{lab.log_path.read_text(errors='replace')[-6000:]}")
        raise
    finally:
        lab.close()


@unittest.skipUnless(ENABLED, "opt-in: set WITCHGRID_HW_DSTATE=1 (mounts a FUSE filesystem via fusermount3 and "
                              "parks processes in uninterruptible sleep)")
class DstateStuckGroup(unittest.TestCase):
    maxDiff = None

    @classmethod
    def setUpClass(cls):
        for need in (FUSERMOUNT, "/dev/fuse"):
            if not os.path.exists(need):
                raise unittest.SkipTest(f"{need} missing")
        if RUST_AGENT_ENV is None:
            subprocess.run(["cargo", "build", "--release", "--locked", "--quiet"], cwd=REPO / "rust-agent",
                           check=True)
        if not RUST_AGENT.is_file():
            raise AssertionError(f"no Rust agent binary at {RUST_AGENT}")
        cls.home_witchgrid = Path(os.path.expanduser("~/.witchgrid"))
        cls.home_before = cls.snapshot_home()
        sweep_stale_runs()
        cls.stub = ThreadingHTTPServer(("127.0.0.1", 0), StubCp)
        threading.Thread(target=cls.stub.serve_forever, daemon=True).start()
        cls.results = {}

    @classmethod
    def snapshot_home(cls):
        path = cls.home_witchgrid
        if not path.exists():
            return None
        return sorted((str(p), p.stat().st_mtime_ns, p.stat().st_size) for p in path.rglob("*") if p.is_file())

    @classmethod
    def tearDownClass(cls):
        try:
            cls.stub.shutdown()
            cls.stub.server_close()
        finally:
            cleanup()
        assert cls.snapshot_home() == cls.home_before, "~/.witchgrid changed during the run"

    def result(self, engine):
        if engine not in self.results:
            if engine == "rust":
                binary = RUST_AGENT
            else:
                run = new_run_dir()
                binary, why = private_oracle(run)
                if binary is None:
                    self.results[engine] = why
                    return why
            r = scenario(engine, binary, self.stub.server_address[1])
            self.results[engine] = r
            log(f"{engine}: reader /proc state before poke {r['state_before_poke']}, before SIGKILL "
                f"{r['state_before_sigkill']}, after the agent's stop {r['state_after_agent_kill']}, "
                f"after our SIGKILL (0.1 s samples over 1.2 s) {[s and s[0] for s in r['after_our_sigkill']]}")
            log(f"{engine}: " + json.dumps({k: v for k, v in r.items() if not k.startswith("state_")
                                            and k != "after_our_sigkill"}, default=str))
        return self.results[engine]

    def test_1_standin_is_true_dstate(self):
        """A bare reader of the stall file: D before SIGKILL, still D >= 1 s
        after it, and gone once the READ is answered."""
        run = new_run_dir()
        (run / "mnt").mkdir()
        server = FuseServer(run / "mnt")
        reader = subprocess.Popen([sys.executable, "-I", str(HELPER), "read", str(run / "mnt/stall")],
                                  env={"PATH": "/usr/bin:/bin", MARKER: str(run)}, start_new_session=True)
        PROCS.append(reader)
        try:
            before_poke, before = stall_until_dstate(server, reader.pid)
            after = sigkill_and_hold(reader.pid)
            log(f"stand-in: before poke {before_poke}, before SIGKILL {before}, after SIGKILL "
                f"{[s and s[0] for s in after]} (wchan {after[-1] and after[-1][1]})")
            self.assertEqual(before[0], "D")
            self.assertTrue(all(s is not None and s[0] == "D" for s in after), after)
            self.assertIsNone(reader.poll())
            server.release()
            self.assertEqual(reader.wait(timeout=10), -signal.SIGKILL)
        finally:
            server.kill()
            cleanup()

    def test_2_rust_stop_of_a_dstate_group(self):
        r = self.result("rust")
        self.assert_contract(r)
        # Rust waits grace (1 s) + KILL_WAIT (2 s), then answers 202.
        self.assertLess(r["elapsed"], 8)
        self.assertEqual(r["healthz_during_stop"]["statuses"], ["200"], r["healthz_during_stop"])
        self.assertLess(r["healthz_during_stop"]["max_s"], 2)
        # The tick's escalation re-sends SIGKILL without waiting under the
        # supervisor (before the fix every tick held it for KILL_WAIT, 2 s,
        # and GET /services took up to 1.93 s here; v0.9.7: 0.001 s).
        self.assertEqual(r["services_during_escalation"]["statuses"], ["200"], r["services_during_escalation"])
        self.assertLess(r["services_during_escalation"]["max_s"], 1.0, r["services_during_escalation"])
        # Decided (Rust): a stopped row's port stays reserved while its group
        # is still present (supervisor.rs check_placement), even though the
        # leader that listened is gone; freed once the group empties.
        self.assertEqual((r["reuse_port_while_stuck"], r["reuse_error"]),
                         (409, {"error": "port is still held by a stopping service"}))

    def test_3_vs_v097(self):
        hem = self.result("hemlock")
        if isinstance(hem, str):
            self.skipTest(f"v0.9.7 agent not run: {hem}")
        rust = self.result("rust")
        self.assert_contract(hem)
        self.assertEqual(rust["status"], hem["status"])
        self.assertEqual(rust["report_shape"], hem["report_shape"])
        self.assertEqual(list(rust["report"]), list(hem["report"]))  # key order
        for key in ("row_after_202", "listing_after_202", "row_final", "listing_final",
                    "reuse_port_after_release", "reuse_stop_after_release", "later_start", "later_stop"):
            self.assertEqual(rust[key], hem[key], key)
        self.assertGreater(hem["elapsed"], 15)  # v0.9.7 waits 15 s after SIGKILL
        # v0.9.7 lets another service take the port while the group is stuck.
        self.assertEqual(hem["reuse_port_while_stuck"], 201)
        for key in ("elapsed", "healthz_during_stop", "services_during_escalation", "reuse_port_while_stuck"):
            a, b = rust[key], hem[key]
            if isinstance(a, dict):  # latency samples: all 200, none near a 1 s stall
                a, b = ({"statuses": d["statuses"], "under_1s": d["max_s"] < 1} for d in (a, b))
            if a != b:
                log(f"FINDING {key}: Rust {a} vs v0.9.7 {b}")
        log(f"escalation SIGKILLs logged when sampled: Rust {rust['escalation_count']}, "
            f"v0.9.7 {hem['escalation_count']} (both on 1 s ticks 15 s+ after stopped_at)")

    def assert_contract(self, r):
        """StopStuckGroupRelease's assertions, plus the D-state evidence."""
        engine = r["engine"]
        with self.subTest(engine=engine):
            self.assertEqual(r["state_before_sigkill"][0], "D")
            self.assertEqual(r["state_after_agent_kill"][0], "D")
            self.assertTrue(all(s is not None and s[0] == "D" for s in r["after_our_sigkill"]),
                            r["after_our_sigkill"])
            self.assertEqual(r["state_after_escalations"][0], "D")
            self.assertTrue(r["group_present_after_stop"])
            self.assertEqual(r["status"], 202)
            self.assertEqual(r["report_shape"], {"gone": False, "killed": True, "sigterm_unreceivable": False,
                                                 "found": True})
            self.assertEqual(list(r["report"]),
                             ["pid", "gone", "killed", "sigterm_unreceivable", "waited_s", "found", "id"])
            self.assertEqual(r["report_ids"], (True, True))
            self.assertEqual(r["row_after_202"], "stopped")
            self.assertEqual(r["listing_after_202"], [("stopping", False)])
            self.assertTrue(all(all(hit) for hit in r["escalation"]), r["escalation"])
            self.assertGreaterEqual(len(r["escalation"]), 6)
            self.assertEqual(r["row_final"], "stopped")
            # Once the group is verifiably empty the row leaves the listing.
            # (StopStuckGroupRelease records ("stopping", False) here; its wait
            # is already satisfied once the leader's /proc entry is gone, so
            # it can read the listing while the zombie still holds the group.)
            self.assertEqual(r["listing_final"], [])
            self.assertEqual((r["reuse_port_after_release"], r["reuse_stop_after_release"]), (201, 204))
            self.assertEqual(r["healthz_while_stuck"], 200)
            self.assertEqual((r["later_start"], r["later_stop"], r["healthz_final"], r["agent_alive"]),
                             (201, 200, 200, True))


def main():
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, _on_signal)
    atexit.register(cleanup)
    try:
        unittest.main(verbosity=2)
    finally:
        cleanup()


if __name__ == "__main__":
    main()
