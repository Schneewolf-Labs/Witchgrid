"""Compare profile-text binary lookup and stopped-row lingering decisions against pinned v0.9.7 source with supplied dependencies, offline."""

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


def check_binary_lingering(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-binary-lingering-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        services = inventory.pinned_source("agent/services.hml", env)
        lingering = extract(services, 287, 296,
                            "0a7908fe19df299ac80e6f4b98cf0714f95f5ad6072c5cfb6dc35dc21afa71e1")
        window = extract(services, 1518, 1518,
                         "a329a86c2a18c719b31d6777438605e0e3fcfcf3455daad89a223d4a27ae6f83")
        binary = extract(services, 1099, 1103,
                         "0f7f0f5508729541fb211bbb37674007099e05419badcd0ac5eed77eb5294b10")
        # Rename only the definition so a fixture wrapper can trace the actual
        # returned value and type. The decision and lookup body are unchanged.
        declaration = b"fn row_binary("
        if binary.count(declaration) != 1:
            raise SystemExit("Unexpected pinned row_binary declaration")
        binary = binary.replace(declaration, b"fn pinned_row_binary(", 1)
        fixture = (inventory.TESTS / "inventory_binary_lingering_source.hml").read_bytes()
        for marker, fragment in ((b"// PINNED ROW BINARY", binary),
                                 (b"// PINNED WINDOW", window),
                                 (b"// PINNED LINGERING", lingering)):
            if fixture.count(marker) != 1:
                raise SystemExit(f"Missing or ambiguous fixture marker: {marker!r}")
            fixture = fixture.replace(marker, fragment)
        (root / "lingering.hml").write_bytes(fixture)
        subprocess.run([compiler, "lingering.hml", "--runtime", compiler.parent,
                        "-o", "lingering"], cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((inventory.TESTS / "fixtures/inventory_binary_lingering_cases.json").read_bytes())
        observed = {}
        for case in cases:
            name = case["name"]
            sample = {key: value for key, value in case.items() if key not in ("name", "expected", "rust_unsupported")}
            result = subprocess.run([root / "lingering"], cwd=root,
                                    env={**env, "ORACLE_SAMPLE": json.dumps(sample, ensure_ascii=False)},
                                    check=True, capture_output=True, timeout=10)
            actual = json.loads(result.stdout)
            if result.stderr or actual != case["expected"]:
                raise SystemExit(f"lingering mismatch for {name}: {actual!r}, "
                                 f"expected {case['expected']!r}, stderr {result.stderr!r}")
            observed[name] = actual
            print(f"{name}: {actual}", flush=True)
        if not cases or len(observed) != len(cases):
            raise SystemExit("Expected a nonempty corpus with unique case names")
        inventory.check_rust_inventory(rust_test_bin, root, env, "stopped-row lingering", observed,
                                       test="binary_lingering::binary_lingering_samples_match_pinned_source")
        unsupported = sum(case["rust_unsupported"] for case in cases)
        print(f"v0.9.7 binary lingering oracle passed: {len(cases)} cases "
              f"({len(cases) - unsupported} decision/trace matches, {unsupported} explicit Rust refusals)", flush=True)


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
    check_binary_lingering(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
