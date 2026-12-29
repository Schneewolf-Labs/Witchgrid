//! v0.9.7 `cp/gguf.hml`: the CP's own GGUF metadata reader (used only by
//! path-based placement, `pick_placement`) and the VRAM estimators
//! `estimate_vram_mb` / `estimate_vram_from_ingredients`.
//!
//! The reader keeps the release's hardening caps and its quirks: strings
//! are read byte-per-rune, float metadata is stored as null, and integers
//! are little-endian reads combined into an `i64`. Only the fields the
//! estimators use are exposed.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use serde_json::Value;

use crate::hval::{HResult, Internal, opt, req};

const GGUF_TYPE_UINT8: u32 = 0;
const GGUF_TYPE_INT8: u32 = 1;
const GGUF_TYPE_UINT16: u32 = 2;
const GGUF_TYPE_INT16: u32 = 3;
const GGUF_TYPE_UINT32: u32 = 4;
const GGUF_TYPE_INT32: u32 = 5;
const GGUF_TYPE_FLOAT32: u32 = 6;
const GGUF_TYPE_BOOL: u32 = 7;
const GGUF_TYPE_STRING: u32 = 8;
const GGUF_TYPE_ARRAY: u32 = 9;
const GGUF_TYPE_UINT64: u32 = 10;
const GGUF_TYPE_INT64: u32 = 11;
const GGUF_TYPE_FLOAT64: u32 = 12;

const GGUF_MAX_STRING_LEN: i64 = 67_108_864;
const GGUF_MAX_ARRAY_COUNT: i64 = 268_435_456;
const GGUF_MAX_KV_COUNT: i64 = 1_048_576;
const GGUF_MAX_SKIP_DEPTH: i32 = 64;
const ACTIVATION_OVERHEAD_MB: f64 = 1024.0;

/// A stored metadata value. Float types are stored as null by the release.
#[derive(Debug, Clone, PartialEq)]
pub enum Meta {
    Int(i64),
    Str(String),
    Null,
}

#[derive(Debug, Clone)]
pub struct Parsed {
    pub file_size: u64,
    pub meta: HashMap<String, Meta>,
}

struct Reader<R: Read> {
    inner: R,
}

impl<R: Read> Reader<R> {
    fn bytes(&mut self, n: usize) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; n];
        self.inner
            .read_exact(&mut buf)
            .map_err(|e| format!("gguf: read failed: {e}"))?;
        Ok(buf)
    }

    /// `f.read_bytes(n)` whose buffer is never indexed: the release reads
    /// what is left and carries on, so a file cut inside a skipped value
    /// is not an error there (rust-cp difference 13, matched). The next
    /// indexed read past the end fails as usual.
    fn discard(&mut self, n: usize) -> Result<(), String> {
        let limit = u64::try_from(n).unwrap_or(u64::MAX);
        std::io::copy(&mut (&mut self.inner).take(limit), &mut std::io::sink())
            .map(|_| ())
            .map_err(|e| format!("gguf: read failed: {e}"))
    }

    fn u32(&mut self) -> Result<i64, String> {
        let b = self.bytes(4)?;
        Ok(i64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])))
    }

    /// `read_u64`: `lo | (hi << 32)` in i64, so the top bit makes it negative.
    fn u64(&mut self) -> Result<i64, String> {
        let lo = self.u32()?;
        let hi = self.u32()?;
        Ok(lo | hi.wrapping_shl(32))
    }

    fn string(&mut self, max_bytes: i64) -> Result<String, String> {
        let n = self.u64()?;
        if !(0..=GGUF_MAX_STRING_LEN).contains(&n) || n > max_bytes {
            return Err(format!("gguf: string length out of range ({n})"));
        }
        if n == 0 {
            return Ok(String::new());
        }
        let buf = self.bytes(usize::try_from(n).map_err(|e| e.to_string())?)?;
        // Byte per rune, as the release builds the string.
        Ok(buf.into_iter().map(char::from).collect())
    }

    fn scalar(&mut self, t: u32, max_bytes: i64) -> Result<Meta, String> {
        Ok(match t {
            GGUF_TYPE_UINT32 | GGUF_TYPE_INT32 => Meta::Int(self.u32()?),
            GGUF_TYPE_UINT64 | GGUF_TYPE_INT64 => Meta::Int(self.u64()?),
            GGUF_TYPE_UINT8 | GGUF_TYPE_INT8 | GGUF_TYPE_BOOL => {
                Meta::Int(i64::from(self.bytes(1)?[0]))
            }
            GGUF_TYPE_UINT16 | GGUF_TYPE_INT16 => {
                let b = self.bytes(2)?;
                Meta::Int(i64::from(b[0]) | (i64::from(b[1]) << 8))
            }
            GGUF_TYPE_FLOAT32 => {
                self.discard(4)?;
                Meta::Null
            }
            GGUF_TYPE_FLOAT64 => {
                self.discard(8)?;
                Meta::Null
            }
            GGUF_TYPE_STRING => Meta::Str(self.string(max_bytes)?),
            other => return Err(format!("unsupported scalar gguf type: {other}")),
        })
    }

    fn skip(&mut self, t: u32, max_bytes: i64, depth: i32) -> Result<(), String> {
        if depth > GGUF_MAX_SKIP_DEPTH {
            return Err("gguf: array nesting too deep".to_owned());
        }
        match t {
            GGUF_TYPE_STRING => {
                let n = self.u64()?;
                if !(0..=GGUF_MAX_STRING_LEN).contains(&n) || n > max_bytes {
                    return Err(format!("gguf: string length out of range ({n})"));
                }
                if n > 0 {
                    self.discard(usize::try_from(n).map_err(|e| e.to_string())?)?;
                }
                Ok(())
            }
            GGUF_TYPE_ARRAY => {
                let elem = u32::try_from(self.u32()?).unwrap_or(u32::MAX);
                let count = self.u64()?;
                if !(0..=GGUF_MAX_ARRAY_COUNT).contains(&count) || count > max_bytes {
                    return Err(format!("gguf: array count out of range ({count})"));
                }
                for _ in 0..count {
                    self.skip(elem, max_bytes, depth + 1)?;
                }
                Ok(())
            }
            _ => {
                let size = scalar_size(t);
                if size == 0 {
                    return Err(format!("unsupported gguf type for skip: {t}"));
                }
                self.discard(size)?;
                Ok(())
            }
        }
    }
}

fn scalar_size(t: u32) -> usize {
    match t {
        GGUF_TYPE_UINT8 | GGUF_TYPE_INT8 | GGUF_TYPE_BOOL => 1,
        GGUF_TYPE_UINT16 | GGUF_TYPE_INT16 => 2,
        GGUF_TYPE_UINT32 | GGUF_TYPE_INT32 | GGUF_TYPE_FLOAT32 => 4,
        GGUF_TYPE_UINT64 | GGUF_TYPE_INT64 | GGUF_TYPE_FLOAT64 => 8,
        _ => 0,
    }
}

/// `read_metadata(path)`: header and every small scalar / short string.
pub fn read_metadata(path: &Path) -> Result<Parsed, String> {
    let file_size = std::fs::metadata(path)
        .map_err(|e| format!("gguf: stat failed: {e}"))?
        .len();
    let file = std::fs::File::open(path).map_err(|e| format!("gguf: open failed: {e}"))?;
    let mut r = Reader {
        inner: std::io::BufReader::new(file),
    };
    let max_bytes = i64::try_from(file_size).unwrap_or(i64::MAX);
    let magic = r.bytes(4)?;
    if magic != b"GGUF" {
        return Err(format!("not a GGUF file: {}", path.display()));
    }
    let version = r.u32()?;
    if version != 3 {
        return Err(format!(
            "unsupported GGUF version {version} (this parser handles v3)"
        ));
    }
    let _tensor_count = r.u64()?;
    let kv_count = r.u64()?;
    if !(0..=GGUF_MAX_KV_COUNT).contains(&kv_count) {
        return Err(format!("gguf: metadata_kv_count out of range ({kv_count})"));
    }
    let wanted = [
        "general.architecture",
        "general.name",
        "general.quantization_version",
        "general.file_type",
    ];
    let mut meta = HashMap::new();
    for _ in 0..kv_count {
        let key = r.string(max_bytes)?;
        let t = u32::try_from(r.u32()?).unwrap_or(u32::MAX);
        if t == GGUF_TYPE_ARRAY {
            r.skip(t, max_bytes, 0)?;
        } else if t == GGUF_TYPE_STRING {
            let s = r.string(max_bytes)?;
            if s.chars().count() <= 256 || wanted.contains(&key.as_str()) {
                meta.insert(key, Meta::Str(s));
            }
        } else {
            let v = r.scalar(t, max_bytes)?;
            meta.insert(key, v);
        }
    }
    Ok(Parsed { file_size, meta })
}

/// The two numbers placement reads from an estimate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    pub kv_total_mb: f64,
    pub total_mb: f64,
}

/// `kv_bytes_per_elem`.
fn kv_bytes_per_elem(kv_type: &Value) -> HResult<f64> {
    Ok(match kv_type.as_str() {
        Some("f16" | "fp16") => 2.0,
        Some("f32" | "fp32") => 4.0,
        Some("q8_0") => 1.125,
        Some("q4_0") => 0.5625,
        Some("q5_0") => 0.6875,
        _ => {
            return Err(Internal(format!(
                "unknown kv cache type: {}",
                crate::hval::concat(kv_type)
            )));
        }
    })
}

/// Hemlock `f64(v)` for numeric metadata and catalog cells.
pub fn to_f64(value: &Value) -> HResult<f64> {
    match value {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| Internal("numeric conversion failed".into())),
        // The v0.9.7 runtime reports f64() parse failures in these words.
        Value::String(s) => crate::hval::c_number_text(s)
            .parse()
            .map_err(|_| Internal(format!("Cannot parse '{s}' as integer"))),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        other => Err(Internal(format!(
            "Cannot convert {} to f64",
            crate::hval::type_name(other)
        ))),
    }
}

/// `let head_dim: i64 = embed / heads`: float division, truncated.
fn head_dim(embed: f64, heads: f64) -> f64 {
    (embed / heads).trunc()
}

fn finish(weights_mb: f64, kv_per_token_b: f64, context_tokens: i64) -> Estimate {
    let kv_total_mb = kv_per_token_b * context_tokens as f64 / 1_048_576.0;
    Estimate {
        kv_total_mb,
        total_mb: weights_mb + kv_total_mb + ACTIVATION_OVERHEAD_MB,
    }
}

/// `estimate_vram_from_ingredients(ing, context_tokens, kv_type)` over a
/// `node_models` row object.
pub fn estimate_from_ingredients(
    ing: &Value,
    context_tokens: i64,
    kv_type: &Value,
) -> HResult<Estimate> {
    let n_heads = req(ing, "n_heads")?;
    let n_kv_heads = match req(ing, "n_kv_heads")? {
        Value::Null => n_heads,
        other => other,
    };
    if n_heads.is_null() || n_heads.as_f64() == Some(0.0) {
        return Err(Internal(
            "gguf: ingredients n_heads is zero or missing".into(),
        ));
    }
    let heads = to_f64(n_heads)?;
    let embed = to_f64(req(ing, "embedding_length")?)?;
    let hd = head_dim(embed, heads);
    let bpe = kv_bytes_per_elem(kv_type)?;
    let kv_per_token_b = 2.0 * to_f64(req(ing, "n_layers")?)? * to_f64(n_kv_heads)? * hd * bpe;
    let weights_mb = to_f64(req(ing, "size_mb")?)?;
    Ok(finish(weights_mb, kv_per_token_b, context_tokens))
}

/// What a `node_models` row lets placement say about a model's VRAM
/// (C78, #24). v0.9.7 throws (a 500 from spawn and preview) on a row
/// without the architecture ingredients, e.g. `{alias, path, size_mb}`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RowEstimate {
    /// Every ingredient is usable: `estimate_from_ingredients`, unchanged.
    Full(Estimate),
    /// A usable `size_mb` but no usable `n_heads` (non-zero), `n_layers`,
    /// `embedding_length` or `n_kv_heads`: weights plus the activation
    /// overhead, the KV cache not counted (`kv_total_mb` 0).
    WeightsOnly(Estimate),
    /// No usable `size_mb`: the model cannot be sized.
    Unsized,
}

impl RowEstimate {
    pub fn total_mb(&self) -> Option<f64> {
        match self {
            RowEstimate::Full(e) | RowEstimate::WeightsOnly(e) => Some(e.total_mb),
            RowEstimate::Unsized => None,
        }
    }
}

/// [`estimate_from_ingredients`] over a catalog row whose ingredients may
/// be missing (C78, #24): a missing, `null` or non-numeric cell is
/// unknown, never an error. An unknown `kv_type` is still an error (it is
/// the profile's, not the row's).
pub fn estimate_catalog_row(
    row: &Value,
    context_tokens: i64,
    kv_type: &Value,
) -> HResult<RowEstimate> {
    kv_bytes_per_elem(kv_type)?;
    let cell = |key: &str| opt(row, key).ok().flatten().filter(|v| !v.is_null());
    let num = |key: &str| cell(key).and_then(|v| to_f64(v).ok());
    let Some(weights_mb) = num("size_mb") else {
        return Ok(RowEstimate::Unsized);
    };
    let heads_ok = num("n_heads").is_some_and(|h| h != 0.0);
    let kv_heads_ok = cell("n_kv_heads").is_none_or(|v| to_f64(v).is_ok());
    if heads_ok && kv_heads_ok && num("n_layers").is_some() && num("embedding_length").is_some() {
        let mut ing = row.clone();
        if let Value::Object(map) = &mut ing {
            map.entry("n_kv_heads").or_insert(Value::Null);
        }
        return Ok(RowEstimate::Full(estimate_from_ingredients(
            &ing,
            context_tokens,
            kv_type,
        )?));
    }
    Ok(RowEstimate::WeightsOnly(finish(weights_mb, 0.0, 0)))
}

/// `estimate_vram_mb(parsed, context_tokens, kv_type)`.
pub fn estimate_vram_mb(
    parsed: &Parsed,
    context_tokens: i64,
    kv_type: &Value,
) -> HResult<Estimate> {
    let arch = match parsed.meta.get("general.architecture") {
        Some(Meta::Str(arch)) => arch.clone(),
        Some(Meta::Int(i)) => i.to_string(),
        _ => return Err(Internal("no general.architecture in metadata".into())),
    };
    let key = |suffix: &str| match parsed.meta.get(&format!("{arch}.{suffix}")) {
        Some(Meta::Int(i)) => Ok(Some(*i as f64)),
        Some(Meta::Null) | None => Ok(None),
        Some(Meta::Str(_)) => Err(Internal(format!("non-numeric {arch}.{suffix}"))),
    };
    let n_layers = key("block_count")?;
    let n_heads = key("attention.head_count")?;
    let n_kv_heads = key("attention.head_count_kv")?;
    let embed = key("embedding_length")?;
    let (Some(n_layers), Some(n_heads), Some(embed)) = (n_layers, n_heads, embed) else {
        return Err(Internal(format!(
            "missing required architecture metadata for {arch}"
        )));
    };
    let n_kv_heads = n_kv_heads.unwrap_or(n_heads);
    if n_heads == 0.0 {
        return Err(Internal(format!(
            "gguf: attention.head_count is zero for {arch}"
        )));
    }
    let hd = head_dim(embed, n_heads);
    let bpe = kv_bytes_per_elem(kv_type)?;
    let kv_per_token_b = 2.0 * n_layers * n_kv_heads * hd * bpe;
    let weights_mb = parsed.file_size as f64 / 1_048_576.0;
    Ok(finish(weights_mb, kv_per_token_b, context_tokens))
}

fn is_ple_safetensors(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".safetensors")
        && (lower.starts_with("out-ple")
            || lower.starts_with("ple-")
            || lower.starts_with("ple_")
            || lower == "ple.safetensors")
}

/// Read a Sabrewing safetensors model directory (`config.json` + GPU-resident
/// `.safetensors` weights, excluding host-RAM mmap'd PLE shards) into the same
/// row shape as `node_models` for [`estimate_catalog_row`].
pub fn read_sabrewing_dir(dir: &Path) -> Result<Value, String> {
    let cfg_bytes = std::fs::read(dir.join("config.json"))
        .map_err(|e| format!("sabrewing: cannot read {}/config.json: {e}", dir.display()))?;
    let cfg: Value = serde_json::from_slice(&cfg_bytes)
        .map_err(|e| format!("sabrewing: invalid {}/config.json: {e}", dir.display()))?;
    let mut gpu_bytes: u64 = 0;
    let mut count: usize = 0;
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("sabrewing: cannot list {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.ends_with(".safetensors") {
            continue;
        }
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        count += 1;
        if !is_ple_safetensors(&name) {
            gpu_bytes = gpu_bytes.saturating_add(meta.len());
        }
    }
    if count == 0 {
        return Err(format!(
            "sabrewing: no .safetensors files found in {}",
            dir.display()
        ));
    }
    let tc = cfg.get("text_config").filter(|v| v.is_object());
    let cfg_int = |key: &str| {
        tc.and_then(|o| o.get(key))
            .and_then(Value::as_i64)
            .or_else(|| cfg.get(key).and_then(Value::as_i64))
    };
    let n_heads = cfg_int("num_attention_heads");
    let n_kv_heads = cfg_int("num_key_value_heads").or(n_heads);
    Ok(serde_json::json!({
        "size_mb": (gpu_bytes / 1_048_576) as i64,
        "n_layers": cfg_int("num_hidden_layers"),
        "n_heads": n_heads,
        "n_kv_heads": n_kv_heads,
        "embedding_length": cfg_int("hidden_size"),
    }))
}

/// Estimate VRAM for either a GGUF file or a Sabrewing model directory on disk.
pub fn estimate_model_path(path: &Path, context_tokens: i64, kv_type: &Value) -> HResult<Estimate> {
    if path.is_dir() {
        let row = read_sabrewing_dir(path).map_err(Internal)?;
        return match estimate_catalog_row(&row, context_tokens, kv_type)? {
            RowEstimate::Full(e) | RowEstimate::WeightsOnly(e) => Ok(e),
            RowEstimate::Unsized => Err(Internal(format!(
                "sabrewing: cannot size model directory {}",
                path.display()
            ))),
        };
    }
    let parsed = read_metadata(path).map_err(Internal)?;
    estimate_vram_mb(&parsed, context_tokens, kv_type)
}

/// Context size and KV cache type for placement/estimation: prefers
/// `intent.context` / `intent.kv_cache_k` when set, falling back to legacy
/// top-level `context` / `kv_type` (requiring `context` in one of those two
/// places so profiles without any context are still refused by `/api/bench`).
pub fn profile_context_and_kv(profile: &Value) -> HResult<(i64, Value)> {
    let intent = opt(profile, "intent")?;
    let intent_ctx = match intent {
        Some(obj) => opt(obj, "context")?,
        None => None,
    };
    let ctx_val = match intent_ctx {
        Some(v) => v,
        None => req(profile, "context")?,
    };
    let context = crate::hval::to_i64(ctx_val)?;
    let intent_kv = match intent {
        Some(obj) => opt(obj, "kv_cache_k")?,
        None => None,
    };
    let is_sabrewing = opt(profile, "binary")?.and_then(Value::as_str) == Some("sabrewing");
    let kv = if let Some(v) = intent_kv {
        v.clone()
    } else if let Some(v) = opt(profile, "kv_type")? {
        v.clone()
    } else if intent_ctx.is_some() || is_sabrewing {
        Value::String("f16".into())
    } else {
        req(profile, "kv_type")?.clone()
    };
    Ok((context, kv))
}

/// `profile?.kv_type ?? "f16"`.
pub fn kv_or_f16(profile: &Value) -> HResult<Value> {
    Ok(opt(profile, "kv_type")?
        .cloned()
        .unwrap_or_else(|| Value::String("f16".into())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub fn tiny_gguf() -> Vec<u8> {
        fn s(out: &mut Vec<u8>, text: &str) {
            out.extend_from_slice(&(text.len() as u64).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        let mut out = b"GGUF".to_vec();
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&6u64.to_le_bytes());
        s(&mut out, "general.architecture");
        out.extend_from_slice(&GGUF_TYPE_STRING.to_le_bytes());
        s(&mut out, "llama");
        for (key, value) in [
            ("llama.block_count", 32u32),
            ("llama.attention.head_count", 32),
            ("llama.attention.head_count_kv", 8),
            ("llama.embedding_length", 4096),
        ] {
            s(&mut out, key);
            out.extend_from_slice(&GGUF_TYPE_UINT32.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }
        s(&mut out, "tokenizer.ggml.tokens");
        out.extend_from_slice(&GGUF_TYPE_ARRAY.to_le_bytes());
        out.extend_from_slice(&GGUF_TYPE_STRING.to_le_bytes());
        out.extend_from_slice(&2u64.to_le_bytes());
        s(&mut out, "a");
        s(&mut out, "bc");
        out
    }

    #[test]
    fn reads_and_estimates_like_the_release() {
        let dir = std::env::temp_dir().join(format!("wg-cp-gguf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.gguf");
        std::fs::write(&path, tiny_gguf()).unwrap();
        let parsed = read_metadata(&path).unwrap();
        assert_eq!(
            parsed.meta.get("general.architecture"),
            Some(&Meta::Str("llama".into()))
        );
        let est = estimate_vram_mb(&parsed, 8192, &json!("q8_0")).unwrap();
        // 2 * 32 * 8 * 128 * 1.125 = 73728 bytes/token → 576 MB at 8192.
        assert_eq!(est.kv_total_mb, 576.0);
        std::fs::write(&path, b"GGUF\x02\0\0\0").unwrap();
        assert!(read_metadata(&path).unwrap_err().contains("version 2"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_cut_inside_a_skipped_trailing_value_reads_like_the_release() {
        let dir = std::env::temp_dir().join(format!("wg-cp-gguf-cut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.gguf");
        let full = tiny_gguf();
        // The last KV is a string array whose last element ("bc") is
        // skipped without indexing its bytes: a cut there is read as whole.
        std::fs::write(&path, &full[..full.len() - 2]).unwrap();
        assert!(read_metadata(&path).is_ok());
        // One byte earlier the element's length itself is cut: indexed.
        std::fs::write(&path, &full[..full.len() - 3]).unwrap();
        assert!(read_metadata(&path).unwrap_err().contains("read failed"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ingredient_estimates_and_errors() {
        let ing = json!({"size_mb": 7000, "n_layers": 40, "n_heads": 32, "n_kv_heads": 8,
                         "embedding_length": 5120});
        let est = estimate_from_ingredients(&ing, 131072, &json!("q4_0")).unwrap();
        // 2 * 40 * 8 * 160 * 0.5625 = 57600 bytes/token → 7200 MB at 131072.
        assert_eq!(est.kv_total_mb, 7200.0);
        assert_eq!(est.total_mb, 7000.0 + 7200.0 + 1024.0);
        let no_heads = json!({"size_mb": 1, "n_layers": 1, "n_heads": null, "n_kv_heads": null,
                              "embedding_length": 1});
        assert!(estimate_from_ingredients(&no_heads, 1, &json!("f16")).is_err());
        assert!(estimate_from_ingredients(&ing, 1, &json!("q3")).is_err());
    }

    #[test]
    fn catalog_rows_without_ingredients_are_sized_by_weights_c78() {
        let full = json!({"size_mb": 7000, "n_layers": 40, "n_heads": 32, "n_kv_heads": 8,
                          "embedding_length": 5120});
        let q4 = json!("q4_0");
        assert_eq!(
            estimate_catalog_row(&full, 131072, &q4).unwrap(),
            RowEstimate::Full(estimate_from_ingredients(&full, 131072, &q4).unwrap())
        );
        // n_kv_heads null or absent falls back to n_heads, as in the release.
        let mha = json!({"size_mb": 1, "n_layers": 2, "n_heads": 4, "embedding_length": 64});
        let mut mha_null = mha.clone();
        mha_null["n_kv_heads"] = Value::Null;
        assert_eq!(
            estimate_catalog_row(&mha, 4096, &json!("f16")).unwrap(),
            RowEstimate::Full(estimate_from_ingredients(&mha_null, 4096, &json!("f16")).unwrap())
        );
        let weights_only = RowEstimate::WeightsOnly(Estimate {
            kv_total_mb: 0.0,
            total_mb: 10.0 + 1024.0,
        });
        // The #24 row: only alias/path/size_mb.
        let bare = json!({"alias": "bare", "path": "/models/bare.gguf", "size_mb": 10});
        assert_eq!(
            estimate_catalog_row(&bare, 8192, &json!("q8_0")).unwrap(),
            weights_only
        );
        for (key, value) in [
            ("n_heads", Value::Null),
            ("n_heads", json!(0)),
            ("n_layers", Value::Null),
            ("embedding_length", Value::Null),
            ("n_layers", json!("many")),
            ("n_kv_heads", json!([1])),
        ] {
            let mut row = json!({"size_mb": 10, "n_layers": 4, "n_heads": 8, "n_kv_heads": 8,
                                 "embedding_length": 512});
            row[key] = value.clone();
            assert_eq!(
                estimate_catalog_row(&row, 8192, &json!("f16")).unwrap(),
                weights_only,
                "{key} = {value}"
            );
        }
        for size in [Value::Null, json!("big"), json!({})] {
            let mut row = full.clone();
            row["size_mb"] = size;
            assert_eq!(
                estimate_catalog_row(&row, 1, &q4).unwrap(),
                RowEstimate::Unsized
            );
        }
        assert_eq!(RowEstimate::Unsized.total_mb(), None);
        assert_eq!(weights_only.total_mb(), Some(1034.0));
        // An unknown KV type is the profile's error, as before.
        assert!(estimate_catalog_row(&bare, 1, &json!("q3")).is_err());
    }

    #[test]
    fn estimate_model_path_handles_sabrewing_dir_and_excludes_ple() {
        let dir = std::env::temp_dir().join(format!("wg-cp-sabrewing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"model_type":"qwen4_moe","text_config":{"hidden_size":2048,"num_hidden_layers":40,"num_attention_heads":16,"num_key_value_heads":2}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("out-layer-000.safetensors"),
            vec![0u8; 4 * 1024 * 1024],
        )
        .unwrap();
        std::fs::write(
            dir.join("out-ple-L001.safetensors"),
            vec![0u8; 16 * 1024 * 1024],
        )
        .unwrap();

        let est = estimate_model_path(&dir, 8192, &json!("f16")).unwrap();
        assert_eq!(est.kv_total_mb, 320.0);
        assert_eq!(est.total_mb, 4.0 + 320.0 + ACTIVATION_OVERHEAD_MB);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_context_and_kv_supports_intent_only_and_rejects_noctx() {
        assert_eq!(
            profile_context_and_kv(&json!({
                "binary": "sabrewing",
                "intent": {"context": 8192}
            }))
            .unwrap(),
            (8192, json!("f16"))
        );
        assert_eq!(
            profile_context_and_kv(&json!({
                "binary": "llama-server",
                "intent": {"context": 16384, "kv_cache_k": "q8_0"}
            }))
            .unwrap(),
            (16384, json!("q8_0"))
        );
        assert_eq!(
            profile_context_and_kv(&json!({
                "context": 4096,
                "kv_type": "q4_0"
            }))
            .unwrap(),
            (4096, json!("q4_0"))
        );
        // Profiles with neither intent.context nor top-level context still fail.
        assert!(profile_context_and_kv(&json!({"binary": "llama-server"})).is_err());
    }
}
