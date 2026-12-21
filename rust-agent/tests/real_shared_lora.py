#!/usr/bin/python3
"""Shared-base LoRA serving on the REAL llama-server, v0.9.7 vs Rust agent.

Each agent (the pinned v0.9.7 release and the Rust debug build) runs under
hemlock_parity's Fixture (fake loopback CP, temp HOME/data dir). The engine
on its PATH is a private copy of the installed llama.cpp `llama-server`. The
model is a tiny deterministic llama GGUF (rust-cp/tests/gen_tiny_llama.py,
run read-only), and there are two rank-4 LoRA adapters for it
(tests/gen_tiny_lora.py, fixed seeds). All are generated offline with the
installed `gguf` package. Three members of share group "spark" join: luna
(`--lora` in extra_flags), fam (no adapter) and riko (`lora` field, scale
0.5).

Assertions on both agents: the real server's argv and CUDA env from /proc,
its /lora-adapters, member proxy ports, greedy completions through each
member equal to the same request sent straight to the server with that
member's adapter selection (and different across members), listing rows,
and a stop that leaves no process or listener. The two agents must be
equal apart from the recorded decided differences, which are asserted
exactly:
  - RA:38: member proxies bind 127.0.0.1 under Rust, 0.0.0.0 under v0.9.7.
  - RA:84: a generation body the proxy cannot pin (a JSON array) gets a 400
    from Rust with nothing sent upstream; v0.9.7 forwards it without the
    member's adapter selection.

No GPU: the agents and so every child run with CUDA_VISIBLE_DEVICES="" and
LLAMA_ARG_THREADS=4; the profiles carry gpu_layers 0; context 512; the suite
is pinned to 4 CPUs; the server log must show CUDA found no device; and no
test pid may ever appear in the real `nvidia-smi --query-compute-apps`
(polled every second). Loopback only: v0.9.7's member proxies bind 0.0.0.0,
so the suite re-executes itself inside `unshare --user --map-root-user
--net` (only `lo`), and skips if that is not possible.

Env:
  WITCHGRID_HEMLOCK_ORACLE     v0.9.7 witchgrid-agent-linux-x86_64 (SHA-256 checked)
  WITCHGRID_REAL_LLAMA_SERVER  default /usr/local/bin/llama-server (absent: SKIP)
  WITCHGRID_GGUF_PYTHONPATH    site-packages holding `gguf` (default
                               ~/.local/lib/python3.10/site-packages of the
                               invoking user; not importable: SKIP)
Build rust-agent first (target/debug). Run:
  setsid --wait env -i HOME="$(mktemp -d)" PATH=/usr/bin:/bin LANG=C \\
    WITCHGRID_HEMLOCK_ORACLE=... /usr/bin/python3 -I rust-agent/tests/real_shared_lora.py
"""

import contextlib
import hashlib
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
sys.path.insert(0, str(HERE))
import hemlock_parity as hp  # noqa: E402

LLAMA_ENV = "WITCHGRID_REAL_LLAMA_SERVER"
GGUF_ENV = "WITCHGRID_GGUF_PYTHONPATH"
NETNS_ENV = "WITCHGRID_REAL_SHARED_LORA_NETNS"
SKIP_ENV = "WITCHGRID_REAL_SHARED_LORA_SKIP"
NVIDIA_SMI = "/usr/bin/nvidia-smi"
GEN_LLAMA = HERE.parents[1] / "rust-cp/tests/gen_tiny_llama.py"
GEN_LORA = HERE / "gen_tiny_lora.py"
THREADS = 4
CONTEXT = 512  # the shared server's total (-c): members' contexts summed
MEMBER_CONTEXT = 128  # per member, one slot each: 3 members -> -c 384
ADAPTERS = {"luna": 20261221, "riko": 20261222}
PROMPT = {"prompt": "hello witch", "n_predict": 8, "temperature": 0, "cache_prompt": False, "seed": 42}
CUDA_NONE = "no CUDA-capable device is detected"
CUDA_USED = re.compile(r"\bCUDA\d+\b|using device CUDA|offloaded [1-9]\d*/\d+ layers to GPU")


def must(condition, message):
    if not condition:
        raise AssertionError(message)


class Engine:
    binary = None
    sha256 = None
    version = None
    files = {}
    digests = {}
    workdir = None


def skip_reason():
    if os.environ.get(SKIP_ENV):
        return os.environ[SKIP_ENV]
    binary = Path(os.environ.get(LLAMA_ENV, "/usr/local/bin/llama-server"))
    if not binary.is_file():
        return f"real llama-server not found at {binary} (set {LLAMA_ENV})"
    return None


def generate(script, *args):
    result = subprocess.run(["/usr/bin/python3", "-I", str(script), os.environ.get(GGUF_ENV, ""), *map(str, args)],
                            capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL,
                            env={"PATH": "/usr/bin:/bin", "LANG": "C"})
    if result.returncode != 0:
        if "No module named 'gguf'" in result.stderr or "No module named 'numpy'" in result.stderr:
            raise unittest.SkipTest(f"python gguf/numpy not importable from {os.environ.get(GGUF_ENV)!r} "
                                    f"(set {GGUF_ENV})")
        raise AssertionError(f"{script.name} failed: {result.stderr[-2000:]}")


def setUpModule():
    reason = skip_reason()
    if reason:
        print(f"SKIP: {reason}", flush=True)
        raise unittest.SkipTest(reason)
    os.sched_setaffinity(0, sorted(os.sched_getaffinity(0))[:THREADS])
    Engine.workdir = tempfile.TemporaryDirectory(prefix="witchgrid-real-lora-", dir="/tmp")
    work = Path(Engine.workdir.name)
    source = Path(os.environ.get(LLAMA_ENV, "/usr/local/bin/llama-server"))
    Engine.binary = work / "llama-server"
    shutil.copyfile(source, Engine.binary)
    Engine.binary.chmod(0o700)
    Engine.sha256 = hashlib.sha256(Engine.binary.read_bytes()).hexdigest()
    version = subprocess.run([Engine.binary, "--version"], capture_output=True, text=True, timeout=30,
                             env={"PATH": "/usr/bin:/bin", "LANG": "C", "CUDA_VISIBLE_DEVICES": ""},
                             stdin=subprocess.DEVNULL)
    match = re.search(r"version: (\S+ \(\S+\))", version.stdout + version.stderr)
    must(match, f"llama-server --version: {version.stdout} {version.stderr}")
    Engine.version = match.group(1)
    # Every file twice: generation must be byte-for-byte deterministic.
    jobs = {"base": (GEN_LLAMA,)} | {name: (GEN_LORA, seed) for name, seed in ADAPTERS.items()}
    for name, (script, *args) in jobs.items():
        digests = []
        for copy in ("", ".again"):
            path = work / f"{name}{copy}.gguf"
            generate(script, *args, path)
            digests.append(hashlib.sha256(path.read_bytes()).hexdigest())
        must(digests[0] == digests[1], f"{name}: generation is not deterministic: {digests}")
        Engine.files[name] = work / f"{name}.gguf"
        Engine.digests[name] = digests[0]
    print(json.dumps({"llama_server": str(source), "sha256": Engine.sha256, "version": Engine.version,
                      "generated_sha256": Engine.digests}), flush=True)


def tearDownModule():
    if Engine.workdir is not None:
        Engine.workdir.cleanup()


class GpuWatch:
    """Polls the real nvidia-smi for compute-app pids during a run."""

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
        must(not listed, f"test pids listed as GPU compute apps: {listed}")
        print(json.dumps({"nvidia_smi_check": {"samples": self.samples, "test_pids": sorted(pids),
                                               "listed": listed}}), flush=True)
        return "ok"


def tcp_listeners(port):
    """Local addresses with a LISTEN socket on `port` (IPv4 and IPv6)."""
    found = []
    for table, width in (("/proc/net/tcp", 8), ("/proc/net/tcp6", 32)):
        with contextlib.suppress(FileNotFoundError):
            for line in Path(table).read_text().splitlines()[1:]:
                fields = line.split()
                address, hex_port = fields[1].split(":")
                if fields[3] == "0A" and int(hex_port, 16) == port:
                    if width == 8:
                        found.append(".".join(str(b) for b in reversed(bytes.fromhex(address))))
                    else:
                        found.append("ipv6:" + address)
    return sorted(found)


def http_json(port, method, path, payload=None, *, timeout=60):
    status, body = hp.request(port, method, path, payload, timeout=timeout)
    return status, body


class RealSharedLora(unittest.TestCase):
    def workload_pids(self, lab):
        """Live processes running this fixture's copy of llama-server."""
        binary = str(lab.root / "bin/llama-server")
        pids = []
        for entry in Path("/proc").iterdir():
            if entry.name.isdigit():
                with contextlib.suppress(OSError):
                    if os.readlink(entry / "exe") == binary:
                        pids.append(int(entry.name))
        return sorted(pids)

    def kill_workloads(self, lab):
        binary = str(lab.root / "bin/llama-server")
        for pid in self.workload_pids(lab):
            with contextlib.suppress(ProcessLookupError, FileNotFoundError, OSError):
                pidfd = os.pidfd_open(pid)
                try:
                    if os.readlink(f"/proc/{pid}/exe") == binary:
                        signal.pidfd_send_signal(pidfd, signal.SIGKILL)
                finally:
                    os.close(pidfd)

    def run_engine(self, engine):
        with hp.fixture() as lab, GpuWatch() as watch:
            seen_pids, servers = set(), set()
            done = threading.Event()

            def track():
                # Every server the joins start (and replace), however short-lived.
                while not done.wait(0.05):
                    for pid in self.workload_pids(lab):
                        seen_pids.add(pid)
                        with contextlib.suppress(OSError):
                            if b"\0--lora-scaled\0" in Path(f"/proc/{pid}/cmdline").read_bytes():
                                servers.add(pid)

            tracker = threading.Thread(target=track, daemon=True)
            tracker.start()
            try:
                return self.scenario(lab, engine, watch, seen_pids, servers)
            finally:
                done.set()
                tracker.join(timeout=5)
                seen_pids.update(self.workload_pids(lab))
                self.kill_workloads(lab)

    def scenario(self, lab, engine, watch, seen_pids, servers):
        shutil.copyfile(Engine.binary, lab.root / "bin/llama-server")
        (lab.root / "bin/llama-server").chmod(0o700)
        models, loras = lab.root / "models", lab.root / "loras"
        loras.mkdir()
        shutil.copyfile(Engine.files["base"], models / "base.gguf")
        for name in ADAPTERS:
            shutil.copyfile(Engine.files[name], loras / f"{name}.gguf")
        norm = hp.SharedNormalizer(lab)
        base = hp.shared_port_base()
        norm.internal(base)
        lab.agent(engine, heartbeat_seconds=1, extra_env={
            "WITCHGRID_SHARED_PORT_BASE": str(base), "CUDA_VISIBLE_DEVICES": "",
            "LLAMA_ARG_THREADS": str(THREADS)})
        norm.label("agent", pid=lab.owner.pid)
        intent = {"context": MEMBER_CONTEXT, "parallel_slots": 1, "gpu_layers": 0}
        common = {"binary": "llama-server", "kv_type": "f16", "share_group": "spark", "intent": intent}
        profiles = {
            "luna": common | {"extra_flags": ["--lora", str(loras / "luna.gguf")]},
            "fam": common | {"extra_flags": []},
            "riko": common | {"lora": [{"path": str(loras / "riko.gguf"), "scale": 0.5}]},
        }
        ports = {label: norm.port(hp.available_port(), label) for label in profiles}
        out = {"joins": {}}
        members = {}
        for label, profile in profiles.items():
            status, body = http_json(lab.agent_port, "POST", "/services", {
                "profile_name": f"{label}-t", "port": ports[label], "model": str(models / "base.gguf"),
                "profile": profile})
            self.assertEqual(status, 201, (label, body))
            members[label] = body
            norm.label(label, id=body["id"])
            out["joins"][label] = norm(body.get("shared"))
        [server] = hp.shared_servers(lab)
        norm.label("server", id=server["id"], pid=server["pid"])
        self.assertEqual(self.workload_pids(lab), [server["pid"]])
        proc = Path(f"/proc/{server['pid']}")
        argv = proc.joinpath("cmdline").read_bytes().rstrip(b"\0").decode().split("\0")
        environ = dict(var.split("=", 1) for var in proc.joinpath("environ").read_bytes().decode().split("\0")
                       if "=" in var)
        server_port = int(argv[argv.index("--port") + 1])
        self.assertEqual(server_port, base, argv)
        self.assertEqual(argv[argv.index("--host") + 1], "127.0.0.1")
        self.assertLessEqual(int(argv[argv.index("-c") + 1]), CONTEXT, argv)
        out["server"] = norm({"argv": argv, "CUDA_VISIBLE_DEVICES": environ.get("CUDA_VISIBLE_DEVICES"),
                              "LLAMA_ARG_THREADS": environ.get("LLAMA_ARG_THREADS"),
                              "listeners": tcp_listeners(server_port)})
        status, adapters = http_json(server_port, "GET", "/lora-adapters")
        self.assertEqual(status, 200, adapters)
        out["adapters"] = norm(adapters)
        ids = {Path(a["path"]).stem: a["id"] for a in adapters}
        self.assertEqual(sorted(ids), sorted(ADAPTERS))

        # Each member's selection, sent straight to the server, is the reference.
        selections = {
            "luna": {ids["luna"]: 1.0, ids["riko"]: 0.0},
            "fam": {ids["luna"]: 0.0, ids["riko"]: 0.0},
            "riko": {ids["luna"]: 0.0, ids["riko"]: 0.5},
        }
        out["completions"] = {}
        contents = {}
        for label in profiles:
            lora = [{"id": i, "scale": s} for i, s in sorted(selections[label].items())]
            status, direct = http_json(server_port, "POST", "/completion", PROMPT | {"lora": lora})
            self.assertEqual(status, 200, direct)
            status, proxied = http_json(ports[label], "POST", "/completion", PROMPT)
            self.assertEqual(status, 200, (label, proxied))
            contents[label] = proxied["content"]
            out["completions"][label] = {
                "equals_direct": proxied["content"] == direct["content"],
                "tokens": proxied.get("tokens_predicted"), "content": proxied["content"],
            }
        # The adapters really change generation, so routing is observable.
        self.assertEqual(len(set(contents.values())), 3, contents)
        status, chat = http_json(ports["riko"], "POST", "/v1/chat/completions", {
            "messages": [{"role": "user", "content": "hello"}], "max_tokens": 6, "temperature": 0, "seed": 42})
        self.assertEqual(status, 200, chat)
        out["chat_riko"] = chat["choices"][0]["message"]["content"]
        status, direct_chat = http_json(server_port, "POST", "/v1/chat/completions", {
            "messages": [{"role": "user", "content": "hello"}], "max_tokens": 6, "temperature": 0, "seed": 42,
            "lora": [{"id": i, "scale": s} for i, s in sorted(selections["riko"].items())]})
        self.assertEqual(out["chat_riko"], direct_chat["choices"][0]["message"]["content"])

        # Recorded differences, measured identically on both agents.
        out["member_listeners"] = {label: tcp_listeners(port) for label, port in ports.items()}
        array = hp.raw_http(ports["luna"], hp.post("/completion", b"[1,2]"), timeout=60).decode("utf-8", "replace")
        out["array_body"] = {"status": array.split("\r\n", 1)[0],
                             "refused": "refusing to forward it without this member's adapter selection" in array}

        out["listing"] = hp.shared_listing(lab, norm)
        with lab.read_db() as db:
            out["rows"] = norm(sorted(db.execute(
                "select profile, share_role, state, port from services where state = 'running'").fetchall()))

        reports = []
        for label in profiles:
            status, report = http_json(lab.agent_port, "POST", "/services/stop",
                                       {"id": members[label]["id"], "report": True})
            reports.append(norm([status, report]))
        hp.deadline(lambda: hp.process_gone(server["pid"]))
        log = Path(lab.row(server["id"])["log_path"]).read_text(errors="replace")
        self.assertIn(CUDA_NONE, log)
        self.assertIsNone(CUDA_USED.search(log), "server log shows a CUDA device in use")
        out["stop"] = {
            "reports": reports, "server_state": lab.row(server["id"])["state"],
            "workloads": self.workload_pids(lab),
            "ports_closed": {label: hp.port_closed(port) for label, port in ports.items()},
            "server_port_closed": hp.port_closed(server_port),
            "listing": hp.shared_listing(lab, norm),
        }
        out["n_threads"] = re.findall(r"n_threads = (\d+)", log)[:1]
        seen_pids.update(self.workload_pids(lab))
        # Each join that is not covered restarts the server: three servers.
        # (seen_pids also holds the agents' --help/--version probes.)
        out["servers_started"] = len(servers)
        seen_pids.add(lab.owner.pid)
        watch.__exit__(None, None, None)
        out["nvidia_smi"] = watch.check(seen_pids)
        watch.available = False  # already stopped and checked
        return out

    def test_shared_lora_on_real_llama_server(self):
        hemlock, rust = self.run_engine("hemlock"), self.run_engine("rust")
        print(json.dumps({"hemlock": hemlock, "rust": rust}, default=str, indent=1), flush=True)
        self.maxDiff = None
        differences = ("member_listeners", "array_body")
        for key in hemlock:
            if key not in differences:
                with self.subTest(step=key):
                    self.assertEqual(rust[key], hemlock[key])
        argv = hemlock["server"]["argv"]
        self.assertEqual(argv[0], "llama-server")
        self.assertEqual([argv[i + 1] for i, arg in enumerate(argv) if arg == "--lora-scaled"],
                         ["<root>/loras/luna.gguf:0", "<root>/loras/riko.gguf:0"])
        self.assertEqual(argv[argv.index("-c") + 1], str(3 * MEMBER_CONTEXT))
        self.assertEqual(argv[argv.index("-np") + 1], "3")
        self.assertEqual(argv[argv.index("--cache-ram") + 1], "0")
        self.assertEqual(hemlock["server"]["CUDA_VISIBLE_DEVICES"], "")
        self.assertEqual(hemlock["server"]["listeners"], ["127.0.0.1"])
        self.assertEqual([a["scale"] for a in hemlock["adapters"]], [0.0, 0.0])
        for label, completion in hemlock["completions"].items():
            self.assertTrue(completion["equals_direct"], (label, completion))
        self.assertEqual(hemlock["n_threads"], [str(THREADS)])
        self.assertEqual(sorted(r[1:] for r in hemlock["rows"]), sorted([
            ["member", "running", "<port:luna>"], ["member", "running", "<port:fam>"],
            ["member", "running", "<port:riko>"], ["server", "running", "<port:internal+0>"]]))
        stop = hemlock["stop"]
        self.assertEqual(stop["reports"][-1][1]["server_stopped"], True)
        self.assertEqual(stop["workloads"], [])
        self.assertTrue(all(stop["ports_closed"].values()) and stop["server_port_closed"], stop)
        self.assertEqual(stop["listing"], [])
        self.assertIn(hemlock["nvidia_smi"], ("ok", "skipped"))
        # RA:38: Rust member proxies bind loopback; v0.9.7 binds every address.
        self.assertEqual(hemlock["member_listeners"], {label: ["0.0.0.0"] for label in ("luna", "fam", "riko")})
        self.assertEqual(rust["member_listeners"], {label: ["127.0.0.1"] for label in ("luna", "fam", "riko")})
        # RA:84: an unpinnable generation body. v0.9.7 forwards it to the real
        # server without the member's adapter selection (llama-server rejects
        # the array itself); Rust refuses it before anything goes upstream.
        self.assertEqual(rust["array_body"], {"status": "HTTP/1.1 400 Bad Request", "refused": True})
        self.assertEqual(hemlock["array_body"], {"status": "HTTP/1.1 400 Bad Request", "refused": False})
        self.assertEqual(hemlock["servers_started"], 3)


def enter_netns():
    """Re-exec inside a private user+net namespace (only `lo`), or return a
    skip reason. Inside, bring `lo` up."""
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
               "refusing to bind v0.9.7's 0.0.0.0 member proxies outside one"
    env = dict(os.environ)
    env[NETNS_ENV] = "1"
    env.setdefault(GGUF_ENV, os.path.join(pwd.getpwuid(os.getuid()).pw_dir, ".local/lib/python3.10/site-packages"))
    os.execve("/usr/bin/unshare", ["/usr/bin/unshare", "--user", "--map-root-user", "--net", sys.executable, "-I",
                                   str(Path(__file__).resolve()), *sys.argv[1:]], env)
    return None  # not reached


if __name__ == "__main__":
    skip = enter_netns()
    if skip:
        os.environ[SKIP_ENV] = skip
    hp.enable_child_reaping()
    unittest.main(verbosity=2)
