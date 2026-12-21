#!/usr/bin/python3
"""Real workload: the REAL llama-server under real agents and real CPs.

Matrix: CP in {v0.9.7, Rust} x agent in {v0.9.7, Rust}, one CPU-only node
per cell. The workload is the installed llama.cpp `llama-server` (copied
into each agent's private `~/.witchgrid/llama-server/<tag>/build/bin` with
`current` pointing at it, the release's source-build layout) serving a
tiny deterministic llama GGUF generated offline by gen_tiny_llama.py with
the installed `gguf` package. Every Rust-containing cell is compared to
the all-v0.9.7 cell after fleet_interop's normalization; the core
assertion is that the real child's argv and environment, read from
/proc/<pid>/cmdline and environ, are equal.

No GPU: every agent (so every child) runs with CUDA_VISIBLE_DEVICES=""
and LLAMA_ARG_THREADS=4 (llama.cpp's env form of --threads; the
intent-only profile has no threads intent), the profiles carry
`gpu_layers: 0` (CPU-only placement, the agent sets the child's
CUDA_VISIBLE_DEVICES="" itself), the suite is pinned to 4 CPUs, and each
cell asserts the workload log shows CUDA found no device and that no
workload pid ever appears in the real `nvidia-smi --query-compute-apps`.

Loopback only: the release argv binds llama-server to 0.0.0.0, so the
suite re-executes itself inside `unshare --user --map-root-user --net`
(a private network namespace with only `lo`); it skips if that is not
possible rather than binding a real server on the LAN.

Env (oracles are SHA-256 checked and copied to private paths):
  WITCHGRID_HEMLOCK_CP_ORACLE   v0.9.7 witchgrid-cp-linux-x86_64
  WITCHGRID_HEMLOCK_ORACLE      v0.9.7 witchgrid-agent-linux-x86_64
  WITCHGRID_REAL_LLAMA_SERVER   default /usr/local/bin/llama-server (absent: skip)
  WITCHGRID_GGUF_PYTHONPATH     site-packages holding the `gguf` package
                                (default ~/.local/lib/python3.10/site-packages
                                of the invoking user; not importable: skip)
Build both Rust crates first (target/debug). Run:
  env -i HOME="$(mktemp -d)" PATH=/usr/bin:/bin LANG=C \\
    WITCHGRID_HEMLOCK_CP_ORACLE=... WITCHGRID_HEMLOCK_ORACLE=... \\
    /usr/bin/python3 -I rust-cp/tests/real_workload.py [Class[.test]]
"""

import contextlib
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import pwd
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = Path(__file__).resolve().parent
LLAMA_ENV = "WITCHGRID_REAL_LLAMA_SERVER"
GGUF_ENV = "WITCHGRID_GGUF_PYTHONPATH"
NETNS_ENV = "WITCHGRID_REAL_WORKLOAD_NETNS"
SKIP_ENV = "WITCHGRID_REAL_WORKLOAD_SKIP"
NVIDIA_SMI = "/usr/bin/nvidia-smi"
LLAMA_TAG = "b8635"
THREADS = 4
CONTEXT = 512
SEED = 42
MAX_TOKENS = 8


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


fi = _load("fleet_interop", HERE / "fleet_interop.py")
cpp, agp = fi.cpp, fi.agp
must, wait = fi.must, fi.wait

CELLS = {
    # label: (cp engine, (node-a agent,))
    "cp-hemlock/agent-hemlock": ("hemlock", ("hemlock",)),
    "cp-rust/agent-hemlock": ("rust", ("hemlock",)),
    "cp-hemlock/agent-rust": ("hemlock", ("rust",)),
    "cp-rust/agent-rust": ("rust", ("rust",)),
}
BASELINE = "cp-hemlock/agent-hemlock"
CHAT = {"messages": [{"role": "user", "content": "hello witch"}], "temperature": 0, "seed": SEED,
        "max_tokens": MAX_TOKENS}
# Environment of the real child compared across agents. v0.9.7 posix_spawns
# with the agent's whole environment; Rust drops WITCHGRID_SHARED_SECRET
# (rust-agent/PARITY.md), asserted separately below.
CHILD_ENV_KEYS = ("CUDA_VISIBLE_DEVICES", "LD_LIBRARY_PATH", "LLAMA_ARG_THREADS", "HOME", "PATH", "TMPDIR",
                  "LANG", "WITCHGRID_NODE_ID", "WITCHGRID_DATA_DIR", "WITCHGRID_MODEL_DIR")
CUDA_NONE = "no CUDA-capable device is detected"
CUDA_USED = re.compile(r"\bCUDA\d+\b|using device CUDA|offloaded [1-9]\d*/\d+ layers to GPU")


class Engine:
    """The real llama-server and the generated model, shared by all cells."""
    binary = None
    sha256 = None
    version = None
    model = None
    model_sha256 = None
    workdir = None


def skip_reason():
    if os.environ.get(SKIP_ENV):
        return os.environ[SKIP_ENV]
    binary = Path(os.environ.get(LLAMA_ENV, "/usr/local/bin/llama-server"))
    if not binary.is_file():
        return f"real llama-server not found at {binary} (set {LLAMA_ENV})"
    return None


def setUpModule():
    reason = skip_reason()
    if reason:
        raise unittest.SkipTest(reason)
    os.sched_setaffinity(0, sorted(os.sched_getaffinity(0))[:THREADS])
    Engine.workdir = tempfile.TemporaryDirectory(prefix="witchgrid-real-engine-", dir="/tmp")
    work = Path(Engine.workdir.name)
    source = Path(os.environ.get(LLAMA_ENV, "/usr/local/bin/llama-server"))
    Engine.binary = work / "llama-server"
    shutil.copyfile(source, Engine.binary)
    Engine.binary.chmod(0o700)
    Engine.sha256 = hashlib.sha256(Engine.binary.read_bytes()).hexdigest()
    version = subprocess.run([Engine.binary, "--version"], capture_output=True, text=True, timeout=30,
                             env={"PATH": "/usr/bin:/bin", "LANG": "C", "CUDA_VISIBLE_DEVICES": ""},
                             stdin=subprocess.DEVNULL)
    Engine.version = re.search(r"version: (\S+ \(\S+\))", version.stdout + version.stderr)
    Engine.version = Engine.version and Engine.version.group(1)
    must(Engine.version, f"llama-server --version: {version.stdout} {version.stderr}")
    # The model, twice: generation must be byte-for-byte deterministic.
    site = os.environ.get(GGUF_ENV, "")
    digests = []
    for name in ("tiny.gguf", "again.gguf"):
        result = subprocess.run(["/usr/bin/python3", "-I", str(HERE / "gen_tiny_llama.py"), site, str(work / name)],
                                capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL,
                                env={"PATH": "/usr/bin:/bin", "LANG": "C"})
        if result.returncode != 0:
            if "No module named 'gguf'" in result.stderr:
                raise unittest.SkipTest(f"python gguf package not importable from {site!r} (set {GGUF_ENV})")
            raise AssertionError(f"gen_tiny_llama.py failed: {result.stderr[-2000:]}")
        digests.append(hashlib.sha256((work / name).read_bytes()).hexdigest())
    must(digests[0] == digests[1], f"model generation is not deterministic: {digests}")
    Engine.model = work / "tiny.gguf"
    Engine.model_sha256 = digests[0]
    print(json.dumps({"llama_server": str(source), "sha256": Engine.sha256, "version": Engine.version,
                      "model_sha256": Engine.model_sha256, "model_bytes": Engine.model.stat().st_size}),
          flush=True)


def tearDownModule():
    if Engine.workdir is not None:
        Engine.workdir.cleanup()


# ── nodes ─────────────────────────────────────────────────────────────────

class RealNode(fi.Node):
    """A CPU-only agent host: the fake inventory tools with no GPUs, the real
    llama-server as the managed install, the generated model."""

    def stage(self):
        agp.stage_inventory(self)
        agp.write_inventory(self, "nvidia.gpus", "")  # a CPU box
        install = self.root / "home/.witchgrid/llama-server"
        self.engine_binary = install / LLAMA_TAG / "build/bin/llama-server"
        self.engine_binary.parent.mkdir(parents=True)
        shutil.copyfile(Engine.binary, self.engine_binary)
        self.engine_binary.chmod(0o700)
        must(hashlib.sha256(self.engine_binary.read_bytes()).hexdigest() == Engine.sha256, "engine copy")
        (install / "current").symlink_to(install / LLAMA_TAG)  # what activate leaves behind
        shutil.copyfile(Engine.model, self.root / "models/tiny.gguf")
        self.seen_logs = set()

    def env(self, secret):
        env = super().env(secret)
        env.update({"CUDA_VISIBLE_DEVICES": "", "LLAMA_ARG_THREADS": str(THREADS)})
        return env

    def workload_pids(self):
        """Live processes running this node's copy of llama-server."""
        pids = []
        for entry in Path("/proc").iterdir():
            if entry.name.isdigit():
                with contextlib.suppress(OSError):
                    if os.readlink(entry / "exe") == str(self.engine_binary):
                        pids.append(int(entry.name))
        return sorted(pids)

    def launches(self):
        return {pid: {"pid": pid} for pid in self.workload_pids()}

    def remember_logs(self):
        for row in self.rows():
            if row.get("log_path"):
                self.seen_logs.add(row["log_path"])

    def kill_workloads(self):
        with contextlib.suppress(Exception):
            self.remember_logs()
        for pid in self.workload_pids():
            with contextlib.suppress(ProcessLookupError, FileNotFoundError, OSError):
                pidfd = os.pidfd_open(pid)
                try:
                    if os.readlink(f"/proc/{pid}/exe") == str(self.engine_binary):
                        signal.pidfd_send_signal(pidfd, signal.SIGKILL)
                finally:
                    os.close(pidfd)
        for log in self.seen_logs:
            if re.fullmatch(r"/tmp/witchgrid-[0-9A-Za-z_-]{8,64}\.log", log):
                Path(log).unlink(missing_ok=True)


class RealCell(fi.Cell):
    node_class = RealNode


@contextlib.contextmanager
def real_cell(label):
    with fi.cell(label, cells=CELLS, cell_class=RealCell, prefix="witchgrid-real") as c:
        yield c


class GpuWatch:
    """Polls the real nvidia-smi for compute-app pids during a cell."""

    def __init__(self):
        self.seen = set()
        self.samples = 0
        self.error = None
        self.available = Path(NVIDIA_SMI).is_file()
        self.stop_event = threading.Event()
        self.thread = threading.Thread(target=self.poll, daemon=True)

    def sample(self):
        result = subprocess.run([NVIDIA_SMI, "--query-compute-apps=pid", "--format=csv,noheader"],
                                capture_output=True, text=True, timeout=20, stdin=subprocess.DEVNULL,
                                env={"PATH": "/usr/bin:/bin", "LANG": "C"})
        if result.returncode != 0:
            self.error = f"nvidia-smi exited {result.returncode}: {result.stderr.strip()[-300:]}"
            return
        self.samples += 1
        self.seen.update(int(line) for line in result.stdout.split() if line.strip().isdigit())

    def poll(self):
        while True:
            with contextlib.suppress(OSError, subprocess.SubprocessError):
                self.sample()
            if self.stop_event.wait(1.0):
                return

    def __enter__(self):
        if self.available:
            self.thread.start()
        return self

    def __exit__(self, *exc):
        if self.available:
            self.stop_event.set()
            self.thread.join(timeout=30)
            with contextlib.suppress(OSError, subprocess.SubprocessError):
                self.sample()
        return False

    def check(self, pids):
        if not self.available:
            print(json.dumps({"nvidia_smi_check": f"skipped: {NVIDIA_SMI} absent"}), flush=True)
            return "skipped"
        must(self.samples > 0, f"nvidia-smi never answered: {self.error}")
        listed = sorted(self.seen & set(pids))
        must(not listed, f"test llama-server pids listed as GPU compute apps: {listed}")
        print(json.dumps({"nvidia_smi_check": {"samples": self.samples, "workload_pids": sorted(pids),
                                               "listed": listed}}), flush=True)
        return "ok"


# ── scenario ──────────────────────────────────────────────────────────────

def shape(value):
    """JSON key structure: object members and value types, no values."""
    if isinstance(value, dict):
        return {k: shape(v) for k, v in sorted(value.items())}
    if isinstance(value, list):
        return [shape(v) for v in value]
    if isinstance(value, bool) or value is None:
        return type(value).__name__
    if isinstance(value, (int, float)):
        return "number"
    return type(value).__name__


def sse_events(data):
    """Split an SSE body into its `data:` payloads, asserting the framing."""
    text = data.decode("utf-8")
    must(text.endswith("data: [DONE]\n\n"), f"SSE does not end with [DONE]: {text[-200:]!r}")
    events = [block for block in text.split("\n\n") if block]
    must(all(block.startswith("data: ") and "\n" not in block for block in events),
         f"SSE framing: {events[:3]!r}")
    return [block[len("data: "):] for block in events]


class RealRun(fi.Run):
    """The real-engine scenario on one cell (steps 1-9 of the brief)."""

    def __init__(self, c):
        super().__init__(c)
        self.node = c.nodes["node-a"]
        self.workload_pids = set()
        self.observed = {}  # engine-specific facts, asserted inline, not compared

    def pid_alive(self, pid):
        return pid in self.node.workload_pids()

    def remember(self):
        self.workload_pids.update(self.node.workload_pids())
        self.node.remember_logs()

    # 1. register, catalog, capabilities.
    def boot(self):
        c = self.c
        wait(lambda: [n["node_id"] for n in self.nodes()] == ["node-a"], "agent registers")
        wait(lambda: all(n.get("runtime") for n in self.nodes()), "runtime advertised")
        nodes = self.node_view()
        must(nodes[0]["gpus"] == [], f"CPU-only node: {nodes}")
        self.record("1.nodes", nodes)
        runtime = self.nodes()[0]["runtime"]
        self.record("1.runtime", c.norm(runtime))
        wait(lambda: len(c.json("GET", "/api/catalog")[1] or []) == 1, "catalog lists the model")
        catalog = c.call("GET", "/api/catalog")
        must(catalog["body"][0]["alias"] == "tiny", f"catalog: {catalog}")
        self.record("1.catalog", catalog)
        caps = c.call("GET", "/api/capabilities")
        must(caps["status"] == 200, f"capabilities: {caps}")
        llama = json.dumps(caps["body"])
        for flag in ("ctx-size", "gpu-layers", "flash-attn", "threads", "cache-type-k"):
            must(f'"{flag}"' in llama, f"real --help probe lacks {flag}")
        self.record("1.capabilities", caps)

    # 2. profiles and spawn through the CP.
    def define_profiles(self):
        c = self.c
        self.ports = {n: c.port(f"wl-{n}") for n in ("chat", "chatx")}
        self.profiles = {
            "chat": {"binary": "llama-server", "intent": {"context": CONTEXT, "gpu_layers": 0, "parallel_slots": 1},
                     "model_alias": "tiny", "default_port": self.ports["chat"], "context": CONTEXT,
                     "kv_type": "f16"},
            "chatx": {"binary": "llama-server",
                      "intent": {"context": 256, "gpu_layers": 0, "flash_attention": False},
                      "extra_flags": ["--threads", "2", "--batch-size", "64", "--metrics"],
                      "model_alias": "tiny", "default_port": self.ports["chatx"], "context": 256,
                      "kv_type": "f16"},
        }
        for name, profile in self.profiles.items():
            self.record(f"2.create-{name}", c.call("POST", "/api/profiles", {"name": name, "profile": profile}))
            c.fps[cpp.fingerprint(profile)] = f"<fp:{name}>"
        self.ids = {}
        for name, body in (("chat", {"profile": "chat"}), ("chatx", {"profile": "chatx", "node_id": "node-a"})):
            status, reply = c.json("POST", "/services", body, timeout=120)
            must(status == 201, f"spawn {name}: {status} {reply}")
            self.ids[name] = (reply["node_id"], reply["id"])
            c.label_service(reply["id"], f"{name}#1", reply.get("pid"))
            c.generation[name] = 1
            self.record(f"2.spawn-{name}", c.norm(reply))
        self.remember()

    # 3. the real child's argv and environment.
    def child(self, name):
        pid = self.pid_of(name)
        must(self.pid_alive(pid), f"{name} pid {pid} is not the real llama-server")
        argv = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")[:-1]
        environ = dict(item.split(b"=", 1) for item in Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
                       if b"=" in item)
        environ = {k.decode(): v.decode() for k, v in environ.items()}
        return pid, [a.decode() for a in argv], environ, os.readlink(f"/proc/{pid}/cwd")

    def argv_env(self):
        c = self.c
        for name in self.profiles:
            pid, argv, environ, cwd = self.child(name)
            must(environ.get("CUDA_VISIBLE_DEVICES") == "", f"{name}: CUDA visible: {environ}")
            must(environ.get("LLAMA_ARG_THREADS") == str(THREADS), f"{name}: threads env")
            self.record(f"3.argv-{name}", [c.norm_text(a) for a in argv])
            self.record(f"3.env-{name}", {k: c.norm_text(environ[k]) if k in environ else "<absent>"
                                          for k in CHILD_ENV_KEYS})
            self.record(f"3.env-keys-{name}", sorted(k for k in environ if k != "WITCHGRID_SHARED_SECRET"))
            self.record(f"3.cwd-{name}", c.norm_text(cwd))
            self.observed[f"secret-in-child-env-{name}"] = "WITCHGRID_SHARED_SECRET" in environ

    # 4. readiness, resolve, inference through the CP and direct.
    def completion(self, name, *, via_cp=True, body=None):
        body = body or CHAT
        if via_cp:
            status, _, headers, data = self.c.raw("POST", f"/v1/llama/{name}/v1/chat/completions", body,
                                                  {"Content-Type": "application/json"}, timeout=120)
        else:
            status, _, headers, data = cpp.request(self.ports[name], "POST", "/v1/chat/completions", body,
                                                   {"Content-Type": "application/json"}, timeout=60)
        must(status == 200, f"completion {name} via_cp={via_cp}: {status} {data[:300]!r}")
        if via_cp:
            self.observed[f"buffered-framing-{name}"] = {k: headers.get(k) is not None
                                                         for k in ("transfer-encoding", "content-length")}
        reply = json.loads(data)
        text = reply["choices"][0]["message"]["content"]
        must(isinstance(text, str) and text, f"empty completion: {reply}")
        return {"status": status, "content-type": headers.get("content-type"), "shape": shape(reply),
                "text": text, "finish_reason": reply["choices"][0].get("finish_reason"),
                "model": reply.get("model"), "system_fingerprint": reply.get("system_fingerprint"),
                "completion_tokens": reply.get("usage", {}).get("completion_tokens")}

    def stream(self, name):
        status, _, headers, data = self.c.raw("POST", f"/v1/llama/{name}/v1/chat/completions",
                                              dict(CHAT, stream=True), {"Content-Type": "application/json"},
                                              timeout=120)
        must(status == 200, f"SSE {name}: {status} {data[:300]!r}")
        # Transport framing is a CP property (rust-cp/PARITY.md difference
        # 16): kept out of the compared record, asserted per CP engine.
        self.observed[f"sse-framing-{name}"] = {k: headers.get(k) for k in ("transfer-encoding", "content-length",
                                                                          "connection")}
        events = sse_events(data)
        chunks = [json.loads(e) for e in events[:-1]]
        text = "".join((ch.get("choices") or [{}])[0].get("delta", {}).get("content") or "" for ch in chunks)
        shapes = []
        for chunk in chunks:  # consecutive identical shapes collapse (token count is compared via text)
            s = shape(chunk)
            if not shapes or shapes[-1] != s:
                shapes.append(s)
        return {"status": status, "content-type": headers.get("content-type"),
                "cache-control": headers.get("cache-control"), "events": len(events), "chunk-shapes": shapes,
                "text": text, "done": events[-1] == "[DONE]"}

    def serve(self):
        c = self.c
        for name in self.profiles:
            ready = wait(lambda: (r := c.json("GET", f"/api/ready/{name}"))[1].get("ready") and r,
                         f"{name} ready", limit=60)
            self.record(f"4.ready-{name}", c.norm(ready[1]))
            self.record(f"4.resolve-{name}", c.call("GET", f"/resolve/{name}"))
        texts = {}
        for name in self.profiles:
            buffered = self.completion(name)
            again = self.completion(name)
            must(again["text"] == buffered["text"], f"{name}: temperature 0 not repeatable: {buffered} {again}")
            self.record(f"4.chat-{name}", buffered)
            streamed = self.stream(name)
            must(streamed["text"] == buffered["text"], f"{name}: SSE text {streamed['text']!r} "
                                                       f"!= buffered {buffered['text']!r}")
            self.record(f"4.sse-{name}", streamed)
            direct = self.completion(name, via_cp=False)
            must(direct["text"] == buffered["text"], f"{name}: direct differs from via-CP")
            self.record(f"4.direct-{name}", direct)
            status, body = agp.request(self.ports[name], "GET", "/health", timeout=10)
            self.record(f"4.direct-health-{name}", [status, body])
            texts[name] = buffered["text"]
        self.observed["texts"] = texts

    # 5. heartbeat: the listing with vram and fingerprint fields.
    def heartbeat(self):
        time.sleep(2.5 * fi.HEARTBEAT_S)
        services = self.services()
        self.record("5.services", self.view(services))
        self.record("5.service-keys", sorted({k for e in services for k in e}))

    # 6. log tail.
    def logs(self):
        c = self.c
        for name in self.profiles:
            node, sid = self.ids[name]
            status, _, headers, data = c.raw("GET", f"/services/log/{node}/{sid}")
            text = data.decode("utf-8", "replace")
            must(status == 200, f"log {name}: {status} {text[:300]}")
            must(CUDA_NONE in text, f"{name}: log does not show CUDA disabled")
            must(not CUDA_USED.search(text), f"{name}: log shows a CUDA device in use")
            self.record(f"6.log-{name}", {
                "status": status, "content-type": headers.get("content-type"),
                "cuda-none": CUDA_NONE in text, "cuda-used": bool(CUDA_USED.search(text)),
                "listening": f"server is listening on http://0.0.0.0:{self.ports[name]}" in text,
                "model-loaded": "model loaded" in text, "threads": re.findall(r"n_threads = (\d+)", text)[:1],
                "served-request": "POST /v1/chat/completions" in text or "srv  log_server_r" in text,
            })

    # 7. stop through the CP with grace_s.
    def stop(self):
        c = self.c
        node, sid = self.ids["chatx"]
        pid = self.pid_of("chatx")
        self.remember()
        reply = c.call("POST", "/services/stop", {"id": sid, "node_id": node, "grace_s": 5})
        must(reply["status"] in (200, 204), f"stop: {reply}")
        self.record("7.stop", reply)
        wait(lambda: not self.pid_alive(pid), "real chatx process exits")
        wait(lambda: fi.port_open(self.ports["chatx"]) is None, "chatx port closed")
        log = next(iter(r["log_path"] for r in self.node.rows() if r["id"] == sid), None)
        graceful = log is not None and "cleaning up before exit" in Path(log).read_text(errors="replace")
        must(graceful, f"chatx did not shut down through its SIGTERM handler ({log})")
        self.record("7.graceful-exit", graceful)
        self.record("7.services", self.view(self.services()))
        self.record("7.agent-rows", self.agent_rows())

    # 8. auto-spawn on first request.
    def autospawn(self):
        c = self.c
        node, sid = self.ids["chat"]
        pid = self.pid_of("chat")
        reply = c.call("POST", "/services/stop", {"id": sid, "node_id": node})
        must(reply["status"] in (200, 204), f"stop chat: {reply}")
        self.record("8.stop-chat", reply)
        wait(lambda: not self.pid_alive(pid), "real chat process exits")
        wait(lambda: fi.port_open(self.ports["chat"]) is None, "chat port closed")
        self.record("8.ready-before", c.call("GET", "/api/ready/chat"))
        served = self.completion("chat")
        must(served["text"] == self.observed["texts"]["chat"], f"auto-spawned text differs: {served}")
        self.record("8.autospawn-served", served)
        fresh = self.running("chat")
        must(len(fresh) == 1 and fresh[0]["pid"] != pid, f"one fresh auto-spawned chat: {fresh}")
        must(self.pid_alive(fresh[0]["pid"]), "auto-spawned chat is the real llama-server")
        self.ids["chat"] = (fresh[0]["node_id"], fresh[0]["id"])
        self.remember()
        self.record("8.argv", [c.norm_text(a) for a in self.child("chat")[1]])
        self.record("8.services", self.view(self.services()))

    # 9. agent swap with the real workload running.
    def swap(self):
        c = self.c
        node = self.node
        first = node.engine
        other = "rust" if first == "hemlock" else "hemlock"
        pid = self.pid_of("chat")
        before = self.view(self.services())
        rows = self.agent_rows(running_only=True)
        for engine in (other, first):
            node.stop()
            must(fi.port_open(self.ports["chat"]) == 200, f"workload unreachable with no agent ({engine})")
            node.start(engine, c.secret)
            wait(self.converged(before), f"CP view converges after node-a -> {engine}", limit=40)
            time.sleep(2.5)  # several watchdog ticks: nothing may relaunch
            must(node.workload_pids() == [pid], f"workload adopted, not restarted, after swap to {engine}: "
                                                f"{node.workload_pids()} vs {pid}")
            now = self.agent_rows(running_only=True)
            must(now == rows, f"agent rows unchanged after swap to {engine}: before {rows} after {now}")
            served = self.completion("chat")
            must(served["text"] == self.observed["texts"]["chat"], "served text after swap")
            self.record(f"9.agent-{'back' if engine == first else 'swapped'}",
                        {"services": self.view(self.services()), "served": served,
                         "same-pid": node.workload_pids() == [pid]})

    def teardown(self):
        """Stop what is left through the CP, so the cell ends clean."""
        c = self.c
        self.remember()
        for entry in self.running("chat"):
            c.call("POST", "/services/stop", {"id": entry["id"], "node_id": entry["node_id"], "grace_s": 5})
        wait(lambda: not self.node.workload_pids(), "no real llama-server left")

    def scenario(self):
        self.c.start(cpp.SECRET)
        with GpuWatch() as watch:
            for step in (self.boot, self.define_profiles, self.argv_env, self.serve, self.heartbeat, self.logs,
                         self.stop, self.autospawn, self.swap, self.teardown):
                step()
                self.remember()
        must(self.workload_pids, "no workload pid observed")
        self.observed["nvidia-smi"] = watch.check(self.workload_pids)
        return self.steps, self.observed


def run_cell(label):
    started = time.monotonic()
    with real_cell(label) as c:
        steps, observed = RealRun(c).scenario()
    observed["wall_s"] = round(time.monotonic() - started, 1)
    print(json.dumps({"cell": label, "observed": observed}, sort_keys=True), flush=True)
    # The core assertion's inputs, printed for the record.
    print(json.dumps({"cell": label, "child": {k: v for k, v in steps if k.startswith("3.")}}, sort_keys=True),
          flush=True)
    if os.environ.get("WITCHGRID_REAL_WORKLOAD_DUMP"):
        print(json.dumps({"cell": label, "steps": steps}, sort_keys=True), flush=True)
    return steps, observed


class RealWorkload(unittest.TestCase):
    """Each Rust-containing cell must equal the all-v0.9.7 cell step by step
    (fleet_interop.compare)."""
    maxDiff = None
    baseline = None

    @classmethod
    def base(cls):
        if RealWorkload.baseline is None:
            RealWorkload.baseline = run_cell(BASELINE)
        return RealWorkload.baseline

    def check(self, label):
        steps, observed = run_cell(label)
        base_steps, base_observed = self.base()
        fi.compare(self, base_steps, steps, label)
        # Same argv, same seed, temperature 0: the same tokens.
        self.assertEqual(observed["texts"], base_observed["texts"])
        cp_engine, (engine,) = CELLS[label]
        for name in ("chat", "chatx"):
            # The one known environment difference (rust-agent/PARITY.md):
            # v0.9.7 passes the agent's shared secret to the child, Rust
            # removes it.
            self.assertEqual(observed[f"secret-in-child-env-{name}"], engine == "hemlock")
            self.assertEqual(observed[f"buffered-framing-{name}"], base_observed[f"buffered-framing-{name}"])
            # rust-cp/PARITY.md difference 16: v0.9.7 streams SSE
            # close-delimited, the Rust CP chunked; both close afterwards.
            self.assertEqual(observed[f"sse-framing-{name}"],
                             {"connection": "close", "content-length": None,
                              "transfer-encoding": "chunked" if cp_engine == "rust" else None})

    def test_0_baseline_all_v097(self):
        steps, observed = self.base()
        steps = dict(steps)
        self.assertTrue(observed["secret-in-child-env-chat"])
        self.assertIn(observed["nvidia-smi"], ("ok", "skipped"))
        self.assertEqual(steps["3.env-chat"]["CUDA_VISIBLE_DEVICES"], "")
        self.assertEqual(observed["buffered-framing-chat"], {"content-length": True, "transfer-encoding": False})
        self.assertIsNone(observed["sse-framing-chat"]["transfer-encoding"])

    def test_cp_rust_agent_v097(self):
        self.check("cp-rust/agent-hemlock")

    def test_cp_v097_agent_rust(self):
        self.check("cp-hemlock/agent-rust")

    def test_cp_rust_agent_rust(self):
        self.check("cp-rust/agent-rust")


def enter_netns():
    """Re-execute inside a private user+network namespace; return a skip
    reason when that is not possible."""
    if os.environ.get(NETNS_ENV) == "1":
        subprocess.run(["/usr/bin/ip", "link", "set", "lo", "up"], check=True)
        return None
    reason = skip_reason()
    if reason:
        return reason
    for tool in ("/usr/bin/unshare", "/usr/bin/ip"):
        if not Path(tool).is_file():
            return f"{tool} missing: cannot give the real llama-server a private loopback-only network"
    probe = subprocess.run(["/usr/bin/unshare", "--user", "--map-root-user", "--net", "/bin/true"],
                           capture_output=True, text=True)
    if probe.returncode != 0:
        return f"unprivileged user+net namespaces unavailable ({probe.stderr.strip()}); " \
               "refusing to bind a real llama-server on 0.0.0.0 outside one"
    env = dict(os.environ)
    env[NETNS_ENV] = "1"
    # Resolved here: inside the namespace the user maps to root.
    env.setdefault(GGUF_ENV, os.path.join(pwd.getpwuid(os.getuid()).pw_dir, ".local/lib/python3.10/site-packages"))
    os.execve("/usr/bin/unshare", ["/usr/bin/unshare", "--user", "--map-root-user", "--net", sys.executable, "-I",
                                   str(Path(__file__).resolve()), *sys.argv[1:]], env)
    return None  # not reached


if __name__ == "__main__":
    skip = enter_netns()
    if skip:
        os.environ[SKIP_ENV] = skip
    agp.enable_child_reaping()
    unittest.main(verbosity=2)
