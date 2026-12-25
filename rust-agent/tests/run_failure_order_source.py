"""Characterize decision, membership and arithmetic failure order against pinned v0.9.7 source, offline."""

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
from run_app_claims_source import extract, insert_once


def check_failure_order(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-failure-order-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        services = inventory.pinned_source("agent/services.hml", env)
        fragments = (
            (b"// PINNED WINDOW", 1518, 1518,
             "a329a86c2a18c719b31d6777438605e0e3fcfcf3455daad89a223d4a27ae6f83"),
            (b"// PINNED LINGERING", 287, 296,
             "0a7908fe19df299ac80e6f4b98cf0714f95f5ad6072c5cfb6dc35dc21afa71e1"),
            (b"// PINNED ROW QUERY", 1208, 1213,
             "199dada1559c154b426328a0c70f5e993f1177c6aec6b686cc93ec52ccb9f2a6"),
            (b"// PINNED SERVICE PID SET", 1175, 1196,
             "28bad86bae36cc66535bcfa5ae1793a5d76095f7ab4f3678f561010e95cc266f"),
            (b"// PINNED PARSE OR NULL", 1910, 1914,
             "d5143444bb438e7eb1240f911686a1fa74fcb40bb3173722399479e1d8e3b79f"),
            (b"// PINNED SERVICE PROJECTION", 1234, 1253,
             "75f8f358aa161c8f27308078a00534d619db663ad86dfb43293fa7c170e46031"),
            (b"// PINNED VRAM TOTAL", 1131, 1136,
             "457527cc414ee4c00a9c176ba10f1f0831eb5d209ff1dcd9ffab5877050a0232"),
            (b"// PINNED OTHER LOOP", 1254, 1260,
             "2bdc7c669b24a559619ad1199721855f69261a90d1ccb7cf2e2a0348c1e89530"),
            (b"// PINNED GPU RESIDUAL", 1262, 1269,
             "0a24f3fffa91109704e954c7c582076c53cfb462e0c54e503ec99c7ceca92754"),
            (b"// PINNED MEASUREMENT RETURN", 1271, 1271,
             "018d5cca077df214ae57ceb2ae7c4641406c0cdd569e0130e1755600acd344a3"),
        )
        fixture = (inventory.TESTS / "inventory_binary_compose_source.hml").read_bytes()
        for marker, start, end, digest in fragments:
            marker += b"\n"
            if fixture.count(marker) != 1:
                raise SystemExit(f"Missing or ambiguous measurement marker: {marker!r}")
            fixture = fixture.replace(marker, extract(services, start, end, digest))
        binary = extract(services, 1099, 1103,
                         "0f7f0f5508729541fb211bbb37674007099e05419badcd0ac5eed77eb5294b10")
        declaration = b"fn row_binary("
        marker = b"// PINNED ROW BINARY\n"
        if binary.count(declaration) != 1 or fixture.count(marker) != 1:
            raise SystemExit("Unexpected binary lookup declaration or marker")
        fixture = fixture.replace(marker, binary.replace(declaration, b"fn pinned_row_binary(", 1))
        claims = extract(services, 1214, 1231,
                         "5419ba3362b99d9f6721118a7f4907e96805b63204009cf001e5b11e6b215280")
        claims = insert_once(claims, b"\tfor (row in rows) {\n", b'        decision = row;\n        phase = "decision";\n        service_index = row.ordinal;\n')
        # Observe original ordinals at the actual eligible row and addition.
        claims = insert_once(claims, b"\tlet me = get_pid();\n", b"    try {\n")
        claims = insert_once(claims, b"\t\tlet per = {};\n", b"""        current = sample.services[row.candidate_ordinal];
        fingerprint_calls = 0;
        member_queries = 0;
        service_index = row.ordinal;
        phase = "accumulation";
""")
        claims = insert_once(claims, b'\t\t\t\tlet gk = "" + a.gpu_index;\n',
                             b"        app_index = ai;\n        gpu_index = a.gpu_index;\n")
        # These observations share the decision dependency trace; the underlying
        # membership and checked addition are still the original source.
        claims = insert_once(claims, b"\t\tlet set = service_pid_set(row.pid, table);\n",
                             b'        calls.push([row.ordinal, "membership", row.pid, set]);\n')
        claims = insert_once(claims, b'\t\t\t\tlet gk = "" + a.gpu_index;\n',
                             b'        calls.push([row.ordinal, "addition", ai, a.pid, a.gpu_index, a.used_mb]);\n')
        marker = b"// PINNED CLAIM LOOP\n"
        if fixture.count(marker) != 1:
            raise SystemExit("Missing or ambiguous claim marker")
        fixture = fixture.replace(marker, claims)
        (root / "failure_order.hml").write_bytes(fixture)
        subprocess.run([compiler, "failure_order.hml", "--runtime", compiler.parent,
                        "-o", "failure_order"], cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((inventory.TESTS / "fixtures/inventory_failure_order_cases.json").read_bytes())
        observed = {}
        for case in cases:
            name = case["name"]
            sample = {key: case[key] for key in ("measured_at", "services", "apps", "gpus", "agent_pid")}
            sample["rows"] = [dict(service["row"], candidate_ordinal=index)
                              for index, service in enumerate(case["services"])]
            sample["table"] = case["table"]
            result = subprocess.run([root / "failure_order"], cwd=root,
                                    env={**env, "ORACLE_SAMPLE": json.dumps(sample, ensure_ascii=False)},
                                    check=True, capture_output=True, timeout=10)
            actual = json.loads(result.stdout)
            if result.stderr or actual != case["source"]:
                raise SystemExit(f"failure order source mismatch for {name}: {actual!r}, "
                                 f"expected {case['source']!r}, stderr {result.stderr!r}")
            observed[name] = actual
            print(f"{name}: {actual}", flush=True)
        if not cases or len(observed) != len(cases):
            raise SystemExit("Expected a nonempty corpus with unique case names")
        inventory.check_rust_inventory(
            rust_test_bin, root, env, "failure order characterization", observed,
            test="binary_compose::failure_order::failure_order_matches_pinned_source")
        inventory.check_rust_inventory(
            rust_test_bin, root, env, "ordered failure composition", observed,
            test="binary_compose::ordered_compose::ordered_failure_matches_pinned_source")
        print("v0.9.7 ordered composition passed: 6 cases (3 overflow precedence, "
              "2 explicit Rust refusals, 1 complete measurement)", flush=True)
        print("v0.9.7 failure order characterization passed: 6 cases "
              "(2 ordering differences, 2 reached-refusal controls, "
              "1 guarded overflow control, 1 complete measurement control)", flush=True)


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
    check_failure_order(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
