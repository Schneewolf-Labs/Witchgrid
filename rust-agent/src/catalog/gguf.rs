//! GGUF metadata reader for the model catalog (v0.9.7 `cp/gguf.hml`
//! `read_metadata`, as consumed by `agent/models.hml`).
//!
//! Release semantics kept here, all confirmed against the packaged agent:
//! - only version 3 is accepted; magic must be `GGUF`;
//! - a read past EOF is an error (the file is skipped by the catalog) only
//!   when a missing byte is indexed: keys, string values and integer scalars.
//!   Discarded reads (f32/f64 values, skipped array bodies and array string
//!   bodies) that run short at EOF are accepted, so such a trailing value is
//!   listed;
//! - lengths and counts use the release caps and must not exceed the file size;
//! - u8/i8/bool, u16/i16 and u32/i32 are zero-extended, u64/i64 wrap to i64,
//!   f32/f64 values read as null, unknown types are errors;
//! - strings decode one byte per code point (Latin-1) and NUL bytes vanish, so
//!   the 256-character "short string" rule counts the non-NUL bytes;
//! - a later duplicate key replaces an earlier one, except that a long string
//!   for a key outside the release's `want` set is dropped.
//!
//! Rust-only bounds: the parser never materializes more than
//! [`MAX_RETAINED_STRING`] characters of any key or value, only tracks the few
//! keys the catalog reads, and skips tokenizer arrays by seeking.

use std::{
    collections::HashMap,
    fmt,
    fs::{File, OpenOptions},
    io::{self, BufReader, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub const MAX_STRING_LEN: u64 = 64 * 1024 * 1024;
pub const MAX_ARRAY_COUNT: u64 = 256 * 1024 * 1024;
pub const MAX_KV_COUNT: u64 = 1024 * 1024;
pub const MAX_SKIP_DEPTH: u32 = 64;
/// Rust-only: v0.9.7 keeps `general.name`/`general.architecture` at any
/// length up to 64 MiB. A wanted value longer than this is a parse error.
pub const MAX_RETAINED_STRING: u64 = 64 * 1024;
pub(crate) const SHORT_STRING: u64 = 256;

pub(crate) const UINT8: u32 = 0;
pub(crate) const INT8: u32 = 1;
pub(crate) const UINT16: u32 = 2;
pub(crate) const INT16: u32 = 3;
pub(crate) const UINT32: u32 = 4;
pub(crate) const INT32: u32 = 5;
pub(crate) const FLOAT32: u32 = 6;
pub(crate) const BOOL: u32 = 7;
pub(crate) const STRING: u32 = 8;
pub(crate) const ARRAY: u32 = 9;
pub(crate) const UINT64: u32 = 10;
pub(crate) const INT64: u32 = 11;
pub(crate) const FLOAT64: u32 = 12;

/// Keys v0.9.7 retains even when their string value is long.
pub(crate) const RELEASE_WANT: [&str; 4] = [
    "general.architecture",
    "general.name",
    "general.quantization_version",
    "general.file_type",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    Str(String),
    Null,
}

#[derive(Debug)]
pub enum GgufError {
    Io(io::Error),
    Truncated,
    BadMagic,
    UnsupportedVersion(u32),
    KvCount(u64),
    StringLength(u64),
    ArrayCount(u64),
    NestingTooDeep,
    UnsupportedType(u32),
    RetainedStringTooLong,
    NotAFile,
}

impl fmt::Display for GgufError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::Truncated => f.write_str("gguf: unexpected end of file"),
            Self::BadMagic => f.write_str("not a GGUF file"),
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported GGUF version {v} (this parser handles v3)")
            }
            Self::KvCount(n) => write!(f, "gguf: metadata_kv_count out of range ({n})"),
            Self::StringLength(n) => write!(f, "gguf: string length out of range ({n})"),
            Self::ArrayCount(n) => write!(f, "gguf: array count out of range ({n})"),
            Self::NestingTooDeep => f.write_str("gguf: array nesting too deep"),
            Self::UnsupportedType(t) => write!(f, "unsupported gguf type: {t}"),
            Self::RetainedStringTooLong => write!(
                f,
                "gguf: retained string exceeds {MAX_RETAINED_STRING} characters"
            ),
            Self::NotAFile => f.write_str("not a regular file"),
        }
    }
}

impl std::error::Error for GgufError {}

impl From<io::Error> for GgufError {
    fn from(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            Self::Truncated
        } else {
            Self::Io(err)
        }
    }
}

type Result<T> = std::result::Result<T, GgufError>;

/// Header values plus the tracked metadata keys.
#[derive(Debug)]
pub struct Metadata {
    pub file_size: u64,
    pub tensor_count: u64,
    values: HashMap<String, Value>,
}

impl Metadata {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }

    /// The release's `meta?[key]` reads missing and f32/f64 keys as null.
    pub fn non_null(&self, key: &str) -> Option<&Value> {
        self.get(key).filter(|value| **value != Value::Null)
    }
}

/// A key or string value as v0.9.7 decodes it, materialized up to the bound.
struct Text {
    text: String,
    /// Code points in the release string: the non-NUL byte count.
    chars: u64,
}

impl Text {
    fn retained(&self) -> bool {
        self.chars <= MAX_RETAINED_STRING
    }
}

struct Reader {
    inner: BufReader<File>,
    file_size: u64,
    position: u64,
}

impl Reader {
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.inner.read_exact(&mut bytes)?;
        self.position += N as u64;
        Ok(bytes)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    /// A discarded `read_bytes(count)`: the release never indexes the
    /// result, so a short read at EOF is accepted and only the next indexed
    /// read fails. Past the end, park at EOF so that next read is short.
    fn skip(&mut self, count: u64) -> Result<()> {
        let end = self
            .position
            .checked_add(count)
            .map_or(self.file_size, |end| end.min(self.file_size));
        // end >= position and both are <= file_size (an i64 file length).
        self.inner.seek_relative((end - self.position) as i64)?;
        self.position = end;
        Ok(())
    }

    fn string_length(&mut self) -> Result<u64> {
        let n = self.u64()?;
        if n > MAX_STRING_LEN || n > self.file_size {
            return Err(GgufError::StringLength(n));
        }
        Ok(n)
    }

    /// Stream a string, keeping at most MAX_RETAINED_STRING characters.
    fn text(&mut self) -> Result<Text> {
        let mut remaining = self.string_length()?;
        if self.position + remaining > self.file_size {
            return Err(GgufError::Truncated);
        }
        let mut text = String::new();
        let mut chars = 0u64;
        let mut chunk = [0u8; 4096];
        while remaining > 0 {
            let take = remaining.min(chunk.len() as u64) as usize;
            self.inner.read_exact(&mut chunk[..take])?;
            self.position += take as u64;
            remaining -= take as u64;
            for &byte in chunk[..take].iter().filter(|&&byte| byte != 0) {
                chars += 1;
                if chars <= MAX_RETAINED_STRING {
                    text.push(char::from(byte));
                }
            }
        }
        Ok(Text { text, chars })
    }

    fn skip_value(&mut self, t: u32, depth: u32) -> Result<()> {
        if depth > MAX_SKIP_DEPTH {
            return Err(GgufError::NestingTooDeep);
        }
        match t {
            STRING => {
                let n = self.string_length()?;
                self.skip(n)
            }
            ARRAY => {
                let element = self.u32()?;
                let count = self.u64()?;
                if count > MAX_ARRAY_COUNT || count > self.file_size {
                    return Err(GgufError::ArrayCount(count));
                }
                if count == 0 {
                    return Ok(());
                }
                if let Some(size) = scalar_size(element) {
                    if depth + 1 > MAX_SKIP_DEPTH {
                        return Err(GgufError::NestingTooDeep);
                    }
                    // count <= file size, so this cannot overflow.
                    return self.skip(count * size);
                }
                for _ in 0..count {
                    self.skip_value(element, depth + 1)?;
                }
                Ok(())
            }
            _ => match scalar_size(t) {
                Some(size) => self.skip(size),
                None => Err(GgufError::UnsupportedType(t)),
            },
        }
    }

    fn scalar(&mut self, t: u32) -> Result<Value> {
        Ok(match t {
            UINT32 | INT32 => Value::Int(i64::from(self.u32()?)),
            UINT64 | INT64 => Value::Int(self.u64()? as i64),
            UINT8 | INT8 | BOOL => Value::Int(i64::from(self.array::<1>()?[0])),
            UINT16 | INT16 => Value::Int(i64::from(u16::from_le_bytes(self.array()?))),
            FLOAT32 => {
                self.skip(4)?;
                Value::Null
            }
            FLOAT64 => {
                self.skip(8)?;
                Value::Null
            }
            _ => return Err(GgufError::UnsupportedType(t)),
        })
    }
}

pub(crate) fn scalar_size(t: u32) -> Option<u64> {
    match t {
        UINT8 | INT8 | BOOL => Some(1),
        UINT16 | INT16 => Some(2),
        UINT32 | INT32 | FLOAT32 => Some(4),
        UINT64 | INT64 | FLOAT64 => Some(8),
        _ => None,
    }
}

/// Parse the header and KV section, keeping only keys `track` accepts.
pub fn read_metadata(path: &Path, track: impl Fn(&str) -> bool) -> Result<Metadata> {
    // A path listed as a regular file may since have become a FIFO.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let stat = file.metadata()?;
    if !stat.is_file() {
        return Err(GgufError::NotAFile);
    }
    let mut reader = Reader {
        inner: BufReader::with_capacity(64 * 1024, file),
        file_size: stat.len(),
        position: 0,
    };
    if &reader.array::<4>()? != b"GGUF" {
        return Err(GgufError::BadMagic);
    }
    let version = reader.u32()?;
    if version != 3 {
        return Err(GgufError::UnsupportedVersion(version));
    }
    let tensor_count = reader.u64()?;
    let kv_count = reader.u64()?;
    if kv_count > MAX_KV_COUNT {
        return Err(GgufError::KvCount(kv_count));
    }
    let mut values = HashMap::new();
    for _ in 0..kv_count {
        let key = reader.text()?;
        let tracked = key.retained() && track(&key.text);
        let t = reader.u32()?;
        match t {
            ARRAY => reader.skip_value(t, 0)?,
            STRING => {
                let value = reader.text()?;
                let keep = value.chars <= SHORT_STRING || RELEASE_WANT.contains(&&*key.text);
                if tracked && keep {
                    if !value.retained() {
                        return Err(GgufError::RetainedStringTooLong);
                    }
                    values.insert(key.text, Value::Str(value.text));
                }
            }
            _ => {
                let value = reader.scalar(t)?;
                if tracked {
                    values.insert(key.text, value);
                }
            }
        }
    }
    Ok(Metadata {
        file_size: reader.file_size,
        tensor_count,
        values,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    pub struct Builder {
        pub bytes: Vec<u8>,
        /// Offset after each top-level section, for truncation tests.
        pub boundaries: Vec<usize>,
    }

    pub fn string(bytes: &[u8]) -> Vec<u8> {
        let mut out = (bytes.len() as u64).to_le_bytes().to_vec();
        out.extend_from_slice(bytes);
        out
    }

    pub fn kv(key: &[u8], t: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = string(key);
        out.extend_from_slice(&t.to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    pub fn u32_kv(key: &str, value: u32) -> Vec<u8> {
        kv(key.as_bytes(), UINT32, &value.to_le_bytes())
    }

    pub fn str_kv(key: &str, value: &[u8]) -> Vec<u8> {
        kv(key.as_bytes(), STRING, &string(value))
    }

    pub fn gguf(version: u32, kvs: &[Vec<u8>]) -> Builder {
        gguf_counted(version, 0, kvs.len() as u64, kvs)
    }

    pub fn gguf_counted(version: u32, tensors: u64, count: u64, kvs: &[Vec<u8>]) -> Builder {
        let mut bytes = b"GGUF".to_vec();
        let mut boundaries = vec![4];
        bytes.extend_from_slice(&version.to_le_bytes());
        boundaries.push(bytes.len());
        bytes.extend_from_slice(&tensors.to_le_bytes());
        boundaries.push(bytes.len());
        bytes.extend_from_slice(&count.to_le_bytes());
        boundaries.push(bytes.len());
        for kv in kvs {
            // Key length, key, type, then the value.
            let key_len = u64::from_le_bytes(kv[..8].try_into().unwrap()) as usize;
            boundaries.push(bytes.len() + 8);
            boundaries.push(bytes.len() + 8 + key_len);
            boundaries.push(bytes.len() + 12 + key_len);
            bytes.extend_from_slice(kv);
            boundaries.push(bytes.len());
        }
        Builder { bytes, boundaries }
    }

    pub fn llama_kvs(arch: &str) -> Vec<Vec<u8>> {
        vec![
            str_kv("general.architecture", arch.as_bytes()),
            u32_kv(&format!("{arch}.block_count"), 32),
            u32_kv(&format!("{arch}.attention.head_count"), 32),
            u32_kv(&format!("{arch}.attention.head_count_kv"), 8),
            u32_kv(&format!("{arch}.embedding_length"), 4096),
            u32_kv(&format!("{arch}.context_length"), 8192),
            str_kv("general.name", b"Model"),
        ]
    }

    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "witchgrid-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        pub fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn all(_: &str) -> bool {
        true
    }

    fn parse(dir: &TempDir, bytes: &[u8]) -> Result<Metadata> {
        read_metadata(&dir.file("case.gguf", bytes), all)
    }

    #[test]
    fn valid_v3_with_every_scalar_shape() {
        let dir = TempDir::new("gguf-valid");
        let mut kvs = llama_kvs("llama");
        kvs.extend([
            kv(b"u8", UINT8, &[0xff]),
            kv(b"i8", INT8, &[0xff]),
            kv(b"bool", BOOL, &[1]),
            kv(b"u16", UINT16, &[1, 2]),
            kv(b"i16", INT16, &[0xff, 0xff]),
            kv(b"i32", INT32, &(-1i32).to_le_bytes()),
            kv(b"i64", INT64, &(-5i64).to_le_bytes()),
            kv(b"u64", UINT64, &(1u64 << 63).to_le_bytes()),
            kv(b"f32", FLOAT32, &1f32.to_le_bytes()),
            kv(b"f64", FLOAT64, &1f64.to_le_bytes()),
        ]);
        let meta = parse(&dir, &gguf(3, &kvs).bytes).unwrap();
        let int = |key: &str| meta.get(key).cloned();
        assert_eq!(int("llama.block_count"), Some(Value::Int(32)));
        assert_eq!(int("general.name"), Some(Value::Str("Model".into())));
        for (key, value) in [
            ("u8", 255),
            ("i8", 255),
            ("bool", 1),
            ("u16", 513),
            ("i16", 65535),
            ("i32", 4294967295),
            ("i64", -5),
            ("u64", i64::MIN),
        ] {
            assert_eq!(int(key), Some(Value::Int(value)), "{key}");
        }
        assert_eq!(int("f32"), Some(Value::Null));
        assert_eq!(meta.non_null("f64"), None);
    }

    #[test]
    fn v2_and_other_versions_and_bad_magic_are_rejected_like_the_release() {
        let dir = TempDir::new("gguf-version");
        // v0.9.7 parses only v3. A well-formed v2 file is skipped.
        for version in [1, 2, 4] {
            assert!(matches!(
                parse(&dir, &gguf(version, &llama_kvs("llama")).bytes),
                Err(GgufError::UnsupportedVersion(v)) if v == version
            ));
        }
        let mut bytes = gguf(3, &llama_kvs("llama")).bytes;
        bytes[3] = b'G';
        assert!(matches!(parse(&dir, &bytes), Err(GgufError::BadMagic)));
        assert!(matches!(parse(&dir, b""), Err(GgufError::Truncated)));
    }

    #[test]
    fn truncation_at_every_section_boundary_and_inside_each_field() {
        let dir = TempDir::new("gguf-truncated");
        let built = gguf(3, &llama_kvs("llama"));
        assert!(parse(&dir, &built.bytes).is_ok());
        let mut cuts: Vec<usize> = built.boundaries.clone();
        cuts.extend(built.boundaries.iter().map(|b| b.saturating_sub(1)));
        cuts.extend(0..40);
        for cut in cuts.into_iter().filter(|&cut| cut < built.bytes.len()) {
            assert!(
                matches!(parse(&dir, &built.bytes[..cut]), Err(GgufError::Truncated)),
                "cut at {cut}"
            );
        }
        // More declared KVs than present.
        let short = gguf_counted(3, 0, 8, &llama_kvs("llama"));
        assert!(matches!(
            parse(&dir, &short.bytes),
            Err(GgufError::Truncated)
        ));
    }

    #[test]
    fn hostile_counts_and_lengths_are_bounded_before_allocation() {
        let dir = TempDir::new("gguf-hostile");
        let kvs = llama_kvs("llama");
        for count in [MAX_KV_COUNT + 1, u64::MAX, 1 << 63] {
            assert!(matches!(
                parse(&dir, &gguf_counted(3, 0, count, &kvs).bytes),
                Err(GgufError::KvCount(n)) if n == count
            ));
        }
        // The cap itself is accepted, then the missing KVs are truncation.
        assert!(matches!(
            parse(&dir, &gguf_counted(3, 0, MAX_KV_COUNT, &kvs).bytes),
            Err(GgufError::Truncated)
        ));
        // Tensor counts are never used for allocation.
        assert!(parse(&dir, &gguf_counted(3, u64::MAX, 7, &kvs).bytes).is_ok());

        for length in [1 << 40, u64::MAX, MAX_STRING_LEN + 1] {
            let mut bytes = gguf_counted(3, 0, 1, &[]).bytes;
            bytes.extend_from_slice(&length.to_le_bytes());
            bytes.extend_from_slice(b"padding!");
            assert!(matches!(
                parse(&dir, &bytes),
                Err(GgufError::StringLength(n)) if n == length
            ));
        }
        // Longer than the file even though under the release cap.
        let mut bytes = gguf_counted(3, 0, 1, &[]).bytes;
        bytes.extend_from_slice(&4096u64.to_le_bytes());
        assert!(matches!(
            parse(&dir, &bytes),
            Err(GgufError::StringLength(4096))
        ));

        let array = |element: u32, count: u64, rest: &[u8]| {
            let mut payload = element.to_le_bytes().to_vec();
            payload.extend_from_slice(&count.to_le_bytes());
            payload.extend_from_slice(rest);
            let mut kvs = llama_kvs("llama");
            kvs.push(kv(b"tokenizer.ggml.tokens", ARRAY, &payload));
            gguf(3, &kvs).bytes
        };
        for count in [MAX_ARRAY_COUNT + 1, u64::MAX, 1 << 30] {
            assert!(matches!(
                parse(&dir, &array(UINT8, count, &[])),
                Err(GgufError::ArrayCount(n)) if n == count
            ));
        }
        // v0.9.7 discards a scalar array body without indexing it, so a
        // trailing one that runs past the end is accepted (CatalogRelease)...
        assert!(parse(&dir, &array(UINT32, 40, &[0; 8])).is_ok());
        // ...but the next element's string length is indexed: truncation.
        assert!(matches!(
            parse(&dir, &array(STRING, 3, &string(b"a"))),
            Err(GgufError::Truncated)
        ));
        // A short array string body at EOF is discarded too.
        assert!(
            parse(
                &dir,
                &array(STRING, 1, &[&9u64.to_le_bytes()[..], b"ab"].concat())
            )
            .is_ok()
        );
        // Trailing f32/f64 values short at EOF read as null and are listed.
        for (t, have) in [(FLOAT32, 0), (FLOAT32, 3), (FLOAT64, 0), (FLOAT64, 5)] {
            let mut kvs = llama_kvs("llama");
            kvs.push(kv(b"llama.rope.freq_base", t, &vec![0; have]));
            let meta = parse(&dir, &gguf(3, &kvs).bytes).unwrap();
            assert_eq!(meta.get("llama.rope.freq_base"), Some(&Value::Null));
        }
        // A short trailing integer scalar is indexed: truncation.
        let mut kvs = llama_kvs("llama");
        kvs.push(kv(b"llama.x", UINT32, &[1, 2]));
        assert!(matches!(
            parse(&dir, &gguf(3, &kvs).bytes),
            Err(GgufError::Truncated)
        ));
        // Anything indexed after a short discard is truncation.
        let mut bytes = array(UINT32, 40, &[0; 8]);
        bytes.splice(16..24, 9u64.to_le_bytes());
        assert!(matches!(parse(&dir, &bytes), Err(GgufError::Truncated)));
        // Unknown element types fail only when an element is read.
        assert!(parse(&dir, &array(13, 0, &[])).is_ok());
        assert!(matches!(
            parse(&dir, &array(13, 1, &[0; 8])),
            Err(GgufError::UnsupportedType(13))
        ));
        let mut strings = Vec::new();
        for token in [&b"a"[..], b"bb", b""] {
            strings.extend(string(token));
        }
        assert!(parse(&dir, &array(STRING, 3, &strings)).is_ok());

        let mut kvs = llama_kvs("llama");
        kvs.push(kv(b"x", 13, &[0; 8]));
        assert!(matches!(
            parse(&dir, &gguf(3, &kvs).bytes),
            Err(GgufError::UnsupportedType(13))
        ));
    }

    #[test]
    fn array_nesting_depth_matches_the_release_cap() {
        let dir = TempDir::new("gguf-depth");
        // `levels` nested arrays, innermost holding one u8.
        let nested = |levels: u32| {
            let mut payload = Vec::new();
            for _ in 1..levels {
                payload.extend_from_slice(&ARRAY.to_le_bytes());
                payload.extend_from_slice(&1u64.to_le_bytes());
            }
            payload.extend_from_slice(&UINT8.to_le_bytes());
            payload.extend_from_slice(&1u64.to_le_bytes());
            payload.push(7);
            let mut kvs = llama_kvs("llama");
            kvs.push(kv(b"deep", ARRAY, &payload));
            gguf(3, &kvs).bytes
        };
        assert!(parse(&dir, &nested(64)).is_ok());
        assert!(matches!(
            parse(&dir, &nested(65)),
            Err(GgufError::NestingTooDeep)
        ));
    }

    #[test]
    fn strings_decode_as_latin1_drop_nul_and_follow_the_short_rule() {
        let dir = TempDir::new("gguf-strings");
        let mut kvs = llama_kvs("llama");
        kvs.extend([
            str_kv("general.name", b"Caf\xc3\xa9\0 \xff"),
            str_kv("general.source.url", b"short"),
            // Long non-wanted strings do not replace an earlier value.
            str_kv("general.source.url", &[b'u'; 257]),
            // NULs do not count toward the 256-character rule.
            str_kv("general.source_url", &[&[b'u'; 256][..], b"\0\0"].concat()),
            str_kv("long.arch.key", &[b'x'; 300]),
            kv(b"general.\0nul", UINT32, &9u32.to_le_bytes()),
        ]);
        let meta = parse(&dir, &gguf(3, &kvs).bytes).unwrap();
        assert_eq!(
            meta.get("general.name"),
            Some(&Value::Str("Caf\u{c3}\u{a9} \u{ff}".into()))
        );
        assert_eq!(
            meta.get("general.source.url"),
            Some(&Value::Str("short".into()))
        );
        assert_eq!(
            meta.get("general.source_url"),
            Some(&Value::Str("u".repeat(256)))
        );
        assert_eq!(meta.get("long.arch.key"), None);
        assert_eq!(meta.get("general.nul"), Some(&Value::Int(9)));

        // Wanted keys keep long values, within the Rust retention bound.
        let long = "n".repeat(MAX_RETAINED_STRING as usize);
        let mut kvs = llama_kvs("llama");
        kvs.push(str_kv("general.name", long.as_bytes()));
        let meta = parse(&dir, &gguf(3, &kvs).bytes).unwrap();
        assert_eq!(meta.get("general.name"), Some(&Value::Str(long.clone())));
        let mut kvs = llama_kvs("llama");
        kvs.push(str_kv("general.name", format!("{long}n").as_bytes()));
        assert!(matches!(
            parse(&dir, &gguf(3, &kvs).bytes),
            Err(GgufError::RetainedStringTooLong)
        ));
        // Untracked long values and overlong keys are skipped, not retained.
        let meta = read_metadata(&dir.file("case.gguf", &gguf(3, &kvs).bytes), |key| {
            key != "general.name"
        })
        .unwrap();
        assert_eq!(meta.get("general.name"), None);
        let mut kvs = llama_kvs("llama");
        kvs.push(u32_kv(&"k".repeat(MAX_RETAINED_STRING as usize + 1), 1));
        assert_eq!(parse(&dir, &gguf(3, &kvs).bytes).unwrap().values.len(), 7);
    }

    #[test]
    fn non_regular_files_are_not_opened_for_parsing() {
        let dir = TempDir::new("gguf-dir");
        fs::create_dir(dir.0.join("model.gguf")).unwrap();
        assert!(read_metadata(&dir.0.join("model.gguf"), all).is_err());
    }
}
