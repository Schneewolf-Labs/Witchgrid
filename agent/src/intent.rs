//! v0.9.7 `agent/intent.hml`: profile intents rendered against the binary's
//! parsed `--help` map, then the profile's literal `extra_flags`.

use crate::profile::concat_text;
use serde_json::value::RawValue;
use witchgrid_agent::capabilities::{Flag, Flags};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Value,
    BooleanOrEnum,
}

/// `build_intents()`: intent name → (`--help` key, kind).
fn spec(name: &str) -> Option<(&'static str, Kind)> {
    Some(match name {
        "context" => ("ctx-size", Kind::Value),
        "kv_cache_k" => ("cache-type-k", Kind::Value),
        "kv_cache_v" => ("cache-type-v", Kind::Value),
        "parallel_slots" => ("parallel", Kind::Value),
        "gpu_layers" => ("gpu-layers", Kind::Value),
        "threads" => ("threads", Kind::Value),
        "threads_batch" => ("threads-batch", Kind::Value),
        "flash_attention" => ("flash-attn", Kind::BooleanOrEnum),
        "host" => ("host", Kind::Value),
        "port" => ("port", Kind::Value),
        _ => return None,
    })
}

/// `canonical_flag`: the short form when present, else the first long.
pub fn canonical_flag(flag: &Flag) -> &str {
    flag.short.as_deref().unwrap_or(&flag.longs[0])
}

/// `render_one`. Errors carry the release's text verbatim.
pub fn render_one(name: &str, value: &RawValue, caps: &Flags) -> Result<Vec<String>, String> {
    let Some((key, kind)) = spec(name) else {
        return Err(format!(
            "unknown intent '{name}' in profile (extend spec() in agent/src/intent.rs or move to extra_flags)"
        ));
    };
    let Some(cap) = caps.get(key) else {
        return Err(format!(
            "binary does not support intent '{name}' (looking for --{key} in --help output). \
             Either upgrade the binary or remove this intent from the profile."
        ));
    };
    let flag = canonical_flag(cap).to_owned();
    if kind == Kind::Value {
        return Ok(vec![flag, concat_text(value)]);
    }
    let wire = match value.get() {
        "true" => "on".to_owned(),
        "false" => "off".to_owned(),
        _ => concat_text(value),
    };
    if cap.value.is_none() {
        // Legacy boolean flag: bare for on, omitted for off.
        return match wire.as_str() {
            "on" => Ok(vec![flag]),
            "off" => Ok(Vec::new()),
            _ => Err(format!(
                "intent '{name}' value '{wire}' is not supported by this binary's {flag} \
                 (legacy boolean form, only on/off accepted)"
            )),
        };
    }
    Ok(vec![flag, wire])
}

/// `render_argv`: intents in profile member order, then `extra_flags`.
pub fn render_argv(
    intent: &[(String, &RawValue)],
    extra_flags: &[String],
    caps: &Flags,
) -> Result<Vec<String>, String> {
    let mut argv = Vec::new();
    for (name, value) in intent {
        argv.extend(render_one(name, value, caps)?);
    }
    argv.extend(extra_flags.iter().cloned());
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use witchgrid_agent::capabilities::parse_help;

    const NEW_HELP: &str = "-c,    --ctx-size N   ctx\n\
        -np,   --parallel N   slots\n\
        -fa,   --flash-attn [on|off|auto]   fa\n\
        -ctk,  --cache-type-k TYPE   k\n\
        -ctv,  --cache-type-v TYPE   v\n\
        -ngl,  --gpu-layers, --n-gpu-layers N   layers\n\
        -t,    --threads N   threads\n\
        -tb,   --threads-batch N   batch threads\n\
        --host HOST   host\n--port PORT   port\n";
    const OLD_HELP: &str = "-c, --ctx-size N   ctx\n-fa, --flash-attn   enable fa\n";
    const LONG_ONLY: &str = "--ctx-size N   ctx\n--flash-attn [on|off]   fa\n";

    fn raw(json: &str) -> Box<RawValue> {
        RawValue::from_string(json.to_owned()).unwrap()
    }

    fn render(help: &str, intent: &[(&str, &str)], extra: &[&str]) -> Result<Vec<String>, String> {
        let owned: Vec<(String, Box<RawValue>)> = intent
            .iter()
            .map(|(k, v)| ((*k).to_owned(), raw(v)))
            .collect();
        let borrowed: Vec<(String, &RawValue)> =
            owned.iter().map(|(k, v)| (k.clone(), v.as_ref())).collect();
        let extra: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
        render_argv(&borrowed, &extra, &parse_help(help))
    }

    #[test]
    fn each_intent_renders_short_form_in_member_order() {
        let argv = render(
            NEW_HELP,
            &[
                ("gpu_layers", "99"),
                ("context", "131072"),
                ("kv_cache_k", "\"q4_0\""),
                ("kv_cache_v", "\"q8_0\""),
                ("parallel_slots", "1"),
                ("threads", "8"),
                ("threads_batch", "16"),
                ("flash_attention", "true"),
                ("host", "\"127.0.0.1\""),
                ("port", "8080"),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(
            argv,
            [
                "-ngl",
                "99",
                "-c",
                "131072",
                "-ctk",
                "q4_0",
                "-ctv",
                "q8_0",
                "-np",
                "1",
                "-t",
                "8",
                "-tb",
                "16",
                "-fa",
                "on",
                "--host",
                "127.0.0.1",
                "--port",
                "8080"
            ]
        );
    }

    #[test]
    fn flash_attention_dialects() {
        let enum_cases = [("true", "on"), ("false", "off"), ("\"auto\"", "auto")];
        for (value, wire) in enum_cases {
            assert_eq!(
                render(NEW_HELP, &[("flash_attention", value)], &[]).unwrap(),
                ["-fa", wire]
            );
        }
        assert_eq!(
            render(OLD_HELP, &[("flash_attention", "true")], &[]).unwrap(),
            ["-fa"]
        );
        assert!(
            render(OLD_HELP, &[("flash_attention", "false")], &[])
                .unwrap()
                .is_empty()
        );
        // String "on"/"off" behave like the booleans on a legacy binary.
        assert_eq!(
            render(OLD_HELP, &[("flash_attention", "\"on\"")], &[]).unwrap(),
            ["-fa"]
        );
        assert_eq!(
            render(OLD_HELP, &[("flash_attention", "\"auto\"")], &[]).unwrap_err(),
            "intent 'flash_attention' value 'auto' is not supported by this binary's -fa \
             (legacy boolean form, only on/off accepted)"
        );
        // Long form when the binary has no short alias.
        assert_eq!(
            render(
                LONG_ONLY,
                &[("context", "4096"), ("flash_attention", "true")],
                &[]
            )
            .unwrap(),
            ["--ctx-size", "4096", "--flash-attn", "on"]
        );
    }

    #[test]
    fn values_use_release_concatenation() {
        let cases = [
            ("1.5", "1.5"),
            ("2.0", "2.0"),
            ("null", "null"),
            ("true", "true"),
        ];
        for (value, text) in cases {
            assert_eq!(
                render(NEW_HELP, &[("context", value)], &[]).unwrap(),
                ["-c", text]
            );
        }
    }

    #[test]
    fn missing_caps_and_unknown_intents_fail_with_release_text() {
        assert_eq!(
            render(OLD_HELP, &[("kv_cache_k", "\"q4_0\"")], &[]).unwrap_err(),
            "binary does not support intent 'kv_cache_k' (looking for --cache-type-k in --help \
             output). Either upgrade the binary or remove this intent from the profile."
        );
        assert_eq!(
            render("", &[("context", "1")], &[]).unwrap_err(),
            "binary does not support intent 'context' (looking for --ctx-size in --help output). \
             Either upgrade the binary or remove this intent from the profile."
        );
        assert_eq!(
            render(NEW_HELP, &[("bogus", "1")], &[]).unwrap_err(),
            "unknown intent 'bogus' in profile (extend spec() in agent/src/intent.rs or move to extra_flags)"
        );
        // The first failing intent wins, even after successful ones.
        assert!(
            render(NEW_HELP, &[("context", "1"), ("bogus", "1")], &[])
                .unwrap_err()
                .starts_with("unknown intent 'bogus'")
        );
    }

    #[test]
    fn extra_flags_follow_intents_verbatim() {
        assert_eq!(
            render(
                NEW_HELP,
                &[("context", "8192")],
                &[
                    "--jinja",
                    "--chat-template-file",
                    "/t/x.jinja",
                    "--embeddings"
                ]
            )
            .unwrap(),
            [
                "-c",
                "8192",
                "--jinja",
                "--chat-template-file",
                "/t/x.jinja",
                "--embeddings"
            ]
        );
        // Extra flags need no capability, even with an empty map.
        assert_eq!(render("", &[], &["--x"]).unwrap(), ["--x"]);
    }
}
