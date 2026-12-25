"""Observe both unchanged v0.9.7 member capacity helpers on private typed fixtures."""
import hashlib
import json
import platform
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_inventory_source as inventory

SOURCE_SHA256 = "8eb27bbc4425a73d45fd49ea4bf092baea3e80acce5bbffd20cab54c0ef48921"
HELPERS_SHA256 = "038e4f91c32d9ce98352adf68f1b4d5a31b347847288a4efca73a819c86da13b"
CASES = json.loads((Path(__file__).parent / "fixtures/inventory_member_capacity_cases.json").read_text())
IMPORTS = b'''import { parse, stringify } from "@stdlib/json";
import { getenv } from "@stdlib/env";
'''
INVOKE = b'''
let prof = parse(getenv("CAPACITY_PROFILE"));
let slots = null;
let slots_error = null;
try { slots = member_slots(prof); } catch (e) { slots_error = e; }
let ctx = null;
let ctx_error = null;
try { ctx = member_ctx_per_slot(prof); } catch (e) { ctx_error = e; }
print(stringify({slots: slots, slots_error: slots_error, ctx: ctx, ctx_error: ctx_error}));
'''


def digest(data):
    return hashlib.sha256(data).hexdigest()


def check_boundary(profile):
    assert profile is None or isinstance(profile, dict), profile
    intent = None if profile is None else profile.get("intent")
    assert intent is None or isinstance(intent, dict), intent
    if intent is not None:
        for name in ("context", "parallel_slots"):
            value = intent.get(name)
            assert value is None or (type(value) is int and -(2**31) <= value < 2**31), (name, value)


def main():
    compiler, rust_test = map(Path, sys.argv[1:])
    assert platform.system() == "Linux" and platform.machine() == "x86_64"
    assert compiler.is_absolute() and rust_test.is_absolute()
    for path, expected in (
        (compiler, inventory.COMPILER_SHA256),
        (compiler.parent / "libhemlock_runtime.a", inventory.RUNTIME_SHA256),
        (compiler.parent / "runtime/include/hemlock_runtime.h", "d56976fb40c22ed145dc3be29f2a1ee968f0b9d470e20ca36a55b931c64225ef"),
        (compiler.parent / "runtime/include/hemlock_value.h", "8e494074750582a7fc40aef0b56686e75881a79c11be6f76f53c743c79abdbff"),
        (compiler.parent / "stdlib/json.hml", "bcd0e5ab8a935658f03972959472c10ac1a4ce49505d4b44f543a2a1ef13809a"),
        (compiler.parent / "stdlib/env.hml", "ec01f289f6fe40cd327ff0a3f0470838b955addabc994f5022daef9078c54fb5"),
    ):
        assert digest(path.read_bytes()) == expected, path
    with tempfile.TemporaryDirectory(prefix="witchgrid-member-capacity-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"), "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        source = subprocess.check_output(["git", "show", f"{inventory.REVISION}:agent/lora_share.hml"],
                                         cwd=inventory.TESTS, env=env, timeout=10)
        assert digest(source) == SOURCE_SHA256
        fragment = b"".join(source.splitlines(keepends=True)[194:211])
        assert digest(fragment) == HELPERS_SHA256
        print(f"lora_share.hml:195-211 sha256={HELPERS_SHA256}", flush=True)
        program = IMPORTS + fragment + INVOKE
        (root / "capacity.hml").write_bytes(program)
        print(f"generated fixture sha256={digest(program)}", flush=True)
        subprocess.run([compiler, "capacity.hml", "--runtime", compiler.parent, "-o", "capacity"],
                       cwd=root, env=env, check=True, timeout=60)
        observations = {}
        for case in CASES:
            name, profile = case["name"], case["profile"]
            check_boundary(profile)
            assert name not in observations
            result = subprocess.run([root / "capacity"], cwd=root,
                                    env=env | {"PATH": str(root / "empty"), "CAPACITY_PROFILE": json.dumps(profile)},
                                    capture_output=True, timeout=10)
            assert result.returncode == 0 and not result.stderr, (name, result.returncode, result.stdout, result.stderr)
            observed = json.loads(result.stdout)
            print(f"{name}: {json.dumps(observed)}", flush=True)
            # Preserve the runtime's exact operation/error text. Only the generated
            # program's source-location prefix is removed after checking it exactly.
            if case["expected"]["ctx_error"] == "Integer overflow: i32 addition":
                assert observed["ctx_error"] == "[line 18] Integer overflow: i32 addition", (name, observed)
                observed["ctx_error"] = "Integer overflow: i32 addition"
            assert observed == case["expected"], (name, observed, case["expected"])
            observations[name] = observed
        subprocess.run([rust_test, "--ignored", "--exact", "--nocapture", "member_capacity::member_capacity_matches_pinned_source"],
                       cwd=root, env=env | {"PATH": str(root / "empty")},
                       input=json.dumps(observations), text=True, check=True, timeout=30)
    print(f"v0.9.7 member capacity oracle passed: {len(CASES)} cases", flush=True)


if __name__ == "__main__":
    main()
