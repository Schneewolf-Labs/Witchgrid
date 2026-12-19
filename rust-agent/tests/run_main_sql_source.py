"""Execute the unchanged v0.9.7 main selection through pinned Hemlock SQLite."""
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

QUERY_SHA256 = "199dada1559c154b426328a0c70f5e993f1177c6aec6b686cc93ec52ccb9f2a6"
COLUMNS = ("id", "profile", "pid", "port", "state", "gpus_json", "profile_json",
           "share_role", "share_key", "stopped_at", "started_at")


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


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
    fixture = json.loads((Path(__file__).parent / "fixtures/inventory_main_sql_cases.json").read_bytes())
    with tempfile.TemporaryDirectory(prefix="witchgrid-main-sql-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        source = effects.inventory.pinned_source("agent/services.hml", env)
        effects.extract(source, 81, 156, SCHEMA_SHA256)
        fragment = effects.extract(source, 1208, 1213, QUERY_SHA256)
        print(f"services.hml:81-156 sha256={SCHEMA_SHA256}", flush=True)
        print(f"services.hml:1208-1213 sha256={QUERY_SHA256}", flush=True)
        # Insert the complete six-line selection unchanged. Only the enclosing
        # fixture and independent clock observations are added; no measurement
        # effects, fingerprints or native process dependencies are invoked.
        program = b'''import { stringify } from "@stdlib/json";
import { getenv } from "@stdlib/env";
import { open_db_flags, close_db, query, SQLITE_OPEN_READONLY } from "@stdlib/sqlite";
let db = open_db_flags(getenv("MAIN_DB"), SQLITE_OPEN_READONLY);
let version = query(db, "select sqlite_version() as version", [])[0].version;
let before = query(db, "select cast(strftime('%s','now') as integer) as epoch", [])[0].epoch;
''' + fragment + b'''
let after = query(db, "select cast(strftime('%s','now') as integer) as epoch", [])[0].epoch;
close_db(db);
print(stringify({version: version, before: before, after: after, rows: rows}));
'''
        (root / "main_sql.hml").write_bytes(program)
        print(f"generated SQLite fixture sha256={hashlib.sha256(program).hexdigest()}", flush=True)
        subprocess.run([compiler, "main_sql.hml", "--runtime", compiler.parent, "-o", "main_sql"],
                       cwd=root, env=env, check=True, timeout=60)
        selected = {i for group in fixture["groups"] for i in group}
        cases = {
            "main": fixture["rows"],
            "empty": [row for i, row in enumerate(fixture["rows"]) if i not in selected],
            "dynamic": [dict(fixture["rows"][0], pid=1.25)],
        }
        observed = {}
        hashes = {}
        print(f"Python fixture SQLite version: {sqlite3.sqlite_version}", flush=True)
        for name, rows in cases.items():
            db = root / "data" / f"{name}.db"
            # Python only creates the private fixture. Both tested SELECTs
            # execute against this same file, using read-only SQLite handles.
            connection = sqlite3.connect(db)
            with connection:
                connection.execute(fixture["schema"])
                connection.executemany("insert into services values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                                       [[row[column] for column in COLUMNS] for row in rows])
            connection.close()
            hashes[db] = digest(db)
            result = subprocess.run([root / "main_sql"], cwd=root,
                                    env=env | {"PATH": str(root / "empty"), "MAIN_DB": str(db)},
                                    check=True, capture_output=True, timeout=10)
            assert not result.stderr, result.stderr
            observation = json.loads(result.stdout)
            print(f"{name}: {json.dumps(observation, ensure_ascii=False)}", flush=True)
            assert 0 <= observation["after"] - observation["before"] <= 10, observation
            assert digest(db) == hashes[db]
            observed[name] = {"path": str(db), "observation": observation}
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture",
                        "main_sql::measurement_main_sql_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")},
                       input=json.dumps(observed), text=True, check=True, timeout=30)
        for db, before in hashes.items():
            assert digest(db) == before
            print(f"Private source/Rust fixture {db.name} unchanged sha256={before}", flush=True)
    print("v0.9.7 main measurement SQL oracle passed: 16 selected rows, 6 exclusions, empty result, 1 dynamic refusal", flush=True)


if __name__ == "__main__":
    main()
