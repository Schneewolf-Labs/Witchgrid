#!/usr/bin/python3
"""B5: real Hugging Face pull, Rust agent vs the v0.9.7 release, compared semantically.

Run through tests/hardware/run_hf_pull_live.sh (opt-in: WITCHGRID_LIVE_HF=1).
Each agent gets its own fresh HOME, data dir and model dir under a run
directory the wrapper made with mktemp -d, a loopback port, and a stub CP.
The pull goes through the agent's real API (POST /models/pull, the call the
CP's /models/pull_hf forwards), progress through GET /models/transfers (what
the CP's /api/transfers fans out to), and the result through GET /models.
The download itself is the real `hf` CLI against huggingface.co, no token.
"""

import hashlib
import http.client
import json
import os
from pathlib import Path
import pwd
import re
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

REPO = os.environ.get("WITCHGRID_LIVE_HF_REPO", "ggml-org/tiny-llamas")
FILE = os.environ.get("WITCHGRID_LIVE_HF_FILE", "stories15M-q4_0.gguf")
ALIAS = "live-hf"
MAX_BYTES = 40 * 1024 * 1024
PULL_TIMEOUT = float(os.environ.get("WITCHGRID_LIVE_HF_TIMEOUT", "300"))
ORACLE_SHA256 = "9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb"
# Env the agents must not inherit: credentials and anything pointing hf at
# the operator's own cache or token.
SCRUB = re.compile(r"^(HF_|HUGGING|WITCHGRID_|CUDA_VISIBLE_DEVICES$|XDG_)")


def log(msg):
    print(f"[b5] {msg}", flush=True)


def fail(msg):
    raise SystemExit(f"[b5] FAIL: {msg}")


def real_home():
    return Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()


def protected_homes():
    homes = {real_home()}
    invoking = os.environ.get("WITCHGRID_LIVE_HF_PROTECTED_HOME")
    if invoking:
        homes.add(Path(invoking).resolve())
    return homes


def require_temp_home(home, run_dir):
    """Refuse unless `home` is a fresh, empty directory inside this run's mktemp dir."""
    home = Path(home)
    resolved = home.resolve()
    if not home.is_absolute() or not resolved.is_dir():
        fail(f"agent HOME {home} is not an existing absolute directory")
    for real in protected_homes():
        if resolved == real or real in resolved.parents or resolved in real.parents:
            fail(f"agent HOME {resolved} is (or overlaps) the real home {real}; refusing to run")
    if run_dir.resolve() not in resolved.parents:
        fail(f"agent HOME {resolved} is not inside this run's temp dir {run_dir}")
    if any(resolved.iterdir()):
        fail(f"agent HOME {resolved} is not empty")


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def call(port, method, path, body=None, timeout=10):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        data = None if body is None else json.dumps(body)
        headers = {"Content-Type": "application/json", "Connection": "close"} if data else {"Connection": "close"}
        conn.request(method, path, data, headers)
        resp = conn.getresponse()
        raw = resp.read()
        return resp.status, resp.getheader("Content-Type"), json.loads(raw) if raw else None
    finally:
        conn.close()


def hf_reference():
    """What huggingface.co says the file is: size + sha256 (LFS oid / x-linked-etag)."""
    url = f"https://huggingface.co/api/models/{REPO}/tree/main?recursive=true"
    with urllib.request.urlopen(url, timeout=30) as r:
        entries = json.load(r)
    entry = next((e for e in entries if e.get("path") == FILE), None)
    if entry is None or not entry.get("lfs"):
        fail(f"{REPO}/{FILE} is not an LFS file in the HF tree API")
    size, oid = entry["lfs"]["size"], entry["lfs"]["oid"]
    if size > MAX_BYTES:
        fail(f"{REPO}/{FILE} is {size} bytes; pick a file under {MAX_BYTES}")
    head = urllib.request.Request(f"https://huggingface.co/{REPO}/resolve/main/{FILE}", method="HEAD")

    class NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, *a, **k):
            return None
    try:
        resp = urllib.request.build_opener(NoRedirect).open(head, timeout=30)
        headers = resp.headers
    except urllib.error.HTTPError as e:  # the 302 to the CDN carries the headers
        headers = e.headers
    etag = (headers.get("x-linked-etag") or "").strip('"')
    linked_size = headers.get("x-linked-size")
    if etag != oid or (linked_size is not None and int(linked_size) != size):
        fail(f"HF tree API (oid {oid}, {size} B) and resolve HEAD (etag {etag}, {linked_size} B) disagree")
    return {"size": size, "sha256": oid}


class StubCp(BaseHTTPRequestHandler):
    """Accepts register/heartbeat so neither agent is noisy about a missing CP."""

    def _ok(self):
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        body = b"{}"
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_POST = do_PUT = _ok

    def log_message(self, *a):
        pass


def agent_env(root, port, cp_port, hf_pythonpath):
    env = {k: v for k, v in os.environ.items() if not SCRUB.match(k)}
    env.update({
        "HOME": str(root / "home"),
        "TMPDIR": str(root / "tmp"),
        "PATH": f"{root / 'bin'}:/usr/bin:/bin",
        "LANG": "C",
        # hf's own state stays inside the temp HOME; no token, no telemetry.
        "HF_HOME": str(root / "home/.cache/huggingface"),
        "HF_HUB_DISABLE_TELEMETRY": "1",
        "HF_HUB_DISABLE_IMPLICIT_TOKEN": "1",
        "PYTHONNOUSERSITE": "1",
        "WITCHGRID_CP_URL": f"http://127.0.0.1:{cp_port}",
        "WITCHGRID_AGENT_URL": f"http://127.0.0.1:{port}",
        "WITCHGRID_AGENT_HOST": "127.0.0.1",
        "WITCHGRID_AGENT_PORT": str(port),
        "WITCHGRID_NODE_ID": "b5-live-hf",
        "WITCHGRID_HEARTBEAT_SECONDS": "120",
        "WITCHGRID_DATA_DIR": str(root / "state"),
        "WITCHGRID_MODEL_DIR": str(root / "models"),
        "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
    })
    if hf_pythonpath:
        # `hf` from a `pip --user` install finds huggingface_hub via the user
        # site, which hangs off HOME. Point at it explicitly (read-only).
        env["PYTHONPATH"] = hf_pythonpath
    return env


def run_agent(engine, binary, root, cp_port, hf_bin, hf_pythonpath, pidfile):
    for sub in ("home", "state", "models", "declarations", "tmp", "bin"):
        (root / sub).mkdir()
    (root / "bin/hf").symlink_to(hf_bin)
    port = free_port()
    env = agent_env(root, port, cp_port, hf_pythonpath)
    # Last check before exec: HOME is this run's empty temp dir, never ~.
    require_temp_home(env["HOME"], root.parent)
    assert env["HOME"] == str(root / "home") and Path(env["HF_HOME"]).is_relative_to(env["HOME"])
    logpath = root / "agent.log"
    with logpath.open("wb") as out:
        proc = subprocess.Popen([str(binary)], env=env, cwd=root, stdin=subprocess.DEVNULL,
                                stdout=out, stderr=out, start_new_session=True)
    with pidfile.open("a") as f:
        f.write(f"{proc.pid}\n")
    log(f"{engine}: pid {proc.pid} (own process group), port {port}, HOME {env['HOME']}")
    try:
        deadline = time.monotonic() + 30
        while True:
            try:
                if call(port, "GET", "/healthz", timeout=2)[0] == 200:
                    break
            except OSError:
                pass
            if proc.poll() is not None or time.monotonic() > deadline:
                fail(f"{engine} agent did not come up; log:\n{logpath.read_text(errors='replace')[-4000:]}")
            time.sleep(0.2)

        before = call(port, "GET", "/models")
        pull = call(port, "POST", "/models/pull",
                    {"alias": ALIAS, "source": {"kind": "huggingface", "repo": REPO, "file": FILE}})
        log(f"{engine}: POST /models/pull -> {pull[0]} {json.dumps(pull[2])}")
        if pull[0] // 100 != 2 or not (pull[2] or {}).get("transfer_id"):
            fail(f"{engine}: pull was not accepted: {pull}")
        tid = pull[2]["transfer_id"]
        seen, row, started = [], None, time.monotonic()
        while time.monotonic() - started < PULL_TIMEOUT:
            status, ctype, rows = call(port, "GET", "/models/transfers")
            row = next((r for r in rows or [] if r.get("id") == tid), None)
            if row and (not seen or seen[-1] != row["status"]):
                seen.append(row["status"])
            if row and row["status"] in ("complete", "error"):
                break
            time.sleep(0.5)
        else:
            fail(f"{engine}: pull did not finish within {PULL_TIMEOUT:.0f}s (last row {row})")
        elapsed = time.monotonic() - started
        log(f"{engine}: transfer {tid} {' -> '.join(seen)} in {elapsed:.1f}s")
        transfers = (status, ctype, rows)
        # The catalog rescan after a pull is asynchronous on both agents.
        models, deadline = None, time.monotonic() + 20
        while time.monotonic() < deadline:
            models = call(port, "GET", "/models")
            if any(m.get("alias") == ALIAS for m in models[2] or []):
                break
            time.sleep(0.25)
        files = sorted(str(p.relative_to(root / "models")) for p in (root / "models").rglob("*")
                       if p.is_file())
        return {"root": root, "port": port, "pid": proc.pid, "tid": tid, "seen": seen,
                "before": before, "pull": pull, "transfers": transfers, "row": row,
                "models": models, "files": files}
    finally:
        stop(proc)


def stop(proc):
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
            proc.wait(timeout=8)
        except (ProcessLookupError, subprocess.TimeoutExpired):
            pass
    try:
        os.killpg(proc.pid, signal.SIGKILL)  # stragglers (an `hf` child) in its group
    except ProcessLookupError:
        pass
    proc.wait()


def normal(value, root, port, tid):
    """Drop only what differs by run: transfer id, wall-clock timestamps, the temp root, the port."""
    if isinstance(value, dict):
        out = {}
        for k, v in value.items():
            if k in ("id", "transfer_id") and v == tid:
                out[k] = "TID"
            elif k in ("started_at", "completed_at", "mtime", "modified_at", "scanned_at") and v is not None:
                out[k] = "TS"
            else:
                out[k] = normal(v, root, port, tid)
        return out
    if isinstance(value, list):
        return [normal(v, root, port, tid) for v in value]
    if isinstance(value, str):
        return value.replace(str(root), "ROOT").replace(f"127.0.0.1:{port}", "127.0.0.1:PORT")
    return value


def check_engine(engine, r, ref):
    root = r["root"]
    row = r["row"]
    if row["status"] != "complete" or row.get("error"):
        fail(f"{engine}: pull ended {row['status']}: {row.get('error')}")
    target = root / "models" / f"{ALIAS}.gguf"
    if not target.is_file():
        fail(f"{engine}: {target} missing; files: {r['files']}")
    data = target.read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    if len(data) != ref["size"] or digest != ref["sha256"]:
        fail(f"{engine}: on disk {len(data)} B sha256 {digest}; HF says {ref['size']} B {ref['sha256']}")
    if row.get("bytes_downloaded") != ref["size"] or row.get("bytes_total") != ref["size"]:
        fail(f"{engine}: transfer row bytes {row.get('bytes_downloaded')}/{row.get('bytes_total')} != {ref['size']}")
    if row.get("target_path") != str(target):
        fail(f"{engine}: transfer row target_path {row.get('target_path')} != {target}")
    status, ctype, models = r["models"]
    if status != 200 or ctype != "application/json":
        fail(f"{engine}: GET /models -> {status} {ctype}")
    entry = next((m for m in models if m.get("alias") == ALIAS), None)
    if entry is None:
        fail(f"{engine}: {ALIAS} not in /models: {[m.get('alias') for m in models]}")
    if entry.get("path") != str(target):
        fail(f"{engine}: /models path {entry.get('path')} != {target}")
    log(f"{engine}: {target.name} {len(data)} B sha256 {digest} == HF; /models has {ALIAS} "
        f"(size_mb={entry.get('size_mb')}, general_name={entry.get('general_name')!r})")
    return entry


def compare(rust, hem):
    def view(r):
        n = lambda v: normal(v, r["root"], r["port"], r["tid"])  # noqa: E731
        entry = next(m for m in r["models"][2] if m.get("alias") == ALIAS)
        return {
            "GET /models before (status class, content-type, body)":
                (r["before"][0] // 100, r["before"][1], n(r["before"][2])),
            "POST /models/pull (status class, content-type)": (r["pull"][0] // 100, r["pull"][1]),
            "POST /models/pull body": n(r["pull"][2]),
            "GET /models/transfers (status class, content-type)":
                (r["transfers"][0] // 100, r["transfers"][1]),
            "transfer row": n(r["row"]),
            "terminal status sequence end": r["seen"][-1],
            "GET /models (status class, content-type)": (r["models"][0] // 100, r["models"][1]),
            "GET /models aliases": sorted(m.get("alias") for m in r["models"][2]),
            "GET /models entry": n(entry),
            "files under model dir": r["files"],
        }
    a, b = view(rust), view(hem)
    diffs = [k for k in a if a[k] != b[k]]
    for k in a:
        log(f"compare {'OK  ' if a[k] == b[k] else 'DIFF'} {k}: "
            f"{json.dumps(a[k], sort_keys=True)}" + ("" if a[k] == b[k] else f"\n       v0.9.7: {json.dumps(b[k], sort_keys=True)}"))
    if diffs:
        fail(f"Rust and v0.9.7 differ in: {diffs}")


def main():
    rust_bin, oracle_bin, run_dir, pidfile = map(Path, sys.argv[1:5])
    run_dir = run_dir.resolve()
    hf_bin = os.environ["WITCHGRID_LIVE_HF_HF_BIN"]
    hf_pythonpath = os.environ.get("WITCHGRID_LIVE_HF_PYTHONPATH", "")
    if hashlib.sha256(oracle_bin.read_bytes()).hexdigest() != ORACLE_SHA256:
        fail("v0.9.7 oracle SHA-256 mismatch")
    real_wg = real_home() / ".witchgrid"
    wg_before = sorted((str(p), p.stat().st_mtime_ns) for p in real_wg.rglob("*")) if real_wg.exists() else None

    ref = hf_reference()
    log(f"HF reference: {REPO}/{FILE} {ref['size']} B sha256 {ref['sha256']}")

    cp = ThreadingHTTPServer(("127.0.0.1", 0), StubCp)
    threading.Thread(target=cp.serve_forever, daemon=True).start()
    try:
        results = {}
        for engine, binary in (("rust", rust_bin), ("hemlock", oracle_bin)):
            root = run_dir / engine
            root.mkdir()
            results[engine] = run_agent(engine, binary, root, cp.server_address[1], hf_bin, hf_pythonpath, pidfile)
    finally:
        cp.shutdown()

    check_engine("rust", results["rust"], ref)
    check_engine("v0.9.7", results["hemlock"], ref)
    compare(results["rust"], results["hemlock"])

    wg_after = sorted((str(p), p.stat().st_mtime_ns) for p in real_wg.rglob("*")) if real_wg.exists() else None
    if wg_after != wg_before:
        fail(f"{real_wg} changed during the run")
    log(f"PASS: both agents pulled {REPO}/{FILE} ({ref['size']} B, sha256 {ref['sha256']}); "
        "semantic comparison Rust == v0.9.7")


if __name__ == "__main__":
    main()
