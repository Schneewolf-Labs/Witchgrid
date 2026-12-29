//! Local GGUF catalog, as built by v0.9.7 `agent/models.hml::scan`.

pub mod gguf;
pub mod inspect;
pub mod sabrewing;

use crate::command::{self, Limits};
use gguf::{Metadata, Value};
use serde::Serialize;
use std::{ffi::OsStr, path::Path, time::Duration};

/// Rust-only bounds on the `find` walk (v0.9.7 waits for any amount of output).
pub const FIND_LIMITS: Limits = Limits {
    bytes: 16 * 1024 * 1024,
    timeout: Duration::from_secs(60),
};
const MAX_DEPTH: &str = "9"; // models.hml passes max_depth 8, plus one.

const GENERAL: [&str; 4] = [
    "general.architecture",
    "general.name",
    "general.source.url",
    "general.source_url",
];
const ARCH_SUFFIXES: [&str; 5] = [
    ".block_count",
    ".attention.head_count",
    ".attention.head_count_kv",
    ".embedding_length",
    ".context_length",
];

/// One catalog row, with the release's field order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub alias: String,
    pub path: String,
    pub size_mb: i64,
    pub architecture: serde_json::Value,
    pub n_layers: serde_json::Value,
    pub n_heads: serde_json::Value,
    pub n_kv_heads: serde_json::Value,
    pub embedding_length: serde_json::Value,
    pub claimed_context: serde_json::Value,
    pub general_name: serde_json::Value,
    pub source_url: serde_json::Value,
}

fn json(value: Option<&Value>) -> serde_json::Value {
    match value {
        Some(Value::Int(i)) => (*i).into(),
        Some(Value::Str(s)) => s.as_str().into(),
        Some(Value::Null) | None => serde_json::Value::Null,
    }
}

/// `path/to/Name.Q4.gguf` → `name.q4`. Only ASCII letters are lowered.
pub fn alias_from_path(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".gguf")
        .unwrap_or(name)
        .to_ascii_lowercase()
}

/// The release concatenates the architecture value with each key suffix.
fn arch_prefix(meta: &Metadata) -> Option<String> {
    match meta.non_null("general.architecture")? {
        Value::Str(arch) => Some(arch.clone()),
        Value::Int(arch) => Some(arch.to_string()),
        Value::Null => None,
    }
}

#[derive(Debug)]
pub enum Skip {
    Parse(gguf::GgufError),
    MissingArchitecture,
}

impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(err) => write!(f, "{err}"),
            Self::MissingArchitecture => {
                f.write_str("missing arch metadata (not a runnable GGUF for placement)")
            }
        }
    }
}

/// Parse one file into a catalog entry, or say why the release skips it.
pub fn entry(path: &str) -> Result<Entry, Skip> {
    // First pass: find the architecture. Second pass: read only its keys.
    // Neither pass retains anything the entry does not use.
    let general =
        gguf::read_metadata(Path::new(path), |key| GENERAL.contains(&key)).map_err(Skip::Parse)?;
    let Some(arch) = arch_prefix(&general) else {
        return Err(Skip::MissingArchitecture);
    };
    let keys: Vec<String> = ARCH_SUFFIXES.iter().map(|s| format!("{arch}{s}")).collect();
    let meta = gguf::read_metadata(Path::new(path), |key| {
        GENERAL.contains(&key) || keys.iter().any(|k| k == key)
    })
    .map_err(Skip::Parse)?;
    // The file may have changed between passes. Use the second pass only.
    if arch_prefix(&meta).as_deref() != Some(&arch) {
        return Err(Skip::MissingArchitecture);
    }
    let get = |index: usize| meta.non_null(&keys[index]);
    let (Some(layers), Some(heads), Some(embedding)) = (get(0), get(1), get(3)) else {
        return Err(Skip::MissingArchitecture);
    };
    Ok(Entry {
        alias: alias_from_path(path),
        path: path.to_owned(),
        size_mb: (meta.file_size / 1_048_576) as i64,
        architecture: json(meta.non_null("general.architecture")),
        n_layers: json(Some(layers)),
        n_heads: json(Some(heads)),
        n_kv_heads: json(get(2).or(Some(heads))),
        embedding_length: json(Some(embedding)),
        claimed_context: json(get(4).or(Some(&Value::Int(0)))),
        general_name: json(meta.get("general.name")),
        source_url: json(
            meta.non_null("general.source.url")
                .or_else(|| meta.get("general.source_url")),
        ),
    })
}

/// List `*.gguf` files under `root` exactly as v0.9.7 does: `find -L` from
/// PATH, then drop blank lines and anything below a hidden component.
pub fn walk(root: &str, out: &mut Vec<String>) {
    if root.starts_with('-') {
        // Rust-only: never let a root be read as a find expression.
        eprintln!("[catalog] skip option-like scan root {root:?}");
        return;
    }
    let args = [
        "-L",
        root,
        "-maxdepth",
        MAX_DEPTH,
        "-type",
        "f",
        "-name",
        "*.gguf",
    ]
    .map(OsStr::new);
    // Missing find is an empty walk in the release. Unreadable subtrees only
    // print to stderr and set a nonzero status, which it also ignores.
    let stdout = match command::capture(OsStr::new("find"), &args, FIND_LIMITS) {
        Ok(output) => command::c_text(&output.stdout),
        Err(command::CaptureError::Spawn) => return,
        Err(err) => {
            eprintln!("[catalog] skip scan root {root:?}: find {err:?}");
            return;
        }
    };
    for line in stdout.split('\n') {
        let path = line.trim_matches([' ', '\t', '\n', '\r']);
        if !path.is_empty() && !path.contains("/.") {
            out.push(path.to_owned());
        }
    }
}

fn exists(path: &str) -> bool {
    !path.contains('\0') && Path::new(path).exists()
}

/// Canonical first, then each extra in order. First alias wins.
pub fn scan(canonical: Option<&str>, extras: &[String]) -> Vec<Entry> {
    let mut paths = Vec::new();
    for root in canonical
        .into_iter()
        .chain(extras.iter().map(String::as_str))
    {
        if exists(root) {
            walk(root, &mut paths);
        }
    }
    let mut entries: Vec<Entry> = Vec::new();
    for path in paths {
        match entry(&path) {
            Err(skip) => eprintln!("[catalog] skip {path}: {skip}"),
            Ok(found) => {
                if let Some(first) = entries.iter().find(|e| e.alias == found.alias) {
                    eprintln!(
                        "[catalog] dup alias {} (already at {}; ignoring {path})",
                        found.alias, first.path
                    );
                } else {
                    entries.push(found);
                }
            }
        }
    }
    let mut sabrewing_dirs = Vec::new();
    for root in canonical
        .into_iter()
        .chain(extras.iter().map(String::as_str))
    {
        if exists(root) {
            sabrewing::walk(root, &mut sabrewing_dirs);
        }
    }
    for dir in sabrewing_dirs {
        let Some(found) = sabrewing::entry(&dir) else {
            continue;
        };
        if let Some(first) = entries.iter().find(|e| e.alias == found.alias) {
            eprintln!(
                "[catalog] dup alias {} (already at {}; ignoring {})",
                found.alias,
                first.path,
                dir.display()
            );
        } else {
            entries.push(found);
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::gguf::tests::{TempDir, gguf, kv, llama_kvs, str_kv, u32_kv};
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::symlink};

    fn model(dir: &Path, name: &str, kvs: &[Vec<u8>]) -> String {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, gguf(3, kvs).bytes).unwrap();
        path.to_str().unwrap().to_owned()
    }

    #[test]
    fn entry_fields_defaults_and_value_shapes() {
        let dir = TempDir::new("catalog-entry");
        let path = model(&dir.0, "Mahou-1.5.Q5_K_M.gguf", &llama_kvs("llama"));
        let found = entry(&path).unwrap();
        assert_eq!(
            serde_json::to_value(&found).unwrap(),
            json!({
                "alias": "mahou-1.5.q5_k_m", "path": path, "size_mb": 0,
                "architecture": "llama", "n_layers": 32, "n_heads": 32, "n_kv_heads": 8,
                "embedding_length": 4096, "claimed_context": 8192,
                "general_name": "Model", "source_url": null,
            })
        );
        // Field order is the release's.
        assert!(
            serde_json::to_string(&found)
                .unwrap()
                .starts_with(r#"{"alias":"#)
        );

        // Numeric architecture, f32 context, missing KV heads and fallbacks.
        let path = model(
            &dir.0,
            "numeric.gguf",
            &[
                u32_kv("general.architecture", 7),
                u32_kv("7.block_count", 1),
                u32_kv("7.attention.head_count", 2),
                str_kv("7.embedding_length", b"4096"),
                kv(b"7.context_length", 6, &[0; 4]),
                kv(b"general.name", 7, &[1]),
                str_kv("general.source_url", b"fallback"),
            ],
        );
        let found = entry(&path).unwrap();
        assert_eq!(
            (
                found.architecture,
                found.n_kv_heads,
                found.embedding_length,
                found.claimed_context,
                found.general_name,
                found.source_url
            ),
            (
                json!(7),
                json!(2),
                json!("4096"),
                json!(0),
                json!(1),
                json!("fallback")
            )
        );

        for kvs in [
            vec![],
            vec![u32_kv("q.block_count", 1)],
            vec![
                str_kv("general.architecture", b"q"),
                u32_kv("q.block_count", 1),
                u32_kv("q.embedding_length", 3),
            ],
            vec![
                str_kv("general.architecture", b"q"),
                kv(b"q.block_count", 6, &[0; 4]),
                u32_kv("q.attention.head_count", 1),
                u32_kv("q.embedding_length", 3),
            ],
        ] {
            let path = model(&dir.0, "skip.gguf", &kvs);
            assert!(matches!(entry(&path), Err(Skip::MissingArchitecture)));
        }
    }

    #[test]
    fn size_is_whole_mebibytes() {
        let dir = TempDir::new("catalog-size");
        let path = model(&dir.0, "big.gguf", &llama_kvs("llama"));
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(3 * 1_048_576 + 524_288)
            .unwrap();
        assert_eq!(entry(&path).unwrap().size_mb, 3);
    }

    #[test]
    fn alias_strips_one_suffix_and_lowers_ascii_only() {
        assert_eq!(alias_from_path("/m/Upper.Q4_K_M.gguf"), "upper.q4_k_m");
        assert_eq!(alias_from_path("/m/Ünï.GGUF"), "Ünï.gguf");
        assert_eq!(alias_from_path("/m/x.gguf.gguf"), "x.gguf");
        assert_eq!(alias_from_path("relative.gguf"), "relative");
        assert_eq!(alias_from_path("/m/.gguf"), "");
    }

    #[test]
    fn scan_orders_roots_skips_hidden_and_keeps_the_first_alias() {
        if Path::new("/usr/bin/find").exists() || Path::new("/bin/find").exists() {
            let dir = TempDir::new("catalog-scan");
            let canonical = dir.0.join("canonical");
            let extra = dir.0.join("extra");
            let kvs = llama_kvs("llama");
            let first = model(&canonical, "dup.gguf", &kvs);
            model(&extra, "dup.gguf", &kvs);
            model(&extra, "only-extra.gguf", &kvs);
            model(&canonical, ".cache/hidden.gguf", &kvs);
            model(&canonical, ".dot.gguf", &kvs);
            fs::write(canonical.join("corrupt.gguf"), b"GGUF\x03").unwrap();
            fs::write(canonical.join("notes.txt"), gguf(3, &kvs).bytes).unwrap();
            fs::write(canonical.join("upper.GGUF"), gguf(3, &kvs).bytes).unwrap();
            fs::create_dir(canonical.join("dir.gguf")).unwrap();
            symlink(canonical.join("missing"), canonical.join("dangling.gguf")).unwrap();
            let canonical = canonical.to_str().unwrap();
            let extras = [
                extra.to_str().unwrap().to_owned(),
                dir.0.join("absent").to_str().unwrap().to_owned(),
            ];
            let entries = scan(Some(canonical), &extras);
            let mut seen: Vec<_> = entries
                .iter()
                .map(|e| (e.alias.as_str(), e.path.as_str()))
                .collect();
            assert_eq!(seen[0], ("dup", first.as_str()));
            seen.sort();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[1].0, "only-extra");
            assert!(scan(None, &[]).is_empty());
            // Rust never hands find an option-like root.
            let mut out = Vec::new();
            walk("-delete", &mut out);
            assert!(out.is_empty());
        }
    }
}
