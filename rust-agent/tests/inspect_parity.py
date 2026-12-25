#!/usr/bin/python3 -I
"""Differential test: Rust `witchgrid-inspect` against the v0.9.7 release CLI.

Generates small synthetic GGUF fixtures (sparse files for large sizes) in a
private temp dir, runs the checksum-verified oracle copy and the Rust binary
on each, and compares (stdout, stderr, exit status). Every run has a 20 s
timeout and a 2 GiB address-space limit.

    cargo build --locked --bin witchgrid-inspect
    WITCHGRID_HEMLOCK_INSPECT_ORACLE=/abs/witchgrid-inspect-linux-x86_64 \\
        /usr/bin/python3 -I tests/inspect_parity.py [-v] [--record]

`--record` rewrites tests/inspect_recorded.json (the byte fixtures with the
oracle's outputs) which `recorded_v097_outputs_replay` in
src/catalog/inspect_tests.rs replays under `cargo test` without the oracle.
Stdlib only.
"""

import contextlib
import hashlib
import json
import os
import resource
import shutil
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ORACLE_ENV = "WITCHGRID_HEMLOCK_INSPECT_ORACLE"
SHA256 = "386f5fec06f4f2df7af69887c5a2d3d245bccbf90aa309befd156e8b9fc3ea63"
CRATE = Path(__file__).resolve().parent.parent
RUST = CRATE / "target/debug/witchgrid-inspect"
RECORDED = CRATE / "tests/inspect_recorded.json"
TIMEOUT = 20
MEMORY = 2 << 30
PLACEHOLDER = "{path}"
LIMIT = 256 * 1024  # INSPECT_MAX_STRING
TOTAL = 4 * 1024 * 1024  # INSPECT_MAX_STRING_TOTAL

# Where the oracle hangs, crashes, OOMs or prints garbage, Rust fails fast with
# a clear error instead. Each entry: case name -> (reason, expected oracle
# behavior, exact Rust outcome as (stdout, stderr, status)). Filled in for the
# path-dependent cases in DeviationCases.
DECIDED_DEVIATIONS = {
    "fifo": (
        "The release fopen()s a FIFO and blocks until a writer appears (no "
        "timeout). Rust stats first and refuses FIFOs with a clear error.",
        "timeout",
        ("", "Uncaught exception: Failed to open '{path}' with mode 'r': refusing to wait on a FIFO\n", 1),
    ),
    "string_over_inspect_limit": (
        "The release builds strings rune by rune in quadratic time; Rust refuses "
        "any key or string value over 256 KiB. Just over the limit the release "
        "still finishes (about 1 s) and prints the full name.",
        "exit 0",
        ("", f"Uncaught exception: gguf: string length over the inspect limit of {LIMIT} bytes ({LIMIT + 1})\n", 1),
    ),
    "string_1mib_name": (
        "Same quadratic build: a 1 MiB general.name can take the release over 20 s "
        "(hours at its 64 MiB cap).",
        "timeout",
        ("", f"Uncaught exception: gguf: string length over the inspect limit of {LIMIT} bytes ({1 << 20})\n", 1),
    ),
    "string_1mib_key": (
        "Keys are built the same way as values.",
        "timeout",
        ("", f"Uncaught exception: gguf: string length over the inspect limit of {LIMIT} bytes ({1 << 20})\n", 1),
    ),
    "string_total_over_inspect_limit": (
        "Many strings under the per-string limit still add up (each about 1 s at "
        "256 KiB); Rust caps the per-file total at 4 MiB.",
        "timeout",
        ("", f"Uncaught exception: gguf: metadata strings over the inspect total of {TOTAL} bytes\n", 1),
    ),
}

# ── GGUF builders ────────────────────────────────────────────────────

U8, I8, U16, I16, U32, I32, F32, BOOL, STR, ARR, U64, I64, F64 = range(13)


def s(b):
    if isinstance(b, str):
        b = b.encode("latin-1")
    return struct.pack("<Q", len(b)) + b


def kv(key, t, payload):
    return s(key) + struct.pack("<I", t) + payload


def u32(key, v):
    return kv(key, U32, struct.pack("<I", v))


def u64(key, v):
    return kv(key, U64, struct.pack("<Q", v % (1 << 64)))


def st(key, v):
    return kv(key, STR, s(v))


def f32(key, v=1.0):
    return kv(key, F32, struct.pack("<f", v))


def arr(key, elem, count, body=b""):
    return kv(key, ARR, struct.pack("<IQ", elem, count % (1 << 64)) + body)


def gguf(kvs, version=3, tensors=0, count=None):
    n = len(kvs) if count is None else count
    return b"GGUF" + struct.pack("<IQQ", version, tensors % (1 << 64), n % (1 << 64)) + b"".join(kvs)


def model(arch="llama", layers=32, heads=32, kv_heads=8, embed=4096, ctx=8192, name="Model"):
    out = [st("general.architecture", arch)]
    a = arch if isinstance(arch, str) else arch.decode("latin-1")
    for suffix, value in (
        ("block_count", layers),
        ("attention.head_count", heads),
        ("attention.head_count_kv", kv_heads),
        ("embedding_length", embed),
        ("context_length", ctx),
    ):
        if value is None:
            continue
        key = (a + "." + suffix).encode("latin-1")
        out.append(value(key) if callable(value) else u32(key, value))
    if name is not None:
        out.append(st("general.name", name))
    return out


def replace(kvs, key, entry):
    """model() with `key`'s entry swapped for `entry` (or dropped)."""
    key = key.encode("latin-1")

    def key_of(entry):
        n = struct.unpack("<Q", entry[:8])[0]
        return entry[8:8 + n]

    out = [e for e in kvs if key_of(e) != key]
    if entry is not None:
        out.append(entry)
    return out


def scalar_entries(key):
    """`key` with every GGUF metadata value type."""
    return {
        "u8": kv(key, U8, b"\x07"),
        "i8": kv(key, I8, b"\xff"),
        "u16": kv(key, U16, b"\x01\x02"),
        "i16": kv(key, I16, b"\xff\xff"),
        "u32": kv(key, U32, struct.pack("<I", 40)),
        "i32": kv(key, I32, struct.pack("<i", -1)),
        "f32": kv(key, F32, struct.pack("<f", 32.0)),
        "bool": kv(key, BOOL, b"\x01"),
        "string": kv(key, STR, s("24")),
        "array": arr(key, U32, 2, struct.pack("<II", 1, 2)),
        "u64": kv(key, U64, struct.pack("<Q", 1 << 40)),
        "i64": kv(key, I64, struct.pack("<q", -3)),
        "f64": kv(key, F64, struct.pack("<d", 32.0)),
    }


def byte_cases():
    """(name, bytes, total_size or None) — deterministic."""
    cases = []

    def add(name, data, size=None, record=True):
        cases.append((name, data, size, record))

    MB = 1 << 20
    GB = 1 << 30
    # Valid models across architectures and context branches.
    add("llama_gqa", gguf(model()), 5 * MB)
    add("llama_mistral_nemo_lie", gguf(model(ctx=1024000, name="Mistral-Nemo")), 123457 + 400)
    add("llama_1024001_no_override", gguf(model(ctx=1024001)))
    add("qwen2_1024000_no_override", gguf(model("qwen2", 28, 28, 4, 3584, 1024000)))
    add("LLAMA_case_no_override", gguf(model("LLAMA", ctx=1024000)))
    add("gemma_mha_no_kv_key", gguf(model("gemma", 28, 16, None, 3072, 8192)))
    add("phi3_mha_kv_equal", gguf(model("phi3", 32, 32, 32, 3072, 131072)))
    add("mixtral_sparse_26g", gguf(model("llama", 32, 32, 8, 4096, 32768)), 26 * GB)
    add("sparse_70g_only_80gb_fits", gguf(model("llama", 80, 64, 8, 8192, 131072)), 70 * GB)
    add("sparse_100g_nothing_fits", gguf(model()), 100 * GB)
    add("tiny_model_huge_ctx_cap", gguf(model("bert", 2, 2, None, 8, 512)))
    add("ctx_zero_no_cap", gguf(model(ctx=0)))
    add("ctx_missing", gguf(model(ctx=None)))
    add("ctx_f32_is_null", gguf(model(ctx=f32)))
    add("ctx_u64_max_negative", gguf(model(ctx=lambda k: u64(k, -1))))
    add("ctx_string_numeric", gguf(model(ctx=lambda k: st(k, "100"))))
    add("ctx_string_1024000_llama", gguf(model(ctx=lambda k: st(k, "1024000"))))
    add("ctx_string_empty", gguf(model(ctx=lambda k: st(k, ""))))
    add("ctx_string_sparse_headroom_zero", gguf(model(ctx=lambda k: st(k, "x"))), 100 * GB)
    add("tensor_count_u64_max", gguf(model(), tensors=-1))
    add("tensor_count_2_63", gguf(model(), tensors=1 << 63))
    # Names.
    add("name_missing", gguf(model(name=None)))
    add("name_f32_unset", gguf(model(name=None) + [f32("general.name")]))
    add("name_int", gguf(model(name=None) + [u32("general.name", 7)]))
    add("name_nul_latin1", gguf(model(name=b"Caf\xc3\xa9\x00 \xff")))
    add("name_long_wanted_300", gguf(model(name="n" * 300)))
    add("name_array_keeps_earlier", gguf(model(name="First") + [arr("general.name", U8, 1, b"\x01")]))
    add("name_duplicate_later_wins", gguf(model(name="First") + [st("general.name", "Second")]))
    add("name_at_inspect_limit", gguf(model(name="N" * LIMIT)), record=False)
    # Architecture shapes.
    add("arch_missing", gguf(model()[1:]))
    add("arch_f32_null", gguf([f32("general.architecture")] + model()[1:]))
    add("arch_array_missing", gguf([arr("general.architecture", U8, 1, b"\x01")] + model()[1:]))
    add("arch_int", gguf([u32("general.architecture", 5)] + model("5")[1:]))
    add("arch_u64_negative", gguf([u64("general.architecture", -1)] + model("-1")[1:]))
    add("arch_latin1", gguf(model(b"ll\xe9ma".decode("latin-1"))))
    add("arch_nul_in_key", gguf([st(b"general.\x00architecture", "llama")] + model()[1:]))
    add("arch_nul_in_value", gguf(model() + [st("general.architecture", b"lla\x00ma")]))
    add("arch_duplicate_later_wins", gguf(model() + [st("general.architecture", "qwen2")] + model("qwen2", 2, 2, 1, 64, 4096)[1:]))
    add("arch_long_300", gguf(model("a" * 300)))
    add("arch_long_64k", gguf(model("a" * 65536)), record=False)
    add("key_at_inspect_limit", gguf(model() + [u32("k" * LIMIT, 1)]), record=False)
    add("arch_empty", gguf(model("")))
    # Shape branches.
    add("odd_heads_4097_over_32", gguf(model(embed=4097, kv_heads=None, name=None)))
    add("zero_heads", gguf(model(heads=0)))
    add("zero_kv_heads", gguf(model(kv_heads=0)))
    add("negative_heads_u64", gguf(model(heads=lambda k: u64(k, -1))))
    add("i64_min_over_minus_one", gguf(model(embed=lambda k: u64(k, 1 << 63), heads=lambda k: u64(k, -1))))
    add("embed_2_62_over_1", gguf(model(embed=lambda k: u64(k, 1 << 62), heads=1, kv_heads=1)))
    add("missing_block_count", gguf(model(layers=None)))
    add("missing_heads", gguf(model(heads=None)))
    add("missing_embedding", gguf(model(embed=None)))
    add("heads_f32_null", gguf(model(heads=f32)))
    add("kv_f32_null_falls_back", gguf(model(kv_heads=f32)))
    add("heads_string", gguf(model(heads=lambda k: st(k, "32"))))
    add("embed_string", gguf(model(embed=lambda k: st(k, "4096"))))
    add("layers_and_kv_string_error_order", gguf(model(layers=lambda k: st(k, "abc"), kv_heads=lambda k: st(k, "xyz"))))
    add("kv_string_fraction", gguf(model(kv_heads=lambda k: st(k, "2.5"))))
    for label, text in [
        ("hex", "0x20"), ("octal", "040"), ("leading_space", " 32"), ("plus", "+32"),
        ("negative", "-5"), ("garbage", "abc"), ("empty", ""), ("trailing", "1.x"),
        ("inf_ctx", "1e-320"), ("range_ctx", "1e-290"), ("nan", "nan(e)"),
        ("minus_nan", "-nan(e)"), ("overflow_inf", "1e400"), ("erange_int", "99999999999999999999"),
        ("hexfloat", "0x1p3"), ("latin1", "\xe9" * 200), ("short_256", "1" * 256),
        ("long_257_dropped", "1" * 257),
    ]:
        add(f"layers_string_{label}", gguf(model(layers=lambda k, t=text: st(k, t.encode("latin-1")))))
    add("short_rule_counts_chars_not_bytes", gguf(model(layers=lambda k: st(k, b"\xe9" * 200))))
    add("long_string_keeps_earlier", gguf(model() + [st("llama.block_count", "9" * 257)]))
    add("short_string_rule_ignores_nul", gguf(model() + [st("llama.block_count", b"1" * 256 + b"\x00\x00")]))
    for t, entry in scalar_entries("llama.block_count").items():
        add(f"layers_type_{t}", gguf(replace(model(), "llama.block_count", entry)))
    for t, entry in scalar_entries("llama.context_length").items():
        add(f"ctx_type_{t}", gguf(replace(model(), "llama.context_length", entry)))
    for t, entry in scalar_entries("general.name").items():
        add(f"name_type_{t}", gguf(replace(model(), "general.name", entry)))
    every = [entry for t, entry in scalar_entries("x").items()]
    sizes = {U8: 1, I8: 1, BOOL: 1, U16: 2, I16: 2, U32: 4, I32: 4, F32: 4, U64: 8, I64: 8, F64: 8}
    every += [arr(f"arr.{t}", t, 2, s("a") + s("bc") if t == STR else b"\x00" * (2 * sizes[t])) for t in range(13) if t != ARR]
    every += [arr("arr.nested", ARR, 2, struct.pack("<IQ", U8, 1) + b"\x01" + struct.pack("<IQ", STR, 1) + s("z"))]
    every += [arr("arr.empty_unknown", 13, 0), arr("arr.empty", U8, 0)]
    add("every_value_type_unrelated_keys", gguf(model() + every))
    # Header and structure errors.
    add("empty_file", b"")
    for n in range(1, 4):
        add(f"magic_prefix_{n}", b"GGUF"[:n])
    add("magic_GX", b"GX")
    add("bad_magic", b"GGUX" + gguf(model())[4:])
    add("lowercase_magic", b"gguf" + gguf(model())[4:])
    for v in (0, 1, 2, 4, 0x7FFFFFFF, 0x80000000, 0xFFFFFFFF):
        add(f"version_{v}", gguf(model(), version=v))
    for label, count in [("cap_plus_1", (1 << 20) + 1), ("u64_max", -1), ("2_63", 1 << 63), ("cap_exact", 1 << 20)]:
        add(f"kv_count_{label}", gguf(model(), count=count))
    add("kv_count_more_than_present", gguf(model(), count=12))
    for label, n in [("2_63", 1 << 63), ("u64_max", -1), ("cap_plus_1", (64 << 20) + 1), ("over_file", 4096)]:
        add(f"key_length_{label}", gguf([], count=1) + struct.pack("<Q", n % (1 << 64)) + b"padding!")
        add(f"value_length_{label}", gguf(model(), count=8) + s("k") + struct.pack("<IQ", STR, n % (1 << 64)) + b"padding!")
        add(f"array_string_elem_length_{label}", gguf(model() + [arr("a", STR, 1, struct.pack("<Q", n % (1 << 64)))]))
    for label, n in [("cap_plus_1", (256 << 20) + 1), ("u64_max", -1), ("2_63", 1 << 63), ("over_file", 1 << 30)]:
        add(f"array_count_{label}", gguf(model() + [arr("a", U8, n)]))
    add("type_13", gguf(model() + [kv("x", 13, b"\x00" * 8)]))
    add("type_2_31", gguf(model() + [kv("x", 0x80000000, b"")]))
    add("type_u32_max", gguf(model() + [kv("x", 0xFFFFFFFF, b"")]))
    add("array_elem_13_empty_ok", gguf(model() + [arr("a", 13, 0)]))
    add("array_elem_13_one", gguf(model() + [arr("a", 13, 1, b"\x00" * 8)]))
    add("array_elem_2_31", gguf(model() + [arr("a", 0x80000000, 1)]))

    def nested(levels):
        """`levels` nested arrays, the innermost holding one u8."""
        payload = struct.pack("<IQ", ARR, 1) * (levels - 1) + struct.pack("<IQ", U8, 1) + b"\x07"
        return kv("deep", ARR, payload)

    add("nesting_64_ok", gguf(model() + [nested(64)]))
    add("nesting_65_too_deep", gguf(model() + [nested(65)]))
    add("nesting_deep_empty_inner", gguf(model() + [arr("deep", ARR, 1, struct.pack("<IQ", ARR, 1) * 63 + struct.pack("<IQ", U8, 0))]))
    # Short reads that the release accepts or reports by buffer index.
    add("last_f32_short_accepted", gguf(model() + [kv("x", F32, b"\x01\x02")]))
    add("last_f64_short_accepted", gguf(model() + [kv("x", F64, b"\x01")]))
    add("last_u8_array_short_accepted", gguf(model() + [arr("a", U8, 50, b"\x01")]))
    add("last_string_array_body_short_accepted", gguf(model() + [arr("a", STR, 1, struct.pack("<Q", 40) + b"abc")]))
    add("string_array_second_elem_missing", gguf(model() + [arr("a", STR, 2, s("a"))]))
    add("value_string_short", gguf(model() + [kv("k", STR, struct.pack("<Q", 30) + b"abc")]))
    add("u16_one_byte", gguf(model() + [kv("k", U16, b"\x01")]))
    add("u8_missing", gguf(model() + [kv("k", U8, b"")]))
    add("short_then_more_keys", gguf(model() + [kv("x", F32, b"\x01")], count=len(model()) + 2))
    base = gguf(model(name=None))
    for cut in range(len(base)):
        add(f"truncated_at_{cut}", base[:cut])
    return cases


def write_fixture(path, data, size):
    path.write_bytes(data)
    if size is not None and size > len(data):
        os.truncate(path, size)  # sparse


# ── running ──────────────────────────────────────────────────────────


def copy_verified_oracle(destination):
    source = Path(os.environ.get(ORACLE_ENV, ""))
    if not source.is_absolute() or not source.is_file():
        raise ValueError(f"set {ORACLE_ENV} to the absolute path of the v0.9.7 witchgrid-inspect Linux x86-64 release binary")
    # Verify the private copy we execute, so a swapped source cannot run.
    shutil.copyfile(source, destination)
    digest = hashlib.sha256(destination.read_bytes()).hexdigest()
    if digest != SHA256:
        raise ValueError(f"v0.9.7 inspect SHA-256 mismatch (got {digest}, expected {SHA256})")
    destination.chmod(0o700)


def limit_memory():
    resource.setrlimit(resource.RLIMIT_AS, (MEMORY, MEMORY))


def run(binary, args, cwd):
    """(stdout, stderr, status) or ("timeout", ...)."""
    try:
        r = subprocess.run(
            [str(binary), *args],
            capture_output=True,
            timeout=TIMEOUT,
            cwd=cwd,
            env={"PATH": "/usr/bin:/bin", "LANG": "C"},
            preexec_fn=limit_memory,
        )
    except subprocess.TimeoutExpired:
        return ("timeout", None, None)
    return (r.stdout, r.stderr, r.returncode)


def text(outcome, path):
    """Decode and replace the fixture path with the placeholder."""
    out, err, status = outcome
    if out == "timeout":
        return outcome
    p = str(path)
    return (out.decode().replace(p, PLACEHOLDER), err.decode().replace(p, PLACEHOLDER), status)


class Harness(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not RUST.is_file():
            raise unittest.SkipTest(f"build {RUST} first: cargo build --locked --bin witchgrid-inspect")
        cls.tmp = Path(tempfile.mkdtemp(prefix="wg-inspect-"))
        cls.oracle = cls.tmp / "oracle-inspect"
        copy_verified_oracle(cls.oracle)
        cls.cases = cls.tmp / "cases"
        cls.cases.mkdir()

    @classmethod
    def tearDownClass(cls):
        if getattr(cls, "tmp", None):
            for p in cls.tmp.rglob("*"):
                with contextlib.suppress(OSError):
                    p.chmod(0o700)
            shutil.rmtree(cls.tmp, ignore_errors=True)

    def both(self, args, cwd=None):
        cwd = cwd or self.tmp
        return run(self.oracle, args, cwd), run(RUST, args, cwd)


class ByteFixtureParity(Harness):
    def test_every_byte_fixture_matches_the_release(self):
        recorded = []
        names = set()
        for name, data, size, record in byte_cases():
            self.assertNotIn(name, names)
            names.add(name)
            path = self.cases / f"{name}.gguf"
            write_fixture(path, data, size)
            oracle, rust = self.both([str(path)])
            with self.subTest(case=name):
                self.assertNotIn(name, DECIDED_DEVIATIONS)
                self.assertNotEqual(oracle[0], "timeout", "oracle timed out: record a decided deviation")
                self.assertNotEqual(rust[0], "timeout", "Rust timed out")
                self.assertEqual(rust, oracle)
                if record:
                    out, err, status = text(oracle, path)
                    recorded.append({
                        "name": name,
                        "hex": data.hex(),
                        "size": size if size is not None else len(data),
                        "stdout": out,
                        "stderr": err,
                        "status": status,
                    })
            path.unlink()
        self.assertGreater(len(names), 200)
        if "--record" in sys.argv[1:] or os.environ.get("INSPECT_RECORD") == "1":
            RECORDED.write_text(json.dumps({"placeholder": PLACEHOLDER, "cases": recorded}, indent=1) + "\n")


class CommandLineParity(Harness):
    def setUp(self):
        self.model = self.cases / "model.gguf"
        write_fixture(self.model, gguf(model()), None)

    def check(self, args, cwd=None):
        oracle, rust = self.both(args, cwd)
        self.assertNotEqual(oracle[0], "timeout")
        self.assertEqual(rust, oracle)
        return oracle

    def test_no_args_prints_usage_and_exits_zero(self):
        out, err, status = self.check([])
        self.assertEqual((out, err, status), (b"", b"usage: witchgrid-inspect <path-to-model.gguf>\n", 0))

    def test_extra_args_are_ignored(self):
        out, _, status = self.check([str(self.model), "extra", "--flag"])
        self.assertEqual(status, 0)
        self.assertIn(b"trained ctx: 8192 tokens", out)
        self.assertEqual(self.check(["/nonexistent/x", str(self.model)])[2], 1)

    def test_relative_and_empty_paths(self):
        self.assertEqual(self.check(["model.gguf"], cwd=self.cases)[2], 0)
        self.assertIn(b"Failed to stat '': No such file or directory", self.check([""])[1])

    def test_missing_file_and_dangling_symlink(self):
        self.assertIn(b"Failed to stat", self.check([str(self.cases / "missing.gguf")])[1])
        link = self.cases / "dangling.gguf"
        link.symlink_to(self.cases / "nowhere")
        self.check([str(link)])

    def test_directory_is_a_read_error(self):
        _, err, _ = self.check([str(self.cases)])
        self.assertIn(b"Is a directory", err)

    def test_dev_null_and_socket(self):
        self.check(["/dev/null"])
        sock_path = self.cases / "sock"
        with socket.socket(socket.AF_UNIX) as sock:
            sock.bind(str(sock_path))
            self.assertIn(b"No such device or address", self.check([str(sock_path)])[1])

    def test_unreadable_file(self):
        locked = self.cases / "locked.gguf"
        write_fixture(locked, gguf(model()), None)
        locked.chmod(0)
        if os.geteuid() == 0:
            # Root reads it anyway; still compared, just not a permission case.
            self.check([str(locked)])
            return
        self.assertIn(b"Permission denied", self.check([str(locked)])[1])

    def test_long_paths_truncate_error_buffers(self):
        for n in (300, 490, 600, 4000):
            missing = "/" + "a" * n
            _, err, _ = self.check([missing])
            self.assertLessEqual(len(err), len("Uncaught exception: ") + 511 + 1)
        deep = self.cases
        for _ in range(4):
            deep = deep / ("d" * 120)
        deep.mkdir(parents=True)
        long_model = deep / "model.gguf"
        write_fixture(long_model, b"GGUX", None)
        self.check([str(long_model)])  # thrown strings are not truncated
        write_fixture(long_model, gguf(model()), None)
        self.check([str(long_model)])

    def test_non_utf8_path(self):
        odd = os.fsencode(self.cases) + b"/caf\xe9.gguf"
        with open(odd, "wb") as f:
            f.write(gguf(model()))
        oracle = run(self.oracle, [odd], self.tmp)
        rust = run(RUST, [odd], self.tmp)
        self.assertEqual(rust, oracle)


class DeviationCases(Harness):
    """Named, decided deviations: Rust asserted exactly, oracle recorded."""

    def test_fifo(self):
        reason, oracle_expected, rust_expected = DECIDED_DEVIATIONS["fifo"]
        fifo = self.cases / "model.fifo"
        os.mkfifo(fifo)
        self.assertTrue(stat.S_ISFIFO(os.stat(fifo).st_mode))
        rust = text(run(RUST, [str(fifo)], self.tmp), fifo)
        self.assertEqual(rust, rust_expected, reason)
        oracle = run(self.oracle, [str(fifo)], self.tmp)
        self.assertEqual(oracle[0], oracle_expected, reason)

    def deviation(self, name, data):
        reason, oracle_expected, rust_expected = DECIDED_DEVIATIONS[name]
        path = self.cases / f"{name}.gguf"
        write_fixture(path, data, None)
        self.assertEqual(text(run(RUST, [str(path)], self.tmp), path), rust_expected, reason)
        oracle = run(self.oracle, [str(path)], self.tmp)
        if oracle_expected == "timeout":
            # How slow the release's quadratic string build is depends on the
            # runner: a fast one can finish inside TIMEOUT. That's the
            # release's speed, not a Rust behavior, so either outcome is
            # accepted here; Rust's exact refusal above is the contract.
            self.assertTrue(oracle[0] == "timeout" or oracle[2] == 0, reason)
        else:
            self.assertEqual(oracle[2], 0, reason)
            self.assertIn(b"N" * (LIMIT + 1), oracle[0])
        path.unlink()

    def test_string_over_inspect_limit(self):
        self.deviation("string_over_inspect_limit", gguf(model(name="N" * (LIMIT + 1))))

    def test_string_1mib_name(self):
        self.deviation("string_1mib_name", gguf(model(name="N" * (1 << 20))))

    def test_string_1mib_key(self):
        self.deviation("string_1mib_key", gguf(model() + [u32("k" * (1 << 20), 1)]))

    def test_string_total_over_inspect_limit(self):
        filler = [st(f"filler.{i}", "f" * (LIMIT - 16)) for i in range(40)]  # the release needs ~1 s each
        self.deviation("string_total_over_inspect_limit", gguf(model() + filler))

    def test_every_deviation_has_a_test(self):
        tests = {name[5:] for name in dir(self) if name.startswith("test_")}
        self.assertLessEqual(set(DECIDED_DEVIATIONS), tests)


class OracleValidation(unittest.TestCase):
    def test_rejects_relative_and_mismatched_oracles(self):
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "copy"
            bogus = Path(tmp) / "bogus"
            bogus.write_bytes(b"not the release")
            saved = os.environ.get(ORACLE_ENV)
            try:
                os.environ[ORACLE_ENV] = "relative/path"
                with self.assertRaises(ValueError):
                    copy_verified_oracle(dest)
                os.environ[ORACLE_ENV] = str(bogus)
                with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                    copy_verified_oracle(dest)
            finally:
                if saved is None:
                    os.environ.pop(ORACLE_ENV, None)
                else:
                    os.environ[ORACLE_ENV] = saved


if __name__ == "__main__":
    print("decided deviations:", file=sys.stderr)
    for name, (reason, oracle, _) in DECIDED_DEVIATIONS.items():
        print(f"  {name}: oracle={oracle}; {reason}", file=sys.stderr)
    argv = [a for a in sys.argv if a != "--record"]
    unittest.main(argv=argv)
