"""Compare shared-server member extension against pinned v0.9.7 source with supplied dependencies, offline."""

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


def check_members(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-members-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        services = inventory.pinned_source("agent/services.hml", env)
        extension = extract(services, 1244, 1252,
                            "fd2b5fbe3f62f82421b69b433fab04cd3e633167acc3000c2d2cc068d7b9a091")
        fixture = (inventory.TESTS / "inventory_members_source.hml").read_bytes()
        marker = b"// PINNED MEMBER EXTENSION"
        if fixture.count(marker) != 1:
            raise SystemExit(f"Missing or ambiguous fixture marker: {marker!r}")
        (root / "members.hml").write_bytes(fixture.replace(marker, extension))
        subprocess.run([compiler, "members.hml", "--runtime", compiler.parent,
                        "-o", "members"], cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        bases = json.loads((inventory.TESTS / "fixtures/inventory_row_projection_cases.json").read_bytes())
        bases = {case["name"]: case["source"] for case in bases}
        cases = json.loads((inventory.TESTS / "fixtures/inventory_members_cases.json").read_bytes())
        observed = {}
        for case in cases:
            name = case["name"]
            entry = bases[case["base"]]
            if "members" in entry:
                raise SystemExit(f"Unexpected members in input entry: {name}")
            sample = {"entry": entry, "row": case["row"], "members": case["members"]}
            expected = {"entry": dict(entry), "query_keys": [], "fingerprint_inputs": []}
            if case["expected_members"] is not None:
                expected["entry"]["members"] = case["expected_members"]
                expected["query_keys"] = [case["row"]["share_key"]]
                expected["fingerprint_inputs"] = [member["profile_json"] for member in case["members"]]
            result = subprocess.run([root / "members"], cwd=root,
                                    env={**env, "ORACLE_SAMPLE": json.dumps(sample, ensure_ascii=False)},
                                    check=True, capture_output=True, timeout=10)
            actual = json.loads(result.stdout)
            if result.stderr or actual != expected:
                raise SystemExit(f"member extension mismatch for {name}: {actual!r}, "
                                 f"expected {expected!r}, stderr {result.stderr!r}")
            observed[name] = actual
            print(f"{name}: {actual}", flush=True)
        if not cases or len(observed) != len(cases):
            raise SystemExit("Expected a nonempty corpus with unique case names")
        inventory.check_rust_inventory(rust_test_bin, root, env, "shared-server member extension", observed,
                                       test="members::members_samples_match_pinned_source")
        print(f"v0.9.7 shared-server member extension oracle passed: {len(cases)} cases", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hemlockc", type=Path)
    parser.add_argument("inventory_test", type=Path, help="Cargo's tests/inventory.rs executable")
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error("the pinned runtime requires Linux x86-64")
    for path in (args.hemlockc, args.inventory_test):
        if not path.is_absolute() or not path.is_file():
            parser.error(f"expected an absolute path to an existing file: {path}")
    build = args.hemlockc.parent
    for path, digest in (
        (args.hemlockc, inventory.COMPILER_SHA256),
        (build / "libhemlock_runtime.a", inventory.RUNTIME_SHA256),
        (build / "runtime/include/hemlock_runtime.h", "d56976fb40c22ed145dc3be29f2a1ee968f0b9d470e20ca36a55b931c64225ef"),
        (build / "runtime/include/hemlock_value.h", "8e494074750582a7fc40aef0b56686e75881a79c11be6f76f53c743c79abdbff"),
        (build / "stdlib/json.hml", "bcd0e5ab8a935658f03972959472c10ac1a4ce49505d4b44f543a2a1ef13809a"),
        (build / "stdlib/env.hml", "ec01f289f6fe40cd327ff0a3f0470838b955addabc994f5022daef9078c54fb5"),
    ):
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            parser.error(f"{path} checksum differs from the pinned build")
    check_members(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
