//! v0.9.7 builds its service bodies as Hemlock object literals, which keep
//! field order; `serde_json::Value` sorts keys. Render the service bodies
//! in the release's order (keys it does not know follow, sorted).

use serde_json::Value;
use serde_json::value::RawValue;

/// `finish_spawn`'s 201 body; `list_services` entries start the same way.
const SERVICE: &[&str] = &[
    "id",
    "profile",
    "model_path",
    "pid",
    "port",
    "log_path",
    "started_at",
    "profile_version",
    "device",
    "gpus",
    "state",
    "binary",
    "alive",
    "uptime_s",
    "profile_fp",
    "vram_mb",
    "vram_total_mb",
    "vram_measured_at",
    "stopped_at",
    "shared",
];

/// `shared_view` for a server and for a member.
const SHARED: &[&str] = &[
    "role",
    "group",
    "key",
    "server_id",
    "server_port",
    "server_alive",
    "adapters",
    "slots",
    "ctx_per_slot",
    "context",
    "cache_ram_off",
    "members",
    "slots_in_use",
    "ctx_per_slot_in_use",
    "alias",
];

const MEMBER: &[&str] = &["profile", "port"];

fn render(value: &Value, order: &[&str], out: &mut String) {
    let Value::Object(map) = value else {
        out.push_str(&value.to_string());
        return;
    };
    let known = order.iter().copied().filter(|key| map.contains_key(*key));
    let rest = map
        .keys()
        .map(String::as_str)
        .filter(|key| !order.contains(key));
    out.push('{');
    for (i, key) in known.chain(rest).enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&Value::from(key).to_string());
        out.push(':');
        let field = &map[key];
        match (order == SERVICE, key) {
            (true, "shared") => render(field, SHARED, out),
            (false, "members") if order == SHARED => match field {
                Value::Array(items) => {
                    out.push('[');
                    for (j, item) in items.iter().enumerate() {
                        if j > 0 {
                            out.push(',');
                        }
                        render(item, MEMBER, out);
                    }
                    out.push(']');
                }
                other => out.push_str(&other.to_string()),
            },
            (true, "profile_version") => version_into(field, out),
            _ => out.push_str(&field.to_string()),
        }
    }
    out.push('}');
}

/// A non-integer `profile_version` in v0.9.7's `json_format_float` spelling
/// (`1e-07`, `1e+20`, `1.2345678901234568e+20`); serde_json's shortest form
/// differs for negative exponents (`1e-7`). Integers and the rest unchanged.
fn version_into(field: &Value, out: &mut String) {
    match field {
        Value::Number(number) if number.as_i64().is_none() && number.as_u64().is_none() => {
            match number.as_f64() {
                Some(real) if real.is_finite() => {
                    out.push_str(&crate::hjson::serialize_float(real));
                }
                _ => out.push_str(&field.to_string()),
            }
        }
        _ => out.push_str(&field.to_string()),
    }
}

fn raw(text: String) -> Box<RawValue> {
    RawValue::from_string(text).expect("rendered JSON is valid")
}

/// One service body (`POST /services` 201).
pub fn service(value: &Value) -> Box<RawValue> {
    let mut out = String::new();
    render(value, SERVICE, &mut out);
    raw(out)
}

/// `GET /services`.
pub fn services(value: &Value) -> Box<RawValue> {
    let mut out = String::from("[");
    for (i, entry) in value.as_array().into_iter().flatten().enumerate() {
        if i > 0 {
            out.push(',');
        }
        render(entry, SERVICE, &mut out);
    }
    out.push(']');
    raw(out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    /// v0.9.7's spellings, observed in `VersionScalarRelease`.
    #[test]
    fn float_versions_use_the_release_spelling() {
        for (version, text) in [
            (json!(1e-7), "1e-07"),
            (json!(1e20), "1e+20"),
            (json!(1e21), "1e+21"),
            (json!(-1e20), "-1e+20"),
            (json!(1.5e300), "1.5e+300"),
            (json!(1.234_567_890_123_456_8e20), "1.2345678901234568e+20"),
            (json!(2.5), "2.5"),
            (json!(3), "3"),
            (json!("1e-7"), r#""1e-7""#),
            (json!(null), "null"),
        ] {
            let body = super::service(&json!({ "id": "a", "profile_version": version }));
            assert_eq!(
                body.get(),
                format!(r#"{{"id":"a","profile_version":{text}}}"#),
                "{version}"
            );
        }
    }

    #[test]
    fn release_order_then_sorted_extras() {
        let entry = json!({"z": 1, "state": "running", "id": "a",
            "shared": {"members": [{"port": 1, "profile": "p"}], "role": "server"}});
        assert_eq!(
            super::services(&json!([entry])).get(),
            r#"[{"id":"a","state":"running","shared":{"role":"server","members":[{"profile":"p","port":1}]},"z":1}]"#
        );
    }
}
