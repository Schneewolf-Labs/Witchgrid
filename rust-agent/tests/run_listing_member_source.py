"""Execute pinned listing with typed server and member discovery effects."""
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
import run_member_capacity_source as capacity
import run_shared_server_source as server

ROWS = (server.FIXTURES / "inventory_listing_compose.sql").read_text()
def profile_raw(tag):
    return json.dumps({"fixture": tag}, separators=(",", ":"))


PROFILES = {profile_raw(tag): value for tag, value in
            json.loads((server.FIXTURES / "inventory_capacity_compose_cases.json").read_text())["profiles"].items()}
for tag, fields in {
    "success-b": {"share_group": "partial", "alias": "proxy-b"},
    "ctx-fail": {"share_group": "refused"},
    "success-a": {"share_group": "group's", "alias": "proxy-a"},
}.items():
    PROFILES[profile_raw(tag)].update(fields)
CASES = json.loads((server.FIXTURES / "inventory_listing_member_cases.json").read_text())
CALLER = r'''
import { parse, stringify } from "@stdlib/json";
import { getenv } from "@stdlib/env";
import { open_db_flags, close_db, query as sqlite_query, SQLITE_OPEN_READONLY } from "@stdlib/sqlite";
let trace = [];
let queries = [];
let profiles = parse(getenv("LISTING_PROFILES"));
let sample = getenv("LISTING_CASE");
let server_alive_calls = 0;
fn query(db, sql, args) {
    queries.push([sql, parse(stringify(args))]);
    return sqlite_query(db, sql, args);
}
fn get_pid(): i32 {
    trace.push(["get_pid"]);
    return 999;
}
fn stopped_row_lingering(row): bool {
    trace.push(["linger", parse(stringify(row))]);
    return row.id != "skip";
}
fn process_alive(pid): bool {
    trace.push(["alive", pid]);
    if (pid == 10) {
        server_alive_calls = server_alive_calls + 1;
        if (sample == "member-liveness-refusal" && server_alive_calls == 2) {
            throw "liveness refusal";
        }
    }
    return pid != 40;
}
fn row_profile_fp(raw): string {
    trace.push(["fp", raw]);
    if (raw == null) { return ""; }
    return "fp:" + raw;
}
// Supply typed profile values at the same parse boundary as the Rust fixture.
// VRAM is ordinary JSON/null, using the qualified parse_or_null behavior.
fn parse_or_null(raw) {
    if (raw == null) { return null; }
    if (raw == "{\"fixture\":\"parse-refusal\"}") {
        trace.push(["parse", raw]);
        throw "parse refusal";
    }
    if (profiles.has(raw)) {
        trace.push(["parse", raw]);
        return profiles[raw];
    }
    try { return parse(raw); } catch (e) { }
    return null;
}
fn profile_adapters(mp) {
    trace.push(["adapters", parse(stringify(mp))]);
    if (mp?.share_group == "partial") {
        return [{path: "/before"}, null, {path: "/after"}];
    }
    if (mp?.share_group == "refused") { throw "adapter refusal"; }
    return [{path: "/b"}, {path: "/a"}, {path: "/b"}];
}
fn profile_alias(mp) {
    trace.push(["alias", parse(stringify(mp))]);
    if (sample == "member-alias-refusal") { throw "alias refusal"; }
    return mp?.alias;
}
'''
INVOKE = r'''
let db = open_db_flags(getenv("LISTING_DB"), SQLITE_OPEN_READONLY);
let version = sqlite_query(db, "select sqlite_version() as version", [])[0].version;
let before = sqlite_query(db, "select cast(strftime('%s','now') as integer) as epoch", [])[0].epoch;
let listing = null;
let error = null;
try { listing = list_services(db); } catch (e) { error = e; }
let after = sqlite_query(db, "select cast(strftime('%s','now') as integer) as epoch", [])[0].epoch;
close_db(db);
print(stringify({version: version, before: before, after: after, trace: trace, listing: listing, error: error, queries: queries}));
'''
MEMBER_QUERY = ("select id, pid, port, state from services where share_key = ? and share_role = 'server' "
                "and state in ('running', 'failed') order by started_at desc limit 1")
LIST_QUERY = ("select id, profile, model_path, pid, port, log_path, started_at, profile_version, gpus_json, state, profile_json, share_key, share_role, "
              "vram_json, vram_measured_at, stopped_at, "
              "(strftime('%s','now') - strftime('%s', coalesce(stopped_at, started_at))) as since_s, "
              "(strftime('%s','now') - strftime('%s', started_at)) as uptime_s "
              "from services where state in ('running', 'failed', 'stopped') order by started_at desc")


def setup(path, name):
    with sqlite3.connect(path) as db:
        db.executescript(listing.SCHEMA + ROWS)
        db.executescript(CASES[name])
    db.close()


def snapshot(path):
    with sqlite3.connect(path.as_uri() + "?mode=ro", uri=True) as db:
        schema = db.execute("select * from sqlite_schema order by name").fetchall()
        rows = db.execute("select * from services order by id").fetchall()
    db.close()
    return schema, rows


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
    with tempfile.TemporaryDirectory(prefix="witchgrid-listing-member-source-", dir="/tmp") as directory:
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
        program = CALLER.encode() + b"\n".join(fragments[:3]) + helpers + shared + INVOKE.encode()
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
                before[path] = (listing.digest(path), snapshot(path))
            assert before[oracle] == before[rust]
            result = subprocess.run([root / "compose"], cwd=root,
                                    env=env | {"PATH": str(root / "empty"), "LISTING_DB": str(oracle),
                                               "LISTING_PROFILES": json.dumps(PROFILES), "LISTING_CASE": name},
                                    capture_output=True, timeout=10)
            assert result.returncode == 0 and not result.stderr, (name, result.returncode, result.stdout, result.stderr)
            observation = json.loads(result.stdout)
            print(f"{name}: {json.dumps(observation)}", flush=True)
            expected_queries = [[LIST_QUERY, []]]
            if name not in ("empty", "server-parse-refusal"):
                keys = ("key", "key", None) if name == "failed-newest" else ("key", None, "other")
                for key in keys:
                    expected_queries.extend([[server.MEMBERS_QUERY, [key]], [server.PROFILES_QUERY, [key]]])
                if name in ("member-alias-refusal", "member-liveness-refusal"):
                    expected_queries.append([MEMBER_QUERY, ["key"]])
                elif name != "member-vram-first":
                    last = None if name == "missing-server" else "other"
                    expected_queries.extend([[MEMBER_QUERY, [key]] for key in ("key", "key", "key", "key", last)])
            assert observation.pop("queries") == expected_queries, name
            if name == "member-vram-first":
                assert observation["error"].endswith("Integer overflow: i32 addition"), observation
                observation["error"] = "overflow"
            elif name in ("server-parse-refusal", "member-alias-refusal", "member-liveness-refusal"):
                assert observation["error"] == {
                    "server-parse-refusal": "parse refusal",
                    "member-alias-refusal": "alias refusal",
                    "member-liveness-refusal": "liveness refusal",
                }[name], observation
            else:
                assert observation["error"] is None
                assert len(observation["listing"]) == (0 if name == "empty" else 9)
            # The pinned source dlopens the system SQLite, the one Python links.
            assert observation["version"] == sqlite3.sqlite_version, (name, observation["version"])
            observations[name] = {"path": str(rust), "observation": observation}
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture",
                        "listing_storage::listing_member::listing_member_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")}, input=json.dumps(observations),
                       text=True, check=True, timeout=30)
        for path, (digest, rows) in before.items():
            assert listing.digest(path) == digest, path
            assert snapshot(path) == rows, path
        print("Separate reopened read-only SQLite hashes and row/schema snapshots verified.", flush=True)
    print("v0.9.7 listing member composition oracle passed: 8 cases", flush=True)


if __name__ == "__main__":
    main()
