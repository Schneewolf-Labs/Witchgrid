"""Compare supplied shared values at unchanged v0.9.7 list_services."""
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

ROWS = (Path(__file__).parent / "fixtures/inventory_listing_shared.sql").read_text()
VIEWS = (Path(__file__).parent / "fixtures/inventory_listing_shared_values.json").read_text()
NAMES = ("agent-up", "agent-down", "overflow")
CALLER = r'''
import { parse, stringify } from "@stdlib/json";
import { getenv } from "@stdlib/env";
import { open_db_flags, close_db, query, SQLITE_OPEN_READONLY } from "@stdlib/sqlite";
let trace = [];
let views = parse(getenv("LISTING_SHARED_VIEWS"));
fn get_pid(): i32 {
    trace.push(["get_pid"]);
    return 999;
}
fn stopped_row_lingering(row): bool {
    trace.push(["linger", parse(stringify(row))]);
    if (row.id == "skip") { return false; }
    if (row.id == "linger-up" || row.id == "linger-down" || row.id == "linger-server") { return true; }
    throw "unexpected stopped row";
}
fn process_alive(pid): bool {
    trace.push(["alive", pid]);
    if (pid == 10) { return true; }
    if (pid == 40) { return false; }
    if (pid == 999) { return getenv("LISTING_CASE") != "agent-down"; }
    throw "unexpected process";
}
fn row_profile_fp(raw): string {
    trace.push(["fp", raw]);
    if (raw == null) { return ""; }
    return "fp:" + raw;
}
fn shared_view(db, row) {
    trace.push(["shared", parse(stringify(row))]);
    if (!views.has(row.id)) { throw "unexpected shared callback"; }
    return views[row.id];
}
'''


def setup(path, name):
    connection = sqlite3.connect(path)
    with connection:
        connection.executescript(listing.SCHEMA)
        connection.executescript(ROWS)
        if name == "overflow":
            connection.execute("update services set vram_json = ? where id = 'later'", (listing.OVERFLOW,))
    connection.close()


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
    with tempfile.TemporaryDirectory(prefix="witchgrid-listing-shared-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"), "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        source = listing.effects.inventory.pinned_source("agent/services.hml", env)
        listing.effects.extract(source, 81, 156, listing.SCHEMA_SHA256)
        fragments = [listing.effects.extract(source, start, end, sha) for start, end, sha in listing.FRAGMENTS]
        for start, end, sha in ((81, 156, listing.SCHEMA_SHA256), *listing.FRAGMENTS):
            print(f"services.hml:{start}-{end} sha256={sha}", flush=True)
        program = CALLER.encode() + b"\n".join(fragments) + listing.INVOKE.encode()
        (root / "listing.hml").write_bytes(program)
        print(f"generated fixture sha256={hashlib.sha256(program).hexdigest()}", flush=True)
        subprocess.run([compiler, "listing.hml", "--runtime", compiler.parent, "-o", "listing"],
                       cwd=root, env=env, check=True, timeout=60)
        observations, hashes, snapshots = {}, {}, {}
        for name in NAMES:
            oracle = root / "data" / f"{name}-oracle.db"
            rust = root / "data" / f"{name}-rust.db"
            setup(oracle, name)
            setup(rust, name)
            assert listing.snapshot(oracle) == listing.snapshot(rust)
            for path in (oracle, rust):
                hashes[path] = listing.digest(path)
                snapshots[path] = listing.snapshot(path)
            result = subprocess.run([root / "listing"], cwd=root,
                                    env=env | {"PATH": str(root / "empty"), "LISTING_DB": str(oracle),
                                               "LISTING_CASE": name, "LISTING_SHARED_VIEWS": VIEWS},
                                    check=True, capture_output=True, timeout=10)
            assert not result.stderr, result.stderr
            observation = json.loads(result.stdout)
            print(f"{name}: {json.dumps(observation)}", flush=True)
            if name == "overflow":
                assert observation["listing"] is None
                assert observation["error"].endswith("Integer overflow: i32 addition"), observation
                observation["error"] = "overflow"
            else:
                assert observation["error"] is None
                assert len(observation["listing"]) == 13
            # The pinned source dlopens the system SQLite, the one Python links.
            assert observation["version"] == sqlite3.sqlite_version, (name, observation["version"])
            observations[name] = {"path": str(rust), "observation": observation}
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture",
                        "listing_storage::listing_shared::listing_shared_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")},
                       input=json.dumps(observations), text=True, check=True, timeout=30)
        for path in hashes:
            assert listing.digest(path) == hashes[path], path
            assert listing.snapshot(path) == snapshots[path], path
        print("Separate reopened SQLite files, read-only hashes and all row snapshots verified.", flush=True)
    print("v0.9.7 listing shared oracle passed: 3 cases (agent up, agent down, later total overflow)", flush=True)


if __name__ == "__main__":
    main()
