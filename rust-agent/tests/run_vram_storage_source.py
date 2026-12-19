"""Measure and reopen separate private SQLite files with pinned Hemlock and Rust."""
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

UPDATE_SHA = "048ce6ee74d4191fba72e0915075a3d25f609b6a024018278edcc8020cb22c75"
READBACK_SHA = "0b352b864b5c5eaa7a637bd0d34d4bb4c77bcdd354d3854ad2ea943ac908f0ff"
SCHEMA = (Path(__file__).parent / "fixtures/inventory_vram_storage.sql").read_text()
TRIGGER = "create trigger block_second before update on services when old.id = 'second' begin select raise(abort, 'fixture write blocked'); end"
NAMES = ("success", "total-overflow", "sql-failure", "accumulation-overflow")

CALLER = r'''
import { parse, stringify } from "@stdlib/json";
import { getenv } from "@stdlib/env";
import { open_db_flags, close_db, exec as db_exec, query, SQLITE_OPEN_READWRITE, SQLITE_OPEN_READONLY } from "@stdlib/sqlite";
fn proc_table(): object { return {}; }
fn get_pid(): i32 { return 999; }
fn group_alive(pid: i32): bool {
    if (pid != 30) { throw "unexpected group_alive"; }
    return true;
}
fn process_alive(pid: i32): bool { throw "unexpected process_alive"; }
fn service_healthy(pid: i32, binary: string): bool { throw "unexpected service_healthy"; }
fn profile_fingerprint(prof): string { return "fp-" + prof.binary; }
'''
INVOKE = r'''
let db_path = getenv("VRAM_DB");
let db = open_db_flags(db_path, SQLITE_OPEN_READWRITE);
let version = query(db, "select sqlite_version() as version", [])[0].version;
let before = iso_now(db);
let apps = parse(getenv("VRAM_APPS"));
for (a in apps) {
    a.pid = i32(a.pid);
    a.gpu_index = i32(a.gpu_index);
    a.used_mb = i32(a.used_mb);
}
let measurement = null;
let error = null;
try { measurement = measure_services(db, null, apps); } catch (e) { error = e; }
let after = iso_now(db);
close_db(db);
let reopened = open_db_flags(db_path, SQLITE_OPEN_READONLY);
let rows = [];
for (row in query(reopened, "select id, vram_json, vram_measured_at from services order by id", [])) {
    let fields = null;
    let read_error = null;
    try { fields = {
'''
READ_END = r'''
    }; } catch (e) { read_error = e; }
    rows.push({id: row.id, raw: row.vram_json, timestamp: row.vram_measured_at,
               projection: {fields: fields, error: read_error}});
}
close_db(reopened);
print(stringify({version: version, before: before, after: after, measurement: measurement, error: error, rows: rows}));
'''


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def setup(path, name):
    connection = sqlite3.connect(path)
    with connection:
        connection.executescript(SCHEMA)
        if name == "sql-failure":
            connection.execute(TRIGGER)
    connection.close()


def snapshot(path):
    connection = sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)
    rows = connection.execute("select * from services order by id").fetchall()
    connection.close()
    return rows


def expected_changes(name):
    changes = {"first": '{"3":3,"1":0}'}
    if name == "success":
        changes |= {"second": '{"2":7,"0":5}', "empty": "{}"}
    elif name == "total-overflow":
        changes["second"] = '{"2":2147483647,"0":5}'
    return changes


def check_file(name, path, initial, timestamp):
    changes = expected_changes(name)
    expected = [row[:-2] + (changes[row[0]], timestamp) if row[0] in changes else row
                for row in initial]
    assert snapshot(path) == expected, (name, path, snapshot(path), expected)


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
    with tempfile.TemporaryDirectory(prefix="witchgrid-vram-storage-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        source = effects.inventory.pinned_source("agent/services.hml", env)
        effects.extract(source, 81, 156, SCHEMA_SHA256)
        effects.extract(source, 1232, 1233, UPDATE_SHA)
        readback = effects.extract(source, 1330, 1332, READBACK_SHA)
        fragments = [effects.extract(source, start, end, sha) for start, end, sha in effects.FRAGMENTS]
        for start, end, sha in (*effects.FRAGMENTS, (81, 156, SCHEMA_SHA256),
                                (1232, 1233, UPDATE_SHA), (1330, 1332, READBACK_SHA)):
            print(f"services.hml:{start}-{end} sha256={sha}", flush=True)
        program = CALLER.encode() + b"\n".join(fragments) + INVOKE.encode() + readback + READ_END.encode()
        (root / "storage.hml").write_bytes(program)
        print(f"generated fixture sha256={hashlib.sha256(program).hexdigest()}", flush=True)
        subprocess.run([compiler, "storage.hml", "--runtime", compiler.parent, "-o", "storage"],
                       cwd=root, env=env, check=True, timeout=60)
        observed = {}
        initial = {}
        print(f"Python fixture SQLite version: {sqlite3.sqlite_version}", flush=True)
        for name in NAMES:
            oracle = root / "data" / f"{name}-oracle.db"
            rust = root / "data" / f"{name}-rust.db"
            setup(oracle, name)
            setup(rust, name)
            assert snapshot(oracle) == snapshot(rust)
            initial[name] = snapshot(oracle)
            apps = [dict(pid=10, gpu_index=3, used_mb=3), dict(pid=10, gpu_index=1, used_mb=0),
                    dict(pid=20, gpu_index=2, used_mb=2147483647 if name.endswith("overflow") else 7),
                    dict(pid=20, gpu_index=2 if name == "accumulation-overflow" else 0, used_mb=5)]
            result = subprocess.run([root / "storage"], cwd=root, env=env | {
                "PATH": str(root / "empty"), "VRAM_DB": str(oracle), "VRAM_APPS": json.dumps(apps),
            }, check=True, capture_output=True, timeout=10)
            assert not result.stderr, result.stderr
            actual = json.loads(result.stdout)
            print(f"{name}: {json.dumps(actual)}", flush=True)
            rows = {row["id"]: row for row in actual["rows"]}
            assert len(rows) == len(actual["rows"]) == len(initial[name])
            timestamp = rows["first"]["timestamp"]
            assert actual["before"] <= timestamp <= actual["after"], actual
            check_file(name, oracle, initial[name], timestamp)
            assert [(r["id"], r["raw"], r["timestamp"]) for r in actual["rows"]] == [
                (row[0], row[-2], row[-1]) for row in snapshot(oracle)]
            if name == "success":
                assert actual["error"] is None
                assert actual["measurement"]["measured_at"] == timestamp
                assert [r["id"] for r in actual["measurement"]["services"]] == ["first", "second", "empty"]
                assert [r["vram_total_mb"] for r in actual["measurement"]["services"]] == [3, 12, 0]
            else:
                assert actual["measurement"] is None
                error = "SQL execution error: fixture write blocked" if name == "sql-failure" else "Integer overflow: i32 addition"
                assert actual["error"].endswith(error), actual
            for row in actual["rows"]:
                projection = row["projection"]
                if name == "total-overflow" and row["id"] == "second":
                    assert projection["fields"] is None and projection["error"].endswith("Integer overflow: i32 addition")
                    projection["error"] = "overflow"
                else:
                    per = json.loads(row["raw"]) if row["raw"] is not None else None
                    assert projection == {"fields": {"vram_mb": per or {},
                        "vram_total_mb": sum((per or {}).values()), "vram_measured_at": row["timestamp"]}, "error": None}
            assert snapshot(rust) == initial[name], "oracle must not write the Rust fixture"
            observed[name] = {"path": str(rust), "observation": {"timestamp": timestamp, "rows": actual["rows"]}}
        oracle_hashes = {name: digest(root / "data" / f"{name}-oracle.db") for name in NAMES}
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture",
                        "vram_storage::measurement_vram_storage_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")},
                       input=json.dumps(observed), text=True, check=True, timeout=30)
        for name in NAMES:
            rust = Path(observed[name]["path"])
            timestamp = next(row[-1] for row in snapshot(rust) if row[0] == "first")
            check_file(name, rust, initial[name], timestamp)
            assert digest(root / "data" / f"{name}-oracle.db") == oracle_hashes[name]
            print(f"{name}: separate private files verified; all non-VRAM columns unchanged", flush=True)
    print("v0.9.7 VRAM storage oracle passed: 4 cases (success, total overflow after write, SQL failure, accumulation overflow before write)", flush=True)


if __name__ == "__main__":
    main()
