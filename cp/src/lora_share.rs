//! The pure shared-LoRA rules the v0.9.7 CP imports from
//! `agent/lora_share.hml`: `is_sharing_profile`, `valid_group_name`,
//! `profile_adapters` (with the adapter half of `split_extra_flags`),
//! `member_slots`, `member_ctx_per_slot` and `sharing_profile_error`.
//!
//! Adapted from `rust-agent/src/lora_share.rs`, but over `serde_json`
//! values with the release's error texts and without the agent's
//! Rust-only refusal of non-array `extra_flags` (the CP validates that
//! field before it gets here).

use serde_json::Value;

use crate::hval::{self, HResult, Internal, concat, opt};

/// `is_sharing_profile`. Non-object profiles throw on `?.` access.
pub fn is_sharing_profile(profile: &Value) -> HResult<bool> {
    if profile.is_null() {
        return Ok(false);
    }
    if let Some(binary) = opt(profile, "binary")?
        && binary.as_str() != Some("llama-server")
    {
        return Ok(false);
    }
    let Some(group) = opt(profile, "share_group")? else {
        return Ok(false);
    };
    Ok(!concat(group).is_empty())
}

/// `valid_group_name`: `[a-z0-9._-]{1,63}`.
pub fn valid_group_name(group: Option<&Value>) -> bool {
    let Some(Value::String(group)) = group else {
        return false;
    };
    let count = group.chars().count();
    count > 0
        && count <= 63
        && group
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

fn check_adapter_path(path: Option<&Value>) -> Result<String, String> {
    let Some(Value::String(text)) = path.filter(|p| p.as_str() != Some("")) else {
        return Err("lora: adapter path must be a non-empty string".to_owned());
    };
    if text.contains([',', ':']) {
        return Err(format!(
            "lora: adapter path '{text}' contains ',' or ':' which llama-server \
             can't parse in --lora/--lora-scaled; rename or symlink it"
        ));
    }
    Ok(text.clone())
}

fn add_adapter(
    out: &mut Vec<String>,
    path: Option<&Value>,
    scale: Option<&Value>,
) -> Result<(), String> {
    let path = check_adapter_path(path)?;
    if let Some(scale) = scale {
        crate::gguf::to_f64(scale).map_err(|Internal(e)| e)?;
    }
    if out.contains(&path) {
        return Err(format!(
            "lora: adapter '{path}' listed twice for one profile"
        ));
    }
    out.push(path);
    Ok(())
}

/// Hemlock `string.trim()`.
fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b')
}

const VALUE_FLAGS_DROPPED: [&str; 8] = [
    "--lora",
    "--lora-scaled",
    "-a",
    "--alias",
    "--cache-ram",
    "-cram",
    "--host",
    "--port",
];
const BARE_FLAGS_DROPPED: [&str; 1] = ["--lora-init-without-apply"];
const VALUE_FLAGS_REFUSED: [&str; 6] = ["-c", "--ctx-size", "-np", "--parallel", "-m", "--model"];

/// The adapters `split_extra_flags` reads out of `extra_flags`.
fn flag_adapters(flags: Option<&Value>) -> Result<Vec<String>, String> {
    let flags: Vec<String> = match flags {
        None => return Ok(Vec::new()),
        Some(Value::Array(items)) => items.iter().map(concat).collect(),
        Some(_) => return Err("extra_flags must be an array".to_owned()),
    };
    let mut adapters = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if VALUE_FLAGS_REFUSED.contains(&flag) {
            return Err(format!(
                "sharing profile sets {flag} in extra_flags; give context and parallel_slots as \
                 intent (the agent sizes the shared server from them) and the model via \
                 model_alias/default_model"
            ));
        }
        if BARE_FLAGS_DROPPED.contains(&flag) {
            i += 1;
            continue;
        }
        if VALUE_FLAGS_DROPPED.contains(&flag) {
            let Some(value) = flags.get(i + 1) else {
                return Err(format!("extra_flags: {flag} needs a value"));
            };
            if flag == "--lora" {
                for path in value.split(',') {
                    let path = trim(path);
                    if !path.is_empty() {
                        add_adapter(&mut adapters, Some(&Value::from(path)), None)?;
                    }
                }
            } else if flag == "--lora-scaled" {
                for item in value.split(',') {
                    let item = trim(item);
                    if item.is_empty() {
                        continue;
                    }
                    let parts: Vec<&str> = item.split(':').collect();
                    if parts.len() != 2 {
                        return Err(format!(
                            "extra_flags: --lora-scaled expects FNAME:SCALE, got '{item}'"
                        ));
                    }
                    let scale = Value::from(parts[1]);
                    add_adapter(&mut adapters, Some(&Value::from(parts[0])), Some(&scale))?;
                }
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    Ok(adapters)
}

/// `profile_adapters`: adapter paths from `lora`, then from extra flags.
pub fn profile_adapters(profile: &Value) -> Result<Vec<String>, String> {
    let access = |v: &Value, k: &str| opt(v, k).map(|o| o.cloned()).map_err(|Internal(e)| e);
    let mut out = Vec::new();
    match access(profile, "lora")? {
        None => {}
        Some(path @ Value::String(_)) => add_adapter(&mut out, Some(&path), None)?,
        Some(Value::Array(entries)) => {
            for entry in &entries {
                match entry {
                    Value::String(_) => add_adapter(&mut out, Some(entry), None)?,
                    Value::Object(_) => add_adapter(
                        &mut out,
                        access(entry, "path")?.as_ref(),
                        access(entry, "scale")?.as_ref(),
                    )?,
                    _ => return Err("lora: entries must be paths or { path, scale }".to_owned()),
                }
            }
        }
        Some(_) => {
            return Err(
                "lora: must be a path, a list of paths, or a list of { path, scale }".to_owned(),
            );
        }
    }
    for path in flag_adapters(access(profile, "extra_flags")?.as_ref())? {
        add_adapter(&mut out, Some(&Value::String(path)), None)?;
    }
    Ok(out)
}

fn intent_field(profile: &Value, key: &str) -> HResult<Option<Value>> {
    let intent = opt(profile, "intent")?;
    Ok(match intent {
        Some(intent) => opt(intent, key)?.cloned(),
        None => None,
    })
}

/// `member_slots`.
pub fn member_slots(profile: &Value) -> HResult<i64> {
    let Some(slots) = intent_field(profile, "parallel_slots")? else {
        return Err(Internal(
            "sharing profile needs intent.parallel_slots".into(),
        ));
    };
    let n = hval::to_i64(&slots)?;
    if n < 1 {
        return Err(Internal("intent.parallel_slots must be >= 1".into()));
    }
    Ok(n)
}

/// `member_ctx_per_slot`: ceil(context / slots), via float division.
pub fn member_ctx_per_slot(profile: &Value) -> HResult<i64> {
    let Some(context) = intent_field(profile, "context")? else {
        return Err(Internal("sharing profile needs intent.context".into()));
    };
    let context = hval::to_i64(&context)?;
    let slots = member_slots(profile)?;
    Ok(((context + slots - 1) as f64 / slots as f64).trunc() as i64)
}

/// `sharing_profile_error`.
pub fn sharing_profile_error(profile: &Value) -> HResult<Option<String>> {
    if !is_sharing_profile(profile)? {
        return Ok(None);
    }
    if !valid_group_name(opt(profile, "share_group")?) {
        return Ok(Some("share_group must match [a-z0-9._-]{1,63}".to_owned()));
    }
    if let Err(Internal(e)) = member_ctx_per_slot(profile) {
        return Ok(Some(e));
    }
    Ok(profile_adapters(profile).err())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sharing_rules_match_release_texts() {
        let ok = json!({"share_group": "g", "intent": {"context": 8191, "parallel_slots": 2},
                        "lora": ["/a.gguf", {"path": "/b.gguf", "scale": 0.5}],
                        "extra_flags": ["--lora-scaled", "/c.gguf:0.25", "-a", "x"]});
        assert!(is_sharing_profile(&ok).unwrap());
        assert_eq!(member_ctx_per_slot(&ok).unwrap(), 4096);
        assert_eq!(
            profile_adapters(&ok).unwrap(),
            ["/a.gguf", "/b.gguf", "/c.gguf"]
        );
        assert_eq!(sharing_profile_error(&ok).unwrap(), None);
        assert!(!is_sharing_profile(&json!({"binary": "sd-server", "share_group": "g"})).unwrap());
        assert!(!is_sharing_profile(&json!({"share_group": ""})).unwrap());
        assert_eq!(
            sharing_profile_error(&json!({"share_group": "G"}))
                .unwrap()
                .unwrap(),
            "share_group must match [a-z0-9._-]{1,63}"
        );
        assert_eq!(
            sharing_profile_error(&json!({"share_group": "g", "intent": {"context": 1}}))
                .unwrap()
                .unwrap(),
            "sharing profile needs intent.parallel_slots"
        );
        let dup = json!({"share_group": "g", "intent": {"context": 1, "parallel_slots": 1},
                         "lora": "/a", "extra_flags": ["--lora", "/a"]});
        assert_eq!(
            sharing_profile_error(&dup).unwrap().unwrap(),
            "lora: adapter '/a' listed twice for one profile"
        );
        let refused = json!({"share_group": "g", "intent": {"context": 1, "parallel_slots": 1},
                             "extra_flags": ["-c", "5"]});
        assert!(
            sharing_profile_error(&refused)
                .unwrap()
                .unwrap()
                .starts_with("sharing profile sets -c")
        );
    }
}
