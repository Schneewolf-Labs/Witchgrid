"""Execute the whole pinned shared_view on private read-only SQLite fixtures."""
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
SQL = (FIXTURES / "inventory_shared_member.sql").read_text()
CASES = json.loads((FIXTURES / "inventory_shared_member_cases.json").read_text())
SHARED_SHA256 = "e638e7572d0c55e4633d0a7237d3d8493b35709332899e97abe5059ec2afe29f"
SERVER_QUERY = ("select id, pid, port, state from services where share_key = ? and share_role = 'server' "
                "and state in ('running', 'failed') order by started_at desc limit 1")
CALLER = r'''
import { parse, stringify } from "@stdlib/json";
import { getenv } from "@stdlib/env";
import { open_db_flags, close_db, query as sqlite_query, SQLITE_OPEN_READONLY } from "@stdlib/sqlite";
let sample = parse(getenv("MEMBER_CASE"));
let trace = [];
fn parse_or_null(raw) {
    trace.push(["parse", raw]);
    return sample.parsed;
}
fn query(db, sql, args) {
    trace.push(["query", sql, args]);
    return sqlite_query(db, sql, args);
}
fn profile_adapters(mp) {
    trace.push(["adapters", parse(stringify(mp))]);
    if (sample.adapter_error) { throw "adapter refusal"; }
    return sample.adapters;
}
fn process_alive(pid) {
    trace.push(["alive", pid]);
    if (sample.alive_error) { throw "liveness refusal"; }
    return sample.alive;
}
fn profile_alias(mp) {
    trace.push(["alias", parse(stringify(mp))]);
    if (sample.alias_error) { throw "alias refusal"; }
    return sample.alias;
}
fn member_slots(mp) { throw "server branch outside fixture scope"; }
fn member_ctx_per_slot(mp) { throw "server branch outside fixture scope"; }
'''
INVOKE = r'''
let db = open_db_flags(getenv("MEMBER_DB"), SQLITE_OPEN_READONLY);
let view = null;
let error = null;
try { view = shared_view(db, sample.row); } catch (e) { error = e; }
close_db(db);
print(stringify({view: view, error: error, trace: trace}));
'''


def setup(path, sample):
    connection = sqlite3.connect(path)
    with connection:
        connection.executescript("create table unused (id integer);" if sample["missing_table"] else SQL)
    connection.close()


def snapshot(path, sample):
    connection = sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)
    schema = connection.execute("select name, sql from sqlite_master order by name").fetchall()
    rows = connection.execute("select * from unused" if sample["missing_table"] else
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
    with tempfile.TemporaryDirectory(prefix="witchgrid-shared-member-source-", dir="/tmp") as directory:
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
        (root / "member.hml").write_bytes(program)
        print(f"generated fixture sha256={hashlib.sha256(program).hexdigest()}", flush=True)
        subprocess.run([compiler, "member.hml", "--runtime", compiler.parent, "-o", "member"],
                       cwd=root, env=env, check=True, timeout=60)
        observations, before = {}, {}
        for sample in CASES:
            name = sample["name"]
            oracle, rust = (root / "data" / f"{name}-{kind}.db" for kind in ("oracle", "rust"))
            for path in (oracle, rust):
                setup(path, sample)
                before[path] = (sample, listing.digest(path), snapshot(path, sample))
            assert before[oracle][2] == before[rust][2]
            result = subprocess.run([root / "member"], cwd=root,
                                    env=env | {"PATH": str(root / "empty"), "MEMBER_DB": str(oracle),
                                               "MEMBER_CASE": json.dumps(sample)},
                                    capture_output=True, timeout=10)
            assert result.returncode == 0 and not result.stderr, (result.returncode, result.stdout, result.stderr)
            observation = json.loads(result.stdout)
            print(f"{name}: {json.dumps(observation)}", flush=True)
            expected = sample["expected"]
            # Assert the exact SQL, nullable binding and the position between
            # parsing and adapters (or the caught SQL failure). Rust exercises
            # that ordering separately with the missing-table fixtures.
            expected_trace = expected["trace"].copy()
            if sample["row"]["share_role"] is not None:
                expected_trace.insert(1, ["query", SERVER_QUERY, [sample["row"]["share_key"]]])
            assert observation["trace"] == expected_trace, (name, observation)
            observation["trace"] = [event for event in observation["trace"] if event[0] != "query"]
            if expected["error"] == "sql refusal":
                assert "no such table: services" in observation["error"], observation
                observation["error"] = "sql refusal"
            assert observation == expected, (name, observation, expected)
            observations[name] = {"path": str(rust), "observation": observation}
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture", "shared_member::shared_member_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")},
                       input=json.dumps(observations), text=True, check=True, timeout=30)
        for path, (sample, digest, rows) in before.items():
            assert listing.digest(path) == digest, path
            assert snapshot(path, sample) == rows, path
        print("Separate reopened read-only SQLite files, hashes and row/schema snapshots verified.", flush=True)
    print(f"v0.9.7 shared member discovery oracle passed: {len(CASES)} cases", flush=True)


if __name__ == "__main__":
    main()
