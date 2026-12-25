"""Compare the macOS probe parsers with the pinned v0.9.7 Hemlock source.

Feeds the same injected command results (ps, system_profiler, df,
nvidia-smi, rocm-smi) and host spellings (platform()/arch()) to the
unmodified, checksum-pinned v0.9.7 functions compiled with the pinned
Hemlock 2.16.0 compiler, and to the Rust parsers (tests/macos_source.rs),
then compares the outputs. Runs on Linux x86-64; no Mac host is needed
because both sides are pure functions of the injected text.

Usage: run_macos_source.py HEMLOCKC MACOS_SOURCE_TEST_BIN [--record]
"""

import argparse
import hashlib
import json
import platform
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_inventory_source as inventory  # noqa: E402  (pins and helpers)

TESTS = inventory.TESTS
CASES = TESTS / "fixtures/macos_source_cases.json"
SOURCE_SHA256 = {
    "agent/services.hml": "0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249",
    "agent/hardware.hml": "0dc021a8c74e4880b54f5410fe066ca7100aa0807567a8738191c5af28092b7e",
    "agent/llama_cpp.hml": "6d738be5d8edc66889e537b8f458fdd10ca622dd89dbe28bc8eed74fc5126d1f",
    "agent/sd_cpp.hml": "21b7bc52f50116eda10bbdd90f1dfbceea93ce07089e46b21db395645e2a6b0b",
    "agent/whisper_cpp.hml": "e966a943513c0f99b24d96156e8b71dac9b439b022173d27751a719dbbe42442",
    "agent/piper_cpp.hml": "a6313818300129d31625a994f881c5fbb48379a187814a55dea74e07edc3370b",
    "agent/engine_common.hml": "a0ec33d90729445f85f2f0baa44cf2d74f64d0124fd87ec1d07447082e9a7acf",
}
END = b"\n}\n"
# (start anchor, end anchor, slice SHA-256)
SLICES = {
    "agent/services.hml": [
        (b"fn host_has_proc(): bool {", END, "4dba60766c7aa563ea64df429697674d5fa23230cfd6b42968a1eb742efd3675"),
        (b"fn proc_runs_binary(pid: i32, binary: string): bool {", END, "4ec1e2bc2190e8d41dae898f0076e633368c2256bde01f71b8fe6ce4cb23f769"),
        (b"fn is_our_uid(pid: i32, our_uid: i32): bool {", END, "7ee9ab2c4776cf5cc04b5d989e4dcc729e7c21e560b2458031595ebc04b11442"),
        (b"fn read_arg_after(pid: i32, name: string) {", END, "ff379ebc70029a4a28d570ad78982d6921c64c332d339819ab8a5084915df809"),
        (b"fn process_alive(pid: i32): bool {", END, "67e7abc347bc5172804617766a3f3cc99883532aa6aa4240954e4d44144fdb10"),
    ],
    "agent/hardware.hml": [
        (b"let APPLE_METAL_RAM_FRACTION: f64 = 0.66;", b";", "3c587beddb9e259d9250a407c27dd330ed54c115c629da85f464b6ae2019a232"),
        (b"fn probe_gpus_nvidia(): array {", END, "1c4f111a384d3d55c2d25dc7d118762687e71a15bfbec7659c3df985669985bf"),
        (b"fn probe_gpus_amd(start_index: i32): array {", END, "fc8eb0daee234891c24a1e537987ad4270077423637d280e41009ff5c5b37f1b"),
        (b"fn probe_gpus_metal(ram_total_mb: i32, ram_free_mb: i32): array {", END, "838261b690f8a2cade09f06e057cbbc10f05d04261fe4f70c14e358763989916"),
        (b"fn probe_gpus(ram_total_mb: i32, ram_free_mb: i32): array {", END, "614916947103f20aa611c87d256086dad93f8fb288c22669f57ebf8c206f13eb"),
        (b"fn probe_disk(path: string, role: string) {", END, "17b00bb94f94510fa8c4ba6c0d58efd7316812ab31919d55d5c04c6cc63600a4"),
    ],
    "agent/llama_cpp.hml": [
        (b"export fn detect_flavor(role: string): string {", END, "8663256a875f46a3e03941be20e3d8acc5d6a32335111df7709d6f64923006f1"),
        (b"fn cmake_flags_for(backend: string, transfer_id: string, db): array {", END, "d2cfaa4246c0c214e0e31e0fd9ebe3a23ee785eecf0b92805bf96f8123e672df"),
    ],
    "agent/sd_cpp.hml": [
        (b"export fn detect_flavor(role: string): string {", END, "16f0282b54236a9b84d5c1220a132b6bba0639f05affe88ac1c34a24eb07e08d"),
        (b"fn asset_matches(name: string, flavor: string): bool {", END, "11b7f0f4aa881a46aa57563291c1668525eeb661289898154e8664f190d69bc9"),
        (b"fn cmake_flags_for(backend: string, transfer_id: string, db): array {", END, "73ab197e18440cd1a26c95b66f2a428ffad6fcd9a6b965bd6e9c0bde437a827b"),
    ],
    "agent/whisper_cpp.hml": [
        (b"export fn detect_flavor(role: string): string {", END, "c11988aa61d11fc0659a0b1e199419cd12d4205a4a144c002c742d4f21a52539"),
        (b"fn cmake_flags_for(backend: string, transfer_id: string, db): array {", END, "5fe841688e0a0c8c96a5f733b96f0a099599b23f3685b1e921caf3f670394a2c"),
    ],
    "agent/piper_cpp.hml": [
        (b"export fn detect_flavor(role: string): string {", END, "314cfc6cbd2698a4615647feb8ec9112529acfd11ad3b6a6de2919660e861a58"),
    ],
    "agent/engine_common.hml": [
        (b"export fn pick_backend(flavor: string): string {", END, "0f96d5167a05bca0b4024ee007951019f3397763c29901079aa43f72eced77c3"),
    ],
}

DETECT = '\tif (query.op == "detect") { return detect_flavor(query.role); }\n'
CMAKE = '\tif (query.op == "cmake") { return cmake_flags_for(query.backend, "fixture", null); }\n'
# binary -> (source file, prelude, dispatch body)
BINARIES = {
    # No procfs: a fake exists() answers false. host_has_proc is the only
    # exists() call in these slices (checked below), so the ps branch runs.
    "services": ("agent/services.hml",
                 'import { open } from "@stdlib/fs";\nfn exists(path) { return false; }\n',
                 '\tif (query.op == "proc_runs_binary") { return proc_runs_binary(query.pid, query.arg); }\n'
                 '\tif (query.op == "is_our_uid") { return is_our_uid(query.pid, query.uid); }\n'
                 '\tif (query.op == "read_arg_after") { return read_arg_after(query.pid, query.arg); }\n'
                 '\tif (query.op == "process_alive") { return process_alive(query.pid); }\n'),
    "hardware": ("agent/hardware.hml",
                 'import { exists } from "@stdlib/fs";\n',
                 '\tif (query.op == "probe_gpus_metal") { return probe_gpus_metal(query.total, query.free); }\n'
                 '\tif (query.op == "probe_disk") { return probe_disk(query.path, "canonical"); }\n'
                 '\tif (query.op == "probe_gpus") {\n'
                 '\t\tlet nv = probe_gpus_nvidia();\n'
                 '\t\tlet amd = probe_gpus_amd(nv.length);\n'
                 '\t\tcalls = [];\n'
                 '\t\tlet gpus = probe_gpus(query.total, query.free);\n'
                 '\t\treturn { nvidia: nv, amd: amd, gpus: gpus };\n'
                 '\t}\n'),
    "llama": ("agent/llama_cpp.hml", "", DETECT + CMAKE),
    "sd": ("agent/sd_cpp.hml", "",
           DETECT + CMAKE + '\tif (query.op == "asset") { return asset_matches(query.name, query.flavor); }\n'),
    "whisper": ("agent/whisper_cpp.hml", "", DETECT + CMAKE),
    "piper": ("agent/piper_cpp.hml", "", DETECT),
    "common": ("agent/engine_common.hml", 'import { exists } from "@stdlib/fs";\n',
               '\tif (query.op == "pick") { return pick_backend(query.flavor); }\n'),
}


def pinned(path, env):
    source = subprocess.check_output(
        ["git", "show", f"{inventory.REVISION}:{path}"], cwd=TESTS, env=env, timeout=10)
    if hashlib.sha256(source).hexdigest() != SOURCE_SHA256[path]:
        raise SystemExit(f"{path} checksum differs from the pinned source")
    return source


def build(compiler, root, env):
    template = (TESTS / "macos_pinned_source.hml").read_bytes()
    main = (TESTS / "macos_source.hml").read_bytes()
    for marker in (b"// PRELUDE", b"// PINNED FUNCTIONS", b"// OBSERVE"):
        if template.count(marker) != 1:
            raise SystemExit(f"Missing or ambiguous template marker {marker!r}")
    binaries = {}
    for name, (path, prelude, observe) in BINARIES.items():
        source = pinned(path, env)
        slices = []
        for start, end, digest in SLICES[path]:
            piece = inventory.source_slice(source, start, end)
            if hashlib.sha256(piece).hexdigest() != digest:
                raise SystemExit(f"Unexpected slice {start!r} of {path}")
            slices.append(piece)
        body = b"\n".join(slices)
        if name == "services" and body.count(b"exists(") != 1:
            raise SystemExit("services slices must call exists() only in host_has_proc")
        module = (template.replace(b"// PRELUDE", prelude.encode())
                  .replace(b"// PINNED FUNCTIONS", body)
                  .replace(b"// OBSERVE", observe.encode()))
        directory = root / name
        directory.mkdir()
        (directory / "pinned.hml").write_bytes(module)
        (directory / "main.hml").write_bytes(main)
        subprocess.run([compiler, "main.hml", "--runtime", compiler.parent, "-o", "main"],
                       cwd=directory, env=env, check=True, timeout=120)
        (directory / "models").mkdir()  # an existing path for probe_disk
        binaries[name] = directory
    return binaries


def observe(binaries, env, case):
    directory = binaries[case["binary"]]
    result = subprocess.run(
        [directory / "main"], cwd=directory, check=True, capture_output=True, timeout=20,
        env={**env, "ORACLE_QUERY": json.dumps(case["query"], ensure_ascii=False)})
    if result.stderr:
        raise SystemExit(f"{case['name']}: unexpected stderr {result.stderr!r}")
    return json.loads(result.stdout)


def check_source_decisions(observed):
    """Assert the v0.9.7 side of each Decided deviation (Rust side: macos_source.rs)."""
    for name, value in observed.items():
        case = value["case"]
        query, result = case["query"], value["observed"]["result"]
        if case["binary"] in ("llama", "sd", "whisper", "piper") and query["op"] == "detect" \
                and query["platform"] == "macos" and query["arch"] == "arm64":
            if result != {"value": None}:
                raise SystemExit(f"{name}: v0.9.7 was expected to answer null for Hemlock's 'macos'")
        if case["binary"] == "hardware" and query["op"] == "probe_disk" and value["observed"]["calls"]:
            if value["observed"]["calls"] != [["df", "-B1", query["path"]]]:
                raise SystemExit(f"{name}: unexpected v0.9.7 df argv")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hemlockc", type=Path)
    parser.add_argument("rust_test", type=Path, help="Cargo's tests/macos_source.rs executable")
    parser.add_argument("--record", action="store_true", help="rewrite the recorded source results")
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error("the pinned runtime requires Linux x86-64")
    for path in (args.hemlockc, args.rust_test):
        if not path.is_absolute() or not path.is_file():
            parser.error(f"expected an absolute path to an existing file: {path}")
    runtime = args.hemlockc.parent / "libhemlock_runtime.a"
    for path, digest in ((args.hemlockc, inventory.COMPILER_SHA256),
                         (runtime, inventory.RUNTIME_SHA256)):
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            parser.error(f"{path} checksum differs from the pinned build")

    cases = json.loads(CASES.read_bytes())
    names = [case["name"] for case in cases]
    if not cases or len(set(names)) != len(names):
        raise SystemExit("Expected a nonempty case corpus with unique names")
    with tempfile.TemporaryDirectory(prefix="witchgrid-macos-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "PATH": "/usr/bin:/bin", "LANG": "C"}
        binaries = build(args.hemlockc, root, env)
        env["PATH"] = str(root / "empty")  # nothing real can be executed
        observed = {}
        for case in cases:
            actual = observe(binaries, env, case)
            if args.record:
                case["source"] = actual
            elif json.dumps(actual, sort_keys=True) != json.dumps(case.get("source"), sort_keys=True):
                raise SystemExit(f"{case['name']}: v0.9.7 differs from the recorded result\n"
                                 f"recorded {case.get('source')!r}\nobserved {actual!r}")
            observed[case["name"]] = {"case": {k: case[k] for k in ("binary", "query")},
                                      "observed": actual}
        if args.record:
            CASES.write_text(json.dumps(cases, indent=1, ensure_ascii=False) + "\n")
        check_source_decisions(observed)
        by_binary = {}
        for case in cases:
            by_binary[case["binary"]] = by_binary.get(case["binary"], 0) + 1
        print(f"v0.9.7 extracted/injected macOS oracle passed: {len(cases)} cases "
              f"({', '.join(f'{k} {v}' for k, v in sorted(by_binary.items()))})", flush=True)
        test = "macos_parsers_match_pinned_source"
        result = subprocess.run([args.rust_test, "--ignored", "--exact", test],
                                cwd=root, env=env, input=json.dumps(observed),
                                text=True, capture_output=True, timeout=60)
        if result.returncode or f"test {test} ... ok" not in result.stdout:
            raise SystemExit(f"Rust differential exit {result.returncode}\n{result.stdout}{result.stderr}")
        print(result.stdout, end="")
        print(f"Rust macOS parsers equal v0.9.7 on {len(cases)} cases (decided deviations asserted)")


if __name__ == "__main__":
    main()
