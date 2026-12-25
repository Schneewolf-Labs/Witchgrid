"""Trace the pinned measurement loop with fake dependencies only."""
import argparse
import hashlib
import json
import platform
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_inventory_source as inventory
from run_app_claims_source import extract

# Extract complete functions, unchanged. The imported SQL/process/clock
# dependencies are bound to the fakes below; profile_fingerprint is a sentinel.
FRAGMENTS = (
    (1518, 1518, "a329a86c2a18c719b31d6777438605e0e3fcfcf3455daad89a223d4a27ae6f83"),
    (287, 296, "0a7908fe19df299ac80e6f4b98cf0714f95f5ad6072c5cfb6dc35dc21afa71e1"),
    (563, 566, "efa0d964291c4adb82e95b743329ab24e85de5c96f8bf4b37bf95b729b6db23b"),
    (1099, 1103, "0f7f0f5508729541fb211bbb37674007099e05419badcd0ac5eed77eb5294b10"),
    (1131, 1136, "457527cc414ee4c00a9c176ba10f1f0831eb5d209ff1dcd9ffab5877050a0232"),
    (1138, 1142, "12a6e740530def066ec7817b00fe6aac1cfcb21d215e0a6835da5359a4f23af4"),
    (1175, 1196, "28bad86bae36cc66535bcfa5ae1793a5d76095f7ab4f3678f561010e95cc266f"),
    (1205, 1272, "7adc244be29ce05aeba35138f7e826b0c2cfec551d1e966dd5823d0a2feb7635"),
    (1910, 1914, "d5143444bb438e7eb1240f911686a1fa74fcb40bb3173722399479e1d8e3b79f"),
)

CALLER = r'''
import { parse, stringify } from "@stdlib/json";
import { getenv } from "@stdlib/env";

let sample = parse(getenv("ORACLE_SAMPLE"));
let trace = [];
let writes = [];
let fake_db = "fake-db";

fn query(database, sql, args) {
    if (database != fake_db) { throw "unexpected db"; }
    trace.push(["query", sql, args]);
    if (sql == "select datetime('now') as ts") { return [{ts: sample.now}]; }
    if (args.length == 0) { return sample.rows; }
    if (args.length == 1 && args[0] == "shared") { return sample.members; }
    throw "unexpected query arguments";
}
fn db_exec(database, sql, args) {
    if (database != fake_db) { throw "unexpected db"; }
    trace.push(["update", sql, args]);
    if (args[2] == sample.fail_write) { throw "fixture write failure"; }
    writes.push(args[2]);
    return null;
}
fn proc_table(): object {
    trace.push(["proc_table"]);
    return {};
}
fn get_pid(): i32 {
    trace.push(["get_pid"]);
    return 999;
}
fn group_alive(pid: i32): bool {
    trace.push(["group_alive", pid]);
    return true;
}
fn process_alive(pid: i32): bool { throw "unexpected process_alive"; }
fn service_healthy(pid: i32, binary: string): bool { throw "unexpected service_healthy"; }
fn profile_fingerprint(prof): string {
    trace.push(["fingerprint", prof.binary]);
    return "fp-" + prof.binary;
}
'''

INVOKE = r'''
let measurement = null;
let error = null;
try {
    for (a in sample.apps) {
        a.pid = i32(a.pid);
        a.gpu_index = i32(a.gpu_index);
        a.used_mb = i32(a.used_mb);
    }
    measurement = measure_services(fake_db, sample.gpus, sample.apps);
} catch (e) {
    error = e;
}
print(stringify({trace: trace, writes: writes, measurement: measurement, error: error}));
'''

NOW = "2026-12-18 00:00:00"
ROW_QUERY = ("select id, profile, pid, port, state, gpus_json, profile_json, share_role, share_key, stopped_at, "
             "(strftime('%s','now') - strftime('%s', coalesce(stopped_at, started_at))) as since_s, "
             "(strftime('%s','now') - strftime('%s', started_at)) as uptime_s "
             "from services where state in ('running', 'stopped') "
             "and (share_role is null or share_role <> 'member') order by started_at desc")
MEMBER_QUERY = ("select profile, profile_json from services where share_key = ? "
                "and share_role = 'member' and state = 'running' order by profile asc")
UPDATE = "update services set vram_json = ?, vram_measured_at = ? where id = ?"


def row(id_, pid, binary, **fields):
    return dict(id=id_, profile=id_, pid=pid, port=8000 + pid, state="running",
                gpus_json="[]", profile_json=json.dumps({"binary": binary}),
                share_role=None, share_key=None, uptime_s=10, since_s=1) | fields


def expected_entry(row_, per, total, fp, **fields):
    return {k: row_[k] for k in ("id", "profile", "port", "pid", "uptime_s")} | dict(
        state="stopping" if row_["state"] == "stopped" else row_["state"], gpus=[],
        vram_mb=per, vram_total_mb=total, profile_fp=fp) | fields


def check_cases(binary, root, env):
    ordinary = row("ordinary", 10, "ordinary")
    server = row("server", 20, "server", share_role="server", share_key="shared")
    later = row("later", 30, "local", state="stopped")
    sample = dict(now=NOW, rows=[ordinary, server, later], members=[
        {"profile": "alpha", "profile_json": '{"binary":"member"}'},
        {"profile": "beta", "profile_json": "malformed"},
    ], apps=[
        {"pid": 10, "gpu_index": 0, "used_mb": 3},
        {"pid": 20, "gpu_index": 1, "used_mb": 7},
        {"pid": 20, "gpu_index": 0, "used_mb": 5},
    ], gpus=None, fail_write=None)
    prefix = [
        ["query", "select datetime('now') as ts", []], ["proc_table"],
        ["query", ROW_QUERY, []], ["get_pid"],
        ["update", UPDATE, ['{"0":3}', NOW, "ordinary"]],
        ["fingerprint", "ordinary"],
    ]
    server_update = ["update", UPDATE, ['{"1":7,"0":5}', NOW, "server"]]
    success_trace = prefix + [server_update, ["fingerprint", "server"],
        ["query", MEMBER_QUERY, ["shared"]], ["fingerprint", "member"],
        ["get_pid"], ["group_alive", 30],
        ["update", UPDATE, ["{}", NOW, "later"]], ["fingerprint", "local"]]
    measurement = dict(measured_at=NOW, gpus=[], other=[], services=[
        expected_entry(ordinary, {"0": 3}, 3, "fp-ordinary"),
        expected_entry(server, {"1": 7, "0": 5}, 12, "fp-server",
                       members=[{"profile": "alpha", "fp": "fp-member"},
                                {"profile": "beta", "fp": ""}]),
        expected_entry(later, {}, 0, "fp-local"),
    ])
    overflow_apps = [dict(app) for app in sample["apps"]]
    overflow_apps[1]["used_mb"] = 2147483647
    cases = [
        ("success", sample, success_trace, ["ordinary", "server", "later"], measurement, None),
        ("failed-update", sample | {"fail_write": "server"},
         prefix + [server_update], ["ordinary"], None, "fixture write failure"),
        ("total-overflow-after-update", sample | {"apps": overflow_apps},
         prefix + [["update", UPDATE, ['{"1":2147483647,"0":5}', NOW, "server"]]],
         ["ordinary", "server"], None, "Integer overflow: i32 addition"),
    ]
    for name, inputs, trace, writes, expected, error in cases:
        result = subprocess.run([binary], cwd=root, env={
            **env, "ORACLE_SAMPLE": json.dumps(inputs),
        }, check=True, capture_output=True, timeout=10)
        actual = json.loads(result.stdout)
        print(f"{name}: {json.dumps(actual, ensure_ascii=False)}", flush=True)
        if result.stderr:
            raise SystemExit(f"{name}: unexpected stderr: {result.stderr!r}")
        if actual["trace"] != trace or actual["writes"] != writes or actual["measurement"] != expected:
            raise SystemExit(f"{name}: effect or measurement mismatch; expected {trace!r}, {writes!r}, {expected!r}")
        if name == "total-overflow-after-update":
            # Hemlock adds the generated source line to the arithmetic exception.
            if not isinstance(actual["error"], str) or not actual["error"].endswith(error):
                raise SystemExit(f"{name}: wrong error {actual['error']!r}")
        elif actual["error"] != error:
            raise SystemExit(f"{name}: wrong error {actual['error']!r}")
    print("v0.9.7 measurement effects oracle passed: 3 cases")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hemlockc", type=Path)
    args = parser.parse_args()
    compiler = args.hemlockc
    if platform.system() != "Linux" or platform.machine() != "x86_64" or not compiler.is_absolute():
        parser.error("expected Linux x86-64 and absolute pinned compiler path")
    for path, digest in (
        (compiler, inventory.COMPILER_SHA256),
        (compiler.parent / "libhemlock_runtime.a", inventory.RUNTIME_SHA256),
        (compiler.parent / "runtime/include/hemlock_runtime.h", "d56976fb40c22ed145dc3be29f2a1ee968f0b9d470e20ca36a55b931c64225ef"),
        (compiler.parent / "runtime/include/hemlock_value.h", "8e494074750582a7fc40aef0b56686e75881a79c11be6f76f53c743c79abdbff"),
        (compiler.parent / "stdlib/json.hml", "bcd0e5ab8a935658f03972959472c10ac1a4ce49505d4b44f543a2a1ef13809a"),
        (compiler.parent / "stdlib/env.hml", "ec01f289f6fe40cd327ff0a3f0470838b955addabc994f5022daef9078c54fb5"),
    ):
        if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            parser.error(f"{path} differs from the pinned build")

    with tempfile.TemporaryDirectory(prefix="witchgrid-measurement-effects-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        source = inventory.pinned_source("agent/services.hml", env)
        for path in ("agent/services.hml", "agent/fingerprint.hml", "agent/agent.hml"):
            if path != "agent/services.hml":
                inventory.pinned_source(path, env)
            print(f"{path} sha256={inventory.SOURCE_SHA256[path]}", flush=True)
        fragments = []
        for start, end, digest in FRAGMENTS:
            fragments.append(extract(source, start, end, digest))
            print(f"services.hml:{start}-{end} sha256={digest}", flush=True)
        fixture = CALLER.encode() + b"\n".join(fragments) + INVOKE.encode()
        (root / "effects.hml").write_bytes(fixture)
        print(f"generated fixture sha256={hashlib.sha256(fixture).hexdigest()}", flush=True)
        subprocess.run([compiler, "effects.hml", "--runtime", compiler.parent, "-o", "effects"],
                       cwd=root, env=env, check=True, timeout=60)
        check_cases(root / "effects", root, env | {"PATH": str(root / "empty")})


if __name__ == "__main__":
    main()
