#!/usr/bin/python3
"""B9: https peers and https agent URLs over a real CA chain on a non-loopback
address of this host, Rust vs the v0.9.7 release, compared semantically.

Opt-in: skipped unless WITCHGRID_HW_HTTPS=1.

    WITCHGRID_HW_HTTPS=1 WITCHGRID_ORACLE_DIR=/tmp/wg-c91-oracle \
        python3 tests/hardware/https_ca_chain.py -v [--addr 192.168.122.1]

What it builds, all under one mktemp dir that is removed afterwards:
  * openssl PKI: a private root CA, an intermediate CA signed by it (CA:TRUE,
    pathlen:0), and a serverAuth leaf signed by the intermediate with SANs
    DNS:wg-b9.test and IP:<addr>. Clients are given a bundle holding ONLY the
    root; the server sends leaf + intermediate, as a real deployment would.
  * Negative fixtures: a bundle holding a different root with the same
    subject name (other key), a leaf whose SANs name another IP/host, an
    expired leaf (openssl ca, validity 2020-01-01..02), and a server that
    sends the good leaf without its intermediate.
  * Listeners bound only on <addr> (default: first non-loopback, non-docker
    IPv4, a host-only bridge such as virbr0 preferred; override with --addr
    or WITCHGRID_HW_HTTPS_ADDR; must be a private LAN address, since both
    Rust binaries refuse non-LAN peers/agents), ephemeral ports.

The DNS name: wg-b9.test resolves through a private /etc/hosts bind-mounted
in an unprivileged user+mount namespace (`unshare -rm`, then a nested user
namespace mapping back to the caller's uid/gid), so only the process under
test sees it; the host's /etc/hosts is never touched. Where unprivileged user
namespaces are unavailable the DNS cases are skipped (IP SAN only) and the
output says so. IP cases run as plain processes.

Agent side: each case boots a fresh agent (own HOME, data and model dir, PATH
holding only `find`, a stub CP on loopback) with SSL_CERT_FILE and
CURL_CA_BUNDLE set to the bundle, pulls `kind: peer` from the https peer via
POST /models/pull and reads GET /models/transfers and GET /models.
CP side: each case boots a fresh CP with the same trust variables, registers
an https agent URL pointing at a fake agent on <addr>, and reads GET /services
(the fan-out), GET /api/capabilities and POST /services/stop.

Not covered here (stays outside B9's reach on one host): public CAs and the
system trust store, the internet, OCSP/CRL revocation.
"""

import contextlib
import hashlib
import http.client
import ipaddress
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ENABLED = os.environ.get("WITCHGRID_HW_HTTPS") == "1"
REPO = Path(__file__).resolve().parents[2]
RUST_AGENT = Path(os.environ.get("WITCHGRID_RUST_AGENT_BIN")
                  or REPO / "rust-agent/target/debug/witchgrid-rust-agent")
RUST_CP = Path(os.environ.get("WITCHGRID_RUST_CP_BIN") or REPO / "rust-cp/target/debug/witchgrid-rust-cp")
ORACLE_PINS = {  # scripts/ci-oracle.sh ORACLE_PINS
    "agent": ("witchgrid-agent-linux-x86_64", "WITCHGRID_HEMLOCK_ORACLE",
              "9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb"),
    "cp": ("witchgrid-cp-linux-x86_64", "WITCHGRID_HEMLOCK_CP_ORACLE",
           "3c30cf3e3578749263eae400946a9103e5fed34d2a1f8e9112f595fe681259de"),
}
DNS_NAME = "wg-b9.test"
OTHER_IP = "192.0.2.7"  # TEST-NET-1: the mismatched leaf's only IP SAN


def _gguf_header(name):
    """A minimal GGUF v3 header (no tensors) so the agents' catalog lists the pull."""
    def string(v):
        return struct.pack("<Q", len(v)) + v.encode()

    def kv(key, kind, payload):
        return string(key) + struct.pack("<I", kind) + payload
    kvs = [kv("general.architecture", 8, string("llama")), kv("general.name", 8, string(name))]
    kvs += [kv(f"llama.{k}", 4, struct.pack("<I", v)) for k, v in (
        ("block_count", 32), ("attention.head_count", 32), ("attention.head_count_kv", 8),
        ("embedding_length", 4096), ("context_length", 8192))]
    return b"GGUF" + struct.pack("<IQQ", 3, 0, len(kvs)) + b"".join(kvs)


DATA = _gguf_header("b9 https pull") + bytes(range(256)) * 4096 + b"\x07" * 17  # ~1 MiB
DIGEST = hashlib.sha256(DATA).hexdigest()
OPENSSL = shutil.which("openssl", path="/usr/bin:/bin")
UNSHARE = shutil.which("unshare", path="/usr/bin:/bin")
MOUNT = shutil.which("mount", path="/usr/bin:/bin")


def log(msg):
    print(f"[b9] {msg}", flush=True)


def deadline(check, limit=30, what="condition"):
    expires = time.monotonic() + limit
    last = None
    while time.monotonic() < expires:
        try:
            value = check()
            if value:
                return value
        except (OSError, http.client.HTTPException) as exc:
            last = exc
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {what} (last error: {last})")


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def call(port, method, path, body=None, timeout=30):
    """(status, {lower-case header: value}, parsed JSON body or raw text)."""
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
        return resp.status, {k.lower(): v for k, v in resp.getheaders()}, parsed
    finally:
        conn.close()


# --- address ---------------------------------------------------------------

def host_ipv4s():
    out = subprocess.run(["ip", "-4", "-o", "addr", "show"], check=True, capture_output=True, text=True).stdout
    found = []
    for line in out.splitlines():
        parts = line.split()
        if "inet" in parts:
            found.append((parts[1], parts[parts.index("inet") + 1].split("/")[0]))
    return found


def pick_address(explicit):
    addrs = host_ipv4s()
    if explicit:
        if explicit not in {ip for _, ip in addrs}:
            raise SystemExit(f"[b9] --addr {explicit} is not assigned to this host: {addrs}")
        chosen = explicit
    else:
        skip = ("lo", "docker", "br-", "veth", "virbr-nic")
        candidates = [(i, ip) for i, ip in addrs
                      if not i.startswith(skip) and not ipaddress.ip_address(ip).is_loopback
                      and not ipaddress.ip_address(ip).is_link_local]
        if not candidates:
            raise SystemExit(f"[b9] no non-loopback, non-docker IPv4 on this host: {addrs}")
        candidates.sort(key=lambda c: not c[0].startswith("virbr"))  # host-only bridge first
        chosen = candidates[0][1]
    ip = ipaddress.ip_address(chosen)
    if ip.is_loopback or not ip.is_private:
        raise SystemExit(f"[b9] {chosen} must be a private, non-loopback address")
    return chosen


# --- PKI ---------------------------------------------------------------------

CA_EXT = ("basicConstraints=critical,CA:TRUE{path}\nkeyUsage=critical,keyCertSign,cRLSign\n"
          "subjectKeyIdentifier=hash\n{aki}")
LEAF_EXT = ("basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\n"
            "extendedKeyUsage=serverAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n"
            "subjectAltName={san}\n")
CA_CNF = """[ca]
default_ca = d
[d]
database = index.txt
new_certs_dir = newcerts
serial = serial
default_md = sha256
policy = p
unique_subject = no
copy_extensions = none
[p]
commonName = supplied
"""


class Pki:
    def __init__(self, directory, addr):
        self.dir = directory
        directory.mkdir(mode=0o700)
        self.addr = addr
        self.root = self.ca("root", "/CN=Witchgrid B9 Root CA")
        # Same subject name, different key: a bundle that "looks" right.
        self.other_root = self.ca("other-root", "/CN=Witchgrid B9 Root CA")
        self.inter = self.ca("inter", "/CN=Witchgrid B9 Intermediate CA", issuer="root", pathlen=0)
        good_san = f"DNS:{DNS_NAME},IP:{addr}"
        self.leaf("leaf", good_san)
        self.leaf("mismatch", f"DNS:elsewhere.{DNS_NAME},IP:{OTHER_IP}")
        self.leaf("expired", good_san, expired=True)
        chain = lambda name: [self.p(f"{name}.pem"), self.p("inter.pem")]  # noqa: E731
        self.chains = {"good": chain("leaf"), "mismatch": chain("mismatch"), "expired": chain("expired"),
                       "no_intermediate": [self.p("leaf.pem")]}
        self.bundles = {"root": self.p("root.pem"), "other_root": self.p("other-root.pem")}
        self.self_check()

    def p(self, name):
        return self.dir / name

    def openssl(self, *args, check=True):
        return subprocess.run([OPENSSL, *args], check=check, capture_output=True, text=True, cwd=self.dir,
                              env={"PATH": "/usr/bin:/bin", "HOME": str(self.dir), "OPENSSL_CONF": "/dev/null"})

    def key(self, name):
        self.openssl("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", f"{name}.key")

    def ca(self, name, subject, issuer=None, pathlen=None):
        self.key(name)
        path = f",pathlen:{pathlen}" if pathlen is not None else ""
        if issuer is None:
            self.p(f"{name}.ext").write_text(CA_EXT.format(path=path, aki=""))
            self.openssl("req", "-new", "-x509", "-key", f"{name}.key", "-subj", subject, "-days", "2",
                         "-sha256", "-extensions", "v3", "-config", self.cnf(name), "-out", f"{name}.pem")
        else:
            self.p(f"{name}.ext").write_text(CA_EXT.format(path=path, aki="authorityKeyIdentifier=keyid\n"))
            self.openssl("req", "-new", "-key", f"{name}.key", "-subj", subject, "-out", f"{name}.csr")
            self.openssl("x509", "-req", "-in", f"{name}.csr", "-CA", f"{issuer}.pem", "-CAkey", f"{issuer}.key",
                         "-set_serial", str(int.from_bytes(os.urandom(8), "big")), "-days", "2", "-sha256",
                         "-extfile", f"{name}.ext", "-out", f"{name}.pem")
        return self.p(f"{name}.pem")

    def cnf(self, name):
        """A req config carrying the CA extensions for a self-signed root."""
        cnf = self.p(f"{name}.req.cnf")
        cnf.write_text("[req]\ndistinguished_name=dn\n[dn]\n[v3]\n" + self.p(f"{name}.ext").read_text())
        return str(cnf)

    def leaf(self, name, san, expired=False):
        self.key(name)
        self.p(f"{name}.ext").write_text(LEAF_EXT.format(san=san))
        self.openssl("req", "-new", "-key", f"{name}.key", "-subj", f"/CN={name}.b9", "-out", f"{name}.csr")
        if expired:
            ca = self.dir / "ca"
            (ca / "newcerts").mkdir(parents=True)
            (ca / "index.txt").write_text("")
            (ca / "serial").write_text("1000\n")
            (ca / "ca.cnf").write_text(CA_CNF)
            subprocess.run([OPENSSL, "ca", "-batch", "-notext", "-config", "ca.cnf", "-cert", "../inter.pem",
                            "-keyfile", "../inter.key", "-in", f"../{name}.csr", "-out", f"../{name}.pem",
                            "-startdate", "20200101000000Z", "-enddate", "20200102000000Z",
                            "-extfile", f"../{name}.ext"],
                           check=True, capture_output=True, cwd=ca, env={"PATH": "/usr/bin:/bin", "HOME": str(ca)})
        else:
            self.openssl("x509", "-req", "-in", f"{name}.csr", "-CA", "inter.pem", "-CAkey", "inter.key",
                         "-set_serial", str(int.from_bytes(os.urandom(8), "big")), "-days", "1", "-sha256",
                         "-extfile", f"{name}.ext", "-out", f"{name}.pem")

    def self_check(self):
        """The fixtures are what they claim to be, per openssl itself."""
        def verify(leaf, bundle, *extra):
            r = self.openssl("verify", "-CAfile", str(bundle), *extra, str(self.p(leaf)), check=False)
            return r.returncode == 0, (r.stdout + r.stderr).strip()
        ok, out = verify("leaf.pem", self.bundles["root"], "-untrusted", str(self.p("inter.pem")),
                         "-verify_ip", self.addr)
        assert ok, f"good chain does not verify: {out}"
        ok, out = verify("leaf.pem", self.bundles["root"], "-untrusted", str(self.p("inter.pem")),
                         "-verify_hostname", DNS_NAME)
        assert ok, f"good chain does not verify for {DNS_NAME}: {out}"
        assert not verify("leaf.pem", self.bundles["root"])[0], "leaf verifies without its intermediate"
        assert not verify("leaf.pem", self.bundles["other_root"], "-untrusted", str(self.p("inter.pem")))[0]
        ok, out = verify("expired.pem", self.bundles["root"], "-untrusted", str(self.p("inter.pem")))
        assert not ok and "expired" in out, out
        ok, out = verify("mismatch.pem", self.bundles["root"], "-untrusted", str(self.p("inter.pem")),
                         "-verify_ip", self.addr)
        assert not ok, out
        root_pem = self.bundles["root"].read_text()
        assert root_pem.count("BEGIN CERTIFICATE") == 1  # the bundle is the root alone

    def server_context(self, chain):
        key = {"good": "leaf", "mismatch": "mismatch", "expired": "expired", "no_intermediate": "leaf"}[chain]
        bundle = self.p(f"served-{chain}.pem")
        bundle.write_text("".join(p.read_text() for p in self.chains[chain]))
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(bundle, self.p(f"{key}.key"))
        return ctx


# --- servers -----------------------------------------------------------------

class TlsServer:
    """https on `addr` only, ephemeral port. Serves the pull payload at
    /models/payload and a fake agent's /services, /capabilities and
    /services/stop. Records every request and every failed handshake."""

    def __init__(self, addr, context):
        self.context = context
        self.lock = threading.Lock()
        self.requests, self.handshake_errors = [], []
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.bind((addr, 0))
        self.sock.listen(32)
        self.port = self.sock.getsockname()[1]
        self.threads = []
        t = threading.Thread(target=self.serve, daemon=True)
        t.start()
        self.threads.append(t)

    def serve(self):
        while True:
            try:
                raw, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self.handle, args=(raw,), daemon=True).start()

    def handle(self, raw):
        raw.settimeout(10)
        try:
            conn = self.context.wrap_socket(raw, server_side=True)
        except (ssl.SSLError, OSError) as exc:
            with self.lock:
                self.handshake_errors.append(getattr(exc, "reason", None) or type(exc).__name__)
            raw.close()
            return
        try:
            buf = b""
            while b"\r\n\r\n" not in buf:
                chunk = conn.recv(65536)
                if not chunk:
                    return
                buf += chunk
            head, body = buf.split(b"\r\n\r\n", 1)
            lines = head.decode("latin-1").split("\r\n")
            method, target = lines[0].split(" ")[:2]
            headers = {ln.split(":", 1)[0].strip().lower(): ln.split(":", 1)[1].strip()
                       for ln in lines[1:] if ":" in ln}
            length = int(headers.get("content-length") or 0)
            while len(body) < length:
                chunk = conn.recv(65536)
                if not chunk:
                    break
                body += chunk
            path = target.split("?", 1)[0]
            with self.lock:
                self.requests.append((method, path))
            ctype, payload, status = "application/json", None, 200
            if path == "/models/payload" and method == "GET":
                ctype, payload = "application/octet-stream", DATA
            elif path == "/services" and method == "GET":
                payload = [{"id": "s1", "profile": "chat", "alive": True, "port": 4444}]
            elif path == "/capabilities" and method == "GET":
                payload = {"llama_server": {}}
            elif path == "/services/stop" and method == "POST":
                payload = {"found": True}
            else:
                status, payload = 404, {"error": "not found"}
            if not isinstance(payload, bytes):
                payload = json.dumps(payload).encode()
            reason = "OK" if status == 200 else "Not Found"
            conn.sendall(f"HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\n"
                         f"Content-Length: {len(payload)}\r\nConnection: close\r\n\r\n".encode() + payload)
            with contextlib.suppress(OSError, ssl.SSLError):
                conn.unwrap()
        except (ssl.SSLError, OSError, ValueError, IndexError):
            pass
        finally:
            with contextlib.suppress(OSError):
                conn.close()

    def snapshot(self):
        with self.lock:
            return list(self.requests), list(self.handshake_errors)

    def close(self):
        with contextlib.suppress(OSError):
            self.sock.shutdown(socket.SHUT_RDWR)
        self.sock.close()


class StubCp(BaseHTTPRequestHandler):
    """Accepts the agents' register/heartbeat on loopback."""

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


# --- processes ---------------------------------------------------------------

LIVE = []  # every Popen we started, for teardown


def launch(argv, env, cwd, logpath, hosts=None):
    """Start argv in its own session. With `hosts`, inside an unprivileged
    user+mount namespace whose /etc/hosts is `hosts`, then a nested user
    namespace mapping back to our uid/gid (exec chain: same pid)."""
    if hosts is not None:
        argv = [UNSHARE, "-rm", "/bin/sh", "-c",
                '"$1" --bind "$2" /etc/hosts && shift 2 && exec "$@"', "sh", MOUNT, str(hosts),
                UNSHARE, "--user", f"--map-user={os.getuid()}", f"--map-group={os.getgid()}", "--", *argv]
    with logpath.open("ab") as out:
        proc = subprocess.Popen(argv, env=env, cwd=cwd, stdin=subprocess.DEVNULL, stdout=out, stderr=out,
                                start_new_session=True)
    LIVE.append(proc)
    return proc


def stop(proc):
    if proc.poll() is None:
        with contextlib.suppress(ProcessLookupError):
            os.killpg(proc.pid, signal.SIGTERM)
        try:
            proc.wait(timeout=8)
        except subprocess.TimeoutExpired:
            pass
    with contextlib.suppress(ProcessLookupError):
        os.killpg(proc.pid, signal.SIGKILL)
    proc.wait()
    if proc in LIVE:
        LIVE.remove(proc)


def namespace_hosts_works(run_dir, addr):
    if not UNSHARE or not MOUNT:
        return False, "no unshare(1)/mount(8)"
    hosts = run_dir / "probe-hosts"
    hosts.write_text(f"127.0.0.1 localhost\n{addr} {DNS_NAME}\n")
    logpath = run_dir / "probe.log"
    proc = launch(["/usr/bin/getent", "hosts", DNS_NAME], {"PATH": "/usr/bin:/bin"}, run_dir, logpath, hosts)
    try:
        proc.wait(timeout=10)
    finally:
        stop(proc)
    out = logpath.read_text(errors="replace")
    hosts.unlink()
    if proc.returncode == 0 and out.split()[:2] == [addr, DNS_NAME]:
        return True, ""
    return False, f"unshare probe failed (rc {proc.returncode}): {out.strip()[:300]}"


def private_oracle(kind, run_dir):
    """A verified private copy of the v0.9.7 binary, or (None, reason)."""
    asset, env_name, digest = ORACLE_PINS[kind]
    source = os.environ.get(env_name)
    if not source and os.environ.get("WITCHGRID_ORACLE_DIR"):
        source = str(Path(os.environ["WITCHGRID_ORACLE_DIR"]) / asset)
    if not source or not Path(source).is_file():
        return None, f"no v0.9.7 {kind} binary (set WITCHGRID_ORACLE_DIR or {env_name})"
    target = run_dir / f"oracle-{asset}"
    if not target.exists():
        shutil.copyfile(source, target)
        target.chmod(0o700)
    got = hashlib.sha256(target.read_bytes()).hexdigest()
    if got != digest:
        raise AssertionError(f"v0.9.7 {asset} SHA-256 mismatch: {got} != {digest}")
    return target, None


# --- cases -------------------------------------------------------------------
# name: (transport, served chain, client bundle, expected to succeed)
CASES = {
    "ip_ok": ("ip", "good", "root", True),
    "dns_ok": ("dns", "good", "root", True),
    "ip_untrusted_root": ("ip", "good", "other_root", False),
    "ip_san_mismatch": ("ip", "mismatch", "root", False),
    "dns_san_mismatch": ("dns", "mismatch", "root", False),
    "ip_expired_leaf": ("ip", "expired", "root", False),
    "ip_no_intermediate": ("ip", "no_intermediate", "root", False),
}


@unittest.skipUnless(ENABLED, "opt-in: set WITCHGRID_HW_HTTPS=1 (binds TLS listeners on a non-loopback "
                              "address of this host)")
class HttpsCaChain(unittest.TestCase):
    maxDiff = None
    ADDR_ARG = None

    @classmethod
    def setUpClass(cls):
        for binary in (RUST_AGENT, RUST_CP):
            if not binary.is_file():
                raise AssertionError(f"build the Rust binary first: {binary}")
        cls.run_dir = Path(tempfile.mkdtemp(prefix="witchgrid-b9-", dir="/tmp"))
        try:
            cls.addr = pick_address(cls.ADDR_ARG or os.environ.get("WITCHGRID_HW_HTTPS_ADDR"))
            log(f"address {cls.addr}; run dir {cls.run_dir}")
            cls.pki = Pki(cls.run_dir / "pki", cls.addr)
            cls.contexts = {c: cls.pki.server_context(c) for c in cls.pki.chains}
            cls.dns_ok, why = namespace_hosts_works(cls.run_dir, cls.addr)
            if cls.dns_ok:
                cls.hosts = cls.run_dir / "hosts"
                cls.hosts.write_text(f"127.0.0.1 localhost\n::1 localhost\n{cls.addr} {DNS_NAME}\n")
                log(f"{DNS_NAME} -> {cls.addr} via a private /etc/hosts in a user+mount namespace")
            else:
                cls.hosts = None
                log(f"DNS SAN cases skipped, IP SAN only: {why}")
            cls.stub = ThreadingHTTPServer(("127.0.0.1", 0), StubCp)
            threading.Thread(target=cls.stub.serve_forever, daemon=True).start()
            cls.results = {}
            cls.seq = 0
        except BaseException:
            shutil.rmtree(cls.run_dir, ignore_errors=True)
            raise

    @classmethod
    def tearDownClass(cls):
        try:
            for proc in list(LIVE):
                stop(proc)
            with contextlib.suppress(AttributeError):
                cls.stub.shutdown()
                cls.stub.server_close()
        finally:
            shutil.rmtree(cls.run_dir, ignore_errors=True)

    def cases(self):
        return {n: c for n, c in CASES.items() if c[0] == "ip" or self.dns_ok}

    def host(self, transport):
        return DNS_NAME if transport == "dns" else self.addr

    def case_root(self, label):
        type(self).seq += 1
        root = self.run_dir / f"{type(self).seq:02d}-{label}"
        root.mkdir()
        return root

    # --- agent ---------------------------------------------------------------

    def agent_case(self, engine, binary, name):
        transport, chain, bundle, _ = CASES[name]
        root = self.case_root(f"agent-{engine}-{name}")
        for sub in ("home", "state", "models", "declarations", "tmp", "bin"):
            (root / sub).mkdir()
        (root / "bin/find").symlink_to(shutil.which("find", path="/usr/bin:/bin"))
        port = free_port()
        trust = str(self.pki.bundles[bundle])
        env = {
            "HOME": str(root / "home"), "TMPDIR": str(root / "tmp"), "PATH": str(root / "bin"), "LANG": "C",
            "SSL_CERT_FILE": trust, "CURL_CA_BUNDLE": trust,
            "WITCHGRID_CP_URL": f"http://127.0.0.1:{self.stub.server_address[1]}",
            "WITCHGRID_AGENT_URL": f"http://127.0.0.1:{port}", "WITCHGRID_AGENT_HOST": "127.0.0.1",
            "WITCHGRID_AGENT_PORT": str(port), "WITCHGRID_NODE_ID": f"b9-{engine}",
            "WITCHGRID_HEARTBEAT_SECONDS": "120", "WITCHGRID_DATA_DIR": str(root / "state"),
            "WITCHGRID_MODEL_DIR": str(root / "models"), "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
        }
        peer = TlsServer(self.addr, self.contexts[chain])
        proc = launch([str(binary)], env, root, root / "agent.log", self.hosts if transport == "dns" else None)
        try:
            def up():
                if proc.poll() is not None:
                    raise AssertionError(f"{engine} agent exited: {(root / 'agent.log').read_text()[-3000:]}")
                return call(port, "GET", "/healthz", timeout=2)[0] == 200
            deadline(up, what=f"{engine} agent /healthz")
            url = f"https://{self.host(transport)}:{peer.port}/models/payload"
            status, _, reply = call(port, "POST", "/models/pull", {"alias": name, "source": {"kind": "peer", "url": url}})
            self.assertEqual(status // 100, 2, (engine, name, status, reply))
            tid = reply["transfer_id"]

            def settled():
                rows = call(port, "GET", "/models/transfers")[2]
                row = next((r for r in rows if r.get("id") == tid), None)
                return row if row and row["status"] in ("complete", "error") else None
            row = deadline(settled, what=f"{engine} {name} transfer")
            models = None
            if row["status"] == "complete":  # the catalog rescan is asynchronous
                models = deadline(lambda: (lambda m: m if any(e.get("alias") == name for e in m) else None)(
                    call(port, "GET", "/models")[2]), limit=20, what="catalog rescan")
            else:
                time.sleep(0.5)  # anything late would show up in the checks below
                models = call(port, "GET", "/models")[2]
            files = {str(p.relative_to(root / "models")): hashlib.sha256(p.read_bytes()).hexdigest()
                     for p in (root / "models").rglob("*") if p.is_file()}
        finally:
            stop(proc)
            peer.close()
        requests, handshakes = peer.snapshot()
        return {"ok": row["status"] == "complete", "status": row["status"], "error": row.get("error"),
                "bytes_downloaded": row.get("bytes_downloaded"), "bytes_total": row.get("bytes_total"),
                "files": files, "in_catalog": any(e.get("alias") == name for e in models or []),
                "requests": requests, "handshake_errors": handshakes}

    def agent_results(self, engine):
        key = ("agent", engine)
        if key not in self.results:
            if engine == "rust":
                binary = RUST_AGENT
            else:
                binary, why = private_oracle("agent", self.run_dir)
                if binary is None:
                    self.results[key] = why
                    return why
            self.results[key] = {n: self.agent_case(engine, binary, n) for n in self.cases()}
            for n, r in self.results[key].items():
                log(f"agent {engine:7} {n:20} {r['status']:8} bytes={r['bytes_downloaded']}/{r['bytes_total']} "
                    f"requests={r['requests']} handshake_errors={r['handshake_errors']} error={r['error']!r}")
        return self.results[key]

    def test_agent_https_peer_pull_rust(self):
        """Rust agent: the CA chain over a non-loopback IP (and DNS name)
        pulls the exact bytes; every bad chain fails closed at the TLS
        handshake: error status, nothing requested, nothing written."""
        results = self.agent_results("rust")
        for name, (_, _, _, good) in self.cases().items():
            r = results[name]
            with self.subTest(case=name):
                if good:
                    self.assertEqual((r["status"], r["error"]), ("complete", None))
                    self.assertEqual((r["bytes_downloaded"], r["bytes_total"]), (len(DATA), len(DATA)))
                    self.assertEqual(r["files"], {f"{name}.gguf": DIGEST})
                    self.assertTrue(r["in_catalog"])
                    self.assertEqual(r["requests"], [("GET", "/models/payload")])
                    self.assertEqual(r["handshake_errors"], [])
                else:
                    self.assertEqual(r["status"], "error")
                    self.assertTrue(r["error"])
                    self.assertEqual(r["bytes_downloaded"], 0)
                    self.assertEqual(r["files"], {})  # no target, no .partial
                    self.assertFalse(r["in_catalog"])
                    self.assertEqual(r["requests"], [])  # rejected before any HTTP
                    self.assertGreaterEqual(len(r["handshake_errors"]), 1)

    def test_agent_https_peer_pull_vs_v097(self):
        hem = self.agent_results("hemlock")
        if isinstance(hem, str):
            self.skipTest(f"v0.9.7 agent not run: {hem}")
        rust = self.agent_results("rust")

        def view(r):
            return {"ok": r["ok"], "status": r["status"], "bytes_downloaded": r["bytes_downloaded"],
                    "files": r["files"], "in_catalog": r["in_catalog"], "reached_http": bool(r["requests"])}
        for name, (_, _, _, good) in self.cases().items():
            a, b = view(rust[name]), view(hem[name])
            with self.subTest(case=name):
                if a == b:
                    log(f"compare agent {name}: same {json.dumps(a, sort_keys=True)}")
                    continue
                log(f"FINDING agent {name}: Rust {json.dumps(a, sort_keys=True)} vs v0.9.7 "
                    f"{json.dumps(b, sort_keys=True)}")
                # The only allowed difference: v0.9.7 refuses a pull Rust
                # completes (C14: the release fails every https pull at the
                # handshake). It must still fail closed.
                self.assertTrue(good and a["ok"] and not b["ok"], (name, a, b))
                self.assertEqual((b["status"], b["bytes_downloaded"], b["files"], b["in_catalog"],
                                  b["reached_http"]), ("error", 0, {}, False, False))
                log(f"FINDING agent {name}: v0.9.7 fails a valid https pull closed (known C14); Rust is the "
                    "more capable side, not the more permissive one")

    # --- CP ------------------------------------------------------------------

    def cp_case(self, engine, binary, name):
        transport, chain, bundle, _ = CASES[name]
        root = self.case_root(f"cp-{engine}-{name}")
        for sub in ("home", "data", "cwd"):
            (root / sub).mkdir()
        port = free_port()
        trust = str(self.pki.bundles[bundle])
        env = {"HOME": str(root / "home"), "PATH": "/usr/bin:/bin", "LANG": "C", "TMPDIR": str(root),
               "XDG_CONFIG_HOME": str(root / "home"), "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_CP_HOST": "127.0.0.1", "WITCHGRID_CP_PORT": str(port),
               "SSL_CERT_FILE": trust, "CURL_CA_BUNDLE": trust}
        agent = TlsServer(self.addr, self.contexts[chain])
        proc = launch([str(binary)], env, root / "cwd", root / "cp.log", self.hosts if transport == "dns" else None)
        node = f"b9-{name.replace('_', '-')}"
        try:
            def up():
                if proc.poll() is not None:
                    raise AssertionError(f"{engine} CP exited: {(root / 'cp.log').read_text()[-3000:]}")
                return call(port, "GET", "/healthz", timeout=2)[0] == 200
            deadline(up, what=f"{engine} CP /healthz")
            url = f"https://{self.host(transport)}:{agent.port}"
            reg = call(port, "POST", "/register", {"node_id": node, "hostname": f"{node}-host", "role": "worker",
                                                   "agent_url": url})
            services = call(port, "GET", "/services")
            caps = call(port, "GET", "/api/capabilities")
            stop_reply = call(port, "POST", "/services/stop", {"id": "s1", "node_id": node})
        finally:
            stop(proc)
            agent.close()
        requests, handshakes = agent.snapshot()
        return {"node": node, "register": reg[0], "services_status": services[0],
                "unreachable": services[1].get("x-witchgrid-unreachable"), "services": services[2],
                "caps_status": caps[0], "caps": caps[2], "stop_status": stop_reply[0], "stop": stop_reply[2],
                "requests": sorted(set(requests)), "handshake_errors": handshakes}

    def cp_results(self, engine):
        key = ("cp", engine)
        if key not in self.results:
            if engine == "rust":
                binary = RUST_CP
            else:
                binary, why = private_oracle("cp", self.run_dir)
                if binary is None:
                    self.results[key] = why
                    return why
            self.results[key] = {n: self.cp_case(engine, binary, n) for n in self.cases()}
            for n, r in self.results[key].items():
                log(f"cp    {engine:7} {n:20} services={r['services_status']} unreachable={r['unreachable']} "
                    f"caps={json.dumps(r['caps'])} stop={r['stop_status']} requests={r['requests']} "
                    f"handshake_errors={len(r['handshake_errors'])}")
        return self.results[key]

    def test_cp_https_agent_url_rust(self):
        """Rust CP: an https agent URL on a non-loopback IP (and DNS name)
        behind the CA chain is reachable for the fan-out, capabilities and
        stop; every bad chain leaves the agent unreachable and nothing
        reaches it."""
        results = self.cp_results("rust")
        for name, (_, _, _, good) in self.cases().items():
            r = results[name]
            with self.subTest(case=name):
                self.assertEqual(r["register"], 200)
                self.assertEqual(r["services_status"], 200)
                if good:
                    self.assertIsNone(r["unreachable"])
                    self.assertEqual(r["services"], [{"id": "s1", "profile": "chat", "alive": True, "port": 4444,
                                                      "node_id": r["node"]}])
                    self.assertEqual(r["caps"], {r["node"]: {"llama_server": {}}})
                    self.assertEqual((r["stop_status"], r["stop"]), (200, {"found": True}))
                    self.assertEqual(r["requests"], [("GET", "/capabilities"), ("GET", "/services"),
                                                     ("POST", "/services/stop")])
                    self.assertEqual(r["handshake_errors"], [])
                else:
                    self.assertEqual(r["unreachable"], r["node"])
                    self.assertEqual(r["services"], [])
                    self.assertEqual(r["caps"], {})
                    self.assertEqual(r["stop_status"] // 100, 5)
                    self.assertEqual(r["requests"], [])
                    self.assertGreaterEqual(len(r["handshake_errors"]), 1)

    def test_cp_https_agent_url_vs_v097(self):
        hem = self.cp_results("hemlock")
        if isinstance(hem, str):
            self.skipTest(f"v0.9.7 CP not run: {hem}")
        rust = self.cp_results("rust")

        def view(r):
            return {"register": r["register"], "services_status": r["services_status"],
                    "unreachable": r["unreachable"], "services": r["services"], "caps": r["caps"],
                    "gets_reached": [q for q in r["requests"] if q[0] == "GET"],
                    "stop_class": r["stop_status"] // 100}
        for name, (_, _, _, good) in self.cases().items():
            a, b = view(rust[name]), view(hem[name])
            with self.subTest(case=name):
                if a == b:
                    log(f"compare cp {name}: same {json.dumps(a, sort_keys=True)}")
                    continue
                log(f"FINDING cp {name}: Rust {json.dumps(a, sort_keys=True)} vs v0.9.7 {json.dumps(b, sort_keys=True)}")
                # Allowed: only the stop, only on a good chain, only Rust
                # succeeding (v0.9.7's libwebsockets POST never arrives: 502;
                # rust-cp/PARITY.md difference 3 / C26).
                self.assertTrue(good, (name, a, b))
                self.assertEqual({k: v for k, v in a.items() if k != "stop_class"},
                                 {k: v for k, v in b.items() if k != "stop_class"}, name)
                self.assertEqual((a["stop_class"], b["stop_class"]), (2, 5), name)
                self.assertNotIn(("POST", "/services/stop"), hem[name]["requests"])
                log(f"FINDING cp {name}: v0.9.7's stop never reaches the https agent (502, known C26); "
                    "the Rust CP delivers it")


def main():
    argv = list(sys.argv)
    if "--addr" in argv:
        i = argv.index("--addr")
        HttpsCaChain.ADDR_ARG = argv[i + 1]
        del argv[i:i + 2]
    try:
        unittest.main(argv=argv, verbosity=2)
    finally:
        for proc in list(LIVE):
            stop(proc)


if __name__ == "__main__":
    main()
