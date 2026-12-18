"""Compare fixture-only acquisition with the pinned v0.9.7 unmanaged probe."""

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


def prepare_case(root, case, proc_root):
    script = (inventory.TESTS / "fixtures/inventory_acquisition_command.sh").read_bytes()

    def fake(name):
        path = root / name
        path.write_bytes(script)
        path.chmod(0o700)

    def output(name, result):
        (root / f"{name}.stdout").write_text(result["output"], encoding="utf-8")
        (root / f"{name}.status").write_text(f"{result['exit_code']}\n")

    for name, result in (("nvidia-smi", case["query"]), ("ss", case["ss"])):
        if result is not None:
            fake(name)
            output(name, result)
    if not case.get("missing_stat"):
        fake("stat")
    if "vanish_after_owner" in case:
        trigger, target = case["vanish_after_owner"]
        (root / f"vanish-after-owner-{int(trigger)}").write_text(f"{int(target)}\n")
    for pid, meta in case["metadata"].items():
        if proc_root:
            if str(int(pid)) != pid:
                raise SystemExit(f"Expected a decimal PID directory, got {pid!r}")
            path = root / "private proc" / pid / "cmdline"
            path.parent.mkdir(parents=True)
        else:
            path = root / f"cmdline-{pid}"
        if meta.get("directory"):
            path.mkdir()
        elif meta["input"] is not None:
            path.write_bytes(b" " * meta.get("leading_spaces", 0) + bytes(meta["input"]))
        if meta["owner"] is not None:
            output(f"owner-{pid}", meta["owner"])


def expected_commands(case):
    commands = []
    query = case["query"]
    if case["gpus"] and query is not None:
        commands += ["nvidia-smi", "--query-compute-apps=pid,process_name,used_memory,gpu_uuid",
                     "--format=csv,noheader,nounits"]
        if query["exit_code"] == 0 and query["output"] and case["ss"] is not None:
            commands += ["ss", "-Hltnp"]
    for pid in case["source_owners"]:
        commands += ["stat", "-c", "%U %u", f"/proc/{pid}"]
    return commands


def check_acquisition(compiler, rust_test_bin, proc_root):
    with tempfile.TemporaryDirectory(prefix="witchgrid-acquisition-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        hardware = inventory.pinned_source("agent/hardware.hml", env)
        functions = []
        for first, last, digest in (
            (335, 397, "756854d89c9cf991acf6f36ff3896c2c8b3c59cabd2d0aced9c746aec4204153"),
            (402, 422, "6834edcc02e0c22949007240ae2593cce1527056b606bbc6a4b485cf23281434"),
            (424, 458, "a379c889525ed7b9e544e1c9c7c7b8c4a532b63624d9e0387e9d15135b09b624"),
            (497, 579, "ee4288092c1550c8ea6ddb1c20ef87c47787e238da054838251758bd1295c66b"),
        ):
            function = b"".join(hardware.splitlines(keepends=True)[first - 1:last])
            if hashlib.sha256(function).hexdigest() != digest:
                raise SystemExit(f"Unexpected hardware slice at lines {first}-{last}")
            functions.append(function)
        path = b'"/proc/" + pid + "/cmdline"'
        if functions[1].count(path) != 1:
            raise SystemExit("Missing or ambiguous cmdline path expression")
        # Keep Hemlock's PID conversion and suffix intact for the synthetic tree.
        replacement = path.replace(b'"/proc/"', b'"private proc/"') if proc_root else b'"cmdline-" + pid'
        functions[1] = functions[1].replace(path, replacement)
        fixture = (inventory.TESTS / "inventory_acquisition_source.hml").read_bytes()
        marker = b"// PINNED FUNCTIONS"
        if fixture.count(marker) != 1:
            raise SystemExit("Missing or ambiguous acquisition fixture marker")
        (root / "acquisition.hml").write_bytes(fixture.replace(marker, b"\n".join(functions)))
        subprocess.run([compiler, "acquisition.hml", "--runtime", compiler.parent,
                        "-o", "acquisition"], cwd=root, env=env, check=True, timeout=60)

        cases = json.loads((inventory.TESTS / "fixtures/inventory_acquisition_cases.json").read_bytes())
        if proc_root:
            extra = inventory.TESTS / "fixtures/inventory_proc_root_cases.json"
            cases.extend(json.loads(extra.read_bytes()))
        observed = {}
        matches = aliases = refusals = exceptions = 0
        for index, case in enumerate(cases):
            name = case["name"]
            case_dir = root / str(index)
            case_dir.mkdir(mode=0o700)
            prepare_case(case_dir, case, proc_root)
            sample = {key: case[key] for key in ("gpus", "known_pids")}
            result = subprocess.run(
                [root / "acquisition"], cwd=case_dir, check=True, capture_output=True,
                timeout=10, env={**env, "PATH": str(case_dir),
                                 "ORACLE_SAMPLE": json.dumps(sample, ensure_ascii=False)},
            )
            actual = json.loads(result.stdout)
            if result.stderr:
                raise SystemExit(f"{name}: unexpected stderr {result.stderr!r}")
            log = case_dir / "commands"
            commands = log.read_text().splitlines() if log.exists() else []
            if commands != expected_commands(case):
                raise SystemExit(f"{name}: unexpected commands {commands!r}")
            if "vanish_after_owner" in case:
                _, target = case["vanish_after_owner"]
                original = case_dir / "private proc" / str(target)
                moved = case_dir / "vanished" / "cmdline"
                if original.exists() or moved.read_bytes() != bytes(case["metadata"][str(target)]["input"]):
                    raise SystemExit(f"{name}: PID directory did not disappear as expected")
            observed[name] = actual
            if "source_error" in case:
                if actual != {"probe_error": case["source_error"]}:
                    raise SystemExit(f"{name}: unexpected exception {actual!r}")
                exceptions += 1
            elif case.get("alias"):
                if actual["full"] is not None or actual["full_error"] != "JSON stringify error: serialize() detected circular reference":
                    raise SystemExit(f"{name}: unexpected serialization {actual!r}")
                aliases += 1
            else:
                if actual["full_error"] is not None:
                    raise SystemExit(f"{name}: unexpected full-array error {actual!r}")
                full = bytes(actual["full"])
                if case.get("rust_error") == "text":
                    decoded = json.loads(full.decode("utf-8", errors="surrogateescape"))
                    if decoded[1]["cmdline"].encode("utf-8", errors="surrogateescape") != bytes(case["error_bytes"]):
                        raise SystemExit(f"{name}: unexpected malformed cmdline {full!r}")
                    try:
                        full.decode("utf-8")
                    except UnicodeDecodeError:
                        refusals += 1
                    else:
                        raise SystemExit(f"{name}: expected invalid UTF-8")
                elif case.get("rust_error") == "limit":
                    if json.loads(full)[1]["cmdline"] != "x":
                        raise SystemExit(f"{name}: unexpected over-limit array {full!r}")
                    refusals += 1
                else:
                    if json.loads(full) != case["rows"]:
                        raise SystemExit(f"{name}: unexpected full array {full!r}")
                    matches += 1
            if case["rows"] is not None:
                individual = [json.loads(bytes(row)) for row in actual["rows"]]
                if individual != case["rows"]:
                    raise SystemExit(f"{name}: unexpected rows {individual!r}")
            print(f"{name}: source commands={commands!r}; observation={actual!r}", flush=True)
        expected = (10, 2, 2, 4) if proc_root else (8, 2, 2, 4)
        if len(observed) != len(cases) or (matches, aliases, refusals, exceptions) != expected:
            raise SystemExit("Unexpected acquisition case counts")
        env["PATH"] = str(root / "empty")
        mode = "proc_root" if proc_root else "acquisition"
        inventory.check_rust_inventory(rust_test_bin, root, env, mode, observed,
                                       test=f"acquisition::{mode}_matches_pinned_source")
        print(f"v0.9.7 {mode} oracle passed: {len(cases)} cases "
              f"({matches} full-array matches, {aliases} shared-port circular references, "
              f"{refusals} deliberate Rust refusals, {exceptions} probe exceptions)", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hemlockc", type=Path)
    parser.add_argument("inventory_test", type=Path)
    parser.add_argument("--proc-root", action="store_true",
                        help="Read selected PID directories in a private synthetic procfs tree")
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
        "stdlib/process.hml": "01ec1f82e8b6c8d08eb95b6839128938e3155df2b818b92fa38f1a05011ff47e",
    }
    for relative, digest in pins.items():
        path = args.hemlockc.parent / relative
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            parser.error(f"{path} checksum differs from the pinned build")
    check_acquisition(args.hemlockc, args.inventory_test, args.proc_root)


if __name__ == "__main__":
    main()
