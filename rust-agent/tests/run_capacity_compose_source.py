"""Compose the unchanged pinned capacity helpers and shared_view on private fixtures."""
import hashlib
import json
import platform
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_member_capacity_source as capacity
import run_shared_server_source as server

FIXTURE = json.loads((server.FIXTURES / "inventory_capacity_compose_cases.json").read_text())
EXTRA_SQL = (server.FIXTURES / "inventory_capacity_compose.sql").read_text()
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
fn profile_adapters(mp) { throw "member branch outside fixture scope"; }
fn process_alive(pid) { throw "member branch outside fixture scope"; }
fn profile_alias(mp) { throw "member branch outside fixture scope"; }
'''


def setup(path, sample):
    connection = sqlite3.connect(path)
    with connection:
        if sample["schema"] == "missing-table":
            connection.executescript("create table unused (id integer);")
        else:
            connection.executescript(server.SQL + EXTRA_SQL)
            if sample["schema"] == "missing-profile-json":
                connection.execute("alter table services drop column profile_json")
    connection.close()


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
        (compiler.parent / "stdlib/sqlite.hml", server.listing.SQLITE_SHA256),
    ):
        assert server.listing.digest(path) == expected, path
    with tempfile.TemporaryDirectory(prefix="witchgrid-capacity-compose-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"), "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        services = inventory.pinned_source("agent/services.hml", env)
        shared = server.listing.effects.extract(services, 2117, 2170, server.SHARED_SHA256)
        source = subprocess.check_output(["git", "show", f"{inventory.REVISION}:agent/lora_share.hml"],
                                         cwd=inventory.TESTS, env=env, timeout=10)
        assert capacity.digest(source) == capacity.SOURCE_SHA256
        helpers = b"".join(source.splitlines(keepends=True)[194:211])
        assert capacity.digest(helpers) == capacity.HELPERS_SHA256
        print(f"services.hml:2117-2170 sha256={server.SHARED_SHA256}", flush=True)
        print(f"lora_share.hml:195-211 sha256={capacity.HELPERS_SHA256}", flush=True)
        program = CALLER.encode() + helpers + shared + server.INVOKE.encode()
        (root / "compose.hml").write_bytes(program)
        print(f"generated fixture sha256={hashlib.sha256(program).hexdigest()}", flush=True)
        subprocess.run([compiler, "compose.hml", "--runtime", compiler.parent, "-o", "compose"],
                       cwd=root, env=env, check=True, timeout=60)
        for profile in FIXTURE["profiles"].values():
            capacity.check_boundary(profile)
        observations, before = {}, {}
        for sample in FIXTURE["cases"]:
            name = sample["name"]
            assert name not in observations
            oracle, rust = (root / "data" / f"{name}-{kind}.db" for kind in ("oracle", "rust"))
            for path in (oracle, rust):
                setup(path, sample)
                before[path] = (sample, server.listing.digest(path), server.snapshot(path, sample))
            assert before[oracle][2] == before[rust][2]
            result = subprocess.run([root / "compose"], cwd=root,
                                    env=env | {"PATH": str(root / "empty"), "SERVER_DB": str(oracle),
                                               "SERVER_CASE": json.dumps(sample),
                                               "SERVER_PROFILES": json.dumps(FIXTURE["profiles"])},
                                    capture_output=True, timeout=10)
            assert result.returncode == 0 and not result.stderr, (name, result.returncode, result.stdout, result.stderr)
            observation = json.loads(result.stdout)
            print(f"{name}: {json.dumps(observation)}", flush=True)
            expected = sample["expected"]
            expected_trace = expected["trace"].copy()
            if sample["row"]["profile_json"] != "parse-refusal":
                expected_trace.insert(1, ["query", server.MEMBERS_QUERY, [sample["row"]["share_key"]]])
                if expected["error"] != "members query refusal":
                    expected_trace.insert(2, ["query", server.PROFILES_QUERY, [sample["row"]["share_key"]]])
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
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture", "capacity_compose::capacity_compose_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")},
                       input=json.dumps(observations), text=True, check=True, timeout=30)
        for path, (sample, digest, rows) in before.items():
            assert server.listing.digest(path) == digest, path
            assert server.snapshot(path, sample) == rows, path
        print("Separate reopened read-only SQLite files, hashes and row/schema snapshots verified.", flush=True)
    print(f"v0.9.7 shared server capacity composition oracle passed: {len(FIXTURE['cases'])} cases", flush=True)


if __name__ == "__main__":
    main()
