#!/usr/bin/python3
"""Real-browser dashboard run: headless Chrome against the v0.9.7 CP and the
Rust CP, same fake agents; page loads, every user action, the 30 s polls,
/events pushes and the real Pico stylesheet compared between the two.

Every dashboard page loads htmx 2.0.4 and alpinejs 3.14.3 from unpkg.com
and Pico 2 from cdn.jsdelivr.net. This suite never touches the network:
Chrome resolves only 127.0.0.1 (`--host-resolver-rules`, everything else
NOTFOUND); unpkg.com and cdn.jsdelivr.net are mapped to a loopback HTTPS
server with a throwaway self-signed certificate (openssl CLI, temp dir;
`--ignore-certificate-errors`) that serves the libraries from
WITCHGRID_DASHBOARD_VENDOR_DIR:

  <vendor>/htmx.org@2.0.4/dist/htmx.min.js       (unpkg.com/htmx.org@2.0.4)
  <vendor>/alpinejs@3.14.3/dist/cdn.min.js       (unpkg.com/alpinejs@3.14.3/dist/cdn.min.js)
  <vendor>/@picocss/pico@2/css/pico.min.css      (cdn.jsdelivr.net/npm/@picocss/pico@2/css/pico.min.css)

Each file must contain its exact version string (Pico: 2.1.1, the release
the pages' `@2` alias resolves to). Without the variable the browser tests
skip; the suite never downloads them. The verified files (sha256 of each,
cross-checked against the npm registry tarball) are listed in
rust-agent/PROGRESS.md under "vendored htmx/Alpine browser run".
`test_pages_without_the_cdn_libraries_match` always runs: the stand-in
answers 404, and the DOM after each page's own scripts and dashboard.js is
compared (no htmx, no polling). `SemanticDomSelfTest` (semantic_dom.py, the
comparator on hand-written documents, no browser) always runs too. `test_action_inventory_matches_the_pages`
always runs too (static).

Chrome (/usr/bin/google-chrome, `--headless=new`, private
`--user-data-dir`) is driven over CDP on `--remote-debugging-pipe` with the
standard library only. The tests:

- Page loads (`test_pages_render_and_poll_the_same_on_both_cps`): for every
  page, navigate, wait until HTMX has loaded and polled (the 3 s and 5 s
  fragments fire at least twice), then record the normalized DOM, the CP paths requested (set,
  plus whether each fast-polled fragment was requested more than once),
  every request that left loopback (must be none) and JavaScript
  exceptions.
- Actions (`test_every_dashboard_action_matches_on_both_cps`): both CPs
  run against the same stateful fake agents (`DashAgent`: spawn, stop,
  logs, settings, llama.cpp installs, kill, scan dirs, model delete and
  pull, transfers), healthy fake workloads and a fake `curl` that answers
  HuggingFace and hands loopback URLs to the real curl (the release's agent
  fan-out shells out to it). Each scenario in `SCENARIOS` loads its page and
  drives controls like a user: fill inputs and selects (input + change
  events), click (confirm() dialogs accepted over CDP
  Page.handleJavaScriptDialog, alerts recorded), press Escape, upload a
  file (DOM.setFileInputFiles), download (Browser.setDownloadBehavior). No
  route is called directly. Compared per scenario: the CP writes the page
  made (method, path, body, in order, also checked against
  `EXPECTED_WRITES`) and the set of CP reads; the requests each fake agent
  and workload received; dialogs; downloaded files; CP state afterwards
  (`STATE_PATHS` and the bench rows); the normalized DOM. The inventory
  (`PAGE_ACTIONS`, `FRAGMENT_ACTIONS`) is hard-coded and must equal a scan
  of dashboard/*.html and the release's fragment renderers (cp/dashboard.hml);
  an instrumentation script records which handler attributes actually
  received an event, and every inventoried action not in `EXCLUDED_ACTIONS`
  (with its asserted reason) must have been exercised, on both CPs. Every
  fetch() literal in the pages must have been requested.
- Polling (`test_thirty_second_polls_refresh_the_same_on_both_cps`): 34 s
  on /, /profiles, /deploy and /settings with a mid-page change only the
  30 s refresh can show; each `every 30s` fragment is requested exactly once
  after load, no /events frame arrives, the DOM changes (/settings polls
  nothing and stays as loaded).
- /events (`test_events_pushes_refresh_the_same_on_both_cps`): on every
  page, a node registers, a service fails, recovers, stops and recovers; each is
  exactly one `state` frame and raises the matching toast; the live panels
  are re-requested on Rust only (C91 #62: the release's
  htmx.trigger(panel, 'load') is a no-op under htmx 2.0.4).
- C91 (#61, #62; `c91_normalize`, applied by every comparison): Rust's
  live panels carry a `wg-refresh` trigger and are re-requested on pushes
  and after stop/toggle/kill/deploy, its node pickers offer only the nodes
  the CP accepts as targets (GET /ui/targets). Each asserted per engine,
  then taken out so the rest compares as before; the live panels in a DOM
  taken after pushes or actions are compared as of a refresh on both CPs
  (`c91_with_fresh_panels`).
- Pico (`test_real_pico_stylesheet_applies_on_both_cps`): the stylesheet
  answers 200 text/css and Pico-only custom properties are in effect.
- `EventsReconnect` (A15): on every page the CP is SIGKILLed while the
  page streams /events and restarted on the same port and DB; the page's
  EventSource retries and reopens, pushes, toasts and polls resume.
- `EventsLifecycle` (C94, Rust only: v0.9.7 keeps its stream open until
  the browser tears the page down): with the back/forward cache on, the
  page closes its /events EventSource on pagehide (the page's own record
  and CDP: the request ends), the next page opens exactly one, and after
  history.back() restores the first page from the cache it has exactly
  one open stream again and raises no toast for the state it missed.
- `ActionErrors` (A14 part 2): UI actions whose agent, workload, node or
  input fails; writes with their statuses, agent requests, dialogs, state
  and DOM compared.
- `ProtectedReads` (A14 part 3): read-auth on, every page and a few actions
  without and with a bearer (Network.setExtraHTTPHeaders).
- `PackagedBinary` (A14 part 4): the release Rust CP copied alone into a
  temp dir (WITCHGRID_RUST_CP_RELEASE_BIN, set by scripts/ci-oracle.sh).
- `FirefoxPages` (A14 part 1): the 8 pages in headless Firefox
  (/usr/bin/firefox) over WebDriver BiDi, through a loopback-only proxy
  (see the Firefox section below); fails, not skips, without Firefox.

The comparison is SEMANTIC (feature parity with v0.9.7, Nina 2026-12-22),
done by rust-cp/tests/semantic_dom.py on top of rust-agent/tests/
semantic_http.py; see their docstrings for the full rules. In short:

- DOMs (every page capture, action/poll/push DOM, packaged /ui/* fragment)
  are parsed into trees: tags, structure and sibling order, every attribute
  by name and value (order ignored, class as a token set: ids, classes,
  hx-*, x-*, @-handlers, onclick, href, action, method, name, value,
  disabled, ...), the live form state (DOM_SNAPSHOT: data-wg-value /
  data-wg-checked) and visible text with whitespace collapsed.
  Whitespace-only text, comments and htmx's transient classes are dropped.
- Masked, by named narrow patterns, in DOM text/attributes and other
  strings: the lab root, CP/fake/workload ports (to their names), SQLite
  `YYYY-MM-DD HH:MM:SS` timestamps, `<n>s ago` ages, displayed clock times
  (all tests); in action DOMs also bench run ids (random), the bench table's
  `<code>N ms</code>` cells and testPrompt's measured `ms wall`; in
  ActionErrors dialogs the transport detail after `agent unreachable: `
  (rust-cp/PARITY.md difference 6, as cp_parity.py normalizes it). PIDs are
  not masked: every PID a page shows comes from a fake, deterministically.
- Everything else in a record is compared as JSON (same keys, same types,
  equal values; error text compared). CP requests a page made are a set of
  `METHOD path?query` (query parameters sorted); CP writes keep their order
  (the user's); agent requests are a multiset (concurrent fan-out); workload
  requests are parsed HTTP (method, target, headers without Date/
  Content-Length/framing, JSON body), in order. Except the testPrompt
  completion's headers (C77 #43, c77_split_workload_headers): pinned per
  engine, v0.9.7's fixed head exactly, Rust's forwarded browser head by
  name (values exact unless volatile) and without hop-by-hop or
  credential fields.
- HTTP statuses in records are compared by class (2xx/4xx/5xx: the pages
  branch on r.ok), exactly for 401 (read-auth); the per-engine pins
  (ERROR_STATUSES, PACKAGED_FRAGMENT_STATUS, ProtectedReads' [200]/[401])
  stay exact on each engine. A code a page prints is compared as its text.
- Content-integrity checks stay exact: PackagedBinary's served pages and
  assets (SHA-256, equal to the repo files and to v0.9.7, or for the pages
  C91 changed to the pinned release digests) and the vendored
  libraries' pinned SHA-256s (scripts/ci-oracle.sh).
- Not compared, because they repeat on timers whatever the CP does: GET
  /events, each page's 3 s/5 s polls and the catalog browser's 15 s reload
  (CP reads), GET /services and GET /models/transfers (agent reads by the
  /events producer and those polls).

A difference fails with one line per differing field: the path into the
record (and into the DOM tree, e.g. `0.dom > html > body > main >
section[3] > ... > button.row-action[1]`) and both values.

Waits are conditions where one exists (PageReady + NetworkQuiet: load
event, first /events frame or its non-200 answer, the fast polls seen
twice, then no CP request in flight); the remaining sleeps time behavior
(the 30 s poll window, "> two 2 s /events ticks" after an action or a
change, the CP's down time in EventsReconnect, UI step pauses).

Run (both oracles as for cp_parity.py; Linux only, loopback only):
  env -i HOME="$(mktemp -d)" PATH=/usr/bin:/bin LANG=C \\
    WITCHGRID_HEMLOCK_CP_ORACLE=... WITCHGRID_DASHBOARD_VENDOR_DIR=... \\
    /usr/bin/python3 -I rust-cp/tests/dashboard_browser.py
"""

import base64
import contextlib
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import signal
import socket
import subprocess
import sys
import threading
import time
import unittest
from html.parser import HTMLParser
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
# The DOM normalizer / record comparator (and its browser-free self-tests,
# imported below so every run of this suite runs them too).
sdom = _load("semantic_dom", HERE / "semantic_dom.py")
SemanticDomSelfTest = sdom.SemanticDomSelfTest

VENDOR_ENV = "WITCHGRID_DASHBOARD_VENDOR_DIR"
CHROME = Path("/usr/bin/google-chrome")
# (host, path the pages request) → (file under the vendor dir, required
# version string, content type). Optional entries are served empty when
# absent.
VENDOR = {
    ("unpkg.com", "/htmx.org@2.0.4"): ("htmx.org@2.0.4/dist/htmx.min.js", "2.0.4", "application/javascript"),
    ("unpkg.com", "/alpinejs@3.14.3/dist/cdn.min.js"): ("alpinejs@3.14.3/dist/cdn.min.js", "3.14.3",
                                                        "application/javascript"),
    # Every page links the major-version alias @2; the vendored file must be
    # the 2.1.1 release it resolved to.
    ("cdn.jsdelivr.net", "/npm/@picocss/pico@2/css/pico.min.css"): ("@picocss/pico@2/css/pico.min.css", "2.1.1",
                                                                    "text/css"),
}
PICO_HREF = "https://cdn.jsdelivr.net/npm/@picocss/pico@2/css/pico.min.css"
PAGES = ("/", "/catalog", "/transfers", "/profiles", "/bench", "/utilities", "/deploy", "/settings")
# A page visit waits for conditions, not a fixed time (PageReady): the load
# event, the first /events `state` frame (or its non-200 answer), and with
# the CDN libraries each 3 s/5 s fragment requested twice; then NetworkQuiet.
PAGE_READY_LIMIT_S = 45
# A DOM is captured only once no CP request the page sent is in flight (the
# /events EventSource excepted: it never ends) and none has started or ended
# for QUIET_S (NetworkQuiet, used by Tab.dom() and both browsers' visit()).
# Fixed settles alone are not enough: a page's own fetches (e.g.
# settingsPage().refresh() awaits /api/settings, then /api/config) can still
# be in flight on a loaded runner, and the DOM then shows the not-yet-loaded
# placeholders on one CP only. QUIET_S covers the gap between two chained
# fetches and Alpine/htmx rendering the last response; past QUIET_LIMIT_S
# the capture fails, naming what is still pending.
QUIET_S = 0.5
QUIET_LIMIT_S = 30


class NetworkQuiet:
    """In-flight CP requests of one page, fed from its browser's events.

    A document replaced by a navigation (Chrome: its loaderId, retired when
    the main frame commits the next one, Page.frameNavigated) no longer
    reaches the DOM, so its requests stop counting at that commit, and any
    it still sends later are not counted. Chrome reports no loadingFinished
    or loadingFailed for an XHR the old document sent while the navigation
    was under way and that the commit then aborted: a 5 s /ui/transfers
    poll on /catalog that fires as the next scenario navigates (its
    requestWillBeSent 0.1 ms after the Document's, before the commit) would
    otherwise stay "in flight" for good (C93)."""

    def __init__(self, port):
        self.port, self.inflight, self.last = port, {}, time.monotonic()
        self.loader, self.retired = None, set()

    def started(self, ident, url, *, document=False, loader=None):
        if document:
            # A navigation or reload: what the previous document still had
            # in flight no longer reaches the DOM.
            self.inflight.clear()
        elif loader is not None and loader in self.retired:
            return
        parts = urlsplit(url)
        if parts.hostname == "127.0.0.1" and parts.port == self.port and parts.path != "/events":
            self.last = time.monotonic()
            # (url, first start, loader): a redirect reuses the id, keeping its age.
            self.inflight[ident] = (url, self.inflight.get(ident, (url, self.last))[1], loader)

    def ended(self, ident):
        if self.inflight.pop(ident, None) is not None:
            self.last = time.monotonic()

    def committed(self, loader):
        """The main frame now shows the document `loader` loaded: the one
        it replaced is retired, with whatever it still had in flight."""
        if self.loader is not None and loader != self.loader:
            self.retired.add(self.loader)
        self.loader = loader
        stale = [i for i, (_, _, owner) in self.inflight.items() if owner is not None and owner in self.retired]
        for ident in stale:
            del self.inflight[ident]
        if stale:
            self.last = time.monotonic()

    def feed_cdp(self, events):
        for event in events:
            method, params = event.get("method"), event.get("params", {})
            if method == "Network.requestWillBeSent" and params.get("type") != "EventSource":
                self.started(params["requestId"], params["request"]["url"], document=params.get("type") == "Document",
                             loader=params.get("loaderId"))
            elif method in ("Network.loadingFinished", "Network.loadingFailed"):
                self.ended(params.get("requestId"))
            elif method == "Page.frameNavigated" and not params.get("frame", {}).get("parentId"):
                self.committed(params["frame"].get("loaderId"))

    def feed_bidi(self, events):
        for event in events:
            params = event.get("params", {})
            if event.get("method") == "network.beforeRequestSent":
                self.started(params["request"]["request"], params["request"]["url"])
            elif event.get("method") in ("network.responseCompleted", "network.fetchError"):
                self.ended(params["request"]["request"])

    def wait(self, pull, limit=QUIET_LIMIT_S):
        """Call `pull` (which feeds this tracker) until the page is quiet."""
        expires = time.monotonic() + limit
        while True:
            pull()
            now = time.monotonic()
            if not self.inflight and now - self.last >= QUIET_S:
                return
            if now > expires:
                pending = sorted(f"{url} ({now - since:.1f} s)" for url, since, _ in self.inflight.values())
                raise AssertionError(f"CP requests still in flight {limit} s on: {pending}")
            time.sleep(0.05)


class PageReady:
    """Whether a freshly navigated page is ready to be recorded, from its
    CDP events: the load event fired; dashboard.js's /events EventSource
    got its first `state` frame, a non-200 answer (read-auth: 401) or
    failed; and each fragment in `polled` was requested at least twice.
    Replaces the fixed settles (11 s, 3-6 s) the byte comparison used;
    NetworkQuiet then waits for whatever the page still has in flight.
    `loader` (Page.navigate's loaderId) leaves the previous document's
    late requests out."""

    def __init__(self, port, polled=(), loader=None):
        self.port, self.loader = port, loader
        self.counts = {path: 0 for path in polled}
        self.loaded, self.source, self.streamed = False, None, False

    def feed_cdp(self, events):
        for event in events:
            method, params = event.get("method"), event.get("params", {})
            if method == "Page.loadEventFired":
                self.loaded = True
            elif method == "Network.requestWillBeSent":
                if self.loader is not None and params.get("loaderId") not in (None, self.loader):
                    continue
                parts = urlsplit(params["request"]["url"])
                if parts.hostname != "127.0.0.1" or parts.port != self.port:
                    continue
                if parts.path == "/events" and params.get("type") == "EventSource":
                    self.source = params["requestId"]
                elif parts.path in self.counts:
                    self.counts[parts.path] += 1
            elif self.source is not None and params.get("requestId") == self.source:
                if method == "Network.eventSourceMessageReceived" and params.get("eventName") == "state":
                    self.streamed = True
                elif method == "Network.responseReceived" and params["response"]["status"] != 200:
                    self.streamed = True
                elif method == "Network.loadingFailed":
                    self.streamed = True

    def ready(self):
        return self.loaded and self.streamed and all(n >= 2 for n in self.counts.values())

    def missing(self):
        return {"load": self.loaded, "events": self.streamed, "polls": dict(self.counts)}

    def wait(self, pull, limit=PAGE_READY_LIMIT_S):
        expires = time.monotonic() + limit
        while True:
            pull()
            if self.ready():
                return
            if time.monotonic() > expires:
                raise AssertionError(f"page not ready after {limit} s: {self.missing()}")
            time.sleep(0.05)


POLLED_FAST = re.compile(r'hx-get="([^"]+)"[^>]*hx-trigger="load, every [35]s"')
# The DOM as recorded: outerHTML of a deep clone carrying the live form
# state outerHTML leaves out (an Alpine x-model sets .value / .checked, not
# the attribute): data-wg-value on inputs (not file inputs), selects and
# textareas, data-wg-checked on checkboxes and radios. The copy lives in an
# inert document (createHTMLDocument: no browsing context), so its <img>,
# <link> and <script> fetch nothing; a clone inside the live document
# would reload /assets/logo.svg and show up as a page request.
DOM_SNAPSHOT = r"""(() => {
  const src = document.documentElement;
  const dst = document.implementation.createHTMLDocument('').importNode(src, true);
  const live = src.querySelectorAll('input, select, textarea'), copy = dst.querySelectorAll('input, select, textarea');
  live.forEach((el, i) => {
    const c = copy[i];
    if (!c) return;
    if (el.type === 'checkbox' || el.type === 'radio') c.setAttribute('data-wg-checked', String(el.checked));
    else if (el.type !== 'file') c.setAttribute('data-wg-value', el.value);
  });
  return dst.outerHTML;
})()"""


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
    def __init__(self, root, cdn_port, *, bfcache=False):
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
                # BackForwardCache (both CPs alike): a page left for the next one
                # stays alive in the back/forward cache with its EventSource
                # open. With the bearer every /events streams (anonymous ones
                # are 401 and close), so after six page visits in one tab the
                # cached pages' streams fill Chrome's six HTTP/1.1 connections
                # per host and the next page's reads are sent but never go out
                # (ProtectedReads, bearer /utilities). Each visit must start
                # with only its own stream open. EventsLifecycle (C94) turns the
                # cache back on (bfcache=True) to test the page leaving and
                # coming back from it.
                "--disable-features=OptimizationHints,MediaRouter,Translate,AutofillServerCommunication,"
                "DialMediaRouteProvider,NetworkTimeServiceQuerying" + ("" if bfcache else ",BackForwardCache"),
                "about:blank"]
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
        # session → [{type, message}] of every JavaScript dialog opened there.
        # Each one is accepted (confirm → OK) by the reader thread as it opens.
        self.dialogs = {}
        self.cond = threading.Condition()
        self.write_lock = threading.Lock()
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def post(self, method, params=None, session=None):
        """Send without waiting for the reply (the reply is still recorded)."""
        with self.cond:
            self.next_id += 1
            ident = self.next_id
        message = {"id": ident, "method": method, "params": params or {}}
        if session:
            message["sessionId"] = session
        with self.write_lock:
            os.write(self.to_chrome, json.dumps(message).encode() + b"\0")
        return ident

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
                dialog = message.get("method") == "Page.javascriptDialogOpening"
                with self.cond:
                    if "id" in message:
                        self.replies[message["id"]] = message
                    else:
                        self.events.append(message)
                    if dialog:
                        self.dialogs.setdefault(message.get("sessionId"), []).append(
                            {"type": message["params"]["type"], "message": message["params"]["message"]})
                    self.cond.notify_all()
                if dialog:
                    self.post("Page.handleJavaScriptDialog", {"accept": True}, message.get("sessionId"))

    def send(self, method, params=None, session=None, *, timeout=30):
        ident = self.post(method, params, session)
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

    def visit(self, url, polled=()):
        """Open `url` in a fresh tab, wait until it is ready (PageReady with
        `polled`, then NetworkQuiet), return (DOM, events)."""
        target = self.send("Target.createTarget", {"url": "about:blank"})["targetId"]
        session = self.send("Target.attachToTarget", {"targetId": target, "flatten": True})["sessionId"]
        try:
            for domain in ("Network", "Page", "Runtime"):
                self.send(f"{domain}.enable", session=session)
            events, net = [], NetworkQuiet(urlsplit(url).port)

            def pull():
                new = self.drain(session)
                net.feed_cdp(new)
                ready.feed_cdp(new)
                events.extend(new)
            loader = self.send("Page.navigate", {"url": url}, session).get("loaderId")
            ready = PageReady(urlsplit(url).port, polled, loader)
            ready.wait(pull)
            net.wait(pull)
            dom = self.send("Runtime.evaluate", {"expression": DOM_SNAPSHOT,
                                                 "returnByValue": True}, session)["result"]["value"]
            return dom, events + self.drain(session)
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

# Run-specific values masked in every capture (each a named, narrow
# pattern; semantic_dom.py): the lab root, the run's ports by name, SQLite
# timestamps, "<n>s ago" ages and displayed clock times. Nothing else.
def masks(l):
    return sdom.lab_masks(l.root, l.names) + list(sdom.TIME_MASKS) + [cp_version_mask(l)]


# Where the dashboard shows the CP's own version (C30 reversed, issue #72):
# #wg-version ("v" + /healthz version), #wg-footer-info ("witchgrid v" +
# /api/config version) and the settings page's cfg.version cell.
CP_VERSION_SLOTS = ("wg-version", "wg-footer-info")


# A dotted version token in those slots, after "v" or a space ("v0.1.0",
# "witchgrid v0.9.7"), not a piece of an address such as 127.0.0.1 (whose
# pieces touch a dot or a digit).
VERSION_TOKEN = re.compile(r"(?<![\d.])\d+\.\d+\.\d+(?:[-+][\w.]+)?(?![\w.])")


def cp_version_mask(l):
    """In exactly those three slots, each version shown is asserted to be
    that engine's own (cp_parity Lab.own_version: "0.9.7" on the release,
    the rust-cp crate version on Rust) and only then masked; text elsewhere
    (an agent's 0.9.7 label, ...) is untouched."""
    return sdom.Mask("cp-version", VERSION_TOKEN,
                     lambda m: l.own_version(m.group(0), "the dashboard's version slots"),
                     lambda tag, attrs: attrs.get("id") in CP_VERSION_SLOTS
                     or attrs.get("x-text") == "cfg.version || '—'")


def mask_text(l, text):
    """A string outside the DOM (exception text, dialog message, raw
    workload request) with the same masks."""
    return sdom.mask_text(text, masks(l))


def dom_tree(l, dom, extra=()):
    """The captured DOM as a semantic_dom tree (see its docstring)."""
    return sdom.parse_dom(dom, masks(l) + list(extra))


def polled_fast(page):
    return sorted(set(POLLED_FAST.findall((cpp.CRATE.parent / cpp.ASSET_FILES[page]).read_text())))


def page_record(l, page, dom, events):
    requests = []
    for event in events:
        if event.get("method") == "Network.requestWillBeSent":
            requests.append((event["params"]["request"].get("method", "GET"), event["params"]["request"]["url"]))
    cp_paths, cp_requests, outside = [], set(), []
    for method, url in requests:
        parts = urlsplit(url)
        if parts.scheme in ("data", "about", "blob"):
            continue
        if parts.hostname == "127.0.0.1" and parts.port == l.port:
            cp_paths.append(parts.path)
            cp_requests.add(f"{method} {sdom.request_target(parts.path, parts.query)}")
        elif parts.hostname in ("unpkg.com", "cdn.jsdelivr.net"):
            continue  # mapped to the loopback stand-in
        else:
            outside.append(url)
    exceptions = [mask_text(l, str(e["params"]["exceptionDetails"].get("exception", {})
                                   .get("description", e["params"]["exceptionDetails"].get("text"))))
                  for e in events if e.get("method") == "Runtime.exceptionThrown"]
    return {
        "page": page,
        "dom": dom_tree(l, dom),
        # The CP requests the page made, as a set of "METHOD path?query":
        # how often and in which order the polls and fetches interleave is
        # timing; whether each poll repeats is fast_polls_repeated.
        "cp_paths": sorted(cp_requests),
        "fast_polls_repeated": {p: cp_paths.count(p) >= 2 for p in polled_fast(page)},
        "left_loopback": outside,
        "exceptions": exceptions,
    }


def browse(engine, vendor, *, packaged=None):
    with cpp.lab(engine) as l:
        cdn = Cdn(l.root, vendor)
        chrome = None
        try:
            preface = []
            if packaged is not None:
                preface = packaged(l)
            l.start(WITCHGRID_STALE_NODE_SECONDS="900")
            steps, fakes = cpp.dashboard_fleet(l)
            if packaged is not None:
                preface += served_dashboard(l)
            # dashboard_fleet ages `old` 200 s; keep it stale under this window.
            l.execute("update nodes set last_seen_at = datetime('now', '-100000 seconds') where node_id = 'old'")
            chrome = Chrome(l.root, cdn.port)
            records = list(preface)
            for page in PAGES:
                # Without the CDN libraries nothing polls: wait for load and
                # the first /events frame only.
                dom, events = chrome.visit(f"http://127.0.0.1:{l.port}{page}",
                                           polled_fast(page) if vendor is not None else ())
                records.append(page_record(l, page, dom, events))
            with cdn.server.lock:
                records.append({"cdn_requests": sorted(set(cdn.server.seen))})
            records.append({"agent_paths": {f.name: sorted({r["path"] for r in f.log()}) for f in fakes}})
            return records
        finally:
            if chrome is not None:
                chrome.close()
            cdn.close()


# ── the packaged binary, no source tree (A14 part 4) ──────────────────────

RELEASE_BIN_ENV = "WITCHGRID_RUST_CP_RELEASE_BIN"
PACKAGED_NAME = "witchgrid-cp"


def release_binary():
    """The `cargo build --release --locked` Rust CP (scripts/ci-oracle.sh
    builds it and sets WITCHGRID_RUST_CP_RELEASE_BIN), or None."""
    raw = os.environ.get(RELEASE_BIN_ENV, "")
    if not raw:
        return None
    path = Path(raw)
    if not path.is_absolute() or not path.is_file():
        raise ValueError(f"{RELEASE_BIN_ENV} must be an absolute path to the release binary: {raw!r}")
    return path


def install_alone(release):
    """Copy this lab's CP binary, alone, into a fresh directory outside the
    repo and run it from there with an empty cwd elsewhere: no dashboard/,
    no assets/, no source tree within reach. The Rust CP copied is the
    release build; the v0.9.7 oracle is the verified release asset."""
    def hook(l):
        source = release if l.engine == "rust" else l.binary
        pkg = l.root / "pkg"
        pkg.mkdir(mode=0o700)
        binary = pkg / PACKAGED_NAME
        binary.write_bytes(source.read_bytes())
        binary.chmod(0o500)
        l.binary = binary
        repo = cpp.CRATE.parent.resolve()
        cwd = (l.root / "cwd").resolve()
        return [{"packaged": {
            "binary_dir": sorted(p.name for p in pkg.iterdir()),
            "cwd_entries": sorted(p.name for p in cwd.iterdir()),
            "outside_repo": all(repo not in d.parents and d != repo for d in (pkg.resolve(), cwd)),
            "same_bytes_as_built": binary.read_bytes() == source.read_bytes()}}]
    return hook


# Fragments a CP answers with something other than 200 for dashboard_fleet.
# None: its listings are well formed (the stale node's, fetched here under the
# 900 s window, carries a model_path; an entry without one is a release 500,
# fixed in Rust, C57, covered by cp_parity.py UiFragments).
PACKAGED_FRAGMENT_STATUS = {}


def served_dashboard(l):
    """Every page and asset (status, headers, length, SHA-256: a content-
    integrity check, the served bytes must be the repo files) and every
    `/ui/*` fragment (its HTML as a semantic_dom tree) the running CP
    serves."""
    out = []
    for path in cpp.PAGES:
        step = cpp.page_step(l, "GET", path)
        file = cpp.CRATE.parent / cpp.ASSET_FILES[path]
        step["matches_repo_file"] = step["sha256"] == hashlib.sha256(file.read_bytes()).hexdigest()
        out.append(step)
    for path in cpp.FRAGMENTS:
        step = cpp.html_step(l, path)
        step["body"] = dom_tree(l, step["body"])
        out.append(step)
    return out


# ── the action inventory ──────────────────────────────────────────────────
#
# Every event handler the dashboard pages carry, keyed as
# (file, enclosing x-data, tag, attribute, handler, x-model). The enclosing
# x-data is the element's own x-data if it has one, else the nearest
# ancestor's; x-model only tells the two deploy selects that share
# `@change="refreshPreview()"` apart. `scan_page_handlers` rebuilds this from
# dashboard/*.html; the two must be equal, so a new handler fails the suite
# until it is listed here and driven by a scenario below.
PAGE_ACTIONS = {
    "bench.html": [
        ("benchPage()", "form", "@submit.prevent", "run()", None),
        ("testPrompt()", "form", "@submit.prevent", "send()", None),
        ("themeToggle()", "button", "@click", "toggle()", None),
    ],
    "catalog.html": [
        ("catalogBrowser()", "button", "@click", "askDelete(m.alias, on.node_id, on.path)", None),
        ("catalogBrowser()", "button", "@click", "cancelDelete()", None),
        ("catalogBrowser()", "button", "@click", "confirmDelete()", None),
        ("catalogBrowser()", "button", "@click", "distribute(m)", None),
        ("catalogBrowser()", "button", "@click", "findQuants(m)", None),
        ("catalogBrowser()", "button", "@click", "saveScanDirs()", None),
        ("catalogBrowser()", "button", "@click", "spawnModel(m)", None),
        ("catalogBrowser()", "details", "@toggle", "$event.target.open && loadModelCard(m)", None),
        ("catalogBrowser()", "div", "@click.self", "cancelDelete()", None),
        ("catalogBrowser()", "select", "@change", "loadScanDirs()", "sd.node"),
        ("hfPull()", "button", "@click", "discover()", None),
        ("hfPull()", "button", "@click", "loadFiles(r.id)", None),
        ("hfPull()", "button", "@click", "pull(f)", None),
        ("hfPull()", "form", "@submit.prevent", "search()", None),
        ("themeToggle()", "button", "@click", "toggle()", None),
        ("{ tab: 'catalog' }", "button", "@click", "tab='catalog'", None),
        ("{ tab: 'catalog' }", "button", "@click", "tab='hf'", None),
        ("{ tab: 'catalog' }", "button", "@click", "tab='missing'", None),
        ("{ tab: 'catalog' }", "button", "@click", "tab='transfers'", None),
        ("{ tab: 'catalog' }", "div", "@wg-find-quants.window", "tab='hf'", None),
    ],
    "deploy.html": [
        ("deployFlow()", "button", "@click", "spawn()", None),
        ("deployFlow()", "select", "@change", "onAliasChange()", "alias"),
        ("deployFlow()", "select", "@change", "onNodeChange()", "node"),
        ("deployFlow()", "select", "@change", "refreshPreview()", "device"),
        ("deployFlow()", "select", "@change", "refreshPreview()", "profile"),
        ("themeToggle()", "button", "@click", "toggle()", None),
    ],
    "index.html": [
        ("connectModal()", "button", "@click", "close()", None),
        ("connectModal()", "button", "@click", "copyText(b.code, $event.target)", None),
        ("connectModal()", "div", "@click.self", "close()", None),
        ("connectModal()", "div", "@keydown.escape.window", "close()", None),
        ("healthBanner()", "button", "@click", "logs(d)", None),
        ("healthBanner()", "button", "@click", "stop(d)", None),
        ("nodeEditor()", "button", "@click", "activate(inst.tag)", None),
        ("nodeEditor()", "button", "@click", "cancel()", None),
        ("nodeEditor()", "button", "@click", "installNew()", None),
        ("nodeEditor()", "button", "@click", "save()", None),
        ("nodeEditor()", "div", "@click.self", "cancel()", None),
        ("serviceLogModal()", "button", "@click", "close()", None),
        ("serviceLogModal()", "button", "@click", "refresh()", None),
        ("serviceLogModal()", "div", "@click.self", "close()", None),
        ("spawnForm()", "form", "@submit.prevent", "submit()", None),
        ("spawnForm()", "select", "@change", "onProfileChange()", "profileName"),
        ("themeToggle()", "button", "@click", "toggle()", None),
    ],
    "profiles.html": [
        ("aliasEditor()", "button", "@click", "remove(a.alias_name)", None),
        ("aliasEditor()", "form", "@submit.prevent", "add()", None),
        ("profileEditor()", "a", "@click.prevent", "useRawPath = false; default_model = ''", None),
        ("profileEditor()", "a", "@click.prevent", "useRawPath = true", None),
        ("profileEditor()", "button", "@click", "addIntent()", None),
        ("profileEditor()", "button", "@click", "cancel()", None),
        ("profileEditor()", "button", "@click", "removeIntent(i)", None),
        ("profileEditor()", "button", "@click", "save()", None),
        ("profileEditor()", "button", "@click", "toggleQuick(t)", None),
        ("profileEditor()", "button", "onclick", "newProfile()", None),
        ("profileEditor()", "button", "onclick", "newProfileWizard()", None),
        ("profileEditor()", "div", "@click.self", "cancel()", None),
        ("profileEditor()", "select", "@change", "onIntentKeyChange(i, $event.target.value)", None),
        ("profileWizard()", "a", "@click.prevent", "useRaw=!useRaw", None),
        ("profileWizard()", "button", "@click", "back()", None),
        ("profileWizard()", "button", "@click", "cancel()", None),
        ("profileWizard()", "button", "@click", "create()", None),
        ("profileWizard()", "button", "@click", "next()", None),
        ("profileWizard()", "button", "@click", "openAdvanced()", None),
        ("profileWizard()", "button", "@click", "pickUseCase(uc)", None),
        ("profileWizard()", "div", "@click.self", "cancel()", None),
        ("themeToggle()", "button", "@click", "toggle()", None),
    ],
    "settings.html": [
        ("settingsPage()", "button", "@click", "exportConfig()", None),
        ("settingsPage()", "form", "@submit.prevent", "save()", None),
        ("settingsPage()", "form", "@submit.prevent", "saveTrusted()", None),
        ("settingsPage()", "input", "@change", "importConfig($event)", None),
        ("themeToggle()", "button", "@click", "toggle()", None),
    ],
    "transfers.html": [
        ("themeToggle()", "button", "@click", "toggle()", None),
    ],
}
# `onclick` handlers inside the `/ui/*` fragments the CP renders, keyed as
# (fragment, function). `scan_fragment_handlers` rebuilds this from the
# release's renderers (cp/dashboard.hml, unchanged since v0.9.7). The two
# inline copy controls are keyed by their select-id prefix.
FRAGMENT_ACTIONS = {
    ("/ui/nodes", "toggleAutoRestart"), ("/ui/nodes", "editNode"), ("/ui/nodes", "showConnect"),
    ("/ui/nodes", "showServiceLog"), ("/ui/nodes", "stopService"), ("/ui/nodes", "adoptUnmanaged"),
    ("/ui/nodes", "killUnmanaged"), ("/ui/services", "showServiceLog"), ("/ui/services", "stopService"),
    ("/ui/profiles", "editProfile"), ("/ui/profiles", "deleteProfile"), ("/ui/catalog", "distribute:tgt"),
    ("/ui/missing", "distribute:miss"),
}
# Handlers the suite does not drive, with the reason; each reason is
# asserted (`test_action_inventory_matches_the_pages`).
EXCLUDED_ACTIONS = {
    ("/ui/catalog", "distribute:tgt"): "rendered only by GET /ui/catalog, which no dashboard page loads "
                                       "(no hx-get=\"/ui/catalog\" in dashboard/*.html); the catalog page uses "
                                       "its own Alpine catalogBrowser() copy control instead",
}
EVENT_ATTR = re.compile(r"^(@|x-on:|on(click|change|submit|input|toggle)$)")
VOID_TAGS = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr"}


class HandlerScanner(HTMLParser):
    def __init__(self, file):
        super().__init__(convert_charrefs=True)
        self.file, self.stack, self.found, self.hx = file, [], set(), []

    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        own = a.get("x-data")
        enclosing = own if own is not None else next((x for _, x in reversed(self.stack) if x is not None), None)
        for name, value in attrs:
            if value and EVENT_ATTR.match(name):
                self.found.add((self.file, enclosing, tag, name, value, a.get("x-model")))
            if name.startswith("hx-"):
                self.hx.append((name, value))
        if tag not in VOID_TAGS:
            self.stack.append((tag, own))

    def handle_endtag(self, tag):
        for index in range(len(self.stack) - 1, -1, -1):
            if self.stack[index][0] == tag:
                del self.stack[index:]
                return


def scan_pages():
    """(handler keys, every hx-* attribute) over dashboard/*.html."""
    found, hx = set(), {}
    for page in sorted((cpp.CRATE.parent / "dashboard").glob("*.html")):
        scanner = HandlerScanner(page.name)
        scanner.feed(page.read_text())
        found |= scanner.found
        hx[page.name] = scanner.hx
    return found, hx


def scan_fragment_handlers():
    """(fragment, function) for every onclick= the release's renderers emit."""
    source = (cpp.CRATE.parent / "cp/dashboard.hml").read_text()
    variables = dict(re.findall(r'let (\w+_js)\s*=\s*"((?:event\.\w+\(\);)*\w+)\(', source))
    found = set()
    for match in re.finditer(r'onclick=\\"', source):
        render = re.findall(r"\bfn render_(\w+)\(", source[:match.start()])[-1]
        rest = source[match.end():match.end() + 200]
        variable = re.match(r'"\s*\+\s*(\w+_js)\b', rest)
        code = variables[variable.group(1)] + "(" if variable else rest
        code = re.sub(r"^(event\.\w+\(\);)+", "", code)
        copy = re.match(r'"\s*\+\s*"let s=document\.getElementById\(\'([a-z]+)-', rest)
        name = f"distribute:{copy.group(1)}" if copy else re.match(r"(\w+)\(", code).group(1)
        found.add((f"/ui/{render}", name))
    return found


def page_keys():
    return {(file,) + key for file, keys in PAGE_ACTIONS.items() for key in keys}


# The CP paths the pages fetch() (string literal prefixes); each must be
# requested at least once by the interaction run.
FETCH_LITERAL = re.compile(r"fetch\(\s*'([^']+)'")


def fetch_literals():
    found = set()
    for file in sorted((cpp.CRATE.parent / "dashboard").glob("*.*")):
        if file.suffix in (".html", ".js"):
            found |= set(FETCH_LITERAL.findall(file.read_text()))
    found |= set(FETCH_LITERAL.findall((cpp.CRATE.parent / "cp/dashboard.hml").read_text().replace("\\'", "'")))
    return found


# ── stateful fakes ────────────────────────────────────────────────────────

# Full llama-server timings: without predicted_ms the bench recorder falls
# back to the wall-clock duration, which for a sub-millisecond fake is 0 or
# 1 ms depending on clock granularity (cp_parity.py Bench covers that path).
COMPLETION = (b'{"content":"thunder rolls over hills","tokens_predicted":8,'
              b'"timings":{"prompt_ms":12.5,"predicted_ms":189.3,"predicted_per_second":42.25}}')


class DashAgent:
    """A stateful fake agent for every agent route the dashboard reaches:
    GET/POST /services, /services/stop, /services/log/{id}, PUT /settings,
    /llama_cpp/{installed,flavor,install,activate}, /unmanaged/kill,
    GET/POST /scan-dirs, /models/delete, /models/pull, /models/transfers,
    /capabilities, /port_check. Every request is recorded (Fake.log)."""

    def __init__(self, l, name):
        self.fake = l.fake(name)
        self.name = name
        self.lock = threading.Lock()
        self.services, self.transfers, self.count = [], [], 0
        self.scan_extra = ["/mnt/extra"]
        self.installs = [{"tag": "b4000", "path": "/opt/llama/b4000", "is_current": True, "has_binary": True},
                         {"tag": "b3900", "path": "/opt/llama/b3900", "is_current": False, "has_binary": True}]
        self.capabilities = {"llama-server": {
            "ctx-size": {"short": "-c", "longs": ["--ctx-size"], "value": "N", "description": "context size"},
            "flash-attn": {"short": "-fa", "longs": ["--flash-attn"], "value": "[on|off|auto]",
                           "description": "flash attention"},
            "gpu-layers": {"short": "-ngl", "longs": ["--gpu-layers"], "value": "N", "description": "offload"}}}
        f = self.fake
        f.answer("/services", lambda _: (200, self.locked(lambda: self.services)), method="GET")
        f.answer("/services", self.spawn, method="POST")
        f.answer("/services/stop", self.stop, method="POST")
        f.answer("/settings", lambda body: (200, {"auto_restart": json.loads(body).get("auto_restart")}), method="PUT")
        f.answer("/llama_cpp/installed", lambda _: (200, self.locked(lambda: {
            "installed": self.installs, "current_path": next(i["path"] for i in self.installs if i["is_current"])})))
        f.set("/llama_cpp/flavor", 200, {"flavor": "ubuntu-x64"})
        f.answer("/llama_cpp/install", self.install)
        f.answer("/llama_cpp/activate", self.activate)
        f.answer("/unmanaged/kill", lambda body: (200, {"ok": True, "pid": json.loads(body).get("pid"),
                                                       "signal": "TERM"}))
        f.answer("/scan-dirs", lambda _: (200, self.locked(lambda: {"canonical": "/models",
                                                                    "extra": self.scan_extra})), method="GET")
        f.answer("/scan-dirs", self.save_scan_dirs, method="POST")
        f.answer("/models/delete", lambda body: (200, {"deleted": True, "path": json.loads(body).get("path")}))
        f.answer("/models/pull", self.pull)
        f.answer("/models/transfers", lambda _: (200, self.locked(lambda: self.transfers)))
        f.answer("/capabilities", lambda _: (200, self.locked(lambda: self.capabilities)))
        f.answer("/port_check", cpp.port_check)

    @property
    def url(self):
        return self.fake.url

    def locked(self, read):
        with self.lock:
            return json.loads(json.dumps(read()))

    def listed(self, entry):
        with self.lock:
            self.services.append(entry)
        self.fake.set(f"/services/log/{entry['id']}", 200, f"[{entry['id']}] loading model\n[{entry['id']}] ready\n")

    def update(self, sid, **fields):
        with self.lock:
            next(s for s in self.services if s["id"] == sid).update(fields)

    def spawn(self, text):
        body = json.loads(text)
        with self.lock:
            self.count += 1
            sid = f"{self.name}-{body['profile_name']}-{self.count}"
            entry = {"id": sid, "profile": body["profile_name"], "port": body["port"], "alive": True,
                     "state": "running", "pid": 7000 + self.count, "gpus": body.get("gpus") or [],
                     "model_path": body.get("model"), "started_at": "2026-12-20 11:00:00",
                     "profile_version": body["profile"].get("__version")}
            self.services.append(entry)
        return 200, {"id": sid, "port": body["port"], "state": "starting"}

    def stop(self, text):
        wanted = json.loads(text).get("id")
        with self.lock:
            for entry in self.services:
                if entry["id"] == wanted:
                    self.services.remove(entry)
                    return 200, {"found": True, "gone": True, "id": wanted, "signal": "TERM"}
        return 404, {"error": "not found"}

    def install(self, text):
        tag = json.loads(text).get("tag")
        with self.lock:
            self.installs.append({"tag": tag, "path": f"/opt/llama/{tag}", "is_current": False, "has_binary": False})
        return 202, {"install_id": f"{self.name}-install-{tag}", "status": "queued"}

    def activate(self, text):
        tag = json.loads(text).get("tag")
        with self.lock:
            for entry in self.installs:
                entry["is_current"] = entry["tag"] == tag
        return 200, {"current_path": f"/opt/llama/{tag}/llama-server"}

    def save_scan_dirs(self, text):
        with self.lock:
            self.scan_extra = json.loads(text).get("extra") or []
            return 200, {"canonical": "/models", "extra": self.scan_extra, "count": 2 + len(self.scan_extra)}

    def pull(self, text):
        body = json.loads(text)
        with self.lock:
            self.count += 1
            tid = f"{self.name}-t{self.count}"
            self.transfers.append({"id": tid, "alias": body.get("alias"), "status": "downloading",
                                   "bytes_downloaded": 1048576, "bytes_total": 4194304,
                                   "source_kind": (body.get("source") or {}).get("kind", "other"),
                                   "started_at": "2026-12-20 11:00:00"})
        return 202, {"transfer_id": tid, "alias": body.get("alias"), "status": "queued"}


def ready_workload(l, name):
    w = cpp.workload(l, name)
    w.ready_in(0)
    w.act = cpp.json_act(200, COMPLETION)
    return w


MAHOU_SOURCE = "https://huggingface.co/flammen/Mahou-GGUF/resolve/main/mahou.gguf"
HF_ROUTES = [
    {"match": "/api/models/bartowski/Mahou-GGUF/tree/main", "status": 200, "body": json.dumps([
        {"type": "file", "path": "Mahou-Q4_K_M.gguf", "size": 7340032000},
        {"type": "file", "path": "Mahou-Q8_0.gguf", "size": 13002342400},
        {"type": "file", "path": "README.md", "size": 120}])},
    {"match": "/api/models/bartowski/Mahou-GGUF", "status": 200, "body": json.dumps(
        {"id": "bartowski/Mahou-GGUF", "downloads": 12345, "likes": 67, "pipeline_tag": "text-generation",
         "tags": ["gguf", "license:apache-2.0", "mistral"]})},
    {"match": "huggingface.co/bartowski/Mahou-GGUF/raw/main/README.md", "status": 200,
     "body": "---\nlicense: apache-2.0\n---\n# Mahou\n\nMahou is a conversational roleplay model, quantized to GGUF "
             "for llama.cpp servers.\n"},
    {"match": "/api/models/flammen/Mahou-GGUF", "status": 200, "body": json.dumps(
        {"id": "flammen/Mahou-GGUF", "downloads": 321, "likes": 9, "tags": ["gguf"]})},
    {"match": "huggingface.co/flammen/Mahou-GGUF/raw/main/README.md", "status": 200,
     "body": "# Mahou GGUF\n\nThe original Mahou release, converted by the lab for its own inference fleet.\n"},
    {"match": "search=", "status": 200, "body": json.dumps([
        {"id": "bartowski/Mahou-GGUF", "downloads": 12345, "likes": 67},
        {"id": "someone/Mahou-1.5-GGUF", "downloads": 7, "likes": 1}])},
    {"match": "filter=gguf&sort=", "status": 200, "body": json.dumps([
        {"id": "bartowski/Phoenix-GGUF", "downloads": 99, "likes": 3},
        {"id": "unsloth/Other-GGUF", "downloads": 5, "likes": 2}])},
]
PHOENIX_PROFILE = {"binary": "llama-server", "intent": {"context": 4096, "gpu_layers": 99}, "extra_flags": [],
                   "context": 4096, "kv_type": "f16", "model_alias": "phoenix"}


def gpu_register(gpu, *, free0=12000, temp=61, llama_vram=2048):
    return cpp.register_body(
        "gpu", gpu.url, role="gpu", agent_version="0.9.7", auto_restart=True,
        runtime={"llama_server": {"version": "b4000", "build_hash": "abc123"}},
        hardware={"gpus": [{"index": 0, "name": "RTX A", "total_mb": 24576, "free_mb": free0, "temp_c": temp,
                            "util_pct": 40},
                           {"index": 1, "name": "RTX B", "total_mb": 16384, "free_mb": 16000, "temp_c": 45}],
                  "cpu_cores": 16, "cpu_temp_c": 50, "ram_total_mb": 64000, "ram_free_mb": 32000,
                  "disks": [{"path": "/models", "role": "canonical", "total_mb": 100000, "free_mb": 60000}]},
        models=[cpp.catalog_entry("mahou", "/m/mahou.gguf", 7340, general_name="Mahou 1.5 Q4_K_M",
                                  source_url=MAHOU_SOURCE, claimed_context=32768),
                cpp.catalog_entry("phoenix", "/m/phoenix.gguf", 4100)],
        unmanaged_processes=[
            {"pid": 4242, "process_name": "llama-server", "vram_mb": llama_vram, "gpu_index": 0, "ports": [9999],
             "cmdline": "/opt/llama/llama-server -m /m/stray.Q4_K_M.gguf -c 8192 -ngl 99 -fa on -np 1 --port 9999",
             "owner_uid": 1000, "owner_name": "nb"},
            {"pid": 4343, "process_name": "python", "vram_mb": 512, "gpu_index": 1, "ports": [7860],
             "cmdline": "python app.py", "owner_uid": 1000, "owner_name": "nb"}],
        service_vram=[{"id": "gpu-chat", "profile": "chat-mahou", "port": 0, "state": "running",
                       "vram_mb": {"0": 9000}, "vram_total_mb": 9000, "uptime_s": 500, "gpus": [0]}],
        gpu_usage=[{"index": 0, "used_mb": 12576}, {"index": 1, "used_mb": 384}])


def cpu_register(cpu):
    return cpp.register_body(
        "cpu", cpu.url, agent_version="0.9.7", auto_restart=False,
        hardware={"cpu_cores": 8, "ram_total_mb": 32000, "ram_free_mb": 20000},
        models=[cpp.catalog_entry("mahou", "/data/mahou.gguf", 7340, general_name="Mahou 1.5 Q4_K_M",
                                  source_url=MAHOU_SOURCE)])


class Fleet:
    """Two stateful agents (`gpu` with two cards, `cpu`), healthy workloads
    for every service a scenario starts, the HF fake (`LoopbackCurl`) and
    the profiles and alias the actions edit."""

    def __init__(self, l, **env):
        self.l = l
        self.curl = cpp.LoopbackCurl(l)
        l.start(WITCHGRID_STALE_NODE_SECONDS="900", PATH=self.curl.path, **env)
        self.curl.routes(HF_ROUTES)
        self.gpu, self.cpu = DashAgent(l, "gpu-agent"), DashAgent(l, "cpu-agent")
        self.work = {name: ready_workload(l, f"w-{name}") for name in
                     ("chat", "embed", "quick", "deploy", "catalog", "bench")}
        for body in (gpu_register(self.gpu), cpu_register(self.cpu)):
            self.check(l.call("POST", "/register", body))
        cpp.order_registrations(l, "gpu", "cpu")
        self.gpu.listed({"id": "gpu-chat", "profile": "chat-mahou", "port": self.work["chat"].port, "alive": True,
                         "state": "running", "pid": 901, "gpus": [0], "model_path": "/m/mahou.gguf",
                         "started_at": "2026-12-20 10:00:00", "profile_version": 1, "restart_count": 0})
        self.gpu.listed({"id": "gpu-designer", "profile": "designer-cpu", "port": 18081, "alive": False,
                         "state": "failed", "pid": None, "gpus": [], "model_path": "/m/phoenix.gguf",
                         "started_at": "2026-12-20 10:00:00", "exit_code": 1, "restart_count": 5})
        self.gpu.listed({"id": "gpu-embed", "profile": "embed-nomic", "port": self.work["embed"].port,
                         "alive": True, "state": "running", "pid": 903, "gpus": [1], "model_path": "/m/nomic.gguf",
                         "started_at": "2026-12-20 10:00:00", "profile_version": 1})
        for name, port in (("quick-a", "quick"), ("deploy-b", "deploy"), ("catalog-c", "catalog"),
                           ("bench-d", "bench")):
            self.profile(name, dict(PHOENIX_PROFILE, default_port=self.work[port].port))
        self.profile("editme", dict(PHOENIX_PROFILE, default_port=18310))
        self.profile("doomed", dict(PHOENIX_PROFILE, default_port=18311))
        self.check(l.call("PUT", "/api/profile-aliases", {"alias_name": "old-alias", "target_profile": "chat-mahou"}))

    def profile(self, name, profile):
        self.check(self.l.call("POST", "/api/profiles", {"name": name, "profile": profile}))

    @staticmethod
    def check(step):
        if step["status"] >= 300:
            raise AssertionError(f"fleet setup failed: {step}")


# ── a tab driven over CDP ─────────────────────────────────────────────────

# Installed before any page script: a capture-phase listener that records,
# in sessionStorage (it survives the reloads several actions cause), every
# handler attribute an event reaches, walking up as the event bubbles (and
# stopping at `.stop`, skipping `.self` unless the element is the target).
# The suite's coverage check reads these records: an action counts as
# exercised only if its handler attribute actually received the event.
INSTRUMENT = r"""
(() => {
  const KEY = 'wg-exercised';
  const save = (rec) => { try {
    const all = JSON.parse(sessionStorage.getItem(KEY) || '[]'); all.push(rec);
    sessionStorage.setItem(KEY, JSON.stringify(all)); } catch (e) {} };
  const owner = (el) => { const c = el.closest('[x-data]'); return c ? c.getAttribute('x-data') : null; };
  const fn = (code) => {
    const c = code.replace(/^(event\.\w+\(\);)+/, '');
    const copy = c.match(/^let s=document\.getElementById\('([a-z]+)-/);
    if (copy) return 'distribute:' + copy[1];
    const m = c.match(/^(\w+)\(/); return m ? m[1] : c; };
  const note = (el, name, value) => {
    const frag = el.closest('[hx-get]');
    if (name === 'onclick' && frag) save({fragment: frag.getAttribute('hx-get'), fn: fn(value)});
    else save({page: location.pathname, xdata: owner(el), tag: el.tagName.toLowerCase(), attr: name, value,
               xmodel: el.getAttribute('x-model')}); };
  const matches = (name, type) => !name.includes('.window') && (name === '@' + type ||
    name.startsWith('@' + type + '.') || name === 'x-on:' + type || name === 'on' + type);
  const walk = (event) => {
    for (let el = event.target; el && el.nodeType === 1; el = el.parentElement) {
      let stop = false;
      for (const a of [...el.attributes]) {
        if (!matches(a.name, event.type)) continue;
        if (a.name.includes('.stop')) stop = true;
        if (a.name.includes('.self') && el !== event.target) continue;
        if (a.value) note(el, a.name, a.value);
      }
      if (stop || !event.bubbles) break;
    }
  };
  for (const type of ['click', 'change', 'submit', 'toggle', 'input']) window.addEventListener(type, walk, true);
  const windowScoped = (name) => document.querySelectorAll('*').forEach((el) => {
    for (const a of [...el.attributes]) if (a.name === name) note(el, a.name, a.value); });
  window.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') windowScoped('@keydown.escape.window'); }, true);
  window.addEventListener('wg-find-quants', () => windowScoped('@wg-find-quants.window'), true);
})();
"""
# Find the n-th visible element matching `css` (optionally inside the n-th
# visible `within` whose text contains `within_has`, and with exact `text`
# or containing `has`), then act on it like a user: click (deferred, so a
# confirm() it opens does not block the evaluation), or set a value and fire
# input + change (a select only counts once the option exists).
FIND = r"""
(spec) => {
  const visible = (e) => e.getClientRects().length > 0 && getComputedStyle(e).visibility !== 'hidden';
  let scopes = [document];
  if (spec.within) {
    scopes = [...document.querySelectorAll(spec.within)].filter(visible)
      .filter((e) => spec.within_has == null || e.textContent.includes(spec.within_has));
    if (!scopes.length) return {ok: false, why: 'no visible ' + spec.within};
    scopes = [scopes[spec.within_index || 0]];
  }
  let els = [...scopes[0].querySelectorAll(spec.css)].filter(visible);
  if (spec.text != null) els = els.filter((e) => e.textContent.trim() === spec.text);
  if (spec.has != null) els = els.filter((e) => e.textContent.includes(spec.has));
  const el = els[spec.index || 0];
  if (!el) return {ok: false, why: 'no visible ' + spec.css + ' (' + els.length + ' candidates)'};
  if (el.disabled) return {ok: false, why: 'disabled'};
  if (spec.op === 'click') {
    el.scrollIntoView({block: 'center'});
    setTimeout(() => el.click(), 0);
  } else {
    el.focus();
    el.value = spec.value;
    if (el.tagName === 'SELECT' && el.value !== spec.value) return {ok: false, why: 'no option ' + spec.value};
    el.dispatchEvent(new Event('input', {bubbles: true}));
    el.dispatchEvent(new Event('change', {bubbles: true}));
  }
  return {ok: true};
}
"""
STEP_PAUSE_S = 0.6      # after every UI step
# After the last step: > two 2 s /events ticks, so the pushes the action
# caused land. Kept as a time: no event says "no further push is coming".
ACTION_SETTLE_S = 4.5
MAX_ACTION_S = 27       # every action ends before the pages' 30 s polls fire
ADOPT_LOAD_S = 3.0      # "adopt as profile" navigates to /profiles, which opens its prefilled editor


class Tab:
    def __init__(self, chrome, l, downloads):
        self.chrome, self.l = chrome, l
        self.target = chrome.send("Target.createTarget", {"url": "about:blank"})["targetId"]
        self.session = chrome.send("Target.attachToTarget", {"targetId": self.target, "flatten": True})["sessionId"]
        for domain in ("Network", "Page", "Runtime", "DOM"):
            self.send(f"{domain}.enable")
        self.send("Page.addScriptToEvaluateOnNewDocument", {"source": INSTRUMENT})
        # goto() reads the page's /events EventSource through this watch
        # (installs once per document; ProtectedReads adds it again, a no-op).
        self.send("Page.addScriptToEvaluateOnNewDocument", {"source": EVENTSOURCE_WATCH})
        # CDP events pulled for in-flight tracking, kept until drain() hands
        # them out, so waiting for quiet never takes events from a caller.
        self.backlog, self.net = [], NetworkQuiet(l.port)
        downloads.mkdir(mode=0o700, exist_ok=True)
        chrome.send("Browser.setDownloadBehavior", {"behavior": "allow", "downloadPath": str(downloads)})

    def send(self, method, params=None):
        return self.chrome.send(method, params, self.session)

    def goto(self, path, settle=None):
        """Navigate; returns Page.navigate's result (its loaderId identifies
        the new document's requests). With settle=None (the default) wait
        until the page is ready (PageReady: load event, first /events frame
        or its non-200 answer; then NetworkQuiet), else sleep `settle` s
        (the 30 s polling test times its own window from the navigation)."""
        self.pull()
        mark = len(self.backlog)   # what follows belongs to the new document
        result = self.send("Page.navigate", {"url": f"http://127.0.0.1:{self.l.port}{path}"})
        if settle is not None:
            time.sleep(settle)
            return result
        loaded = []

        def ready():
            # The load event (CDP), then dashboard.js's EventSource as the
            # page sees it: a `state` frame arrived, or it is CLOSED (an
            # EventSource answered 401 under read-auth closes for good).
            before = len(self.backlog)
            self.pull()
            loaded.extend(e for e in self.backlog[max(before, mark):] if e.get("method") == "Page.loadEventFired")
            if not loaded:
                return False
            sources = json.loads(self.js(EVENTSOURCES) or "null") or []
            return bool(sources) and (sources[0]["states"] >= 1 or sources[0]["readyState"] == 2)
        try:
            cpp.deadline(ready, limit=PAGE_READY_LIMIT_S)
        except AssertionError:
            raise AssertionError(f"{path}: not ready after {PAGE_READY_LIMIT_S} s (load {bool(loaded)}, "
                                 f"EventSources {self.js(EVENTSOURCES)})") from None
        self.quiet()
        return result

    def js(self, expression, *, attempts=20):
        """Evaluate, retrying while a navigation replaces the context."""
        for attempt in range(attempts):
            try:
                reply = self.send("Runtime.evaluate", {"expression": expression, "returnByValue": True,
                                                       "awaitPromise": True})
            except AssertionError as exc:
                if "context" not in str(exc).lower() or attempt == attempts - 1:
                    raise
                time.sleep(0.25)
                continue
            if "exceptionDetails" in reply:
                details = reply["exceptionDetails"]
                text = details.get("exception", {}).get("description") or details.get("text")
                if "context" in str(text).lower() and attempt < attempts - 1:
                    time.sleep(0.25)
                    continue
                raise AssertionError(f"page script failed: {text}")
            return reply["result"].get("value")
        raise AssertionError("unreachable")

    def act(self, spec, *, timeout=10, pause=STEP_PAUSE_S):
        expires = time.monotonic() + timeout
        while True:
            result = self.js(f"({FIND})({json.dumps(spec)})")
            if result and result.get("ok"):
                time.sleep(pause)
                return
            if time.monotonic() > expires:
                raise AssertionError(f"{spec}: {result}")
            time.sleep(0.2)

    def click(self, css, **spec):
        self.act(dict(spec, css=css, op="click"))

    def fill(self, css, value, **spec):
        self.act(dict(spec, css=css, op="fill", value=str(value)))

    def key(self, key, code, vk):
        for kind in ("keyDown", "keyUp"):
            self.send("Input.dispatchKeyEvent", {"type": kind, "key": key, "code": code,
                                                 "windowsVirtualKeyCode": vk})
        time.sleep(STEP_PAUSE_S)

    def upload(self, css, path):
        handle = self.send("Runtime.evaluate", {"expression": f"document.querySelector({json.dumps(css)})"})
        self.send("DOM.setFileInputFiles", {"files": [str(path)], "objectId": handle["result"]["objectId"]})
        time.sleep(STEP_PAUSE_S)

    def dom(self):
        """The DOM once the tab's CP traffic is quiet (see NetworkQuiet)."""
        self.quiet()
        return self.js(DOM_SNAPSHOT)

    def pull(self):
        """Move this session's queued CDP events into the backlog, tracking
        which CP requests are in flight."""
        events = self.chrome.drain(self.session)
        self.net.feed_cdp(events)
        self.backlog += events

    def quiet(self):
        self.net.wait(self.pull)

    def exercised(self):
        raw = self.js("(() => { const v = sessionStorage.getItem('wg-exercised') || '[]';"
                      " sessionStorage.removeItem('wg-exercised'); return v; })()")
        return json.loads(raw)

    def drain(self):
        self.pull()
        events, self.backlog = self.backlog, []
        return events

    def dialogs(self):
        with self.chrome.cond:
            return self.chrome.dialogs.pop(self.session, [])

    def close(self):
        self.chrome.send("Target.closeTarget", {"targetId": self.target})


def exercised_key(record):
    if "fragment" in record:
        return (record["fragment"], record["fn"])
    file = Path(cpp.ASSET_FILES[record["page"]]).name
    return (file, record["xdata"], record["tag"], record["attr"], record["value"], record["xmodel"])


# ── normalization (each documented) ───────────────────────────────────────

ACTION_MASKS = (
    # Bench run ids (random hex, in text and attributes).
    sdom.Mask("bench-run-id", re.compile(r"\b[0-9A-F]{16}\b"), "<bench-id>"),
    # testPrompt's measured round trip: <span x-text="elapsedMs">N</span>ms wall.
    sdom.Mask("prompt-wall-ms", re.compile(r"^\d+$"), "<n>", lambda tag, attrs: attrs.get("x-text") == "elapsedMs"),
    # The bench table's "<code>N ms</code>" cells (total_ms_median is wall
    # clock; ttft shares the shape and is compared exactly in the bench rows).
    sdom.Mask("bench-ms-cell", re.compile(r"^\d+ ms$"), "<n> ms", lambda tag, attrs: tag == "code"),
)


def action_dom(l, dom):
    return dom_tree(l, dom, ACTION_MASKS)


def toast_shown(dom, toast):
    """Whether a #wg-toasts toast reads `toast` (its visible text)."""
    def find(node):
        if isinstance(node, str):
            return None
        if node.attrs.get("id") == "wg-toasts":
            return node
        return next((hit for hit in map(find, node.children) if hit is not None), None)
    host = find(dom)
    return host is not None and any(toast in c.text() for c in host.children if not isinstance(c, str))


def request_body(request):
    raw = request.get("postData")
    if raw is None and request.get("postDataEntries"):
        raw = b"".join(base64.b64decode(e.get("bytes", "")) for e in request["postDataEntries"]).decode()
    if raw is None:
        return None
    try:
        return json.loads(raw)
    except ValueError:
        return {"<raw>": raw}


def split_requests(l, events, page_background):
    """CP requests in `events`: writes (non-GET, in order, with bodies) and
    the set of GET paths, minus the page's periodic background reads (its
    3 s/5 s polls and the catalog browser's 15 s reload) and /events."""
    writes, reads, outside, exceptions, sse = [], set(), [], [], []
    for event in events:
        method = event.get("method")
        params = event.get("params", {})
        if method == "Network.requestWillBeSent":
            request = params["request"]
            parts = urlsplit(request["url"])
            if parts.scheme in ("data", "about", "blob") or parts.hostname in ("unpkg.com", "cdn.jsdelivr.net"):
                continue
            if parts.hostname != "127.0.0.1" or parts.port != l.port:
                outside.append(request["url"])
                continue
            path = sdom.request_target(parts.path, parts.query)
            if request["method"] == "GET":
                if path != "/events" and path not in page_background:
                    reads.add(path)
            else:
                writes.append({"method": request["method"], "path": path,
                               "body": cpp.scrub_bench(l.normalize(request_body(request)))})
        elif method == "Runtime.exceptionThrown":
            details = params["exceptionDetails"]
            exceptions.append(mask_text(l, str(details.get("exception", {}).get("description")
                                               or details.get("text"))))
        elif method == "Network.eventSourceMessageReceived" and params.get("eventName") == "state":
            sse.append(l.normalize(json.loads(params["data"])))
    return {"writes": writes, "reads": sorted(reads), "left_loopback": outside, "exceptions": exceptions}, sse


# Agent reads that the /events producer (every 2 s), /api/state and the
# 3 s/5 s /ui/transfers polls repeat on their own: whether one lands in an
# action's window is timing, not behavior. Everything else an agent receives
# is compared, as a multiset (concurrent fan-out requests have no order).
AGENT_BACKGROUND = {("GET", "/services"), ("GET", "/models/transfers")}
STATE_PATHS = ("/nodes", "/services", "/api/profiles", "/api/profile-aliases", "/api/settings", "/api/catalog",
               "/api/transfers")
BENCH_STATE = ("bench_runs", "select node_id, profile_name, build_hash, prompt, n_predict, repetitions, "
                             "ttft_ms_median, tok_per_sec_median, tokens_predicted_median, output_excerpt, status, "
                             "error from bench_runs order by started_at, rowid")


def cp_state(l):
    state = {path: l.call("GET", path)["body"] for path in STATE_PATHS}
    state.update(cpp.tables(l, BENCH_STATE))
    return state


def page_background(page):
    file = (cpp.CRATE.parent / cpp.ASSET_FILES[page]).read_text()
    paths = set(POLLED_FAST.findall(file))
    if page == "/catalog":
        paths |= {"/api/catalog", "/nodes", "/api/profiles"}   # catalogBrowser's setInterval(load, 15000)
        paths.add(C91_TARGETS)   # and, on Rust, its copy-to targets (C91 #61)
    return paths


# ── the scenarios: each drives one page's controls like a user ────────────
#
# Each runs on a freshly loaded page (so the 30 s polls never fire inside
# it), in this order, against state left by the ones before.

def a_index_banner_logs(t, f):
    t.click("button.theme-toggle")
    t.click("button.row-action", within=".health-banner", text="logs")
    time.sleep(1.5)
    t.click("button.row-action", within=".modal-backdrop", text="refresh")
    t.click("button", within=".modal-backdrop", text="close")


def a_index_services_logs(t, f):
    t.click("button.row-action", within="tr", within_has="embed-nomic", text="logs")
    time.sleep(1.5)
    t.click(".modal-backdrop")


def a_index_node_card_logs(t, f):
    t.click("summary.proc-summary", within="details.proc-item", within_has="embed-nomic")
    t.click("button.row-action", within="details.proc-item", within_has="embed-nomic", text="logs")
    time.sleep(1.5)
    t.click("button", within=".modal-backdrop", text="close")


def a_index_connect(t, f):
    t.click("button.proc-connect", within="details.proc-item", within_has="chat-mahou")
    t.click("button.connect-copy")
    time.sleep(1.5)
    t.click("button", within=".modal-backdrop", text="close")
    t.click("button.proc-connect", within="details.proc-item", within_has="chat-mahou")
    t.key("Escape", "Escape", 27)
    t.click("button.proc-connect", within="details.proc-item", within_has="chat-mahou")
    t.click(".modal-backdrop")


def a_index_banner_stop(t, f):
    t.click("button.row-action-danger", within=".health-banner", text="stop")


def a_index_services_stop(t, f):
    t.click("button.row-action-danger", within="tr", within_has="embed-nomic", text="stop")


def a_index_auto_restart(t, f):
    t.click("button.row-action", within="details.node-card", within_has="gpu-host", text="disable auto-restart")
    time.sleep(1.5)
    t.click("button.row-action", within="details.node-card", within_has="cpu-host", text="enable auto-restart")


def a_index_node_editor(t, f):
    t.click("button.row-action", within="details.node-card", within_has="cpu-host", text="options")
    t.click("button.row-action", within=".modal-backdrop", text="activate")
    time.sleep(1.0)
    t.fill("input[x-model=installTag]", "b5000")
    t.click("button", within=".modal-backdrop", text="install build")
    time.sleep(1.0)
    t.click("input[type=radio][value=draining]")
    t.click("button", within=".modal-backdrop", text="save state")
    time.sleep(1.0)
    t.click("button.row-action", within="details.node-card", within_has="gpu-host", text="options")
    t.click("button.row-action", within=".modal-backdrop", text="cancel")
    t.click("button.row-action", within="details.node-card", within_has="gpu-host", text="options")
    t.click(".modal-backdrop")


def a_index_kill(t, f):
    t.click("summary.proc-summary", within="details.proc-unmanaged", within_has="python")
    t.click("button.row-action-danger", within="details.proc-unmanaged", within_has="python", text="kill")


def a_index_spawn_form(t, f):
    t.click("details.ov-collapse > summary")
    t.fill("#prof", "quick-a")
    time.sleep(1.0)
    t.fill("#sp-node", "gpu")
    t.fill("#sp-gpus", "0")
    t.fill("#sp-port", f.work["quick"].port)
    t.click("button[type=submit]", within="form.spawn")


def a_index_node_card_stop(t, f):
    t.click("summary.proc-summary", within="details.proc-item", within_has="quick-a")
    t.click("button.row-action-danger", within="details.proc-item", within_has="quick-a", text="stop")


def a_index_adopt(t, f):
    t.click("summary.proc-summary", within="details.proc-unmanaged", within_has="llama-server")
    t.click("button.row-action", within="details.proc-unmanaged", within_has="llama-server", text="adopt as profile")
    time.sleep(ADOPT_LOAD_S)
    t.click("button", within=".modal-backdrop", text="save")


def a_profiles_wizard(t, f):
    t.click("button.theme-toggle")
    t.click("button.row-action", text="✨ guided setup")
    t.click("button", within=".modal-backdrop", text="cancel")
    t.click("button.row-action", text="✨ guided setup")
    t.click(".modal-backdrop")
    t.click("button.row-action", text="✨ guided setup")
    t.click("button.wiz-card", has="Chat / Roleplay")
    t.click("button", within=".modal-backdrop", text="next →")
    t.fill("select[x-model=alias]", "phoenix")
    t.click("a", within=".modal-backdrop", text="use a raw path instead →")
    t.click("a", within=".modal-backdrop", text="← back to catalog picker")
    t.click("button", within=".modal-backdrop", text="next →")
    t.click("button.row-action", within=".modal-backdrop", text="← back")
    t.click("button", within=".modal-backdrop", text="next →")
    t.fill("input[x-model=name]", "phoenix-rp", within=".modal-backdrop")
    t.fill("input[x-model=context]", "8192", within=".modal-backdrop")
    t.click("button", within=".modal-backdrop", text="create profile")


def a_profiles_wizard_advanced(t, f):
    t.click("button.row-action", text="✨ guided setup")
    t.click("button.wiz-card", has="Image generation")
    t.click("button", within=".modal-backdrop", text="next →")
    t.click("a", within=".modal-backdrop", text="use a raw path instead →")
    t.fill("input[x-model=rawPath]", "/m/sd-turbo.gguf")
    t.click("button", within=".modal-backdrop", text="next →")
    t.click("button.row-action", within=".modal-backdrop", text="customize (advanced)…")
    t.click("button", within=".modal-backdrop", text="save")


def a_profiles_blank_editor(t, f):
    t.click("button.row-action", text="+ blank profile")
    t.click("button.row-action", within=".modal-backdrop", text="cancel")
    t.click("button.row-action", text="+ blank profile")
    t.click(".modal-backdrop")
    t.click("button.row-action", text="+ blank profile")
    t.fill("input[x-model=name]", "hand-made")
    t.fill("input[x-model=default_port]", "18320")
    t.fill("input[x-model=context]", "8192")
    t.fill("select[x-model=kv_type]", "q8_0")
    t.fill("select[x-model=default_device]", "cpu")
    t.click("a", within=".modal-backdrop", text="use raw path instead →")
    t.fill("input[x-model=default_model]", "/m/hand.gguf")
    t.click("a", within=".modal-backdrop", text="← back to catalog picker")
    t.fill("select[x-model=model_alias]", "phoenix")
    t.fill("input[x-model=hf_repo]", "org/hand-GGUF")
    t.fill("input[x-model=hf_file]", "hand.Q4_K_M.gguf")
    t.click("button.chip", has="flash attention")
    t.click("button.chip", has="q4 KV cache")
    t.click("button.chip", has="flash attention")
    t.click("button.row-action", within=".modal-backdrop", text="+ intent")
    t.fill(".intent-row > select:first-child", "parallel_slots", index=2)
    t.fill(".intent-row input[type=number]", "2")
    t.click(".intent-row button.row-action-danger", index=1)
    t.fill("textarea[x-model=extra_flags]", "--no-mmap\n--jinja")
    t.click("button", within=".modal-backdrop", text="save")


def a_profiles_edit(t, f):
    t.click("button.row-action", within="tr", within_has="editme", text="edit")
    time.sleep(1.0)
    t.fill("input[x-model=context]", "16384")
    t.click("button", within=".modal-backdrop", text="save")


def a_profiles_delete(t, f):
    t.click("button.row-action-danger", within="tr", within_has="doomed", text="delete")


def a_profiles_alias_add(t, f):
    t.fill("#al-name", "flame-chat")
    t.fill("#al-target", "chat-mahou")
    t.click("button[type=submit]", within="form.spawn")


def a_profiles_alias_remove(t, f):
    t.click("button.row-action-danger", within="tr", within_has="old-alias", text="delete")


def a_catalog_tabs(t, f):
    t.click("button.theme-toggle")
    for tab in ("huggingface", "transfers", "missing", "catalog"):
        t.click("button.tab-btn", text=tab)


def a_catalog_card_and_quants(t, f):
    t.click("summary.proc-summary", within="details.proc-item", within_has="mahou")
    time.sleep(1.5)
    t.click("button.row-action", within="details.proc-item", within_has="mahou",
            text="⊕ find other quants / sources")


def a_catalog_hf_pull_and_profile(t, f):
    t.click("button.tab-btn", text="huggingface")
    t.fill("#hfq", "mahou")
    t.click("button[type=submit]", within="form.spawn")
    time.sleep(1.0)
    t.click("button.row-action", within="tr", within_has="bartowski/Mahou-GGUF", text="list files")
    time.sleep(1.5)
    t.fill("select", "cpu", within="tr", within_has="Mahou-Q4_K_M.gguf")
    t.click("button.row-action", within="tr", within_has="Mahou-Q4_K_M.gguf", text="pull")
    time.sleep(1.0)
    # The hand-off to the profile editor (/profiles?prefill_alias=...): a
    # 404 on v0.9.7 (its page routes match the raw target), the prefilled
    # editor on Rust (C87 #63, c87_split_prefill_handoff).
    t.click("a.row-action", has="+ create profile for")


def a_catalog_discover(t, f):
    t.click("button.tab-btn", text="huggingface")
    t.fill("select[x-model=discoverSort]", "likes")
    t.fill("select[x-model=discoverAuthor]", "bartowski")
    t.click("button.row-action", text="discover")


def a_catalog_spawn_and_copy(t, f):
    t.click("summary.proc-summary", within="details.proc-item", within_has="phoenix")
    t.fill("select", "catalog-c", within="details.proc-item", within_has="phoenix")
    t.click("button.row-action", within="details.proc-item", within_has="phoenix", text="spawn")
    time.sleep(2.0)
    t.fill("select[x-model]", "cpu", within=".detail-wide", within_has="copy to")
    t.click("button.row-action", within=".detail-wide", within_has="copy to", text="pull")


def a_catalog_delete(t, f):
    t.click("summary.proc-summary", within="details.proc-item", within_has="mahou")
    t.click("button.row-action-danger", within=".catalog-node", within_has="cpu", text="delete")
    t.click("button.row-action", within=".modal-backdrop", text="cancel")
    t.click("button.row-action-danger", within=".catalog-node", within_has="cpu", text="delete")
    t.click(".modal-backdrop")
    t.click("button.row-action-danger", within=".catalog-node", within_has="cpu", text="delete")
    t.click("button.row-action-danger", within=".modal-backdrop", text="delete")


def a_catalog_scan_dirs(t, f):
    t.click("summary", has="scan directories")
    t.fill("select[x-model='sd.node']", "gpu")
    time.sleep(1.0)
    t.fill("textarea[x-model='sd.extra']", "/mnt/extra\n/srv/gguf")
    t.click("button", text="save + rescan")


def a_catalog_missing_pull(t, f):
    t.click("button.tab-btn", text="missing")
    t.fill("select", "cpu", within=".distribute-row")
    t.click("button.secondary", within=".distribute-row", text="pull from HF")


def a_deploy(t, f):
    t.click("button.theme-toggle")
    t.fill("select[x-model=alias]", "phoenix")
    t.fill("select[x-model=node]", "gpu")
    t.fill("select[x-model=profile]", "deploy-b")
    time.sleep(1.0)
    t.fill("select[x-model=device]", "cpu")
    time.sleep(1.0)
    t.fill("select[x-model=device]", "auto")
    time.sleep(1.0)
    t.click("button", within=".deploy-step", within_has="spawn", text="spawn")


def a_settings_backup(t, f):
    t.click("button.theme-toggle")
    t.fill("#bd", "./bk-dash")
    t.fill("#bk", "7")
    t.click("button[type=submit]", within="form.spawn", within_has="interval")


def a_settings_trusted(t, f):
    t.fill("#ta", " bartowski, unsloth ,, TheBloke ")
    t.click("button[type=submit]", within="form.spawn", within_has="trusted authors")


def a_settings_import(t, f):
    path = f.l.root / "import-config.json"
    path.write_text(json.dumps({"settings": {"db_backup_keep": "9", "db_backup_dir": "./bk-import",
                                             "unknown_key": "x"}}))
    t.upload("input[type=file]", path)


def a_settings_export(t, f):
    t.click("button.row-action", text="⇩ export config")


def a_transfers(t, f):
    t.click("button.theme-toggle")


def a_bench(t, f):
    t.click("button.theme-toggle")
    t.fill("#bn", "gpu")
    t.fill("#bp", "bench-d")
    t.fill("#bnp", "16")
    t.fill("#bre", "2")
    t.click("button[type=submit]", text="run bench")
    time.sleep(3.0)    # the run spawns, waits for /health, completes twice, stops; then a 5 s /ui/bench poll


def a_utilities_prompt(t, f):
    t.fill("#tp-prof", "chat-mahou")
    t.fill("#tp-np", "8")
    t.click("button[type=submit]", text="send")


SCENARIOS = [
    ("/", a_index_banner_logs), ("/", a_index_services_logs), ("/", a_index_node_card_logs),
    ("/", a_index_connect), ("/", a_index_banner_stop), ("/", a_index_services_stop),
    ("/", a_index_auto_restart), ("/", a_index_node_editor), ("/", a_index_kill), ("/", a_index_spawn_form),
    ("/", a_index_node_card_stop), ("/", a_index_adopt),
    ("/profiles", a_profiles_wizard), ("/profiles", a_profiles_wizard_advanced),
    ("/profiles", a_profiles_blank_editor), ("/profiles", a_profiles_edit), ("/profiles", a_profiles_delete),
    ("/profiles", a_profiles_alias_add), ("/profiles", a_profiles_alias_remove),
    ("/catalog", a_catalog_tabs), ("/catalog", a_catalog_card_and_quants),
    ("/catalog", a_catalog_hf_pull_and_profile), ("/catalog", a_catalog_discover),
    ("/catalog", a_catalog_spawn_and_copy), ("/catalog", a_catalog_delete), ("/catalog", a_catalog_scan_dirs),
    ("/catalog", a_catalog_missing_pull),
    ("/deploy", a_deploy),
    ("/settings", a_settings_backup), ("/settings", a_settings_trusted), ("/settings", a_settings_import),
    ("/settings", a_settings_export),
    ("/transfers", a_transfers), ("/bench", a_bench), ("/utilities", a_utilities_prompt),
]


# The CP writes each scenario must cause, in order (from the page code), so
# a run where both CPs fail the same way does not pass as parity.
PREVIEW, SPAWN, PROFILE = ("POST", "/api/placement_preview"), ("POST", "/services"), ("POST", "/api/profiles")
SETTINGS = ("PUT", "/api/settings")
EXPECTED_WRITES = {
    "a_index_banner_logs": [], "a_index_services_logs": [], "a_index_node_card_logs": [], "a_index_connect": [],
    "a_index_banner_stop": [("POST", "/services/stop")], "a_index_services_stop": [("POST", "/services/stop")],
    "a_index_auto_restart": [("PUT", "/api/nodes/gpu/auto-restart"), ("PUT", "/api/nodes/cpu/auto-restart")],
    "a_index_node_editor": [("POST", "/api/nodes/cpu/llama_cpp/activate"), ("POST", "/api/nodes/cpu/llama_cpp/install"),
                            ("PATCH", "/api/nodes/cpu")],
    "a_index_kill": [("POST", "/unmanaged/kill")],
    "a_index_spawn_form": [PREVIEW, SPAWN], "a_index_node_card_stop": [("POST", "/services/stop")],
    "a_index_adopt": [PROFILE],
    "a_profiles_wizard": [PROFILE], "a_profiles_wizard_advanced": [PROFILE], "a_profiles_blank_editor": [PROFILE],
    "a_profiles_edit": [("PUT", "/api/profiles/editme")], "a_profiles_delete": [("DELETE", "/api/profiles/doomed")],
    "a_profiles_alias_add": [("PUT", "/api/profile-aliases")],
    "a_profiles_alias_remove": [("DELETE", "/api/profile-aliases/old-alias")],
    "a_catalog_tabs": [],
    "a_catalog_card_and_quants": [("POST", "/api/hf/card"), ("POST", "/api/hf/search")],
    "a_catalog_hf_pull_and_profile": [("POST", "/api/hf/search"), ("POST", "/api/hf/card"), ("POST", "/api/hf/files"),
                                      ("POST", "/models/pull_hf")],
    "a_catalog_discover": [("POST", "/api/hf/discover")],
    "a_catalog_spawn_and_copy": [SPAWN, ("POST", "/models/distribute")],
    "a_catalog_delete": [("POST", "/api/hf/card"), ("POST", "/models/delete")],
    "a_catalog_scan_dirs": [("POST", "/api/scan-dirs"), ("POST", "/api/scan-dirs")],
    "a_catalog_missing_pull": [("POST", "/models/distribute")],
    "a_deploy": [PREVIEW, PREVIEW, PREVIEW, SPAWN],
    "a_settings_backup": [SETTINGS], "a_settings_trusted": [SETTINGS], "a_settings_import": [SETTINGS],
    "a_settings_export": [],
    "a_transfers": [], "a_bench": [("POST", "/api/bench")],
    "a_utilities_prompt": [("POST", "/v1/llama/chat-mahou/completion")],
}


def run_scenario(t, f, page, scenario, downloads, *, statuses=False):
    l = f.l
    fakes = [f.gpu.fake, f.cpu.fake]
    loading = time.monotonic()
    t.goto(page)
    seen_paths = cp_paths(l, t.drain())
    t.exercised()
    t.dialogs()
    marks = [len(x.log()) for x in fakes]
    work_marks = {name: len(w.seen()) for name, w in f.work.items()}
    scenario(t, f)
    time.sleep(ACTION_SETTLE_S)
    elapsed = time.monotonic() - loading
    events = t.drain()
    seen_paths |= cp_paths(l, events)
    requests, _ = split_requests(l, events, page_background(page))
    agents = {}
    for fake, mark in zip(fakes, marks):
        seen = [r for r in fake.log()[mark:] if (r["method"], r["path"]) not in AGENT_BACKGROUND]
        # Compared as a multiset (AGENT_UNORDERED): concurrent fan-out.
        agents[fake.name] = [cpp.scrub_bench(l.normalize(r)) for r in seen]
    # Each workload's requests as parsed HTTP (method, target, headers
    # without Date/Content-Length/framing, JSON body), in arrival order: a
    # workload is driven by one sequential flow (health waits, then the
    # completions).
    workloads = {name: [sdom.parse_request(mask_text(l, r)) for r in w.seen()[work_marks[name]:]]
                 for name, w in f.work.items()}
    files = {}
    for file in sorted(downloads.glob("*")):
        files[file.name] = l.normalize(json.loads(file.read_text()))
        file.unlink()
    exercised = sorted({exercised_key(r) for r in t.exercised()})
    record = {"scenario": scenario.__name__, "page": page,
              "dialogs": [{"type": d["type"], "message": mask_text(l, d["message"])} for d in t.dialogs()],
              **requests, "agents": agents, "workloads": {k: v for k, v in workloads.items() if v},
              "downloads": files, "state": cp_state(l),
              "dom": c91_with_fresh_panels(l, t, action_dom(l, t.dom())),
              "exercised": [list(k) for k in exercised]}
    if statuses:
        record["write_statuses"] = write_statuses(l, events)
    return record, elapsed, seen_paths


def cp_paths(l, events):
    out = set()
    for event in events:
        if event.get("method") == "Network.requestWillBeSent":
            parts = urlsplit(event["params"]["request"]["url"])
            if parts.hostname == "127.0.0.1" and parts.port == l.port:
                out.add(parts.path)
    return out


def interactions(engine, vendor):
    with cpp.lab(engine) as l:
        cdn = Cdn(l.root, vendor)
        chrome = tab = None
        try:
            fleet = Fleet(l)
            chrome = Chrome(l.root, cdn.port)
            downloads = l.root / "downloads"
            tab = Tab(chrome, l, downloads)
            records, timings, paths = [], {}, set()
            for page, scenario in SCENARIOS:
                record, elapsed, seen = run_scenario(tab, fleet, page, scenario, downloads)
                records.append(record)
                timings[scenario.__name__] = elapsed
                paths |= seen
            records.append({"cdn_requests": sorted(set(cdn.server.seen))})
            return records, timings, paths
        finally:
            if chrome is not None:
                chrome.close()
            cdn.close()


# ── UI actions that fail (A14 part 2) ─────────────────────────────────────
#
# A fresh Fleet plus a node `ghost` whose agent is down (with an unmanaged
# process and auto-restart off) and a HuggingFace search the fake curl
# fails as a DNS error. Each scenario arms one fault (agent 500s, an
# upstream 500, an unreachable agent, bad input) and drives the UI exactly
# like the happy-path scenarios. Compared as there, plus the HTTP status of
# every CP write the page made.

def held_dead_port():
    """A loopback socket bound but never listen()ed: connections to its port
    are refused deterministically, and nothing else can bind the port while
    it is held. No SO_REUSEADDR, so no other socket can share the bind."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.bind(("127.0.0.1", 0))
    except BaseException:
        sock.close()
        raise
    return sock


def error_fleet(l, ghost):
    """`ghost`: the held_dead_port() socket the ghost node's URL points at;
    the caller closes it once the test is over."""
    f = Fleet(l)
    dead = ghost.getsockname()[1]
    l.names[dead] = "dead"
    f.check(l.call("POST", "/register", cpp.register_body(
        "ghost", f"http://127.0.0.1:{dead}", agent_version="0.9.7", auto_restart=False,
        hardware={"gpus": [{"index": 0, "name": "RTX G", "total_mb": 8192, "free_mb": 6000}], "cpu_cores": 4},
        unmanaged_processes=[{"pid": 5151, "process_name": "ghostproc", "vram_mb": 256, "gpu_index": 0,
                              "ports": [7777], "cmdline": "ghostproc --serve", "owner_uid": 1000,
                              "owner_name": "nb"}])))
    cpp.order_registrations(l, "gpu", "cpu", "ghost")
    f.curl.routes([{"match": "search=broken", "stdout": "",
                    "stderr": "curl: (6) Could not resolve host: huggingface.co\n", "exit": 6}] + HF_ROUTES)
    return f


def e_spawn_agent_500(t, f):
    f.gpu.fake.set("/services", 500, {"error": "spawn exploded: CUDA out of memory"}, method="POST")
    a_index_spawn_form(t, f)


def e_stop_agent_500(t, f):
    f.gpu.fake.set("/services/stop", 500, {"error": "kill failed: EPERM"}, method="POST")
    a_index_services_stop(t, f)


def e_kill_unreachable_agent(t, f):
    t.click("summary.proc-summary", within="details.proc-unmanaged", within_has="ghostproc")
    t.click("button.row-action-danger", within="details.proc-unmanaged", within_has="ghostproc", text="kill")


def e_auto_restart_unreachable_agent(t, f):
    t.click("button.row-action", within="details.node-card", within_has="ghost-host", text="enable auto-restart")


def e_node_install_500(t, f):
    f.cpu.fake.set("/llama_cpp/install", 500, {"error": "download failed: 404 from github"})
    t.click("button.row-action", within="details.node-card", within_has="cpu-host", text="options")
    t.fill("input[x-model=installTag]", "b9999")
    t.click("button", within=".modal-backdrop", text="install build")
    time.sleep(1.5)
    t.click("button.row-action", within=".modal-backdrop", text="cancel")


def e_profile_without_name(t, f):
    t.click("button.row-action", text="+ blank profile")
    t.fill("input[x-model=default_port]", "18350")
    t.click("button", within=".modal-backdrop", text="save")
    time.sleep(1.0)
    t.click("button.row-action", within=".modal-backdrop", text="cancel")


def e_alias_colliding_with_a_profile(t, f):
    t.fill("#al-name", "quick-a")          # an existing profile's name
    t.fill("#al-target", "chat-mahou")
    t.click("button[type=submit]", within="form.spawn")


def e_settings_bad_value(t, f):
    t.fill("#bk", "-5")
    t.click("button[type=submit]", within="form.spawn", within_has="interval")


def e_settings_import_bad_json(t, f):
    path = f.l.root / "broken-config.json"
    path.write_text("{not json")
    t.upload("input[type=file]", path)


def e_hf_search_unreachable(t, f):
    t.click("button.tab-btn", text="huggingface")
    t.fill("#hfq", "broken")
    t.click("button[type=submit]", within="form.spawn")
    time.sleep(1.0)


def e_scan_dirs_500(t, f):
    f.gpu.fake.set("/scan-dirs", 500, {"error": "rescan failed: permission denied"}, method="POST")
    a_catalog_scan_dirs(t, f)


def e_bench_spawn_fails(t, f):
    a_bench(t, f)    # the gpu agent still answers POST /services with 500 (e_spawn_agent_500)


def e_prompt_upstream_500(t, f):
    f.work["chat"].act = cpp.json_act(500, b'{"error":"model crashed"}')
    a_utilities_prompt(t, f)


ERROR_SCENARIOS = [
    ("/", e_spawn_agent_500), ("/", e_stop_agent_500), ("/", e_kill_unreachable_agent),
    ("/", e_auto_restart_unreachable_agent), ("/", e_node_install_500),
    ("/profiles", e_profile_without_name), ("/profiles", e_alias_colliding_with_a_profile),
    ("/settings", e_settings_bad_value), ("/settings", e_settings_import_bad_json),
    ("/catalog", e_hf_search_unreachable), ("/catalog", e_scan_dirs_500),
    ("/bench", e_bench_spawn_fails), ("/utilities", e_prompt_upstream_500),
]
ERROR_WRITES = {
    "e_spawn_agent_500": [PREVIEW, SPAWN], "e_stop_agent_500": [("POST", "/services/stop")],
    "e_kill_unreachable_agent": [("POST", "/unmanaged/kill")],
    "e_auto_restart_unreachable_agent": [("PUT", "/api/nodes/ghost/auto-restart")],
    "e_node_install_500": [("POST", "/api/nodes/cpu/llama_cpp/install")],
    # profileEditor.save() stops at `name required`, and keep = -5 fails the
    # input's min="1", so the browser never submits: no write on either CP.
    "e_profile_without_name": [], "e_alias_colliding_with_a_profile": [("PUT", "/api/profile-aliases")],
    "e_settings_bad_value": [], "e_settings_import_bad_json": [],
    "e_hf_search_unreachable": [("POST", "/api/hf/search")],
    "e_scan_dirs_500": [("POST", "/api/scan-dirs"), ("POST", "/api/scan-dirs")],
    "e_bench_spawn_fails": [("POST", "/api/bench")],
    "e_prompt_upstream_500": [("POST", "/v1/llama/chat-mahou/completion")],
}


# The status of each write, as v0.9.7 answers it (pinned from the release run).
ERROR_STATUSES = {
    "e_spawn_agent_500": [["POST", "/api/placement_preview", 200], ["POST", "/services", 500]],
    "e_stop_agent_500": [["POST", "/services/stop", 500]],
    "e_kill_unreachable_agent": [["POST", "/unmanaged/kill", 502]],
    "e_auto_restart_unreachable_agent": [["PUT", "/api/nodes/ghost/auto-restart", 502]],
    "e_node_install_500": [["POST", "/api/nodes/cpu/llama_cpp/install", 500]],
    "e_profile_without_name": [],
    "e_alias_colliding_with_a_profile": [["PUT", "/api/profile-aliases", 422]],
    "e_settings_bad_value": [],
    "e_settings_import_bad_json": [],
    "e_hf_search_unreachable": [["POST", "/api/hf/search", 502]],
    "e_scan_dirs_500": [["POST", "/api/scan-dirs", 200], ["POST", "/api/scan-dirs", 500]],
    "e_bench_spawn_fails": [["POST", "/api/bench", 202]],
    "e_prompt_upstream_500": [["POST", "/v1/llama/chat-mahou/completion", 500]],
}

# rust-cp/PARITY.md difference 6: the transport error text differs (v0.9.7
# "HTTP request failed or timed out", Rust the connect error); cp_parity.py
# normalizes `agent unreachable: …` the same way.
TRANSPORT_ERROR = re.compile(r'(agent unreachable: )[^"\\\n]*')


def write_statuses(l, events):
    """[method, path, status] of every CP write in `events`, in order."""
    sent, out = {}, []
    for event in events:
        params = event.get("params", {})
        if event.get("method") == "Network.requestWillBeSent":
            request = params["request"]
            parts = urlsplit(request["url"])
            if parts.hostname == "127.0.0.1" and parts.port == l.port and request["method"] != "GET":
                sent[params["requestId"]] = len(out)
                out.append([request["method"], parts.path, None])
        elif event.get("method") == "Network.responseReceived" and params.get("requestId") in sent:
            out[sent[params["requestId"]]][2] = params["response"]["status"]
        elif event.get("method") == "Network.loadingFailed" and params.get("requestId") in sent:
            out[sent[params["requestId"]]][2] = "failed"
    return out


def error_interactions(engine, vendor):
    # The ghost port is held for the whole test, CP shutdown included.
    ghost = held_dead_port()
    try:
        with cpp.lab(engine) as l:
            cdn = Cdn(l.root, vendor)
            chrome = None
            try:
                fleet = error_fleet(l, ghost)
                chrome = Chrome(l.root, cdn.port)
                downloads = l.root / "downloads"
                tab = Tab(chrome, l, downloads)
                records = []
                for page, scenario in ERROR_SCENARIOS:
                    record, _, _ = run_scenario(tab, fleet, page, scenario, downloads, statuses=True)
                    record.pop("exercised")
                    record["dialogs"] = [dict(d, message=TRANSPORT_ERROR.sub(r"\1<transport error>", d["message"]))
                                         for d in record["dialogs"]]
                    records.append(record)
                records.append({"cdn_requests": sorted(set(cdn.server.seen))})
                return records
            finally:
                if chrome is not None:
                    chrome.close()
                cdn.close()
    finally:
        ghost.close()


# ── polling: stay past the 30 s period ────────────────────────────────────

POLLED_SLOW = re.compile(r'hx-get="([^"]+)"[^>]*hx-trigger="load, every 30s(?:, wg-refresh)?"')   # C91 #62
POLL_PAGES = ("/", "/profiles", "/deploy", "/settings")
POLL_MARK_S = 5      # load, Alpine init, the first /events snapshot and its refresh are done by then
POLL_CHANGE_S = 9    # state changes the next 30 s poll shows but no /events snapshot carries
POLL_STAY_S = 34


def slow_polls(page):
    return sorted(set(POLLED_SLOW.findall((cpp.CRATE.parent / cpp.ASSET_FILES[page]).read_text())))


def poll_change(f, page):
    """A change only the 30 s refresh can show: /events snapshots carry each
    service's id, profile, node, port, alive, device and state and each
    node's id, role and liveness, none of which changes here."""
    l = f.l
    if page == "/":
        f.check(l.call("POST", "/register", gpu_register(f.gpu, free0=9000, temp=77, llama_vram=4096)))
        f.gpu.update("gpu-chat", model_path="/m/mahou-polled-a.gguf", pid=911)
    elif page == "/profiles":
        f.profile("polled-in", dict(PHOENIX_PROFILE, default_port=18330))
        with f.cpu.lock:
            f.cpu.capabilities["llama-server"]["polled-flag"] = {"short": "-pf", "longs": ["--polled-flag"],
                                                                 "value": None, "description": "added mid-page"}
    elif page == "/deploy":
        f.check(l.call("POST", "/register", gpu_register(f.gpu, free0=7000, temp=79)))
        f.gpu.update("gpu-chat", model_path="/m/mahou-polled-b.gguf")
    else:
        f.check(l.call("PUT", "/api/settings", {"db_backup_keep": "11"}))


def polling(engine, vendor):
    with cpp.lab(engine) as l:
        cdn = Cdn(l.root, vendor)
        chrome = tab = None
        try:
            fleet = Fleet(l)
            chrome = Chrome(l.root, cdn.port)
            tab = Tab(chrome, l, l.root / "downloads")
            records = []
            for page in POLL_PAGES:
                tab.goto(page, settle=0)
                loaded = time.monotonic()
                time.sleep(POLL_MARK_S)
                tab.drain()
                before = action_dom(l, tab.dom())
                time.sleep(max(0.0, loaded + POLL_CHANGE_S - time.monotonic()))
                poll_change(fleet, page)
                time.sleep(max(0.0, loaded + POLL_STAY_S - time.monotonic()))
                events = tab.drain()
                counts = {}
                for event in events:
                    if event.get("method") == "Network.requestWillBeSent":
                        parts = urlsplit(event["params"]["request"]["url"])
                        if parts.hostname == "127.0.0.1" and parts.port == l.port:
                            counts[parts.path] = counts.get(parts.path, 0) + 1
                _, sse = split_requests(l, events, set())
                after = action_dom(l, tab.dom())
                records.append({"page": page, "requests_after_load": dict(sorted(counts.items())),
                                "state_events": len(sse),
                                "dom_changed": bool(sdom.dom_differences(before, after)), "dom": after})
            return records
        finally:
            if chrome is not None:
                chrome.close()
            cdn.close()


# ── /events: pushes the pages react to ────────────────────────────────────

LIVE_PANELS = ("/ui/services", "/ui/nodes", "/ui/stats")   # refreshLivePanels() in dashboard.js
# refreshLivePanels() runs on every pushed snapshot. v0.9.7's calls
# htmx.trigger(panel, 'load'), but htmx 2.0.4 fires a `load` trigger once at
# element init and registers no listener for it, so the call requests
# nothing: a push raises toasts and updates the health banner, and the
# panels catch up at their 30 s poll. Fixed release defect C91 (#62): the
# Rust CP's panels declare a `wg-refresh` trigger the call fires, so each
# push re-requests every live panel on the page. Per engine and page.
LIVE_REFRESH_AFTER_PUSH = {
    "hemlock": {page: [] for page in PAGES},
    "rust": {"/": ["/ui/nodes", "/ui/services", "/ui/stats"], "/catalog": ["/ui/stats"],
             "/transfers": ["/ui/stats"], "/profiles": ["/ui/stats"], "/bench": ["/ui/stats"],
             "/utilities": ["/ui/stats"], "/deploy": ["/ui/services", "/ui/stats"], "/settings": []},
}
SSE_WAIT_S = 4.5     # > two 2 s producer ticks
# The live panels' own `every 30s` poll must not land inside a phase's
# window (drain → change → sleep → drain), or it reads as a push-triggered
# refresh (on v0.9.7, /ui/stats on a page that a push refreshes nothing on).
# Five phases on one page load outlast 30 s on a slow runner, so a phase
# that could reach the first poll reloads the page first (same convention
# as the actions: a freshly loaded page, so the 30 s polls never fire
# inside the measurement). SSE_PHASE_MARGIN_S covers the drains, the DOM
# capture and the fresh-panel fetches around the sleep.
SSE_POLL_PERIOD_S = 30
SSE_PHASE_MARGIN_S = 5


def sse_pushes(engine, vendor):
    with cpp.lab(engine) as l:
        cdn = Cdn(l.root, vendor)
        chrome = tab = None
        try:
            fleet = Fleet(l)
            chrome = Chrome(l.root, cdn.port)
            tab = Tab(chrome, l, l.root / "downloads")
            records = []
            for index, page in enumerate(PAGES):
                # Timed from before the navigation: the polls' timers start
                # later (at htmx init), so this errs toward reloading early.
                loaded = time.monotonic()
                tab.goto(page)
                phases = (
                    ("node registered", f"Node online: late-{index}",
                     lambda: fleet.check(l.call("POST", "/register", cpp.register_body(f"late-{index}", None)))),
                    # diffToasts: `state: failed` reads as a crash loop,
                    # any other dead state as plain "down".
                    ("service failed", "✗ Service failed (crash-loop): chat-mahou on gpu",
                     lambda: fleet.gpu.update("gpu-chat", alive=False, state="failed")),
                    ("service recovered", "✓ Service recovered: chat-mahou on gpu",
                     lambda: fleet.gpu.update("gpu-chat", alive=True, state="running")),
                    ("service down", "⚠ Service down: chat-mahou on gpu",
                     lambda: fleet.gpu.update("gpu-chat", alive=False, state="stopped")),
                    ("service back", "✓ Service recovered: chat-mahou on gpu",
                     lambda: fleet.gpu.update("gpu-chat", alive=True, state="running")),
                )
                for name, toast, change in phases:
                    if time.monotonic() - loaded + SSE_WAIT_S + SSE_PHASE_MARGIN_S >= SSE_POLL_PERIOD_S:
                        # Reload before the 30 s poll could fire in this
                        # phase. goto() waits for the first /events `state`
                        # frame (dashboard.js's diffToasts baseline) and
                        # network quiet; the drain below then discards the
                        # reload's own requests and snapshot, so the
                        # phase's state event, toast and refreshes all come
                        # from its change.
                        loaded = time.monotonic()
                        tab.goto(page)
                    # Toasts from the previous phase would still be fading out.
                    tab.js("document.getElementById('wg-toasts')?.remove()")
                    tab.drain()
                    change()
                    time.sleep(SSE_WAIT_S)
                    requests, sse = split_requests(l, tab.drain(), page_background(page))
                    dom = action_dom(l, tab.dom())
                    shown = toast_shown(dom, toast)
                    records.append({"page": page, "phase": name, "state_events": len(sse),
                                    "pushed": sse[-1] if sse else None,
                                    "refreshed": sorted(set(requests["reads"]) & set(LIVE_PANELS)),
                                    "toast": shown, "dom": c91_with_fresh_panels(l, tab, dom)})
            return records
        finally:
            if chrome is not None:
                chrome.close()
            cdn.close()


# ── read-auth on, in the browser (A14 part 3) ─────────────────────────────

BEARER = {"Authorization": f"Bearer {cpp.SECRET}"}
PROTECTED_ENV = {"WITCHGRID_SHARED_SECRET": cpp.SECRET, "WITCHGRID_AUTH_PROTECT_READ": "1"}


def with_bearer(l):
    """The harness's own CP calls (fleet setup, state reads) carry the
    bearer; the browser's do only where a test adds it."""
    call = l.call

    def authed(method, path, body=None, headers=None, **kwargs):
        return call(method, path, body, {**BEARER, **(headers or {})}, **kwargs)
    l.call = authed


def p_settings_save(t, f):
    t.fill("#bd", "./bk-protected")
    t.fill("#bk", "5")
    t.click("button[type=submit]", within="form.spawn", within_has="interval")


def p_profile_create(t, f):
    t.click("button.row-action", text="+ blank profile")
    t.fill("input[x-model=name]", "hand-made-p")
    t.fill("input[x-model=default_port]", "18340")
    t.fill("input[x-model=context]", "4096")
    t.click("a", within=".modal-backdrop", text="use raw path instead →")
    t.fill("input[x-model=default_model]", "/m/hand-p.gguf")
    t.click("button", within=".modal-backdrop", text="save")


PROTECTED_SCENARIOS = {
    "anonymous": [("/settings", p_settings_save), ("/profiles", p_profile_create)],
    "bearer": [("/settings", p_settings_save), ("/profiles", p_profile_create), ("/", a_index_services_stop)],
}
PROTECTED_WRITES = {"p_settings_save": [SETTINGS], "p_profile_create": [PROFILE],
                    "a_index_services_stop": [("POST", "/services/stop")]}


# Reproduced release dashboard behaviour (the Rust CP serves the same page
# bytes): without a bearer deployFlow.init() stores the 401 bodies
# ({"error": ...}) as its catalog and node lists without checking r.ok, and
# an Alpine expression then reads `.length` of a field those objects lack.
PROTECTED_EXCEPTIONS = {
    ("anonymous", "/deploy"): ["Uncaught TypeError: Cannot read properties of undefined (reading 'length')"],
}


def cp_statuses(l, events):
    out = {}
    for event in events:
        if event.get("method") == "Network.responseReceived":
            parts = urlsplit(event["params"]["response"]["url"])
            if parts.hostname == "127.0.0.1" and parts.port == l.port:
                out.setdefault(parts.path, set()).add(event["params"]["response"]["status"])
    return {path: sorted(statuses) for path, statuses in sorted(out.items())}


HX_GET_TAG = re.compile(r'<[a-zA-Z][^>]*\bhx-get="[^"]+"[^>]*>')
PROTECTED_SETTLE_S = 6  # before page_events' wait (see protected_reads)
PAGE_LOAD_WAIT_S = 30   # past the settle, a loaded machine gets this long to show a page's load reads


def page_load_reads(page):
    """The CP paths a page requests on its own as it loads, read from its
    markup: the document, dashboard.js's /events, and every hx-get whose
    hx-trigger includes `load`. The same set on both CPs (same page bytes)."""
    paths = {page, "/events"}
    for tag in HX_GET_TAG.findall((cpp.CRATE.parent / cpp.ASSET_FILES[page]).read_text()):
        trigger = re.search(r'\bhx-trigger="([^"]*)"', tag)
        if trigger and "load" in [t.strip() for t in trigger.group(1).split(",")]:
            paths.add(re.search(r'\bhx-get="([^"]+)"', tag).group(1))
    return paths


def page_events(tab, page, loader):
    """Every CDP event of the document `loader` loaded (Tab.goto has already
    waited its settle), up to the moment its load reads (page_load_reads)
    all have a response. Network events of the previous document (a poll whose
    response lands after the navigation) carry its loaderId and are left
    out, so a page's record never depends on when the last page's 3 s/5 s
    poll happened to fire."""
    want = page_load_reads(page)
    events = []

    def loaded():
        events.extend(e for e in tab.drain() if e.get("params", {}).get("loaderId", loader) == loader)
        return want <= set(cp_statuses(tab.l, events))

    try:
        cpp.deadline(loaded, limit=PAGE_LOAD_WAIT_S)
    except AssertionError:
        raise AssertionError(f"{page}: no response to {sorted(want - set(cp_statuses(tab.l, events)))} "
                             f"within {PAGE_LOAD_WAIT_S} s of its settle") from None
    return events


def protected_reads(engine, vendor):
    with cpp.lab(engine) as l:
        cdn = Cdn(l.root, vendor)
        chrome = None
        try:
            with_bearer(l)
            fleet = Fleet(l, **PROTECTED_ENV)
            chrome = Chrome(l.root, cdn.port)
            records = [{"state_before": cp_state(l)}]
            for mode in ("anonymous", "bearer"):
                downloads = l.root / f"downloads-{mode}"
                tab = Tab(chrome, l, downloads)
                tab.send("Page.addScriptToEvaluateOnNewDocument", {"source": EVENTSOURCE_WATCH})
                if mode == "bearer":
                    tab.send("Network.setExtraHTTPHeaders", {"headers": BEARER})
                for page in PAGES:
                    # The original settle, then page_events' own condition wait (every
                    # load read, /events included, has a response). Waiting on the
                    # EventSource here instead left anonymous /deploy on v0.9.7
                    # CONNECTING past 45 s; this pairing is the known-good one.
                    loader = tab.goto(page, settle=PROTECTED_SETTLE_S)["loaderId"]
                    events = page_events(tab, page, loader)
                    requests, _ = split_requests(l, events, set())
                    sources = json.loads(tab.js(EVENTSOURCES))
                    source = sources[0] if sources else {}
                    records.append({"mode": mode, "page": page, "statuses": cp_statuses(l, events),
                                    "eventsource": {k: source.get(k) for k in ("url", "readyState", "opens")}
                                    | {"errors": int(bool(source.get("errors"))),
                                       "states": int(bool(source.get("states")))},
                                    "left_loopback": requests["left_loopback"], "exceptions": requests["exceptions"],
                                    "dom": action_dom(l, tab.dom())})
                tab.exercised()
                for page, scenario in PROTECTED_SCENARIOS[mode]:
                    record, _, _ = run_scenario(tab, fleet, page, scenario, downloads)
                    record.pop("exercised")
                    records.append({"mode": mode, **record})
                tab.close()
            return records
        finally:
            if chrome is not None:
                chrome.close()
            cdn.close()


# ── /events across a CP restart (A15) ─────────────────────────────────────

# Installed before any page script: every EventSource the page creates is
# kept, with counts of its open, error and `state` events. dashboard.js
# keeps its EventSource in a closure; this is how the suite sees it.
EVENTSOURCE_WATCH = r"""
(() => {
  const Original = window.EventSource;
  if (!Original || Original.__wgWatched) return;
  const sources = [], counts = [];
  function Watched(url, options) {
    const es = new Original(url, options);
    const c = {url: String(url), opens: 0, errors: 0, states: 0};
    es.addEventListener('open', () => { c.opens += 1; });
    es.addEventListener('error', () => { c.errors += 1; });
    es.addEventListener('state', () => { c.states += 1; });
    sources.push(es); counts.push(c);
    return es;
  }
  Watched.prototype = Original.prototype;
  Watched.CONNECTING = 0; Watched.OPEN = 1; Watched.CLOSED = 2; Watched.__wgWatched = true;
  window.EventSource = Watched;
  window.__wgEventSources = () => counts.map((c, i) => Object.assign({}, c, {readyState: sources[i].readyState}));
})();
"""
EVENTSOURCES = "JSON.stringify(window.__wgEventSources ? window.__wgEventSources() : null)"
# The toasts on screen, in order, as dashboard.js's wgToast() made them.
TOASTS = ("JSON.stringify([...document.querySelectorAll('#wg-toasts > .wg-toast')]"
          ".map(t => ({class: t.className, text: t.textContent})))")
TOASTS_GONE = "!document.querySelector('#wg-toasts > .wg-toast')"
# wgToast() dismisses ok/info toasts after 5 s and errors after 8 s, then
# removes them 300 ms later; this is that plus margin for a loaded machine.
TOAST_DISMISS_LIMIT_S = 12
RESTART_DOWN_S = 4.0      # the CP stays down past one EventSource retry (Chrome's default retry is 3 s)
RECONNECT_LIMIT_S = 20    # the restarted CP must be streaming to the page again within this
CP_ENV = {"WITCHGRID_STALE_NODE_SECONDS": "900"}


def kill_cp(l):
    """SIGKILL, like a crash or `kill -9`: no graceful shutdown, the DB is
    left as the process had it (WAL included)."""
    l.proc.kill()
    l.proc.wait(timeout=10)
    l.proc = None


def events_restart(engine, vendor):
    with cpp.lab(engine) as l:
        cdn = Cdn(l.root, vendor)
        chrome = tab = None
        try:
            fleet = Fleet(l)
            chrome = Chrome(l.root, cdn.port)
            tab = Tab(chrome, l, l.root / "downloads")
            tab.send("Page.addScriptToEvaluateOnNewDocument", {"source": EVENTSOURCE_WATCH})
            records = []
            for index, page in enumerate(PAGES):
                tab.goto(page)
                tab.js("document.getElementById('wg-toasts')?.remove()")
                seen = tab.drain()
                _, sse = split_requests(l, seen, set())
                before = json.loads(tab.js(EVENTSOURCES))
                kill_cp(l)
                time.sleep(1.0)
                down = json.loads(tab.js(EVENTSOURCES))
                # While the CP is down the listed service crashes; the agent
                # keeps answering, so the restarted CP's first snapshot
                # carries it and the page diffs it against the snapshot it
                # held from before the restart.
                fleet.gpu.update("gpu-chat", alive=False, state="failed")
                time.sleep(RESTART_DOWN_S - 1.0)
                retrying = json.loads(tab.js(EVENTSOURCES))
                seen += tab.drain()
                l.start(port=l.port, PATH=fleet.curl.path, **CP_ENV)
                restarted = time.monotonic()
                cpp.deadline(lambda: json.loads(tab.js(EVENTSOURCES))[0]["opens"] >= 2, limit=RECONNECT_LIMIT_S)
                reconnect_s = time.monotonic() - restarted
                time.sleep(SSE_WAIT_S)
                events = tab.drain()
                seen += events
                requests, first = split_requests(l, events, set())
                polled = sorted(set(POLLED_FAST.findall((cpp.CRATE.parent / cpp.ASSET_FILES[page]).read_text())))
                after_restart = {"state_events": len(first), "pushed": first[-1] if first else None,
                                 "toast": toast_shown(action_dom(l, tab.dom()),
                                                      "✗ Service failed (crash-loop): chat-mahou on gpu"),
                                 "fast_polls_resumed": {p: p in requests["reads"] for p in polled},
                                 "left_loopback": requests["left_loopback"]}
                phases = []
                for name, toast, change in (
                        ("node registered", f"Node online: after-restart-{index}",
                         lambda: fleet.check(l.call("POST", "/register",
                                                    cpp.register_body(f"after-restart-{index}", None)))),
                        ("service recovered", "✓ Service recovered: chat-mahou on gpu",
                         lambda: fleet.gpu.update("gpu-chat", alive=True, state="running"))):
                    tab.js("document.getElementById('wg-toasts')?.remove()")
                    seen += tab.drain()
                    change()
                    time.sleep(SSE_WAIT_S)
                    phase_events = tab.drain()
                    seen += phase_events
                    phase_requests, sse_after = split_requests(l, phase_events, page_background(page))
                    dom = action_dom(l, tab.dom())
                    # Every toast the change raised, compared on both CPs here,
                    # within the 5 s dwell (the change was SSE_WAIT_S ago).
                    phases.append({"phase": name, "state_events": len(sse_after),
                                   "pushed": sse_after[-1] if sse_after else None, "toast": toast_shown(dom, toast),
                                   "toasts": json.loads(tab.js(TOASTS)),
                                   "left_loopback": phase_requests["left_loopback"]})
                if page == "/catalog":
                    # catalogBrowser reads /nodes only in init() and on its own
                    # setInterval(load, 15000). The "node registered" phase
                    # lands ~14-18 s after the page loaded, depending on how
                    # quickly the restarted CP was streaming again, so whether
                    # a 15 s tick already showed that node in the DOM below
                    # was timing, not behavior (CI run 51177820171: the Rust
                    # page had ticked first, the Hemlock page after). Run the
                    # component's own load() once after every change and wait
                    # for it and Alpine's re-render, so both CPs are compared
                    # on the catalog as of the final fleet state.
                    reloaded = tab.js("(async () => { const el = document.querySelector("
                                      "'section[x-data=\"catalogBrowser()\"]');"
                                      " await Alpine.$data(el).load(); await Alpine.nextTick(); return true; })()")
                    if reloaded is not True:
                        raise AssertionError(f"catalogBrowser reload did not complete: {reloaded!r}")
                    seen += tab.drain()
                # The page's last DOM is taken once wgToast() has dismissed the
                # phases' toasts (compared above, in `toasts`). Taken right away
                # it landed either side of the 5 s auto-dismiss: on /catalog the
                # load() above runs first, and the v0.9.7 page's "Service
                # recovered" toast had gone while the Rust page's had not.
                cpp.deadline(lambda: tab.js(TOASTS_GONE) is True, limit=TOAST_DISMISS_LIMIT_S)
                seen += tab.drain()
                exceptions = [mask_text(l, str(e["params"]["exceptionDetails"].get("text")))
                              for e in seen if e.get("method") == "Runtime.exceptionThrown"]
                sources = json.loads(tab.js(EVENTSOURCES))
                records.append({
                    "page": page, "initial_state_events": len(sse),
                    "before": [{k: s[k] for k in ("url", "opens", "readyState")} for s in before],
                    # After the kill the same EventSource is retrying, not closed.
                    "down_ready_states": [s["readyState"] for s in down + retrying],
                    "errors_while_down": [s["errors"] >= 1 for s in retrying],
                    "after": [{k: s[k] for k in ("url", "opens", "readyState")} for s in sources],
                    "reconnected_in_time": reconnect_s < RECONNECT_LIMIT_S,
                    "after_restart": after_restart, "phases": phases, "exceptions": exceptions,
                    "dom": c91_with_fresh_panels(l, tab, action_dom(l, tab.dom()))})
            return records
        finally:
            if chrome is not None:
                chrome.close()
            cdn.close()


# ── /events across navigation and the back/forward cache (C94) ────────────

# Added to the page once dashboard.js has run, so this pagehide listener
# runs after dashboard.js's: it records what the page's EventSources look
# like once the page has handled pagehide, in sessionStorage (same origin,
# same tab: the next page reads it). The pageshow listener keeps whether the
# document was shown from the back/forward cache, on the window, which a
# restored document still has.
PAGEHIDE_PROBE = r"""(() => {
  sessionStorage.removeItem('wg-pagehide');
  window.__wgShown = [];
  window.addEventListener('pagehide', (e) => sessionStorage.setItem('wg-pagehide',
    JSON.stringify({persisted: e.persisted, sources: window.__wgEventSources()})));
  window.addEventListener('pageshow', (e) => window.__wgShown.push(e.persisted));
  return true;
})()"""
PAGEHIDE_RECORD = "sessionStorage.getItem('wg-pagehide')"
BFCACHE_RESTORE_LIMIT_S = 20


def event_source_requests(events, port):
    """requestId → {"ended": method or None} of every /events EventSource
    request in these CDP events, in the order they were sent."""
    found = {}
    for event in events:
        method, params = event.get("method"), event.get("params", {})
        if method == "Network.requestWillBeSent" and params.get("type") == "EventSource":
            parts = urlsplit(params["request"]["url"])
            if parts.hostname == "127.0.0.1" and parts.port == port and parts.path == "/events":
                found.setdefault(params["requestId"], {"ended": None})
        elif method in ("Network.loadingFinished", "Network.loadingFailed"):
            if params.get("requestId") in found and found[params["requestId"]]["ended"] is None:
                found[params["requestId"]]["ended"] = method
    return found


def events_lifecycle(vendor):
    """The Rust CP only (C94). Returns a record of what happened; the test
    asserts on it."""
    with cpp.lab("rust") as l:
        cdn = Cdn(l.root, vendor)
        chrome = tab = None
        try:
            fleet = Fleet(l)
            chrome = Chrome(l.root, cdn.port, bfcache=True)
            tab = Tab(chrome, l, l.root / "downloads")
            seen = []
            tab.goto("/")
            seen += tab.drain()
            first = event_source_requests(seen, l.port)
            record = {"first_page": {"requests": len(first), "open": [i for i, r in first.items() if r["ended"] is None],
                                     "sources": json.loads(tab.js(EVENTSOURCES))}}
            old = record["first_page"]["open"][0] if len(record["first_page"]["open"]) == 1 else None
            if tab.js(PAGEHIDE_PROBE) is not True:
                raise AssertionError("pagehide probe not installed")
            tab.js("document.getElementById('wg-toasts')?.remove()")

            # Away to another dashboard page. CDP reports nothing more about
            # a document once it enters the back/forward cache, so the old
            # request's end is not visible here (see the test's docstring);
            # the old page's own pagehide record is.
            tab.goto("/catalog")
            seen += tab.drain()
            requests = event_source_requests(seen, l.port)
            record["second_page"] = {
                "new_requests": [i for i in requests if i not in first],
                "open": [i for i, r in requests.items() if r["ended"] is None and i not in first],
                "pagehide": json.loads(tab.js(PAGEHIDE_RECORD) or "null"),
                "sources": json.loads(tab.js(EVENTSOURCES))}

            # While the first page sits in the cache the chat service fails:
            # the restored page's first snapshot carries it, and with `prev`
            # reset it must not toast about it.
            fleet.gpu.update("gpu-chat", alive=False, state="failed")
            time.sleep(SSE_WAIT_S)
            seen += tab.drain()
            mark = len(seen)
            tab.js("history.back(), true")

            def back():
                seen.extend(tab.drain())
                return any(e.get("method") == "Page.frameNavigated" and not e["params"]["frame"].get("parentId")
                           for e in seen[mark:])
            cpp.deadline(back, limit=BFCACHE_RESTORE_LIMIT_S)
            navigated = [e["params"] for e in seen[mark:] if e.get("method") == "Page.frameNavigated"
                         and not e["params"]["frame"].get("parentId")][0]
            not_used = [e["params"].get("notRestoredExplanations") for e in seen[mark:]
                        if e.get("method") == "Page.backForwardCacheNotUsed"]
            restored = navigated.get("type") == "BackForwardCacheRestore"
            record["restore"] = {"restored": restored, "url": urlsplit(navigated["frame"]["url"]).path,
                                 "not_restored_explanations": not_used}
            if restored:
                def streaming():
                    sources = json.loads(tab.js(EVENTSOURCES))
                    return len(sources) == 2 and sources[1]["states"] >= 1
                with contextlib.suppress(AssertionError):
                    cpp.deadline(streaming, limit=RECONNECT_LIMIT_S)
                time.sleep(SSE_WAIT_S)
                seen += tab.drain()
                after = event_source_requests(seen[mark:], l.port)
                record["restore"].update({
                    "shown_persisted": tab.js("JSON.stringify(window.__wgShown || null)"),
                    "sources": [{k: s[k] for k in ("url", "readyState")} for s in json.loads(tab.js(EVENTSOURCES))],
                    "new_requests": len(after), "open": [i for i, r in after.items() if r["ended"] is None],
                    "toasts": json.loads(tab.js(TOASTS))})
            # Every CDP event about the first page's /events request (diagnostics).
            record["old_request_events"] = [e.get("method") for e in seen
                                            if old is not None and e.get("params", {}).get("requestId") == old]
            record["exceptions"] = [str(e["params"]["exceptionDetails"].get("text"))
                                    for e in seen if e.get("method") == "Runtime.exceptionThrown"]
            return record
        finally:
            if chrome is not None:
                chrome.close()
            cdn.close()


# ── Firefox over WebDriver BiDi (A14 part 1) ─────────────────────────────
#
# Firefox (/usr/bin/firefox) has no CDP and no --host-resolver-rules. It is
# driven over WebDriver BiDi on `--remote-debugging-port` (a stdlib
# WebSocket client below), headless, with a private profile in the lab's
# temp dir whose user.js turns off telemetry, updates, safe browsing,
# remote settings, captive-portal / connectivity checks, OCSP, DoH and
# prefetching. Every non-loopback connection goes to `LoopbackProxy`
# (network.proxy.*; loopback stays direct): CONNECT unpkg.com:443 and
# cdn.jsdelivr.net:443 are tunnelled to the loopback CDN stand-in (its
# self-signed certificate accepted by the session's acceptInsecureCerts);
# anything else is refused with 403 and recorded. Both the page's
# off-loopback requests (network.beforeRequestSent) and the proxy's refused
# list must be empty.

FIREFOX = Path("/usr/bin/firefox")
CDN_HOSTS = ("unpkg.com", "cdn.jsdelivr.net")
FIREFOX_PREFS = {
    "browser.privatebrowsing.autostart": True,
    "network.proxy.type": 1, "network.proxy.share_proxy_settings": True, "network.proxy.no_proxies_on": "",
    "network.proxy.allow_hijacking_localhost": False, "network.proxy.socks_remote_dns": True,
    "network.dns.disablePrefetch": True, "network.prefetch-next": False, "network.predictor.enabled": False,
    "network.http.speculative-parallel-limit": 0, "network.trr.mode": 5, "network.dns.native_https_query": False,
    "network.connectivity-service.enabled": False, "network.captive-portal-service.enabled": False,
    "security.OCSP.enabled": 0, "security.remote_settings.crlite_filters.enabled": False,
    "security.remote_settings.intermediates.enabled": False, "security.certerrors.mitm.priming.enabled": False,
    "browser.safebrowsing.malware.enabled": False, "browser.safebrowsing.phishing.enabled": False,
    "browser.safebrowsing.downloads.enabled": False, "browser.safebrowsing.downloads.remote.enabled": False,
    "browser.safebrowsing.blockedURIs.enabled": False, "browser.safebrowsing.update.enabled": False,
    "browser.safebrowsing.provider.google.updateURL": "", "browser.safebrowsing.provider.google4.updateURL": "",
    "browser.safebrowsing.provider.mozilla.updateURL": "",
    "toolkit.telemetry.enabled": False, "toolkit.telemetry.unified": False, "toolkit.telemetry.server": "",
    "toolkit.telemetry.archive.enabled": False, "toolkit.telemetry.shutdownPingSender.enabled": False,
    "toolkit.telemetry.firstShutdownPing.enabled": False, "toolkit.telemetry.newProfilePing.enabled": False,
    "toolkit.telemetry.updatePing.enabled": False, "toolkit.telemetry.bhrPing.enabled": False,
    "datareporting.healthreport.uploadEnabled": False, "datareporting.policy.dataSubmissionEnabled": False,
    "datareporting.usage.uploadEnabled": False, "browser.ping-centre.telemetry": False,
    "app.update.enabled": False, "app.update.auto": False, "app.update.disabledForTesting": True,
    "app.update.checkInstallTime": False, "app.normandy.enabled": False, "app.normandy.api_url": "",
    "app.shield.optoutstudies.enabled": False, "messaging-system.rsexperimentloader.enabled": False,
    "extensions.update.enabled": False, "extensions.update.autoUpdateDefault": False,
    "extensions.getAddons.cache.enabled": False, "extensions.blocklist.enabled": False,
    "extensions.systemAddon.update.enabled": False, "extensions.systemAddon.update.url": "",
    "services.settings.server": "data:,#remote-settings-dummy/v1", "services.sync.enabled": False,
    "identity.fxaccounts.enabled": False, "browser.region.update.enabled": False, "browser.region.network.url": "",
    "browser.search.update": False, "browser.search.geoip.url": "", "geo.enabled": False, "geo.provider.network.url": "",
    "media.gmp-manager.url": "", "media.gmp-manager.updateEnabled": False, "media.gmp-provider.enabled": False,
    "media.gmp-widevinecdm.visible": False, "media.gmp-gmpopenh264.visible": False, "media.gmp-gmpopenh264.enabled": False, "media.gmp-widevinecdm.enabled": False,
    "media.eme.enabled": False, "browser.shell.checkDefaultBrowser": False,
    "browser.startup.homepage_override.mstone": "ignore", "browser.startup.page": 0,
    "browser.startup.homepage": "about:blank", "browser.newtabpage.enabled": False,
    "browser.newtabpage.activity-stream.feeds.telemetry": False, "browser.newtabpage.activity-stream.telemetry": False,
    "browser.newtabpage.activity-stream.feeds.section.topstories": False,
    "browser.newtabpage.activity-stream.feeds.system.topstories": False,
    "browser.newtabpage.activity-stream.feeds.snippets": False, "browser.aboutwelcome.enabled": False,
    "browser.discovery.enabled": False, "browser.uitour.enabled": False, "browser.translations.enable": False,
    "browser.ml.enable": False, "dom.push.enabled": False, "dom.push.connection.enabled": False,
    "dom.push.serverURL": "", "network.cookie.cookieBehavior": 0, "privacy.trackingprotection.enabled": False,
    "browser.contentblocking.category": "custom", "browser.vpn_promo.enabled": False,
    "browser.topsites.contile.enabled": False, "browser.urlbar.suggest.quicksuggest.sponsored": False,
    "browser.urlbar.quicksuggest.enabled": False, "browser.sessionstore.resume_from_crash": False,
    "toolkit.startup.max_resumed_crashes": -1, "browser.tabs.warnOnClose": False,
    "datareporting.healthreport.service.enabled": False, "breakpad.reportURL": "",
    "browser.crashReports.unsubmittedCheck.autoSubmit2": False, "network.http.http3.enable": False,
}


class LoopbackProxyHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_CONNECT(self):
        host, _, port = self.path.rpartition(":")
        server = self.server
        allowed = host in CDN_HOSTS and port == "443"
        with server.lock:
            (server.tunnelled if allowed else server.refused).append(self.path)
        if not allowed:
            self.send_error(403, "loopback-only test proxy")
            return
        upstream = socket.create_connection(("127.0.0.1", server.cdn_port), timeout=30)
        self.send_response(200, "Connection Established")
        self.end_headers()
        self.wfile.flush()
        client = self.connection
        done = threading.Event()

        def pump(source, sink):
            try:
                while not done.is_set():
                    data = source.recv(65536)
                    if not data:
                        break
                    sink.sendall(data)
            except OSError:
                pass
            finally:
                done.set()
                for sock in (source, sink):
                    with contextlib.suppress(OSError):
                        sock.shutdown(socket.SHUT_RDWR)
        other = threading.Thread(target=pump, args=(upstream, client), daemon=True)
        other.start()
        pump(client, upstream)
        other.join(timeout=5)
        upstream.close()
        self.close_connection = True

    def refuse(self):
        with self.server.lock:
            self.server.refused.append(f"{self.command} {self.path}")
        self.send_error(403, "loopback-only test proxy")

    do_GET = do_POST = do_PUT = do_HEAD = do_OPTIONS = do_DELETE = do_PATCH = refuse

    def log_message(self, *args):
        pass


class LoopbackProxy:
    def __init__(self, cdn_port):
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), LoopbackProxyHandler)
        self.server.daemon_threads = True
        self.server.lock = threading.Lock()
        self.server.tunnelled, self.server.refused = [], []
        self.server.cdn_port = cdn_port
        self.port = self.server.server_port
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def seen(self):
        with self.server.lock:
            return {"tunnelled": sorted(set(self.server.tunnelled)), "refused": sorted(set(self.server.refused))}

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


class WebSocket:
    """A minimal RFC 6455 client (text frames, ping/pong, close), enough
    for WebDriver BiDi on loopback."""

    def __init__(self, port, path):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=30)
        key = base64.b64encode(os.urandom(16)).decode()
        self.sock.sendall((f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n"
                           f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n")
                          .encode())
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise AssertionError(f"BiDi handshake closed: {head!r}")
            head += chunk
        head, self.buffer = head.split(b"\r\n\r\n", 1)
        lines = head.decode("latin-1").split("\r\n")
        if " 101 " not in lines[0] + " ":
            raise AssertionError(f"BiDi handshake refused: {lines[0]}")
        accept = base64.b64encode(hashlib.sha1((key + WS_GUID).encode()).digest()).decode()
        if not any(line.lower() == f"sec-websocket-accept: {accept}".lower() for line in lines[1:]):
            raise AssertionError("BiDi handshake: bad Sec-WebSocket-Accept")
        self.sock.settimeout(None)
        self.write_lock = threading.Lock()

    def _frame(self, opcode, payload):
        header = bytes([0x80 | opcode])
        n = len(payload)
        if n < 126:
            header += bytes([0x80 | n])
        elif n < 1 << 16:
            header += bytes([0x80 | 126]) + n.to_bytes(2, "big")
        else:
            header += bytes([0x80 | 127]) + n.to_bytes(8, "big")
        mask = os.urandom(4)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        with self.write_lock:
            self.sock.sendall(header + mask + masked)

    def send(self, text):
        self._frame(0x1, text.encode())

    def _exactly(self, n):
        while len(self.buffer) < n:
            chunk = self.sock.recv(1 << 16)
            if not chunk:
                raise EOFError
            self.buffer += chunk
        out, self.buffer = self.buffer[:n], self.buffer[n:]
        return out

    def recv(self):
        """The next text message, or None once the peer closes."""
        message = b""
        while True:
            try:
                b0, b1 = self._exactly(2)
                n = b1 & 0x7F
                if n == 126:
                    n = int.from_bytes(self._exactly(2), "big")
                elif n == 127:
                    n = int.from_bytes(self._exactly(8), "big")
                mask = self._exactly(4) if b1 & 0x80 else None
                payload = self._exactly(n)
            except (EOFError, OSError):
                return None
            if mask:
                payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
            opcode = b0 & 0x0F
            if opcode == 0x8:
                return None
            if opcode == 0x9:
                self._frame(0xA, payload)
                continue
            if opcode in (0x1, 0x2, 0x0):
                message += payload
                if b0 & 0x80:
                    return message.decode()

    def close(self):
        with contextlib.suppress(OSError):
            self._frame(0x8, b"")
        with contextlib.suppress(OSError):
            self.sock.close()


BIDI_LISTENING = re.compile(rb"WebDriver BiDi listening on ws://127\.0\.0\.1:(\d+)")


class Firefox:
    def __init__(self, root, proxy_port):
        self.profile = root / "firefox-profile"
        self.profile.mkdir(mode=0o700)
        prefs = dict(FIREFOX_PREFS, **{"network.proxy.http": "127.0.0.1", "network.proxy.http_port": proxy_port,
                                       "network.proxy.ssl": "127.0.0.1", "network.proxy.ssl_port": proxy_port})
        (self.profile / "user.js").write_text("".join(f"user_pref({json.dumps(k)}, {json.dumps(v)});\n"
                                                      for k, v in prefs.items()))
        home = root / "firefox-home"
        home.mkdir(mode=0o700)
        env = {"HOME": str(home), "PATH": "/usr/bin:/bin", "LANG": "C", "TMPDIR": str(root),
               "XDG_CONFIG_HOME": str(home), "XDG_CACHE_HOME": str(home), "XDG_DATA_HOME": str(home),
               "MOZ_CRASHREPORTER_DISABLE": "1", "MOZ_HEADLESS": "1",
               # Release builds honour services.settings.server only with this set.
               "MOZ_REMOTE_SETTINGS_DEVTOOLS": "1"}
        self.log_path = root / "firefox.log"
        self.log = self.log_path.open("wb")
        self.proc = subprocess.Popen([str(FIREFOX), "--headless", "--no-remote", "--profile", str(self.profile),
                                      "--remote-debugging-port", "0", "--remote-allow-hosts", "127.0.0.1",
                                      "about:blank"],
                                     env=env, cwd=root, stdin=subprocess.DEVNULL, stdout=self.log, stderr=self.log,
                                     start_new_session=True)

        def listening():
            if self.proc.poll() is not None:
                raise AssertionError(f"Firefox exited early: {self.log_path.read_bytes()[-2000:]!r}")
            match = BIDI_LISTENING.search(self.log_path.read_bytes())
            return int(match.group(1)) if match else None
        port = cpp.deadline(listening, limit=60)
        self.ws = WebSocket(port, "/session")
        self.next_id = 0
        self.replies, self.events = {}, []
        self.cond = threading.Condition()
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()
        self.send("session.new", {"capabilities": {"alwaysMatch": {"acceptInsecureCerts": True}}})
        self.send("session.subscribe", {"events": ["network.beforeRequestSent", "network.responseCompleted",
                                                   "network.fetchError", "log.entryAdded", "browsingContext.load"]})
        # BiDi has no EventSource message event: count the page's /events
        # frames with the same watch the Chrome tests install (PageReady).
        self.send("script.addPreloadScript", {"functionDeclaration": "() => {" + EVENTSOURCE_WATCH + "}"})

    def read(self):
        while True:
            raw = self.ws.recv()
            with self.cond:
                if raw is None:
                    self.replies[None] = "closed"
                    self.cond.notify_all()
                    return
                message = json.loads(raw)
                if message.get("type") == "event":
                    self.events.append(message)
                elif "id" in message:
                    self.replies[message["id"]] = message
                self.cond.notify_all()

    def send(self, method, params=None, *, timeout=60):
        with self.cond:
            self.next_id += 1
            ident = self.next_id
        self.ws.send(json.dumps({"id": ident, "method": method, "params": params or {}}))
        expires = time.monotonic() + timeout
        with self.cond:
            while ident not in self.replies:
                if None in self.replies:
                    raise AssertionError(f"Firefox closed the BiDi session during {method}")
                left = expires - time.monotonic()
                if left <= 0:
                    raise AssertionError(f"BiDi {method} timed out")
                self.cond.wait(left)
            reply = self.replies.pop(ident)
        if reply.get("type") == "error":
            raise AssertionError(f"BiDi {method}: {reply.get('error')}: {reply.get('message')}")
        return reply.get("result", {})

    def drain(self, context):
        def mine(event):
            params = event.get("params", {})
            return (params.get("context") or params.get("source", {}).get("context")) == context
        with self.cond:
            taken = [e for e in self.events if mine(e)]
            self.events = [e for e in self.events if not mine(e)]
        return taken

    @staticmethod
    def as_cdp(events):
        """BiDi events in the CDP shape page_record() reads: requests and
        uncaught JavaScript errors (log.entryAdded type `javascript`)."""
        out = []
        for event in events:
            params = event["params"]
            if event["method"] == "network.beforeRequestSent":
                out.append({"method": "Network.requestWillBeSent", "params": {"request": {
                    "url": params["request"]["url"], "method": params["request"]["method"]}}})
            elif event["method"] == "log.entryAdded" and params.get("type") == "javascript":
                out.append({"method": "Runtime.exceptionThrown", "params": {"exceptionDetails": {
                    "text": params.get("text")}}})
        return out

    def evaluate(self, context, expression):
        reply = self.send("script.evaluate", {"expression": expression, "target": {"context": context},
                                              "awaitPromise": False})
        if reply.get("type") != "success":
            raise AssertionError(f"Firefox evaluate failed: {reply}")
        return reply["result"].get("value")

    def visit(self, url, polled=()):
        """Open `url` in a fresh tab; once it is ready (the PageReady
        conditions: load event, first /events `state` frame, each of
        `polled` requested twice) and quiet, return (DOM, events)."""
        context = self.send("browsingContext.create", {"type": "tab"})["context"]
        try:
            port = urlsplit(url).port
            events, net = [], NetworkQuiet(port)

            def pull():
                new = self.drain(context)
                net.feed_bidi(new)
                events.extend(new)

            def ready():
                pull()
                if not any(e["method"] == "browsingContext.load" and e["params"].get("url") == url for e in events):
                    return False
                paths = [urlsplit(e["params"]["request"]["url"]) for e in events
                         if e["method"] == "network.beforeRequestSent"]
                if any(sum(1 for u in paths if u.hostname == "127.0.0.1" and u.port == port and u.path == p) < 2
                       for p in polled):
                    return False
                sources = json.loads(self.evaluate(context, EVENTSOURCES) or "null") or []
                return bool(sources) and (sources[0]["states"] >= 1 or sources[0]["readyState"] == 2)
            self.send("browsingContext.navigate", {"context": context, "url": url, "wait": "none"})
            cpp.deadline(ready, limit=PAGE_READY_LIMIT_S)
            net.wait(pull)
            reply = self.send("script.evaluate", {"expression": DOM_SNAPSHOT,
                                                  "target": {"context": context}, "awaitPromise": False})
            if reply.get("type") != "success":
                raise AssertionError(f"Firefox evaluate failed: {reply}")
            return reply["result"]["value"], self.as_cdp(events + self.drain(context))
        finally:
            self.send("browsingContext.close", {"context": context})

    def close(self):
        with contextlib.suppress(AssertionError, OSError):
            self.send("browser.close", timeout=10)
        self.ws.close()
        with contextlib.suppress(subprocess.TimeoutExpired):
            self.proc.wait(timeout=15)
        with contextlib.suppress(ProcessLookupError):
            os.killpg(self.proc.pid, signal.SIGKILL)
        with contextlib.suppress(subprocess.TimeoutExpired):
            self.proc.wait(timeout=5)
        left = subprocess.run(["pgrep", "-f", str(self.profile)], capture_output=True, text=True)
        for pid in left.stdout.split():
            with contextlib.suppress(ProcessLookupError):
                os.kill(int(pid), signal.SIGKILL)
        self.log.close()


def firefox_browse(engine, vendor):
    with cpp.lab(engine) as l:
        cdn = Cdn(l.root, vendor)
        proxy = LoopbackProxy(cdn.port)
        firefox = None
        try:
            l.start(WITCHGRID_STALE_NODE_SECONDS="900")
            steps, fakes = cpp.dashboard_fleet(l)
            l.execute("update nodes set last_seen_at = datetime('now', '-100000 seconds') where node_id = 'old'")
            firefox = Firefox(l.root, proxy.port)
            records = []
            for page in PAGES:
                dom, events = firefox.visit(f"http://127.0.0.1:{l.port}{page}", polled_fast(page))
                records.append(page_record(l, page, dom, events))
            with cdn.server.lock:
                records.append({"cdn_requests": sorted(set(cdn.server.seen))})
            records.append({"agent_paths": {f.name: sorted({r["path"] for r in f.log()}) for f in fakes}})
            firefox.close()
            firefox = None
            records.append({"proxy": proxy.seen()})
            return records
        finally:
            if firefox is not None:
                firefox.close()
            proxy.close()
            cdn.close()


def pico_pages(engine, vendor):
    with cpp.lab(engine) as l:
        cdn = Cdn(l.root, vendor)
        chrome = None
        try:
            l.start()
            chrome = Chrome(l.root, cdn.port)
            records = []
            probe = ("JSON.stringify({link: [...document.querySelectorAll('link[rel=stylesheet]')].map(e => e.href),"
                     " spacing: getComputedStyle(document.documentElement).getPropertyValue('--pico-spacing').trim(),"
                     " sans: getComputedStyle(document.documentElement)"
                     ".getPropertyValue('--pico-font-family-sans-serif').trim().split(',')[0],"
                     " radius: getComputedStyle(document.documentElement)"
                     ".getPropertyValue('--pico-border-radius').trim()})")
            for page in PAGES:
                target = chrome.send("Target.createTarget", {"url": "about:blank"})["targetId"]
                session = chrome.send("Target.attachToTarget", {"targetId": target, "flatten": True})["sessionId"]
                try:
                    for domain in ("Network", "Runtime", "Page"):
                        chrome.send(f"{domain}.enable", session=session)
                    chrome.send("Page.navigate", {"url": f"http://127.0.0.1:{l.port}{page}"}, session)
                    # The load event waits for the stylesheets (Pico included).
                    seen = []

                    def loaded():
                        seen.extend(chrome.drain(session))
                        return any(e.get("method") == "Page.loadEventFired" for e in seen)
                    cpp.deadline(loaded, limit=PAGE_READY_LIMIT_S)
                    value = chrome.send("Runtime.evaluate", {"expression": probe, "returnByValue": True},
                                        session)["result"]["value"]
                    statuses = sorted({(e["params"]["response"]["url"], e["params"]["response"]["status"],
                                        e["params"]["response"]["mimeType"])
                                       for e in seen + chrome.drain(session)
                                       if e.get("method") == "Network.responseReceived"
                                       and "pico" in e["params"]["response"]["url"]})
                    computed = json.loads(value)
                    computed["link"] = [h.replace(f"http://127.0.0.1:{l.port}/", "<cp>/") for h in computed["link"]]
                    records.append({"page": page, "computed": computed,
                                    "pico_responses": [list(s) for s in statuses]})
                finally:
                    chrome.send("Target.closeTarget", {"targetId": target})
            return records
        finally:
            if chrome is not None:
                chrome.close()
            cdn.close()


def on_both(run, *args, **kwargs):
    """Run `run(engine, *args, **kwargs)` for both engines at once (each has its own
    CP, fakes and Chrome); re-raise the first failure."""
    results, errors = {}, {}

    def one(engine):
        try:
            results[engine] = run(engine, *args, **kwargs)
        except BaseException as exc:  # noqa: BLE001 - re-raised below
            errors[engine] = exc
    threads = [threading.Thread(target=one, args=(engine,)) for engine in cpp.ENGINES]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    for engine in cpp.ENGINES:
        if engine in errors:
            raise AssertionError(f"{engine} run failed: {errors[engine]!r}") from errors[engine]
    return results


def require_browser_run(case):
    vendor = vendor_dir()
    if vendor is None:
        case.skipTest(f"{VENDOR_ENV} is not set: point it at a directory holding htmx 2.0.4, alpinejs 3.14.3 and "
                      "Pico 2.1.1 (loaded from unpkg.com and cdn.jsdelivr.net by every dashboard page); the suite "
                      "does not download them")
    if not CHROME.is_file():
        case.skipTest(f"{CHROME} not installed")
    return vendor


# ── v0.9.7 vs Rust: the semantic comparison ───────────────────────────────
#
# Each test builds one record list per engine and compares them with
# semantic_dom.record_differences (v0.9.7 = expected): DOMs as normalized
# trees, everything else as JSON values under semantic_http's rules
# (same keys, same JSON types, equal values; nothing volatile, because the
# builders mask run-specific values at receipt; error text compared).
# Lists keep their order except AGENT_UNORDERED. A failure lists every
# difference as a path plus both values.

# The requests each fake agent received during an action: the CP fans out
# to agents concurrently, so arrival order is not behavior (multiset).
# Everything else is ordered: writes in the order the user made them; CP
# reads, cdn and agent path lists are sorted sets by construction; dialogs,
# exceptions and workload requests follow the one sequential flow that
# caused them; CP state lists come from the CP in its own (v0.9.7-defined)
# order, which cp_parity.py compares ordered too.
AGENT_UNORDERED = ("*.agents.*",)


def status_views(record):
    """A record with its HTTP status fields (top-level keys only, so a JSON
    "status" inside CP state stays exact) as semantic_dom.status_view:
    class, exact for 401."""
    if not isinstance(record, dict):
        return record
    out = dict(record)
    if type(out.get("status")) is int:
        out["status"] = sdom.status_view(out["status"])
    if "write_statuses" in out:
        out["write_statuses"] = [[m, p, sdom.status_view(c)] for m, p, c in out["write_statuses"]]
    if "statuses" in out:
        out["statuses"] = {path: sorted({sdom.status_view(c) for c in codes}, key=str)
                           for path, codes in out["statuses"].items()}
    if "pico_responses" in out:
        out["pico_responses"] = [[href, sdom.status_view(c), mime] for href, c, mime in out["pico_responses"]]
    return out


# Fixed release defect C75 (#56; rust-agent/DEVIATIONS.md, rust-cp/PARITY.md
# "Fixed release defects"): /api/catalog lists only the models of nodes with
# an agent URL and a current heartbeat. dashboard_fleet's stale `old` holds
# the only copy of `relic`, so v0.9.7's catalog page shows it (a row whose
# delete cannot reach the agent) and counts it, and the deploy page offers it
# as a model to deploy; Rust's pages do not.
C75_STALE_MODEL = "relic"


def c75_stale_model_spots(tree, page):
    """(parent, child) pairs of `tree` showing C75_STALE_MODEL on `page`:
    the catalog row (details.proc-item) or the deploy model option."""
    found = []

    def walk(node):
        for child in node.children:
            if isinstance(child, str):
                continue
            words = child.text().split()
            if page == "/catalog" and child.tag == "details" and "proc-item" in child.attrs.get("class", "").split() \
                    and words[:1] == [C75_STALE_MODEL]:
                found.append((node, child))
            elif page == "/deploy" and child.tag == "option" and child.attrs.get(":value") == "m.alias" \
                    and words[:2] == [C75_STALE_MODEL, "·"]:
                found.append((node, child))
            else:
                walk(child)
    walk(tree)
    return found


def c75_catalog_count(tree):
    """The catalog page's "<shown> / <total>" text node: (parent, index)."""
    out = []

    def walk(node, in_controls):
        for index, child in enumerate(node.children):
            if isinstance(child, str):
                if in_controls and node.tag == "span" and re.fullmatch(r"\d+ / \d+", child):
                    out.append((node, index))
                continue
            walk(child, in_controls or "catalog-controls" in child.attrs.get("class", "").split())
    walk(tree, False)
    return out


def c75_drop_stale_model(case, records, rendered):
    """Assert C75 per engine on the /catalog and /deploy page records, then
    take the release's stale-model row, option and count out of its tree so
    the rest of each page is compared as before. `rendered`: Alpine ran
    (the vendored run), so the release must show the model."""
    for engine in cpp.ENGINES:
        for record in records[engine]:
            page = record.get("page")
            if page not in ("/catalog", "/deploy"):
                continue
            spots = c75_stale_model_spots(record["dom"], page)
            if engine == "rust":
                case.assertEqual(spots, [], (engine, page))
                continue
            case.assertEqual(len(spots), 1 if rendered else 0, (engine, page))
            for parent, child in spots:
                parent.children = [c for c in parent.children if c is not child]
                if page == "/catalog":
                    (count, index), = c75_catalog_count(record["dom"])
                    shown, total = (int(n) for n in count.children[index].split(" / "))
                    count.children[index] = f"{shown - 1} / {total - 1}"


# Fixed release defect C77 (#43; rust-agent/DEVIATIONS.md, rust-cp/PARITY.md
# "Fixed release defects", rust-cp/src/llama.rs proxy_request_head and
# without_secret): /v1/llama forwards the client's end-to-end request headers
# in order, minus hop-by-hop fields (HOP_BY_HOP, proxy-*, whatever Connection
# lists), Content-Length (recomputed), Expect, Authorization, `_auth_token`
# cookie pairs and any field carrying the shared secret; Host names the
# workload; the CP adds no Origin/User-Agent/cache fields of its own. v0.9.7
# sends a fixed head whatever the browser sent. The testPrompt completion
# (utilities page) is the dashboard's one proxied request, so its workload
# headers are pinned per engine and the rest of each request stays compared.
C77_PROXIED = {"a_utilities_prompt", "e_prompt_upstream_500"}
C77_PROXIED_REQUEST = "POST /completion"
# The release's whole compared head (parse_request: lower-case, sorted,
# without Date/Content-Length/framing), exactly as v0.9.7 sends it.
C77_RELEASE_HEADERS = [["cache-control", "no-cache"], ["content-type", "application/json"],
                       ["host", "127.0.0.1"], ["origin", "http://127.0.0.1"], ["pragma", "no-cache"]]
# Rust: every field name, with its exact value where the value is
# deterministic (masked ports included), None where it is the browser's
# volatile build/version string (presence only).
C77_RUST_HEADERS = {
    # The release's semantic content: same body type, Host and Origin.
    "content-type": "application/json",
    "host": "127.0.0.1:<port:w-chat>",          # the workload's authority (v0.9.7 drops the port)
    "origin": "http://127.0.0.1:<port:cp>",     # the browser's (v0.9.7 makes up its own)
    # The browser's fetch, forwarded.
    "accept": "*/*",
    "accept-encoding": None,
    "accept-language": None,
    "referer": "http://127.0.0.1:<port:cp>/utilities",
    "sec-ch-ua": None,
    "sec-ch-ua-mobile": "?0",
    "sec-ch-ua-platform": '"Linux"',
    "sec-fetch-dest": "empty",
    "sec-fetch-mode": "cors",
    "sec-fetch-site": "same-origin",
    "user-agent": None,
}
# Never forwarded (llama.rs HOP_BY_HOP + is_hop_by_hop, without_secret,
# proxy_request_head), and the release's own cache fields, which the browser
# did not send and the Rust CP does not add.
C77_RUST_NEVER = ("connection", "keep-alive", "proxy-connection", "proxy-authorization", "proxy-authenticate",
                  "te", "trailer", "transfer-encoding", "upgrade", "expect", "authorization", "cookie",
                  "cache-control", "pragma")


def c77_split_workload_headers(case, records):
    """Assert C77 #43 per engine on the proxied testPrompt request(s), then
    give the Rust request the release's headers so every other field (the
    request line, body, the other requests) is compared as before. Returns
    the number of requests split per engine."""
    split = {}
    for engine in cpp.ENGINES:
        split[engine] = 0
        for record in records[engine]:
            if record.get("scenario") not in C77_PROXIED:
                continue
            for request in record.get("workloads", {}).get("chat", []):
                if request["request"] != C77_PROXIED_REQUEST:
                    continue
                where = (engine, record["scenario"], request["request"])
                headers = request["headers"]
                split[engine] += 1
                if engine == "hemlock":
                    case.assertEqual(headers, C77_RELEASE_HEADERS, where)
                    continue
                names = [name for name, _ in headers]
                case.assertEqual(len(names), len(set(names)), (where, "a field sent twice", headers))
                got = dict(headers)
                case.assertEqual(sorted(got), sorted(C77_RUST_HEADERS), (where, headers))
                for name, value in C77_RUST_HEADERS.items():
                    if value is None:
                        case.assertTrue(got[name], (where, name, "empty"))
                    else:
                        case.assertEqual(got[name], value, (where, name))
                # The browser's own User-Agent, not one of the CP's (v0.9.7: hemlock/1.0).
                case.assertIn("HeadlessChrome/", got["user-agent"], where)
                for name in C77_RUST_NEVER:
                    case.assertNotIn(name, got, (where, "must not be forwarded"))
                case.assertFalse([n for n in got if n.startswith("proxy-")], where)
                case.assertFalse([h for h in headers if cpp.SECRET in h[1] or "_auth_token" in h[1]
                                  or h[1].lower().startswith("bearer")], (where, "credential forwarded"))
                request["headers"] = C77_RELEASE_HEADERS
    return split


# Fixed release defect C87 (#63; rust-agent/DEVIATIONS.md, rust-cp/PARITY.md
# "Fixed release defects", rust-cp/src/http.rs find_route): dashboard pages
# match on the path before the query. a_catalog_hf_pull_and_profile ends on
# the catalog's "+ create profile for …" link: v0.9.7 answers it 404 (Chrome
# shows the JSON), Rust serves the profiles page, whose editor opens
# prefilled from the query.
C87_HANDOFF = "a_catalog_hf_pull_and_profile"
C87_TARGET = ("/profiles?prefill_alias=mahou-q4_k_m&prefill_hf_file=Mahou-Q4_K_M.gguf"
              "&prefill_hf_repo=bartowski%2FMahou-GGUF")
# What each engine's tab requests from the CP after the click.
C87_RELEASE_READS = sorted(["/favicon.ico", C87_TARGET])
C87_RUST_READS = sorted([C87_TARGET, "/api/config", "/api/profile-aliases", "/assets/dashboard.js",
                         "/assets/logo.svg", "/assets/styles.css", "/healthz", "/ui/capabilities",
                         "/ui/profiles", "/ui/stats"])
# The editor's fields openPrefilled fills from the query (dashboard.js; the
# name is the alias with characters outside [a-z0-9-] turned into "-").
C87_PREFILLED = {"name": "mahou-q4-k-m", "hf_repo": "bartowski/Mahou-GGUF", "hf_file": "Mahou-Q4_K_M.gguf"}


def c87_walk(node, ancestors=()):
    """(element, ancestors) for every element of a semantic_dom tree."""
    for child in node.children:
        if isinstance(child, str):
            continue
        yield child, ancestors + (node,)
        yield from c87_walk(child, ancestors + (node,))


def c87_split_prefill_handoff(case, records):
    """Assert C87 #63 per engine on the hand-off record, then give the Rust
    record the release's DOM and reads and drop the profiles page's agent
    reads (its /ui/capabilities fan-out) so everything else (writes,
    dialogs, the other agent requests, CP state, exceptions) is compared as
    before. Returns the number of records split per engine."""
    split = {}
    handoff = {}
    for engine in cpp.ENGINES:
        found = [r for r in records[engine] if r.get("scenario") == C87_HANDOFF]
        split[engine] = len(found)
        if len(found) != 1:
            continue
        record = handoff[engine] = found[0]
        case.assertEqual(record["exceptions"], [], engine)
        if engine == "hemlock":
            case.assertEqual(record["reads"], C87_RELEASE_READS, engine)
            body = [e for e, _ in c87_walk(record["dom"]) if e.tag == "body"]
            case.assertEqual(len(body), 1, engine)
            case.assertIn('{"error":"not found"}', body[0].text(), engine)
            continue
        case.assertEqual(record["reads"], C87_RUST_READS, engine)
        values = {}
        for element, ancestors in c87_walk(record["dom"]):
            model = element.attrs.get("x-model")
            if element.tag == "input" and model in C87_PREFILLED:
                backdrops = [a for a in ancestors if "modal-backdrop" in a.attrs.get("class", "").split()]
                values.setdefault(model, []).append(
                    (element.attrs.get("data-wg-value"),
                     bool(backdrops) and all("none" not in a.attrs.get("style", "") for a in backdrops)))
        # The profile editor (the first modal with these fields) is open,
        # filled from the query.
        for model, value in C87_PREFILLED.items():
            case.assertIn((value, True), values.get(model, []), (engine, model, values))
        for name, entries in record["agents"].items():
            extra = [e for e in entries if (e["method"], e["path"]) == ("GET", "/capabilities")]
            case.assertTrue(extra, (engine, name, "the profiles page's /ui/capabilities fan-out"))
    case.assertEqual(sorted(handoff), sorted(cpp.ENGINES))
    release, rust = handoff["hemlock"], handoff["rust"]
    for name, entries in rust["agents"].items():
        rust["agents"][name] = [e for e in entries if (e["method"], e["path"]) != ("GET", "/capabilities")
                                or e in release["agents"].get(name, [])]
    rust["dom"], rust["reads"] = release["dom"], release["reads"]
    return split


# Fixed release defects C91 (#61, #62; rust-agent/DEVIATIONS.md, rust-cp/PARITY.md
# "Fixed release defects"). The Rust CP serves the dashboard with:
# - #62: the live panels (LIVE_PANELS) declare `hx-trigger="load, every 30s,
#   wg-refresh"` and the scripts fire `wg-refresh` (wgRefreshPanel) where
#   v0.9.7 fired `load`, which htmx 2.0.4 does not listen for: the panels are
#   requested on every /events push and after a stop, auto-restart toggle,
#   unmanaged kill or deploy spawn, not only at their 30 s poll;
# - #61: the node pickers (spawn form, deploy, bench, HF pull and copy-to
#   targets) and the /ui/missing pull targets offer only live nodes (the
#   planner's node_is_live; GET /ui/targets for the pickers, not a release
#   route): spawn pickers the nodes the planner places on (an agent URL,
#   state active, a fresh heartbeat), pull pickers those /models/distribute
#   and /models/pull_hf accept (the same, draining allowed). Of
#   dashboard_fleet's nodes the release alone offers the stale `old` and the
#   URL-less `bare` (cpp.C91_NOT_TARGETS), and for a spawn the draining `cpu`
#   too (cpp.C91_NOT_SPAWN_TARGETS); every other node is offered by both,
#   and every node is still drawn where it was.
# c91_normalize asserts each per engine, then takes the difference out of
# the Rust record (the release's trigger value, reads and statuses without
# the C91 requests) or the release's (the non-target options), so everything
# else is compared as before. What the live panels show after pushes and
# actions is compared as of the same moment on both CPs: c91_refresh_panels
# requests them on both before such a DOM is taken.
C91_TRIGGER = "load, every 30s, wg-refresh"
C91_RELEASE_TRIGGER = "load, every 30s"
C91_TARGETS = "/ui/targets"
C91_FETCH_LITERALS = {C91_TARGETS}
# Pages whose pickers ask /ui/targets as Alpine initializes them.
C91_PICKER_PAGES = ("/", "/catalog", "/bench", "/utilities", "/deploy")
# The panel each scenario's own action refreshes on Rust (stopService,
# toggleAutoRestart, killUnmanaged, deployFlow's spawn); v0.9.7 requests
# nothing there.
C91_DIRECT_REFRESH = {
    "a_index_banner_stop": "/ui/services", "a_index_services_stop": "/ui/services",
    "a_index_node_card_stop": "/ui/services", "a_index_auto_restart": "/ui/nodes",
    "a_index_kill": "/ui/nodes", "a_deploy": "/ui/services",
}
C91_REFRESH_PANELS = r"""(async () => {
  if (!window.htmx) return 0;
  const panels = [...document.querySelectorAll(
    '[hx-get="/ui/services"],[hx-get="/ui/nodes"],[hx-get="/ui/stats"]')];
  await Promise.all(panels.map((el) => htmx.ajax('GET', el.getAttribute('hx-get'),
    {source: el, target: el, swap: 'innerHTML'}).catch(() => null)));
  return panels.length;
})()"""
C91_REFRESH_SETTLE_S = 0.5   # Alpine initializes the swapped-in fragments


def c91_refresh_panels(tab):
    """Request every live panel of the tab's page once (the panel's own GET
    and swap, through htmx) on either CP, after its traffic is quiet (htmx
    drops a request on an element with one in flight)."""
    tab.quiet()
    tab.js(C91_REFRESH_PANELS)
    time.sleep(C91_REFRESH_SETTLE_S)


def c91_with_fresh_panels(l, tab, dom):
    """`dom` (an action_dom tree just taken) with each live panel's content
    replaced by what it shows once c91_refresh_panels has requested it
    again; everything else (toasts included) stays as first taken."""
    c91_refresh_panels(tab)
    fresh = action_dom(l, tab.dom())
    old = [e for e, _ in c91_elements(dom) if e.attrs.get("hx-get") in LIVE_PANELS]
    new = [e for e, _ in c91_elements(fresh) if e.attrs.get("hx-get") in LIVE_PANELS]
    if [e.attrs["hx-get"] for e in old] != [e.attrs["hx-get"] for e in new]:
        raise AssertionError(f"live panels changed while refreshed: {old} / {new}")
    for before, after in zip(old, new):
        before.children = after.children
    return dom


def c91_elements(node, ancestors=()):
    for child in node.children:
        if isinstance(child, str):
            continue
        yield child, ancestors + (node,)
        yield from c91_elements(child, ancestors + (node,))


def c91_triggers(case, engine, tree, where):
    """#62 on one DOM tree: every live panel carries C91_TRIGGER on Rust and
    the release's value on v0.9.7; Rust's is given the release's value."""
    for element, _ in c91_elements(tree):
        if element.attrs.get("hx-get") in LIVE_PANELS:
            want = C91_TRIGGER if engine == "rust" else C91_RELEASE_TRIGGER
            case.assertEqual(element.attrs.get("hx-trigger"), want, (engine, where, element.attrs["hx-get"]))
            element.attrs["hx-trigger"] = C91_RELEASE_TRIGGER


# The pickers' x-model (spawn form, deploy, bench) offering spawn targets;
# the HF pull (targets[...]) and copy-to (copyTo[...]) pickers and the
# /ui/missing and /ui/catalog selects (miss-*, tgt-*) offer pull targets.
C91_SPAWN_MODELS = ("node_id", "node", "target_node")
C91_PULL_MODELS = ("targets[", "copyTo[")
C91_PULL_IDS = ("miss-", "tgt-")


def c91_picker_kind(select):
    model = select.attrs.get("x-model", "")
    if model in C91_SPAWN_MODELS:
        return "spawn"
    if model.startswith(C91_PULL_MODELS) or select.attrs.get("id", "").startswith(C91_PULL_IDS):
        return "pull"
    return None


def c91_pickers(tree):
    """(kind, select, ancestors, [(option, parent), ...]) for every node
    picker of `tree` in document order; options with a value only (the
    placeholder and x-for template contents are left out)."""
    out = []
    for element, ancestors in c91_elements(tree):
        if element.tag != "select" or c91_picker_kind(element) is None:
            continue
        options = [(o, parent[-1]) for o, parent in c91_elements(element, (element,))
                   if o.tag == "option" and o.attrs.get("value")
                   and not any(a.tag == "template" for a in parent)]
        out.append((c91_picker_kind(element), element, ancestors, options))
    return out


def c91_drop_non_targets(case, release_tree, rust_tree, where, may_drop):
    """#61 on one DOM pair (same markup, pickers paired in document order):
    each Rust picker offers the release's options in the same order minus
    some, and each option only the release offers is a node `may_drop(kind,
    node)` allows (one the CP does not accept as that kind of target). Those
    options are taken out of the release's tree; where that empties a picker
    whose container Alpine hides when empty (copy-to), the container's
    style follows Rust's. Returns {kind: dropped node ids}."""
    releases, ours = c91_pickers(release_tree), c91_pickers(rust_tree)
    case.assertEqual([p[0] for p in releases], [p[0] for p in ours], (where, "pickers"))
    dropped = {"spawn": set(), "pull": set()}
    for (kind, _, r_anc, r_opts), (_, _, o_anc, o_opts) in zip(releases, ours):
        offered = [o.attrs["value"] for o, _ in r_opts]
        kept = [o.attrs["value"] for o, _ in o_opts]
        case.assertEqual([v for v in offered if v in kept], kept, (where, kind, offered, kept))
        extra = [v for v in offered if v not in kept]
        bad = [v for v in extra if not may_drop(kind, v)]
        case.assertEqual(bad, [], (where, kind, "the release alone offers usable targets", offered, kept))
        for option, parent in r_opts:
            if option.attrs["value"] in extra:
                parent.children = [c for c in parent.children if c is not option]
        dropped[kind] |= set(extra)
        if extra and not kept:
            for r_a, o_a in zip(reversed(r_anc), reversed(o_anc)):
                if "x-show" in r_a.attrs and r_a.attrs["x-show"] == o_a.attrs.get("x-show"):
                    r_a.attrs.pop("style", None)
                    if "style" in o_a.attrs:
                        r_a.attrs["style"] = o_a.attrs["style"]
                    break
    return dropped


def c91_fleet_rule(kind, node):
    """dashboard_fleet: draining `cpu` is a pull target but not a spawn
    target; stale `old` and URL-less `bare` are neither."""
    return node in (cpp.C91_NOT_SPAWN_TARGETS if kind == "spawn" else cpp.C91_NOT_TARGETS)


def c91_state_rule(record):
    """For a Fleet action record: a node the CP state afterwards lists as
    URL-less, or not usable by its state for that kind (Fleet's agents all
    heartbeat within the 900 s window)."""
    nodes = {n["node_id"]: n for n in (record.get("state", {}).get("/nodes") or [])}

    def rule(kind, node):
        n = nodes.get(node)
        if n is None:
            return False
        state = n.get("state") or "active"
        return n.get("agent_url") is None or (state != "active" if kind == "spawn" else state == "disabled")
    return rule


def c91_prefix_rule(prefix):
    """Nodes the scenario registers without an agent URL (`late-N`,
    `after-restart-N`)."""
    return lambda kind, node: node.startswith(prefix)


def c91_never(kind, node):
    return False


# The inline page scripts C91 changed (#61: the pickers' wgLiveTargets;
# #62: deployFlow's wgRefreshPanel), keyed by how each begins: the repo file
# the Rust CP serves it from (dashboard/*.html, embedded as is), and the
# (length, SHA-256) of the release's script text as semantic_dom normalizes
# it (whitespace runs collapsed; the files at 3e6919c, which v0.9.7 embeds).
# c91_scripts asserts each side's text exactly, then masks those nodes only;
# every other script, and any other change to these, is still compared.
C91_SCRIPTS = {
    "function hfPull() {": ("dashboard/catalog.html",
                            (12707, "5e72abf8abf06509be700353b6d3d3beb55cab411f2e923bfeaf310eb2927c82")),
    "function benchPage() {": ("dashboard/bench.html",
                               (1253, "449ba7108a985a5031befa4591cad237875cff19b506a68f036284d130f2b4dc")),
    "function deployFlow() {": ("dashboard/deploy.html",
                                (3725, "ced1e29b6cfb1214b605d3d12ffb6c62a7c6bb06f99c7a1d5ee7a725f26efd0a")),
}


def c91_inline_scripts(node):
    """Every inline <script> element (no src) under `node` (an Element, or
    a record's dicts and lists of them)."""
    if isinstance(node, dict):
        for value in node.values():
            yield from c91_inline_scripts(value)
    elif isinstance(node, list):
        for value in node:
            yield from c91_inline_scripts(value)
    elif isinstance(node, sdom.Element):
        if node.tag == "script" and "src" not in node.attrs:
            yield node
        for child in node.children:
            yield from c91_inline_scripts(child)


def c91_script_key(script):
    """The C91_SCRIPTS key `script` (an inline <script> Element) begins
    with, or None."""
    if len(script.children) == 1 and isinstance(script.children[0], str):
        for key in C91_SCRIPTS:
            if script.children[0].startswith(key):
                return key
    return None


_C91_REPO_SCRIPTS = {}


def c91_repo_script(key):
    """The text of the C91_SCRIPTS[key] script in its repo file, normalized
    as semantic_dom normalizes a page (what the Rust CP serves)."""
    if key not in _C91_REPO_SCRIPTS:
        found = [s.children[0] for s in c91_inline_scripts(
            sdom.parse_dom((cpp.CRATE.parent / C91_SCRIPTS[key][0]).read_text()))
            if c91_script_key(s) == key]
        assert len(found) == 1, (key, C91_SCRIPTS[key][0], len(found))
        _C91_REPO_SCRIPTS[key] = found[0]
    return _C91_REPO_SCRIPTS[key]


def c91_scripts(case, engine, record, where):
    """The C91-changed inline scripts in one record: the release's text must
    be v0.9.7's (pinned digest), Rust's the repo file's; only then is each
    such node's text replaced by a placeholder naming it, on both sides."""
    for script in c91_inline_scripts(record):
        key = c91_script_key(script)
        if key is None:
            continue
        text = script.children[0]
        if engine == "hemlock":
            got = (len(text), hashlib.sha256(text.encode()).hexdigest())
            case.assertEqual(got, C91_SCRIPTS[key][1], (engine, where, key, "v0.9.7 script"))
        else:
            case.assertEqual(text, c91_repo_script(key), (engine, where, key, C91_SCRIPTS[key][0]))
        script.children = [f"<C91 script: {key}>"]


def c91_normalize(case, records):
    """Assert C91 (#61, #62) on every record of both engines and take the
    difference out (see above). Records are paired by index."""
    case.assertEqual(len(records["hemlock"]), len(records["rust"]))
    for release, ours in zip(records["hemlock"], records["rust"]):
        if not isinstance(ours, dict):
            continue
        where = ours.get("scenario") or ours.get("page") or ours.get("request")
        for engine, record in (("hemlock", release), ("rust", ours)):
            c91_scripts(case, engine, record, where)
            if isinstance(record.get("dom"), sdom.Element):
                c91_triggers(case, engine, record["dom"], where)
        if ours.get("request") in ("GET /ui/catalog", "GET /ui/missing") \
                and isinstance(ours.get("body"), sdom.Element):
            # The packaged binary's served /ui/* fragments, taken before
            # browse() ages `old` past the 900 s window: only the URL-less
            # `bare` is not a pull target yet.
            dropped = c91_drop_non_targets(case, release["body"], ours["body"], where,
                                           lambda kind, node: node == "bare")
            case.assertEqual(dropped, {"spawn": set(), "pull": {"bare"}}, where)
        if "sha256" in ours and "matches_repo_file" in ours:
            # The packaged binary's served pages: Rust serves the repo files,
            # v0.9.7 its own bytes, which differ on the pages C91 changed.
            path = ours["request"].split(" ", 1)[1]
            if path in cpp.C91_RELEASE_ASSETS:
                case.assertEqual((release["length"], release["sha256"]), cpp.C91_RELEASE_ASSETS[path], path)
                case.assertFalse(release["matches_repo_file"], path)
                case.assertTrue(ours["matches_repo_file"], path)
                ours.update({k: release[k] for k in ("length", "sha256", "matches_repo_file")})
        if "cp_paths" in ours and "page" in ours:
            # A page load over dashboard_fleet (browse, Firefox, packaged).
            page = ours["page"]
            rendered = "GET /assets/dashboard.js" in ours["cp_paths"] and any(
                " /ui/" in p for p in ours["cp_paths"])   # htmx and Alpine ran
            asked = f"GET {C91_TARGETS}" in ours["cp_paths"]
            case.assertEqual(asked, rendered and page in C91_PICKER_PAGES, ("rust", page, "asks /ui/targets"))
            case.assertNotIn(f"GET {C91_TARGETS}", release["cp_paths"], ("hemlock", page))
            ours["cp_paths"] = [p for p in ours["cp_paths"] if p != f"GET {C91_TARGETS}"]
            dropped = c91_drop_non_targets(case, release["dom"], ours["dom"], page, c91_fleet_rule)
            want = {"spawn": set(), "pull": set()}
            if rendered and page in ("/", "/bench", "/utilities"):
                want["spawn"] = set(cpp.C91_NOT_SPAWN_TARGETS)
            if rendered and page == "/catalog":
                want["pull"] = set(cpp.C91_NOT_TARGETS)
            case.assertEqual(dropped, want, (page, "release-only targets"))
            continue
        if "statuses" in ours:
            # ProtectedReads: the pickers ask /ui/targets only with a bearer
            # (without one their /nodes reads are 401 bodies, as before).
            page = ours["page"]
            want = [200] if ours.get("mode") == "bearer" and page in C91_PICKER_PAGES else None
            case.assertEqual(ours["statuses"].get(C91_TARGETS), want, ("rust", ours.get("mode"), page))
            case.assertNotIn(C91_TARGETS, release["statuses"], ("hemlock", ours.get("mode"), page))
            ours["statuses"] = {k: v for k, v in ours["statuses"].items() if k != C91_TARGETS}
        if "scenario" in ours and "reads" in ours:
            case.assertEqual(release["scenario"], ours["scenario"])
            extra = set(ours["reads"]) - set(release["reads"])
            # Only the live panels (refreshed on a push or after the action)
            # and the pickers' /ui/targets (a scenario that navigates).
            case.assertLessEqual(extra, set(LIVE_PANELS) | {C91_TARGETS}, ("rust", where))
            case.assertNotIn(C91_TARGETS, release["reads"], ("hemlock", where))
            direct = C91_DIRECT_REFRESH.get(ours["scenario"])
            if direct is not None:
                case.assertIn(direct, ours["reads"], ("rust", where, "refreshed after the action"))
                case.assertNotIn(direct, release["reads"], ("hemlock", where, "requests nothing"))
            if extra:
                print(json.dumps({"c91_rust_extra_reads": where, "reads": sorted(extra)}), flush=True)
            ours["reads"] = sorted(set(ours["reads"]) - extra)
        if "phase" in ours and "refreshed" in ours:
            # /events pushes (sse_pushes): asserted in the test; the release's.
            ours["refreshed"] = release["refreshed"]
        if isinstance(ours.get("dom"), sdom.Element):
            if "scenario" in ours:
                rule = c91_state_rule(release)
            elif "phase" in ours:
                rule = c91_prefix_rule("late-")
            elif "phases" in ours:
                rule = c91_prefix_rule("after-restart-")
            else:
                rule = c91_never
            c91_drop_non_targets(case, release["dom"], ours["dom"], where, rule)


def assert_same_on_both(case, records):
    c91_normalize(case, records)
    view = {engine: [status_views(r) for r in records[engine]] for engine in cpp.ENGINES}
    sdom.assert_same(case, view, unordered_paths=AGENT_UNORDERED)


class DashboardBrowser(unittest.TestCase):
    maxDiff = None

    def compare(self, records, rendered=True):
        for record in records["hemlock"] + records["rust"]:
            if "page" in record:
                self.assertEqual(record["left_loopback"], [], record["page"])
                self.assertIn("GET /assets/dashboard.js", record["cp_paths"], record["page"])
        c75_drop_stale_model(self, records, rendered)
        assert_same_on_both(self, records)

    def test_pages_without_the_cdn_libraries_match(self):
        """Runs without WITCHGRID_DASHBOARD_VENDOR_DIR: the loopback CDN
        stand-in answers 404, so htmx and Alpine never load and nothing
        polls; Chrome still runs each page's own script and dashboard.js.
        Evidence for the harness and the static pages, not for HTMX."""
        if not CHROME.is_file():
            self.skipTest(f"{CHROME} not installed")
        records = {engine: browse(engine, None) for engine in cpp.ENGINES}
        self.compare(records, rendered=False)
        for record in records["hemlock"]:
            if "page" in record:
                self.assertNotIn("GET /ui/nodes", record["cp_paths"], "nothing polls without htmx")
                self.assertFalse([p for p in record["cp_paths"] if " /ui/" in p], "nothing polls without htmx")
        self.assertEqual(records["hemlock"][-2], {"cdn_requests": [
            "cdn.jsdelivr.net/npm/@picocss/pico@2/css/pico.min.css", "unpkg.com/alpinejs@3.14.3/dist/cdn.min.js",
            "unpkg.com/htmx.org@2.0.4"]})

    def test_pages_render_and_poll_the_same_on_both_cps(self):
        vendor = vendor_dir()
        if vendor is None:
            self.skipTest(f"{VENDOR_ENV} is not set: point it at a directory holding htmx 2.0.4 and alpinejs "
                          "3.14.3 (loaded from unpkg.com by every dashboard page); the suite does not download them")
        if not CHROME.is_file():
            self.skipTest(f"{CHROME} not installed")
        records = {engine: browse(engine, vendor) for engine in cpp.ENGINES}
        for record in records["hemlock"] + records["rust"]:
            if "page" in record:
                self.assertTrue(all(record["fast_polls_repeated"].values()), (record["page"],
                                                                              record["fast_polls_repeated"]))
        self.compare(records)

    def test_action_inventory_matches_the_pages(self):
        """The hard-coded inventory is exactly what the files contain: every
        event handler in dashboard/*.html and every onclick the release's
        fragment renderers emit. All hx-* attributes are polled hx-gets (no
        hx-post/put/delete exists), and each exclusion's reason holds."""
        found, hx = scan_pages()
        self.assertEqual(sorted(found, key=repr), sorted(page_keys(), key=repr))
        self.assertEqual(scan_fragment_handlers(), FRAGMENT_ACTIONS)
        loaded = set()
        for file, attributes in hx.items():
            for name, value in attributes:
                self.assertIn(name, ("hx-get", "hx-trigger"), (file, name, value))
                if name == "hx-trigger":
                    # C91 #62: the live panels also refresh on `wg-refresh`.
                    self.assertRegex(value, r"^load, every \d+s(, wg-refresh)?$", file)
                else:
                    loaded.add(value)
        self.assertTrue(set(EXCLUDED_ACTIONS) <= FRAGMENT_ACTIONS | page_keys())
        self.assertNotIn("/ui/catalog", loaded, EXCLUDED_ACTIONS[("/ui/catalog", "distribute:tgt")])
        for fragment, _ in FRAGMENT_ACTIONS - set(EXCLUDED_ACTIONS):
            self.assertIn(fragment, loaded)
        # No page offers declarative layout: nothing fetches /api/layout.
        self.assertFalse([f for f in fetch_literals() if f.startswith("/api/layout")])

    def test_every_dashboard_action_matches_on_both_cps(self):
        """Drives every handler in the inventory through the UI (fill,
        click, confirm dialogs accepted) on the v0.9.7 CP and the Rust CP,
        against the same stateful fake agents, and compares per action: the
        CP writes the page made (method, path, body, in order) and the set of
        CP reads, the requests each fake agent and workload received, every
        dialog, downloaded files, CP state afterwards (GET /nodes, /services,
        /api/profiles, /api/profile-aliases, /api/settings, /api/catalog,
        /api/transfers and the bench rows) and the normalized DOM."""
        vendor = require_browser_run(self)
        results = on_both(interactions, vendor)
        records = {engine: results[engine][0] for engine in cpp.ENGINES}
        for engine in cpp.ENGINES:
            _, timings, paths = results[engine]
            print(json.dumps({"engine": engine, "action_seconds": {k: round(v, 1) for k, v in timings.items()}}),
                  flush=True)
            for name, seconds in timings.items():
                self.assertLess(seconds, MAX_ACTION_S, (engine, name))
            exercised = {tuple(k) for r in records[engine] if "exercised" in r for k in r["exercised"]}
            missing = (page_keys() | FRAGMENT_ACTIONS) - set(EXCLUDED_ACTIONS) - exercised
            self.assertEqual(sorted(missing, key=repr), [], engine)
            for literal in sorted(fetch_literals()):
                # C91 #61: only the Rust CP's pages ask /ui/targets.
                if engine == "hemlock" and literal in C91_FETCH_LITERALS:
                    self.assertFalse(any(p.startswith(literal) for p in paths), (engine, literal))
                    continue
                self.assertTrue(any(p.startswith(literal) for p in paths), (engine, literal))
            for record in records[engine]:
                if "scenario" in record:
                    self.assertEqual(record["left_loopback"], [], record["scenario"])
                    self.assertEqual(record["exceptions"], [], record["scenario"])
                    self.assertEqual([(w["method"], w["path"]) for w in record["writes"]],
                                     EXPECTED_WRITES[record["scenario"]], (engine, record["scenario"]))
        self.assertEqual(c77_split_workload_headers(self, records), {engine: 1 for engine in cpp.ENGINES})
        self.assertEqual(c87_split_prefill_handoff(self, records), {engine: 1 for engine in cpp.ENGINES})
        assert_same_on_both(self, records)

    def test_thirty_second_polls_refresh_the_same_on_both_cps(self):
        """Stays 34 s on /, /profiles, /deploy and /settings. At 9 s the
        harness changes state that only the 30 s refresh shows (heartbeat
        hardware and measured VRAM, a listed service's model and pid, a new
        profile, a new capability, a setting), never anything an /events
        snapshot carries. Between 5 s and 34 s each page must request each of
        its `every 30s` fragments exactly once, nothing else, receive no
        /events state frame, and end with a changed DOM; /settings polls
        nothing and its DOM stays as loaded. Both CPs must agree."""
        vendor = require_browser_run(self)
        records = on_both(polling, vendor)
        for engine in cpp.ENGINES:
            self.assertEqual([r["page"] for r in records[engine]], list(POLL_PAGES))
            for record in records[engine]:
                expected = {path: 1 for path in slow_polls(record["page"])}
                self.assertEqual(record["requests_after_load"], expected, (engine, record["page"]))
                self.assertEqual(record["state_events"], 0, (engine, record["page"]))
                self.assertEqual(record["dom_changed"], bool(expected), (engine, record["page"]))
        assert_same_on_both(self, records)

    def test_events_pushes_refresh_the_same_on_both_cps(self):
        """On every page (each runs dashboard.js, which subscribes to
        /events): register a node, let a listed service fail (crash loop),
        recover, go down (stopped), recover.
        Each change must reach the page as exactly one `state` frame and
        raise the matching toast. The live panels are re-requested by the
        push on Rust only (LIVE_REFRESH_AFTER_PUSH, C91 #62: the release's
        htmx.trigger(panel, 'load') is a no-op under htmx 2.0.4). The pushed
        snapshot and the DOM afterwards (live panels as of a refresh on
        both, c91_with_fresh_panels) must be equal on both CPs."""
        vendor = require_browser_run(self)
        records = on_both(sse_pushes, vendor)
        for engine in cpp.ENGINES:
            self.assertEqual(len(records[engine]), 5 * len(PAGES))
            for record in records[engine]:
                where = (engine, record["page"], record["phase"])
                self.assertEqual(record["state_events"], 1, where)
                self.assertEqual(record["refreshed"], LIVE_REFRESH_AFTER_PUSH[engine][record["page"]], where)
                self.assertTrue(record["toast"], where)
        assert_same_on_both(self, records)

    def test_real_pico_stylesheet_applies_on_both_cps(self):
        """Every page links Pico from cdn.jsdelivr.net (mapped to the vendored
        2.1.1 file): the stylesheet answers 200 text/css and the custom
        properties only Pico defines (dashboard/styles.css overrides colors,
        not these) are in effect on both CPs."""
        vendor = require_browser_run(self)
        records = on_both(pico_pages, vendor)
        for engine in cpp.ENGINES:
            for record in records[engine]:
                self.assertIn(PICO_HREF, record["computed"]["link"], record["page"])
                self.assertEqual(record["computed"]["spacing"], "1rem", (engine, record["page"]))
                self.assertEqual(record["computed"]["radius"], "0.25rem", (engine, record["page"]))
                self.assertEqual(record["computed"]["sans"], "system-ui", (engine, record["page"]))
                self.assertEqual(record["pico_responses"], [[PICO_HREF, 200, "text/css"]], (engine, record["page"]))
        assert_same_on_both(self, records)


class ProtectedReads(unittest.TestCase):
    maxDiff = None

    def test_protected_reads_in_the_browser_with_and_without_the_bearer(self):
        """A14 part 3. WITCHGRID_SHARED_SECRET + WITCHGRID_AUTH_PROTECT_READ=1.
        Every page in headless Chrome first without a bearer (the dashboard
        never sends one), then with `Authorization: Bearer` added to every
        request (Network.setExtraHTTPHeaders, as an auth-injecting proxy
        would): the statuses of every CP path the page requested, whether
        its EventSource ends CLOSED (401 is fatal to an EventSource) or
        streams, the DOM, and UI actions (settings save, blank-profile
        create, and with the bearer a service stop) with their writes,
        agent requests and CP state. Equal on both CPs; without the bearer
        pages are 200 and every read and write is 401 and changes nothing."""
        vendor = require_browser_run(self)
        records = on_both(protected_reads, vendor)
        for engine in cpp.ENGINES:
            by_mode = {}
            for record in records[engine][1:]:
                by_mode.setdefault(record["mode"], []).append(record)
            self.assertEqual(sorted(by_mode), ["anonymous", "bearer"], engine)
            for mode, recs in by_mode.items():
                for record in recs:
                    where = (engine, mode, record.get("page"), record.get("scenario"))
                    self.assertEqual(record["left_loopback"], [], where)
                    self.assertEqual(record["exceptions"], PROTECTED_EXCEPTIONS.get((mode, record.get("page")), [])
                                     if "page" in record else [], where)
                    if "scenario" in record:
                        self.assertEqual([(w["method"], w["path"]) for w in record["writes"]],
                                         PROTECTED_WRITES[record["scenario"]], where)
                        continue
                    for path, statuses in record["statuses"].items():
                        if path == "/favicon.ico":
                            continue  # Chrome's own probe, no route on either CP; compared, not asserted
                        public = path in cpp.ASSET_FILES or path == "/healthz"   # Public tier on both
                        want = [200] if public or mode == "bearer" else [401]
                        self.assertEqual(statuses, want, (where, path))
                    self.assertIn("/events", record["statuses"], where)
                    source = record["eventsource"]
                    if mode == "anonymous":
                        self.assertEqual((source["readyState"], source["opens"], source["states"]), (2, 0, 0), where)
                    else:
                        self.assertEqual((source["readyState"], source["opens"], source["errors"]), (1, 1, 0), where)
                        self.assertGreaterEqual(source["states"], 1, where)
            anonymous = [r for r in by_mode["anonymous"] if "scenario" in r]
            self.assertTrue(anonymous, engine)
            for record in anonymous:
                self.assertEqual(record["state"], records[engine][0]["state_before"], (engine, record["scenario"]))
                self.assertEqual(record["agents"], {"gpu-agent": [], "cpu-agent": []}, (engine, record["scenario"]))
            bearer = {r["scenario"]: r for r in by_mode["bearer"] if "scenario" in r}
            self.assertIn("hand-made-p", json.dumps(bearer["p_profile_create"]["state"]["/api/profiles"]))
            self.assertNotIn("hand-made-p", json.dumps(records[engine][0]["state_before"]["/api/profiles"]))
        assert_same_on_both(self, records)


class EventsReconnect(unittest.TestCase):
    maxDiff = None

    def test_events_reconnect_across_a_cp_restart_on_both_cps(self):
        """A15. On every page: the page is open and streaming /events; the
        CP is SIGKILLed; while it is down the listed chat service crashes;
        the CP is restarted on the same port and DB. The page's own
        EventSource (dashboard.js, never recreated) must go to CONNECTING,
        not CLOSED, fail at least one retry, then reopen within
        RECONNECT_LIMIT_S; the restarted CP's first snapshot raises the
        crash toast (the page diffs against its pre-restart snapshot), the
        page's 3 s/5 s polls resume, and two later changes (a node
        registers, the service recovers) each arrive as exactly one `state`
        frame with their toast. No request leaves loopback, no exception.
        Equal on both CPs."""
        vendor = require_browser_run(self)
        records = on_both(events_restart, vendor)
        for engine in cpp.ENGINES:
            self.assertEqual([r["page"] for r in records[engine]], list(PAGES))
            for record in records[engine]:
                where = (engine, record["page"])
                self.assertEqual(record["initial_state_events"], 1, where)
                self.assertEqual(record["before"], [{"url": "/events", "opens": 1, "readyState": 1}], where)
                self.assertEqual(record["down_ready_states"], [0, 0], where)
                self.assertEqual(record["errors_while_down"], [True], where)
                self.assertEqual(record["after"], [{"url": "/events", "opens": 2, "readyState": 1}], where)
                self.assertTrue(record["reconnected_in_time"], where)
                after = record["after_restart"]
                self.assertEqual(after["state_events"], 1, where)
                self.assertTrue(after["toast"], where)
                self.assertTrue(all(after["fast_polls_resumed"].values()), (where, after["fast_polls_resumed"]))
                self.assertEqual(after["left_loopback"], [], where)
                self.assertEqual(record["exceptions"], [], where)
                self.assertEqual([p["phase"] for p in record["phases"]], ["node registered", "service recovered"])
                for phase in record["phases"]:
                    self.assertEqual(phase["state_events"], 1, (where, phase["phase"]))
                    self.assertTrue(phase["toast"], (where, phase["phase"]))
                    self.assertEqual(phase["left_loopback"], [], (where, phase["phase"]))
        assert_same_on_both(self, records)


class EventsLifecycle(unittest.TestCase):
    maxDiff = None

    def test_events_stream_closes_on_pagehide_and_reopens_from_bfcache_rust_only(self):
        """C94, the Rust CP only (v0.9.7's dashboard.js never closes its
        EventSource, so its stream outlives the page; an intentional
        improvement, rust-agent/DEVIATIONS.md). Chrome runs with the
        back/forward cache on. On / the page streams /events over exactly
        one request; navigating to /catalog, the page's own pagehide record
        (taken after dashboard.js's pagehide listener ran) shows its
        EventSource CLOSED, and /catalog opens exactly one stream. Not
        asserted over CDP: Chrome sends no Network.loadingFailed for a
        document that has entered the back/forward cache (observed: the old
        request's last event stays eventSourceMessageReceived), and the
        CP's live-stream count (`sse_streams`) has no HTTP route; that the
        stream is gone shows instead in the page's own record (with
        v0.9.7's dashboard.js it is still OPEN there) and in the restored
        page's one new request. history.back(): if Chrome
        restored / from the back/forward cache (Page.frameNavigated type
        BackForwardCacheRestore, pageshow persisted), the page has its old
        EventSource still CLOSED and exactly one new one open and
        streaming, and the chat service's failure while it was cached
        raises no toast (the first snapshot after a restore is not diffed).
        If Chrome did not restore it, that half is skipped with Chrome's
        reasons."""
        vendor = require_browser_run(self)
        record = events_lifecycle(vendor)
        first = record["first_page"]
        self.assertEqual(first["requests"], 1, first)
        self.assertEqual(len(first["open"]), 1, first)
        self.assertEqual([(s["url"], s["readyState"]) for s in first["sources"]], [("/events", 1)], first)
        second = record["second_page"]
        # The old page's stream: closed by the page itself on pagehide
        # (CLOSED: close() aborted its request), before the page was cached.
        self.assertIsNotNone(second["pagehide"], second)
        self.assertEqual([(s["url"], s["readyState"]) for s in second["pagehide"]["sources"]], [("/events", 2)],
                         second)
        # The new page: exactly one stream, open.
        self.assertEqual(len(second["new_requests"]), 1, second)
        self.assertEqual(len(second["open"]), 1, second)
        self.assertEqual([(s["url"], s["readyState"]) for s in second["sources"]], [("/events", 1)], second)
        self.assertEqual(record["exceptions"], [], record)
        restore = record["restore"]
        self.assertEqual(restore["url"], "/", restore)
        with self.subTest("back/forward cache restore"):
            if not restore["restored"]:
                self.skipTest("headless Chrome did not restore / from the back/forward cache "
                              f"(Page.backForwardCacheNotUsed: {restore['not_restored_explanations']!r}); "
                              "the reopen-after-restore half was not exercised")
            self.assertTrue(second["pagehide"]["persisted"], second)
            self.assertEqual(json.loads(restore["shown_persisted"]), [True], restore)
            # The pre-navigation EventSource stays closed; exactly one new one is open.
            self.assertEqual(restore["sources"], [{"url": "/events", "readyState": 2},
                                                  {"url": "/events", "readyState": 1}], restore)
            self.assertEqual(restore["new_requests"], 1, restore)
            self.assertEqual(len(restore["open"]), 1, restore)
            self.assertEqual(restore["toasts"], [], restore)


class ActionErrors(unittest.TestCase):
    maxDiff = None

    def test_ui_action_error_branches_match_on_both_cps(self):
        """A14 part 2. Thirteen UI actions that fail: the agent answers 500
        (spawn, stop, llama.cpp install, scan dirs, a bench's spawn), the
        workload answers 500 (test prompt), the node's agent is down (kill,
        auto-restart), the input is bad (profile without a name, alias named
        like a profile, a negative backup keep, an import file that is
        not JSON) and HuggingFace is unreachable (curl exit 6). Per action:
        the CP writes the page made, in order, with their HTTP statuses,
        CP reads, agent and workload requests, dialogs, CP state afterwards
        and the normalized DOM. Equal on both CPs; loopback only."""
        vendor = require_browser_run(self)
        records = on_both(error_interactions, vendor)
        for record in records["hemlock"]:
            if "scenario" in record:
                print(json.dumps({"scenario": record["scenario"], "write_statuses": record["write_statuses"],
                                  "dialogs": record["dialogs"], "exceptions": record["exceptions"]}), flush=True)
        for engine in cpp.ENGINES:
            scenarios = [r for r in records[engine] if "scenario" in r]
            self.assertEqual([r["scenario"] for r in scenarios], [s.__name__ for _, s in ERROR_SCENARIOS])
            for record in scenarios:
                where = (engine, record["scenario"])
                self.assertEqual(record["left_loopback"], [], where)
                self.assertEqual([(w["method"], w["path"]) for w in record["writes"]],
                                 ERROR_WRITES[record["scenario"]], where)
                self.assertEqual([tuple(w[:2]) for w in record["write_statuses"]],
                                 ERROR_WRITES[record["scenario"]], where)
                self.assertEqual(record["write_statuses"], ERROR_STATUSES[record["scenario"]], where)
                self.assertEqual(record["exceptions"], [], where)
        self.assertEqual(c77_split_workload_headers(self, records), {engine: 1 for engine in cpp.ENGINES})
        assert_same_on_both(self, records)


class FirefoxPages(unittest.TestCase):
    maxDiff = None

    def test_pages_render_and_poll_the_same_in_firefox_on_both_cps(self):
        """A14 part 1. The 8 pages in headless Firefox (WebDriver BiDi,
        private profile, telemetry/updates/network services off, vendored
        htmx/Alpine/Pico through the loopback-only proxy) on both CPs: the
        post-JS DOM, the CP paths requested, the 3 s/5 s polls repeating, no
        request off loopback (page and proxy), no JavaScript error. Equal."""
        vendor = require_browser_run(self)
        if not FIREFOX.is_file():
            self.fail(f"{FIREFOX} not installed")
        records = on_both(firefox_browse, vendor)
        for engine in cpp.ENGINES:
            pages = [r for r in records[engine] if "page" in r]
            self.assertEqual([r["page"] for r in pages], list(PAGES), engine)
            for record in pages:
                self.assertTrue(all(record["fast_polls_repeated"].values()), (engine, record["page"]))
                self.assertEqual(record["exceptions"], [], (engine, record["page"]))
            self.assertEqual(records[engine][-1], {"proxy": {"refused": [], "tunnelled": sorted(
                f"{h}:443" for h in CDN_HOSTS)}}, engine)
            self.assertEqual(records[engine][-3], {"cdn_requests": sorted(
                f"{h}{p}" for h, p in VENDOR)}, engine)
        DashboardBrowser.compare(self, records)


class PackagedBinary(unittest.TestCase):
    maxDiff = None

    def test_packaged_release_binary_serves_the_dashboard_alone(self):
        """A14 part 4. The `cargo build --release --locked` Rust CP, copied
        alone into a temp directory (no repo, no dashboard/ or assets/ on
        disk) and started with an empty cwd elsewhere, serves every page and
        asset byte-identical to the repo files (and to v0.9.7, except the
        pages C91 changed, whose release bytes are pinned), every `/ui/*`
        fragment equal (C91's pull targets aside), and the 8 pages render, poll and run their scripts
        in headless Chrome equal to v0.9.7, which runs the same way."""
        vendor = require_browser_run(self)
        release = release_binary()
        if release is None:
            self.skipTest(f"{RELEASE_BIN_ENV} is not set (scripts/ci-oracle.sh dashboard_browser builds and sets it)")
        records = on_both(browse, vendor, packaged=install_alone(release))
        for engine in cpp.ENGINES:
            self.assertEqual(records[engine][0], {"packaged": {
                "binary_dir": [PACKAGED_NAME], "cwd_entries": [], "outside_repo": True,
                "same_bytes_as_built": True}}, engine)
            served = [r for r in records[engine] if "request" in r]
            self.assertEqual(len(served), len(cpp.PAGES) + len(cpp.FRAGMENTS), engine)
            for step in served:
                path = step["request"].split(" ", 1)[1]
                self.assertEqual(step["status"], PACKAGED_FRAGMENT_STATUS.get(path, 200), (engine, step["request"]))
                if "sha256" in step:
                    # C91 (#61, #62): v0.9.7 serves its own bytes for the pages
                    # C91 changed (pinned, cpp.C91_RELEASE_ASSETS); see c91_normalize.
                    if engine == "hemlock" and path in cpp.C91_RELEASE_ASSETS:
                        self.assertEqual((step["length"], step["sha256"]), cpp.C91_RELEASE_ASSETS[path], path)
                        continue
                    self.assertTrue(step["matches_repo_file"], (engine, step["request"]))
            for record in records[engine]:
                if "page" in record:
                    self.assertTrue(all(record["fast_polls_repeated"].values()), (engine, record["page"]))
                    self.assertEqual(record["exceptions"], [], (engine, record["page"]))
        DashboardBrowser.compare(self, records)


class C91ScriptsSelfTest(unittest.TestCase):
    """c91_scripts without a browser: the repo's C91 scripts are found,
    masked only where each side is exactly as expected, and any other text
    (a further change on either side) still fails."""

    @staticmethod
    def page(text, extra="var other = 1;"):
        return sdom.parse_dom(f"<html><body><script>{extra}</script><script>{text}</script>"
                              f"<script src=\"/assets/dashboard.js\"></script></body></html>")

    def test_every_c91_script_is_in_its_repo_file(self):
        for key, (file, (length, digest)) in C91_SCRIPTS.items():
            with self.subTest(key=key):
                text = c91_repo_script(key)
                self.assertTrue(text.startswith(key), file)
                self.assertNotEqual(hashlib.sha256(text.encode()).hexdigest(), digest, "C91 changed it")

    def test_rust_repo_script_is_masked_and_others_are_kept(self):
        for key in C91_SCRIPTS:
            with self.subTest(key=key):
                dom = self.page(c91_repo_script(key))
                c91_scripts(self, "rust", {"dom": dom}, "self-test")
                texts = [s.children for s in c91_inline_scripts(dom)]
                self.assertEqual(texts, [["var other = 1;"], [f"<C91 script: {key}>"]])

    def test_any_other_text_fails(self):
        for key in C91_SCRIPTS:
            with self.subTest(key=key):
                with self.assertRaises(AssertionError):
                    c91_scripts(self, "rust", {"dom": self.page(c91_repo_script(key) + " x();")}, "self-test")
                with self.assertRaises(AssertionError):   # the current script where v0.9.7's must be
                    c91_scripts(self, "hemlock", {"dom": self.page(c91_repo_script(key))}, "self-test")

    def test_masked_doms_still_compare_the_rest(self):
        key = next(iter(C91_SCRIPTS))
        doms = []
        for other in ("var other = 1;", "var other = 2;"):
            dom = self.page(c91_repo_script(key), other)
            c91_scripts(self, "rust", {"dom": dom}, "self-test")
            doms.append(dom)
        self.assertTrue(sdom.dom_differences(doms[0], doms[1]))


if __name__ == "__main__":
    unittest.main(verbosity=2)
