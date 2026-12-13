use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Number, Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::{self, Write};

pub struct Profile {
    pub value: Value,
    pub stored: String,
}

impl<'de> Deserialize<'de> for Profile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        let mut stored = String::new();
        let value = parse_value(&raw, Some(&mut stored), 0).map_err(D::Error::custom)?;
        Ok(Self { value, stored })
    }
}

pub fn read_stored(json: &str) -> serde_json::Result<Value> {
    parse_value(serde_json::from_str(json)?, None, 0)
}

// RawValue keeps the signed integer token intact and lets serde_json handle JSON
// syntax and string decoding. Only the profile subtree needs these semantics.
struct ObjectEntries;

impl<'de> Visitor<'de> for ObjectEntries {
    type Value = Vec<(String, &'de RawValue)>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = map.next_entry()? {
            entries.push(entry);
        }
        Ok(entries)
    }
}

fn parse_value(
    raw: &RawValue,
    mut stored: Option<&mut String>,
    depth: usize,
) -> serde_json::Result<Value> {
    let json = raw.get();
    // Each RawValue is deserialized separately, so enforce a depth limit across
    // those calls as well as the JSON extractor's normal request size limit.
    if depth >= 127 && json.starts_with(['{', '[']) {
        return Err(serde_json::Error::custom("profile nesting limit exceeded"));
    }
    match json.as_bytes()[0] {
        b'{' => {
            let entries =
                serde_json::Deserializer::from_str(json).deserialize_map(ObjectEntries)?;
            let mut object = Map::new();
            if let Some(out) = stored {
                out.push('{');
                // Preserve wire order with the existing last-wins behavior for duplicates.
                let last: HashMap<_, _> = entries
                    .iter()
                    .enumerate()
                    .map(|(index, (key, _))| (key.as_str(), index))
                    .collect();
                for (index, (key, raw)) in entries.iter().enumerate() {
                    if last[key.as_str()] != index {
                        // Validate discarded values too.
                        parse_value(raw, None, depth + 1)?;
                        continue;
                    }
                    if !object.is_empty() {
                        out.push(',');
                    }
                    write!(out, "{}:", Value::String(key.clone())).unwrap();
                    object.insert(key.clone(), parse_value(raw, Some(out), depth + 1)?);
                }
                out.push('}');
            } else {
                for (key, raw) in entries {
                    object.insert(key, parse_value(raw, None, depth + 1)?);
                }
            }
            Ok(Value::Object(object))
        }
        b'[' => {
            let entries: Vec<&RawValue> = serde_json::from_str(json)?;
            let mut values = Vec::with_capacity(entries.len());
            if let Some(out) = &mut stored {
                out.push('[');
            }
            for raw in entries {
                if !values.is_empty()
                    && let Some(out) = &mut stored
                {
                    out.push(',');
                }
                values.push(parse_value(raw, stored.as_deref_mut(), depth + 1)?);
            }
            if let Some(out) = stored {
                out.push(']');
            }
            Ok(Value::Array(values))
        }
        _ => {
            let value = if json.starts_with(|c: char| c == '-' || c.is_ascii_digit()) {
                let number = match json.parse::<i64>() {
                    Ok(integer) => Number::from(integer),
                    Err(_) => json
                        .parse::<f64>()
                        .ok()
                        .and_then(Number::from_f64)
                        .ok_or_else(|| serde_json::Error::custom("profile number out of range"))?,
                };
                Value::Number(number)
            } else {
                serde_json::from_str(json)?
            };
            if let Some(out) = stored {
                if let Some(float) = value
                    .as_number()
                    .filter(|n| n.is_f64())
                    .and_then(Number::as_f64)
                {
                    out.push_str(&storage_float(float));
                } else {
                    write!(out, "{value}").unwrap();
                }
            }
            Ok(value)
        }
    }
}

// Match C %g using Rust's rounded scientific digits, then select notation
// using the rounded exponent. Rust formatting and parsing are locale independent.
fn general_float(value: f64, precision: usize) -> String {
    let scientific = format!("{:.*e}", precision - 1, value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    let digits = mantissa
        .trim_end_matches('0')
        .trim_end_matches('.')
        .replace('.', "");
    let mut out = String::new();
    if value.is_sign_negative() {
        out.push('-');
    }
    if exponent < -4 || exponent >= precision as i32 {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        write!(out, "e{exponent:+03}").unwrap();
    } else if exponent < 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-exponent - 1) as usize));
        out.push_str(&digits);
    } else {
        let whole = (exponent + 1) as usize;
        if whole >= digits.len() {
            out.push_str(&digits);
            out.extend(std::iter::repeat_n('0', whole - digits.len()));
        } else {
            out.push_str(&digits[..whole]);
            out.push('.');
            out.push_str(&digits[whole..]);
        }
    }
    out
}

fn storage_float(value: f64) -> String {
    for precision in [15, 16] {
        let text = general_float(value, precision);
        if text.parse::<f64>() == Ok(value) {
            return text;
        }
    }
    general_float(value, 17)
}

fn canonical_value(value: &Value, out: &mut String) {
    match value {
        Value::Object(object) => {
            out.push('{');
            let mut entries: Vec<_> = object.iter().collect();
            entries.sort_unstable_by_key(|(key, _)| *key);
            for (index, (key, value)) in entries.into_iter().enumerate() {
                if index != 0 {
                    out.push(',');
                }
                write!(out, "{}:", Value::String(key.clone())).unwrap();
                canonical_value(value, out);
            }
            out.push('}');
        }
        Value::Array(values) => {
            out.push('[');
            for (index, value) in values.iter().enumerate() {
                if index != 0 {
                    out.push(',');
                }
                canonical_value(value, out);
            }
            out.push(']');
        }
        Value::Number(number) if number.is_f64() => {
            let float = number.as_f64().unwrap();
            let text = general_float(float, 15);
            out.push_str(&text);
            if float.fract() == 0.0 && !text.contains(['.', 'e']) {
                out.push_str(".0");
            }
        }
        _ => write!(out, "{value}").unwrap(),
    }
}

fn canonical_profile(profile: &Value) -> String {
    let fields = [
        "binary",
        "context",
        "default_model",
        "extra_flags",
        "intent",
        "kv_type",
        "local_service",
        "lora",
        "model_alias",
        "share_group",
    ];
    let mut out = String::from("{");
    for key in fields {
        let Some(value) = profile.get(key) else {
            continue;
        };
        if value.is_null()
            || (key == "intent" && value.as_object().is_some_and(|m| m.is_empty()))
            || (key == "extra_flags" && value.as_array().is_some_and(|v| v.is_empty()))
        {
            continue;
        }
        if out.len() > 1 {
            out.push(',');
        }
        write!(out, "\"{key}\":").unwrap();
        canonical_value(value, &mut out);
    }
    out.push('}');
    out
}

pub fn fingerprint(profile: &Value) -> String {
    let hash = Sha256::digest(canonical_profile(profile));
    hash[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Envelope {
        profile: Profile,
    }

    #[derive(Deserialize)]
    struct Case {
        name: String,
        profile_json: String,
        canonical_input: String,
        input_profile_fp: String,
        stored_profile_json: String,
        canonical_persisted: String,
        expected_profile_fp: String,
    }

    #[test]
    fn pinned_fingerprint_corpus() {
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../tests/fingerprint_corpus.json")).unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let body = format!(r#"{{"profile":{}}}"#, case.profile_json);
            let axum::Json(Envelope { profile: input }) =
                axum::Json::from_bytes(body.as_bytes()).unwrap();
            assert_eq!(
                canonical_profile(&input.value),
                case.canonical_input,
                "{}",
                case.name
            );
            assert_eq!(
                fingerprint(&input.value),
                case.input_profile_fp,
                "{}",
                case.name
            );
            assert_eq!(input.stored, case.stored_profile_json, "{}", case.name);
            for stored in [&input.stored, &case.stored_profile_json] {
                let reloaded = read_stored(stored).unwrap();
                assert_eq!(
                    canonical_profile(&reloaded),
                    case.canonical_persisted,
                    "{}",
                    case.name
                );
                assert_eq!(
                    fingerprint(&reloaded),
                    case.expected_profile_fp,
                    "{}",
                    case.name
                );
            }
        }
    }
}
