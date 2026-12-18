"""Observe compute-app claims from pinned v0.9.7 measure_services, offline."""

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


def extract(source, start, end, digest):
    fragment = b"".join(source.splitlines(keepends=True)[start - 1:end])
    if hashlib.sha256(fragment).hexdigest() != digest:
        raise SystemExit(f"Unexpected services.hml slice at lines {start}–{end}")
    return fragment


def insert_once(source, anchor, addition):
    if source.count(anchor) != 1:
        raise SystemExit(f"Missing or ambiguous observation anchor: {anchor!r}")
    return source.replace(anchor, anchor + addition)


def check_app_claims(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-app-claims-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        services = inventory.pinned_source("agent/services.hml", env)
        claims = extract(services, 1214, 1231,
                         "5419ba3362b99d9f6721118a7f4907e96805b63204009cf001e5b11e6b215280")
        other = extract(services, 1254, 1260,
                        "2bdc7c669b24a559619ad1199721855f69261a90d1ccb7cf2e2a0348c1e89530")
        # Keep both loops and the original per-GPU addition. Observe the app
        # indices immediately after the actual source claim assignment.
        claims = insert_once(claims, b"\t\tlet per = {};\n", b"\t\tlet indices = [];\n")
        claims = insert_once(claims, b'\t\t\t\tclaimed["" + ai] = true;\n',
                             b"\t\t\t\tindices.push(ai);\n")
        fixture = (inventory.TESTS / "inventory_app_claims_source.hml").read_bytes()
        for marker, fragment in ((b"// PINNED CLAIM LOOP", claims),
                                 (b"// PINNED OTHER LOOP", other)):
            if fixture.count(marker) != 1:
                raise SystemExit(f"Missing or ambiguous fixture marker: {marker!r}")
            fixture = fixture.replace(marker, fragment)
        (root / "app_claims.hml").write_bytes(fixture)
        subprocess.run([compiler, "app_claims.hml", "--runtime", compiler.parent,
                        "-o", "app_claims"], cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((inventory.TESTS / "fixtures/inventory_app_claims_cases.json").read_bytes())
        observed = {}
        for case in cases:
            name = case["name"]
            sample = {
                "agent_pid": case["agent_pid"],
                "rows": [dict(row, ordinal=index) for index, row in enumerate(case["rows"])],
                "memberships": {pid: dict.fromkeys(members, True)
                                for pid, members in case["memberships"].items()},
                "apps": case["apps"],
            }
            result = subprocess.run([root / "app_claims"], cwd=root,
                                    env={**env, "ORACLE_SAMPLE": json.dumps(sample)},
                                    check=True, capture_output=True, timeout=10)
            actual = json.loads(result.stdout)
            if result.stderr or actual != case["source"]:
                raise SystemExit(f"Claims mismatch for {name}: {actual!r}, "
                                 f"expected {case['source']!r}, stderr {result.stderr!r}")
            observed[name] = actual
            print(f"{name}: {actual}", flush=True)
        if not cases or len(observed) != len(cases):
            raise SystemExit("Expected a nonempty corpus with unique case names")
        inventory.check_rust_inventory(rust_test_bin, root, env, "app claims", observed,
                                       test="app_claims::app_claims_samples_match_pinned_source")
        print(f"v0.9.7 app claims oracle passed: {len(cases)} cases", flush=True)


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
    check_app_claims(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
