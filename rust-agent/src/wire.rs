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
            _ => out.push_str(&field.to_string()),
        }
    }
    out.push('}');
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
