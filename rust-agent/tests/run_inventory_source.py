"""Offline regression against v0.9.7 hardware.hml with the pinned Hemlock build."""

import argparse
import hashlib
import json
import shutil
import subprocess
import tempfile
from pathlib import Path

TESTS = Path(__file__).resolve().parent
REVISION = "bf54c615694463ba42e10b794ae2649388003ecb"
COMPILER_SHA256 = "68123ac01687d14e2bae20123c1d3f4f24269b1b7c59ff446a6d5d055deef884"


def run_oracle(compiler, corpus):
    with tempfile.TemporaryDirectory(prefix="witchgrid-inventory-", dir="/tmp") as directory:
        scratch = Path(directory)
        for name in ("home", "tmp", "bin", "models", "scan with space", "failed", "header-only"):
            (scratch / name).mkdir()
        env = {
            "HOME": str(scratch / "home"),
            "TMPDIR": str(scratch / "tmp"),
            "PATH": "/usr/bin:/bin",
            "LANG": "C",
        }
        source = subprocess.check_output(
            ["git", "show", f"{REVISION}:agent/hardware.hml"], cwd=TESTS, env=env
        )
        (scratch / "hardware.hml").write_bytes(source)
        shutil.copyfile(TESTS / "inventory_source.hml", scratch / "inventory_source.hml")
        (scratch / "cases.json").write_text(json.dumps(corpus), encoding="utf-8")

        nominal = (TESTS / "fixtures/inventory_df.txt").read_bytes()
        for name in ("models", "scan with space", "failed"):
            (scratch / name / "df.txt").write_bytes(nominal)
        (scratch / "header-only/df.txt").write_bytes(nominal.splitlines(keepends=True)[0])
        for case in corpus["cases"]:
            path = scratch / case["name"]
            path.mkdir()
            (path / "df.txt").write_text(case["stdout"], encoding="utf-8")

        df = scratch / "bin/df"
        df.write_text(
            """#!/bin/sh
[ "$#" -eq 2 ] && [ "$1" = -B1 ] || exit 64
# The nominal output makes the source's missing-path check observable.
if [ "$2" = missing ]; then
    exec /bin/cat models/df.txt
fi
/bin/cat -- "$2/df.txt" || exit 65
[ "$2" != failed ]
""",
            encoding="utf-8",
        )
        df.chmod(0o700)
        subprocess.run(
            [compiler, "inventory_source.hml", "-o", "inventory-source"],
            cwd=scratch, env=env, check=True,
        )
        env["PATH"] = str(scratch / "bin")
        return json.loads(subprocess.check_output(["./inventory-source"], cwd=scratch, env=env))


def expected_case(case):
    if "source_error" in case:
        return {"error": case["source_error"]}
    mib = case["mib"]
    if mib is None:
        return {"disks": []}
    total, free = mib
    return {"disks": [
        {"path": case["name"], "role": "canonical", "total_mb": total, "free_mb": free}
    ]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hemlockc", type=Path, help="absolute path to the pinned compiler")
    compiler = parser.parse_args().hemlockc
    if not compiler.is_absolute() or not compiler.is_file():
        parser.error("hemlockc must be an absolute path to an existing file")
    if hashlib.sha256(compiler.read_bytes()).hexdigest() != COMPILER_SHA256:
        parser.error("hemlockc checksum differs from the pinned build")

    corpus = json.loads((TESTS / "fixtures/inventory_disk_cases.json").read_bytes())
    actual = run_oracle(compiler, corpus)
    expected = {
        "ordered": corpus["ordered"],
        "cases": {case["name"]: expected_case(case) for case in corpus["cases"]},
    }
    if actual != expected:
        raise SystemExit(
            f"Inventory oracle mismatch\nExpected {json.dumps(expected, sort_keys=True)}"
            f"\nObserved {json.dumps(actual, sort_keys=True)}"
        )
    print(f"v0.9.7 source oracle passed: ordered batch and {len(expected['cases'])} disk cases")


if __name__ == "__main__":
    main()
