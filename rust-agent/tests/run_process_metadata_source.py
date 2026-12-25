"""Compare private command-line files through v0.9.7 individual unmanaged rows."""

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


def check_metadata(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-metadata-", dir="/tmp") as directory:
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
        functions[0] = functions[0].replace(path, b'"cmdline.bin"')
        fixture = (inventory.TESTS / "inventory_process_metadata_source.hml").read_bytes()
        marker = b"// PINNED FUNCTIONS"
        if fixture.count(marker) != 1:
            raise SystemExit("Missing or ambiguous metadata fixture marker")
        (root / "metadata.hml").write_bytes(fixture.replace(marker, b"\n".join(functions)))
        subprocess.run([compiler, "metadata.hml", "--runtime", compiler.parent, "-o", "metadata"],
                       cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((inventory.TESTS / "fixtures/inventory_process_metadata_cases.json").read_bytes())
        observed = {}
        malformed = overflow = 0
        for index, case in enumerate(cases):
            name = case["name"]
            case_dir = root / str(index)
            case_dir.mkdir()
            sample = case_dir / "cmdline.bin"
            if case.get("directory"):
                sample.mkdir()
            elif case["input"] is not None:
                sample.write_bytes(b" " * case.get("leading_spaces", 0) + bytes(case["input"]))
            owner_sample = {key: case[key] for key in ("ports", "owner")}
            result = subprocess.run(
                [root / "metadata"], cwd=case_dir, check=True, capture_output=True, timeout=10,
                env={**env, "ORACLE_SAMPLE": json.dumps(owner_sample, ensure_ascii=False)},
            )
            actual = json.loads(result.stdout)
            if result.stderr or actual["cmdline"] != case["cmdline"]:
                raise SystemExit(f"Command line mismatch for {name}: {actual!r}, {result.stderr!r}")
            row = bytes(actual["row"])
            cmdline = bytes(actual["cmdline"])
            # Surrogate escape preserves malformed bytes only for inspecting
            # the source row. Rust must explicitly reject these command lines.
            expected_row = {
                "pid": 42, "process_name": "server", "vram_mb": 128, "gpu_index": 2,
                "owner_name": case["expected_owner_name"], "owner_uid": case["expected_owner_uid"],
                "ports": case["expected_ports"],
                "cmdline": cmdline.decode("utf-8", errors="surrogateescape"),
            }
            if json.loads(row.decode("utf-8", errors="surrogateescape")) != expected_row:
                raise SystemExit(f"Individual row mismatch for {name}: {row!r}")
            try:
                cmdline.decode("utf-8")
            except UnicodeDecodeError:
                if not case.get("unsupported_utf8"):
                    raise SystemExit(f"Unexpected malformed command line for {name}")
                malformed += 1
                try:
                    row.decode("utf-8")
                except UnicodeDecodeError:
                    pass
                else:
                    raise SystemExit(f"Expected malformed UTF-8 row for {name}: {row!r}")
            else:
                if case.get("unsupported_utf8"):
                    raise SystemExit(f"Unexpected valid command line for {name}")
                row.decode("utf-8")
            if case.get("overflow"):
                overflow += 1
            observed[name] = actual
            print(f"{name}: row={row!r}", flush=True)
        if not cases or len(observed) != len(cases) or not malformed or not overflow:
            raise SystemExit("Expected unique cases including malformed and overflow inputs")
        inventory.check_rust_inventory(rust_test_bin, root, env, "process metadata", observed,
                                       test="process_metadata::metadata_files_match_pinned_source")
        print(f"v0.9.7 process metadata oracle passed: {len(cases)} file cases "
              f"({len(cases) - malformed - overflow} matching rows, "
              f"{malformed} unsupported UTF-8, {overflow} overflow refusal)", flush=True)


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
    check_metadata(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
