"""Observe the pinned listing body with a supplied fallible row fingerprint."""
import hashlib
import json
import platform
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_listing_lingering_source as lingering
import run_listing_member_source as member
from run_listing_member_source import listing, capacity, server, PROFILES, INVOKE

CASES = json.loads((server.FIXTURES / "inventory_listing_fingerprint_cases.json").read_text())
RAW = member.profile_raw
OVERFLOW = '{"2":2147483647,"0":1,"1":-1}'
REFUSALS = {"first-refusal": '{"binary":"local"}', "server-refusal": RAW("full"),
            "member-refusal": RAW("success-a"), "null-refusal": None}
CALLER = lingering.CALLER.replace('if (raw == "[7]")', 'if (raw == "[7]" || raw == "[2]" || raw == "[1]")')
old = '    if (raw == null) { return ""; }\n    return "fp:" + raw;'
new = r'''    if ((sample == "first-refusal" && raw == "{\"binary\":\"local\"}") ||
        (sample == "server-refusal" && raw == "{\"fixture\":\"full\"}") ||
        (sample == "member-refusal" && raw == "{\"fixture\":\"success-a\"}") ||
        (sample == "null-refusal" && raw == null)) { throw "fingerprint refusal"; }
    if (raw == null) { return "callback:null"; }
    return "callback:" + raw;'''
assert CALLER.count(old) == 1
CALLER = CALLER.replace(old, new)
old = 'fn parse_or_null(raw) {'
new = r'''fn parse_or_null(raw) {
    if (raw == "{\"2\":2147483647,\"0\":1,\"1\":-1}" || raw == "{\"7\":3}" ||
        raw == "{\"2\":3}" || raw == "{\"1\":4}") { trace.push(["vram", raw]); }'''
assert CALLER.count(old) == 1
CALLER = CALLER.replace(old, new)


def setup(path, name):
    lingering.setup(path, "success")
    with sqlite3.connect(path) as db:
        db.executescript(CASES[name])
    db.close()


def queries_for(count):
    queries = [[member.LIST_QUERY, []]]
    for key in ("key", None, "other")[:min(count, 3)]:
        queries.extend([[server.MEMBERS_QUERY, [key]], [server.PROFILES_QUERY, [key]]])
    if count > 3:
        queries.extend([[member.MEMBER_QUERY, [key]] for key in ("key", "key", "key", "other")[:count - 3]])
    return queries


def check_trace(name, observation):
    trace = observation["trace"]
    raw = RAW
    local = '{"binary":"local"}'
    expected = [local, local, local, '{"binary":"remote-dead"}', '{"binary":"unhealthy"}', raw("full"),
                raw("partial"), raw("partial"), raw("absent"), None,
                raw("ctx-fail"), raw("success-a"), raw("slot-fail"), raw("success-b")]
    count = {"empty": 0, "first-refusal": 2, "server-refusal": 6, "null-refusal": 10, "member-refusal": 12}.get(name, 14)
    lookups = [event for event in trace if event[0] == "lookup"]
    assert lookups == [["lookup", value, "string"] for value in expected[:count]], (name, lookups)
    fp_values = [local, raw("full"), raw("partial"), raw("absent"), None,
                 raw("ctx-fail"), raw("success-a"), raw("slot-fail"), raw("success-b")]
    fp_count = {"empty": 0, "first-refusal": 1, "server-refusal": 2, "null-refusal": 5, "member-refusal": 7}.get(name, 9)
    assert [event for event in trace if event[0] == "fp"] == [["fp", value] for value in fp_values[:fp_count]]
    # Independently assert source GPU, projection lookup and liveness before
    # the callback. The Rust trace observes decision lookups, not projection.
    if name in REFUSALS:
        assert trace[-1] == ["fp", REFUSALS[name]]
        if name == "first-refusal":
            assert trace[-5:] == [["lookup", local, "string"], ["group", 32], ["gpu", "[7]"], ["lookup", local, "string"], ["fp", local]]
        elif name == "null-refusal":
            assert trace[-3:] == [["lookup", None, "string"], ["alive", 10], ["fp", None]]
        else:
            assert trace[-4:] == [["gpu", "[7]"], ["lookup", REFUSALS[name], "string"], ["alive", 10 if name == "server-refusal" else 999], ["fp", REFUSALS[name]]]
    if name != "empty" and name != "first-refusal":
        assert trace[3:9] == [["group", 32], ["gpu", "[2]"], ["lookup", local, "string"], ["fp", local], ["vram", '{"2":3}'], ["vram", '{"2":3}']]
    index = 0
    projected = []
    for event in trace:
        if event[0] == "lookup":
            if index in {0, 2, 3, 4, 6}:
                projected.append(["row_binary", event[1]])
            index += 1
        elif event[0] not in ("gpu", "vram"):
            projected.append(event)
    observation["trace"] = projected


def main():
    compiler, rust_test = map(Path, sys.argv[1:])
    assert platform.system() == "Linux" and platform.machine() == "x86_64"
    assert compiler.is_absolute() and rust_test.is_absolute()
    inventory = capacity.inventory
    for path, expected in (
        (compiler, inventory.COMPILER_SHA256),
        (compiler.parent / "libhemlock_runtime.a", inventory.RUNTIME_SHA256),
        (compiler.parent / "runtime/include/hemlock_runtime.h", "d56976fb40c22ed145dc3be29f2a1ee968f0b9d470e20ca36a55b931c64225ef"),
        (compiler.parent / "runtime/include/hemlock_value.h", "8e494074750582a7fc40aef0b56686e75881a79c11be6f76f53c743c79abdbff"),
        (compiler.parent / "stdlib/json.hml", "bcd0e5ab8a935658f03972959472c10ac1a4ce49505d4b44f543a2a1ef13809a"),
        (compiler.parent / "stdlib/env.hml", "ec01f289f6fe40cd327ff0a3f0470838b955addabc994f5022daef9078c54fb5"),
        (compiler.parent / "stdlib/sqlite.hml", listing.SQLITE_SHA256),
    ):
        assert listing.digest(path) == expected, path
    with tempfile.TemporaryDirectory(prefix="witchgrid-listing-fingerprint-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"), "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        source = inventory.pinned_source("agent/services.hml", env)
        listing.effects.extract(source, 81, 156, listing.SCHEMA_SHA256)
        fragments = [listing.effects.extract(source, start, end, sha) for start, end, sha in listing.FRAGMENTS]
        for start, end, sha in listing.FRAGMENTS:
            print(f"services.hml:{start}-{end} sha256={sha}", flush=True)
        shared = listing.effects.extract(source, 2117, 2170, server.SHARED_SHA256)
        lora = subprocess.check_output(["git", "show", f"{inventory.REVISION}:agent/lora_share.hml"],
                                      cwd=inventory.TESTS, env=env, timeout=10)
        assert capacity.digest(lora) == capacity.SOURCE_SHA256
        helpers = b"".join(lora.splitlines(keepends=True)[194:211])
        assert capacity.digest(helpers) == capacity.HELPERS_SHA256
        print(f"services.hml:2117-2170 sha256={server.SHARED_SHA256}", flush=True)
        print(f"lora_share.hml:195-211 sha256={capacity.HELPERS_SHA256}", flush=True)
        # The supplied parse effect replaces only the standalone parse helper;
        # row_binary, vram_total, list_services, shared_view and capacity are exact.
        lingering = listing.effects.extract(source, 287, 296, "0a7908fe19df299ac80e6f4b98cf0714f95f5ad6072c5cfb6dc35dc21afa71e1")
        window = listing.effects.extract(source, 1518, 1518, "a329a86c2a18c719b31d6777438605e0e3fcfcf3455daad89a223d4a27ae6f83")
        # Rename only the binary declaration for observation and explicit
        # typed refusal. The listing and lingering bodies are exact.
        assert fragments[0].count(b"fn row_binary(") == 1
        fragments[0] = fragments[0].replace(b"fn row_binary(", b"fn pinned_row_binary(", 1)
        print("services.hml:287-296 sha256=0a7908fe19df299ac80e6f4b98cf0714f95f5ad6072c5cfb6dc35dc21afa71e1", flush=True)
        program = CALLER.encode() + b"\n".join(fragments[:3]) + window + lingering + helpers + shared + INVOKE.encode()
        (root / "compose.hml").write_bytes(program)
        print(f"generated fixture sha256={hashlib.sha256(program).hexdigest()}", flush=True)
        subprocess.run([compiler, "compose.hml", "--runtime", compiler.parent, "-o", "compose"],
                       cwd=root, env=env, check=True, timeout=60)
        for profile in PROFILES.values():
            capacity.check_boundary(profile)
        observations, before = {}, {}
        for name in CASES:
            oracle, rust = (root / "data" / f"{name}-{kind}.db" for kind in ("oracle", "rust"))
            for path in (oracle, rust):
                setup(path, name)
                before[path] = (listing.digest(path), member.snapshot(path))
            assert before[oracle] == before[rust]
            run_env = env | {"PATH": str(root / "empty"), "LISTING_DB": str(oracle),
                             "LISTING_PROFILES": json.dumps(PROFILES), "LISTING_CASE": name}
            def run(sample):
                result = subprocess.run([root / "compose"], cwd=root,
                                        env=run_env | {"LISTING_CASE": sample}, capture_output=True, timeout=10)
                assert result.returncode == 0 and not result.stderr, (sample, result.returncode, result.stdout, result.stderr)
                return json.loads(result.stdout)
            observation = run(name)
            print(f"{name}: {json.dumps(observation)}", flush=True)
            queries = observation.pop("queries")
            if name in REFUSALS:
                assert observation["listing"] is None and observation["error"] == "fingerprint refusal", observation
                assert queries == queries_for({"first-refusal": 0, "server-refusal": 0, "null-refusal": 3, "member-refusal": 4}[name])
                # The same unchanged body with a successful callback proceeds
                # into overflow or shared discovery on this very database.
                natural = run("natural")
                print(f"{name} unrefused source: {json.dumps(natural)}", flush=True)
                prefix = observation["trace"]
                assert natural["trace"][:len(prefix)] == prefix
                later = natural["trace"][len(prefix):]
                if name in ("first-refusal", "null-refusal"):
                    assert later == [["vram", OVERFLOW], ["vram", OVERFLOW]], later
                    assert natural["listing"] is None and natural["error"].endswith("Integer overflow: i32 addition"), natural
                    assert natural["queries"] == queries
                else:
                    assert later[:2] == [["vram", '{"7":3}'], ["vram", '{"7":3}']], later
                    assert natural["error"] is None and len(natural["listing"]) == 9
                    assert natural["queries"] == queries_for(7)
                    row_id = "server" if name == "server-refusal" else "member-a"
                    row = next(row for row in natural["listing"] if row["id"] == row_id)
                    assert row["shared"]["role"] == ("server" if row_id == "server" else "member") and row["vram_total_mb"] == 3
            else:
                assert observation["error"] is None
                assert len(observation["listing"]) == (0 if name == "empty" else 9)
                assert queries == queries_for(0 if name == "empty" else 7)
            check_trace(name, observation)
            # The pinned source dlopens the system SQLite, the one Python links.
            assert observation["version"] == sqlite3.sqlite_version, (name, observation["version"])
            observations[name] = {"path": str(rust), "observation": observation}
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture",
                        "listing_storage::listing_lingering::listing_fingerprint::listing_fingerprint_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")}, input=json.dumps(observations),
                       text=True, check=True, timeout=30)
        for path, (digest, rows) in before.items():
            assert listing.digest(path) == digest, path
            assert member.snapshot(path) == rows, path
        print("Separate reopened read-only SQLite hashes and row/schema snapshots verified.", flush=True)
    print("v0.9.7 listing fingerprint composition oracle passed: 6 cases (2 matches, 4 callback refusal prefixes)", flush=True)


if __name__ == "__main__":
    main()
