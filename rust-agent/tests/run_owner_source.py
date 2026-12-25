"""Compare the bounded Linux owner query with the extracted v0.9.7 owner path."""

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


def check_owner(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-owner-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        hardware = inventory.pinned_source("agent/hardware.hml", env)
        functions = []
        for first, last, digest in (
            (424, 458, "a379c889525ed7b9e544e1c9c7c7b8c4a532b63624d9e0387e9d15135b09b624"),
            (497, 579, "ee4288092c1550c8ea6ddb1c20ef87c47787e238da054838251758bd1295c66b"),
        ):
            function = b"".join(hardware.splitlines(keepends=True)[first - 1:last])
            if hashlib.sha256(function).hexdigest() != digest:
                raise SystemExit(f"Unexpected hardware slice at lines {first}-{last}")
            functions.append(function)
        fixture = (inventory.TESTS / "inventory_owner_source.hml").read_bytes()
        marker = b"// PINNED FUNCTIONS"
        if fixture.count(marker) != 1:
            raise SystemExit("Missing or ambiguous owner fixture marker")
        (root / "owner.hml").write_bytes(fixture.replace(marker, b"\n".join(functions)))
        subprocess.run([compiler, "owner.hml", "--runtime", compiler.parent, "-o", "owner"],
                       cwd=root, env=env, check=True, timeout=60)
        cases = json.loads((inventory.TESTS / "fixtures/inventory_owner_cases.json").read_bytes())
        observed = {}
        refusals = 0
        for index, case in enumerate(cases):
            name = case["name"]
            case_dir = root / str(index)
            case_dir.mkdir(mode=0o700)
            if case["script"] is not None:
                fake = case_dir / "stat"
                fake.write_text('#!/bin/sh\ndir="${0%/*}"\nprintf \'%s\\n\' "$#" "$@" >> "$dir/args"\n'
                                + case["script"], encoding="utf-8")
                fake.chmod(0o700)
            # PATH contains only the private fake (or is an empty directory).
            result = subprocess.run([root / "owner"], cwd=case_dir,
                                    env={**env, "PATH": str(case_dir), "OWNER_PID": str(case["pid"])},
                                    check=True, capture_output=True, timeout=10)
            actual = json.loads(result.stdout)
            if actual != case["source"] or result.stderr:
                raise SystemExit(f"{name}: expected {case['source']!r}, observed {actual!r}, "
                                 f"stderr {result.stderr!r}")
            args = case_dir / "args"
            if case["script"] is not None:
                if args.read_text() != f"3\n-c\n%U %u\n/proc/{case['pid']}\n":
                    raise SystemExit(f"{name}: wrong source stat arguments")
            elif args.exists():
                raise SystemExit(f"{name}: missing command unexpectedly executed")
            observed[name] = actual
            if "rust_error" in case:
                refusals += 1
                print(f"{name}: source={actual!r}; deliberate Rust refusal={case['rust_error']}", flush=True)
            else:
                print(f"{name}: source={actual!r}", flush=True)
        if len(observed) != len(cases) or not refusals:
            raise SystemExit("Expected unique owner cases including deliberate refusals")
        inventory.check_rust_inventory(rust_test_bin, root, env, "owner", observed,
                                       test="owner_command::owner_query_matches_pinned_source")
        print(f"v0.9.7 owner oracle passed: {len(cases)} cases "
              f"({len(cases) - refusals} matching owner results, {refusals} deliberate Rust refusals)",
              flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hemlockc", type=Path)
    parser.add_argument("inventory_test", type=Path)
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error("the pinned runtime requires Linux x86-64")
    for path in (args.hemlockc, args.inventory_test):
        if not path.is_absolute() or not path.is_file():
            parser.error(f"expected an absolute path to an existing file: {path}")
    pins = {
        "hemlockc": inventory.COMPILER_SHA256,
        "libhemlock_runtime.a": inventory.RUNTIME_SHA256,
        "runtime/include/hemlock_runtime.h": "d56976fb40c22ed145dc3be29f2a1ee968f0b9d470e20ca36a55b931c64225ef",
        "runtime/include/hemlock_value.h": "8e494074750582a7fc40aef0b56686e75881a79c11be6f76f53c743c79abdbff",
        "stdlib/json.hml": "bcd0e5ab8a935658f03972959472c10ac1a4ce49505d4b44f543a2a1ef13809a",
        "stdlib/env.hml": "ec01f289f6fe40cd327ff0a3f0470838b955addabc994f5022daef9078c54fb5",
        "stdlib/process.hml": "01ec1f82e8b6c8d08eb95b6839128938e3155df2b818b92fa38f1a05011ff47e",
    }
    for relative, digest in pins.items():
        path = args.hemlockc.parent / relative
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            parser.error(f"{path} checksum differs from the pinned build")
    check_owner(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
