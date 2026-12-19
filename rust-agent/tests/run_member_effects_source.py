"""Compare lazy supplied server member effects with the pinned measurement loop."""
import hashlib
import json
import platform
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_measurement_effects_source as effects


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
    ):
        assert hashlib.sha256(path.read_bytes()).hexdigest() == digest, path

    with tempfile.TemporaryDirectory(prefix="witchgrid-member-effects-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        source = effects.inventory.pinned_source("agent/services.hml", env)
        fragments = [effects.extract(source, start, end, digest)
                     for start, end, digest in effects.FRAGMENTS]
        for start, end, digest in effects.FRAGMENTS:
            print(f"services.hml:{start}-{end} sha256={digest}", flush=True)
        # Change only the supplied sentinel and query dependencies. All extracted source
        # functions, including row_profile_fp and measure_services, are unchanged.
        sentinel = '    return "fp-" + prof.binary;'
        assert effects.CALLER.count(sentinel) == 1
        caller = effects.CALLER.replace(sentinel,
            '    if (prof.binary == sample.fail_fingerprint) { throw "fixture fingerprint failure"; }\n'
            + sentinel)
        query = '    if (args.length == 1 && args[0] == "shared") { return sample.members; }'
        assert caller.count(query) == 1
        caller = caller.replace(query, """    if (args.length == 1) {
        if (sample.fail_query) { throw "fixture member query failure"; }
        return sample.members;
    }""")
        fixture = caller.encode() + b"\n".join(fragments) + effects.INVOKE.encode()
        (root / "effects.hml").write_bytes(fixture)
        print(f"generated fixture sha256={hashlib.sha256(fixture).hexdigest()}", flush=True)
        subprocess.run([compiler, "effects.hml", "--runtime", compiler.parent, "-o", "effects"],
                       cwd=root, env=env, check=True, timeout=60)
        observed = check_cases(root, env | {"PATH": str(root / "empty")})

    subprocess.run([rust_test, "--ignored", "--exact",
                    "binary_compose::member_effects::measurement_member_effects_match_pinned_source"],
                   input=json.dumps(observed), text=True, check=True, timeout=30)
    print("v0.9.7 measurement member effects oracle passed: 9 cases", flush=True)


def check_cases(root, env):
    ordinary = effects.row("ordinary", 10, "ordinary")
    server = effects.row("server", 20, "server", share_role="server", share_key="shared/key")
    later = effects.row("later", 30, "local", state="stopped",
                        share_role="Server", share_key="must-not-query")
    def guard(pid, state="running", **fields):
        return effects.row("ordinary", pid, "ordinary", share_role="server",
                           state=state, share_key="must-not-query", **fields)

    # The fake main query supplies the selected rows, including three guarded
    # servers. The Rust fixture additionally supplies the excluded member and
    # failed-state server before these rows.
    sample = dict(now=effects.NOW, rows=[
        guard(1), guard(999), guard(50, "stopped", since_s=3601),
        ordinary, server, later,
    ], members=[
        {"profile": "alpha", "profile_json": '{"binary":"first"}'},
        {"profile": "beta", "profile_json": None},
        {"profile": "delta", "profile_json": "null"},
        {"profile": "gamma", "profile_json": "malformed"},
        {"profile": "omega", "profile_json": '{"binary":"last"}'},
        {"profile": "omega", "profile_json": '{"binary":"tail"}'},
    ], apps=[
        {"pid": 10, "gpu_index": 0, "used_mb": 3},
        {"pid": 20, "gpu_index": 1, "used_mb": 7},
        {"pid": 20, "gpu_index": 0, "used_mb": 5},
    ], gpus=None, fail_write=None, fail_fingerprint=None, fail_query=False)

    overflow = [dict(app) for app in sample["apps"]]
    overflow[1]["used_mb"] = 2147483647
    accumulation = [dict(app) for app in overflow]
    accumulation[2]["gpu_index"] = 1
    null_key_rows = [row | {"share_key": None} if row is server else row
                     for row in sample["rows"]]
    cases = [
        ("success", sample, None),
        ("empty-null-key", sample | {"rows": null_key_rows, "members": []}, None),
        ("query-refusal", sample | {"fail_query": True}, "fixture member query failure"),
        ("first-member-refusal", sample | {"fail_fingerprint": "first"}, "fixture fingerprint failure"),
        ("later-member-refusal", sample | {"fail_fingerprint": "last"}, "fixture fingerprint failure"),
        ("failed-update", sample | {"fail_write": "server"}, "fixture write failure"),
        ("total-overflow-after-update", sample | {"apps": overflow}, "Integer overflow: i32 addition"),
        ("row-fingerprint-refusal", sample | {"fail_fingerprint": "server"}, "fixture fingerprint failure"),
        ("accumulation-overflow-before-update", sample | {"apps": accumulation}, "Integer overflow: i32 addition"),
    ]
    prefix = [["query", "select datetime('now') as ts", []], ["proc_table"],
              ["query", effects.ROW_QUERY, []], ["get_pid"]]
    observed = {}
    for name, inputs, error in cases:
        result = subprocess.run([root / "effects"], cwd=root,
                                env=env | {"ORACLE_SAMPLE": json.dumps(inputs)},
                                check=True, capture_output=True, timeout=10)
        actual = json.loads(result.stdout)
        print(f"{name}: {json.dumps(actual)}", flush=True)
        assert not result.stderr, result.stderr
        assert actual["trace"][:4] == prefix, (name, actual)
        if error == "Integer overflow: i32 addition":
            assert actual["error"].endswith(error), (name, actual)
        else:
            assert actual["error"] == error, (name, actual)
        assert (actual["measurement"] is None) == (error is not None), (name, actual)
        # The Rust test independently asserts the exact ordered effect suffix,
        # completed fake writes, typed error indices and whole successful object.
        observed[name] = actual
    return observed


if __name__ == "__main__":
    main()
