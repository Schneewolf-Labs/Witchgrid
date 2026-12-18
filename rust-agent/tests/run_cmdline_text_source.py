"""Compare supplied command-line bytes at the v0.9.7 port and row JSON boundaries."""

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


def check_text(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-cmdline-text-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "PATH": "/usr/bin:/bin", "LANG": "C"}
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
        fixture = (inventory.TESTS / "inventory_cmdline_text_source.hml").read_bytes()
        marker = b"// PINNED FUNCTIONS"
        if fixture.count(marker) != 1:
            raise SystemExit("Missing or ambiguous cmdline text fixture marker")
        (root / "text.hml").write_bytes(fixture.replace(marker, b"\n".join(functions)))
        subprocess.run([compiler, "text.hml", "--runtime", compiler.parent, "-o", "text"],
                       cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((inventory.TESTS / "fixtures/inventory_cmdline_text_cases.json").read_bytes())
        observed = {}
        malformed = 0
        for case in cases:
            name = case["name"]
            raw = bytes(case["bytes"])
            (root / "cmdline.bin").write_bytes(raw)
            result = subprocess.run([root / "text"], cwd=root, env=env,
                                    check=True, capture_output=True, timeout=10)
            actual = json.loads(result.stdout)
            if result.stderr or actual["cmdline"] != case["bytes"] or actual["port"] != case["port"]:
                raise SystemExit(f"Cmdline or port mismatch for {name}: {actual!r}, {result.stderr!r}")
            row = bytes(actual["row"])
            # Surrogate escape is only an oracle inspection technique: it
            # preserves invalid bytes reversibly for checking the row fields.
            cmdline = raw.decode("utf-8", errors="surrogateescape")
            expected_row = {
                "pid": 42, "process_name": "server", "vram_mb": 128, "gpu_index": 2,
                "owner_name": "fixture", "owner_uid": 1000,
                "ports": [case["port"]] if case["port"] > 0 else [], "cmdline": cmdline,
            }
            if json.loads(row.decode("utf-8", errors="surrogateescape")) != expected_row:
                raise SystemExit(f"Individual row mismatch for {name}: {row!r}")
            try:
                raw.decode("utf-8")
            except UnicodeDecodeError:
                if not case["unsupported_utf8"]:
                    raise SystemExit(f"Unexpected malformed command line for {name}")
                malformed += 1
                try:
                    row.decode("utf-8")
                except UnicodeDecodeError:
                    pass
                else:
                    raise SystemExit(f"Expected malformed UTF-8 row for {name}: {row!r}")
            else:
                if case["unsupported_utf8"]:
                    raise SystemExit(f"Unexpected valid command line for {name}")
                row.decode("utf-8")
            observed[name] = actual
            print(f"{name}: port={actual['port']}, row={row!r}", flush=True)
        if not cases or len(observed) != len(cases) or not 0 < malformed < len(cases):
            raise SystemExit("Expected unique cases with both valid and malformed bytes")
        inventory.check_rust_inventory(rust_test_bin, root, env, "cmdline text", observed,
                                       test="cmdline_text::cmdline_text_matches_pinned_source")
        print(f"v0.9.7 cmdline text oracle passed: {len(cases)} cases "
              f"({len(cases) - malformed} valid, {malformed} malformed)", flush=True)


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
    }
    for relative, digest in pins.items():
        path = args.hemlockc.parent / relative
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            parser.error(f"{path} checksum differs from the pinned build")
    check_text(args.hemlockc, args.inventory_test)


if __name__ == "__main__":
    main()
