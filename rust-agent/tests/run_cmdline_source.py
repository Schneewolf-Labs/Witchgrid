"""Compare v0.9.7 read_cmdline with private command-line byte fixtures."""

import argparse
import hashlib
import json
import platform
import subprocess
import sys
import tempfile
from pathlib import Path

# Isolated Python (-I) omits the script directory. Reuse inventory oracle pins.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_inventory_source as inventory


def check_cmdline(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-cmdline-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "PATH": "/usr/bin:/bin", "LANG": "C"}
        hardware = inventory.pinned_source("agent/hardware.hml", env)
        function = b"".join(hardware.splitlines(keepends=True)[401:422])
        if hashlib.sha256(function).hexdigest() != "6834edcc02e0c22949007240ae2593cce1527056b606bbc6a4b485cf23281434":
            raise SystemExit("Unexpected read_cmdline slice at lines 402–422")
        # Redirect only the path expression. Keep actual open/read_binary/close,
        # buffer slicing, string conversion, catch and trim from the source.
        path = b'"/proc/" + pid + "/cmdline"'
        if function.count(path) != 1:
            raise SystemExit("Missing or ambiguous cmdline path expression")
        function = function.replace(path, b'"cmdline.bin"')
        fixture = (inventory.TESTS / "inventory_cmdline_source.hml").read_bytes()
        marker = b"// PINNED FUNCTION"
        if fixture.count(marker) != 1:
            raise SystemExit("Missing or ambiguous cmdline fixture marker")
        (root / "cmdline.hml").write_bytes(fixture.replace(marker, function))
        subprocess.run([compiler, "cmdline.hml", "--runtime", compiler.parent, "-o", "cmdline"],
                       cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((inventory.TESTS / "fixtures/inventory_cmdline_cases.json").read_bytes())
        observed = {}

        def observe(case_dir, name, expected):
            result = subprocess.run([root / "cmdline"], cwd=case_dir, env=env,
                                    check=True, capture_output=True, timeout=10)
            actual = json.loads(result.stdout)
            if result.stderr or json.dumps(actual) != json.dumps(expected):
                raise SystemExit(f"Cmdline mismatch for {name}\nExpected {expected!r}\n"
                                 f"Observed {actual!r}, stderr {result.stderr!r}")
            observed[name] = actual

        for index, case in enumerate(cases):
            case_dir = root / str(index)
            case_dir.mkdir()
            sample = case_dir / "cmdline.bin"
            if case.get("directory"):
                sample.mkdir()
            elif case["input"] is not None:
                sample.write_bytes(bytes(case["input"]))
            observe(case_dir, case["name"], case["source"])
        if not cases or len(observed) != len(cases):
            raise SystemExit("Expected a nonempty cmdline corpus with unique case names")
        print(f"v0.9.7 extracted/injected cmdline oracle passed: {len(cases)} byte cases", flush=True)
        inventory.check_rust_inventory(rust_test_bin, root, env, "cmdline", observed)

        # The source has no Rust fixture cap. Verify its actual output on both
        # sides of that boundary before testing the reader's deliberate refusal.
        sample = b" " * (65536 - 3) + b"a\xff\0"
        for extra, name in enumerate(("exact_limit", "overflow")):
            case_dir = root / str(len(cases) + extra)
            case_dir.mkdir()
            (case_dir / "cmdline.bin").write_bytes(sample + b"x" * extra)
            observe(case_dir, name, [97, 255])
        inventory.check_rust_inventory(rust_test_bin, root, env, "cmdline reader", observed,
                                       test="cmdline_reader::reader_samples_match_pinned_source")
        print(f"v0.9.7 cmdline reader oracle passed: {len(observed)} file cases "
              "(including intentional Rust overflow refusal)", flush=True)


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
    check_cmdline(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
