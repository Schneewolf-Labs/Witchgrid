use super::*;
use crate::catalog::gguf::tests::{TempDir, gguf, kv, llama_kvs, str_kv, u32_kv};
use serde::Deserialize;
use std::{fs, os::unix::ffi::OsStrExt, path::Path};

fn parsed(values: [Option<Value>; 5], file_size: i64) -> Parsed {
    Parsed {
        file_size,
        tensor_count: 0,
        architecture: Some(Value::Str("llama".into())),
        name: None,
        arch_values: values,
    }
}

/// layers, embed, heads, kv heads, context.
fn shape(layers: i64, embed: i64, heads: i64, kv: Option<i64>, ctx: Option<i64>) -> Parsed {
    parsed(
        [
            Some(Value::Int(layers)),
            Some(Value::Int(embed)),
            Some(Value::Int(heads)),
            kv.map(Value::Int),
            ctx.map(Value::Int),
        ],
        0,
    )
}

fn fault(text: &str) -> Fault {
    Fault(text.as_bytes().to_vec())
}

/// Hemlock 2.16.0 formats floats with the platform's `snprintf("%.15g")`
/// (`runtime/src/builtins.c::hml_format_float_for_string`), and so does
/// `format_f64`. glibc prints the sign of a NaN; Apple's libc drops it
/// (`Libc stdio/FreeBSD/vfprintf.c`: `cp = "nan"; sign = '\0';`), so the
/// release prints `-nan` on Linux and `nan` on macOS for the same value.
const NEG_NAN: &str = if cfg!(target_os = "macos") {
    "nan"
} else {
    "-nan"
};

#[test]
fn floats_print_like_hemlock() {
    for (value, text) in [
        (15500.0, "15500.0"),
        (131072.0, "131072.0"),
        (5.00028610229492, "5.00028610229492"),
        (0.000115257687866688, "0.000115257687866688"),
        (2.03028321266174e-07, "2.03028321266174e-07"),
        (4.096e23, "4.096e+23"),
        (1e15, "1e+15"),
        (123456789012345.0, "123456789012345.0"),
        (0.0, "0.0"),
        (-0.0, "-0.0"),
        (0.1, "0.1"),
        (f64::INFINITY, "inf"),
        (f64::NEG_INFINITY, "-inf"),
        (f64::NAN, "nan"),
        (-f64::NAN, NEG_NAN),
    ] {
        assert_eq!(format_f64(value), text, "{value}");
    }
}

#[test]
fn i64_conversion_uses_the_runtime_window() {
    assert_eq!(f64_to_i64(-1.9).unwrap(), -1);
    assert_eq!(f64_to_i64(1.9).unwrap(), 1);
    assert_eq!(
        f64_to_i64(9_223_372_036_854_774_784.0).unwrap(),
        9_223_372_036_854_774_784
    );
    assert_eq!(f64_to_i64(-9_223_372_036_854_775_808.0).unwrap(), i64::MIN);
    let range = fault("Float value out of range for integer conversion to i64");
    assert_eq!(f64_to_i64(9_223_372_036_854_775_808.0), Err(range.clone()));
    assert_eq!(f64_to_i64(-9_223_372_036_854_777_856.0), Err(range));
    assert_eq!(
        f64_to_i64(f64::NAN),
        Err(fault("Cannot convert NaN to i64"))
    );
    assert_eq!(
        f64_to_i64(f64::INFINITY),
        Err(fault("Cannot convert Infinity to i64"))
    );
    assert_eq!(
        f64_to_i64(f64::NEG_INFINITY),
        Err(fault("Cannot convert -Infinity to i64"))
    );
}

#[test]
fn f64_of_strings_parses_like_the_runtime() {
    let parse = |s: &str| to_f64(&Value::Str(s.into()));
    for (text, value) in [
        ("32", 32.0),
        ("0x20", 32.0),
        ("040", 32.0),
        (" 32", 32.0),
        ("+32", 32.0),
        ("-5", -5.0),
        ("2.5", 2.5),
        ("1e400", f64::INFINITY),
        ("99999999999999999999", 1e20),
    ] {
        assert_eq!(parse(text).unwrap(), value, "{text}");
    }
    assert!(parse("nan(e)").unwrap().is_nan());
    assert_eq!(
        parse(""),
        Err(fault("Cannot convert empty string to number"))
    );
    assert_eq!(parse("abc"), Err(fault("Cannot parse 'abc' as integer")));
    assert_eq!(
        parse("0x1p3"),
        Err(fault("Cannot parse '0x1p3' as integer"))
    );
    assert_eq!(parse("1.x"), Err(fault("Cannot parse '1.x' as number")));
    assert_eq!(to_f64(&Value::Int(-3)).unwrap(), -3.0);
    // Runtime errors are formatted into a 1024-byte buffer.
    let long = "\u{e9}".repeat(600);
    assert_eq!(parse(&long).unwrap_err().0.len(), 1023);
}

#[test]
fn kv_cost_covers_gqa_mha_odd_and_bad_heads() {
    // GQA: 2 * 32 layers * 8 kv heads * 128 head_dim * bytes.
    let gqa = shape(32, 4096, 32, Some(8), Some(8192));
    assert_eq!(kv_per_token_bytes(&gqa, "f16").unwrap(), 131072.0);
    assert_eq!(kv_per_token_bytes(&gqa, "q4_0").unwrap(), 36864.0);
    // MHA: missing kv heads falls back to heads.
    let mha = shape(32, 4096, 32, None, None);
    assert_eq!(kv_per_token_bytes(&mha, "f16").unwrap(), 524288.0);
    // head_dim truncates 4097 / 32.
    assert_eq!(
        kv_per_token_bytes(&shape(32, 4097, 32, None, None), "f16").unwrap(),
        524288.0
    );
    assert_eq!(
        kv_per_token_bytes(&shape(32, 4096, 0, None, None), "f16"),
        Err(fault("gguf: attention.head_count is zero for llama"))
    );
    assert_eq!(
        kv_per_token_bytes(&shape(32, i64::MIN, -1, None, None), "f16"),
        Err(fault(
            "Float value out of range for integer conversion to i64"
        ))
    );
    assert!(kv_per_token_bytes(&shape(32, 4096, -1, Some(8), None), "f16").unwrap() < 0.0);
    assert_eq!(
        kv_per_token_bytes(&gqa, "q3"),
        Err(fault("unknown kv cache type: q3"))
    );
    for kv_type in ["fp16", "f32", "fp32", "q8_0", "q5_0"] {
        assert!(kv_per_token_bytes(&gqa, kv_type).is_ok());
    }

    let mut missing = gqa.clone();
    missing.arch_values[BLOCK_COUNT] = Some(Value::Null);
    assert_eq!(
        kv_per_token_bytes(&missing, "f16"),
        Err(fault("missing required architecture metadata for llama"))
    );
    let mut text_heads = gqa.clone();
    text_heads.arch_values[HEAD_COUNT] = Some(Value::Str("32".into()));
    assert_eq!(
        kv_per_token_bytes(&text_heads, "f16"),
        Err(fault(NON_NUMERIC))
    );
    let mut text_layers = gqa.clone();
    text_layers.arch_values[BLOCK_COUNT] = Some(Value::Str("0x20".into()));
    assert_eq!(kv_per_token_bytes(&text_layers, "f16").unwrap(), 131072.0);
    let mut no_arch = gqa;
    no_arch.architecture = Some(Value::Null);
    assert_eq!(
        kv_per_token_bytes(&no_arch, "f16"),
        Err(fault("no general.architecture in metadata"))
    );
}

#[test]
fn context_override_applies_only_to_llama_1024000() {
    let lie = shape(32, 4096, 32, Some(8), Some(1024000));
    assert_eq!(claimed_context(&lie).unwrap(), Value::Int(1024000));
    assert_eq!(safe_context(&lie).unwrap(), Value::Int(131072));
    let llama = Value::Str("llama".into());
    assert_eq!(known_bad_context_override(&llama, &Value::Int(1024001)), 0);
    assert_eq!(
        known_bad_context_override(&Value::Str("qwen2".into()), &Value::Int(1024000)),
        0
    );
    assert_eq!(
        known_bad_context_override(&llama, &Value::Str("1024000".into())),
        0
    );
    assert_eq!(
        claimed_context(&shape(1, 1, 1, None, None)).unwrap(),
        Value::Int(0)
    );
}

#[test]
fn max_context_caps_at_safe_and_zeroes_when_nothing_fits() {
    // 14476 MB of headroom / 128 KiB per token, uncapped when ctx is 0.
    let open = shape(32, 4096, 32, Some(8), Some(0));
    assert_eq!(
        max_context_tokens(&open, 15500.0, "f16", 1024.0).unwrap(),
        115808
    );
    let capped = shape(32, 4096, 32, Some(8), Some(8192));
    assert_eq!(
        max_context_tokens(&capped, 15500.0, "f16", 1024.0).unwrap(),
        8192
    );
    let lie = shape(32, 4096, 32, Some(8), Some(1024000));
    assert_eq!(
        max_context_tokens(&lie, 79000.0, "q4_0", 1024.0).unwrap(),
        131072
    );
    let negative = shape(32, 4096, 32, Some(8), Some(-1));
    assert_eq!(
        max_context_tokens(&negative, 15500.0, "f16", 1024.0).unwrap(),
        115808
    );
    // The weights alone fill the card.
    let mut heavy = capped.clone();
    heavy.file_size = 15 << 30;
    assert_eq!(
        max_context_tokens(&heavy, 15500.0, "f16", 1024.0).unwrap(),
        0
    );
    // A non-positive per-token cost reports 0 before the context check.
    let mut text_ctx = shape(32, 4096, -32, Some(8), None);
    text_ctx.arch_values[CONTEXT_LENGTH] = Some(Value::Str("x".into()));
    assert_eq!(
        max_context_tokens(&text_ctx, 15500.0, "f16", 1024.0).unwrap(),
        0
    );
    text_ctx.arch_values[HEAD_COUNT] = Some(Value::Int(32));
    assert_eq!(
        max_context_tokens(&text_ctx, 15500.0, "f16", 1024.0),
        Err(fault(NON_NUMERIC))
    );
}

fn inspect(path: &Path) -> Outcome {
    run(&[OsStr::new("witchgrid-inspect"), path.as_os_str()])
}

fn stderr(outcome: &Outcome) -> String {
    String::from_utf8(outcome.stderr.clone()).unwrap()
}

#[test]
fn usage_and_extra_arguments() {
    assert_eq!(
        run(&["witchgrid-inspect"]),
        Outcome {
            stdout: Vec::new(),
            stderr: USAGE.as_bytes().to_vec(),
            status: 0,
        }
    );
    let dir = TempDir::new("inspect-args");
    let path = dir.file("m.gguf", &gguf(3, &llama_kvs("llama")).bytes);
    let with_extra = run(&[OsStr::new("x"), path.as_os_str(), OsStr::new("--extra")]);
    assert_eq!(with_extra, inspect(&path));
    assert_eq!(with_extra.status, 0);
}

#[test]
fn short_reads_fail_only_where_the_release_indexes() {
    let dir = TempDir::new("inspect-short");
    let case = |bytes: &[u8]| inspect(&dir.file("m.gguf", bytes));
    assert_eq!(
        stderr(&case(b"GG")),
        "Uncaught exception: Buffer index 2 out of bounds (length 2)\n"
    );
    assert!(stderr(&case(b"GX")).starts_with("Uncaught exception: not a GGUF file: /"));
    let mut kvs = llama_kvs("llama");
    kvs.push(kv(b"x", 6, &[1, 2]));
    assert_eq!(case(&gguf(3, &kvs).bytes).status, 0);
    let mut kvs = llama_kvs("llama");
    kvs.push(kv(b"x", 8, &[30, 0, 0, 0, 0, 0, 0, 0, b'a', b'b', b'c']));
    assert_eq!(
        stderr(&case(&gguf(3, &kvs).bytes)),
        "Uncaught exception: Buffer index 3 out of bounds (length 3)\n"
    );
    let mut kvs = llama_kvs("llama");
    kvs.push(kv(b"x", 0x8000_0000, &[]));
    assert_eq!(
        stderr(&case(&gguf(3, &kvs).bytes)),
        "Uncaught exception: Value 2147483648 out of range for i32 [-2147483648, 2147483647]\n"
    );
}

#[test]
fn directories_and_fifos_fail_fast() {
    let dir = TempDir::new("inspect-special");
    let out = inspect(&dir.0);
    assert_eq!(
        out.stderr,
        format!(
            "Uncaught exception: Read error on file '{}': Is a directory\n",
            dir.0.display()
        )
        .into_bytes()
    );
    let fifo = dir.0.join("model.fifo");
    let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let out = inspect(&fifo);
    assert_eq!(out.status, 1);
    assert!(stderr(&out).ends_with("refusing to wait on a FIFO\n"));
    let missing = inspect(&dir.0.join("missing"));
    assert!(stderr(&missing).ends_with(": No such file or directory\n"));
    let long = dir.0.join("a".repeat(255)).join("b".repeat(255)).join("c");
    assert_eq!(inspect(&long).stderr.len(), 20 + 511 + 1);
}

#[test]
fn long_keys_and_wanted_strings_are_matched_without_retaining_keys() {
    let dir = TempDir::new("inspect-long");
    // A 100 KiB architecture name and its keys, past the catalog's 64 KiB.
    let arch = format!("{}\u{e9}", "a".repeat(100 * 1024));
    let latin1: Vec<u8> = arch.chars().map(|c| c as u32 as u8).collect();
    let key = |suffix: &str| [&latin1[..], suffix.as_bytes()].concat();
    let kvs = vec![
        kv(
            b"general.\0architecture",
            8,
            &crate::catalog::gguf::tests::string(&latin1),
        ),
        kv(&key(".block_count"), 4, &2u32.to_le_bytes()),
        kv(&key(".attention.head_count"), 4, &2u32.to_le_bytes()),
        kv(&key(".embedding_length"), 4, &8u32.to_le_bytes()),
        kv(&key(".context_length"), 4, &64u32.to_le_bytes()),
        str_kv("general.name", "N".repeat(200 * 1024).as_bytes()),
        u32_kv("unrelated", 1),
    ];
    let path = dir.file("m.gguf", &gguf(3, &kvs).bytes);
    let g = read_metadata(path.as_os_str()).unwrap();
    assert_eq!(g.architecture, Some(Value::Str(arch)));
    assert_eq!(g.shape(BLOCK_COUNT), "2");
    assert_eq!(g.shape(HEAD_COUNT_KV), "null");
    assert_eq!(g.arch_values[CONTEXT_LENGTH], Some(Value::Int(64)));
    assert_eq!(g.name, Some(Value::Str("N".repeat(200 * 1024))));
    assert_eq!(kv_per_token_bytes(&g, "f16").unwrap(), 64.0);
    assert_eq!(inspect(&path).status, 0);
}

#[test]
fn inspect_string_limits_are_enforced_after_release_checks() {
    let dir = TempDir::new("inspect-limits");
    let mut kvs = llama_kvs("llama");
    kvs.push(str_kv(
        "general.name",
        &vec![b'N'; INSPECT_MAX_STRING as usize],
    ));
    assert_eq!(
        inspect(&dir.file("ok.gguf", &gguf(3, &kvs).bytes)).status,
        0
    );

    let mut kvs = llama_kvs("llama");
    kvs.push(u32_kv(&"k".repeat(INSPECT_MAX_STRING as usize + 1), 1));
    assert_eq!(
        stderr(&inspect(&dir.file("key.gguf", &gguf(3, &kvs).bytes))),
        format!(
            "Uncaught exception: gguf: string length over the inspect limit of 262144 bytes ({})\n",
            INSPECT_MAX_STRING + 1
        )
    );

    let mut kvs = llama_kvs("llama");
    let filler = vec![b'f'; INSPECT_MAX_STRING as usize - 16];
    for i in 0..17 {
        kvs.push(str_kv(&format!("filler.{i}"), &filler));
    }
    assert_eq!(
        stderr(&inspect(&dir.file("total.gguf", &gguf(3, &kvs).bytes))),
        "Uncaught exception: gguf: metadata strings over the inspect total of 4194304 bytes\n"
    );
    kvs.truncate(kvs.len() - 2);
    assert_eq!(
        inspect(&dir.file("under.gguf", &gguf(3, &kvs).bytes)).status,
        0
    );

    // The release's own range errors still win: over the file size.
    let mut bytes = gguf(3, &[]).bytes;
    bytes[16..24].copy_from_slice(&1u64.to_le_bytes());
    bytes.extend_from_slice(&(1u64 << 40).to_le_bytes());
    assert_eq!(
        stderr(&inspect(&dir.file("range.gguf", &bytes))),
        "Uncaught exception: gguf: string length out of range (1099511627776)\n"
    );
}

/// `tests/inspect_recorded.json`: byte fixtures with the v0.9.7 release's
/// (stdout, stderr, status), recorded by `tests/inspect_parity.py --record`.
#[test]
fn recorded_v097_outputs_replay() {
    #[derive(Deserialize)]
    struct Case {
        name: String,
        hex: String,
        size: u64,
        stdout: String,
        stderr: String,
        status: i32,
    }
    #[derive(Deserialize)]
    struct Recorded {
        placeholder: String,
        cases: Vec<Case>,
    }
    let recorded: Recorded =
        serde_json::from_str(include_str!("../../tests/inspect_recorded.json")).unwrap();
    assert!(recorded.cases.len() >= 400, "{}", recorded.cases.len());
    let dir = TempDir::new("inspect-recorded");
    let path = dir.0.join("case.gguf");
    let shown = path.to_str().unwrap();
    for case in &recorded.cases {
        let bytes: Vec<u8> = (0..case.hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&case.hex[i..i + 2], 16).unwrap())
            .collect();
        fs::write(&path, &bytes).unwrap();
        // Large fixtures are sparse.
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(case.size)
            .unwrap();
        // The recordings come from the Linux x86-64 release. Computed
        // negative NaNs print through libc, which drops their sign on
        // macOS (see `NEG_NAN`); echoed input strings such as `-nan(e)`
        // are copied verbatim and keep theirs.
        let stdout = case
            .stdout
            .replace("-nan bytes/token", &format!("{NEG_NAN} bytes/token"));
        let expected = Outcome {
            stdout: stdout.replace(&recorded.placeholder, shown).into_bytes(),
            stderr: case
                .stderr
                .replace(&recorded.placeholder, shown)
                .into_bytes(),
            status: case.status,
        };
        assert_eq!(inspect(&path), expected, "{}", case.name);
    }
}
