"""Compare whole measured inventory objects and arithmetic failures with pinned v0.9.7 source, offline."""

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


def check_measured_compose(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-measured-compose-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        services = inventory.pinned_source("agent/services.hml", env)
        fragments = (
            (b"// PINNED PARSE OR NULL", 1910, 1914,
             "d5143444bb438e7eb1240f911686a1fa74fcb40bb3173722399479e1d8e3b79f"),
            (b"// PINNED SERVICE PROJECTION", 1234, 1253,
             "75f8f358aa161c8f27308078a00534d619db663ad86dfb43293fa7c170e46031"),
            (b"// PINNED VRAM TOTAL", 1131, 1136,
             "457527cc414ee4c00a9c176ba10f1f0831eb5d209ff1dcd9ffab5877050a0232"),
            (b"// PINNED GPU ACCUMULATION", 1226, 1227,
             "7e820f79448f519ff7a88c731f9ee88d47a8dfee297a110386f1843340efd0a1"),
            (b"// PINNED GPU RESIDUAL", 1262, 1269,
             "0a24f3fffa91109704e954c7c582076c53cfb462e0c54e503ec99c7ceca92754"),
            (b"// PINNED MEASUREMENT RETURN", 1271, 1271,
             "018d5cca077df214ae57ceb2ae7c4641406c0cdd569e0130e1755600acd344a3"),
        )
        fixture = (inventory.TESTS / "inventory_measured_compose_source.hml").read_bytes()
        for marker, start, end, digest in fragments:
            marker += b"\n"
            if fixture.count(marker) != 1:
                raise SystemExit(f"Missing or ambiguous measurement marker: {marker!r}")
            fixture = fixture.replace(marker, extract(services, start, end, digest))
        (root / "measured_compose.hml").write_bytes(fixture)
        subprocess.run([compiler, "measured_compose.hml", "--runtime", compiler.parent,
                        "-o", "measured_compose"], cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((inventory.TESTS / "fixtures/inventory_measured_compose_cases.json").read_bytes())
        observed = {}
        for case in cases:
            name = case["name"]
            sample = {key: case[key] for key in ("measured_at", "services", "apps", "gpus", "other")}
            result = subprocess.run([root / "measured_compose"], cwd=root,
                                    env={**env, "ORACLE_SAMPLE": json.dumps(sample, ensure_ascii=False)},
                                    check=True, capture_output=True, timeout=10)
            actual = json.loads(result.stdout)
            if result.stderr or actual != case["source"]:
                raise SystemExit(f"measured inventory composition mismatch for {name}: {actual!r}, "
                                 f"expected {case['source']!r}, stderr {result.stderr!r}")
            observed[name] = actual
            print(f"{name}: {actual}", flush=True)
        if not cases or len(observed) != len(cases):
            raise SystemExit("Expected a nonempty corpus with unique case names")
        inventory.check_rust_inventory(rust_test_bin, root, env, "measured inventory composition", observed,
                                       test="measured_compose::measured_compose_samples_match_pinned_source")
        print(f"v0.9.7 measured inventory composition oracle passed: {len(cases)} cases", flush=True)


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
    check_measured_compose(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
