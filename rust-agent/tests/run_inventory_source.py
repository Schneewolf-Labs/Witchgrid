"""Offline inventory and registration source regressions for v0.9.7 on Linux x86-64."""

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

TESTS = Path(__file__).resolve().parent
REVISION = "bf54c615694463ba42e10b794ae2649388003ecb"
# Hemlock v2.16.0, the release that built the v0.9.7 binaries.
HEMLOCK_COMMIT = "c139c6c186002dbcd40616a5e24e729c6679e30c"
# The pinned local build of HEMLOCK_COMMIT (every run_*_source.py checks
# hemlockc and libhemlock_runtime.a against these).
COMPILER_SHA256 = "68123ac01687d14e2bae20123c1d3f4f24269b1b7c59ff446a6d5d055deef884"
RUNTIME_SHA256 = "b7797f9e60c88891aface160c3a492007b1f7fda9aa990e55c586ee3e305d929"
# Both binaries embed absolute build paths, so building the same commit in
# another directory gives other digests. `scripts/ci-oracle.sh
# source_regressions` (CI) builds HEMLOCK_COMMIT itself from a clean,
# git-verified checkout and passes its own build's digests here as
# "<commit>:<hemlockc sha256>:<libhemlock_runtime.a sha256>". The scripts'
# header and stdlib source pins apply unchanged either way.
SOURCE_BUILD = os.environ.get("WITCHGRID_HEMLOCK_SOURCE_BUILD")
if SOURCE_BUILD is not None:
    _build = re.fullmatch(r"([0-9a-f]{40}):([0-9a-f]{64}):([0-9a-f]{64})", SOURCE_BUILD)
    if _build is None or _build[1] != HEMLOCK_COMMIT:
        raise SystemExit(f"WITCHGRID_HEMLOCK_SOURCE_BUILD must name a build of Hemlock {HEMLOCK_COMMIT}")
    COMPILER_SHA256, RUNTIME_SHA256 = _build[2], _build[3]
SOURCE_SHA256 = {
    "agent/hardware.hml": "0dc021a8c74e4880b54f5410fe066ca7100aa0807567a8738191c5af28092b7e",
    "agent/agent.hml": "9829bfc70762d80028c7058e40f23cec16def12938eb68578b05b8a6de858410",
    "agent/services.hml": "0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249",
    "agent/fingerprint.hml": "89c8bbda37a05047e185f505670966c9315c93768c20c0320d74c0d0c1f58ef6",
    "version.hml": "d5d129543072a61af59f479860633dc0ce36aa2aba2cc86984eff888f3bfe200",
}


def pinned_source(path, env):
    source = subprocess.check_output(
        ["git", "show", f"{REVISION}:{path}"], cwd=TESTS, env=env, timeout=10
    )
    if hashlib.sha256(source).hexdigest() != SOURCE_SHA256[path]:
        raise SystemExit(f"{path} checksum differs from the pinned source")
    return source


def source_slice(source, start, end):
    """Extract one exact slice delimited by anchors in the checksum-pinned text."""
    if source.count(start) != 1:
        raise SystemExit(f"Ambiguous or missing source anchor: {start!r}")
    offset = source.index(start)
    return source[offset:source.index(end, offset) + len(end)]


def check_inputs(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-inputs-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "bin"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "PATH": "/usr/bin:/bin", "LANG": "C"}
        agent = pinned_source("agent/agent.hml", env).decode()
        services = pinned_source("agent/services.hml", env).decode()
        functions = [source_slice(agent, f"fn {name}(", "\n}") for name in (
            "env_or", "default_canonical_dir", "split_paths", "live_put", "live_get")]
        functions += [source_slice(services, f"export fn {name}(", "\n}") for name in (
            "init_agent_settings_schema", "agent_setting_get", "agent_setting_set")]
        slices = {
            "SETTINGS FUNCTIONS": "\n\n".join(functions),
            "MODEL CONFIG": source_slice(agent, "let canonical_dir = env_or(",
                                         'split_paths(env_or("WITCHGRID_MODEL_DIRS_EXTRA", ""));'),
            "BOOT PROBE": source_slice(agent, "let hw = probe(canonical_dir, extra_dirs);", "\n"),
            "PUBLISH SCAN DIRS": source_slice(agent, "let scan_dirs_ref = { extra: extra_dirs };",
                                              'live_put(db, "scan_dirs", scan_dirs_ref.extra);'),
            "HEARTBEAT PROBE": source_slice(agent, "let hw = probe(canonical_dir, live_get(", "\n"),
        }
        fixture = (TESTS / "inventory_inputs_source.hml").read_text(encoding="utf-8")
        for marker, code in slices.items():
            if fixture.count("// " + marker) != 1:
                raise SystemExit(f"Missing or ambiguous input fixture marker: {marker}")
            fixture = fixture.replace("// " + marker, code)
        (root / "inputs.hml").write_text(fixture, encoding="utf-8")
        subprocess.run([compiler, "inputs.hml", "--runtime", compiler.parent, "-o", "inputs"],
                       cwd=root, env=env, check=True, timeout=60)

        default = str(root / "home/.witchgrid/models")
        saved = [str(root / "stored:one"), str(root / "stored two")]
        edited = [saved[1], saved[0], saved[1]]
        extras = {"WITCHGRID_MODEL_DIR": " models ",
                  "WITCHGRID_MODEL_DIRS_EXTRA": ":\tfirst :  : second dir\r\n:first::\u00a0edge:"}
        paths = ["first", "second dir", "first", "\u00a0edge"]
        cases = [
            ({}, default, [], []),
            ({"WITCHGRID_MODEL_DIR": "", "WITCHGRID_MODEL_DIRS_EXTRA": "",
              "ORACLE_SAVED": ""}, default, [], []),
            (extras, " models ", paths, paths),
            ({**extras, "ORACLE_SAVED": json.dumps(saved)}, " models ", paths, saved),
            ({**extras, "ORACLE_SAVED": "[]"}, " models ", paths, []),
            ({**extras, "ORACLE_SAVED": "["}, " models ", paths, paths),
        ]
        # Repopulate before every clear or fallback to expose a stale last-good list.
        updates = [raw for value in ("[]", "", "[", None) for raw in (json.dumps(edited), value)]
        env.update(PATH=str(root / "bin"), ORACLE_UPDATES=json.dumps(updates))
        for settings, canonical, boot, initial in cases:
            case_env = {**env, **settings}
            result = subprocess.run([root / "inputs"], cwd=root, env=case_env, text=True,
                                    check=True, capture_output=True, timeout=10)
            observed = [json.loads(line.removeprefix("INPUT ")) for line in result.stdout.splitlines()
                        if line.startswith("INPUT ")]
            expected = [{"canonical": canonical, "scan_dirs": dirs}
                        for dirs in [boot, initial] + [edited, []] * 4]
            bad_saved = int(settings.get("ORACLE_SAVED") == "[")
            if (observed != expected or result.stderr.count("bad live:scan_dirs state:") != 1
                    or result.stderr.count("bad scan_dirs_extra override:") != bad_saved):
                raise SystemExit(f"Input mismatch for {settings}: {observed!r} != {expected!r}\n"
                                 f"{result.stderr}")
            check_rust_inventory(rust_test_bin, root, case_env, "inputs", observed,
                                 test="inventory::linux::config::tests::inputs_match_pinned_source")
        print(f"v0.9.7 input oracle passed: {len(cases)} boot and live settings sequences")


def check_compute_apps(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-compute-apps-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "bin", "empty"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "PATH": "/usr/bin:/bin", "LANG": "C"}
        (root / "hardware.hml").write_bytes(pinned_source("agent/hardware.hml", env))
        shutil.copyfile(TESTS / "inventory_compute_apps_source.hml", root / "compute.hml")
        subprocess.run([compiler, "compute.hml", "--runtime", compiler.parent, "-o", "compute"],
                       cwd=root, env=env, check=True, timeout=60)

        fake = root / "bin/nvidia-smi"
        fake.write_text(
            """#!/bin/sh
printf '%s\\n' "$#" "$@" >> invoked
printf '%s' "$ORACLE_STDOUT"
exit "$ORACLE_STATUS"
""", encoding="utf-8",
        )
        fake.chmod(0o700)
        invoked = root / "invoked"
        query = b"2\n--query-compute-apps=pid,used_memory,gpu_uuid\n--format=csv,noheader,nounits\n"
        cases = json.loads((TESTS / "fixtures/inventory_compute_apps_cases.json").read_bytes())
        observed = {}
        for case in cases:
            name = case["name"]
            status = case["exit_code"]
            invoked.unlink(missing_ok=True)
            path = root / ("empty" if status is None else "bin")
            result = subprocess.run(
                [root / "compute"], cwd=root, check=True, capture_output=True, timeout=10,
                env={**env, "PATH": str(path), "ORACLE_GPUS": json.dumps(case["gpus"]),
                     "ORACLE_STDOUT": case["stdout"], "ORACLE_STATUS": str(status)},
            )
            actual = json.loads(result.stdout)
            calls = invoked.read_bytes() if invoked.exists() else b""
            expected_calls = query if status is not None and case["gpus"] else b""
            if (result.stderr or calls != expected_calls
                    or json.dumps(actual, sort_keys=True) != json.dumps(case["source"], sort_keys=True)):
                raise SystemExit(
                    f"Compute-app oracle mismatch for {name}\nExpected {case['source']!r}, "
                    f"calls {expected_calls!r}\nObserved {actual!r}, calls {calls!r}, "
                    f"stderr {result.stderr!r}"
                )
            observed[name] = actual
        if not cases or len(observed) != len(cases):
            raise SystemExit("Expected a nonempty compute-app corpus with unique case names")
        print(f"v0.9.7 source oracle passed: {len(cases)} compute-app cases", flush=True)
        check_rust_inventory(rust_test_bin, root, {**env, "PATH": str(root / "empty")},
                             "compute_apps", observed)


def check_ports(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-ports-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "PATH": "/usr/bin:/bin", "LANG": "C"}
        hardware = pinned_source("agent/hardware.hml", env)
        probe = b"".join(hardware.splitlines(keepends=True)[334:397])
        if hashlib.sha256(probe).hexdigest() != "756854d89c9cf991acf6f36ff3896c2c8b3c59cabd2d0aced9c746aec4204153":
            raise SystemExit("Unexpected listening_ports_by_pid slice at lines 335–397")
        fixture = (TESTS / "inventory_ports_source.hml").read_bytes()
        marker = b"// PINNED FUNCTION"
        if fixture.count(marker) != 1:
            raise SystemExit("Missing or ambiguous ports fixture marker")
        (root / "ports.hml").write_bytes(fixture.replace(marker, probe))
        subprocess.run([compiler, "ports.hml", "--runtime", compiler.parent, "-o", "ports"],
                       cwd=root, env=env, check=True, timeout=60)

        env["PATH"] = str(root / "empty")
        cases = json.loads((TESTS / "fixtures/inventory_ports_cases.json").read_bytes())
        observed = {}
        for case in cases:
            name = case["name"]
            result = subprocess.run(
                [root / "ports"], cwd=root, check=True, capture_output=True, timeout=10,
                env={**env, "ORACLE_QUERY": json.dumps(case["query"], ensure_ascii=False)},
            )
            actual = json.loads(result.stdout)
            expected = {"calls": [["ss", "-Hltnp"]], "result": case["source"]}
            if result.stderr or json.dumps(actual, sort_keys=True) != json.dumps(expected, sort_keys=True):
                raise SystemExit(f"Ports mismatch for {name}\nExpected {expected!r}\n"
                                 f"Observed {actual!r}, stderr {result.stderr!r}")
            observed[name] = actual["result"]
        if not cases or len(observed) != len(cases):
            raise SystemExit("Expected a nonempty ports corpus with unique case names")
        errors = sum("error" in result for result in observed.values())
        print(f"v0.9.7 extracted/injected ports oracle passed: {len(cases)} cases, "
              f"{len(cases) - errors} maps, {errors} exceptions", flush=True)
        check_rust_inventory(rust_test_bin, root, env, "ports", observed)


def cpu_temp_cases():
    return json.loads((TESTS / "fixtures/inventory_cpu_temp_cases.json").read_bytes())


def write_cpu_temp_tree(scratch, case):
    root = scratch / case["name"]
    root.mkdir()
    for base, files in (("class", case["files"]), ("devices", case.get("devices", {}))):
        for file, contents in files.items():
            path = root / base / file
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(contents, encoding="utf-8")
    # Only fabricated device targets go to the shell. Escape cases are Rust-only.
    for entry, target in case.get("links", {}).items():
        path = root / "class" / entry
        if not (path.parent / target).resolve().is_relative_to(root / "devices"):
            raise SystemExit(f"Unexpected class link in {case['name']}: {entry} -> {target}")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.symlink_to(target)
    return root


def check_cpu_temp(compiler, rust_test_bin):
    with tempfile.TemporaryDirectory(prefix="witchgrid-cpu-temp-", dir="/tmp") as directory:
        scratch = Path(directory)
        for name in ("home", "tmp", "bin"):
            (scratch / name).mkdir()
        env = {"HOME": str(scratch / "home"), "TMPDIR": str(scratch / "tmp"),
               "PATH": "/usr/bin:/bin", "LANG": "C"}
        hardware = pinned_source("agent/hardware.hml", env).decode("utf-8")
        probe = source_slice(hardware, "fn probe_cpu_temp()", "\n}")
        # Relocate both exists checks and both shell globs to the case cwd.
        # Run the real sh and cat, with no injected sensor stdout.
        if probe.count("/sys/class/") != 4 or probe.count("/sys") != 4:
            raise SystemExit("Unexpected sysfs paths in probe_cpu_temp")
        (scratch / "temperature.hml").write_text(
            'import { exec_argv } from "@stdlib/process";\n'
            'import { exists } from "@stdlib/fs";\n'
            'import { stringify } from "@stdlib/json";\n'
            + probe.replace("/sys/class/", "class/")
            + '\nprint(stringify(probe_cpu_temp()));\n', encoding="utf-8",
        )
        subprocess.run(
            [compiler, "temperature.hml", "--runtime", compiler.parent, "-o", "temperature"],
            cwd=scratch, env=env, check=True, timeout=60,
        )
        for command in ("sh", "cat"):
            (scratch / "bin" / command).symlink_to(Path("/bin") / command)
        env["PATH"] = str(scratch / "bin")
        observed = {}
        for case in cpu_temp_cases():
            name = case["name"]
            root = write_cpu_temp_tree(scratch, case)
            result = subprocess.run(
                [scratch / "temperature"], cwd=root, env=env, check=True,
                capture_output=True, text=True, timeout=10,
            )
            actual = json.loads(result.stdout)
            if result.stderr or json.dumps(actual) != json.dumps(case["source"]):
                raise SystemExit(f"CPU temperature mismatch for {name}: expected {case['source']}, "
                                 f"observed {actual!r}, stderr {result.stderr!r}")
            observed[name] = actual
        print(f"v0.9.7 source oracle passed: {len(observed)} CPU temperature trees", flush=True)
        check_rust_inventory(rust_test_bin, scratch, env, "cpu_temp", observed)


def build_registration(compiler, scratch, env):
    agent = pinned_source("agent/agent.hml", env).decode("utf-8")
    functions = [
        source_slice(agent, start, "\n}")
        for start in ("fn cp_post_json(", "fn register_with_cp(", "async fn heartbeat_loop(")
    ]
    boot_probe = source_slice(agent, "\tlet hw = probe(canonical_dir, extra_dirs);", "\n")
    boot_register = source_slice(agent, "\tlet boot_vram = measure_vram(", "\n\t});")
    fixture = (TESTS / "inventory_registration_source.hml").read_text(encoding="utf-8")
    fixture = fixture.replace("// INSERT REGISTRATION FUNCTIONS", "\n\n".join(functions))
    fixture = fixture.replace("\t// INSERT BOOT PROBE AND REGISTER", boot_probe + boot_register)
    (scratch / "registration_source.hml").write_text(fixture, encoding="utf-8")
    for path in ("agent/fingerprint.hml", "version.hml"):
        (scratch / Path(path).name).write_bytes(pinned_source(path, env))

    subprocess.run(
        ["gcc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-c",
         TESTS / "inventory_registration_syscalls.c", "-o", "syscalls.o"],
        cwd=scratch, env=env, check=True, timeout=20,
    )
    cc = scratch / "link-registration"
    cc.write_text(
        '#!/bin/sh\n'
        'case "$1" in --print-file-name=*) exec gcc "$@";; esac\n'
        'exec gcc "$@" syscalls.o -Wl,--wrap=sysconf,--wrap=sysinfo,--wrap=stat\n',
        encoding="utf-8",
    )
    cc.chmod(0o700)
    subprocess.run(
        [compiler, "registration_source.hml", "--cc", cc, "--runtime", compiler.parent,
         "-o", "registration-source"],
        cwd=scratch, env=env, check=True, timeout=60,
    )


def post_with_hardware(cpu, total, free, disks, temperature=None, gpus=None):
    gpus = [] if gpus is None else gpus
    role = "gpu" if gpus else "cpu"
    return {
        "url": "http://127.0.0.1:8765/register",
        "payload": {
            "service_vram": [], "gpu_usage": [], "node_id": "inventory-fixture",
            "hostname": "fixture", "agent_url": "http://127.0.0.1:8766",
            "agent_version": "0.9.7", "models": [], "runtime": {},
            "unmanaged_processes": [], "auto_restart": True, "local_services": [],
            "role": role,
            "hardware": {
                "role": role, "cpu_cores": cpu, "cpu_temp_c": temperature,
                "ram_total_mb": total, "ram_free_mb": free, "gpus": gpus, "disks": disks,
            },
        },
    }


def observe_registration(scratch, env, name, expected, *, code=0, stderr=""):
    result = subprocess.run(
        ["./registration-source"], cwd=scratch, capture_output=True, text=True,
        env=env, timeout=10,
    )
    observed = [json.loads(line[len("ORACLE "):]) for line in result.stdout.splitlines()
                if line.startswith("ORACLE ")]
    # Compare JSON types as well as values (Python treats 1 and True as equal).
    if (result.returncode != code or result.stderr != stderr
            or json.dumps(observed, sort_keys=True) != json.dumps(expected, sort_keys=True)):
        raise SystemExit(
            f"Registration oracle mismatch for {env['ORACLE_PHASE']}, {name}\n"
            f"Expected exit {code}, stderr {stderr!r}, events {expected}\n"
            f"Observed exit {result.returncode}, stderr {result.stderr!r}, "
            f"stdout {result.stdout!r}"
        )
    return observed


def rust_sample(post, *, cpu_temp=None, nvidia_stdout=None):
    return {
        "cpu_temp": cpu_temp,
        "nvidia_stdout": nvidia_stdout,
        "expected": {key: post["payload"][key] for key in ("role", "hardware")},
    }


def check_sysfs_registration(scratch, env, ordered_disks):
    cases = {case["name"]: case for case in cpu_temp_cases()}
    sequence = [cases[name] for name in (
        "linked-platform-hwmon", "linked-cpu-zone-beats-pci-hwmon", "linked-zone-fallback",
    )]
    roots = [str(write_cpu_temp_tree(scratch, case)) for case in sequence]
    boot_temp, first_temp, second_temp = (case["source"] for case in sequence)

    # Leave hardware.hml intact. The stat wrapper redirects the two exists checks.
    # Relocate only the two globs in the actual sh -c argument and run it with cat.
    commands = scratch / "sysfs-bin"
    commands.mkdir()
    (commands / "df").symlink_to(scratch / "bin/df")
    (commands / "cat").symlink_to("/bin/cat")
    sh = commands / "sh"
    sh.write_text(
        """#!/usr/bin/python3 -I
import os
import sys

if len(sys.argv) != 3 or sys.argv[1] != "-c":
    sys.exit(64)
command = sys.argv[2]
if command.count("/sys/class/") != 2 or command.count("/sys") != 2:
    sys.exit(64)
root = os.environ["ORACLE_SYSFS" if "ORACLE_ACTIVE" in os.environ else "ORACLE_INITIAL_SYSFS"]
with open("sysfs-probes", "a", encoding="utf-8") as probes:
    print(root, file=probes)
os.chdir(root)
os.execv("/bin/sh", ["sh", "-c", command.replace("/sys/class/", "class/")])
""",
        encoding="utf-8",
    )
    sh.chmod(0o700)
    env = {**env, "PATH": str(commands), "ORACLE_CANONICAL": "models",
           "ORACLE_SCAN_DIRS": json.dumps(["scan with space", "models"]), "ORACLE_CPU": "8"}
    boot, _ = observe_registration(
        scratch, {**env, "ORACLE_PHASE": "boot", "ORACLE_SYSFS": roots[0]},
        "linked hwmon", [post_with_hardware(8, 8, 4, ordered_disks, boot_temp),
                         {"end": "boot returned"}],
    )
    first, second, _ = observe_registration(
        scratch, {**env, "ORACLE_PHASE": "heartbeat", "ORACLE_INITIAL_SYSFS": roots[1],
                  "ORACLE_SYSFS": roots[2]},
        "linked CPU zone to thermal fallback", [
            post_with_hardware(7, 8, 4, ordered_disks[:1], first_temp),
            post_with_hardware(8, 8, 4, ordered_disks, second_temp),
            {"end": "fixture complete"},
        ],
    )
    if (scratch / "sysfs-probes").read_text(encoding="utf-8").splitlines() != roots:
        raise SystemExit("Expected one shell probe in each linked sysfs tree, in order")
    posts = [boot, first, second]
    readings = [post["payload"]["hardware"]["cpu_temp_c"] for post in posts]
    if None in readings or len(set(readings)) != len(posts):
        raise SystemExit(f"Expected three distinct linked sysfs readings, observed {readings}")
    print(f"v0.9.7 source oracle passed: linked sysfs boot and 2 heartbeats {readings} C", flush=True)
    return [{**rust_sample(post), "sysfs_root": root}
            for post, root in zip(posts, roots, strict=True)]


def check_registration(scratch, env, corpus):
    ordered_disks = corpus["ordered"]
    unavailable = ["missing", "failed", "header-only", "wrapped-short"]
    ordered_scans = unavailable + ["scan with space", "models"]
    errors = {case["name"]: case["source_error"] for case in corpus["cases"]
              if "source_error" in case}
    temperatures = {
        "cpu-sensor-preferred": ("board 98000\ncoretemp 52499\nzenpower 61199\n", 61),
        "thermal-zone-fallback": ("k10temp 121000\nacpitz 51000\nboard 34000\n", 51),
    }
    cases = [
        ("ordered", {}, "models", ordered_scans,
         post_with_hardware(8, 8, 4, ordered_disks)),
        ("unavailable-disks", {}, "missing", unavailable,
         post_with_hardware(8, 8, 4, [])),
        ("CPU unavailable", {"ORACLE_CPU": "-1"}, "models", [],
         post_with_hardware(1, 8, 4, ordered_disks[:1])),
        ("CPU outside i32", {"ORACLE_CPU": "2147483648"}, "models", [],
         post_with_hardware(-2147483648, 8, 4, ordered_disks[:1])),
        ("RAM zero", {"ORACLE_RAM": "zero"}, "models", [],
         post_with_hardware(8, 0, 0, ordered_disks[:1])),
    ]
    for name, (output, temperature) in temperatures.items():
        cases.append((name, {"ORACLE_CPU_TEMP": output}, "models", ordered_scans,
                      post_with_hardware(8, 8, 4, ordered_disks, temperature)))
    for name in ("malformed-total", "malformed-free", "mib-overflow", "byte-overflow"):
        cases.append((name, {}, "models", unavailable + [name, "models"], {"end": errors[name]}))
    for field in ("total", "free"):
        for kind, outcome in (
            ("unavailable", f"Error: {field}_memory() failed: Input/output error\n"),
            ("overflow", {"end": errors["mib-overflow"]}),
        ):
            name = f"{kind}-{field}"
            cases.append((name, {"ORACLE_RAM": name}, "models", [], outcome))

    ordered_posts = {}
    for phase in ("boot", "heartbeat"):
        for name, samples, canonical, scans, outcome in cases:
            expected = []
            if phase == "heartbeat":
                initial_disks = ordered_disks[:1] if canonical == "models" else []
                temperature = temperatures[name][1] if name in temperatures else None
                expected.append(post_with_hardware(7, 8, 4, initial_disks, temperature))
            stderr = ""
            if isinstance(outcome, str):
                code, stderr = 1, outcome
            else:
                code = 0
                expected.append(outcome)
                if "url" in outcome:
                    expected.append({"end": "boot returned" if phase == "boot" else "fixture complete"})

            observed = observe_registration(
                scratch, {**env, "ORACLE_PHASE": phase, "ORACLE_CANONICAL": canonical,
                          "ORACLE_SCAN_DIRS": json.dumps(scans), "ORACLE_CPU": "8", **samples},
                name, expected, code=code, stderr=stderr,
            )
            if name == "ordered" or name in temperatures:
                ordered_posts[phase, name] = rust_sample(
                    observed[0], cpu_temp=samples.get("ORACLE_CPU_TEMP"),
                )
    print(f"v0.9.7 source oracle passed: {len(cases)} hardware cases each at boot and heartbeat")
    return ordered_posts


def write_rust_df(scratch):
    df = scratch / "bin/rust-df"
    df.write_text(
        """#!/bin/sh
[ "$#" -eq 3 ] && [ "$1" = -B1 ] && [ "$2" = -- ] && [ "$LC_ALL" = C ] || exit 64
printf '%s\\n' "$3" >> rust-df-invocations
exec ./bin/df "$1" "$3"
""",
        encoding="utf-8",
    )
    df.chmod(0o700)


def check_cpu_ram_disk_samples(test_bin, scratch, env, posts):
    write_rust_df(scratch)
    scans = ["missing", "failed", "header-only", "wrapped-short", "scan with space", "models"]
    samples = []
    for phase, cpu, paths in (("boot", 8, scans), ("heartbeat", 7, [])):
        hardware = posts[phase, "ordered"]["expected"]["hardware"]
        samples.append({"cpu": cpu, "scans": paths, "expected": {
            key: value for key, value in hardware.items() if key not in ("role", "gpus")
        }})
    check_rust_inventory(test_bin, scratch, env, "CPU/RAM/disk", samples,
                         test="inventory::linux::tests::cpu_ram_disk_samples_match_pinned_source")
    calls = (scratch / "rust-df-invocations").read_text(encoding="utf-8").splitlines()
    if calls != ["models", *scans[1:], "models"]:
        raise SystemExit(f"Rust df invocation order differs: {calls!r}")


def check_nvidia_registration(scratch, env, ordered_disks, cases):
    by_name = {case["name"]: case for case in cases}
    empty = by_name["empty-stdout"]
    ordered = by_name["ordered"]
    alpha, beta = ordered["source"]["gpus"]
    updated_stdout = (
        "2, NVIDIA Fixture B, 8192, 1024, GPU-beta, 15.75, 120.5, 41\n"
        "7, NVIDIA Fixture A, 24576, 16384, GPU-alpha, 83.25, 250.5, 57\n"
    )
    updated_gpus = [
        {**beta, "free_mb": 1024, "used_mb": 7168, "temp_c": 41},
        {**alpha, "free_mb": 16384, "used_mb": 8192, "temp_c": 57},
    ]
    # The existing heartbeat fixture sets ORACLE_ACTIVE before the second
    # probe. The fake executable uses that marker to switch stdout samples.
    env = {**env, "ORACLE_CANONICAL": "models",
           "ORACLE_SCAN_DIRS": json.dumps(["scan with space", "models"]),
           "ORACLE_CPU": "8", "ORACLE_NVIDIA_STATUS": "0"}
    invoked = scratch / "nvidia-invoked"
    boots = []
    for case in (empty, ordered):
        invoked.unlink(missing_ok=True)
        stdout = case["stdout"]
        observed = observe_registration(
            scratch, {**env, "ORACLE_PHASE": "boot", "ORACLE_NVIDIA_STDOUT": stdout},
            case["name"], [post_with_hardware(8, 8, 4, ordered_disks, gpus=case["source"]["gpus"]),
                           {"end": "boot returned"}],
        )
        if invoked.read_bytes() != b"invoked\n":
            raise SystemExit(f"Expected one NVIDIA query at boot for {case['name']}")
        boots.append(rust_sample(observed[0], nvidia_stdout=stdout))

    invoked.unlink()
    observed = observe_registration(
        scratch, {**env, "ORACLE_PHASE": "heartbeat", "ORACLE_NVIDIA_INITIAL_STDOUT": ordered["stdout"],
                  "ORACLE_NVIDIA_STDOUT": updated_stdout},
        "ordered to reordered NVIDIA", [
            post_with_hardware(7, 8, 4, ordered_disks[:1], gpus=ordered["source"]["gpus"]),
            post_with_hardware(8, 8, 4, ordered_disks, gpus=updated_gpus),
            {"end": "fixture complete"},
        ],
    )
    if invoked.read_bytes() != b"invoked\ninvoked\n":
        raise SystemExit("Expected one NVIDIA query per heartbeat")
    heartbeats = [rust_sample(observed[0], nvidia_stdout=ordered["stdout"]),
                  rust_sample(observed[1], nvidia_stdout=updated_stdout)]
    print("v0.9.7 source oracle passed: 2 successful NVIDIA boot cases and 2 changing heartbeat posts",
          flush=True)
    return {"empty NVIDIA boot": [boots[0], *heartbeats],
            "ordered NVIDIA boot": [boots[1], *heartbeats]}


def check_mixed_registration(scratch, env, ordered_disks, nvidia_case):
    # Use sparse NVIDIA indices that differ from the row count. The second
    # heartbeat loses one NVIDIA row, reorders AMD cards, and changes readings.
    alpha, beta = nvidia_case["source"]["gpus"]
    nvidia_stdout = nvidia_case["stdout"].replace("\n2,", "\n5,")
    updated_nvidia_stdout = "7, NVIDIA Fixture A, 24576, 16384, GPU-alpha, 83.25, 250.5, 57\n"
    card = {"VRAM Total Memory (B)": "8388608", "VRAM Total Used Memory (B)": "2097152",
            "Temperature (Sensor edge) (C)": "52"}
    amd_stdout = json.dumps({"card10": {**card, "Card series": "Fixture AMD A"},
                             "card2": {**card, "Card series": "Fixture AMD B"}})
    updated_amd_stdout = json.dumps({
        "card2": {**card, "Card series": "Fixture AMD B", "VRAM Total Used Memory (B)": "3145728",
                  "Temperature (Sensor edge) (C)": "58"},
        "card10": {**card, "Card series": "Fixture AMD A"},
    })
    amd_a = {"index": 2, "name": "Fixture AMD A", "total_mb": 8, "free_mb": 6,
             "uuid": "card10", "power_draw_w": None, "power_limit_w": None, "temp_c": 52}
    amd_b = {**amd_a, "index": 3, "name": "Fixture AMD B", "uuid": "card2"}
    gpus = [alpha, {**beta, "index": 5}, amd_a, amd_b]
    updated_gpus = [
        {**alpha, "free_mb": 16384, "used_mb": 8192, "temp_c": 57},
        {**amd_b, "index": 1, "free_mb": 5, "temp_c": 58},
        amd_a,
    ]

    env = {**env, "ORACLE_CANONICAL": "models",
           "ORACLE_SCAN_DIRS": json.dumps(["scan with space", "models"]), "ORACLE_CPU": "8",
           "ORACLE_NVIDIA_STATUS": "0", "ORACLE_AMD_STATUS": "0",
           "ORACLE_NVIDIA_STDOUT": nvidia_stdout, "ORACLE_AMD_STDOUT": amd_stdout}
    markers = [scratch / "nvidia-invoked", scratch / "amd-invoked"]
    for marker in markers:
        marker.unlink(missing_ok=True)
    boot = observe_registration(
        scratch, {**env, "ORACLE_PHASE": "boot"}, "mixed GPUs",
        [post_with_hardware(8, 8, 4, ordered_disks, gpus=gpus), {"end": "boot returned"}],
    )[0]
    for marker in markers:
        if marker.read_bytes() != b"invoked\n":
            raise SystemExit(f"Expected one mixed boot query in {marker.name}")
        marker.unlink()
    first, second, _ = observe_registration(
        scratch, {**env, "ORACLE_PHASE": "heartbeat", "ORACLE_NVIDIA_INITIAL_STDOUT": nvidia_stdout,
                  "ORACLE_AMD_INITIAL_STDOUT": amd_stdout, "ORACLE_NVIDIA_STDOUT": updated_nvidia_stdout,
                  "ORACLE_AMD_STDOUT": updated_amd_stdout},
        "changing mixed GPUs", [
            post_with_hardware(7, 8, 4, ordered_disks[:1], gpus=gpus),
            post_with_hardware(8, 8, 4, ordered_disks, gpus=updated_gpus),
            {"end": "fixture complete"},
        ],
    )
    for marker in markers:
        if marker.read_bytes() != b"invoked\ninvoked\n":
            raise SystemExit(f"Expected one mixed query per heartbeat in {marker.name}")
    print("v0.9.7 source oracle passed: mixed GPU boot and 2 changing heartbeat posts", flush=True)

    # The Rust adapters take absolute paths. Give each snapshot its own fake
    # stdout so it can run without the Hemlock fixture's phase environment.
    for name, nvidia, amd in (
        ("mixed-initial", nvidia_stdout, amd_stdout),
        ("mixed-updated", updated_nvidia_stdout, updated_amd_stdout),
    ):
        commands = scratch / name
        commands.mkdir()
        write_fake_nvidia(commands)
        write_fake_amd(commands)
        (commands / "nvidia-smi.stdout").write_text(nvidia, encoding="utf-8")
        (commands / "rocm-smi.stdout").write_text(amd, encoding="utf-8")
    return [
        {**rust_sample(boot), "gpu_commands": str(scratch / "mixed-initial")},
        {**rust_sample(first), "gpu_commands": str(scratch / "mixed-initial")},
        {**rust_sample(second), "gpu_commands": str(scratch / "mixed-updated")},
    ]


def check_complete_hardware(test_bin, scratch, env, mixed, corpus, nvidia_cases):
    write_rust_df(scratch)
    commands = scratch / "sysfs-bin"
    for tool in ("nvidia-smi", "rocm-smi"):
        (commands / tool).symlink_to(scratch / "bin" / tool)
    initial = scratch / "mixed-initial"
    nvidia = (initial / "nvidia-smi.stdout").read_text(encoding="utf-8")
    amd = (initial / "rocm-smi.stdout").read_text(encoding="utf-8")
    gpus = mixed[0]["expected"]["hardware"]["gpus"]
    sensor = next(case for case in cpu_temp_cases() if case["name"] == "linked-platform-hwmon")
    root = scratch / sensor["name"]  # The linked sysfs oracle already built this tree.
    scans = ["missing", "failed", "header-only", "scan with space", "models"]
    disks = corpus["ordered"]
    malformed_nv = next(case for case in nvidia_cases if case["name"] == "malformed-total")
    malformed_amd = '{"card0":{"VRAM Total Memory (B)":"bad"}}'
    disk_error = next(case["source_error"] for case in corpus["cases"]
                      if case["name"] == "malformed-total")
    source_env = {
        **env, "PATH": str(commands), "ORACLE_CPU": "8", "ORACLE_CANONICAL": "models",
        "ORACLE_SYSFS": str(root), "ORACLE_INITIAL_SYSFS": str(root),
        "ORACLE_NVIDIA_STATUS": "0", "ORACLE_AMD_STATUS": "0",
        "ORACLE_NVIDIA_INITIAL_STDOUT": nvidia, "ORACLE_AMD_INITIAL_STDOUT": amd,
    }
    nominal = post_with_hardware(8, 8, 4, disks, sensor["source"], gpus)
    first_tick = post_with_hardware(7, 8, 4, disks[:1], sensor["source"], gpus)
    amd_only = [{**gpu, "index": index} for index, gpu in enumerate(gpus[2:])]
    recoverable = post_with_hardware(8, 8, 4, disks, sensor["source"], amd_only)
    cases = [
        ("mixed", {}, nvidia, amd, scans, nominal, ""),
        ("nonzero-nvidia", {"ORACLE_NVIDIA_STATUS": "7"}, nvidia, amd, scans, recoverable, ""),
        ("ram", {"ORACLE_RAM": "unavailable-free"}, nvidia, amd, scans, None,
         "Error: free_memory() failed: Input/output error\n"),
        ("nvidia", {}, malformed_nv["stdout"], amd, scans, {"end": malformed_nv["source"]["error"]}, ""),
        ("amd", {}, nvidia, malformed_amd, scans, {"end": "Cannot parse 'bad' as integer"}, ""),
        ("disk", {}, nvidia, amd, ["malformed-total"], {"end": disk_error}, ""),
        # The source accepts this output. The bounded collector must refuse it
        # even when the other vendor succeeds.
        ("amd-stdout-limit", {}, nvidia, amd + " " * 65536, scans, nominal, ""),
    ]
    samples = []
    for name, overrides, nv_stdout, amd_stdout, paths, outcome, stderr in cases:
        vendor_bin = scratch / f"complete-{name}"
        vendor_bin.mkdir()
        write_fake_nvidia(vendor_bin)
        write_fake_amd(vendor_bin)
        (vendor_bin / "nvidia-smi.stdout").write_text(nv_stdout, encoding="utf-8")
        (vendor_bin / "rocm-smi.stdout").write_text(amd_stdout, encoding="utf-8")
        if name == "nonzero-nvidia":
            fake = vendor_bin / "nvidia-smi"
            fake.write_text("#!/bin/sh\nexit 7\n", encoding="utf-8")
        for phase in ("boot", "heartbeat"):
            if phase == "heartbeat" and name == "nonzero-nvidia":
                # The source fake applies the exit status to both ticks.
                continue
            expected = [first_tick] if phase == "heartbeat" else []
            posts = outcome is not None and "url" in outcome
            if outcome is not None:
                expected.append(outcome)
            if posts:
                expected.append({"end": "boot returned" if phase == "boot" else "fixture complete"})
            observed = observe_registration(
                scratch, {**source_env, **overrides, "ORACLE_PHASE": phase,
                          "ORACLE_NVIDIA_STDOUT": nv_stdout, "ORACLE_AMD_STDOUT": amd_stdout,
                          "ORACLE_SCAN_DIRS": json.dumps(paths)},
                f"complete hardware: {name}", expected, code=int(bool(stderr)), stderr=stderr,
            )
            # Compare against the source's actual POST, or require a typed
            # collection error for a source failure before POST.
            observation = (rust_sample(observed[-2])["expected"]
                           if posts and name != "amd-stdout-limit" else None)
            samples.append({
                "case": name, "phase": phase, "scans": paths, "sysfs_root": str(root),
                "gpu_commands": str(vendor_bin), "expected": observation,
            })
    print(f"v0.9.7 source oracle passed: {len(samples)} complete hardware boundary observations", flush=True)
    check_rust_inventory(test_bin, scratch, env, "complete hardware", samples,
                         test="inventory::linux::hardware::tests::complete_samples_match_pinned_source")


def run_oracle(compiler, corpus, rust_test_bin, rust_nvidia_test_bin, rust_amd_test_bin,
               rust_mixed_test_bin, cpu_temp_registration_only, rust_cpu_ram_disk_test_bin,
               rust_hardware_test_bin, packaged_cp):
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
        (scratch / "hardware.hml").write_bytes(pinned_source("agent/hardware.hml", env))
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
        build_registration(compiler, scratch, env)
        linked = {
            "linked sysfs boot and changing heartbeats":
                check_sysfs_registration(scratch, env, corpus["ordered"]),
        }
        if cpu_temp_registration_only:
            if rust_test_bin is not None:
                check_rust_posts(rust_test_bin, scratch, env, linked)
            return

        sh = scratch / "bin/sh"
        sh.write_text(
            """#!/bin/sh
[ "$#" -eq 2 ] && [ "$1" = -c ] && [ -n "${ORACLE_CPU_TEMP-}" ] || exit 64
# Return fixture stdout without executing the sysfs command.
printf '%s' "$ORACLE_CPU_TEMP"
""",
            encoding="utf-8",
        )
        sh.chmod(0o700)
        subprocess.run(
            [compiler, "inventory_source.hml", "--runtime", compiler.parent, "-o", "inventory-source"],
            cwd=scratch, env=env, check=True, timeout=60,
        )
        fixture_env = {**env, "PATH": str(scratch / "bin")}
        actual = json.loads(subprocess.check_output(
            ["./inventory-source"], cwd=scratch, env=fixture_env, timeout=20
        ))
        posts = check_registration(scratch, fixture_env, corpus)
        check_disks(actual, corpus)
        if rust_cpu_ram_disk_test_bin is not None:
            check_cpu_ram_disk_samples(rust_cpu_ram_disk_test_bin, scratch, env, posts)
        cases = json.loads((TESTS / "fixtures/inventory_nvidia_cases.json").read_bytes())
        write_fake_nvidia(scratch / "bin")
        sequences = check_nvidia_registration(scratch, fixture_env, corpus["ordered"], cases)
        write_fake_amd(scratch / "bin")
        mixed = check_mixed_registration(
            scratch, fixture_env, corpus["ordered"], next(case for case in cases if case["name"] == "ordered")
        )
        sequences["mixed GPU boot and changing heartbeats"] = mixed
        if rust_hardware_test_bin is not None:
            check_complete_hardware(rust_hardware_test_bin, scratch, env, mixed, corpus, cases)
            # Other tests have their own command-order markers.
            (scratch / "mixed-queries").unlink(missing_ok=True)
        if rust_mixed_test_bin is not None:
            check_rust_inventory(rust_mixed_test_bin, scratch, env, "mixed", mixed)
            if (scratch / "mixed-queries").read_bytes() != b"nvidia\namd\n" * len(mixed):
                raise SystemExit("Expected one Rust NVIDIA query then one AMD query per mixed sample")
        check_nvidia(scratch, env, cases, rust_nvidia_test_bin)
        check_amd(scratch, env, rust_amd_test_bin)
        if rust_test_bin is not None:
            for boot, heartbeat in (
                ("cpu-sensor-preferred", "thermal-zone-fallback"),
                ("thermal-zone-fallback", "cpu-sensor-preferred"),
                ("ordered", "ordered"),
            ):
                sequences[f"boot {boot}, heartbeat {heartbeat}"] = [
                    posts["boot", boot], posts["heartbeat", heartbeat],
                ]
            sequences.update(linked)
            check_rust_posts(rust_test_bin, scratch, env, sequences)
            if packaged_cp:
                sys.path.insert(0, str(TESTS.parents[1] / "tests/integration"))
                from check_cp_inventory import check_packaged_cp
                check_packaged_cp(rust_test_bin, scratch, env, sequences)


def write_fake_nvidia(commands):
    fake = commands / "nvidia-smi"
    fake.write_text(
        """#!/bin/sh
[ "$#" -eq 2 ] &&
[ "$1" = "--query-gpu=index,name,memory.total,memory.free,uuid,power.draw,power.limit,temperature.gpu" ] &&
[ "$2" = "--format=csv,noheader,nounits" ] || exit 64
if [ -f "$0.stdout" ]; then
    printf '%s\\n' nvidia >> mixed-queries
    exec /bin/cat -- "$0.stdout"
fi
printf '%s\\n' invoked >> nvidia-invoked
if [ -z "${ORACLE_ACTIVE-}" ] && [ "${ORACLE_NVIDIA_INITIAL_STDOUT+x}" ]; then
    printf '%s' "$ORACLE_NVIDIA_INITIAL_STDOUT"
else
    printf '%s' "$ORACLE_NVIDIA_STDOUT"
fi
exit "$ORACLE_NVIDIA_STATUS"
""",
        encoding="utf-8",
    )
    fake.chmod(0o700)


def check_nvidia(scratch, env, cases, rust_test_bin):
    commands = scratch / "nvidia-bin"
    commands.mkdir()
    empty_path = scratch / "empty-bin"
    empty_path.mkdir()
    invoked = scratch / "nvidia-invoked"
    write_fake_nvidia(commands)
    observed = {}
    for case in cases:
        name = case["name"]
        status = case["exit_code"]
        invoked.unlink(missing_ok=True)
        path = empty_path if status is None else commands
        result = subprocess.run(
            ["./inventory-source"], cwd=scratch, capture_output=True, text=True,
            env={**env, "PATH": str(path), "ORACLE_NVIDIA": "1",
                 "ORACLE_NVIDIA_STDOUT": case["stdout"], "ORACLE_NVIDIA_STATUS": str(status)},
            check=True, timeout=10,
        )
        actual = json.loads(result.stdout)
        if (result.stderr or invoked.exists() != (status is not None)
                or actual != case["source"]):
            raise SystemExit(
                f"NVIDIA oracle mismatch for {name}\nExpected {case['source']!r}\n"
                f"Observed {actual!r}, stderr {result.stderr!r}, fixture invoked {invoked.exists()}"
            )
        observed[name] = actual
    print(f"v0.9.7 source oracle passed: {len(cases)} NVIDIA cases", flush=True)

    check_rust_inventory(rust_test_bin, scratch, env, "NVIDIA", observed)


def write_fake_amd(commands):
    fake = commands / "rocm-smi"
    fake.write_text(
        """#!/bin/sh
[ "$#" -eq 6 ] && [ "$1" = --showmeminfo ] && [ "$2" = vram ] &&
[ "$3" = --showproductname ] && [ "$4" = --showpower ] &&
[ "$5" = --showtemp ] && [ "$6" = --json ] || exit 64
if [ -f "$0.stdout" ]; then
    printf '%s\\n' amd >> mixed-queries
    exec /bin/cat -- "$0.stdout"
fi
printf '%s\\n' invoked >> amd-invoked
if [ -z "${ORACLE_ACTIVE-}" ] && [ "${ORACLE_AMD_INITIAL_STDOUT+x}" ]; then
    printf '%s' "$ORACLE_AMD_INITIAL_STDOUT"
else
    printf '%s' "$ORACLE_AMD_STDOUT"
fi
exit "$ORACLE_AMD_STATUS"
""",
        encoding="utf-8",
    )
    fake.chmod(0o700)


def check_amd(scratch, env, rust_test_bin):
    cases = json.loads((TESTS / "fixtures/inventory_amd_cases.json").read_bytes())
    commands = scratch / "amd-bin"
    commands.mkdir()
    empty_path = scratch / "amd-empty-bin"
    empty_path.mkdir()
    write_fake_amd(commands)
    invoked = scratch / "amd-invoked"
    observed = {}
    for case in cases:
        name = case["name"]
        status = case["exit_code"]
        invoked.unlink(missing_ok=True)
        path = empty_path if status is None else commands
        result = subprocess.run(
            ["./inventory-source"], cwd=scratch, capture_output=True, text=True,
            env={**env, "PATH": str(path), "ORACLE_AMD": "1",
                 "ORACLE_AMD_START_INDEX": str(case["start_index"]),
                 "ORACLE_AMD_STDOUT": case["stdout"], "ORACLE_AMD_STATUS": str(status)},
            check=True, timeout=10,
        )
        actual = json.loads(result.stdout)
        invocations = invoked.read_bytes() if invoked.exists() else b""
        expected_invocations = b"" if status is None else b"invoked\n"
        if (result.stderr or invocations != expected_invocations
                or json.dumps(actual, sort_keys=True) != json.dumps(case["source"], sort_keys=True)):
            raise SystemExit(
                f"AMD oracle mismatch for {name}\nExpected {case['source']!r}\n"
                f"Observed {actual!r}, stderr {result.stderr!r}, invocations {invocations!r}"
            )
        observed[name] = actual
    print(f"v0.9.7 source oracle passed: {len(cases)} AMD cases", flush=True)
    check_rust_inventory(rust_test_bin, scratch, env, "AMD", observed)


def check_rust_inventory(test_bin, scratch, env, vendor, observed, *, test=None):
    if test_bin is not None:
        test = test or f"{vendor.lower()}_samples_match_pinned_source"
        result = subprocess.run(
            [test_bin, "--ignored", "--exact", test],
            cwd=scratch, env=env, input=json.dumps(observed),
            text=True, capture_output=True, timeout=15,
        )
        if result.returncode or f"test {test} ... ok" not in result.stdout:
            raise SystemExit(f"Rust {vendor} differential exit {result.returncode}\n"
                             f"{result.stdout}{result.stderr}")
        print(result.stdout, end="")


def check_rust_posts(test_bin, scratch, env, sequences):
    declarations = scratch / "declarations"
    declarations.mkdir()
    failures = []
    for boundary in ("in_request_body", "over_loopback"):
        test = f"registration::tests::hardware::injected_hardware_matches_source_{boundary}"
        for index, (label, samples) in enumerate(sequences.items()):
            data = scratch / f"data-{boundary}-{index}"
            data.mkdir()
            result = subprocess.run(
                [test_bin, "--ignored", "--exact", test],
                # Config::from_env requires both URLs (as v0.9.7 does). These
                # tests post to their own fixture CP, so the values are inert:
                # the discard port, never contacted, and no agent listener.
                cwd=scratch, env={**env, "WITCHGRID_DATA_DIR": str(data),
                                  "WITCHGRID_LOCAL_SERVICES": str(declarations),
                                  "WITCHGRID_NODE_ID": "inventory-fixture",
                                  "WITCHGRID_HEARTBEAT_SECONDS": "1",
                                  "WITCHGRID_CP_URL": "http://127.0.0.1:9",
                                  "WITCHGRID_AGENT_URL": "http://127.0.0.1:9",
                                  "WITCHGRID_AGENT_PORT": "0"},
                input=json.dumps(samples), text=True, capture_output=True,
                start_new_session=True, timeout=15,
            )
            if result.returncode or f"test {test} ... ok" not in result.stdout:
                failures.append(f"Rust {boundary} test exit {result.returncode} ({label})\n"
                                f"{result.stdout}{result.stderr}")
                continue
            print(f"Rust {boundary} test passed ({label})", flush=True)
            print(result.stdout, end="")
    if failures:
        raise SystemExit("\n".join(failures))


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


def check_disks(actual, corpus):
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hemlockc", type=Path, help="absolute path to the pinned compiler")
    parser.add_argument("--inputs-only", type=Path, metavar="RUST_TEST_BIN",
                        help="compare sampler configuration with Cargo's src/lib.rs test executable")
    parser.add_argument("--compute-apps-only", type=Path, metavar="RUST_TEST_BIN",
                        help="compare compute-app output with Cargo's inventory test executable")
    parser.add_argument("--ports-only", type=Path, metavar="RUST_TEST_BIN",
                        help="compare injected listening port results with Cargo's inventory test executable")
    parser.add_argument("--cpu-temp-only", type=Path, metavar="RUST_TEST_BIN",
                        help="run only the synthetic sysfs oracle and inventory_cpu_temp test")
    parser.add_argument("--cpu-temp-registration-only", action="store_true",
                        help="limit registration to linked sysfs trees (add --rust-test-bin for Rust)")
    parser.add_argument("--rust-test-bin", type=Path,
                        help="absolute path to the Rust agent's Cargo unit test executable")
    parser.add_argument("--packaged-cp", action="store_true",
                        help="also check registrations at the pinned WITCHGRID_HEMLOCK_CP_ORACLE")
    parser.add_argument("--rust-nvidia-test-bin", type=Path,
                        help="absolute path to Cargo's inventory integration test executable")
    parser.add_argument("--rust-amd-test-bin", type=Path,
                        help="absolute path to Cargo's inventory integration test executable")
    parser.add_argument("--rust-mixed-test-bin", type=Path,
                        help="absolute path to Cargo's inventory integration test executable for mixed GPUs")
    parser.add_argument("--rust-cpu-ram-disk-test-bin", type=Path,
                        help="absolute path to Cargo's src/lib.rs unit test executable")
    parser.add_argument("--rust-hardware-test-bin", type=Path,
                        help="absolute path to Cargo's src/lib.rs executable for full Linux samples")
    args = parser.parse_args()
    if args.ports_only is not None:
        if not args.ports_only.is_absolute() or not args.ports_only.is_file():
            parser.error("--ports-only requires an absolute path to an existing file")
        if any(value for key, value in vars(args).items() if key not in ("hemlockc", "ports_only")):
            parser.error("--ports-only cannot be combined with other tests")
    if args.compute_apps_only is not None:
        if not args.compute_apps_only.is_absolute() or not args.compute_apps_only.is_file():
            parser.error("--compute-apps-only requires an absolute path to an existing file")
        if any(value for key, value in vars(args).items() if key not in ("hemlockc", "compute_apps_only")):
            parser.error("--compute-apps-only cannot be combined with other tests")
    if args.inputs_only is not None:
        if not args.inputs_only.is_absolute() or not args.inputs_only.is_file():
            parser.error("--inputs-only requires an absolute path to an existing file")
        if any(value for key, value in vars(args).items() if key not in ("hemlockc", "inputs_only")):
            parser.error("--inputs-only cannot be combined with other tests")
    if args.packaged_cp and (not args.rust_test_bin or args.cpu_temp_registration_only or args.cpu_temp_only):
        parser.error("--packaged-cp requires --rust-test-bin and the full source oracle")
    compiler = args.hemlockc
    if not compiler.is_absolute() or not compiler.is_file():
        parser.error("hemlockc must be an absolute path to an existing file")
    if args.cpu_temp_registration_only and any((args.cpu_temp_only, args.rust_nvidia_test_bin,
                                                args.rust_amd_test_bin, args.rust_mixed_test_bin,
                                                args.rust_cpu_ram_disk_test_bin, args.rust_hardware_test_bin)):
        parser.error("--cpu-temp-registration-only cannot be combined with direct inventory tests")
    if args.cpu_temp_only is not None:
        if not args.cpu_temp_only.is_absolute() or not args.cpu_temp_only.is_file():
            parser.error("--cpu-temp-only requires an absolute path to an existing file")
        if any((args.rust_test_bin, args.rust_nvidia_test_bin, args.rust_amd_test_bin,
                args.rust_mixed_test_bin, args.rust_cpu_ram_disk_test_bin, args.rust_hardware_test_bin)):
            parser.error("--cpu-temp-only cannot be combined with other Rust test binaries")
    if args.rust_test_bin is not None and (not args.rust_test_bin.is_absolute()
                                         or not args.rust_test_bin.is_file()):
        parser.error("--rust-test-bin must be an absolute path to an existing file")
    if args.rust_nvidia_test_bin is not None and (not args.rust_nvidia_test_bin.is_absolute()
                                                or not args.rust_nvidia_test_bin.is_file()):
        parser.error("--rust-nvidia-test-bin must be an absolute path to an existing file")
    if args.rust_amd_test_bin is not None and (not args.rust_amd_test_bin.is_absolute()
                                             or not args.rust_amd_test_bin.is_file()):
        parser.error("--rust-amd-test-bin must be an absolute path to an existing file")
    if args.rust_mixed_test_bin is not None and (not args.rust_mixed_test_bin.is_absolute()
                                               or not args.rust_mixed_test_bin.is_file()):
        parser.error("--rust-mixed-test-bin must be an absolute path to an existing file")
    if args.rust_cpu_ram_disk_test_bin is not None and (
            not args.rust_cpu_ram_disk_test_bin.is_absolute()
            or not args.rust_cpu_ram_disk_test_bin.is_file()):
        parser.error("--rust-cpu-ram-disk-test-bin must be an absolute path to an existing file")
    if args.rust_hardware_test_bin is not None and (
            not args.rust_hardware_test_bin.is_absolute() or not args.rust_hardware_test_bin.is_file()):
        parser.error("--rust-hardware-test-bin must be an absolute path to an existing file")
    if hashlib.sha256(compiler.read_bytes()).hexdigest() != COMPILER_SHA256:
        parser.error("hemlockc checksum differs from the pinned build")
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error("the pinned runtime and injected syscall fixture require Linux x86-64")
    runtime = compiler.parent / "libhemlock_runtime.a"
    if not runtime.is_file() or hashlib.sha256(runtime.read_bytes()).hexdigest() != RUNTIME_SHA256:
        parser.error("libhemlock_runtime.a beside hemlockc must match the pinned build")

    if args.ports_only is not None:
        return check_ports(compiler, args.ports_only)
    if args.compute_apps_only is not None:
        return check_compute_apps(compiler, args.compute_apps_only)
    if args.inputs_only is not None:
        return check_inputs(compiler, args.inputs_only)
    if args.cpu_temp_only is not None:
        return check_cpu_temp(compiler, args.cpu_temp_only)

    corpus = json.loads((TESTS / "fixtures/inventory_disk_cases.json").read_bytes())
    run_oracle(compiler, corpus, args.rust_test_bin, args.rust_nvidia_test_bin,
               args.rust_amd_test_bin, args.rust_mixed_test_bin, args.cpu_temp_registration_only,
               args.rust_cpu_ram_disk_test_bin, args.rust_hardware_test_bin, args.packaged_cp)


if __name__ == "__main__":
    main()
