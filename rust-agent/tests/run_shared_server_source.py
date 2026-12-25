"""Execute the whole pinned shared_view on private read-only SQLite fixtures with supplied effects."""
import hashlib
import json
import platform
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_listing_storage_source as listing

FIXTURES = Path(__file__).parent / "fixtures"
SQL = (FIXTURES / "inventory_shared_server.sql").read_text()
FIXTURE = json.loads((FIXTURES / "inventory_shared_server_cases.json").read_text())
CASES = FIXTURE["cases"]
SHARED_SHA256 = "e638e7572d0c55e4633d0a7237d3d8493b35709332899e97abe5059ec2afe29f"
MEMBERS_QUERY = ("select profile, port from services where share_key = ? and share_role = 'member' "
                 "and state = 'running' order by started_at asc")
PROFILES_QUERY = ("select profile_json from services where share_key = ? and share_role = 'member' "
                  "and state = 'running'")
CALLER = r'''
import { parse, stringify } from "@stdlib/json";
import { getenv } from "@stdlib/env";
import { open_db_flags, close_db, query as sqlite_query, SQLITE_OPEN_READONLY } from "@stdlib/sqlite";
let sample = parse(getenv("SERVER_CASE"));
let profiles = parse(getenv("SERVER_PROFILES"));
let trace = [];
fn parse_or_null(raw) {
    trace.push(["parse", raw]);
    if (raw == null) { return null; }
    if (raw == "parse-refusal") { throw "parse refusal"; }
    if (raw == "unexpected") { throw "unexpected parse"; }
    return profiles[raw];
}
fn query(db, sql, args) {
    trace.push(["query", sql, args]);
    return sqlite_query(db, sql, args);
}
fn member_slots(mp): i32 {
    // Snapshot values to avoid repeated object references in the trace.
    trace.push(["slots", parse(stringify(mp))]);
    if (mp == null) { return 1; }
    if (mp?.slot_error == true) { throw "slot refusal"; }
    return mp.slots;
}
fn member_ctx_per_slot(mp): i32 {
    trace.push(["ctx", parse(stringify(mp))]);
    if (mp == null) { return 512; }
    if (mp?.ctx_error == true) { throw "context refusal"; }
    return mp.ctx;
}
fn profile_adapters(mp) { throw "member branch outside fixture scope"; }
fn process_alive(pid) { throw "member branch outside fixture scope"; }
fn profile_alias(mp) { throw "member branch outside fixture scope"; }
'''
INVOKE = r'''
let db = open_db_flags(getenv("SERVER_DB"), SQLITE_OPEN_READONLY);
let view = null;
let error = null;
try { view = shared_view(db, sample.row); } catch (e) { error = e; }
close_db(db);
print(stringify({view: view, error: error, trace: trace}));
'''


def setup(path, sample):
    connection = sqlite3.connect(path)
    with connection:
        if sample["schema"] == "missing-table":
            connection.executescript("create table unused (id integer);")
        else:
            connection.executescript(SQL)
            if sample["schema"] == "missing-profile-json":
                connection.execute("alter table services drop column profile_json")
    connection.close()


def snapshot(path, sample):
    connection = sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)
    schema = connection.execute("select name, sql from sqlite_master order by name").fetchall()
    rows = connection.execute("select * from unused" if sample["schema"] == "missing-table" else
                              "select * from services order by id").fetchall()
    connection.close()
    return schema, rows


def main():
    compiler, rust_test = map(Path, sys.argv[1:])
    assert platform.system() == "Linux" and platform.machine() == "x86_64"
    assert compiler.is_absolute() and rust_test.is_absolute()
    for path, expected in (
        (compiler, listing.effects.inventory.COMPILER_SHA256),
        (compiler.parent / "libhemlock_runtime.a", listing.effects.inventory.RUNTIME_SHA256),
        (compiler.parent / "runtime/include/hemlock_runtime.h", "d56976fb40c22ed145dc3be29f2a1ee968f0b9d470e20ca36a55b931c64225ef"),
        (compiler.parent / "runtime/include/hemlock_value.h", "8e494074750582a7fc40aef0b56686e75881a79c11be6f76f53c743c79abdbff"),
        (compiler.parent / "stdlib/json.hml", "bcd0e5ab8a935658f03972959472c10ac1a4ce49505d4b44f543a2a1ef13809a"),
        (compiler.parent / "stdlib/env.hml", "ec01f289f6fe40cd327ff0a3f0470838b955addabc994f5022daef9078c54fb5"),
        (compiler.parent / "stdlib/sqlite.hml", listing.SQLITE_SHA256),
    ):
        assert listing.digest(path) == expected, path
    with tempfile.TemporaryDirectory(prefix="witchgrid-shared-server-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"), "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        source = listing.effects.inventory.pinned_source("agent/services.hml", env)
        fragment = listing.effects.extract(source, 2117, 2170, SHARED_SHA256)
        print(f"services.hml:2117-2170 sha256={SHARED_SHA256}", flush=True)
        program = CALLER.encode() + fragment + INVOKE.encode()
        (root / "server.hml").write_bytes(program)
        print(f"generated fixture sha256={hashlib.sha256(program).hexdigest()}", flush=True)
        subprocess.run([compiler, "server.hml", "--runtime", compiler.parent, "-o", "server"],
                       cwd=root, env=env, check=True, timeout=60)
        observations, before = {}, {}
        for sample in CASES:
            name = sample["name"]
            oracle, rust = (root / "data" / f"{name}-{kind}.db" for kind in ("oracle", "rust"))
            for path in (oracle, rust):
                setup(path, sample)
                before[path] = (sample, listing.digest(path), snapshot(path, sample))
            assert before[oracle][2] == before[rust][2]
            result = subprocess.run([root / "server"], cwd=root,
                                    env=env | {"PATH": str(root / "empty"), "SERVER_DB": str(oracle),
                                               "SERVER_CASE": json.dumps(sample),
                                               "SERVER_PROFILES": json.dumps(FIXTURE["profiles"])},
                                    capture_output=True, timeout=10)
            assert result.returncode == 0 and not result.stderr, (result.returncode, result.stdout, result.stderr)
            observation = json.loads(result.stdout)
            print(f"{name}: {json.dumps(observation)}", flush=True)
            expected = sample["expected"]
            # Exact nullable bindings and both query positions before member effects.
            expected_trace = expected["trace"].copy()
            if name != "server-parse-refusal":
                expected_trace.insert(1, ["query", MEMBERS_QUERY, [sample["row"]["share_key"]]])
                if expected["error"] != "members query refusal":
                    expected_trace.insert(2, ["query", PROFILES_QUERY, [sample["row"]["share_key"]]])
            assert observation["trace"] == expected_trace, (name, observation)
            observation["trace"] = [event for event in observation["trace"] if event[0] != "query"]
            for refusal, detail in (
                ("members query refusal", "no such table: services"),
                ("profiles query refusal", "no such column: profile_json"),
            ):
                if expected["error"] == refusal:
                    assert detail in observation["error"], observation
                    observation["error"] = refusal
            assert observation == expected, (name, observation, expected)
            observations[name] = {"path": str(rust), "observation": observation}
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture", "shared_server::shared_server_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")},
                       input=json.dumps(observations), text=True, check=True, timeout=30)
        for path, (sample, digest, rows) in before.items():
            assert listing.digest(path) == digest, path
            assert snapshot(path, sample) == rows, path
        print("Separate reopened read-only SQLite files, hashes and row/schema snapshots verified.", flush=True)
    print(f"v0.9.7 shared server aggregation oracle passed: {len(CASES)} cases", flush=True)


if __name__ == "__main__":
    main()
