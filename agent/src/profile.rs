use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Number, Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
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

pub fn read_stored_operational(json: &str) -> serde_json::Result<Value> {
    let raw = serde_json::from_str(json)?;
    let mut profile = parse_value(raw, None, 0)?;
    let entries = legacy_entries(raw.get())?;
    // The engine and service identify the live workload. The pin is used
    // only when reconciling a verified-gone workload.
    for key in ["binary", "local_service", "pin"] {
        if let Some(value) = legacy_field(&entries, key) {
            profile[key] = if key == "pin" {
                parse_with_keys(value, None, 1, ObjectKeys::LegacyPin)?.0
            } else {
                parse_value(value, None, 1)?
            };
        }
    }
    Ok(profile)
}

pub fn recovery_profile(json: &str) -> serde_json::Result<(String, bool)> {
    let raw: &RawValue = serde_json::from_str(json)?;
    let mut stored = String::new();
    let (_, prune_previous) = store_object(
        object_entries(raw.get())?,
        &mut stored,
        0,
        ObjectKeys::RecoveryProfile,
    )?;
    Ok((stored, prune_previous))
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

fn object_entries(json: &str) -> serde_json::Result<Vec<(String, &RawValue)>> {
    serde_json::Deserializer::from_str(json).deserialize_map(ObjectEntries)
}

fn check_depth(json: &str, depth: usize) -> serde_json::Result<()> {
    // Each RawValue is deserialized separately, so enforce a depth limit across
    // those calls as well as the JSON extractor's normal request size limit.
    if depth >= 127 && json.starts_with(['{', '[']) {
        return Err(serde_json::Error::custom("profile nesting limit exceeded"));
    }
    Ok(())
}

pub fn validate_json(raw: &RawValue) -> serde_json::Result<()> {
    fn validate(raw: &RawValue, depth: usize) -> serde_json::Result<()> {
        let json = raw.get();
        check_depth(json, depth)?;
        match json.as_bytes()[0] {
            b'{' => {
                let entries = object_entries(json)?;
                let mut keys = HashSet::with_capacity(entries.len());
                for (key, value) in entries {
                    if key.contains('\0') {
                        return Err(serde_json::Error::custom("NUL in JSON object key"));
                    }
                    if !keys.insert(key) {
                        return Err(serde_json::Error::custom("duplicate JSON object key"));
                    }
                    validate(value, depth + 1)?;
                }
            }
            b'[' => {
                for value in serde_json::from_str::<Vec<&RawValue>>(json)? {
                    validate(value, depth + 1)?;
                }
            }
            _ => {
                parse_scalar(json)?;
            }
        }
        Ok(())
    }
    validate(raw, 0)
}

fn parse_scalar(json: &str) -> serde_json::Result<Value> {
    if json.starts_with(|c: char| c == '-' || c.is_ascii_digit()) {
        let number = match json.parse::<i64>() {
            Ok(integer) => Number::from(integer),
            Err(_) => json
                .parse::<f64>()
                .ok()
                .and_then(Number::from_f64)
                .ok_or_else(|| serde_json::Error::custom("profile number out of range"))?,
        };
        Ok(Value::Number(number))
    } else {
        serde_json::from_str(json)
    }
}

#[derive(Clone, Copy)]
enum ObjectKeys {
    Ordinary,
    RecoveryProfile,
    LegacyPin,
}

fn store_object(
    entries: Vec<(String, &RawValue)>,
    out: &mut String,
    depth: usize,
    keys: ObjectKeys,
) -> serde_json::Result<(Value, bool)> {
    let mut object = Map::new();
    let mut prune_previous = false;
    let last: HashMap<_, _> = entries
        .iter()
        .enumerate()
        .map(|(index, (key, _))| (key.as_str(), index))
        .collect();
    out.push('{');
    for (index, (key, raw)) in entries.iter().enumerate() {
        let prefix = key_prefix(key);
        let duplicate = last[key.as_str()] != index;
        // Keep each original member value in order, under Hemlock's
        // NUL-truncated key, for legacy operational fields and the pin subtree.
        let preserve = match keys {
            ObjectKeys::Ordinary => false,
            ObjectKeys::RecoveryProfile => matches!(prefix, "binary" | "local_service" | "pin"),
            ObjectKeys::LegacyPin => true,
        };
        let stored_key = if preserve {
            prune_previous |= prefix != key || duplicate;
            prefix
        } else if duplicate {
            parse_value(raw, None, depth + 1)?;
            continue;
        } else {
            key
        };
        if !object.is_empty() {
            out.push(',');
        }
        write!(out, "{}:", Value::String(stored_key.to_owned())).unwrap();
        let child_keys = match keys {
            ObjectKeys::RecoveryProfile if prefix == "pin" => ObjectKeys::LegacyPin,
            ObjectKeys::LegacyPin => ObjectKeys::LegacyPin,
            _ => ObjectKeys::Ordinary,
        };
        let (value, collision) = parse_with_keys(raw, Some(out), depth + 1, child_keys)?;
        prune_previous |= collision;
        object.insert(key.clone(), value);
    }
    out.push('}');
    Ok((Value::Object(object), prune_previous))
}

fn parse_value(
    raw: &RawValue,
    stored: Option<&mut String>,
    depth: usize,
) -> serde_json::Result<Value> {
    parse_with_keys(raw, stored, depth, ObjectKeys::Ordinary).map(|(value, _)| value)
}

fn parse_with_keys(
    raw: &RawValue,
    mut stored: Option<&mut String>,
    depth: usize,
    keys: ObjectKeys,
) -> serde_json::Result<(Value, bool)> {
    let json = raw.get();
    check_depth(json, depth)?;
    match json.as_bytes()[0] {
        b'{' => {
            let entries = object_entries(json)?;
            if let Some(out) = stored {
                return store_object(entries, out, depth, keys);
            }
            let mut object = Map::new();
            for (key, raw) in entries {
                let (value, _) = parse_with_keys(raw, None, depth + 1, keys)?;
                if matches!(keys, ObjectKeys::LegacyPin) {
                    object.entry(key_prefix(&key).to_owned()).or_insert(value);
                } else {
                    object.insert(key, value);
                }
            }
            Ok((Value::Object(object), false))
        }
        b'[' => {
            let entries: Vec<&RawValue> = serde_json::from_str(json)?;
            let mut values = Vec::with_capacity(entries.len());
            let mut collision = false;
            if let Some(out) = &mut stored {
                out.push('[');
            }
            for raw in entries {
                if !values.is_empty()
                    && let Some(out) = &mut stored
                {
                    out.push(',');
                }
                let (value, nested_collision) =
                    parse_with_keys(raw, stored.as_deref_mut(), depth + 1, keys)?;
                values.push(value);
                collision |= nested_collision;
            }
            if let Some(out) = stored {
                out.push(']');
            }
            Ok((Value::Array(values), collision))
        }
        _ => {
            let value = parse_scalar(json)?;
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
            Ok((value, false))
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

pub(crate) fn storage_float(value: f64) -> String {
    for precision in [15, 16] {
        let text = general_float(value, precision);
        if text.parse::<f64>() == Ok(value) {
            return text;
        }
    }
    general_float(value, 17)
}

/// Hemlock `"" + f64`: `%.15g`, with `.0` appended to integral spellings.
pub(crate) fn concat_float(value: f64) -> String {
    if !value.is_finite() {
        return if value.is_nan() {
            "nan".to_owned()
        } else if value > 0.0 {
            "inf".to_owned()
        } else {
            "-inf".to_owned()
        };
    }
    let mut text = general_float(value, 15);
    if !text.contains(['.', 'e']) {
        text.push_str(".0");
    }
    text
}

/// Hemlock `stringify(parse(json))` of one JSON value, members in order.
pub(crate) fn hemlock_json(raw: &RawValue) -> serde_json::Result<String> {
    let mut out = String::new();
    parse_value(raw, Some(&mut out), 0)?;
    Ok(out)
}

fn key_prefix(key: &str) -> &str {
    key.split_once('\0').map_or(key, |(prefix, _)| prefix)
}

fn legacy_entries(json: &str) -> serde_json::Result<Vec<(String, &RawValue)>> {
    let mut entries = object_entries(json)?;
    for (key, _) in &mut entries {
        key.truncate(key_prefix(key).len());
    }
    Ok(entries)
}

fn legacy_field<'a>(entries: &[(String, &'a RawValue)], key: &str) -> Option<&'a RawValue> {
    entries
        .iter()
        .find(|(entry, _)| entry == key)
        .map(|(_, value)| *value)
}

pub(crate) fn legacy_object_field<'a>(
    root: &'a RawValue,
    key: &str,
) -> serde_json::Result<Option<&'a RawValue>> {
    Ok(legacy_field(&legacy_entries(root.get())?, key))
}

pub(crate) fn validate_legacy_json(root: &RawValue) -> serde_json::Result<()> {
    // RawValue checks JSON syntax but defers decoding Unicode escapes and numbers.
    // Hemlock validates the strings throughout the payload and accepts float overflow.
    let mut pending = vec![(root, 1)];
    while let Some((value, depth)) = pending.pop() {
        if depth > 1000 {
            return Err(serde_json::Error::custom("JSON nesting limit exceeded"));
        }
        let json = value.get();
        match json.as_bytes()[0] {
            b'{' => pending.extend(
                object_entries(json)?
                    .into_iter()
                    .map(|(_, value)| (value, depth + 1)),
            ),
            b'[' => pending.extend(
                serde_json::from_str::<Vec<&RawValue>>(json)?
                    .into_iter()
                    .map(|value| (value, depth + 1)),
            ),
            b'"' => {
                serde_json::from_str::<String>(json)?;
            }
            _ => {}
        }
    }
    Ok(())
}

// Hemlock's `"Bearer " + tok` uses first-member lookup and coerces non-null
// values. Only inspect the credential here. WriteJson still validates the write.
pub fn legacy_field_text(json: &str, key: &str) -> Option<String> {
    let root: &RawValue = serde_json::from_str(json).ok()?;
    let raw = legacy_object_field(root, key).ok()??;
    let mut text = String::new();
    match raw.get().as_bytes()[0] {
        b'n' => return None,
        b'"' => return serde_json::from_str(raw.get()).ok(),
        b'{' | b'[' => {
            // Concatenation serializes containers. Don't collapse ambiguous keys.
            validate_json(raw).ok()?;
            parse_value(raw, Some(&mut text), 1).ok()?;
        }
        _ => canonical_value(raw, &mut text, 1).ok()?,
    }
    Some(text)
}

/// Every member of a JSON object in order, repeated keys included.
pub(crate) fn object_fields(json: &str) -> serde_json::Result<Vec<(String, &RawValue)>> {
    object_entries(json)
}

/// Every member value of a JSON object in order, repeated keys included,
/// as the release's `for (v in object)` visits them.
pub(crate) fn object_values(json: &str) -> serde_json::Result<Vec<&RawValue>> {
    Ok(object_entries(json)?
        .into_iter()
        .map(|(_, value)| value)
        .collect())
}

/// Hemlock `"" + value`: strings as-is, null as "null", and the same scalar
/// and container spellings the credential fallback uses. Text that cannot
/// be reproduced keeps its wire spelling.
pub(crate) fn concat_text(raw: &RawValue) -> String {
    let json = raw.get();
    let mut text = String::new();
    let converted = match json.as_bytes()[0] {
        b'n' => return "null".to_owned(),
        b'"' => return serde_json::from_str(json).unwrap_or_else(|_| json.to_owned()),
        b'{' | b'[' => validate_json(raw)
            .and_then(|()| parse_value(raw, Some(&mut text), 1))
            .map(drop),
        _ => canonical_value(raw, &mut text, 1),
    };
    if converted.is_ok() {
        text
    } else {
        json.to_owned()
    }
}

fn canonical_value(raw: &RawValue, out: &mut String, depth: usize) -> serde_json::Result<()> {
    let json = raw.get();
    check_depth(json, depth)?;
    match json.as_bytes()[0] {
        b'{' => {
            out.push('{');
            let mut entries = legacy_entries(json)?;
            // Hemlock canonical_json sorts keys(), including repeats, then
            // looks up every occurrence by name. Lookup sees the first member.
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            for (index, group) in entries
                .chunk_by(|(left, _), (right, _)| left == right)
                .enumerate()
            {
                if index != 0 {
                    out.push(',');
                }
                let (key, value) = &group[0];
                let start = out.len();
                write!(out, "{}:", Value::String(key.clone())).unwrap();
                canonical_value(value, out, depth + 1)?;
                let end = out.len();
                for _ in &group[1..] {
                    out.push(',');
                    out.extend_from_within(start..end);
                }
            }
            out.push('}');
        }
        b'[' => {
            out.push('[');
            let values: Vec<&RawValue> = serde_json::from_str(json)?;
            for (index, value) in values.into_iter().enumerate() {
                if index != 0 {
                    out.push(',');
                }
                canonical_value(value, out, depth + 1)?;
            }
            out.push(']');
        }
        _ => {
            let value = parse_scalar(json)?;
            if let Value::Number(number) = &value
                && number.is_f64()
            {
                let float = number.as_f64().unwrap();
                let text = general_float(float, 15);
                out.push_str(&text);
                if float.fract() == 0.0 && !text.contains(['.', 'e']) {
                    out.push_str(".0");
                }
            } else {
                write!(out, "{value}").unwrap();
            }
        }
    }
    Ok(())
}

fn canonical_profile(json: &str) -> serde_json::Result<String> {
    let raw: &RawValue = serde_json::from_str(json)?;
    let entries = legacy_entries(raw.get())?;
    let fields = [
        "arch",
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
        let Some(value) = legacy_field(&entries, key) else {
            continue;
        };
        let mut canonical = String::new();
        canonical_value(value, &mut canonical, 1)?;
        if canonical == "null"
            || (key == "intent" && canonical == "{}")
            || (key == "extra_flags" && canonical == "[]")
        {
            continue;
        }
        if out.len() > 1 {
            out.push(',');
        }
        write!(out, "\"{key}\":").unwrap();
        out.push_str(&canonical);
    }
    out.push('}');
    Ok(out)
}

pub fn fingerprint(json: &str) -> serde_json::Result<String> {
    let hash = Sha256::digest(canonical_profile(json)?);
    Ok(hash[..8].iter().map(|byte| format!("{byte:02x}")).collect())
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
    fn stored_operational_fields_use_first_decoded_key() {
        let json = r#"{"binary":"local","b\u0069nary":"unsupported-fixture",
            "local_service\u0000tail":"fake","local_service":"undeclared",
            "pin":{"node_id":"first"},"p\u0069n":{"node_id":"last"}}"#;
        let profile = read_stored_operational(json).unwrap();
        assert_eq!(profile["binary"], "local");
        assert_eq!(profile["local_service"], "fake");
        assert_eq!(profile["pin"]["node_id"], "first");
        let ordinary = parse_value(serde_json::from_str(json).unwrap(), None, 0).unwrap();
        assert_eq!(ordinary["binary"], "unsupported-fixture");
        assert_eq!(ordinary["local_service"], "undeclared");
        assert_eq!(ordinary["pin"]["node_id"], "last");

        let json = r#"{"binary":null,"binary":"local","local_service":"fake"}"#;
        assert!(read_stored_operational(json).unwrap()["binary"].is_null());
        assert!(read_stored_operational("[]").is_err());
    }

    #[test]
    fn pinned_fingerprint_corpus() {
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../tests/fingerprint_corpus.json")).unwrap();
        assert!(!cases.is_empty());
        assert_fingerprint_cases(cases);
    }

    #[test]
    fn pinned_fingerprint_projection() {
        #[derive(Deserialize)]
        struct ProjectionCorpus {
            projection: [Case; 3],
        }

        let corpus: ProjectionCorpus =
            serde_json::from_str(include_str!("../tests/fingerprint_projection.json")).unwrap();
        assert_fingerprint_cases(corpus.projection);
    }

    /// The seeded generated corpus with v0.9.7's recorded storage bytes and
    /// listing hashes (`FingerprintGeneratedRelease`), replayed without the oracle.
    #[test]
    fn generated_fingerprint_corpus_matches_recorded_v097() {
        #[derive(Deserialize)]
        struct Recorded {
            status: u16,
            stored_profile_json: Option<String>,
            profile_fp: Option<String>,
        }
        #[derive(Deserialize)]
        struct Generated {
            name: String,
            profile_json: String,
            hemlock: Recorded,
        }
        #[derive(Deserialize)]
        struct Corpus {
            cases: Vec<Generated>,
        }
        let corpus: Corpus =
            serde_json::from_str(include_str!("../tests/fingerprint_generated.json")).unwrap();
        assert!(corpus.cases.len() >= 300);
        let mut accepted = 0;
        for case in corpus.cases {
            if case.hemlock.status != 201 {
                continue;
            }
            accepted += 1;
            let body = format!(r#"{{"profile":{}}}"#, case.profile_json);
            let axum::Json(Envelope { profile: input }) =
                axum::Json::from_bytes(body.as_bytes()).unwrap();
            let stored = case.hemlock.stored_profile_json.unwrap();
            assert_eq!(input.stored, stored, "{}", case.name);
            read_stored_operational(&stored).unwrap();
            assert_eq!(
                fingerprint(&stored).unwrap(),
                case.hemlock.profile_fp.unwrap(),
                "{}",
                case.name
            );
        }
        assert!(accepted >= 250, "{accepted}");
    }

    fn assert_fingerprint_cases(cases: impl IntoIterator<Item = Case>) {
        for case in cases {
            let body = format!(r#"{{"profile":{}}}"#, case.profile_json);
            let axum::Json(Envelope { profile: input }) =
                axum::Json::from_bytes(body.as_bytes()).unwrap();
            assert_eq!(
                canonical_profile(&case.profile_json).unwrap(),
                case.canonical_input,
                "{}",
                case.name
            );
            assert_eq!(
                fingerprint(&case.profile_json).unwrap(),
                case.input_profile_fp,
                "{}",
                case.name
            );
            assert_eq!(input.stored, case.stored_profile_json, "{}", case.name);
            for stored in [&input.stored, &case.stored_profile_json] {
                read_stored_operational(stored).unwrap();
                assert_eq!(
                    canonical_profile(stored).unwrap(),
                    case.canonical_persisted,
                    "{}",
                    case.name
                );
                assert_eq!(
                    fingerprint(stored).unwrap(),
                    case.expected_profile_fp,
                    "{}",
                    case.name
                );
            }
        }
    }
}
