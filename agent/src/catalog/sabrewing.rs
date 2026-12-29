//! Sabrewing model directory discovery, `config.json` introspection, and
//! engine binary resolution.
//!
//! Sabrewing serves safetensors model directories (both BF16 and pre-quantized
//! `i4` directories) via `openai_server.py` + a per-architecture C engine
//! binary (`qwen4`, `inkling2`, `laguna`, `qwen35`, `inkling`, `glm53`,
//! `deepseek`, `olmoe`, `colibri`).

use super::Entry;
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Engine binaries Sabrewing installs alongside `openai_server.py`.
pub const KNOWN_ENGINES: &[&str] = &[
    "qwen4", "inkling2", "laguna", "qwen35", "inkling", "glm53", "deepseek", "olmoe", "colibri",
];

/// Max recursion depth when walking model scan roots for Sabrewing directories.
const MAX_WALK_DEPTH: usize = 4;

/// Map a Sabrewing arch name (`profile.arch` or `config.json` family) to the
/// C engine binary name beside `openai_server.py`.
pub fn engine_binary_for_arch(arch: &str) -> Option<&'static str> {
    match arch {
        "qwen4" => Some("qwen4"),
        "inkling2" => Some("inkling2"),
        "laguna" => Some("laguna"),
        "qwen35" | "qwen3_5" => Some("qwen35"),
        "inkling" => Some("inkling"),
        "glm53" => Some("glm53"),
        "deepseek" => Some("deepseek"),
        "olmoe" => Some("olmoe"),
        "glm" | "colibri" => Some("colibri"),
        _ => None,
    }
}

/// Detect `(arch, engine_binary)` from a parsed HuggingFace `config.json`,
/// matching Sabrewing's `swing` / `openai_server.py::detect_arch_from_config`.
///
/// Returns `None` for unrecognized `model_type` values so non-Sabrewing
/// directories under a shared model root are not misclassified.
pub fn detect_arch_from_config(cfg: &Value) -> Option<(&'static str, &'static str)> {
    let mt = cfg
        .get("model_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let tc_mt = cfg
        .get("text_config")
        .and_then(|tc| tc.get("model_type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mts = format!("{mt} {tc_mt}").to_ascii_lowercase();
    if mts.contains("inkling2") {
        Some(("inkling2", "inkling2"))
    } else if mts.contains("inkling") {
        Some(("inkling", "inkling"))
    } else if mts.contains("laguna") {
        Some(("laguna", "laguna"))
    } else if mts.contains("qwen4") {
        Some(("qwen4", "qwen4"))
    } else if mts.contains("qwen3_5") || mts.contains("qwen35") {
        Some(("qwen35", "qwen35"))
    } else if mts.contains("glm5_next") {
        Some(("glm53", "glm53"))
    } else if mts.contains("deepseek") {
        Some(("deepseek", "deepseek"))
    } else if mts.contains("olmoe") {
        Some(("olmoe", "olmoe"))
    } else if mts.contains("glm") {
        Some(("glm", "colibri"))
    } else {
        None
    }
}

/// Detect `(arch, engine_binary)` from `<dir>/config.json`.
pub fn detect_arch_from_dir(dir: &Path) -> Option<(&'static str, &'static str)> {
    let bytes = fs::read(dir.join("config.json")).ok()?;
    let cfg: Value = serde_json::from_slice(&bytes).ok()?;
    detect_arch_from_config(&cfg)
}

/// Per-layer embedding (PLE) shards are host-RAM mmap'd by Sabrewing rather
/// than uploaded to GPU VRAM (e.g. `out-ple-L001.safetensors` is 39 GB on
/// `kintsugi2_qwen4_i4` while GPU-resident weights are ~19 GB).
pub fn is_ple_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".safetensors")
        && (lower.starts_with("out-ple")
            || lower.starts_with("ple-")
            || lower.starts_with("ple_")
            || lower == "ple.safetensors")
}

/// Resolve `openai_server.py` from `WITCHGRID_SABREWING_DIR` (if set and
/// non-empty) or `<home>/.witchgrid/sabrewing/current`.
pub fn resolve_server_path(home: &str) -> Option<PathBuf> {
    let env_dir = std::env::var("WITCHGRID_SABREWING_DIR").ok();
    resolve_server_path_with_env(home, env_dir.as_deref())
}

pub fn resolve_server_path_with_env(home: &str, env_dir: Option<&str>) -> Option<PathBuf> {
    const CANDIDATES: &[&str] = &["openai_server.py", "c/openai_server.py"];
    if let Some(dir) = env_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let base = Path::new(dir);
        for rel in CANDIDATES {
            let candidate = base.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        return None;
    }
    let current = Path::new(home).join(".witchgrid/sabrewing/current");
    for rel in CANDIDATES {
        let candidate = current.join(rel);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// List compiled Sabrewing C engine binaries present alongside `openai_server.py`.
pub fn installed_engines(server_path: &Path) -> Vec<String> {
    let Some(dir) = server_path.parent() else {
        return Vec::new();
    };
    KNOWN_ENGINES
        .iter()
        .filter(|name| {
            fs::metadata(dir.join(name))
                .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
        })
        .map(|name| (*name).to_owned())
        .collect()
}

fn cfg_int(cfg: &Value, tc: Option<&Value>, key: &str) -> Option<i64> {
    tc.and_then(|obj| obj.get(key))
        .and_then(Value::as_i64)
        .or_else(|| cfg.get(key).and_then(Value::as_i64))
}

/// Parse one Sabrewing model directory into a catalog [`Entry`].
///
/// Returns `None` if `dir` is not a recognized Sabrewing model directory (no
/// `config.json`, unrecognized `model_type`, or no `.safetensors` files).
pub fn entry(dir: &Path) -> Option<Entry> {
    let cfg_path = dir.join("config.json");
    let cfg_bytes = fs::read(&cfg_path).ok()?;
    let cfg: Value = serde_json::from_slice(&cfg_bytes).ok()?;
    let (arch, _) = detect_arch_from_config(&cfg)?;

    let mut gpu_bytes: u64 = 0;
    let mut safetensors_count: usize = 0;
    for item in fs::read_dir(dir).ok()?.flatten() {
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if !name.ends_with(".safetensors") {
            continue;
        }
        let Ok(meta) = fs::metadata(item.path()) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        safetensors_count += 1;
        if !is_ple_file(&name) {
            gpu_bytes = gpu_bytes.saturating_add(meta.len());
        }
    }
    if safetensors_count == 0 {
        return None;
    }

    let path_str = dir.to_string_lossy().into_owned();
    let base_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&path_str);
    let alias = base_name.to_ascii_lowercase();
    let tc = cfg.get("text_config").filter(|v| v.is_object());

    let n_layers = cfg_int(&cfg, tc, "num_hidden_layers");
    let n_heads = cfg_int(&cfg, tc, "num_attention_heads");
    let n_kv_heads = cfg_int(&cfg, tc, "num_key_value_heads").or(n_heads);
    let embedding_length = cfg_int(&cfg, tc, "hidden_size");
    let claimed_context = cfg_int(&cfg, tc, "max_position_embeddings")
        .or_else(|| cfg_int(&cfg, tc, "model_max_length"))
        .unwrap_or(0);
    let general_name = cfg
        .get("architectures")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| base_name.to_owned());

    Some(Entry {
        alias,
        path: path_str,
        size_mb: (gpu_bytes / 1_048_576) as i64,
        architecture: Value::String(format!("sabrewing:{arch}")),
        n_layers: n_layers.map_or(Value::Null, Value::from),
        n_heads: n_heads.map_or(Value::Null, Value::from),
        n_kv_heads: n_kv_heads.map_or(Value::Null, Value::from),
        embedding_length: embedding_length.map_or(Value::Null, Value::from),
        claimed_context: Value::from(claimed_context),
        general_name: Value::String(general_name),
        source_url: Value::Null,
    })
}

/// Walk `root` (up to [`MAX_WALK_DEPTH`] levels deep, following directory
/// symlinks with cycle detection and skipping hidden entries) and collect
/// candidate Sabrewing model directories.
pub fn walk(root: &str, out: &mut Vec<PathBuf>) {
    let root_path = Path::new(root);
    if !root_path.is_dir() {
        return;
    }
    let mut visited = HashSet::new();
    walk_rec(root_path, 0, &mut visited, out);
}

fn walk_rec(dir: &Path, depth: usize, visited: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    if let Ok(canon) = fs::canonicalize(dir)
        && !visited.insert(canon)
    {
        return;
    }
    if dir.join("config.json").is_file() && detect_arch_from_dir(dir).is_some() {
        out.push(dir.to_path_buf());
        return;
    }
    if depth == MAX_WALK_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            if s.starts_with('.') {
                return None;
            }
            let p = e.path();
            p.is_dir().then_some(p)
        })
        .collect();
    subdirs.sort();
    for sub in subdirs {
        walk_rec(&sub, depth + 1, visited, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wg-sabrewing-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detect_arch_matches_sabrewing_families() {
        assert_eq!(
            detect_arch_from_config(&json!({"model_type": "qwen4_moe"})),
            Some(("qwen4", "qwen4"))
        );
        assert_eq!(
            detect_arch_from_config(&json!({
                "model_type": "inkling2_loop",
                "text_config": {"model_type": "inkling2_loop_text"}
            })),
            Some(("inkling2", "inkling2"))
        );
        assert_eq!(
            detect_arch_from_config(&json!({"model_type": "laguna"})),
            Some(("laguna", "laguna"))
        );
        assert_eq!(
            detect_arch_from_config(&json!({"model_type": "qwen3_5_moe"})),
            Some(("qwen35", "qwen35"))
        );
        assert_eq!(
            detect_arch_from_config(&json!({"model_type": "glm5_next"})),
            Some(("glm53", "glm53"))
        );
        assert_eq!(
            detect_arch_from_config(&json!({"model_type": "glm4_moe"})),
            Some(("glm", "colibri"))
        );
        assert_eq!(
            detect_arch_from_config(&json!({"model_type": "llama"})),
            None
        );
    }

    #[test]
    fn entry_excludes_host_mmap_ple_files_from_vram_size() {
        let root = temp("ple");
        let model = root.join("Kintsugi2_Qwen4_I4");
        fs::create_dir_all(&model).unwrap();
        fs::write(
            model.join("config.json"),
            serde_json::to_vec(&json!({
                "architectures": ["Qwen4MoeForConditionalGeneration"],
                "model_type": "qwen4_moe",
                "text_config": {
                    "hidden_size": 2048,
                    "num_hidden_layers": 40,
                    "num_attention_heads": 16,
                    "num_key_value_heads": 2,
                    "max_position_embeddings": 262144
                }
            }))
            .unwrap(),
        )
        .unwrap();
        // 3 MiB GPU weights + 10 MiB host-RAM PLE table.
        fs::write(
            model.join("out-layer-000.safetensors"),
            vec![0u8; 2 * 1024 * 1024],
        )
        .unwrap();
        fs::write(model.join("out-top.safetensors"), vec![0u8; 1024 * 1024]).unwrap();
        fs::write(
            model.join("out-ple-L001.safetensors"),
            vec![0u8; 10 * 1024 * 1024],
        )
        .unwrap();

        let got = entry(&model).expect("recognized sabrewing model");
        assert_eq!(got.alias, "kintsugi2_qwen4_i4");
        assert_eq!(got.size_mb, 3);
        assert_eq!(got.architecture, json!("sabrewing:qwen4"));
        assert_eq!(got.n_layers, json!(40));
        assert_eq!(got.n_heads, json!(16));
        assert_eq!(got.n_kv_heads, json!(2));
        assert_eq!(got.embedding_length, json!(2048));
        assert_eq!(got.claimed_context, json!(262144));
        assert_eq!(got.general_name, json!("Qwen4MoeForConditionalGeneration"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_server_path_prefers_env_then_current_layout() {
        let root = temp("resolve");
        let home = root.join("home");
        let cur = home.join(".witchgrid/sabrewing/current/c");
        fs::create_dir_all(&cur).unwrap();
        fs::write(cur.join("openai_server.py"), "#!/usr/bin/env python3\n").unwrap();

        let env_dir = root.join("dev");
        fs::create_dir_all(&env_dir).unwrap();
        fs::write(env_dir.join("openai_server.py"), "#!/usr/bin/env python3\n").unwrap();
        let qwen4 = env_dir.join("qwen4");
        fs::write(&qwen4, b"").unwrap();
        fs::set_permissions(&qwen4, fs::Permissions::from_mode(0o755)).unwrap();

        let from_env =
            resolve_server_path_with_env(home.to_str().unwrap(), env_dir.to_str()).unwrap();
        assert_eq!(from_env, env_dir.join("openai_server.py"));
        assert_eq!(installed_engines(&from_env), vec!["qwen4"]);

        let from_home = resolve_server_path_with_env(home.to_str().unwrap(), None).unwrap();
        assert_eq!(from_home, cur.join("openai_server.py"));

        let _ = fs::remove_dir_all(&root);
    }
}
