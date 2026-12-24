"""Compare pinned listing/lingering with supplied typed discovery and lookup observation."""
import hashlib
import json
import platform
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_listing_member_source as member
from run_listing_member_source import listing, capacity, server, PROFILES, INVOKE

CASES = json.loads((server.FIXTURES / "inventory_listing_lingering_cases.json").read_text())
ROWS = (server.FIXTURES / "inventory_listing_lingering.sql").read_text()
CALLER = member.CALLER.replace('import { parse, stringify }', 'import { parse as json_parse, stringify }')
CALLER = CALLER.replace('fn stopped_row_lingering(row): bool {\n    trace.push(["linger", parse(stringify(row))]);\n    return row.id != "skip";\n}', r'''fn parse(raw) {
    if (raw == "[7]") { trace.push(["gpu", raw]); }
    return json_parse(raw);
}
fn row_binary(raw): string {
    let binary = pinned_row_binary(raw);
    trace.push(["lookup", raw, typeof(binary)]);
    if (typeof(binary) != "string" && sample != "natural") { throw "non-string binary"; }
    return binary;
}
fn group_alive(pid): bool {
    trace.push(["group", pid]);
    return pid == 32;
}
fn service_healthy(pid, binary): bool {
    trace.push(["health", pid, binary]);
    return pid != 35;
}''')
assert 'fn stopped_row_lingering' not in CALLER
CALLER = CALLER.replace('return pid != 40;', 'return pid != 40 && pid != 34;')


def setup(path, name):
    member.setup(path, "success")
    with sqlite3.connect(path) as db:
        db.executescript(ROWS)
        db.executescript(CASES[name])
    db.close()


def check_trace(name, observation):
    # Assert every source lookup, then remove exactly the projection lookups
    # from the comparison trace. Rust observes only the decision lookups.
    lookups = [event for event in observation["trace"] if event[0] == "lookup"]
    local = '{"binary":"local"}'
    raw = member.profile_raw
    expected = [local, local, local, '{"binary":"remote-dead"}', '{"binary":"unhealthy"}', raw("full")]
    if name == "success":
        expected += [raw("partial"), raw("partial"), raw("absent"), None,
                     raw("ctx-fail"), raw("success-a"), raw("slot-fail"), raw("success-b")]
        decision = {0, 2, 3, 4, 6}
    elif name in ("lookup-refusal", "shared-refusal"):
        expected += ['{"binary":42}']
        decision = {0, 2, 3, 4, 6}
    elif name == "first-refusal":
        expected = ['{"binary":false}']
        decision = {0}
    else:
        expected = []
        decision = set()
    types = ["string"] * len(expected)
    if name in ("lookup-refusal", "shared-refusal"):
        types[-1] = "i32"
    elif name == "first-refusal":
        types[-1] = "bool"
    assert lookups == [["lookup", value, kind] for value, kind in zip(expected, types)], (name, lookups)
    trace = []
    index = 0
    for event in observation["trace"]:
        assert event[0] != "gpu", (name, event)
        if event[0] == "lookup":
            if index in decision:
                trace.append(["row_binary", event[1]])
            index += 1
        else:
            trace.append(event)
    observation["trace"] = trace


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
    with tempfile.TemporaryDirectory(prefix="witchgrid-listing-lingering-source-", dir="/tmp") as directory:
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
            expected_queries = [[member.LIST_QUERY, []]]
            if name in ("success", "lookup-refusal", "shared-refusal"):
                keys = ("key", None, "other") if name == "success" else ("key",)
                for key in keys:
                    expected_queries.extend([[server.MEMBERS_QUERY, [key]], [server.PROFILES_QUERY, [key]]])
                if name == "success":
                    expected_queries.extend([[member.MEMBER_QUERY, [key]] for key in ("key", "key", "key", "other")])
            assert queries == expected_queries, (name, queries)
            if name.endswith("refusal"):
                assert observation["listing"] is None and observation["error"] == "non-string binary", observation
                assert observation["trace"][-1][0] == "lookup"
                # The unrefused source reaches GPU parsing and fingerprint, then
                # either VRAM overflow or shared projection after the refusal prefix.
                natural = run("natural")
                print(f"{name} natural source: {json.dumps(natural)}", flush=True)
                prefix = observation["trace"]
                assert natural["trace"][:len(prefix)] == prefix
                later = natural["trace"][len(prefix):]
                assert ["gpu", "[7]"] in later, later
                assert ["fp", prefix[-1][1]] in later, later
                if name == "shared-refusal":
                    assert natural["error"] is None and len(natural["listing"]) == 9, natural
                    row = next(row for row in natural["listing"] if row["id"] == "linger")
                    assert row["binary"] == 42 and row["vram_total_mb"] == 3 and row["shared"]["role"] == "server", row
                    more = [[server.MEMBERS_QUERY, [key]] for key in (None, "other")]
                    expected = queries + [more[0], [server.PROFILES_QUERY, [None]], more[1], [server.PROFILES_QUERY, ["other"]]]
                    expected += [[member.MEMBER_QUERY, [key]] for key in ("key", "key", "key", "other")]
                    assert natural["queries"] == expected, natural
                else:
                    assert natural["listing"] is None and natural["error"].endswith("Integer overflow: i32 addition"), natural
                    assert natural["queries"] == queries, natural
            else:
                assert observation["error"] is None
                assert len(observation["listing"]) == (0 if name == "empty" else 9)
            check_trace(name, observation)
            # The pinned source dlopens the system SQLite, the one Python links.
            assert observation["version"] == sqlite3.sqlite_version, (name, observation["version"])
            observations[name] = {"path": str(rust), "observation": observation}
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture",
                        "listing_storage::listing_lingering::listing_lingering_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")}, input=json.dumps(observations),
                       text=True, check=True, timeout=30)
        for path, (digest, rows) in before.items():
            assert listing.digest(path) == digest, path
            assert member.snapshot(path) == rows, path
        print("Separate reopened read-only SQLite hashes and row/schema snapshots verified.", flush=True)
    print("v0.9.7 listing lingering composition oracle passed: 5 cases (2 matches, 3 typed refusal prefixes)", flush=True)


if __name__ == "__main__":
    main()
