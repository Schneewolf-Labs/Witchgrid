//! Helpers that reproduce the Hemlock value semantics the v0.9.7 CP relies on.
//!
//! The release handlers are written against dynamically typed JSON trees.
//! Several behaviors leak onto the wire as status codes, so they are modeled
//! explicitly instead of approximated with serde types:
//!
//! - `v?.k` yields null for a null receiver or a missing/null key, and throws
//!   (HTTP 500) for any non-object receiver.
//! - `v.k` additionally throws when an object lacks the key.
//! - `"" + v` renders strings raw and other scalars in their literal form.
//! - Binding an object or array as a SQLite parameter throws.

use rusqlite::types::Value as Sql;
use serde_json::Value;

/// A handler failure that the dispatcher turns into `500 {"error":"internal"}`,
/// as v0.9.7 `http_server.hml::dispatch` does for any uncaught exception.
#[derive(Debug)]
pub struct Internal(pub String);

impl<E: std::fmt::Display> From<E> for Internal {
    fn from(error: E) -> Self {
        Internal(error.to_string())
    }
}

pub type HResult<T> = Result<T, Internal>;

pub fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        // Hemlock's runtime names: integers are `i32` when they fit, else
        // `i64`; anything else (floats, beyond i64) parses as `f64`. Seen
        // in thrown texts that MCP tool results surface.
        Value::Number(n) => match n.as_i64() {
            Some(i) if i32::try_from(i).is_ok() => "i32",
            Some(_) => "i64",
            None => "f64",
        },
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `value?.key`: `None` for null receivers and missing or null keys.
pub fn opt<'a>(value: &'a Value, key: &str) -> HResult<Option<&'a Value>> {
    match value {
        Value::Null => Ok(None),
        Value::Object(map) => Ok(map.get(key).filter(|v| !v.is_null())),
        other => Err(Internal(format!(
            "Property access requires object (trying to get '{key}' from type {})",
            type_name(other)
        ))),
    }
}

/// `value.key`: throws on a non-object receiver or a missing key. A key that
/// is present with a JSON null value yields `Value::Null`.
pub fn req<'a>(value: &'a Value, key: &str) -> HResult<&'a Value> {
    match value {
        Value::Object(map) => map
            .get(key)
            .ok_or_else(|| Internal(format!("Object has no field '{key}'"))),
        other => Err(Internal(format!(
            "Property access requires object (trying to get '{key}' from type {})",
            type_name(other)
        ))),
    }
}

/// `"" + value`.
pub fn concat(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".to_owned(),
        other => other.to_string(),
    }
}

/// `"" + (value ?? "")` for an optional field.
pub fn concat_opt(value: Option<&Value>) -> String {
    value.map(concat).unwrap_or_default()
}

/// Hemlock `is_int_value`: a JSON integer (parsed as an integer type).
pub fn as_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

/// Hemlock `i32(v)` for numeric fields: integers pass, floats truncate,
/// numeric strings parse (float spellings such as `"1e3"` included). Error
/// texts are the v0.9.7 runtime's where observed (they surface in
/// `share_group:` validation messages).
pub fn to_i64(value: &Value) -> HResult<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f.trunc() as i64))
            .ok_or_else(|| Internal("numeric conversion failed".to_owned())),
        Value::String(text) => {
            let trimmed = c_number_text(text);
            trimmed
                .parse::<i64>()
                .ok()
                .or_else(|| {
                    trimmed
                        .parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite())
                        .map(|f| f.trunc() as i64)
                })
                .ok_or_else(|| Internal(format!("Cannot parse '{text}' as integer")))
        }
        Value::Bool(flag) => Ok(i64::from(*flag)),
        other => Err(Internal(format!(
            "Cannot convert {} to i32",
            type_name(other)
        ))),
    }
}

/// The runtime parses numeric strings like C `strtol`/`strtod` and then
/// insists the whole text was consumed: leading whitespace is skipped,
/// trailing whitespace is refused.
pub fn c_number_text(text: &str) -> &str {
    text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
}

/// Bind a JSON value as a SQLite parameter the way Hemlock's sqlite module
/// does: booleans become integers, objects and arrays are refused.
pub fn bind(value: &Value) -> HResult<Sql> {
    Ok(match value {
        Value::Null => Sql::Null,
        Value::Bool(flag) => Sql::Integer(i64::from(*flag)),
        Value::Number(number) => match number.as_i64() {
            Some(integer) => Sql::Integer(integer),
            None => Sql::Real(number.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(text) => Sql::Text(text.clone()),
        Value::Array(_) => return Err(Internal("Cannot bind value of type: array".to_owned())),
        Value::Object(_) => return Err(Internal("Cannot bind value of type: object".to_owned())),
    })
}

/// Passing a value to a `string`-typed parameter whose body binds it
/// (`fetch_profile_by_name(name: string)`, `lookup_agent(node_id:
/// string)`): an array or object throws the runtime's conversion text
/// before any query; scalars bind as [`bind`] does.
pub fn bind_string_param(value: &Value) -> HResult<Sql> {
    match value {
        Value::Array(_) | Value::Object(_) => Err(Internal(format!(
            "Cannot convert {} to string",
            type_name(value)
        ))),
        other => bind(other),
    }
}

pub fn bind_opt(value: Option<&Value>) -> HResult<Sql> {
    value.map_or(Ok(Sql::Null), bind)
}

/// Convert a SQLite cell back into JSON for row-to-object responses.
pub fn from_sql(value: Sql) -> Value {
    match value {
        Sql::Null => Value::Null,
        Sql::Integer(integer) => Value::from(integer),
        Sql::Real(real) => serde_json::Number::from_f64(real).map_or(Value::Null, Value::Number),
        Sql::Text(text) => Value::String(text),
        Sql::Blob(bytes) => Value::String(String::from_utf8_lossy(&bytes).into_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn optional_and_required_access_match_release_errors() {
        let object = json!({"a": 1, "n": null});
        assert_eq!(opt(&object, "a").unwrap(), Some(&json!(1)));
        assert_eq!(opt(&object, "n").unwrap(), None);
        assert_eq!(opt(&object, "missing").unwrap(), None);
        assert_eq!(opt(&Value::Null, "a").unwrap(), None);
        assert!(opt(&json!([1]), "a").is_err());
        assert!(opt(&json!("text"), "a").is_err());
        assert_eq!(req(&object, "n").unwrap(), &Value::Null);
        assert!(req(&object, "missing").is_err());
        assert!(req(&Value::Null, "a").is_err());
    }

    #[test]
    fn concat_and_bind_follow_release_rules() {
        assert_eq!(concat(&json!("x")), "x");
        assert_eq!(concat(&json!(7)), "7");
        assert_eq!(concat(&json!(true)), "true");
        assert_eq!(concat(&Value::Null), "null");
        assert_eq!(bind(&json!(true)).unwrap(), Sql::Integer(1));
        assert_eq!(bind(&json!(1.5)).unwrap(), Sql::Real(1.5));
        assert!(bind(&json!({})).is_err());
        assert!(bind(&json!([])).is_err());
        assert_eq!(as_int(Some(&json!(5))), Some(5));
        assert_eq!(as_int(Some(&json!(5.0))), None);
        assert_eq!(to_i64(&json!(2.9)).unwrap(), 2);
        assert_eq!(to_i64(&json!(" 1e3")).unwrap(), 1000);
        assert_eq!(
            to_i64(&json!(" 2 ")).unwrap_err().0,
            "Cannot parse ' 2 ' as integer"
        );
        assert_eq!(
            to_i64(&json!([1])).unwrap_err().0,
            "Cannot convert array to i32"
        );
    }
}
