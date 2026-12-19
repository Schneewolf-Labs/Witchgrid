"""Run the unchanged v0.9.7 member query through pinned Hemlock SQLite."""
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

# Hemlock v2.16.0: c139c6c186002dbcd40616a5e24e729c6679e30c.
SQLITE_SHA256 = "9754803c414a73df381461d10d65b1eac739fc5a4c4300ce00804de102cdb36f"
SCHEMA_SHA256 = "b1698e3566dc2463ae7e1415ee2b586cbc8c21be170cf180beb43d6d39a0fd12"
SCHEMA = """create table services (
    share_key text, share_role text, state text not null default 'running',
    profile text not null, profile_json text
)"""


def main():
    compiler, rust_test = map(Path, sys.argv[1:])
    assert platform.system() == "Linux" and platform.machine() == "x86_64"
    assert compiler.is_absolute() and rust_test.is_absolute()
    for path, digest in (
        (compiler, effects.inventory.COMPILER_SHA256),
        (compiler.parent / "libhemlock_runtime.a", effects.inventory.RUNTIME_SHA256),
        (compiler.parent / "runtime/include/hemlock_runtime.h", "d56976fb40c22ed145dc3be29f2a1ee968f0b9d470e20ca36a55b931c64225ef"),
        (compiler.parent / "runtime/include/hemlock_value.h", "8e494074750582a7fc40aef0b56686e75881a79c11be6f76f53c743c79abdbff"),
        (compiler.parent / "stdlib/json.hml", "bcd0e5ab8a935658f03972959472c10ac1a4ce49505d4b44f543a2a1ef13809a"),
        (compiler.parent / "stdlib/env.hml", "ec01f289f6fe40cd327ff0a3f0470838b955addabc994f5022daef9078c54fb5"),
        (compiler.parent / "stdlib/sqlite.hml", SQLITE_SHA256),
    ):
        assert hashlib.sha256(path.read_bytes()).hexdigest() == digest, path
    fixture = json.loads((Path(__file__).parent / "fixtures/inventory_member_sql_cases.json").read_bytes())
    with tempfile.TemporaryDirectory(prefix="witchgrid-member-sql-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        db = root / "data/members.db"
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C",
               "MEMBER_DB": str(db)}
        # Python only creates the private database; it never executes the
        # selection being qualified. The reduced schema preserves the pinned
        # columns' affinities, nullability and default BINARY collation.
        connection = sqlite3.connect(db)
        with connection:
            connection.execute(SCHEMA)
            connection.executemany("insert into services values (?, ?, ?, ?, ?)", fixture["rows"])
        connection.close()
        print(f"Python fixture SQLite version: {sqlite3.sqlite_version}", flush=True)
        source = effects.inventory.pinned_source("agent/services.hml", env)
        effects.extract(source, 81, 156, SCHEMA_SHA256)
        effects.extract(source, 1244, 1252, "fd2b5fbe3f62f82421b69b433fab04cd3e633167acc3000c2d2cc068d7b9a091")
        for path in ("agent/fingerprint.hml", "agent/agent.hml"):
            effects.inventory.pinned_source(path, env)
        fragments = [effects.extract(source, start, end, digest)
                     for start, end, digest in effects.FRAGMENTS]
        for start, end, digest in effects.FRAGMENTS:
            print(f"services.hml:{start}-{end} sha256={digest}", flush=True)

        # Only the injected query dependency changes. The actual SQL string,
        # binding array and member loop are in the intact measurement function.
        caller = effects.CALLER.replace(
            'import { getenv } from "@stdlib/env";',
            '''import { getenv } from "@stdlib/env";
import { open_db_flags, close_db, query as sqlite_query, SQLITE_OPEN_READONLY } from "@stdlib/sqlite";
let member_db = open_db_flags(getenv("MEMBER_DB"), SQLITE_OPEN_READONLY);
let sqlite_version = sqlite_query(member_db, "select sqlite_version() as version", [])[0].version;
let selected = [];
''')
        query = '    if (args.length == 1 && args[0] == "shared") { return sample.members; }'
        assert caller.count(query) == 1
        caller = caller.replace(query, '''    if (args.length == 1) {
        let rows = sqlite_query(member_db, sql, args);
        for (row in rows) { selected.push([row.profile, row.profile_json]); }
        return rows;
    }''')
        invoke = effects.INVOKE.replace(
            'print(stringify({trace:', 'close_db(member_db);\nprint(stringify({sqlite_version: sqlite_version, selected: selected, trace:')
        assert invoke != effects.INVOKE
        program = caller.encode() + b"\n".join(fragments) + invoke.encode()
        (root / "effects.hml").write_bytes(program)
        print(f"generated SQLite fixture sha256={hashlib.sha256(program).hexdigest()}", flush=True)
        subprocess.run([compiler, "effects.hml", "--runtime", compiler.parent, "-o", "effects"],
                       cwd=root, env=env, check=True, timeout=60)
        observed = {}
        before = hashlib.sha256(db.read_bytes()).hexdigest()
        for case in fixture["cases"]:
            sample = dict(now=effects.NOW, rows=[
                effects.row("ordinary", 10, "ordinary"),
                effects.row("server", 20, "server", share_role="server", share_key=case["key"]),
                effects.row("later", 30, "local", state="stopped"),
            ], apps=[
                {"pid": 10, "gpu_index": 0, "used_mb": 3},
                {"pid": 20, "gpu_index": 1, "used_mb": 7},
                {"pid": 20, "gpu_index": 0, "used_mb": 5},
            ], gpus=None, fail_write=None)
            result = subprocess.run([root / "effects"], cwd=root,
                                    env=env | {"PATH": str(root / "empty"),
                                               "ORACLE_SAMPLE": json.dumps(sample)},
                                    check=True, capture_output=True, timeout=10)
            actual = json.loads(result.stdout)
            print(f"{case['name']}: {json.dumps(actual, ensure_ascii=False)}", flush=True)
            assert not result.stderr, result.stderr
            assert actual["error"] is None, actual
            assert actual["writes"] == ["ordinary", "server", "later"], actual
            query_calls = [call for call in actual["trace"] if call[0] == "query"]
            assert query_calls == [
                ["query", "select datetime('now') as ts", []],
                ["query", effects.ROW_QUERY, []],
                ["query", effects.MEMBER_QUERY, [case["key"]]],
            ], actual
            selected = actual["selected"]
            assert [row[0] for row in selected] == sorted(row[0] for row in selected), actual
            assert sorted(selected, key=lambda row: (row[0], row[1] or "")) == case["expected"], actual
            observed[case["name"]] = actual
        assert hashlib.sha256(db.read_bytes()).hexdigest() == before
        print(f"Private source fixture database unchanged sha256={before}", flush=True)

    subprocess.run([rust_test, "--ignored", "--exact", "--nocapture",
                    "binary_compose::member_sql::measurement_member_sql_matches_pinned_source"],
                   input=json.dumps(observed), text=True, check=True, timeout=30)
    print("v0.9.7 measurement member SQL oracle passed: 8 cases", flush=True)


if __name__ == "__main__":
    main()
