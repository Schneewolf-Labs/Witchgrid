//! Hemlock runtime semantics over [`HValue`] that the v0.9.7 catalog, HF
//! and settings handlers leak onto the wire, as observed on the release
//! binary:
//!
//! - `for (x in v)` walks array items, object *values* (every member,
//!   duplicates included) or a string's characters (type `rune`); anything
//!   else throws `for-in requires array, object, or string`.
//! - `x?.k` on a non-null, non-object throws
//!   `Property access requires object (trying to get 'k' from type T)`.
//! - Integers are `i32` when they fit, else `i64`.
//! - String length, `find` and `substr` count characters, not bytes.
//! - `trim()` strips only space, tab, CR and LF; `to_lower()` is ASCII-only.

use crate::hjson::HValue;

/// One element produced by a Hemlock `for-in`.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Value(HValue),
    Rune(char),
}

/// Hemlock's runtime type name.
pub fn type_name(value: &HValue) -> &'static str {
    match value {
        HValue::Null => "null",
        HValue::Bool(_) => "bool",
        HValue::Int(i) if i32::try_from(*i).is_ok() => "i32",
        HValue::Int(_) => "i64",
        HValue::Float(_) => "f64",
        HValue::Str(_) => "string",
        HValue::Arr(_) => "array",
        HValue::Obj(_) => "object",
    }
}

impl Item {
    fn type_name(&self) -> &'static str {
        match self {
            Item::Value(value) => type_name(value),
            Item::Rune(_) => "rune",
        }
    }

    /// `item?.key`: `None` for a null item or a missing/null member.
    pub fn opt(&self, key: &str) -> Result<Option<&HValue>, String> {
        match self {
            Item::Value(HValue::Null) => Ok(None),
            Item::Value(value @ HValue::Obj(_)) => Ok(value.field(key)),
            other => Err(property_error(key, other.type_name())),
        }
    }

    /// `"" + item`.
    pub fn concat_text(&self) -> String {
        match self {
            Item::Value(value) => value.concat_text(),
            Item::Rune(c) => c.to_string(),
        }
    }
}

pub fn property_error(key: &str, type_name: &str) -> String {
    format!("Property access requires object (trying to get '{key}' from type {type_name})")
}

/// `value?.key` on a parsed value.
pub fn opt<'a>(value: &'a HValue, key: &str) -> Result<Option<&'a HValue>, String> {
    match value {
        HValue::Null => Ok(None),
        HValue::Obj(_) => Ok(value.field(key)),
        other => Err(property_error(key, type_name(other))),
    }
}

/// `for (x in value)`.
pub fn for_in(value: &HValue) -> Result<Vec<Item>, String> {
    match value {
        HValue::Arr(items) => Ok(items.iter().cloned().map(Item::Value).collect()),
        HValue::Obj(fields) => Ok(fields.iter().map(|(_, v)| Item::Value(v.clone())).collect()),
        HValue::Str(text) => Ok(text.chars().map(Item::Rune).collect()),
        _ => Err("for-in requires array, object, or string".to_owned()),
    }
}

/// The error a string method call on a non-string raises.
pub fn method_error(method: &str, value: &HValue) -> String {
    format!(
        "Cannot call method '{method}' on non-object (type: {})",
        type_name(value)
    )
}

/// `s.trim()`.
pub fn trim(text: &str) -> &str {
    text.trim_matches([' ', '\t', '\n', '\r'])
}

/// `s.to_lower()`.
pub fn to_lower(text: &str) -> String {
    text.to_ascii_lowercase()
}

/// `s.find(needle)` in characters, or -1.
pub fn find(hay: &str, needle: &str) -> i64 {
    hay.find(needle)
        .map_or(-1, |byte| hay[..byte].chars().count() as i64)
}

/// `s.substr(start, len)` in characters, clamped.
pub fn substr(text: &str, start: i64, len: i64) -> String {
    let start = usize::try_from(start.max(0)).unwrap_or(0);
    let len = usize::try_from(len.max(0)).unwrap_or(0);
    text.chars().skip(start).take(len).collect()
}

/// `s.substr(start, s.length - start)`: the rest from a character index.
pub fn rest(text: &str, start: i64) -> String {
    let start = usize::try_from(start.max(0)).unwrap_or(0);
    text.chars().skip(start).collect()
}

/// `s.length`.
pub fn len(text: &str) -> i64 {
    text.chars().count() as i64
}

/// The leading `value.length` checks of the release validators
/// (`valid_hf_repo`, `valid_pull_alias`, `valid_hf_file`,
/// `valid_hf_author`): null is invalid, a string is checked by `check`, an
/// empty array has length 0 and is invalid, and anything else throws on a
/// later string method.
pub fn validate_text(value: Option<&HValue>, check: impl Fn(&str) -> bool) -> Result<bool, String> {
    match value {
        None | Some(HValue::Null) => Ok(false),
        Some(HValue::Str(text)) => Ok(check(text)),
        Some(HValue::Arr(items)) if items.is_empty() => Ok(false),
        Some(other) => Err(method_error("substr", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hjson::parse_str;

    #[test]
    fn iteration_types_and_errors_follow_the_release() {
        let raw = parse_str(r#"{"a":1,"a":2}"#).unwrap();
        assert_eq!(for_in(&raw).unwrap().len(), 2);
        assert_eq!(
            for_in(&HValue::Int(5)).unwrap_err(),
            "for-in requires array, object, or string"
        );
        let runes = for_in(&HValue::Str("ab".into())).unwrap();
        assert_eq!(
            runes[0].opt("id").unwrap_err(),
            "Property access requires object (trying to get 'id' from type rune)"
        );
        assert_eq!(type_name(&HValue::Int(3_000_000_000)), "i64");
        assert_eq!(type_name(&HValue::Int(7)), "i32");
        assert_eq!(Item::Value(HValue::Null).opt("id").unwrap(), None);
    }

    #[test]
    fn character_string_operations() {
        assert_eq!(find("ééx", "x"), 2);
        assert_eq!(find("abc", "z"), -1);
        assert_eq!(substr("ééxy", 1, 2), "éx");
        assert_eq!(rest("ééxy", 3), "y");
        assert_eq!(trim("\t \u{a0}x\x0b\r\n"), "\u{a0}x\x0b");
        assert_eq!(to_lower("ÉCOLE"), "École");
        assert_eq!(len("üü"), 2);
    }

    #[test]
    fn validators_by_value_type() {
        let ok = |s: &str| !s.is_empty();
        assert!(!validate_text(None, ok).unwrap());
        assert!(!validate_text(Some(&HValue::Arr(vec![])), ok).unwrap());
        assert!(validate_text(Some(&HValue::Str("x".into())), ok).unwrap());
        assert!(validate_text(Some(&HValue::Int(5)), ok).is_err());
        assert!(validate_text(Some(&HValue::Obj(vec![])), ok).is_err());
    }
}
