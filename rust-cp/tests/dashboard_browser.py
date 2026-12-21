#!/usr/bin/python3
"""Real-browser dashboard run: headless Chrome against the v0.9.7 CP and the
Rust CP, same fake agents, post-JavaScript DOM compared page by page.

Every dashboard page loads htmx 2.0.4 and alpinejs 3.14.3 from unpkg.com
(and Pico from cdn.jsdelivr.net). This suite never touches the network:
Chrome resolves only 127.0.0.1 (`--host-resolver-rules`, everything else
NOTFOUND); unpkg.com and cdn.jsdelivr.net are mapped to a loopback HTTPS
server with a throwaway self-signed certificate (openssl CLI, temp dir;
`--ignore-certificate-errors`) that serves the libraries from
WITCHGRID_DASHBOARD_VENDOR_DIR:

  <vendor>/htmx.org@2.0.4/dist/htmx.min.js           (unpkg.com/htmx.org@2.0.4)
  <vendor>/alpinejs@3.14.3/dist/cdn.min.js           (unpkg.com/alpinejs@3.14.3/dist/cdn.min.js)
  <vendor>/@picocss/pico@2/css/pico.min.css          (optional; empty CSS otherwise)

Each library file must contain its exact version string. Without the
variable the HTMX/Alpine comparison skips: neither version exists anywhere on the machine it
was written on (npm/bun/pnpm caches and node_modules searched), and nothing
is downloaded. `test_pages_without_the_cdn_libraries_match` always runs:
the stand-in answers 404, and the DOM after each page's own scripts and
dashboard.js is compared (no htmx, no polling).

Chrome (/usr/bin/google-chrome, `--headless=new`, private
`--user-data-dir`) is driven over CDP on `--remote-debugging-pipe` with the
standard library only. For every page: navigate, let HTMX load and poll
(the 3 s and 5 s fragments fire at least twice), then record the
normalized DOM (ports, the lab root, timestamps and `<n>s ago` ages;
htmx's transient classes dropped), the CP paths the page requested (set,
plus whether each polled fragment was requested more than once), every
request that left loopback (must be none) and JavaScript exceptions. The
two CPs must produce identical records.

Run (both oracles as for cp_parity.py; Linux only, loopback only):
  env -i HOME="$(mktemp -d)" PATH=/usr/bin:/bin LANG=C \\
    WITCHGRID_HEMLOCK_CP_ORACLE=... WITCHGRID_DASHBOARD_VENDOR_DIR=... \\
    /usr/bin/python3 -I rust-cp/tests/dashboard_browser.py
"""

import contextlib
import importlib.util
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

HERE = Path(__file__).resolve().parent


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


cpp = _load("cp_parity", HERE / "cp_parity.py")

VENDOR_ENV = "WITCHGRID_DASHBOARD_VENDOR_DIR"
CHROME = Path("/usr/bin/google-chrome")
# (host, path the pages request) → (file under the vendor dir, required
# version string, content type). Optional entries are served empty when
# absent.
VENDOR = {
    ("unpkg.com", "/htmx.org@2.0.4"): ("htmx.org@2.0.4/dist/htmx.min.js", "2.0.4", "application/javascript"),
    ("unpkg.com", "/alpinejs@3.14.3/dist/cdn.min.js"): ("alpinejs@3.14.3/dist/cdn.min.js", "3.14.3",
                                                        "application/javascript"),
}
OPTIONAL = {
    ("cdn.jsdelivr.net", "/npm/@picocss/pico@2/css/pico.min.css"): ("@picocss/pico@2/css/pico.min.css", "text/css"),
}
PAGES = ("/", "/catalog", "/transfers", "/profiles", "/bench", "/utilities", "/deploy", "/settings")
SETTLE_S = 11  # every page: two 5 s polls (and three 3 s polls) after load
POLLED_FAST = re.compile(r'hx-get="([^"]+)"[^>]*hx-trigger="load, every [35]s"')
HTMX_TRANSIENT = re.compile(r"\s*\bhtmx-(?:settling|swapping|added|request|indicator)\b")
DISPLAYED_TIME = re.compile(r"\b\d{1,2}:\d\d:\d\d(?:\s?[AP]M)?\b")


def vendor_dir():
    raw = os.environ.get(VENDOR_ENV, "")
    if not raw:
        return None
    root = Path(raw)
    if not root.is_absolute() or not root.is_dir():
        raise ValueError(f"{VENDOR_ENV} must be an absolute directory: {raw!r}")
    for (host, path), (name, version, _) in VENDOR.items():
        text = (root / name).read_text(errors="replace")
        if version not in text:
            raise ValueError(f"{root / name} (for https://{host}{path}) does not contain version {version}")
    return root


# ── loopback stand-in for unpkg.com / cdn.jsdelivr.net ────────────────────

class CdnHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        host = (self.headers.get("Host") or "").split(":")[0]
        path = self.path.split("?", 1)[0]
        server = self.server
        with server.lock:
            server.seen.append(f"{host}{path}")
        body, ctype = None, "text/plain"
        if server.vendor is None:
            pass  # no vendored libraries: every CDN request is a 404
        elif (host, path) in VENDOR:
            name, _, ctype = VENDOR[(host, path)]
            body = (server.vendor / name).read_bytes()
        elif (host, path) in OPTIONAL:
            name, ctype = OPTIONAL[(host, path)]
            file = server.vendor / name
            body = file.read_bytes() if file.is_file() else b""
        status = 200 if body is not None else 404
        body = body if body is not None else b"not vendored"
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.close_connection = True

    def log_message(self, *args):
        pass


class Cdn:
    def __init__(self, root, vendor):
        _, _, context = cpp.self_signed(root / "cdn-tls")
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), CdnHandler)
        self.server.daemon_threads = True
        self.server.lock = threading.Lock()
        self.server.seen = []
        self.server.vendor = vendor
        self.server.socket = context.wrap_socket(self.server.socket, server_side=True)
        self.port = self.server.server_port
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


# ── Chrome over CDP (--remote-debugging-pipe: NUL-separated JSON on fds 3/4) ──

class Chrome:
    def __init__(self, root, cdn_port):
        self.profile = root / "chrome-profile"
        self.profile.mkdir(mode=0o700)
        to_chrome_r, self.to_chrome = os.pipe()
        self.from_chrome, from_chrome_w = os.pipe()

        def fds():
            # os.pipe() ends are close-on-exec; only the dup2'd fds 3 and 4
            # reach Chrome. Park both high first so neither dup2 clobbers
            # the other.
            os.dup2(to_chrome_r, 200)
            os.dup2(from_chrome_w, 201)
            os.dup2(200, 3)
            os.dup2(201, 4)
        rules = (f"MAP unpkg.com 127.0.0.1:{cdn_port}, MAP cdn.jsdelivr.net 127.0.0.1:{cdn_port}, "
                 "MAP * ~NOTFOUND, EXCLUDE 127.0.0.1")
        args = [str(CHROME), "--headless=new", "--remote-debugging-pipe", f"--user-data-dir={self.profile}",
                f"--host-resolver-rules={rules}", "--ignore-certificate-errors", "--no-first-run",
                "--no-default-browser-check", "--disable-gpu", "--disable-extensions", "--disable-sync",
                "--disable-background-networking", "--disable-component-update", "--disable-default-apps",
                "--disable-domain-reliability", "--no-pings", "--metrics-recording-only", "--mute-audio",
                "--disable-features=OptimizationHints,MediaRouter,Translate,AutofillServerCommunication,"
                "DialMediaRouteProvider,NetworkTimeServiceQuerying", "about:blank"]
        env = {"HOME": str(root / "chrome-home"), "PATH": "/usr/bin:/bin", "LANG": "C", "TMPDIR": str(root),
               "XDG_CONFIG_HOME": str(root / "chrome-home"), "XDG_CACHE_HOME": str(root / "chrome-home")}
        (root / "chrome-home").mkdir(mode=0o700)
        self.log = (root / "chrome.log").open("wb")
        self.proc = subprocess.Popen(args, env=env, cwd=root, stdin=subprocess.DEVNULL, stdout=self.log,
                                     stderr=self.log, preexec_fn=fds, close_fds=False, start_new_session=True)
        os.close(to_chrome_r)
        os.close(from_chrome_w)
        self.next_id = 0
        self.replies = {}
        self.events = []
        self.cond = threading.Condition()
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        buffer = b""
        while True:
            try:
                chunk = os.read(self.from_chrome, 1 << 16)
            except OSError:
                chunk = b""
            if not chunk:
                with self.cond:
                    self.replies[None] = "closed"
                    self.cond.notify_all()
                return
            buffer += chunk
            while b"\0" in buffer:
                raw, buffer = buffer.split(b"\0", 1)
                message = json.loads(raw)
                with self.cond:
                    if "id" in message:
                        self.replies[message["id"]] = message
                    else:
                        self.events.append(message)
                    self.cond.notify_all()

    def send(self, method, params=None, session=None, *, timeout=30):
        with self.cond:
            self.next_id += 1
            ident = self.next_id
        message = {"id": ident, "method": method, "params": params or {}}
        if session:
            message["sessionId"] = session
        os.write(self.to_chrome, json.dumps(message).encode() + b"\0")
        expires = time.monotonic() + timeout
        with self.cond:
            while ident not in self.replies:
                if None in self.replies:
                    raise AssertionError(f"Chrome closed the pipe during {method}")
                left = expires - time.monotonic()
                if left <= 0:
                    raise AssertionError(f"CDP {method} timed out")
                self.cond.wait(left)
            reply = self.replies.pop(ident)
        if "error" in reply:
            raise AssertionError(f"CDP {method}: {reply['error']}")
        return reply.get("result", {})

    def drain(self, session):
        with self.cond:
            mine = [e for e in self.events if e.get("sessionId") == session]
            self.events = [e for e in self.events if e.get("sessionId") != session]
        return mine

    def visit(self, url, settle_s):
        """Open `url` in a fresh tab, wait `settle_s`, return (DOM, events)."""
        target = self.send("Target.createTarget", {"url": "about:blank"})["targetId"]
        session = self.send("Target.attachToTarget", {"targetId": target, "flatten": True})["sessionId"]
        try:
            for domain in ("Network", "Page", "Runtime"):
                self.send(f"{domain}.enable", session=session)
            self.send("Page.navigate", {"url": url}, session)
            time.sleep(settle_s)
            dom = self.send("Runtime.evaluate", {"expression": "document.documentElement.outerHTML",
                                                 "returnByValue": True}, session)["result"]["value"]
            return dom, self.drain(session)
        finally:
            self.send("Target.closeTarget", {"targetId": target})

    def close(self):
        with contextlib.suppress(AssertionError, OSError):
            self.send("Browser.close", timeout=5)
        with contextlib.suppress(subprocess.TimeoutExpired):
            self.proc.wait(timeout=10)
        # Chrome's helpers share its session; reap the whole group, then any
        # straggler still naming this run's private profile directory.
        with contextlib.suppress(ProcessLookupError):
            os.killpg(self.proc.pid, signal.SIGKILL)
        with contextlib.suppress(subprocess.TimeoutExpired):
            self.proc.wait(timeout=5)
        left = subprocess.run(["pgrep", "-f", f"--user-data-dir={self.profile}"], capture_output=True, text=True)
        for pid in left.stdout.split():
            with contextlib.suppress(ProcessLookupError):
                os.kill(int(pid), signal.SIGKILL)
        for fd in (self.to_chrome, self.from_chrome):
            with contextlib.suppress(OSError):
                os.close(fd)
        self.log.close()


# ── the comparison ────────────────────────────────────────────────────────

def normalize_dom(l, dom):
    text = dom.replace(str(l.root), "<root>")
    for port, name in sorted(l.names.items(), key=lambda kv: -len(str(kv[0]))):
        text = re.sub(rf"(?<!\d){port}(?!\d)", f"<port:{name}>", text)
    text = cpp.HTML_TIMESTAMP.sub("<ts>", text)
    text = cpp.AGE.sub("<age>", text)
    text = DISPLAYED_TIME.sub("<clock>", text)
    return HTMX_TRANSIENT.sub("", text)


def page_record(l, page, dom, events):
    requests = []
    for event in events:
        if event.get("method") == "Network.requestWillBeSent":
            requests.append(event["params"]["request"]["url"])
    cp_paths, outside = [], []
    for url in requests:
        parts = urlsplit(url)
        if parts.scheme in ("data", "about", "blob"):
            continue
        if parts.hostname == "127.0.0.1" and parts.port == l.port:
            cp_paths.append(parts.path + (f"?{parts.query}" if parts.query else ""))
        elif parts.hostname in ("unpkg.com", "cdn.jsdelivr.net"):
            continue  # mapped to the loopback stand-in
        else:
            outside.append(url)
    polled = sorted(set(POLLED_FAST.findall((cpp.CRATE.parent / cpp.ASSET_FILES[page]).read_text())))
    exceptions = [normalize_dom(l, json.dumps(e["params"]["exceptionDetails"].get("exception", {})
                                              .get("description", e["params"]["exceptionDetails"].get("text"))))
                  for e in events if e.get("method") == "Runtime.exceptionThrown"]
    return {
        "page": page,
        "dom": normalize_dom(l, dom),
        "cp_paths": sorted(set(cp_paths)),
        "fast_polls_repeated": {p: cp_paths.count(p) >= 2 for p in polled},
        "left_loopback": outside,
        "exceptions": exceptions,
    }


def browse(engine, vendor, settle_s=SETTLE_S):
    with cpp.lab(engine) as l:
        cdn = Cdn(l.root, vendor)
        chrome = None
        try:
            l.start(WITCHGRID_STALE_NODE_SECONDS="900")
            steps, fakes = cpp.dashboard_fleet(l)
            # dashboard_fleet ages `old` 200 s; keep it stale under this window.
            l.execute("update nodes set last_seen_at = datetime('now', '-100000 seconds') where node_id = 'old'")
            chrome = Chrome(l.root, cdn.port)
            records = []
            for page in PAGES:
                dom, events = chrome.visit(f"http://127.0.0.1:{l.port}{page}", settle_s)
                records.append(page_record(l, page, dom, events))
            with cdn.server.lock:
                records.append({"cdn_requests": sorted(set(cdn.server.seen))})
            records.append({"agent_paths": {f.name: sorted({r["path"] for r in f.log()}) for f in fakes}})
            return records
        finally:
            if chrome is not None:
                chrome.close()
            cdn.close()


class DashboardBrowser(unittest.TestCase):
    maxDiff = None

    def compare(self, records):
        for index, (rust, hemlock) in enumerate(zip(records["rust"], records["hemlock"])):
            if rust != hemlock:
                print(json.dumps({"step": index, "rust": rust, "hemlock": hemlock}, sort_keys=True), flush=True)
        for record in records["hemlock"] + records["rust"]:
            if "page" in record:
                self.assertEqual(record["left_loopback"], [], record["page"])
                self.assertIn("/assets/dashboard.js", record["cp_paths"], record["page"])
        self.assertEqual(records["rust"], records["hemlock"])

    def test_pages_without_the_cdn_libraries_match(self):
        """Runs without WITCHGRID_DASHBOARD_VENDOR_DIR: the loopback CDN
        stand-in answers 404, so htmx and Alpine never load and nothing
        polls; Chrome still runs each page's own script and dashboard.js.
        Evidence for the harness and the static pages, not for HTMX."""
        if not CHROME.is_file():
            self.skipTest(f"{CHROME} not installed")
        records = {engine: browse(engine, None, settle_s=4) for engine in cpp.ENGINES}
        self.compare(records)
        for record in records["hemlock"]:
            if "page" in record:
                self.assertNotIn("/ui/nodes", record["cp_paths"], "nothing polls without htmx")
        self.assertEqual(records["hemlock"][-2], {"cdn_requests": [
            "cdn.jsdelivr.net/npm/@picocss/pico@2/css/pico.min.css", "unpkg.com/alpinejs@3.14.3/dist/cdn.min.js",
            "unpkg.com/htmx.org@2.0.4"]})

    def test_pages_render_and_poll_the_same_on_both_cps(self):
        vendor = vendor_dir()
        if vendor is None:
            self.skipTest(f"{VENDOR_ENV} is not set: htmx 2.0.4 and alpinejs 3.14.3 (loaded from unpkg.com by "
                          "every dashboard page) are not on this machine (npm _cacache, bun and pnpm stores and "
                          "node_modules searched) and the suite does not download them")
        if not CHROME.is_file():
            self.skipTest(f"{CHROME} not installed")
        records = {engine: browse(engine, vendor) for engine in cpp.ENGINES}
        for record in records["hemlock"] + records["rust"]:
            if "page" in record:
                self.assertTrue(all(record["fast_polls_repeated"].values()), (record["page"],
                                                                              record["fast_polls_repeated"]))
        self.compare(records)


if __name__ == "__main__":
    unittest.main(verbosity=2)
