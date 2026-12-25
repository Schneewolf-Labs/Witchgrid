"""Run the actual v0.9.7 list_services on reopened private SQLite files."""
import hashlib
import json
import platform
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_measurement_effects_source as effects
from run_member_sql_source import SCHEMA_SHA256, SQLITE_SHA256
from run_vram_storage_source import digest

FRAGMENTS = (
    (1099, 1103, "0f7f0f5508729541fb211bbb37674007099e05419badcd0ac5eed77eb5294b10"),
    (1131, 1136, "457527cc414ee4c00a9c176ba10f1f0831eb5d209ff1dcd9ffab5877050a0232"),
    (1274, 1349, "720182a1c443ea004e4ebe765b345107a35cd36e1a9eb9150ac07008294cd174"),
    (1910, 1914, "d5143444bb438e7eb1240f911686a1fa74fcb40bb3173722399479e1d8e3b79f"),
)
SCHEMA = (Path(__file__).parent / "fixtures/inventory_listing_storage.sql").read_text()
NAMES = ("success", "overflow", "empty")
AT = "2025-01-22 00:00:00"
FIRST = '{"3":3,"1":0}'
LATER = '{"2":7,"0":5}'
OVERFLOW = '{"2":2147483647,"0":1,"1":-1}'

CALLER = r'''
import { parse, stringify } from "@stdlib/json";
import { getenv } from "@stdlib/env";
import { open_db_flags, close_db, query, SQLITE_OPEN_READONLY } from "@stdlib/sqlite";
let trace = [];
fn get_pid(): i32 {
    trace.push(["get_pid"]);
    return 999;
}
fn stopped_row_lingering(row): bool {
    trace.push(["linger", parse(stringify(row))]);
    if (row.id != "linger" && row.id != "skip") { throw "unexpected stopped row"; }
    return row.id == "linger";
}
fn process_alive(pid): bool {
    trace.push(["alive", pid]);
    if (pid != 10 && pid != 40 && pid != 50 && pid != 60) { throw "unexpected process"; }
    return pid != 40;
}
fn row_profile_fp(raw): string {
    trace.push(["fp", raw]);
    if (raw == null) { return ""; }
    return "fp:" + raw;
}
fn shared_view(db, row) {
    trace.push(["shared", parse(stringify(row))]);
    return null;
}
'''
INVOKE = r'''
let db = open_db_flags(getenv("LISTING_DB"), SQLITE_OPEN_READONLY);
let version = query(db, "select sqlite_version() as version", [])[0].version;
let before = query(db, "select cast(strftime('%s','now') as integer) as epoch", [])[0].epoch;
let listing = null;
let error = null;
try { listing = list_services(db); } catch (e) { error = e; }
let after = query(db, "select cast(strftime('%s','now') as integer) as epoch", [])[0].epoch;
close_db(db);
print(stringify({version: version, before: before, after: after, trace: trace, listing: listing, error: error}));
'''


def setup(path, name):
    connection = sqlite3.connect(path)
    with connection:
        connection.executescript(SCHEMA)
        if name == "empty":
            connection.execute("delete from services where state in ('running','failed','stopped')")
    connection.close()


def persist_oracle(path, name):
    # A separate fixture writer supplies the already-qualified persisted data.
    connection = sqlite3.connect(path)
    with connection:
        if name != "empty":
            connection.executemany(
                "update services set vram_json = ?, vram_measured_at = ? where id = ?",
                [(FIRST, AT, "first"), (OVERFLOW if name == "overflow" else LATER, AT, "later")],
            )
    connection.close()


def snapshot(path):
    connection = sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)
    rows = connection.execute("select * from services order by id").fetchall()
    connection.close()
    return rows


def main():
    compiler, rust_test = map(Path, sys.argv[1:])
    assert platform.system() == "Linux" and platform.machine() == "x86_64"
    assert compiler.is_absolute() and rust_test.is_absolute()
    for path, expected in (
        (compiler, effects.inventory.COMPILER_SHA256),
        (compiler.parent / "libhemlock_runtime.a", effects.inventory.RUNTIME_SHA256),
        (compiler.parent / "runtime/include/hemlock_runtime.h", "d56976fb40c22ed145dc3be29f2a1ee968f0b9d470e20ca36a55b931c64225ef"),
        (compiler.parent / "runtime/include/hemlock_value.h", "8e494074750582a7fc40aef0b56686e75881a79c11be6f76f53c743c79abdbff"),
        (compiler.parent / "stdlib/json.hml", "bcd0e5ab8a935658f03972959472c10ac1a4ce49505d4b44f543a2a1ef13809a"),
        (compiler.parent / "stdlib/env.hml", "ec01f289f6fe40cd327ff0a3f0470838b955addabc994f5022daef9078c54fb5"),
        (compiler.parent / "stdlib/sqlite.hml", SQLITE_SHA256),
    ):
        assert digest(path) == expected, path
    with tempfile.TemporaryDirectory(prefix="witchgrid-listing-storage-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        source = effects.inventory.pinned_source("agent/services.hml", env)
        effects.extract(source, 81, 156, SCHEMA_SHA256)
        fragments = [effects.extract(source, start, end, sha) for start, end, sha in FRAGMENTS]
        for start, end, sha in ((81, 156, SCHEMA_SHA256), *FRAGMENTS):
            print(f"services.hml:{start}-{end} sha256={sha}", flush=True)
        program = CALLER.encode() + b"\n".join(fragments) + INVOKE.encode()
        (root / "listing.hml").write_bytes(program)
        print(f"generated fixture sha256={hashlib.sha256(program).hexdigest()}", flush=True)
        subprocess.run([compiler, "listing.hml", "--runtime", compiler.parent, "-o", "listing"],
                       cwd=root, env=env, check=True, timeout=60)
        observations = {}
        oracle_hashes = {}
        expected_rows = {}
        print(f"Python fixture SQLite version: {sqlite3.sqlite_version}", flush=True)
        for name in NAMES:
            oracle = root / "data" / f"{name}-oracle.db"
            rust = root / "data" / f"{name}-rust.db"
            setup(oracle, name)
            setup(rust, name)
            initial = snapshot(oracle)
            assert initial == snapshot(rust)
            persist_oracle(oracle, name)
            expected = [row[:-2] + (FIRST, AT) if row[0] == "first" else
                        row[:-2] + (OVERFLOW if name == "overflow" else LATER, AT)
                        if row[0] == "later" else row for row in initial]
            assert snapshot(oracle) == expected
            expected_rows[name] = expected
            oracle_hashes[oracle] = digest(oracle)
            result = subprocess.run([root / "listing"], cwd=root,
                                    env=env | {"PATH": str(root / "empty"), "LISTING_DB": str(oracle)},
                                    check=True, capture_output=True, timeout=10)
            assert not result.stderr, result.stderr
            observation = json.loads(result.stdout)
            print(f"{name}: {json.dumps(observation)}", flush=True)
            assert digest(oracle) == oracle_hashes[oracle]
            assert snapshot(rust) == initial
            if name == "overflow":
                assert observation["listing"] is None
                assert observation["error"].endswith("Integer overflow: i32 addition"), observation
                observation["error"] = "overflow"
            else:
                assert observation["error"] is None
                ids = [row["id"] for row in observation["listing"]]
                assert ids == (["first", "linger", "failed", "later", "trailing"] if name == "success" else [])
            # The pinned source dlopens the system SQLite, the one Python links.
            assert observation["version"] == sqlite3.sqlite_version, (name, observation["version"])
            observations[name] = {"path": str(rust), "observation": observation}
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture",
                        "listing_storage::listing_storage_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")},
                       input=json.dumps(observations), text=True, check=True, timeout=30)
        for name in NAMES:
            rust = Path(observations[name]["path"])
            assert snapshot(rust) == expected_rows[name], name
        for oracle, before in oracle_hashes.items():
            assert digest(oracle) == before
        print("Separate reopened SQLite files verified; all non-VRAM fields and skipped/excluded rows unchanged.", flush=True)
    print("v0.9.7 listing storage oracle passed: 3 cases (success, later total overflow, empty selection)", flush=True)


if __name__ == "__main__":
    main()
