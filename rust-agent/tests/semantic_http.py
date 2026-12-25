"""Semantic HTTP response comparison for the v0.9.7 oracle suites.

Why: the bar for the Rust agent is FEATURE parity with Hemlock v0.9.7
(Nina, 2026-12-22), not a byte-for-byte port. Comparing raw responses
byte-for-byte kept failing on bytes no client reads: a Content-Length that
differs because a PID has another digit count, the header set/order, Date,
and PIDs/ports/timestamps that differ between two runs by construction.
`assert_semantically_equal` compares what a v0.9.7 CP, CLI or dashboard
(or another HTTP client) actually acts on, and nothing else.

COMPARED (a difference fails):
- The status CODE, exactly (2xx vs 4xx vs 5xx, and 200/201/202/204, 400/422,
  401/403, 404, 409, ...), plus the sequence of interim 1xx codes. A side
  that sent no parseable response compares as status None.
- Every response header NOT in IGNORED_HEADERS (or `ignore_headers`), as a
  multiset of (lower-cased name, value). That keeps Content-Type (media type
  and parameters, case/spacing-normalized), WWW-Authenticate and any other
  auth-relevant or application header (e.g. X-Witchgrid-Alias); a header
  present on one side only fails.
- Each side's own framing: when Content-Length is present it must equal the
  byte length of the body that side sent (checked per side, so a body that
  is one digit longer on one side is fine; a lying Content-Length is not).
- JSON bodies (media type application/json or */*+json) are parsed and the
  values compared: same keys (a missing or extra field fails), same JSON
  type (bool, int, float, string, null, array, object are distinct: a
  changed type fails), equal values. Lists are ordered unless their path is
  in `unordered_paths` (then compared as multisets).
- Non-JSON bodies (logs, SSE, HTML, plain text) are decoded and compared as
  text after the side's own normalizer (`HttpResponse.norm`), or only by the
  `required_substrings` when given (what a client relies on).

NOT COMPARED:
- The reason phrase and the HTTP minor version of the status line.
- Header order and header-name case; Date, Server, Content-Length (beyond
  the per-side consistency check above), Connection, Keep-Alive and
  Transfer-Encoding (framing; a chunked body is de-chunked first).
- JSON object key order and whitespace.
- Values under keys in `volatile` (default DEFAULT_VOLATILE: PIDs, ports,
  timestamps, durations, temp/log paths): when the two values differ, both
  must still satisfy the key's type check (int > 0, a valid port, a number,
  a non-empty string). Equal values always pass. Pass `volatile={}` when both
  sides come from the same run (e.g. the same service before and after an
  owner handoff, or a golden expected body), so those stay exact.
- Error-message TEXT: a string under an "error" key, and the "message" /
  "witchgrid" strings inside an "error" object, must be present and be
  strings on both sides, but their text is not compared; machine-readable
  members of an error object ("code", "type", "kind", ...) stay exact. Pass
  `compare_error_text=True` where the text is the only discriminator a test
  has (e.g. route-miss 404 vs handler 404 in the dispatch tests).
- Keys named in `ignore_fields` (a bare key matches anywhere; a dotted path
  like "services.*.uptime_s" matches that path, "*" = any key or index).
- Temp roots in strings: each of `roots` is replaced by "<root>" first.

`value_differences` applies the same JSON rules to any two JSON-like values
(dicts, lists, scalars) outside an HTTP response, e.g. records a browser
suite builds; its `custom` hook lets a caller compare its own leaf types
(rust-cp/tests/semantic_dom.py: parsed DOM trees) with their own diff.

`HttpResponse` deliberately has no `==`: comparing two of them with plain
equality would silently fall back to identity, so use `assert_parity`,
which walks dicts/lists/tuples and sends every HttpResponse leaf through
`assert_semantically_equal` and every other leaf through `==`.
"""

import fnmatch
import json
import math
import re


IGNORED_HEADERS = frozenset({"date", "server", "content-length", "connection", "keep-alive",
                             "transfer-encoding"})

_NO_BODY_STATUSES = (204, 304)


def positive_int(value):
    return type(value) is int and value > 0


def valid_port(value):
    return type(value) is int and 0 < value < 65536


def number(value):
    return type(value) in (int, float) and math.isfinite(value)


def timestamp(value):
    # SQLite datetime text, ISO 8601 or epoch seconds/millis.
    return (type(value) is str and value != "") or number(value)


def non_empty_str(value):
    return type(value) is str and value != ""


DEFAULT_VOLATILE = {
    "pid": positive_int, "pgid": positive_int, "sid": positive_int,
    "agent_pid": positive_int, "server_pid": positive_int,
    "port": valid_port, "agent_port": valid_port,
    "started_at": timestamp, "stopped_at": timestamp, "t": number,
    "uptime_s": number, "waited_s": number, "elapsed_s": number,
    "log_path": non_empty_str,
}

ERROR_TEXT_KEYS = ("message", "witchgrid")

_MISSING = object()


class HttpResponse:
    """One parsed HTTP response.

    `body` is the raw (de-chunked) body bytes; `json` is the parsed body,
    after the side's normalizer, or _MISSING when the body is not JSON;
    `text` is the decoded body after the normalizer. `norm` is the per-run
    normalizer (a callable over JSON values and strings) or None."""

    __slots__ = ("status", "reason", "headers", "body", "interim", "head_request", "json", "text",
                 "what")
    __hash__ = None

    def __init__(self, status, headers=(), body=b"", *, reason="", interim=(), head_request=False,
                 norm=None, errors="replace", what="response"):
        self.status = status
        self.reason = reason
        self.headers = [(str(k), str(v)) for k, v in headers]
        self.body = bytes(body)
        self.interim = tuple(interim)
        self.head_request = head_request
        self.what = what
        norm = norm or (lambda value: value)
        text = self.body.decode("utf-8", errors)
        self.text = norm(text)
        self.json = _MISSING
        if is_json_type(self.header("content-type")):
            try:
                self.json = norm(json.loads(text))
            except ValueError:
                self.json = _MISSING

    def __eq__(self, other):
        raise TypeError("compare HttpResponse with assert_semantically_equal / assert_parity, not ==")

    def header(self, name, default=None):
        values = self.header_values(name)
        return values[0] if values else default

    def header_values(self, name):
        return [v for k, v in self.headers if k.lower() == name.lower()]

    def __repr__(self):
        return (f"HttpResponse({self.what}: {self.status} {self.reason!r}, headers={self.headers!r}, "
                f"body={self.body[:400]!r})")


def is_json_type(content_type):
    if not content_type:
        return False
    media = content_type.split(";", 1)[0].strip().lower()
    return media == "application/json" or media.endswith("+json")


def normalize_content_type(value):
    media, *params = value.split(";")
    out = [media.strip().lower()]
    for param in params:
        name, _, val = param.strip().partition("=")
        name = name.strip().lower()
        val = val.strip().strip('"')
        out.append(f"{name}={val.lower() if name == 'charset' else val}")
    return "; ".join(out)


def dechunk(body):
    """The payload of a complete chunked body (chunk extensions dropped,
    trailers not supported), or None when it is truncated or malformed."""
    return _dechunk(body)


def _dechunk(body):
    out, rest = b"", body
    while True:
        line, sep, rest = rest.partition(b"\r\n")
        if not sep:
            return None
        try:
            size = int(line.split(b";", 1)[0].strip(), 16)
        except ValueError:
            return None
        if size == 0:
            return out
        if len(rest) < size + 2 or rest[size:size + 2] != b"\r\n":
            return None
        out, rest = out + rest[:size], rest[size + 2:]


def parse_response(raw, *, head_request=False, norm=None, errors="replace", what="response"):
    """An HttpResponse from a raw HTTP/1.x response stream read to EOF.
    Interim 1xx responses are recorded; an empty stream (closed without a
    response) or bytes that are not an HTTP response give status None with
    the raw bytes as body. The Content-Length framing of the final response
    is checked here against the raw bytes that followed it."""
    interim = []
    while True:
        head, sep, rest = raw.partition(b"\r\n\r\n")
        match = re.match(rb"HTTP/1\.[01] (\d{3})(?: ([^\r\n]*))?(?:\r\n|$)", head)
        if not sep or not match:
            return HttpResponse(None, (), raw, interim=interim, head_request=head_request, norm=norm,
                                errors=errors, what=what)
        status = int(match.group(1))
        if 100 <= status < 200 and status != 101:
            interim.append(status)
            raw = rest
            continue
        headers = []
        for field in head.decode("latin-1").split("\r\n")[1:]:
            name, _, value = field.partition(":")
            headers.append((name.strip(), value.strip()))
        body = rest
        if any(k.lower() == "transfer-encoding" and "chunked" in v.lower() for k, v in headers):
            decoded = _dechunk(rest)
            if decoded is None:
                raise AssertionError(f"{what}: malformed chunked body: {rest[:200]!r}")
            body = decoded
        response = HttpResponse(status, headers, body, reason=(match.group(2) or b"").decode("latin-1"),
                                interim=interim, head_request=head_request, norm=norm, errors=errors,
                                what=what)
        check_framing(response)
        return response


def from_client(response, body, *, head_request=False, norm=None, what="response"):
    """An HttpResponse from http.client's response and its read() bytes."""
    return HttpResponse(response.status, response.getheaders(), body, reason=response.reason,
                        head_request=head_request, norm=norm, what=what)


def check_framing(response):
    """Each Content-Length must equal the body length that side sent."""
    if response.status is None or response.head_request or response.status in _NO_BODY_STATUSES:
        return
    for value in response.header_values("content-length"):
        if not value.isdigit() or int(value) != len(response.body):
            raise AssertionError(f"{response.what}: Content-Length {value!r} but {len(response.body)} "
                                 f"body bytes: {response!r}")


def _header_view(response, ignore):
    view = []
    for name, value in response.headers:
        name = name.lower()
        if name in ignore:
            continue
        view.append((name, normalize_content_type(value) if name == "content-type" else value))
    return sorted(view)


def application_headers(response, ignore_headers=()):
    """The header view assert_semantically_equal compares: sorted
    (lower-case name, value) pairs without IGNORED_HEADERS (and
    `ignore_headers`), Content-Type normalized. For callers that pin or
    compare headers of answers they record in another shape."""
    return _header_view(response, IGNORED_HEADERS | {h.lower() for h in ignore_headers})


def _path_text(path):
    return ".".join(str(p) for p in path) or "<body>"


def _path_matches(pattern, path):
    parts = pattern.split(".")
    return len(parts) == len(path) and all(p == "*" or fnmatch.fnmatchcase(str(s), p)
                                           for p, s in zip(parts, path))


class _Rules:
    def __init__(self, ignore_fields, unordered_paths, volatile, compare_error_text, roots, custom=None):
        self.custom = custom
        self.ignore_keys = {f for f in ignore_fields if "." not in f}
        self.ignore_paths = [f for f in ignore_fields if "." in f]
        self.unordered = list(unordered_paths)
        self.volatile = dict(DEFAULT_VOLATILE if volatile is None else volatile)
        self.compare_error_text = compare_error_text
        self.roots = [str(r) for r in roots if str(r)]

    def ignored(self, path):
        return bool(path) and (path[-1] in self.ignore_keys or any(_path_matches(p, path)
                                                                   for p in self.ignore_paths))

    def unordered_at(self, path):
        return any(_path_matches(p, path) for p in self.unordered) or (not path and "" in self.unordered)

    def string(self, value):
        for root in self.roots:
            value = value.replace(root, "<root>")
        return value


def _json_kind(value):
    if value is None:
        return "null"
    return {bool: "bool", int: "int", float: "float", str: "string", list: "array",
            dict: "object"}.get(type(value), type(value).__name__)


def _compare(expected, actual, path, rules, out, *, in_error=False):
    if rules.ignored(path):
        return
    if rules.custom is not None:
        found = rules.custom(expected, actual, path)
        if found is not None:
            out.extend(found)
            return
    key = path[-1] if path else None
    if isinstance(expected, str) and isinstance(actual, str):
        expected, actual = rules.string(expected), rules.string(actual)
    if not rules.compare_error_text and isinstance(expected, str) and isinstance(actual, str) and (
            key == "error" or (in_error and key in ERROR_TEXT_KEYS)):
        return  # error text: presence and type are what clients rely on
    if _json_kind(expected) != _json_kind(actual):
        check = rules.volatile.get(key)
        if check is not None and check(expected) and check(actual):
            return  # e.g. a duration as 2 vs 0.5: both numbers
        if check is not None:
            out.append(f"{_path_text(path)}: volatile {key!r} type changed: "
                       f"{expected!r} ({_json_kind(expected)}) vs {actual!r} ({_json_kind(actual)})")
        else:
            out.append(f"{_path_text(path)}: type {_json_kind(expected)} != {_json_kind(actual)}: "
                       f"{expected!r} vs {actual!r}")
        return
    if isinstance(expected, dict):
        for missing in [k for k in expected if k not in actual]:
            out.append(f"{_path_text(path + (missing,))}: missing (expected {expected[missing]!r})")
        for extra in [k for k in actual if k not in expected]:
            out.append(f"{_path_text(path + (extra,))}: unexpected field ({actual[extra]!r})")
        for k in expected:
            if k in actual:
                _compare(expected[k], actual[k], path + (k,), rules, out,
                         in_error=in_error or k == "error")
        return
    if isinstance(expected, list):
        if rules.unordered_at(path):
            _compare_multiset(expected, actual, path, rules, out, in_error)
            return
        if len(expected) != len(actual):
            out.append(f"{_path_text(path)}: {len(expected)} items != {len(actual)}: {expected!r} vs {actual!r}")
            return
        for i, (e, a) in enumerate(zip(expected, actual)):
            _compare(e, a, path + (i,), rules, out, in_error=in_error)
        return
    if expected == actual:
        return
    check = rules.volatile.get(key)
    if check is not None:
        if not (check(expected) and check(actual)):
            out.append(f"{_path_text(path)}: volatile {key!r} fails its type check "
                       f"({check.__name__}): {expected!r} vs {actual!r}")
        return
    out.append(f"{_path_text(path)}: {expected!r} != {actual!r}")


def _compare_multiset(expected, actual, path, rules, out, in_error):
    left = list(range(len(actual)))
    unmatched = []
    for e in expected:
        for j in left:
            probe = []
            _compare(e, actual[j], path + ("*",), rules, probe, in_error=in_error)
            if not probe:
                left.remove(j)
                break
        else:
            unmatched.append(e)
    if unmatched or left:
        out.append(f"{_path_text(path)} (unordered): expected-only {unmatched!r}, "
                   f"actual-only {[actual[j] for j in left]!r}")


def value_differences(expected, actual, *, path=(), ignore_fields=(), unordered_paths=(), volatile=None,
                      compare_error_text=False, roots=(), custom=None):
    """The differences between two JSON-like values under the JSON-body
    rules above (same keys, same JSON types, equal values, lists ordered
    unless in `unordered_paths`, `volatile`, error text, `roots`), as
    "path: ..." lines. `path` prefixes every reported path. `custom`, when
    given, is called as custom(expected, actual, path) before the built-in
    rules at every node; a list it returns (possibly empty) is that node's
    result, None falls through to the built-in rules."""
    rules = _Rules(ignore_fields, unordered_paths, volatile, compare_error_text, roots, custom)
    out = []
    _compare(expected, actual, tuple(path), rules, out)
    return out


def semantic_differences(expected, actual, *, ignore_fields=(), unordered_paths=(), volatile=None,
                         compare_error_text=False, roots=(), ignore_headers=(), required_substrings=None):
    """The list of differences assert_semantically_equal would report."""
    rules = _Rules(ignore_fields, unordered_paths, volatile, compare_error_text, roots)
    out = []
    for side in (expected, actual):
        try:
            check_framing(side)
        except AssertionError as exc:
            out.append(f"framing: {exc}")
    if expected.status != actual.status:
        out.append(f"status {expected.status} != {actual.status}")
    if expected.interim != actual.interim:
        out.append(f"interim 1xx {list(expected.interim)} != {list(actual.interim)}")
    e_headers = application_headers(expected, ignore_headers)
    a_headers = application_headers(actual, ignore_headers)
    if e_headers != a_headers:
        out.append(f"headers: expected-only {sorted(set(e_headers) - set(a_headers))}, "
                   f"actual-only {sorted(set(a_headers) - set(e_headers))}")
    if expected.head_request or actual.head_request:
        return out
    if required_substrings is not None:
        for side, label in ((expected, "expected"), (actual, "actual")):
            for needle in required_substrings:
                if needle not in side.text:
                    out.append(f"{label} body lacks {needle!r}")
        return out
    e_json, a_json = expected.json is not _MISSING, actual.json is not _MISSING
    if e_json and a_json:
        _compare(expected.json, actual.json, (), rules, out)
    elif e_json or a_json:
        out.append(f"body: JSON on one side only: {expected.body[:200]!r} vs {actual.body[:200]!r}")
    elif rules.string(expected.text) != rules.string(actual.text):
        out.append(f"body text: {expected.text[:2000]!r} != {actual.text[:2000]!r}")
    return out


def assert_semantically_equal(expected, actual, *, ignore_fields=(), unordered_paths=(), volatile=None,
                              compare_error_text=False, roots=(), ignore_headers=(),
                              required_substrings=None, msg=None):
    """Fail unless `actual` is semantically equal to `expected` (usually the
    v0.9.7 Hemlock response and the Rust one); see the module docstring for
    exactly what is and is not compared."""
    out = semantic_differences(expected, actual, ignore_fields=ignore_fields,
                               unordered_paths=unordered_paths, volatile=volatile,
                               compare_error_text=compare_error_text, roots=roots,
                               ignore_headers=ignore_headers, required_substrings=required_substrings)
    if out:
        detail = "\n  ".join(out)
        prefix = f"{msg}: " if msg else ""
        raise AssertionError(f"{prefix}responses differ semantically:\n  {detail}\n"
                             f"expected {expected!r}\nactual   {actual!r}")


def assert_parity(expected, actual, *, path="", strict_types=False, **options):
    """Walk two result trees (dicts, lists, tuples). HttpResponse leaves go
    through assert_semantically_equal(**options); other leaves must be ==.
    strict_types=True also requires the same type for those other leaves, so
    True vs 1 and 1 vs 1.0 (equal under ==) fail as they would in a JSON
    body; use it for trees built from parsed JSON or SQLite rows."""
    where = path or "<root>"
    if isinstance(expected, HttpResponse) or isinstance(actual, HttpResponse):
        if not (isinstance(expected, HttpResponse) and isinstance(actual, HttpResponse)):
            raise AssertionError(f"{where}: {expected!r} vs {actual!r}")
        assert_semantically_equal(expected, actual, msg=where, **options)
    elif isinstance(expected, dict) and isinstance(actual, dict):
        if list(expected) != list(actual) and set(expected) != set(actual):
            raise AssertionError(f"{where}: keys {sorted(map(str, expected))} != {sorted(map(str, actual))}")
        for key in expected:
            assert_parity(expected[key], actual[key], path=f"{path}.{key}" if path else str(key),
                          strict_types=strict_types, **options)
    elif isinstance(expected, (list, tuple)) and isinstance(actual, (list, tuple)) and \
            type(expected) is type(actual):
        if len(expected) != len(actual):
            raise AssertionError(f"{where}: {len(expected)} items != {len(actual)}: {expected!r} vs {actual!r}")
        for i, (e, a) in enumerate(zip(expected, actual)):
            assert_parity(e, a, path=f"{path}[{i}]", strict_types=strict_types, **options)
    elif strict_types and type(expected) is not type(actual):
        raise AssertionError(f"{where}: type {type(expected).__name__} != {type(actual).__name__}: "
                             f"{expected!r} vs {actual!r}")
    elif expected != actual:
        raise AssertionError(f"{where}: {expected!r} != {actual!r}")
