//! `witchgrid-inspect` (v0.9.7 `cp/inspect.hml`) and the GGUF sizing
//! estimators of `cp/gguf.hml` (`kv_per_token_bytes`, `claimed_context`,
//! `safe_context`, `max_context_tokens`).
//!
//! The release CLI is compiled Hemlock (2.16.0), so its output is defined by
//! the runtime as much as by the source. Kept here, all checked against the
//! pinned release binary (`tests/inspect_parity.py`):
//! - reads are `fread`s that may come back short. A short read only fails
//!   when a missing byte is indexed (`Buffer index N out of bounds (length
//!   N)`); skipped string bodies, f32/f64 values and scalar array elements
//!   that run past the end are silently accepted;
//! - `i32(...)` on a u32 type tag or version >= 2^31 fails with the runtime's
//!   range error; length/count checks compare as signed i64;
//! - metadata values are `Int` (every integer type, u64 wrapping to i64),
//!   `Str` (one code point per non-NUL byte) or `Null` (f32/f64);
//! - `/` always divides as f64; typed `i64` and `i64(...)` conversions reject
//!   NaN, infinities and values outside the runtime's i64 window;
//! - `f64(string)` parses like the runtime (`strtoll` base 0, or `strtod`
//!   when the text has `.`, `e` or `E`);
//! - f64 values print as `%.15g`, with `.0` appended to integral values;
//! - stat/open/read errors are `snprintf`ed into 512-byte buffers and
//!   runtime errors into 1024-byte buffers (truncated by bytes);
//! - an uncaught exception prints `Uncaught exception: <message>` to stderr
//!   and exits 1 after the stdout written so far; usage exits 0.
//!
//! Rust-only (decided deviations, see `tests/inspect_parity.py`):
//! - a FIFO is refused instead of blocking in `open`;
//! - the release builds every key and string value one rune at a time in
//!   quadratic time (about 1 s at 256 KiB, over 20 s at 1 MiB, hours at its
//!   64 MiB cap). Rust refuses a key or string value longer than
//!   [`INSPECT_MAX_STRING`] bytes, or more than [`INSPECT_MAX_STRING_TOTAL`]
//!   bytes of them per file, after the release's own range checks.
//!
//! Memory stays bounded: metadata is walked twice, first for the
//! architecture and then for the seven keys the CLI prints, comparing keys as
//! they stream; only those values are retained (short strings, or the two
//! wanted `general.*` strings, within the limits above).

use super::gguf::{
    ARRAY, BOOL, FLOAT32, FLOAT64, INT8, INT16, INT32, INT64, MAX_ARRAY_COUNT, MAX_KV_COUNT,
    MAX_SKIP_DEPTH, MAX_STRING_LEN, RELEASE_WANT, SHORT_STRING, STRING, UINT8, UINT16, UINT32,
    UINT64, scalar_size,
};
use std::{
    ffi::{CStr, CString, OsStr},
    fs::File,
    io::{self, BufReader, Read},
    os::unix::{ffi::OsStrExt, fs::FileTypeExt},
};

/// Rust-only: longest key or string value `read_string` will build.
pub const INSPECT_MAX_STRING: u64 = 256 * 1024;
/// Rust-only: most key and string-value bytes built per file.
pub const INSPECT_MAX_STRING_TOTAL: u64 = 4 * 1024 * 1024;

/// A runtime exception: the message bytes Hemlock prints after
/// `Uncaught exception: `.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault(pub Vec<u8>);

impl Fault {
    fn text(message: impl Into<String>) -> Self {
        Self(message.into().into_bytes())
    }

    /// `hml_runtime_error`: formatted into a 1024-byte buffer.
    fn runtime(message: impl Into<String>) -> Self {
        Self(truncated(message.into().into_bytes(), 1024))
    }
}

pub type Result<T> = std::result::Result<T, Fault>;

/// `snprintf` into a buffer of `size` bytes keeps `size - 1` of them.
fn truncated(mut bytes: Vec<u8>, size: usize) -> Vec<u8> {
    bytes.truncate(size - 1);
    bytes
}

/// A metadata value as the release keeps it.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Str(String),
    Null,
}

impl Value {
    /// Hemlock string concatenation of the value.
    pub fn render(&self) -> String {
        match self {
            Self::Int(n) => n.to_string(),
            Self::Str(s) => s.clone(),
            Self::Null => "null".into(),
        }
    }
}

/// `read_metadata`'s result, restricted to what the sizing functions read.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub file_size: i64,
    pub tensor_count: i64,
    pub architecture: Option<Value>,
    pub name: Option<Value>,
    /// `{arch}.<suffix>` values in [`ARCH_SUFFIXES`] order.
    pub arch_values: [Option<Value>; 5],
}

pub const ARCH_SUFFIXES: [&str; 5] = [
    "block_count",
    "embedding_length",
    "attention.head_count",
    "attention.head_count_kv",
    "context_length",
];
const BLOCK_COUNT: usize = 0;
const EMBEDDING_LENGTH: usize = 1;
const HEAD_COUNT: usize = 2;
const HEAD_COUNT_KV: usize = 3;
const CONTEXT_LENGTH: usize = 4;

impl Parsed {
    /// `meta?["general.architecture"]` as a non-null value.
    fn arch(&self) -> Result<&Value> {
        match &self.architecture {
            None | Some(Value::Null) => Err(Fault::text("no general.architecture in metadata")),
            Some(value) => Ok(value),
        }
    }

    /// `arch_key`: missing keys and f32/f64 values both read as null.
    fn arch_key(&self, index: usize) -> Option<&Value> {
        self.arch_values[index]
            .as_ref()
            .filter(|value| **value != Value::Null)
    }

    /// `g.meta[arch + "." + suffix]` as printed.
    pub fn shape(&self, index: usize) -> String {
        self.arch_values[index]
            .as_ref()
            .map_or_else(|| "null".into(), Value::render)
    }
}

// ── reading ─────────────────────────────────────────────────────────

/// Expected key as Latin-1 code points, matched while the key streams in.
struct Candidate<'a> {
    prefix: &'a [u8],
    tail: Vec<u8>,
    wanted: bool,
}

impl Candidate<'_> {
    fn len(&self) -> usize {
        self.prefix.len() + self.tail.len()
    }

    fn at(&self, i: usize) -> u8 {
        if i < self.prefix.len() {
            self.prefix[i]
        } else {
            self.tail[i - self.prefix.len()]
        }
    }
}

/// The release file handle: `fread` semantics over a buffered reader.
struct HemlockFile {
    inner: BufReader<File>,
    path: Vec<u8>,
    /// `file_stat(path).size`, the release's `max_bytes`.
    max_bytes: i64,
    /// Key and string-value bytes built so far (Rust-only budget).
    built: u64,
}

impl HemlockFile {
    fn read_error(&self, err: &io::Error) -> Fault {
        let mut message = b"Read error on file '".to_vec();
        message.extend_from_slice(&self.path);
        message.extend_from_slice(b"': ");
        message.extend_from_slice(strerror(err).as_bytes());
        Fault(truncated(message, 512))
    }

    /// Fill as much of `buf` as the file has; a short count means EOF.
    fn fill(&mut self, buf: &mut [u8]) -> Result<usize> {
        let mut got = 0;
        while got < buf.len() {
            match self.inner.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(self.read_error(&err)),
            }
        }
        Ok(got)
    }

    /// `f.read_bytes(n)` whose result is discarded.
    fn discard(&mut self, mut n: u64) -> Result<()> {
        let mut chunk = [0u8; 8192];
        while n > 0 {
            let take = n.min(chunk.len() as u64) as usize;
            let got = self.fill(&mut chunk[..take])?;
            if got < take {
                return Ok(());
            }
            n -= take as u64;
        }
        Ok(())
    }

    /// `f.read_bytes(N)` indexed from 0 to N-1 in order.
    fn indexed<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0u8; N];
        let got = self.fill(&mut bytes)?;
        if got < N {
            return Err(index_error(got));
        }
        Ok(bytes)
    }

    fn u32(&mut self) -> Result<i64> {
        Ok(i64::from(u32::from_le_bytes(self.indexed()?)))
    }

    fn u64(&mut self) -> Result<i64> {
        Ok(u64::from_le_bytes(self.indexed()?) as i64)
    }

    /// `i32(read_u32(f))`.
    fn i32_tag(&mut self) -> Result<u32> {
        let value = self.u32()?;
        if value > i64::from(i32::MAX) {
            return Err(Fault::runtime(format!(
                "Value {value} out of range for i32 [-2147483648, 2147483647]"
            )));
        }
        Ok(value as u32)
    }

    fn string_length(&mut self) -> Result<i64> {
        let n = self.u64()?;
        if n < 0 || n > MAX_STRING_LEN as i64 || n > self.max_bytes {
            return Err(Fault::text(format!(
                "gguf: string length out of range ({n})"
            )));
        }
        Ok(n)
    }

    /// `read_string`, streamed. Calls `byte` for each non-NUL byte (the
    /// release drops NULs when it appends rune 0).
    fn string(&mut self, mut byte: impl FnMut(u8)) -> Result<()> {
        let n = self.string_length()? as u64;
        if n > INSPECT_MAX_STRING {
            return Err(Fault::text(format!(
                "gguf: string length over the inspect limit of {INSPECT_MAX_STRING} bytes ({n})"
            )));
        }
        self.built += n;
        if self.built > INSPECT_MAX_STRING_TOTAL {
            return Err(Fault::text(format!(
                "gguf: metadata strings over the inspect total of {INSPECT_MAX_STRING_TOTAL} bytes"
            )));
        }
        let mut read = 0u64;
        let mut chunk = [0u8; 8192];
        while read < n {
            let take = (n - read).min(chunk.len() as u64) as usize;
            let got = self.fill(&mut chunk[..take])?;
            chunk[..got]
                .iter()
                .filter(|&&b| b != 0)
                .for_each(|&b| byte(b));
            read += got as u64;
            if got < take {
                // The release indexes the first byte it did not get.
                return Err(index_error(read as usize));
            }
        }
        Ok(())
    }

    /// Read a key, returning the candidate it equals.
    fn key(&mut self, candidates: &[Candidate]) -> Result<Option<usize>> {
        let mut alive: Vec<bool> = vec![true; candidates.len()];
        let mut len = 0usize;
        self.string(|b| {
            for (i, candidate) in candidates.iter().enumerate() {
                if alive[i] && (len >= candidate.len() || candidate.at(len) != b) {
                    alive[i] = false;
                }
            }
            len += 1;
        })?;
        Ok(candidates
            .iter()
            .zip(alive)
            .position(|(candidate, alive)| alive && candidate.len() == len))
    }

    /// Read a string value, keeping it if the release would store it.
    fn value_string(&mut self, keep_long: bool) -> Result<Option<String>> {
        let mut text = String::new();
        let mut chars = 0u64;
        self.string(|b| {
            chars += 1;
            if keep_long || chars <= SHORT_STRING {
                text.push(char::from(b));
            }
        })?;
        Ok((keep_long || chars <= SHORT_STRING).then_some(text))
    }

    fn skip_value(&mut self, t: u32, depth: u32) -> Result<()> {
        if depth > MAX_SKIP_DEPTH {
            return Err(Fault::text("gguf: array nesting too deep"));
        }
        match t {
            STRING => {
                let n = self.string_length()?;
                self.discard(n as u64)
            }
            ARRAY => {
                let element = self.i32_tag()?;
                let count = self.u64()?;
                if count < 0 || count > MAX_ARRAY_COUNT as i64 || count > self.max_bytes {
                    return Err(Fault::text(format!(
                        "gguf: array count out of range ({count})"
                    )));
                }
                if count == 0 {
                    return Ok(());
                }
                if let Some(size) = scalar_size(element) {
                    if depth + 1 > MAX_SKIP_DEPTH {
                        return Err(Fault::text("gguf: array nesting too deep"));
                    }
                    // count <= the file size, so this cannot overflow.
                    return self.discard(count as u64 * size);
                }
                for _ in 0..count {
                    self.skip_value(element, depth + 1)?;
                }
                Ok(())
            }
            _ => match scalar_size(t) {
                Some(size) => self.discard(size),
                None => Err(Fault::text(format!("unsupported gguf type for skip: {t}"))),
            },
        }
    }

    fn scalar(&mut self, t: u32) -> Result<Value> {
        Ok(match t {
            UINT32 | INT32 => Value::Int(self.u32()?),
            UINT64 | INT64 => Value::Int(self.u64()?),
            UINT8 | INT8 | BOOL => Value::Int(i64::from(self.indexed::<1>()?[0])),
            UINT16 | INT16 => Value::Int(i64::from(u16::from_le_bytes(self.indexed()?))),
            FLOAT32 => {
                self.discard(4)?;
                Value::Null
            }
            FLOAT64 => {
                self.discard(8)?;
                Value::Null
            }
            _ => {
                return Err(Fault::text(format!("unsupported scalar gguf type: {t}")));
            }
        })
    }
}

fn index_error(got: usize) -> Fault {
    Fault::runtime(format!("Buffer index {got} out of bounds (length {got})"))
}

fn strerror(err: &io::Error) -> String {
    match err.raw_os_error() {
        // SAFETY: strerror returns a valid NUL-terminated string; this
        // single-threaded CLI path copies it before any other libc call.
        Some(code) => unsafe { CStr::from_ptr(libc::strerror(code)) }
            .to_string_lossy()
            .into_owned(),
        None => err.to_string(),
    }
}

fn path_error(what: &str, path: &[u8], tail: &str, err: &str) -> Fault {
    let mut message = format!("{what} '").into_bytes();
    message.extend_from_slice(path);
    message.extend_from_slice(tail.as_bytes());
    message.extend_from_slice(err.as_bytes());
    Fault(truncated(message, 512))
}

struct Header {
    tensor_count: i64,
    kv_count: i64,
}

fn open(path: &OsStr) -> Result<HemlockFile> {
    let raw = path.as_bytes();
    let stat = std::fs::metadata(path)
        .map_err(|err| path_error("Failed to stat", raw, "': ", &strerror(&err)))?;
    if stat.file_type().is_fifo() {
        // Rust-only: the release blocks in fopen until a writer appears.
        return Err(path_error(
            "Failed to open",
            raw,
            "' with mode 'r': ",
            "refusing to wait on a FIFO",
        ));
    }
    let file = File::open(path)
        .map_err(|err| path_error("Failed to open", raw, "' with mode 'r': ", &strerror(&err)))?;
    Ok(HemlockFile {
        inner: BufReader::with_capacity(64 * 1024, file),
        path: raw.to_vec(),
        max_bytes: stat.len() as i64,
        built: 0,
    })
}

fn header(file: &mut HemlockFile) -> Result<Header> {
    let mut magic = [0u8; 4];
    let got = file.fill(&mut magic)?;
    for (i, expected) in b"GGUF".iter().enumerate() {
        if i >= got {
            return Err(index_error(got));
        }
        if magic[i] != *expected {
            let mut message = b"not a GGUF file: ".to_vec();
            message.extend_from_slice(&file.path);
            return Err(Fault(message));
        }
    }
    let version = file.i32_tag()?;
    if version != 3 {
        return Err(Fault::text(format!(
            "unsupported GGUF version {version} (this parser handles v3)"
        )));
    }
    let tensor_count = file.u64()?;
    let kv_count = file.u64()?;
    if !(0..=MAX_KV_COUNT as i64).contains(&kv_count) {
        return Err(Fault::text(format!(
            "gguf: metadata_kv_count out of range ({kv_count})"
        )));
    }
    Ok(Header {
        tensor_count,
        kv_count,
    })
}

/// One walk over the metadata, keeping the last stored value of each
/// candidate key (arrays and dropped long strings leave it unchanged).
fn walk(file: &mut HemlockFile, candidates: &[Candidate]) -> Result<(Header, Vec<Option<Value>>)> {
    let header = header(file)?;
    let mut values: Vec<Option<Value>> = vec![None; candidates.len()];
    for _ in 0..header.kv_count {
        let key = file.key(candidates)?;
        let t = file.i32_tag()?;
        match t {
            ARRAY => file.skip_value(t, 0)?,
            STRING => {
                let wanted = key.is_some_and(|i| candidates[i].wanted);
                if let (Some(i), Some(text)) = (key, file.value_string(wanted)?) {
                    values[i] = Some(Value::Str(text));
                }
            }
            _ => {
                let value = file.scalar(t)?;
                if let Some(i) = key {
                    values[i] = Some(value);
                }
            }
        }
    }
    Ok((header, values))
}

fn general(key: &str) -> Candidate<'static> {
    Candidate {
        prefix: &[],
        tail: key.as_bytes().to_vec(),
        wanted: RELEASE_WANT.contains(&key),
    }
}

/// `read_metadata(path)`, restricted to the keys the CLI reads.
pub fn read_metadata(path: &OsStr) -> Result<Parsed> {
    let mut file = open(path)?;
    // Pass 1: the final general.architecture value.
    let (_, first) = walk(&mut file, &[general("general.architecture")])?;
    let arch_prefix = match first.into_iter().next().flatten() {
        Some(Value::Int(n)) => Some(n.to_string().into_bytes()),
        // Every char came from one byte, so this is the Latin-1 key form.
        Some(Value::Str(s)) => Some(s.chars().map(|c| c as u32 as u8).collect()),
        Some(Value::Null) | None => None,
    };
    let mut candidates = vec![general("general.architecture"), general("general.name")];
    if let Some(prefix) = &arch_prefix {
        candidates.extend(ARCH_SUFFIXES.iter().map(|suffix| Candidate {
            prefix,
            tail: format!(".{suffix}").into_bytes(),
            wanted: false,
        }));
    }
    // Pass 2 from the start of the same open file.
    let path = file.path.clone();
    let max_bytes = file.max_bytes;
    let mut inner = file.inner.into_inner();
    io::Seek::seek(&mut inner, io::SeekFrom::Start(0))
        .map_err(|err| path_error("Read error on file", &path, "': ", &strerror(&err)))?;
    let mut file = HemlockFile {
        inner: BufReader::with_capacity(64 * 1024, inner),
        path,
        max_bytes,
        built: 0,
    };
    let (header, mut values) = walk(&mut file, &candidates)?;
    values.resize(candidates.len().max(7), None);
    let mut values = values.into_iter();
    let architecture = values.next().flatten();
    let name = values.next().flatten();
    let arch_values = std::array::from_fn(|_| values.next().flatten());
    Ok(Parsed {
        file_size: max_bytes,
        tensor_count: header.tensor_count,
        architecture,
        name,
        arch_values,
    })
}

// ── sizing (pure) ───────────────────────────────────────────────────

/// `kv_bytes_per_elem`.
pub fn kv_bytes_per_elem(kv_type: &str) -> Result<f64> {
    Ok(match kv_type {
        "f16" | "fp16" => 2.0,
        "f32" | "fp32" => 4.0,
        "q8_0" => 1.125,
        "q4_0" => 0.5625,
        "q5_0" => 0.6875,
        _ => return Err(Fault::text(format!("unknown kv cache type: {kv_type}"))),
    })
}

const NON_NUMERIC: &str = "Cannot perform numeric operation on non-numeric types";

/// A typed `i64` binding or `i64(x)` of an f64.
pub fn f64_to_i64(value: f64) -> Result<i64> {
    if value.is_nan() {
        return Err(Fault::runtime("Cannot convert NaN to i64"));
    }
    if value.is_infinite() {
        let sign = if value < 0.0 { "-" } else { "" };
        return Err(Fault::runtime(format!(
            "Cannot convert {sign}Infinity to i64"
        )));
    }
    // The runtime's bounds, 9.223372036854775e+18 and -9.223372036854776e+18,
    // as the doubles they round to.
    if !(-9_223_372_036_854_775_808.0..=9_223_372_036_854_774_784.0).contains(&value) {
        return Err(Fault::runtime(
            "Float value out of range for integer conversion to i64",
        ));
    }
    Ok(value as i64)
}

/// `f64(value)`: integers convert, strings parse like the runtime.
pub fn to_f64(value: &Value) -> Result<f64> {
    match value {
        Value::Int(n) => Ok(*n as f64),
        Value::Null => Err(Fault::runtime("Cannot convert null to f64")),
        Value::Str(s) => parse_f64(s),
    }
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn set_errno(value: i32) {
    #[cfg(target_os = "linux")]
    // SAFETY: __errno_location returns this thread's errno slot.
    unsafe {
        *libc::__errno_location() = value
    };
    #[cfg(target_os = "macos")]
    // SAFETY: Darwin's __error returns this thread's errno slot.
    unsafe {
        *libc::__error() = value
    };
}

/// `hml_parse_string_to_type(s, f64)`.
fn parse_f64(s: &str) -> Result<f64> {
    if s.is_empty() {
        return Err(Fault::runtime("Cannot convert empty string to number"));
    }
    // Values are NUL-free by construction (the reader drops NULs).
    let c = CString::new(s).map_err(|_| Fault::runtime(NON_NUMERIC))?;
    let start = c.as_ptr();
    let mut end: *mut libc::c_char = std::ptr::null_mut();
    if s.contains(['.', 'e', 'E']) {
        // SAFETY: `c` is a valid NUL-terminated string that outlives the call.
        let value = unsafe { libc::strtod(start, &mut end) };
        // SAFETY: strtod leaves `end` inside `c`.
        if end.cast_const() == start || unsafe { *end } != 0 {
            return Err(Fault::runtime(format!("Cannot parse '{s}' as number")));
        }
        return Ok(value);
    }
    set_errno(0);
    // SAFETY: as above.
    let value = unsafe { libc::strtoll(start, &mut end, 0) };
    let range = errno() == libc::ERANGE;
    // SAFETY: strtoll leaves `end` inside `c`.
    if end.cast_const() == start || unsafe { *end } != 0 {
        return Err(Fault::runtime(format!("Cannot parse '{s}' as integer")));
    }
    if range {
        // SAFETY: as above.
        return Ok(unsafe { libc::strtod(start, std::ptr::null_mut()) });
    }
    Ok(value as f64)
}

fn arch_text(arch: &Value) -> String {
    arch.render()
}

/// `kv_per_token_bytes(parsed, kv_type)`.
pub fn kv_per_token_bytes(parsed: &Parsed, kv_type: &str) -> Result<f64> {
    let arch = parsed.arch()?;
    let n_layers = parsed.arch_key(BLOCK_COUNT);
    let n_heads = parsed.arch_key(HEAD_COUNT);
    let embed_dim = parsed.arch_key(EMBEDDING_LENGTH);
    let (Some(n_layers), Some(n_heads), Some(embed_dim)) = (n_layers, n_heads, embed_dim) else {
        return Err(Fault::text(format!(
            "missing required architecture metadata for {}",
            arch_text(arch)
        )));
    };
    let n_kv_heads = parsed.arch_key(HEAD_COUNT_KV).unwrap_or(n_heads);
    if *n_heads == Value::Int(0) {
        return Err(Fault::text(format!(
            "gguf: attention.head_count is zero for {}",
            arch_text(arch)
        )));
    }
    let (Value::Int(embed), Value::Int(heads)) = (embed_dim, n_heads) else {
        return Err(Fault::runtime(NON_NUMERIC));
    };
    let head_dim = f64_to_i64(*embed as f64 / *heads as f64)?;
    let bpe = kv_bytes_per_elem(kv_type)?;
    Ok(2.0 * to_f64(n_layers)? * to_f64(n_kv_heads)? * head_dim as f64 * bpe)
}

/// `claimed_context(parsed)`: the metadata's context value, or `Int(0)`.
pub fn claimed_context(parsed: &Parsed) -> Result<Value> {
    parsed.arch()?;
    Ok(parsed
        .arch_key(CONTEXT_LENGTH)
        .cloned()
        .unwrap_or(Value::Int(0)))
}

/// `known_bad_context_override`: Mistral-Nemo's arch=llama 1024000.
pub fn known_bad_context_override(arch: &Value, claimed: &Value) -> i64 {
    match (arch, claimed) {
        (Value::Str(arch), Value::Int(1024000)) if arch == "llama" => 131072,
        _ => 0,
    }
}

/// `safe_context(parsed)`.
pub fn safe_context(parsed: &Parsed) -> Result<Value> {
    let arch = parsed.arch()?;
    let claimed = claimed_context(parsed)?;
    let corrected = known_bad_context_override(arch, &claimed);
    Ok(if corrected > 0 {
        Value::Int(corrected)
    } else {
        claimed
    })
}

/// `max_context_tokens(parsed, available_vram_mb, kv_type, overhead_mb)`.
pub fn max_context_tokens(
    parsed: &Parsed,
    available_vram_mb: f64,
    kv_type: &str,
    activation_overhead_mb: f64,
) -> Result<i64> {
    let weights_mb = parsed.file_size as f64 / 1048576.0;
    let headroom_mb = available_vram_mb - weights_mb - activation_overhead_mb;
    if headroom_mb <= 0.0 {
        return Ok(0);
    }
    let kv_b = kv_per_token_bytes(parsed, kv_type)?;
    if kv_b <= 0.0 {
        return Ok(0);
    }
    let ctx = f64_to_i64((headroom_mb * 1048576.0) / kv_b)?;
    match safe_context(parsed)? {
        Value::Int(safe) if safe > 0 && ctx > safe => Ok(safe),
        Value::Int(_) => Ok(ctx),
        _ => Err(Fault::runtime(NON_NUMERIC)),
    }
}

/// Hemlock's f64 → string: `%.15g`, plus `.0` for integral finite values.
pub fn format_f64(value: f64) -> String {
    let mut buf = [0u8; 64];
    // SAFETY: the format takes exactly one double; snprintf writes at most
    // buf.len() bytes including the terminator.
    let n = unsafe { libc::snprintf(buf.as_mut_ptr().cast(), buf.len(), c"%.15g".as_ptr(), value) };
    let len = usize::try_from(n).unwrap_or(0).min(buf.len() - 1);
    let mut text = String::from_utf8_lossy(&buf[..len]).into_owned();
    if value.is_finite() && value.floor() == value && !text.contains(['.', 'e', 'E']) {
        text.push_str(".0");
    }
    text
}

/// Hemlock equality for the context values (`claimed != safe`).
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::Null, Value::Null) => true,
        _ => false,
    }
}

// ── CLI ─────────────────────────────────────────────────────────────

/// What a run printed and its exit status.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: i32,
}

pub const USAGE: &str = "usage: witchgrid-inspect <path-to-model.gguf>\n";

const CARDS: [(&str, f64); 4] = [
    ("16 GB card", 15500.0),
    ("24 GB card", 23500.0),
    ("48 GB card", 47000.0),
    ("80 GB card", 79000.0),
];

/// Run the CLI on `args` (argv including the program name).
pub fn run<S: AsRef<OsStr>>(args: &[S]) -> Outcome {
    let mut out = Outcome::default();
    let Some(path) = args.get(1) else {
        out.stderr = USAGE.as_bytes().to_vec();
        return out;
    };
    if let Err(Fault(message)) = report(path.as_ref(), &mut out.stdout) {
        out.stderr = b"Uncaught exception: ".to_vec();
        out.stderr.extend_from_slice(&message);
        out.stderr.push(b'\n');
        out.status = 1;
    }
    out
}

fn line(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(text.as_bytes());
    out.push(b'\n');
}

fn report(path: &OsStr, out: &mut Vec<u8>) -> Result<()> {
    let g = read_metadata(path)?;
    let claimed = claimed_context(&g)?;
    let safe = safe_context(&g)?;
    let arch = g
        .architecture
        .as_ref()
        .map_or_else(|| "null".into(), Value::render);

    out.extend_from_slice(b"=== ");
    out.extend_from_slice(path.as_bytes());
    out.push(b'\n');
    line(out, &format!("  arch:       {arch}"));
    let name = match &g.name {
        None | Some(Value::Null) => "(unset)".into(),
        Some(value) => value.render(),
    };
    line(out, &format!("  name:       {name}"));
    let mb = g.file_size as f64 / 1048576.0;
    line(
        out,
        &format!(
            "  file size:  {} MB ({} GB)",
            format_f64(mb),
            format_f64(mb / 1024.0)
        ),
    );
    line(out, &format!("  tensors:    {}", g.tensor_count));
    if same(&claimed, &safe) {
        line(out, &format!("  trained ctx: {} tokens", claimed.render()));
    } else {
        line(
            out,
            &format!(
                "  ctx claim:  {} tokens (METADATA LIE — see below)",
                claimed.render()
            ),
        );
        line(
            out,
            &format!("  ctx safe:   {} tokens (override applied)", safe.render()),
        );
    }
    line(out, "");

    line(out, "=== shape ===");
    line(out, &format!("  layers:     {}", g.shape(BLOCK_COUNT)));
    line(out, &format!("  embed_dim:  {}", g.shape(EMBEDDING_LENGTH)));
    line(out, &format!("  heads:      {}", g.shape(HEAD_COUNT)));
    line(out, &format!("  kv heads:   {}", g.shape(HEAD_COUNT_KV)));
    line(out, "");

    line(out, "=== KV cache cost ===");
    let f16 = kv_per_token_bytes(&g, "f16")?;
    line(out, &format!("  fp16: {} bytes/token", format_f64(f16)));
    let q4 = kv_per_token_bytes(&g, "q4_0")?;
    line(out, &format!("  q4_0: {} bytes/token", format_f64(q4)));
    line(out, "");

    line(
        out,
        "=== max context on common GPUs (after weights + 1 GB activation) ===",
    );
    for (label, free_mb) in CARDS {
        line(
            out,
            &format!("  {label} ({} MB free):", format_f64(free_mb)),
        );
        let q4 = max_context_tokens(&g, free_mb, "q4_0", 1024.0)?;
        line(out, &format!("    q4_0 KV: {q4} tokens"));
        let f16 = max_context_tokens(&g, free_mb, "f16", 1024.0)?;
        line(out, &format!("    fp16 KV: {f16} tokens"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "inspect_tests.rs"]
mod tests;
