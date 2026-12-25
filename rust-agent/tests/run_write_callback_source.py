"""Compare the supplied Rust write gate with the pinned full measurement loop."""
import json
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_measurement_effects_source as effects


def main():
    compiler, rust_test = map(Path, sys.argv[1:])
    # Run the unchanged source characterization, including all its pin and
    # exact-trace assertions, and collect the actual observations for Rust.
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-u", effects.__file__, str(compiler)],
        check=True, capture_output=True, text=True, timeout=120,
    )
    print(result.stdout, end="", flush=True)
    assert not result.stderr, result.stderr
    observed = {}
    for line in result.stdout.splitlines():
        name, separator, payload = line.partition(": ")
        if separator and name in ("success", "failed-update", "total-overflow-after-update"):
            observed[name] = json.loads(payload)
    assert len(observed) == 3

    # Additional same-GPU overflow before the attempted server write. Compile
    # the same exact, independently checksum-pinned full function and fakes.
    with tempfile.TemporaryDirectory(prefix="witchgrid-write-source-", dir="/tmp") as directory:
        root = Path(directory)
        for name in ("home", "tmp", "empty", "data", "declarations"):
            (root / name).mkdir()
        env = {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
               "WITCHGRID_DATA_DIR": str(root / "data"),
               "WITCHGRID_LOCAL_SERVICES": str(root / "declarations"),
               "PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C"}
        source = effects.inventory.pinned_source("agent/services.hml", env)
        fragments = [effects.extract(source, start, end, digest)
                     for start, end, digest in effects.FRAGMENTS]
        fixture = effects.CALLER.encode() + b"\n".join(fragments) + effects.INVOKE.encode()
        (root / "effects.hml").write_bytes(fixture)
        subprocess.run([compiler, "effects.hml", "--runtime", compiler.parent, "-o", "effects"],
                       cwd=root, env=env, check=True, timeout=60)
        sample = dict(now=effects.NOW, rows=[
            effects.row("ordinary", 10, "ordinary"),
            effects.row("server", 20, "server", share_role="server", share_key="shared"),
            effects.row("later", 30, "local", state="stopped"),
        ], members=[{"profile": "alpha", "profile_json": '{"binary":"member"}'},
                    {"profile": "beta", "profile_json": "malformed"}], apps=[
            {"pid": 10, "gpu_index": 0, "used_mb": 3},
            {"pid": 20, "gpu_index": 1, "used_mb": 2147483647},
            {"pid": 20, "gpu_index": 1, "used_mb": 5},
        ], gpus=None, fail_write=None)
        result = subprocess.run([root / "effects"], cwd=root, env=env | {
            "PATH": str(root / "empty"), "ORACLE_SAMPLE": json.dumps(sample),
        }, check=True, capture_output=True, timeout=10)
        actual = json.loads(result.stdout)
        assert not result.stderr, result.stderr
        assert actual["trace"] == observed["success"]["trace"][:6], actual
        assert actual["writes"] == ["ordinary"], actual
        assert actual["measurement"] is None, actual
        assert actual["error"].endswith("Integer overflow: i32 addition"), actual
        observed["accumulation-overflow-before-update"] = actual
        print(f"accumulation-overflow-before-update: {json.dumps(actual)}", flush=True)

    subprocess.run([rust_test, "--ignored", "--exact",
                    "binary_compose::write_callback::measurement_write_matches_pinned_source"],
                   input=json.dumps(observed), text=True, check=True, timeout=30)
    print("v0.9.7 measurement write callback oracle passed: 4 cases", flush=True)


if __name__ == "__main__":
    main()
