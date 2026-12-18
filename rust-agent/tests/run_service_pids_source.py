"""Compare supplied process tables with the actual pinned v0.9.7 service_pid_set."""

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


def check_service_pids(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-service-pids-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        services = inventory.pinned_source("agent/services.hml", env)
        function = b"".join(services.splitlines(keepends=True)[1174:1196])
        if hashlib.sha256(function).hexdigest() != "28bad86bae36cc66535bcfa5ae1793a5d76095f7ab4f3678f561010e95cc266f":
            raise SystemExit("Unexpected service_pid_set slice at lines 1175–1196")
        fixture = (inventory.TESTS / "inventory_service_pids_source.hml").read_bytes()
        marker = b"// PINNED FUNCTION"
        if fixture.count(marker) != 1:
            raise SystemExit("Missing or ambiguous service PID fixture marker")
        # Insert the actual function byte for byte. Only the caller is injected.
        (root / "service_pids.hml").write_bytes(fixture.replace(marker, function))
        subprocess.run([compiler, "service_pids.hml", "--runtime", compiler.parent,
                        "-o", "service_pids"], cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((inventory.TESTS / "fixtures/inventory_service_pids_cases.json").read_bytes())
        observed = {}
        for case in cases:
            name = case["name"]
            sample = {"pid": case["pid"], "table": case["table"]}
            result = subprocess.run([root / "service_pids"], cwd=root,
                                    env={**env, "ORACLE_SAMPLE": json.dumps(sample)},
                                    check=True, capture_output=True, timeout=10)
            actual = json.loads(result.stdout)
            if (result.stderr or not isinstance(actual, dict)
                    or any(value is not True for value in actual.values())
                    or set(actual) != set(case["source"])):
                raise SystemExit(f"Membership mismatch for {name}: {actual!r}, "
                                 f"expected {case['source']!r}, stderr {result.stderr!r}")
            observed[name] = sorted(actual)
            print(f"{name}: {observed[name]}", flush=True)
        if not cases or len(observed) != len(cases):
            raise SystemExit("Expected a nonempty corpus with unique case names")
        inventory.check_rust_inventory(rust_test_bin, root, env, "service PID set", observed,
                                       test="service_pids::service_pid_samples_match_pinned_source")
        print(f"v0.9.7 service_pid_set oracle passed: {len(cases)} membership cases", flush=True)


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
    check_service_pids(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
