#!/usr/bin/python3
"""Semantic comparison of the dashboard_browser.py records (v0.9.7 vs Rust).

Why: the bar for the Rust CP is FEATURE parity with v0.9.7 (Nina,
2026-12-22): compare what a user sees and what the page's JavaScript acts
on, not the serialized bytes. dashboard_browser.py used to assert
`records["rust"] == records["hemlock"]` over normalized outerHTML strings;
this module replaces that with a tree comparison and a field-level diff.
JSON-like record values go through rust-agent/tests/semantic_http.py
(`value_differences`), DOM trees through `dom_differences` (its `custom`
hook), so the JSON rules are not duplicated here.

A captured DOM (`parse_dom`) becomes a tree of `Element`s and strings:

COMPARED (a difference fails):
- Element structure: every element, its tag and its place among its
  siblings. Sibling order is compared everywhere: each list the pages and
  the v0.9.7 fragment renderers show is in a defined order (sorted, DB
  order or the order the fakes list), so a reordered list is a difference.
- Every attribute, by name and value (attribute ORDER ignored): ids,
  classes (as a set of tokens), hx-*, x-*, @-handlers, :bindings, onclick,
  href, src, action, method, name, type, value, disabled, checked, data-*,
  style, ... An attribute present on one side only fails.
- The live form state that outerHTML does not serialize, captured by
  dashboard_browser.DOM_SNAPSHOT as data-wg-value / data-wg-checked /
  data-wg-disabled (an Alpine x-model sets the property, not the attribute).
- Visible text: every non-whitespace text node, with runs of whitespace
  collapsed to one space (script/style contents too, collapsed the same).

NOT COMPARED:
- Whitespace-only text nodes and whitespace amounts; comments; attribute
  order; class-token order and duplicates; the serializer's quoting and
  entity choices (the parser decodes them).
- htmx's transient classes (HTMX_TRANSIENT: htmx-settling/-swapping/-added/
  -request/-indicator): htmx adds and removes them around each swap, so
  their presence is when the capture happened, not behavior.
- Values matched by the masks given to `parse_dom` (applied to text and
  attribute values, in order, each a named narrow pattern, see `Mask`).
  The masks every capture gets are `lab_masks` (the lab's temp root and
  each run port, by name) plus TIME_MASKS (SQLite timestamps, "<n>s ago"
  ages, displayed clock times). PIDs are NOT masked: every PID a page shows
  comes from a fake agent and is deterministic, so a wrong pid cell fails.

`record_differences` walks two record lists (dicts, lists, scalars, Element
trees) and returns "path: ..." lines; `assert_same` fails a TestCase with
them. Status codes and request lists are put in their compared shape by
the record builders and `status_view` (see there).

Self-tests (no browser): python3 -I rust-cp/tests/semantic_dom.py
"""

import difflib
import importlib.util
import re
import sys
import unittest
from collections import namedtuple
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import parse_qsl, urlencode, urlsplit

CRATE = Path(__file__).resolve().parents[1]


def _load_semantic_http():
    """rust-agent/tests/semantic_http.py by path (python3 -I keeps the script
    directory off sys.path); shared with cp_parity.py when it loaded it."""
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

VOID_TAGS = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr"}
HTMX_TRANSIENT = frozenset({"htmx-settling", "htmx-swapping", "htmx-added", "htmx-request", "htmx-indicator"})
MAX_DIFFERENCES = 40   # per DOM; the rest is summarized as a count


# A mask: `pattern` (compiled regex) replaced by `replacement` in text nodes
# and attribute values. `inside`, when set, limits a text mask to text whose
# parent element satisfies inside(tag, attrs) (attributes are not masked
# then).
Mask = namedtuple("Mask", "name pattern replacement inside", defaults=(None,))

# The run-time values that differ between two runs whatever the CP does.
TIME_MASKS = (
    # SQLite datetime text (started_at, last_seen_at, bench rows, ...).
    Mask("sqlite-timestamp", re.compile(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d"), "<ts>"),
    # A node card's "<n>s ago" heartbeat age (cp/dashboard.hml render_nodes).
    Mask("age-seconds", re.compile(r"\b\d+s ago\b"), "<age>"),
    # Clock times the page formats from Date (toasts, "updated hh:mm:ss").
    Mask("displayed-clock", re.compile(r"\b\d{1,2}:\d\d:\d\d(?:\s?[AP]M)?\b"), "<clock>"),
)


def lab_masks(root, names):
    """The lab's temp root, then each run port (`names`: port → name) as
    <port:name>, longest number first so 18080 is not eaten by 1808."""
    masks = [Mask("lab-root", re.compile(re.escape(str(root))), "<root>")]
    for port, name in sorted(names.items(), key=lambda kv: -len(str(kv[0]))):
        masks.append(Mask(f"port:{name}", re.compile(rf"(?<!\d){port}(?!\d)"), f"<port:{name}>"))
    return masks


def mask_text(text, masks):
    """`text` with every (context-free) mask applied, in order; for strings
    outside a DOM (exceptions, dialogs, raw workload requests)."""
    for mask in masks:
        if mask.inside is None:
            text = mask.pattern.sub(mask.replacement, text)
    return text


class Element:
    """One element: tag, attrs (dict, normalized), children (Elements and
    strings). No ==: compare with dom_differences."""

    __slots__ = ("tag", "attrs", "children")
    __hash__ = None

    def __init__(self, tag, attrs=None, children=None):
        self.tag, self.attrs, self.children = tag, dict(attrs or {}), list(children or [])

    def __eq__(self, other):
        raise TypeError("compare Elements with dom_differences / record_differences, not ==")

    __ne__ = __eq__

    def text(self):
        return " ".join(c if isinstance(c, str) else c.text() for c in self.children).strip()

    def __repr__(self):
        return summarize(self)


def _normalize_attr(name, value, masks):
    value = " ".join(("" if value is None else value).split())
    if name == "class":
        value = " ".join(sorted(set(value.split()) - HTMX_TRANSIENT))
    for mask in masks:
        if mask.inside is None:
            value = mask.pattern.sub(mask.replacement, value)
    return value


class _TreeBuilder(HTMLParser):
    def __init__(self, masks):
        super().__init__(convert_charrefs=True)
        self.masks = masks
        self.root = Element("#document")
        self.stack = [self.root]

    def _element(self, tag, attrs):
        normalized = {}
        for name, value in attrs:
            tokens = set((value or "").split())
            if name == "class" and tokens and tokens <= HTMX_TRANSIENT:
                # class="htmx-request" alone exists only for the transient
                # class (htmx removes the token, the attribute may stay as "").
                continue
            normalized[name] = _normalize_attr(name, value, self.masks)
        if normalized.get("class") == "":
            del normalized["class"]   # class="" (htmx's leftover) is no class
        element = Element(tag, normalized)
        self.stack[-1].children.append(element)
        return element

    def handle_starttag(self, tag, attrs):
        element = self._element(tag, attrs)
        if tag not in VOID_TAGS:
            self.stack.append(element)

    def handle_startendtag(self, tag, attrs):
        self._element(tag, attrs)

    def handle_endtag(self, tag):
        for index in range(len(self.stack) - 1, 0, -1):
            if self.stack[index].tag == tag:
                del self.stack[index:]
                return

    def handle_data(self, data):
        children = self.stack[-1].children
        if children and isinstance(children[-1], str):
            children[-1] += data
        else:
            children.append(data)


def _finish(element, masks):
    kept = []
    for child in element.children:
        if isinstance(child, Element):
            _finish(child, masks)
            kept.append(child)
            continue
        text = " ".join(child.split())
        if not text:
            continue
        for mask in masks:
            if mask.inside is None or mask.inside(element.tag, element.attrs):
                text = mask.pattern.sub(mask.replacement, text)
        kept.append(text)
    element.children = kept


def parse_dom(html, masks=()):
    """The normalized tree of an HTML document or fragment (see the module
    docstring); `masks` in order."""
    builder = _TreeBuilder(list(masks))
    builder.feed(html)
    builder.close()
    _finish(builder.root, builder.masks)
    return builder.root


# ── the diff ──────────────────────────────────────────────────────────────

def summarize(node, limit=160):
    if isinstance(node, str):
        return repr(node if len(node) <= limit else node[:limit] + "…")
    attrs = "".join(f' {k}="{v}"' if v != "" else f" {k}" for k, v in node.attrs.items())
    text = node.text()
    text = text if len(text) <= 80 else text[:80] + "…"
    out = f"<{node.tag}{attrs}>{text}"
    return out if len(out) <= limit else out[:limit] + "…"


def _signature(node):
    if isinstance(node, str):
        return ("#text", node)
    return (node.tag, node.attrs.get("id"), node.attrs.get("class"))


def _labels(children):
    """A readable path step for each child: tag#id.class[n], [n] being the
    1-based index among same-tag siblings when there are several."""
    counts, seen, out = {}, {}, []
    for child in children:
        key = "#text" if isinstance(child, str) else child.tag
        counts[key] = counts.get(key, 0) + 1
    for child in children:
        key = "#text" if isinstance(child, str) else child.tag
        seen[key] = seen.get(key, 0) + 1
        label = key
        if not isinstance(child, str):
            if child.attrs.get("id"):
                label += f"#{child.attrs['id']}"
            elif child.attrs.get("class"):
                label += "." + ".".join(child.attrs["class"].split()[:2])
        if counts[key] > 1:
            label += f"[{seen[key]}]"
        out.append(label)
    return out


def _dom_diff(e, a, path, sides, out):
    left, right = sides
    if isinstance(e, str) or isinstance(a, str):
        if not (isinstance(e, str) and isinstance(a, str)):
            out.append(f"{path}: {left} {summarize(e)} vs {right} {summarize(a)}")
        elif e != a:
            out.append(f"{path}: text {left} {e!r} vs {right} {a!r}")
        return
    if e.tag != a.tag:
        out.append(f"{path}: tag {left} <{e.tag}> vs {right} <{a.tag}>: {summarize(e)} vs {summarize(a)}")
        return
    for name in sorted(set(e.attrs) | set(a.attrs)):
        if name not in a.attrs:
            out.append(f"{path} @{name}: missing on {right} ({left} {e.attrs[name]!r})")
        elif name not in e.attrs:
            out.append(f"{path} @{name}: only on {right} ({a.attrs[name]!r})")
        elif e.attrs[name] != a.attrs[name]:
            out.append(f"{path} @{name}: {left} {e.attrs[name]!r} vs {right} {a.attrs[name]!r}")
    e_labels, a_labels = _labels(e.children), _labels(a.children)
    matcher = difflib.SequenceMatcher(None, [_signature(c) for c in e.children],
                                      [_signature(c) for c in a.children], autojunk=False)
    for op, i1, i2, j1, j2 in matcher.get_opcodes():
        if op == "equal" or (op == "replace" and i2 - i1 == j2 - j1):
            for i, j in zip(range(i1, i2), range(j1, j2)):
                _dom_diff(e.children[i], a.children[j], f"{path} > {e_labels[i]}", sides, out)
            continue
        if op == "replace":
            # Different counts: pair what lines up by tag, report the rest.
            pairs = min(i2 - i1, j2 - j1)
            for i, j in zip(range(i1, i1 + pairs), range(j1, j1 + pairs)):
                _dom_diff(e.children[i], a.children[j], f"{path} > {e_labels[i]}", sides, out)
            i1, j1 = i1 + pairs, j1 + pairs
        for i in range(i1, i2):
            out.append(f"{path} > {e_labels[i]}: missing on {right}: {summarize(e.children[i])}")
        for j in range(j1, j2):
            out.append(f"{path} > {a_labels[j]}: only on {right}: {summarize(a.children[j])}")


def dom_differences(expected, actual, *, path="", sides=("v0.9.7", "rust")):
    """Field-level differences between two parse_dom trees, as lines
    "<path into the tree>: <what differs, both values>"."""
    out = []
    _dom_diff(expected, actual, path or "dom", sides, out)
    if len(out) > MAX_DIFFERENCES:
        out = out[:MAX_DIFFERENCES] + [f"... and {len(out) - MAX_DIFFERENCES} more DOM differences"]
    return out


# ── status codes and request paths ────────────────────────────────────────

# Status codes are compared by class (2xx/3xx/4xx/5xx): the dashboard's
# fetch handlers branch on r.ok (`if (!r.ok)` in dashboard.js and the
# pages); `!r.ok && r.status !== 204` never sees a 204 (it is ok), so 204
# needs no exact compare. Exact where the page's behavior depends on the
# code itself: 401 (read-auth: an EventSource answered 401 is CLOSED for
# good, and the ProtectedReads contract is "every read is 401"). A code the
# page prints ("HTTP 502" when the body has no error) is compared exactly
# as visible text in the DOM / dialog. The per-engine pins (ERROR_STATUSES,
# PACKAGED_FRAGMENT_STATUS, the [200]/[401] ProtectedReads checks) stay
# exact and are asserted on both engines separately.
EXACT_STATUSES = frozenset({401})


def status_view(code):
    if type(code) is int and code not in EXACT_STATUSES:
        return f"{code // 100}xx"
    return code   # 401, "failed" (no response), None


def request_target(path, query=""):
    """path?query with the query's parameters sorted (their order carries
    no meaning for the CP's routes)."""
    if not query:
        return path
    return f"{path}?{urlencode(sorted(parse_qsl(query, keep_blank_values=True)))}"


def url_target(url):
    parts = urlsplit(url)
    return request_target(parts.path, parts.query)


def parse_request(raw):
    """A raw HTTP/1.x request (text) as {"request": "METHOD target",
    "headers": [[name, value], ...] sorted, without semantic_http's
    IGNORED_HEADERS, "body": parsed JSON, else text, else None}."""
    import json
    head, _, body = raw.partition("\r\n\r\n")
    lines = head.split("\r\n")
    method, target, *_ = (lines[0].split(" ") + ["", ""])[:3]
    headers, chunked = [], False
    for line in lines[1:]:
        name, _, value = line.partition(":")
        name, value = name.strip().lower(), value.strip()
        if name == "transfer-encoding" and "chunked" in value.lower():
            chunked = True
        if name and name not in sem.IGNORED_HEADERS:
            headers.append([name, sem.normalize_content_type(value) if name == "content-type" else value])
    if chunked:
        decoded = sem.dechunk(body.encode("utf-8", "surrogateescape"))
        body = body if decoded is None else decoded.decode("utf-8", "replace")
    parts = urlsplit(target)
    try:
        parsed = json.loads(body) if body else None
    except ValueError:
        parsed = body
    return {"request": f"{method} {request_target(parts.path, parts.query)}", "headers": sorted(headers),
            "body": parsed}


# ── records ───────────────────────────────────────────────────────────────

def _custom(sides):
    def compare(expected, actual, path):
        if isinstance(expected, Element) or isinstance(actual, Element):
            where = ".".join(str(p) for p in path) or "<record>"
            if not (isinstance(expected, Element) and isinstance(actual, Element)):
                return [f"{where}: {sides[0]} {summarize(expected)} vs {sides[1]} {summarize(actual)}"]
            return dom_differences(expected, actual, path=where, sides=sides)
        return None
    return compare


def record_differences(expected, actual, *, unordered_paths=(), sides=("v0.9.7", "rust")):
    """Differences between two record trees (lists/dicts of JSON-like values
    and Element trees). JSON values follow semantic_http's rules with
    nothing volatile (the builders mask run-specific values at receipt, as
    cp_parity.py does) and error text compared (a toast's or dialog's
    message is what the user reads); lists are ordered except at
    `unordered_paths` (semantic_http path patterns, "*" = any key/index)."""
    if isinstance(expected, list) and isinstance(actual, list) and len(expected) != len(actual):
        head = [f"<records>: {len(expected)} records on {sides[0]} vs {len(actual)} on {sides[1]}"]
        return head + record_differences(expected[:len(actual)], actual[:len(expected)],
                                         unordered_paths=unordered_paths, sides=sides)
    return sem.value_differences(expected, actual, unordered_paths=unordered_paths, volatile={},
                                 compare_error_text=True, custom=_custom(sides))


def assert_same(case, records, *, unordered_paths=(), expected="hemlock", actual="rust"):
    """Fail `case` unless records[actual] is semantically equal to
    records[expected], listing every difference by path."""
    out = record_differences(records[expected], records[actual], unordered_paths=unordered_paths,
                             sides=("v0.9.7" if expected == "hemlock" else expected, actual))
    if out:
        case.fail(f"{len(out)} semantic difference(s) between {expected} and {actual}:\n  " + "\n  ".join(out))


# ── self-tests (no browser) ───────────────────────────────────────────────

PAGE = """<!DOCTYPE html><html><head><title>Witchgrid</title></head><body>
<main class="container wide">
  <section id="nodes" hx-get="/ui/nodes" hx-trigger="load, every 30s">
    <details class="node-card" open>
      <summary><strong>gpu-host</strong> <span class="meta">12s ago</span> seen 2026-12-22 10:00:01</summary>
      <div class="node-card-actions">
        <button class="row-action" onclick="editNode('gpu','gpu-host')">options</button>
        <button class="row-action" onclick="toggleAutoRestart('gpu',false)">disable auto-restart</button>
      </div>
      <a href="http://127.0.0.1:18080/health">health</a> <code>pid 7001</code>
    </details>
  </section>
  <form action="/api/settings" method="post"><input name="keep" value="5" data-wg-value="5" disabled></form>
</main></body></html>"""


class SemanticDomSelfTest(unittest.TestCase):
    """The normalizer and comparator on hand-written documents."""

    MASKS = lab_masks("/tmp/witchgrid-cp-parity-x", {18080: "chat"}) + list(TIME_MASKS)

    def diff(self, left, right, masks=None):
        masks = self.MASKS if masks is None else masks
        return dom_differences(parse_dom(left, masks), parse_dom(right, masks))

    def assertSame(self, left, right, **kwargs):
        self.assertEqual(self.diff(left, right, **kwargs), [])

    def assertDiffers(self, left, right, *needles):
        out = self.diff(left, right)
        self.assertTrue(out, "expected a difference")
        joined = "\n".join(out)
        for needle in needles:
            self.assertIn(needle, joined)
        return out

    def test_identical_documents_are_equal(self):
        self.assertSame(PAGE, PAGE)

    def test_attribute_reorder_is_equal(self):
        moved = PAGE.replace('<section id="nodes" hx-get="/ui/nodes" hx-trigger="load, every 30s">',
                             '<section hx-trigger="load, every 30s" hx-get="/ui/nodes" id="nodes">')
        moved = moved.replace('class="container wide"', 'class="wide container"')
        self.assertNotEqual(moved, PAGE)
        self.assertSame(PAGE, moved)

    def test_whitespace_change_is_equal(self):
        squeezed = re.sub(r">\s+<", "><", PAGE).replace("gpu-host</strong> <span", "gpu-host</strong>\n\t <span")
        spread = PAGE.replace("seen 2026", "seen\n      2026").replace("<button ", "<button\n   ")
        self.assertSame(PAGE, squeezed)
        self.assertSame(PAGE, spread)

    def test_htmx_transient_class_is_equal(self):
        self.assertSame(PAGE, PAGE.replace('class="node-card"', 'class="node-card htmx-settling"'))
        self.assertSame(PAGE, PAGE.replace("<form ", '<form class="htmx-request" '))

    def test_masked_timestamp_age_clock_and_port_are_equal(self):
        other = (PAGE.replace("12s ago", "13s ago").replace("2026-12-22 10:00:01", "2026-12-22 10:00:07")
                 .replace("</main>", "<p>updated 10:00:01</p></main>"))
        base = PAGE.replace("</main>", "<p>updated 10:00:09</p></main>")
        self.assertSame(base, other)
        # The same named service on another run's port: both mask to <port:chat>.
        masks_b = lab_masks("/tmp/witchgrid-cp-parity-y", {18999: "chat"}) + list(TIME_MASKS)
        self.assertEqual(dom_differences(parse_dom(PAGE, self.MASKS),
                                         parse_dom(PAGE.replace("18080", "18999"), masks_b)), [])

    def test_unmasked_pid_differs(self):
        # Fake agents report fixed PIDs; a wrong pid cell is a real difference.
        self.assertDiffers(PAGE, PAGE.replace("pid 7001", "pid 7002"), "'pid 7001'", "'pid 7002'")

    def test_unmapped_port_differs(self):
        # Only the lab's own ports are masked, by name: a different port fails.
        self.assertDiffers(PAGE, PAGE.replace("18080", "18081"), "@href", "<port:chat>", "18081")

    def test_changed_visible_text_differs(self):
        out = self.assertDiffers(PAGE, PAGE.replace(">options<", ">settings<"), "'options'", "'settings'")
        self.assertIn("button.row-action[1]", out[0])

    def test_missing_button_differs(self):
        gone = PAGE.replace("""<button class="row-action" onclick="toggleAutoRestart('gpu',false)">"""
                            "disable auto-restart</button>", "")
        out = self.assertDiffers(PAGE, gone, "missing on rust", "disable auto-restart")
        self.assertEqual(len(out), 1, out)

    def test_extra_element_differs(self):
        self.assertDiffers(PAGE, PAGE.replace("</form>", "<button>import</button></form>"), "only on rust", "import")

    def test_changed_hx_get_differs(self):
        self.assertDiffers(PAGE, PAGE.replace('hx-get="/ui/nodes"', 'hx-get="/ui/node"'),
                           "@hx-get", "'/ui/nodes'", "'/ui/node'")

    def test_changed_hx_trigger_and_handler_differ(self):
        self.assertDiffers(PAGE, PAGE.replace("every 30s", "every 5s"), "@hx-trigger")
        self.assertDiffers(PAGE, PAGE.replace("editNode('gpu'", "editNode('cpu'"), "@onclick")

    def test_changed_href_differs(self):
        self.assertDiffers(PAGE, PAGE.replace("/health", "/healthz"), "@href")

    def test_form_and_input_state_differ(self):
        self.assertDiffers(PAGE, PAGE.replace('action="/api/settings"', 'action="/api/setting"'), "@action")
        self.assertDiffers(PAGE, PAGE.replace('data-wg-value="5"', 'data-wg-value="6"'), "@data-wg-value")
        self.assertDiffers(PAGE, PAGE.replace(" disabled>", ">"), "@disabled", "missing on rust")
        self.assertDiffers(PAGE, PAGE.replace('name="keep"', 'name="kept"'), "@name")

    def test_class_change_differs(self):
        self.assertDiffers(PAGE, PAGE.replace('class="node-card"', 'class="node-card stale"'), "@class")

    def test_reordered_siblings_differ(self):
        swapped = PAGE.replace(
            """<button class="row-action" onclick="editNode('gpu','gpu-host')">options</button>
        <button class="row-action" onclick="toggleAutoRestart('gpu',false)">disable auto-restart</button>""",
            """<button class="row-action" onclick="toggleAutoRestart('gpu',false)">disable auto-restart</button>
        <button class="row-action" onclick="editNode('gpu','gpu-host')">options</button>""")
        self.assertDiffers(PAGE, swapped, "options")

    def test_status_class_and_exact_codes(self):
        self.assertEqual(status_view(200), status_view(201))
        self.assertEqual(status_view(502), status_view(500))
        self.assertNotEqual(status_view(200), status_view(500))      # changed class → different
        self.assertNotEqual(status_view(422), status_view(500))
        self.assertNotEqual(status_view(401), status_view(403))      # exact where the page depends on it
        self.assertEqual(status_view("failed"), "failed")
        a = [{"write_statuses": [["POST", "/services", status_view(500)]]}]
        b = [{"write_statuses": [["POST", "/services", status_view(200)]]}]
        out = record_differences(a, b)
        self.assertEqual(out, ["0.write_statuses.0.2: '5xx' != '2xx'"])
        self.assertEqual(record_differences(a, [{"write_statuses": [["POST", "/services", status_view(502)]]}]), [])

    def test_records_with_doms_report_paths(self):
        masks = self.MASKS
        a = [{"page": "/", "dom": parse_dom(PAGE, masks), "cp_paths": ["GET /ui/nodes"]}]
        b = [{"page": "/", "dom": parse_dom(PAGE.replace(">options<", ">settings<"), masks),
              "cp_paths": ["GET /ui/nodes", "GET /ui/stats"]}]
        out = record_differences(a, b)
        self.assertTrue(any(line.startswith("0.dom > html > body") and "'options'" in line for line in out), out)
        self.assertTrue(any(line.startswith("0.cp_paths") for line in out), out)
        self.assertEqual(record_differences(a, [{"page": "/", "dom": parse_dom(PAGE, masks),
                                                 "cp_paths": ["GET /ui/nodes"]}]), [])

    def test_unordered_paths_are_multisets(self):
        a = [{"agents": {"gpu": [{"path": "/a"}, {"path": "/b"}]}}]
        b = [{"agents": {"gpu": [{"path": "/b"}, {"path": "/a"}]}}]
        self.assertTrue(record_differences(a, b))
        self.assertEqual(record_differences(a, b, unordered_paths=("*.agents.*",)), [])
        c = [{"agents": {"gpu": [{"path": "/b"}, {"path": "/c"}]}}]
        self.assertTrue(record_differences(a, c, unordered_paths=("*.agents.*",)))

    def test_json_types_and_error_text_are_compared(self):
        self.assertTrue(record_differences([{"ok": True}], [{"ok": 1}]))
        self.assertTrue(record_differences([{"error": "spawn exploded"}], [{"error": "spawn failed"}]))

    def test_request_targets_and_raw_requests(self):
        self.assertEqual(request_target("/api/hf/files", "b=2&a=1"), request_target("/api/hf/files", "a=1&b=2"))
        self.assertNotEqual(request_target("/api/hf/files", "a=1"), request_target("/api/hf/files", "a=2"))
        one = parse_request("POST /completion HTTP/1.1\r\nHost: x\r\nContent-Length: 13\r\n"
                            "Date: Mon\r\nContent-Type: application/json\r\n\r\n{\"n\": 1, \"p\":2}")
        two = parse_request("POST /completion HTTP/1.1\r\nContent-Type: application/json\r\nHost: x\r\n"
                            "Content-Length: 99\r\n\r\n{\"p\":2,\"n\":1}")
        self.assertEqual(record_differences([one], [two]), [])
        three = parse_request("POST /completion HTTP/1.1\r\nHost: x\r\n\r\n{\"p\":3,\"n\":1}")
        self.assertTrue(record_differences([one], [three]))

    def test_entities_and_quoting_are_equal(self):
        self.assertSame('<p title="a &amp; b">x &lt; y</p>', "<p title='a &#38; b'>x &#60; y</p>")


if __name__ == "__main__":
    unittest.main(verbosity=2)
