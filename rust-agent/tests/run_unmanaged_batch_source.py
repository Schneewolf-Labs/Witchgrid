"""Compare v0.9.7 unmanaged batches from private per-PID command-line files."""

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


def check_batch(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-batch-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C"}
        hardware = inventory.pinned_source("agent/hardware.hml", env)
        functions = []
        for first, last, digest in (
            (402, 422, "6834edcc02e0c22949007240ae2593cce1527056b606bbc6a4b485cf23281434"),
            (424, 458, "a379c889525ed7b9e544e1c9c7c7b8c4a532b63624d9e0387e9d15135b09b624"),
            (497, 579, "ee4288092c1550c8ea6ddb1c20ef87c47787e238da054838251758bd1295c66b"),
        ):
            function = b"".join(hardware.splitlines(keepends=True)[first - 1:last])
            if hashlib.sha256(function).hexdigest() != digest:
                raise SystemExit(f"Unexpected hardware slice at lines {first}-{last}")
            functions.append(function)
        # Redirect only the actual reader's file path expression.
        path = b'"/proc/" + pid + "/cmdline"'
        if functions[0].count(path) != 1:
            raise SystemExit("Missing or ambiguous cmdline path expression")
        functions[0] = functions[0].replace(path, b'"cmdline-" + pid')
        fixture = (inventory.TESTS / "inventory_unmanaged_batch_source.hml").read_bytes()
        marker = b"// PINNED FUNCTIONS"
        if fixture.count(marker) != 1:
            raise SystemExit("Missing or ambiguous batch fixture marker")
        (root / "batch.hml").write_bytes(fixture.replace(marker, b"\n".join(functions)))
        subprocess.run([compiler, "batch.hml", "--runtime", compiler.parent, "-o", "batch"],
                       cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((inventory.TESTS / "fixtures/inventory_unmanaged_batch_cases.json").read_bytes())
        observed = {}
        full_matches = aliases = malformed = overflow = exceptions = 0
        for index, case in enumerate(cases):
            name = case["name"]
            case_dir = root / str(index)
            case_dir.mkdir()
            for pid, meta in case["metadata"].items():
                path = case_dir / f"cmdline-{pid}"
                if meta.get("directory"):
                    path.mkdir()
                elif meta["input"] is not None:
                    path.write_bytes(b" " * meta.get("leading_spaces", 0) + bytes(meta["input"]))
            sample = {key: case[key] for key in ("gpus", "known_pids", "query", "metadata")}
            result = subprocess.run(
                [root / "batch"], cwd=case_dir, check=True, capture_output=True, timeout=10,
                env={**env, "ORACLE_SAMPLE": json.dumps(sample, ensure_ascii=False)},
            )
            actual = json.loads(result.stdout)
            if result.stderr:
                raise SystemExit(f"{name}: unexpected stderr {result.stderr!r}")
            observed[name] = actual
            if "source_error" in case:
                if actual != {"probe_error": case["source_error"]}:
                    raise SystemExit(f"{name}: unexpected exception {actual!r}")
                exceptions += 1
                print(f"{name}: {actual!r}", flush=True)
                continue
            individual = [bytes(row) for row in actual["rows"]]
            if case.get("alias"):
                if actual["full"] is not None or actual["full_error"] != "JSON stringify error: serialize() detected circular reference":
                    raise SystemExit(f"{name}: expected circular reference, observed {actual!r}")
                aliases += 1
                print(f"{name}: {actual['full_error']}; individual rows={individual!r}", flush=True)
            else:
                if actual["full_error"] is not None:
                    raise SystemExit(f"{name}: unexpected full-array error {actual!r}")
                full = bytes(actual["full"])
                if case.get("rust_error") == "text":
                    try:
                        full.decode("utf-8")
                    except UnicodeDecodeError:
                        malformed += 1
                    else:
                        raise SystemExit(f"{name}: expected malformed full array")
                    expected = bytes(case["error_bytes"]).decode("utf-8", errors="surrogateescape")
                    decoded = json.loads(full.decode("utf-8", errors="surrogateescape"))
                    if [row["pid"] for row in decoded] != [1, 2] or decoded[1]["cmdline"] != expected:
                        raise SystemExit(f"{name}: unexpected malformed array {full!r}")
                elif case.get("rust_error") == "limit":
                    decoded = json.loads(full)
                    if [row["pid"] for row in decoded] != [1, 2] or decoded[1]["cmdline"] != "x":
                        raise SystemExit(f"{name}: unexpected over-limit array {full!r}")
                    overflow += 1
                else:
                    if json.loads(full) != case["rows"]:
                        raise SystemExit(f"{name}: unexpected array {full!r}")
                    full_matches += 1
                print(f"{name}: full={full!r}", flush=True)
            if case["rows"] is not None and [json.loads(row) for row in individual] != case["rows"]:
                raise SystemExit(f"{name}: unexpected individual rows {individual!r}")
        if len(observed) != len(cases) or not all((full_matches, aliases, malformed, overflow, exceptions)):
            raise SystemExit("Expected unique cases with all observation categories")
        inventory.check_rust_inventory(rust_test_bin, root, env, "unmanaged batch", observed,
                                       test="unmanaged_batch::batch_matches_pinned_source")
        print(f"v0.9.7 unmanaged batch oracle passed: {len(cases)} cases "
              f"({full_matches} full-array matches, {aliases} shared-port circular references, "
              f"{malformed} unsupported UTF-8, {overflow} overflow refusal, "
              f"{exceptions} probe exceptions)", flush=True)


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
    pins = {
        "hemlockc": inventory.COMPILER_SHA256,
        "libhemlock_runtime.a": inventory.RUNTIME_SHA256,
        "runtime/include/hemlock_runtime.h": "d56976fb40c22ed145dc3be29f2a1ee968f0b9d470e20ca36a55b931c64225ef",
        "runtime/include/hemlock_value.h": "8e494074750582a7fc40aef0b56686e75881a79c11be6f76f53c743c79abdbff",
        "stdlib/fs.hml": "9998ee320be43b54dd9ed3ae733f85663b359fbb2e8f00d330ae78f50ebbc300",
        "stdlib/json.hml": "bcd0e5ab8a935658f03972959472c10ac1a4ce49505d4b44f543a2a1ef13809a",
        "stdlib/env.hml": "ec01f289f6fe40cd327ff0a3f0470838b955addabc994f5022daef9078c54fb5",
    }
    for relative, digest in pins.items():
        path = args.hemlockc.parent / relative
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            parser.error(f"{path} checksum differs from the pinned build")
    check_batch(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
