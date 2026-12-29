//! `agent/fingerprint.hml` as the v0.9.7 CP uses it: `canonical_json` and
//! `profile_fingerprint` over ordered profile values.
//!
//! A fingerprint hashes exactly the profile fields that shape the spawned
//! process, canonically (object keys sorted), so equal fingerprints mean
//! the same process. The agent stamps each `/services` row with it; the
//! CP compares it with the current or patched profile.

use sha2::{Digest, Sha256};

use crate::hjson::{HValue, concat_float};

/// Profile fields that change the spawned process.
const FP_FIELDS: [&str; 11] = [
    "arch",
    "binary",
    "intent",
    "extra_flags",
    "model_alias",
    "default_model",
    "lora",
    "share_group",
    "local_service",
    "context",
    "kv_type",
];

/// `canonical_json(v)`: deterministic JSON, object keys sorted at every
/// level. Scalars are spelled as the release's `stringify` of a lone
/// scalar does (floats as `%.15g`, `.0` added to integral values). A key
/// that occurs twice is emitted twice, each time with the first value
/// (the release sorts `keys()`, repeats included, then looks each up).
pub fn canonical_json(value: &HValue) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &HValue, out: &mut String) {
    match value {
        HValue::Obj(fields) => {
            let mut keys: Vec<&String> = fields.iter().map(|(k, _)| k).collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&HValue::Str((*key).clone()).stringify());
                out.push(':');
                write_canonical(value.get(key).unwrap_or(&HValue::Null), out);
            }
            out.push('}');
        }
        HValue::Arr(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        HValue::Float(f) => out.push_str(&concat_float(*f)),
        other => out.push_str(&other.stringify()),
    }
}

/// `profile_fingerprint(prof)`: 16 hex characters of SHA-256 over the
/// process-shaping fields. Absent and null fields are alike; an empty
/// `extra_flags` list or `intent` object equals a missing one.
pub fn profile_fingerprint(profile: &HValue) -> String {
    if *profile == HValue::Null {
        return String::new();
    }
    let mut sub = Vec::new();
    for field in FP_FIELDS {
        let Some(value) = profile.field(field) else {
            continue;
        };
        match value {
            HValue::Arr(items) if field == "extra_flags" && items.is_empty() => continue,
            HValue::Obj(fields) if field == "intent" && fields.is_empty() => continue,
            _ => {}
        }
        sub.push((field.to_owned(), value.clone()));
    }
    let digest = Sha256::digest(canonical_json(&HValue::Obj(sub)));
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// `drop_nulls(v)`: the value without null-valued object members, at every
/// level (`"pin": null` and no pin are the same profile).
pub fn drop_nulls(value: &HValue) -> HValue {
    match value {
        HValue::Obj(fields) => HValue::Obj(
            fields
                .iter()
                .filter(|(_, v)| *v != HValue::Null)
                .map(|(k, v)| (k.clone(), drop_nulls(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hjson::parse_str;

    #[test]
    fn canonical_form_sorts_keys_and_spells_scalars_like_the_release() {
        let v = parse_str(r#"{"b":[1,2.0,1e20,"x"],"a":{"z":null,"y":true},"c":0.5}"#).unwrap();
        assert_eq!(
            canonical_json(&v),
            r#"{"a":{"y":true,"z":null},"b":[1,2.0,1e+20,"x"],"c":0.5}"#
        );
        let dup = parse_str(r#"{"k":1,"a":2,"k":3}"#).unwrap();
        assert_eq!(canonical_json(&dup), r#"{"a":2,"k":1,"k":1}"#);
    }

    #[test]
    fn fingerprint_ignores_bookkeeping_and_empty_fields() {
        let base =
            parse_str(r#"{"binary":"llama-server","intent":{"context":4096},"model_alias":"m"}"#)
                .unwrap();
        let fp = profile_fingerprint(&base);
        assert_eq!(fp.len(), 16);
        let noisy = parse_str(
            r#"{"pin":{"node_id":"n"},"model_alias":"m","intent":{"context":4096},
                "binary":"llama-server","extra_flags":[],"vram_mb":5,"__name":"x",
                "description":"d","lora":null}"#,
        )
        .unwrap();
        assert_eq!(profile_fingerprint(&noisy), fp);
        let changed =
            parse_str(r#"{"binary":"llama-server","intent":{"context":2048},"model_alias":"m"}"#)
                .unwrap();
        assert_ne!(profile_fingerprint(&changed), fp);
        assert_eq!(
            profile_fingerprint(&parse_str(r#"{"intent":{}}"#).unwrap()),
            profile_fingerprint(&parse_str("{}").unwrap())
        );
        // sha256("{}")[:16], as the release computes for an empty profile.
        assert_eq!(
            profile_fingerprint(&parse_str("{}").unwrap()),
            "44136fa355b3678a"
        );
        assert_eq!(profile_fingerprint(&HValue::Null), "");

        // idle_timeout_secs is a scheduling policy, not process-shaping; arch IS.
        let sw_base = parse_str(
            r#"{"binary":"sabrewing","model_alias":"kintsugi2_qwen4_i4","intent":{"context":32768}}"#,
        )
        .unwrap();
        let sw_idle = parse_str(
            r#"{"binary":"sabrewing","model_alias":"kintsugi2_qwen4_i4","intent":{"context":32768},"idle_timeout_secs":300}"#,
        )
        .unwrap();
        let sw_arch = parse_str(
            r#"{"binary":"sabrewing","arch":"qwen4","model_alias":"kintsugi2_qwen4_i4","intent":{"context":32768}}"#,
        )
        .unwrap();
        assert_eq!(profile_fingerprint(&sw_base), profile_fingerprint(&sw_idle));
        assert_ne!(profile_fingerprint(&sw_base), profile_fingerprint(&sw_arch));
    }

    #[test]
    fn drop_nulls_recurses_into_objects() {
        let v = parse_str(r#"{"a":null,"b":{"c":null,"d":1},"e":[null]}"#).unwrap();
        assert_eq!(drop_nulls(&v).stringify(), r#"{"b":{"d":1},"e":[null]}"#);
    }
}
