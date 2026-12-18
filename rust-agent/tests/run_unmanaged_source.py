"""Compare the extracted v0.9.7 unmanaged probe with injected query and PID metadata."""

import argparse
import hashlib
import json
import platform
import subprocess
import sys
import tempfile
from pathlib import Path

# Isolated Python (-I) omits the script directory. Reuse the inventory oracle's pins.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_inventory_source as inventory


def check_unmanaged(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-unmanaged-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "PATH": "/usr/bin:/bin", "LANG": "C"}
        hardware = inventory.pinned_source("agent/hardware.hml", env).decode()
        functions = [inventory.source_slice(hardware, start, "\n}") for start in (
            "fn str_is_digits(", "fn port_from_cmdline(", "export fn probe_unmanaged_procs(")]
        fixture = (inventory.TESTS / "inventory_unmanaged_source.hml").read_text(encoding="utf-8")
        marker = "// PINNED FUNCTIONS"
        if fixture.count(marker) != 1:
            raise SystemExit("Missing or ambiguous unmanaged fixture marker")
        (root / "unmanaged.hml").write_text(
            fixture.replace(marker, "\n\n".join(functions)), encoding="utf-8"
        )
        subprocess.run([compiler, "unmanaged.hml", "--runtime", compiler.parent, "-o", "unmanaged"],
                       cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((inventory.TESTS / "fixtures/inventory_unmanaged_cases.json").read_bytes())
        observed = {}
        for case in cases:
            name = case["name"]
            sample = {key: case[key] for key in ("gpus", "known_pids", "query", "metadata")}
            result = subprocess.run(
                [root / "unmanaged"], cwd=root, check=True, capture_output=True, timeout=10,
                env={**env, "ORACLE_SAMPLE": json.dumps(sample, ensure_ascii=False)},
            )
            actual = json.loads(result.stdout)
            if (result.stderr
                    or json.dumps(actual, sort_keys=True) != json.dumps(case["source"], sort_keys=True)):
                raise SystemExit(f"Unmanaged mismatch for {name}\nExpected {case['source']!r}\n"
                                 f"Observed {actual!r}, stderr {result.stderr!r}")
            observed[name] = actual
        if not cases or len(observed) != len(cases):
            raise SystemExit("Expected a nonempty unmanaged corpus with unique case names")
        errors = sum("error" in result for result in observed.values())
        rows = sum(len(result.get("procs", [])) for result in observed.values())
        print(f"v0.9.7 extracted/injected unmanaged oracle passed: {len(cases)} cases, "
              f"{rows} rows, {errors} exceptions", flush=True)
        inventory.check_rust_inventory(rust_test_bin, root, env, "unmanaged", observed)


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
    runtime = args.hemlockc.parent / "libhemlock_runtime.a"
    for path, digest in ((args.hemlockc, inventory.COMPILER_SHA256),
                         (runtime, inventory.RUNTIME_SHA256)):
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            parser.error(f"{path} checksum differs from the pinned build")
    check_unmanaged(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
