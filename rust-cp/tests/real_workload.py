#!/usr/bin/python3
"""Real workload: the REAL llama-server under real agents and real CPs.

Matrix: CP in {v0.9.7, Rust} x agent in {v0.9.7, Rust}, one CPU-only node
per cell. The workload is the installed llama.cpp `llama-server` (copied
into each agent's private `~/.witchgrid/llama-server/<tag>/build/bin` with
`current` pointing at it, the release's source-build layout) serving a
tiny deterministic llama GGUF generated offline by gen_tiny_llama.py with
the installed `gguf` package. Every Rust-containing cell is compared to
the all-v0.9.7 cell SEMANTICALLY (fleet_interop.compare: HTTP answers via
rust-agent/tests/semantic_http.py, other step values == after
normalization; run ids masked, measured startup times only checked to be
finite numbers >= 0, the /v1/llama Content-Type compared by media type,
C80); the core assertion is that the real child's argv and environment,
read from /proc/<pid>/cmdline and environ, are equal.

Classes (each compares every cell to its baseline step by step):
  RealWorkload  the end-to-end scenario on the 4 single-node cells.
  LayoutApply   declarative layout plan + apply onto the real engine
                (start, restarting profile patch, no-op, a patch the real
                server rejects -> rollback, removal) on the 4 cells.
  MixedFleet    one CP with a v0.9.7 agent and a Rust agent at once,
                placement/routing/inference to both nodes; the Rust CP
                against the v0.9.7 CP.
  Adoption      real llama-servers the agent never launched: boot orphan
                discovery, unmanaged inventory and kill through the CP,
                adoption into a stopped row (rust-agent/DEVIATIONS.md C9/C10
                for an argv the row did not produce) on the 4 cells.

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
cpp, agp, sem = fi.cpp, fi.agp, fi.sem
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
    # Loopback only: the private network namespace has no other interface.
    # (/proc/net/dev is per network namespace; /sys/class/net is not
    # remounted here.)
    interfaces = sorted(line.split(":")[0].strip() for line in Path("/proc/net/dev").read_text().splitlines()[2:])
    must(os.environ.get(NETNS_ENV) == "1" and interfaces == ["lo"], f"not in a loopback-only netns: {interfaces}")
    print(json.dumps({"network_interfaces": interfaces}), flush=True)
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


def media_type(content_type):
    """The media type of a Content-Type, lower-cased, parameters dropped."""
    return sem.normalize_content_type(content_type).split(";", 1)[0] if content_type else content_type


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

    def layout_norm(self, value):
        """Reply normalizer for layout answers (/api/layout, plan, apply):
        Cell.norm, then cp_parity.scrub (run ids anywhere in a string, e.g.
        an apply's `note`; embedded timestamps; durations), then
        measured_times. Applied at receipt: cp_parity.scrub passes a Reply
        through untouched."""
        return measured_times(self.c.scrubbed(value))

    def layout_call(self, method, path, body=None, **kw):
        return self.c.call(method, path, body, norm=self.layout_norm, **kw)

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
        content_type = headers.get("content-type")
        if via_cp:
            # Media type only, parameters dropped (rust-agent/DEVIATIONS.md
            # C80; the /v1/llama relay itself is C77): v0.9.7 forces
            # `application/json`, the Rust CP relays llama-server's own
            # `application/json; charset=utf-8`. Direct answers come from the
            # same llama-server on both sides and stay exact.
            must(sem.is_json_type(content_type), f"completion {name} via CP: Content-Type {content_type!r}")
            content_type = media_type(content_type)
        return {"status": status, "content-type": content_type, "shape": shape(reply),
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
    print(json.dumps({"cell": label, "observed": observed}, sort_keys=True, default=fi.describe), flush=True)
    # The core assertion's inputs, printed for the record.
    print(json.dumps({"cell": label, "child": {k: v for k, v in steps if k.startswith("3.")}}, sort_keys=True,
                     default=fi.describe), flush=True)
    if os.environ.get("WITCHGRID_REAL_WORKLOAD_DUMP"):
        print(json.dumps({"cell": label, "steps": steps}, sort_keys=True, default=fi.describe), flush=True)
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


# ── declarative layout with the real binary (A9 part 1) ───────────────────

RUN_KEYS = ("n", "op", "profile", "node_id", "gpus", "port", "ok", "error", "restart", "rollback")
BAD_FLAG = "--witchgrid-no-such-flag"


MEASURED_TIMES = ("est_s", "expected_s")


def measured_times(value, key=None):
    """Startup estimates come from the measured time to healthy of the
    last start (wall clock) and vary between two runs of the same binaries,
    so their values are not compared: each must be present (the key stays,
    so the key sets are still compared) and a finite number >= 0 on its
    own side; the value becomes "<timing>". The one exception is not a
    timing: `expected_s: -1` is the "stopped, does not come back" sentinel
    of a removal's downtime entry (cp/layout.hml, rust-cp/src/layout.rs),
    kept and compared exactly."""
    if isinstance(value, dict):
        return {k: measured_times(v, k) for k, v in value.items()}
    if isinstance(value, list):
        return [measured_times(v) for v in value]
    if key == "expected_s" and type(value) in (int, float) and value == -1:
        return value
    if key in MEASURED_TIMES:
        must(sem.number(value) and value >= 0, f"{key} is not a finite number >= 0: {value!r}")
        return "<timing>"
    return value


class LayoutRun(RealRun):
    """Plan + apply through the CP onto the real engine, one CPU node:
      L1 start chat where nothing runs (pins it);
      L2 a profile patch that changes the fingerprint: restart;
      L3 the current layout again: no-op, nothing touched;
      L4 a patch the real server rejects at startup: the apply fails its
         health wait and rolls back (old profile, old argv, serving);
      L5 an empty layout with keep_unlisted false: removal."""

    def define_chat(self):
        c = self.c
        self.ports = {"chat": c.port("wl-chat")}
        self.profiles = {"chat": {"binary": "llama-server",
                                  "intent": {"context": CONTEXT, "gpu_layers": 0, "parallel_slots": 1},
                                  "model_alias": "tiny", "default_port": self.ports["chat"], "context": CONTEXT,
                                  "kv_type": "f16"}}
        self.record("L0.create-chat", c.call("POST", "/api/profiles", {"name": "chat",
                                                                       "profile": self.profiles["chat"]}))
        self.fingerprint()
        self.record("L0.layout", self.layout_call("GET", "/api/layout"))
        self.ids = {}

    def fingerprint(self):
        """Label the stored profile's fingerprint by its version."""
        status, profile = self.c.json("GET", "/api/profiles/chat")
        must(status == 200, f"profile: {status} {profile}")
        fields = {k: v for k, v in profile.items() if not k.startswith("__")}
        self.c.fps.setdefault(cpp.fingerprint(fields), f"<fp:chat-v{profile.get('__version')}>")
        return profile

    def cp_state(self, tag):
        c = self.c
        profile = self.fingerprint()
        self.record(f"{tag}.profile", c.norm(profile))
        with c.cp.db() as db:
            runs = [dict(r) for r in db.execute("select status from layout_runs order by rowid")]
            vram = [dict(r) for r in db.execute("select key, node_id, gpus_json from profile_vram order by key")]
        self.record(f"{tag}.layout-runs", runs)
        self.record(f"{tag}.profile-vram", c.norm(vram))
        self.record(f"{tag}.layout", self.layout_call("GET", "/api/layout"))
        # What the CP asked the agent for: the agent's rows, with the
        # profile it inlined in each spawn. Superseded stopped rows are
        # pruned on the agent's own schedule (v0.9.7 keeps one while its
        # exited pid still looks healthy on the reused port, see
        # prune_service_history/stopped_row_lingering), so only running rows
        # and the newest row are compared.
        all_rows = self.node.rows()
        newest = all_rows[-1:] if all_rows else []
        self.observed[f"{tag}-history-rows"] = len(all_rows)
        rows = []
        for row in [r for r in all_rows[:-1] if r["state"] == "running"] + newest:
            stored = json.loads(row["profile_json"]) if row.get("profile_json") else None
            rows.append(c.norm({"id": row["id"], "profile": row["profile"], "state": row["state"],
                                "port": row["port"], "profile_version": row.get("profile_version"),
                                "model_path": row.get("model_path"), "profile_json": stored}))
        self.record(f"{tag}.agent-rows", rows)
        self.record(f"{tag}.services", self.view(self.services()))

    def plan(self, tag, body):
        reply = self.layout_call("POST", "/api/layout/plan", body)
        self.record(f"{tag}.plan", reply)
        return reply

    def apply(self, tag, body, *, expect):
        c = self.c
        # Read raw once for the run id to poll, then recorded normalized
        # (run id masked everywhere, including the `note` text).
        raw = c.call("POST", "/api/layout/apply", dict(body, confirm=True, wait_s=1, health_timeout_s=30),
                     timeout=150, norm=lambda value: value)
        must(raw["status"] in (200, 202, 409), f"{tag} apply: {raw!r}")
        run_id = raw["body"].get("run_id") if isinstance(raw["body"], dict) else None
        reply = fi.Reply(raw.request, raw.status, raw.headers, raw.body, reason=raw.reason, norm=self.layout_norm)
        if run_id is None:  # a no-op answers at once
            self.record(f"{tag}.apply", reply)
            must(reply["body"].get("status") == expect, f"{tag}: {reply!r}")
            return reply["body"]
        must(run_id not in json.dumps(reply["body"]), f"{tag}: run id not masked: {reply!r}")
        reply["body"] = {k: v for k, v in reply["body"].items() if k in ("status", "note", "ok")}
        self.record(f"{tag}.apply", reply)
        last = []

        def finished():
            status, run = c.json("GET", f"/api/layout/runs/{run_id}")
            last[:] = [status, run]
            return status == 200 and run.get("status") != "running" and run
        run = wait(finished, f"{tag} run finishes (last {last})", limit=150)
        must(run.get("status") == expect, f"{tag} run: {json.dumps(run)[:3000]}")
        self.services()  # label what the run started
        log = [{k: e.get(k, "<absent>") for k in RUN_KEYS} for e in run.get("log", [])]
        result = run.get("result") or {}
        rollback = result.get("rollback", "<absent>")
        if isinstance(rollback, list):
            rollback = [{k: e.get(k, "<absent>") for k in RUN_KEYS + ("version",)} for e in rollback]
        record = c.norm({"status": run.get("status"), "log": log, "rollback": rollback,
                         "error": result.get("error"), "result-status": result.get("status"),
                         "failed-step": {k: result["failed_step"].get(k, "<absent>") for k in RUN_KEYS}
                         if isinstance(result.get("failed_step"), dict) else "<absent>",
                         "plan": run.get("plan")})
        # An exited child's pid appears only inside agent error text.
        record = json.loads(re.sub(r"\bpid \d+", "pid <pid>", json.dumps(record)))
        record = measured_times(cpp.scrub(record))
        must(run_id not in json.dumps(record), f"{tag}: run id not masked in the run record")
        self.record(f"{tag}.run", record)
        return run

    def serving(self, tag):
        """The one running chat: its real argv/env, served through the CP."""
        c = self.c
        running = self.running("chat")
        must(len(running) == 1, f"{tag}: one running chat: {running}")
        self.ids["chat"] = (running[0]["node_id"], running[0]["id"])
        must(self.node.workload_pids() == [running[0]["pid"]], f"{tag}: the real server is the listed pid")
        wait(lambda: fi.port_open(self.ports["chat"]) == 200, f"{tag}: chat serves")
        pid, argv, environ, cwd = self.child("chat")
        must(environ.get("CUDA_VISIBLE_DEVICES") == "", f"{tag}: CUDA visible")
        self.record(f"{tag}.argv", [c.norm_text(a) for a in argv])
        self.record(f"{tag}.env", {k: c.norm_text(environ[k]) if k in environ else "<absent>"
                                   for k in CHILD_ENV_KEYS})
        self.record(f"{tag}.cwd", c.norm_text(cwd))
        served = self.completion("chat")
        self.record(f"{tag}.served", served)
        self.remember()
        return pid, served

    def layout_steps(self):
        desired = [{"profile": "chat", "node_id": "node-a", "gpus": []}]
        # L1 start.
        plan = self.plan("L1", {"desired": desired})
        must(plan["status"] == 200 and [s["op"] for s in plan["body"]["steps"]] == ["patch_profile", "start"],
             f"L1 plan: {plan}")
        self.apply("L1", {"desired": desired}, expect="done")
        pid1, served1 = self.serving("L1")
        self.cp_state("L1")
        must((self.fingerprint().get("pin") or {}).get("node_id") == "node-a", "L1 pinned")
        # L2 a fingerprint change: restart.
        patch = {"chat": {"intent": {"context": 256}, "context": 256}}
        plan = self.plan("L2", {"desired": desired, "profile_patches": patch})
        must(plan["status"] == 200 and [s["op"] for s in plan["body"]["steps"]] == ["patch_profile", "restart"],
             f"L2 plan: {plan}")
        self.apply("L2", {"desired": desired, "profile_patches": patch}, expect="done")
        pid2, served2 = self.serving("L2")
        must(pid2 != pid1 and not self.pid_alive(pid1), "L2 restarted the server")
        must("256" in self.child("chat")[1], "L2 argv carries the patched context")
        self.cp_state("L2")
        # L3 the document back unchanged: no-op.
        status, doc = self.c.json("GET", "/api/layout")
        must(status == 200, f"layout {status}")
        body = {"desired": [{k: e[k] for k in ("profile", "node_id", "gpus", "port") if k in e}
                            for e in doc["desired"]]}
        plan = self.plan("L3", body)
        must(plan["status"] == 200 and plan["body"].get("noop") is True, f"L3 plan: {plan}")
        self.apply("L3", body, expect="noop")
        pid3, served3 = self.serving("L3")
        must(pid3 == pid2, "L3 no-op touched the server")
        self.cp_state("L3")
        # L4 the real server refuses the patched argv: rollback.
        bad = {"chat": {"extra_flags": [BAD_FLAG]}}
        plan = self.plan("L4", {"desired": desired, "profile_patches": bad})
        must(plan["status"] == 200 and plan["body"].get("ok"), f"L4 plan: {plan}")
        self.apply("L4", {"desired": desired, "profile_patches": bad}, expect="rolled_back")
        pid4, served4 = self.serving("L4")
        must(pid4 != pid2, "L4 rollback restarted the old placement")
        must(BAD_FLAG not in self.child("chat")[1] and "256" in self.child("chat")[1], "L4 old argv restored")
        must(served4["text"] == served2["text"], "L4 serves what L2 served")
        self.cp_state("L4")
        # L5 removal.
        plan = self.plan("L5", {"desired": [], "keep_unlisted": False})
        must(plan["status"] == 200 and "stop" in [s["op"] for s in plan["body"]["steps"]] and
             "start" not in [s["op"] for s in plan["body"]["steps"]], f"L5 plan: {plan}")
        self.apply("L5", {"desired": [], "keep_unlisted": False}, expect="done")
        wait(lambda: not self.node.workload_pids(), "L5 removed the real server")
        wait(lambda: fi.port_open(self.ports["chat"]) is None, "L5 port closed")
        self.cp_state("L5")
        self.observed["texts"] = {"L1": served1["text"], "L2": served2["text"]}
        self.observed["layout-logs"] = sorted(self.node.seen_logs)

    def scenario(self):
        self.c.start(cpp.SECRET)
        with GpuWatch() as watch:
            for step in (self.boot, self.define_chat, self.layout_steps):
                step()
                self.remember()
        must(self.workload_pids, "no workload pid observed")
        self.observed["nvidia-smi"] = watch.check(self.workload_pids)
        return self.steps, self.observed


def run_layout_cell(label):
    started = time.monotonic()
    with fi.cell(label, cells=CELLS, cell_class=RealCell, prefix="witchgrid-layout") as c:
        steps, observed = LayoutRun(c).scenario()
    observed["wall_s"] = round(time.monotonic() - started, 1)
    print(json.dumps({"cell": label, "observed": observed}, sort_keys=True, default=fi.describe), flush=True)
    if os.environ.get("WITCHGRID_REAL_WORKLOAD_DUMP"):
        print(json.dumps({"cell": label, "steps": steps}, sort_keys=True, default=fi.describe), flush=True)
    return steps, observed


class LayoutApply(unittest.TestCase):
    """A9 part 1: every Rust-containing cell equals the all-v0.9.7 cell on
    every layout step (plans, runs, CP state, agent rows, real argv/env,
    served text)."""
    maxDiff = None
    results = {}

    @classmethod
    def result(cls, label):
        if label not in LayoutApply.results:
            LayoutApply.results[label] = run_layout_cell(label)
        return LayoutApply.results[label]

    def check(self, label):
        steps, observed = self.result(label)
        self.assertIn(observed["nvidia-smi"], ("ok", "skipped"))
        if label != BASELINE:
            base_steps, base_observed = self.result(BASELINE)
            fi.compare(self, base_steps, steps, label)
            self.assertEqual(observed["texts"], base_observed["texts"])
        return dict(steps)

    def test_0_baseline_all_v097(self):
        steps = self.check(BASELINE)
        self.assertEqual(steps["L4.run"]["status"], "rolled_back")
        self.assertIn(f"error: invalid argument: {BAD_FLAG}", steps["L4.run"]["error"])
        self.assertEqual([(e["op"], e["ok"]) for e in steps["L4.run"]["rollback"]],
                         [("restore_profile", True), ("start", True)])
        self.assertEqual(steps["L5.profile"].get("pin", "<none>"), "<none>")
        self.assertEqual(steps["L3.apply"]["body"]["status"], "noop")

    def test_cp_rust_agent_v097(self):
        self.check("cp-rust/agent-hemlock")

    def test_cp_v097_agent_rust(self):
        self.check("cp-hemlock/agent-rust")

    def test_cp_rust_agent_rust(self):
        self.check("cp-rust/agent-rust")


# ── adoption of a server the agent never launched (A9 part 3) ─────────────

# One line v0.9.7 `discover_orphan_llama_servers` and Rust's
# `supervisor_boot::discover_orphans` write per foreign process at boot.
ORPHAN_LINE = re.compile(r"^\[(orphan|adopt)\] ")
ROW_PREFIX = re.compile(r"(row |into )([0-9A-Fa-f]{8,32})")
FAKE_GPU = "0, Fake GPU, 24576, 20000, GPU-fake-0, 100.5, 350.0, 45\n"
FOREIGN_MB = 300
SPARK_PATH = re.compile(r'(<path class="(?:area|line)" d=")[^"]*"')


class AdoptNode(RealNode):
    """A RealNode whose PATH also has pgrep: v0.9.7's boot orphan discovery
    is `pgrep -u <uid> -f llama-server` and silently does nothing without it
    (every real host has it). The Rust agent scans /proc itself."""

    def stage(self):
        super().stage()
        (self.root / "bin/pgrep").symlink_to("/usr/bin/pgrep")


class AdoptCell(RealCell):
    node_class = AdoptNode


class AdoptRun(RealRun):
    """Real llama-servers started by the test, outside the agent, on the
    agent's node: what the agent reports and adopts at boot, and what the
    CP shows. Steps:
      A1 a foreign server with no history row: logged, not adopted, not
         listed (unmanaged inventory is GPU-sourced: empty on a CPU box);
      A2 the same server listed by (fake) nvidia-smi as a compute app: the
         unmanaged inventory in the registration, the CP's table, /ui/nodes
         and /api/layout, then POST /unmanaged/kill through the CP;
      A3 a stopped CP-spawned service relaunched by hand with the agent's
         exact argv/env/cwd: both agents adopt it into the stopped row;
      A4 the same relaunch with one extra flag: v0.9.7 adopts, Rust refuses
         (rust-agent/DEVIATIONS.md C9/C10, stricter orphan identity) -
         engine-specific, compared only between cells of the same agent."""

    def __init__(self, c):
        super().__init__(c)
        self.foreign = {}  # label -> Popen
        self.logs_seen = 0

    def start_foreign(self, label, argv, env, cwd):
        log = self.node.root / f"foreign-{label}.log"
        with log.open("wb") as out:
            proc = subprocess.Popen(argv, env=env, cwd=cwd, stdin=subprocess.DEVNULL, stdout=out, stderr=out,
                                    start_new_session=True)
        self.foreign[label] = proc
        # Reap it the moment it exits, as its real parent (a shell, systemd)
        # would: an unreaped zombie still looks alive to both agents' stop.
        threading.Thread(target=proc.wait, daemon=True).start()
        must(self.pid_alive(proc.pid), f"foreign {label} is not the node's llama-server copy")
        self.c.pids[proc.pid] = f"<pid:foreign-{label}>"
        self.workload_pids.add(proc.pid)
        return proc

    def foreign_gone(self, label):
        proc = self.foreign[label]
        return proc.poll() is not None or not self.pid_alive(proc.pid)

    def signal_foreign(self, label, sig):
        proc = self.foreign[label]
        with contextlib.suppress(ProcessLookupError, FileNotFoundError, OSError):
            pidfd = os.pidfd_open(proc.pid)
            try:
                if self.pid_alive(proc.pid):
                    signal.pidfd_send_signal(pidfd, sig)
            finally:
                os.close(pidfd)

    def graceful(self, label):
        text = (self.node.root / f"foreign-{label}.log").read_text(errors="replace")
        must(CUDA_NONE in text and not CUDA_USED.search(text), f"foreign {label}: CUDA in use: {text[-500:]}")
        return "cleaning up before exit" in text

    def serves(self, port, limit=60):
        wait(lambda: fi.port_open(port) == 200, f"port {port} serves", limit=limit)

    def restart_agent(self):
        """Stop the agent, start the same engine on the same data: boot
        discovery runs once, then a few heartbeats and watchdog ticks."""
        node = self.node
        self.logs_seen = len(node.logs)
        node.stop()
        node.start(node.engine, self.c.secret)
        wait(lambda: all(n.get("state") == "active" and n.get("runtime") for n in self.nodes()), "node back")
        time.sleep(2.5)

    def boot_lines(self):
        """[orphan]/[adopt] lines about this cell's foreign pids written by
        the agent started last (host llama-servers are other pids)."""
        ours = {str(p.pid) for p in self.foreign.values()}
        out = []
        for path in self.node.logs[self.logs_seen:]:
            for line in path.read_text(errors="replace").splitlines():
                pid = re.search(r"\bpid (\d+)\b", line)
                if not ORPHAN_LINE.match(line) or not pid or pid.group(1) not in ours:
                    continue
                line = self.c.norm_text(line)

                def label(m):
                    full = [i for i in self.c.ids if i.lower().startswith(m.group(2).lower())]
                    return m.group(1) + (self.c.ids[full[0]] if full else "<unknown-row>")
                out.append(ROW_PREFIX.sub(label, line))
        return out

    def agent_listing(self):
        status, body = self.node.call("GET", "/services")
        must(status == 200, f"agent /services {status} {body}")
        for entry in body:
            self.learn(entry)
        return self.view(body)

    def unmanaged_rows(self):
        with self.c.cp.db() as db:
            return [dict(r) for r in db.execute("select * from node_unmanaged_procs order by pid")]

    def cp_view(self, tag):
        c = self.c
        self.record(f"{tag}.agent-services", self.agent_listing())
        self.record(f"{tag}.cp-services", self.view(self.services()))
        self.record(f"{tag}.agent-rows", self.agent_rows())
        self.record(f"{tag}.resolve", c.call("GET", "/resolve/chat"))
        self.record(f"{tag}.ready", c.call("GET", "/api/ready/chat"))

    def define_chat(self):
        c = self.c
        self.ports = {"chat": c.port("wl-chat"), "foreign": c.port("foreign")}
        self.profiles = {"chat": {"binary": "llama-server",
                                  "intent": {"context": CONTEXT, "gpu_layers": 0, "parallel_slots": 1},
                                  "model_alias": "tiny", "default_port": self.ports["chat"], "context": CONTEXT,
                                  "kv_type": "f16"}}
        self.record("A0.create-chat", c.call("POST", "/api/profiles", {"name": "chat",
                                                                       "profile": self.profiles["chat"]}))
        c.fps[cpp.fingerprint(self.profiles["chat"])] = "<fp:chat>"

    def foreign_env(self):
        node = self.node
        return {"HOME": str(node.root / "home"), "PATH": str(node.root / "bin"), "LANG": "C",
                "CUDA_VISIBLE_DEVICES": "", "LLAMA_ARG_THREADS": str(THREADS)}

    def argv0(self):
        return str(self.node.root / "home/.witchgrid/llama-server/current/build/bin/llama-server")

    # A1. No history row.
    def no_history(self):
        model = str(self.node.root / "models/tiny.gguf")
        argv = [self.argv0(), "-m", model, "--port", str(self.ports["foreign"]), "--host", "127.0.0.1",
                "-c", "256", "-ngl", "0"]
        self.start_foreign("1", argv, self.foreign_env(), self.node.root)
        self.serves(self.ports["foreign"])
        self.restart_agent()
        lines = self.boot_lines()
        must(lines == [f"[orphan] pid <pid:foreign-1> port=<port:foreign> model=<root>/node-a/models/tiny.gguf "
                       "— running but no matching history row. Kill manually or spawn a fresh service for "
                       "the same profile."], f"A1 boot lines: {lines}")
        self.record("A1.boot-lines", lines)
        must(not self.foreign_gone("1"), "A1: the foreign server was touched")
        self.cp_view("A1")
        nodes = self.nodes()
        self.record("A1.unmanaged-on-cpu", {"db": self.unmanaged_rows(),
                                            "gpus": [n["hardware"].get("gpus") for n in nodes]})
        self.record("A1.direct", self.completion_port(self.ports["foreign"]))

    def completion_port(self, port):
        status, _, headers, data = cpp.request(port, "POST", "/v1/chat/completions", CHAT,
                                               {"Content-Type": "application/json"}, timeout=60)
        must(status == 200, f"direct completion {port}: {status} {data[:300]!r}")
        reply = json.loads(data)
        return {"status": status, "shape": shape(reply), "text": reply["choices"][0]["message"]["content"]}

    # A2. Unmanaged inventory and kill.
    def unmanaged(self):
        c = self.c
        node = self.node
        pid = self.foreign["1"].pid
        port = self.ports["foreign"]
        # Fake telemetry only: the process itself has CUDA_VISIBLE_DEVICES=""
        # and the real nvidia-smi watch below must never list it.
        agp.write_inventory(node, "ss.out", f'LISTEN 0 512 127.0.0.1:{port} 0.0.0.0:* '
                                            f'users:(("llama-server",pid={pid},fd=3))\n')
        agp.write_inventory(node, "nvidia.apps", f"{pid}, {FOREIGN_MB}, GPU-fake-0\n")
        agp.write_inventory(node, "nvidia.procs", f"{pid}, llama-server, {FOREIGN_MB}, GPU-fake-0\n")
        agp.write_inventory(node, "nvidia.gpus", FAKE_GPU)
        wait(lambda: [r["pid"] for r in self.unmanaged_rows()] == [pid], "CP stores the unmanaged process")
        time.sleep(1.5 * fi.HEARTBEAT_S)  # one more heartbeat: the GPU view settles
        rows = self.unmanaged_rows()
        for row in rows:
            for key in ("ports", "cmdline"):
                if isinstance(row.get(key), str):
                    row[key] = json.loads(row[key]) if row[key].startswith(("[", "{")) else row[key]
            if isinstance(row.get("ports"), list):
                row["ports"] = [c.norm(p, "port") for p in row["ports"]]
        self.record("A2.unmanaged-db", c.norm(rows))
        nodes = self.nodes()
        self.record("A2.nodes-gpus", c.norm([n["hardware"].get("gpus") for n in nodes]))
        ui = self.html("/ui/nodes")
        must("<pid:foreign-1>" in ui.text, f"/ui/nodes lacks the unmanaged process: {ui.text[-2000:]}")
        ui.text = fi.AGENT_LABEL.sub("agent <build></span>", fi.DRIFT_BADGE.sub("", ui.text))
        # Sparkline paths plot the host's own CPU/RAM samples: live values.
        ui.text = SPARK_PATH.sub(r'\1<live>"', ui.text)
        self.record("A2.ui-nodes", ui)
        self.record("A2.layout", self.layout_call("GET", "/api/layout"))
        self.record("A2.cp-services", self.view(self.services()))
        reply = c.call("POST", "/unmanaged/kill", {"node_id": "node-a", "pid": pid})
        self.record("A2.kill", reply)
        must(reply["status"] == 200, f"unmanaged kill: {reply}")
        wait(lambda: self.foreign_gone("1"), "foreign server exits after the unmanaged kill")
        self.record("A2.graceful-exit", self.graceful("1"))
        for name, text in (("nvidia.gpus", ""), ("nvidia.apps", ""), ("nvidia.procs", ""), ("ss.out", "")):
            agp.write_inventory(node, name, text)
        wait(lambda: not self.unmanaged_rows() and all(not n["hardware"].get("gpus") for n in self.nodes()),
             "CP back to a CPU node with nothing unmanaged")
        self.record("A2.after", {"db": self.unmanaged_rows(), "gpus": [n["hardware"].get("gpus")
                                                                        for n in self.nodes()]})

    # A3. Relaunched by hand with the agent's own argv: adopted by both.
    def exact_relaunch(self):
        c = self.c
        status, reply = c.json("POST", "/services", {"profile": "chat"}, timeout=120)
        must(status == 201, f"spawn chat: {status} {reply}")
        self.ids = {"chat": (reply["node_id"], reply["id"])}
        c.label_service(reply["id"], "chat#1", reply.get("pid"))
        c.generation["chat"] = 1
        self.record("A3.spawn", c.norm(reply))
        self.serves(self.ports["chat"])
        pid, argv, environ, cwd = self.child("chat")
        must(argv[0] == self.argv0(), f"agent argv[0] {argv[0]} != {self.argv0()}")
        self.launched = (argv, environ, cwd)
        self.record("A3.agent-argv", [c.norm_text(a) for a in argv])
        self.reference = self.completion("chat")
        self.record("A3.served-by-agent", self.reference)
        stop = c.call("POST", "/services/stop", {"id": reply["id"], "node_id": "node-a", "grace_s": 5})
        must(stop["status"] in (200, 204), f"stop: {stop}")
        wait(lambda: not self.pid_alive(pid), "agent's chat exits")
        wait(lambda: fi.port_open(self.ports["chat"]) is None, "chat port closed")
        self.record("A3.rows-stopped", self.agent_rows())
        self.start_foreign("2", argv, environ, cwd)
        self.serves(self.ports["chat"])
        self.restart_agent()
        lines = self.boot_lines()
        must(len(lines) == 1 and lines[0].startswith("[adopt] pid <pid:foreign-2> port=<port:wl-chat> profile=chat v1"),
             f"A3 boot lines: {lines}")
        self.record("A3.boot-lines", lines)
        must(self.node.workload_pids() == [self.foreign["2"].pid], f"adopted, nothing relaunched: "
                                                                   f"{self.node.workload_pids()}")
        self.cp_view("A3")
        running = self.running("chat")
        must([e["pid"] for e in running] == [self.foreign["2"].pid], f"CP lists the adopted pid: {running}")
        served = self.completion("chat")
        must(served["text"] == self.reference["text"], f"adopted server text {served} vs {self.reference}")
        self.record("A3.served-adopted", served)
        stop = c.call("POST", "/services/stop", {"id": reply["id"], "node_id": "node-a", "grace_s": 5})
        must(stop["status"] in (200, 204), f"stop adopted: {stop}")
        self.record("A3.stop-adopted", stop)
        wait(lambda: self.foreign_gone("2"), "adopted foreign server exits on a CP stop")
        self.record("A3.graceful-exit", self.graceful("2"))
        self.record("A3.rows-after-stop", self.agent_rows())

    # A4. Relaunched with one extra flag: engine-specific (C9/C10).
    def changed_relaunch(self):
        c = self.c
        argv, environ, cwd = self.launched
        self.start_foreign("3", argv + ["--threads", "3"], environ, cwd)
        self.serves(self.ports["chat"])
        self.restart_agent()
        pid = self.foreign["3"].pid
        lines = self.boot_lines()
        rows = self.agent_rows()
        services = self.view(self.services())
        adopted = [e["pid"] for e in self.running("chat")] == [pid]
        self.observed["A4"] = {"boot-lines": lines, "rows": rows, "cp-services": services, "adopted": adopted,
                               "resolve": c.call("GET", "/resolve/chat")}
        must(not self.foreign_gone("3"), "A4: the foreign server was touched")
        if adopted:
            stop = c.call("POST", "/services/stop", {"id": self.ids["chat"][1], "node_id": "node-a",
                                                     "grace_s": 5})
            must(stop["status"] in (200, 204), f"stop adopted A4: {stop}")
        else:
            self.signal_foreign("3", signal.SIGTERM)
        wait(lambda: self.foreign_gone("3"), "A4 foreign server exits")
        self.observed["A4"]["graceful-exit"] = self.graceful("3")
        self.record("A4.workloads-left", self.node.workload_pids())

    def scenario(self):
        self.c.start(cpp.SECRET)
        try:
            with GpuWatch() as watch:
                for step in (self.boot, self.define_chat, self.no_history, self.unmanaged, self.exact_relaunch,
                             self.changed_relaunch):
                    step()
                    self.remember()
                wait(lambda: not self.node.workload_pids(), "no real llama-server left")
        finally:
            for label in self.foreign:
                self.signal_foreign(label, signal.SIGKILL)
                with contextlib.suppress(ChildProcessError, subprocess.TimeoutExpired):
                    self.foreign[label].wait(timeout=5)
        self.observed["nvidia-smi"] = watch.check(self.workload_pids)
        return self.steps, self.observed


def run_adopt_cell(label):
    started = time.monotonic()
    with fi.cell(label, cells=CELLS, cell_class=AdoptCell, prefix="witchgrid-adopt") as c:
        steps, observed = AdoptRun(c).scenario()
    observed["wall_s"] = round(time.monotonic() - started, 1)
    print(json.dumps({"cell": label, "observed": observed}, sort_keys=True, default=fi.describe), flush=True)
    if os.environ.get("WITCHGRID_REAL_WORKLOAD_DUMP"):
        print(json.dumps({"cell": label, "steps": steps}, sort_keys=True, default=fi.describe), flush=True)
    return steps, observed


class Adoption(unittest.TestCase):
    """A9 part 3: every cell equals the all-v0.9.7 cell on A0-A3 and the
    engine-neutral part of A4; A4's adoption outcome is compared between
    cells with the same agent and asserted per agent (C9/C10)."""
    maxDiff = None
    results = {}

    @classmethod
    def result(cls, label):
        if label not in Adoption.results:
            Adoption.results[label] = run_adopt_cell(label)
        return Adoption.results[label]

    def check(self, label):
        steps, observed = self.result(label)
        base_steps, _ = self.result(BASELINE)
        fi.compare(self, base_steps, steps, label)
        _, (engine,) = CELLS[label]
        a4 = observed["A4"]
        self.assertTrue(a4["graceful-exit"])
        if engine == "hemlock":
            # v0.9.7 re-attaches any same-UID llama-server on the row's port
            # and model, whatever its other arguments.
            self.assertTrue(a4["adopted"])
            self.assertEqual(len(a4["boot-lines"]), 1)
            self.assertTrue(a4["boot-lines"][0].startswith(
                "[adopt] pid <pid:foreign-3> port=<port:wl-chat> profile=chat v1 — re-attached to historical "
                "row <id:chat#1>"), a4["boot-lines"])
            self.assertEqual(a4["rows"]["node-a"][0]["state"], "running")
            self.assertEqual(a4["resolve"]["status"], 200)
        else:
            # Rust: argv must be what the row's profile produces
            # (rust-agent/DEVIATIONS.md C9 "stricter orphan identity", C10
            # "stricter adoption"); the row stays stopped, the process alone.
            self.assertFalse(a4["adopted"])
            self.assertEqual(len(a4["boot-lines"]), 1, a4["boot-lines"])
            self.assertEqual(a4["boot-lines"], [
                "[orphan] pid <pid:foreign-3> port=<port:wl-chat> not adopted into <id:chat#1>: legacy leader "
                "executable or argv does not match the persisted launch"])
            self.assertEqual(a4["resolve"]["status"], 404)
            self.assertEqual(a4["rows"]["node-a"][0]["state"], "stopped")
            self.assertEqual(a4["cp-services"], [r for r in a4["cp-services"] if not r["alive"]])
        same_agent = [lbl for lbl, (_, (e,)) in CELLS.items() if e == engine and lbl != label]
        for other in same_agent:
            if other in Adoption.results:
                # `resolve` is a Reply: compared semantically, the rest ==.
                sem.assert_parity(Adoption.results[other][1]["A4"], a4, path=f"A4 {other} vs {label}",
                                  strict_types=True)
        self.assertIn(observed["nvidia-smi"], ("ok", "skipped"))
        return steps, observed

    def test_0_baseline_all_v097(self):
        self.check(BASELINE)

    def test_cp_rust_agent_v097(self):
        self.check("cp-rust/agent-hemlock")

    def test_cp_v097_agent_rust(self):
        self.check("cp-hemlock/agent-rust")

    def test_cp_rust_agent_rust(self):
        self.check("cp-rust/agent-rust")


# ── the mixed two-agent cell (A9 part 2) ──────────────────────────────────

# One CP with a v0.9.7 agent (node-a) and a Rust agent (node-b) at once.
MIXED_CELLS = {
    "cp-hemlock/agents-mixed": ("hemlock", ("hemlock", "rust")),
    "cp-rust/agents-mixed": ("rust", ("hemlock", "rust")),
}
MIXED_BASELINE = "cp-hemlock/agents-mixed"
# The same generated model under a different file name per node, so the
# alias (from the file name) pins each profile's placement to one node:
# between two nodes that both fit, placement follows heartbeat phase
# (rust-cp/PARITY.md "Fleet interop").
MIXED_MODELS = {"node-a": "tiny", "node-b": "tinyb"}
MIXED_PROFILES = {"node-a": "chat", "node-b": "chatb"}


class MixedNode(RealNode):
    def stage(self):
        super().stage()
        alias = MIXED_MODELS[self.name]
        if alias != "tiny":
            (self.root / "models/tiny.gguf").rename(self.root / f"models/{alias}.gguf")


class MixedCell(RealCell):
    node_class = MixedNode


class MixedRun(RealRun):
    """Placement, routing and inference to both nodes of one fleet."""

    def pid_alive(self, pid):
        return any(pid in n.workload_pids() for n in self.c.nodes.values())

    def remember(self):
        for node in self.c.nodes.values():
            self.workload_pids.update(node.workload_pids())
            node.remember_logs()

    def boot(self):
        c = self.c
        wait(lambda: sorted(n["node_id"] for n in self.nodes()) == list(fi.NODES), "both agents register")
        wait(lambda: all(n.get("runtime") for n in self.nodes()), "runtime advertised")
        for age, node in enumerate(fi.NODES):  # registered_at has 1 s resolution: pin the order
            c.cp.execute("update nodes set registered_at = ? where node_id = ?",
                         (f"2000-01-01 00:00:{59 - age:02d}", node))
        nodes = self.node_view()
        must(all(n["gpus"] == [] for n in nodes), f"CPU-only nodes: {nodes}")
        self.record("M1.nodes", nodes)
        self.record("M1.node-order", [n["node_id"] for n in self.nodes()])
        self.record("M1.state", c.call("GET", "/api/state"))
        self.record("M1.metrics", self.metrics_nodes())
        wait(lambda: len(c.json("GET", "/api/catalog")[1] or []) == 2, "catalog lists both models")
        catalog = c.call("GET", "/api/catalog")
        catalog["body"] = sorted(catalog["body"], key=lambda e: e["alias"])
        must([(e["alias"], [n["node_id"] for n in e["on_nodes"]]) for e in catalog["body"]] ==
             [("tiny", ["node-a"]), ("tinyb", ["node-b"])], f"catalog: {catalog}")
        self.record("M1.catalog", catalog)
        caps = c.call("GET", "/api/capabilities")
        must(caps["status"] == 200, f"capabilities: {caps}")
        self.record("M1.capabilities", caps)
        ui = self.html("/ui/nodes")
        # One Rust agent: v0.9.7 badges it as drift, the Rust CP compares
        # it with its own version and does not (C88, #70).
        badges = len(fi.DRIFT_BADGE.findall(ui.text))
        self.record("M1.ui-drift-badges-as-expected-per-cp-c88",
                    badges == (1 if self.c.cp_engine == "hemlock" else 0))
        ui.text = fi.AGENT_LABEL.sub("agent <build></span>", fi.DRIFT_BADGE.sub("", ui.text))
        ui.text = SPARK_PATH.sub(r'\1<live>"', ui.text)
        self.record("M1.ui-nodes", ui)

    def define_profiles(self):
        c = self.c
        self.ports = {name: c.port(f"wl-{name}") for name in MIXED_PROFILES.values()}
        self.profiles = {}
        for node, name in MIXED_PROFILES.items():
            self.profiles[name] = {
                "binary": "llama-server", "intent": {"context": CONTEXT, "gpu_layers": 0, "parallel_slots": 1},
                "model_alias": MIXED_MODELS[node], "default_port": self.ports[name], "context": CONTEXT,
                "kv_type": "f16"}
            self.record(f"M2.create-{name}", c.call("POST", "/api/profiles",
                                                    {"name": name, "profile": self.profiles[name]}))
            c.fps[cpp.fingerprint(self.profiles[name])] = f"<fp:{name}>"
        for node, name in MIXED_PROFILES.items():
            preview = c.call("POST", "/api/placement_preview", {"profile_name": name})
            must(preview["status"] == 200 and preview["body"].get("node_id") == node, f"preview {name}: {preview}")
            must(preview["body"].get("cpu_only") is True, f"CPU placement: {preview}")
            preview["body"]["free_mb_on_picked_gpus"] = "<live>"  # CPU-only: the host's free RAM
            self.record(f"M2.preview-{name}", preview)
        # The model lives on node-a only: an explicit CPU spawn on node-b
        # fails the same way on both CPs. (node_id without gpus is not
        # explicit: both CPs place it by capacity, on node-a.)
        wrong = c.call("POST", "/services", {"profile": "chat", "node_id": "node-b", "gpus": []}, timeout=120)
        must(wrong["status"] >= 400, f"wrong-node spawn: {wrong}")
        self.record("M2.spawn-wrong-node", wrong)
        must(not any(n.workload_pids() for n in c.nodes.values()), "wrong-node spawn launched something")

    def route(self):
        """Cold requests through /v1/llama: each profile is auto-spawned on
        the node holding its model, by that node's agent, then served."""
        c = self.c
        self.ids = {}
        texts = {}
        for node, name in MIXED_PROFILES.items():
            self.record(f"M3.ready-before-{name}", c.call("GET", f"/api/ready/{name}"))
            served = self.completion(name)
            self.record(f"M3.autospawn-{name}", served)
            fresh = self.running(name)
            must(len(fresh) == 1 and fresh[0]["node_id"] == node, f"{name} auto-spawned on {node}: {fresh}")
            must(c.nodes[node].workload_pids() == [fresh[0]["pid"]], f"{name}: {node}'s agent ran the real server")
            self.ids[name] = (node, fresh[0]["id"])
            texts[name] = served["text"]
        must(texts["chat"] == texts["chatb"], f"same weights, same argv: same text on both nodes: {texts}")
        self.observed["texts"] = texts
        self.remember()
        for name in MIXED_PROFILES.values():
            self.record(f"M3.ready-{name}", c.call("GET", f"/api/ready/{name}"))
            self.record(f"M3.resolve-{name}", c.call("GET", f"/resolve/{name}"))
            again = self.completion(name)
            must(again["text"] == texts[name], f"{name} repeatable")
            self.record(f"M3.chat-{name}", again)
            streamed = self.stream(name)
            must(streamed["text"] == texts[name], f"{name}: SSE text differs")
            self.record(f"M3.sse-{name}", streamed)
            direct = self.completion(name, via_cp=False)
            must(direct["text"] == texts[name], f"{name}: direct differs")
            self.record(f"M3.direct-{name}", direct)
        self.record("M3.services", self.view(self.services()))

    def argv_env(self):
        c = self.c
        for node, name in MIXED_PROFILES.items():
            pid, argv, environ, cwd = self.child(name)
            must(environ.get("CUDA_VISIBLE_DEVICES") == "", f"{name}: CUDA visible")
            # Node labels differ; the argv must differ only by node.
            self.record(f"M4.argv-{name}", [c.norm_text(a).replace(f"<root>/{node}/", "<root>/<node>/")
                                            .replace(MIXED_MODELS[node] + ".gguf", "<model>.gguf")
                                            .replace(f"<port:wl-{name}>", "<port>") for a in argv])
            self.record(f"M4.env-{name}", {k: c.norm_text(environ[k]) if k in environ else "<absent>"
                                           for k in CHILD_ENV_KEYS})
            self.record(f"M4.env-keys-{name}", sorted(k for k in environ if k != "WITCHGRID_SHARED_SECRET"))
            self.record(f"M4.cwd-{name}", c.norm_text(cwd))
            self.observed[f"secret-in-child-env-{name}"] = "WITCHGRID_SHARED_SECRET" in environ

    def heartbeat(self):
        time.sleep(2.5 * fi.HEARTBEAT_S)
        services = self.services()
        self.record("M5.services", self.view(services))
        self.record("M5.service-keys", {n: sorted({k for e in services if e.get("node_id") == n for k in e})
                                        for n in fi.NODES})
        self.record("M5.nodes", self.node_view())
        self.record("M5.layout", self.layout_call("GET", "/api/layout"))

    def logs(self):
        c = self.c
        for name in MIXED_PROFILES.values():
            node, sid = self.ids[name]
            status, _, headers, data = c.raw("GET", f"/services/log/{node}/{sid}")
            text = data.decode("utf-8", "replace")
            must(status == 200 and CUDA_NONE in text and not CUDA_USED.search(text), f"log {name}: {text[-500:]}")
            self.record(f"M6.log-{name}", {"status": status, "content-type": headers.get("content-type"),
                                           "model-loaded": "model loaded" in text,
                                           "served-request": "POST /v1/chat/completions" in text
                                           or "srv  log_server_r" in text})

    def stop(self):
        c = self.c
        for name in MIXED_PROFILES.values():
            node, sid = self.ids[name]
            pid = self.pid_of(name)
            reply = c.call("POST", "/services/stop", {"id": sid, "node_id": node, "grace_s": 5})
            must(reply["status"] in (200, 204), f"stop {name}: {reply}")
            self.record(f"M7.stop-{name}", reply)
            wait(lambda: not self.pid_alive(pid), f"{name} exits")
            log = next(iter(r["log_path"] for r in c.nodes[node].rows() if r["id"] == sid), None)
            must(log and "cleaning up before exit" in Path(log).read_text(errors="replace"), f"{name} graceful")
        self.record("M7.services", self.view(self.services()))
        self.record("M7.agent-rows", self.agent_rows())

    def scenario(self):
        self.c.start(cpp.SECRET)
        with GpuWatch() as watch:
            for step in (self.boot, self.define_profiles, self.route, self.argv_env, self.heartbeat, self.logs,
                         self.stop):
                step()
                self.remember()
            wait(lambda: not any(n.workload_pids() for n in self.c.nodes.values()), "no real llama-server left")
        must(self.workload_pids, "no workload pid observed")
        self.observed["nvidia-smi"] = watch.check(self.workload_pids)
        return self.steps, self.observed


def run_mixed_cell(label):
    started = time.monotonic()
    with fi.cell(label, cells=MIXED_CELLS, cell_class=MixedCell, prefix="witchgrid-mixed") as c:
        steps, observed = MixedRun(c).scenario()
    observed["wall_s"] = round(time.monotonic() - started, 1)
    print(json.dumps({"cell": label, "observed": observed}, sort_keys=True, default=fi.describe), flush=True)
    if os.environ.get("WITCHGRID_REAL_WORKLOAD_DUMP"):
        print(json.dumps({"cell": label, "steps": steps}, sort_keys=True, default=fi.describe), flush=True)
    return steps, observed


class MixedFleet(unittest.TestCase):
    """A9 part 2: the Rust CP with one v0.9.7 and one Rust agent must equal
    the v0.9.7 CP with the same two agents, step by step."""
    maxDiff = None
    results = {}

    @classmethod
    def result(cls, label):
        if label not in MixedFleet.results:
            MixedFleet.results[label] = run_mixed_cell(label)
        return MixedFleet.results[label]

    def check(self, label):
        steps, observed = self.result(label)
        values = dict(steps)
        # node-a runs the v0.9.7 agent (child inherits the secret), node-b
        # the Rust agent (drops it; rust-agent/DEVIATIONS.md C10).
        self.assertEqual((observed["secret-in-child-env-chat"], observed["secret-in-child-env-chatb"]),
                         (True, False))
        self.assertTrue(values["M1.ui-drift-badges-as-expected-per-cp-c88"])
        self.assertIn(observed["nvidia-smi"], ("ok", "skipped"))
        # The two children differ only by node, model file and port.
        self.assertEqual(values["M4.argv-chat"], values["M4.argv-chatb"])
        self.assertEqual(values["M4.env-keys-chat"], values["M4.env-keys-chatb"])
        cp_engine, _ = MIXED_CELLS[label]
        for name in MIXED_PROFILES.values():
            self.assertEqual(observed[f"sse-framing-{name}"],
                             {"connection": "close", "content-length": None,
                              "transfer-encoding": "chunked" if cp_engine == "rust" else None})
        if label != MIXED_BASELINE:
            base_steps, base_observed = self.result(MIXED_BASELINE)
            fi.compare(self, base_steps, steps, label)
            self.assertEqual(observed["texts"], base_observed["texts"])
            for name in MIXED_PROFILES.values():
                self.assertEqual(observed[f"buffered-framing-{name}"], base_observed[f"buffered-framing-{name}"])

    def test_0_cp_v097_agents_mixed(self):
        self.check(MIXED_BASELINE)

    def test_cp_rust_agents_mixed(self):
        self.check("cp-rust/agents-mixed")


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
