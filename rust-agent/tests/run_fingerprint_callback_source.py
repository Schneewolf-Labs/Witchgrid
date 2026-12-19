"""Compare lazy supplied row fingerprints with the pinned measurement loop."""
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

    with tempfile.TemporaryDirectory(prefix="witchgrid-fingerprint-source-", dir="/tmp") as directory:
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
        # Change only the supplied sentinel dependency. All extracted source
        # functions, including row_profile_fp and measure_services, are unchanged.
        sentinel = '    return "fp-" + prof.binary;'
        assert effects.CALLER.count(sentinel) == 1
        caller = effects.CALLER.replace(sentinel,
            '    if (prof.binary == sample.fail_fingerprint) { throw "fixture fingerprint failure"; }\n'
            + sentinel)
        fixture = caller.encode() + b"\n".join(fragments) + effects.INVOKE.encode()
        (root / "effects.hml").write_bytes(fixture)
        print(f"generated fixture sha256={hashlib.sha256(fixture).hexdigest()}", flush=True)
        subprocess.run([compiler, "effects.hml", "--runtime", compiler.parent, "-o", "effects"],
                       cwd=root, env=env, check=True, timeout=60)
        observed = check_cases(root, env | {"PATH": str(root / "empty")})

    subprocess.run([rust_test, "--ignored", "--exact",
                    "binary_compose::fingerprint_callback::measurement_fingerprint_matches_pinned_source"],
                   input=json.dumps(observed), text=True, check=True, timeout=30)
    print("v0.9.7 measurement fingerprint callback oracle passed: 6 cases", flush=True)


def check_cases(root, env):
    ordinary = effects.row("ordinary", 10, "ordinary")
    server = effects.row("server", 20, "server", share_role="server", share_key="shared")
    later = effects.row("later", 30, "local", state="stopped")
    # SQL selection is supplied: the excluded member is absent, while a
    # selected PID-guarded row occupies original filtered query index zero.
    sample = dict(now=effects.NOW, rows=[effects.row("skipped", 1, "skipped"), ordinary, server, later],
                  members=[{"profile": "alpha", "profile_json": '{"binary":"member"}'},
                           {"profile": "beta", "profile_json": "malformed"}],
                  apps=[{"pid": 10, "gpu_index": 0, "used_mb": 3},
                        {"pid": 20, "gpu_index": 1, "used_mb": 7},
                        {"pid": 20, "gpu_index": 0, "used_mb": 5}],
                  gpus=None, fail_write=None, fail_fingerprint=None)
    def update(per, id_):
        return ["update", effects.UPDATE, [per, effects.NOW, id_]]

    prefix = [["query", "select datetime('now') as ts", []], ["proc_table"],
              ["query", effects.ROW_QUERY, []], ["get_pid"], update('{"0":3}', "ordinary")]
    ordinary_fp = prefix + [["fingerprint", "ordinary"]]
    server_write = ordinary_fp + [update('{"1":7,"0":5}', "server")]
    server_fp = server_write + [["fingerprint", "server"]]
    success = server_fp + [["query", effects.MEMBER_QUERY, ["shared"]], ["fingerprint", "member"],
                           ["get_pid"], ["group_alive", 30], update("{}", "later"), ["fingerprint", "local"]]
    measurement = dict(measured_at=effects.NOW, gpus=[], other=[], services=[
        effects.expected_entry(ordinary, {"0": 3}, 3, "fp-ordinary"),
        effects.expected_entry(server, {"1": 7, "0": 5}, 12, "fp-server",
                               members=[{"profile": "alpha", "fp": "fp-member"},
                                        {"profile": "beta", "fp": ""}]),
        effects.expected_entry(later, {}, 0, "fp-local"),
    ])
    overflow = [dict(app) for app in sample["apps"]]
    overflow[1]["used_mb"] = 2147483647
    accumulation = [dict(app) for app in overflow]
    accumulation[2]["gpu_index"] = 1
    cases = [
        ("success", sample, success, ["ordinary", "server", "later"], measurement, None),
        ("first-fingerprint-failure", sample | {"fail_fingerprint": "ordinary"},
         ordinary_fp, ["ordinary"], None, "fixture fingerprint failure"),
        ("later-fingerprint-failure", sample | {"fail_fingerprint": "server"},
         server_fp, ["ordinary", "server"], None, "fixture fingerprint failure"),
        ("failed-update", sample | {"fail_write": "server"},
         server_write, ["ordinary"], None, "fixture write failure"),
        ("total-overflow-after-update", sample | {"apps": overflow},
         ordinary_fp + [update('{"1":2147483647,"0":5}', "server")],
         ["ordinary", "server"], None, "Integer overflow: i32 addition"),
        ("accumulation-overflow-before-update", sample | {"apps": accumulation},
         ordinary_fp, ["ordinary"], None, "Integer overflow: i32 addition"),
    ]
    observed = {}
    for name, inputs, trace, writes, expected, error in cases:
        result = subprocess.run([root / "effects"], cwd=root,
                                env=env | {"ORACLE_SAMPLE": json.dumps(inputs)},
                                check=True, capture_output=True, timeout=10)
        actual = json.loads(result.stdout)
        print(f"{name}: {json.dumps(actual)}", flush=True)
        assert not result.stderr, result.stderr
        assert actual["trace"] == trace, (name, actual)
        assert actual["writes"] == writes, (name, actual)
        assert actual["measurement"] == expected, (name, actual)
        if error == "Integer overflow: i32 addition":
            assert actual["error"].endswith(error), (name, actual)
        else:
            assert actual["error"] == error, (name, actual)
        observed[name] = actual
    return observed


if __name__ == "__main__":
    main()
