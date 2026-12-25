//! Mirrors v0.9.7 `tests/lora_share_test.hml` case for case, plus the
//! Hemlock-spelling details the release's wire output depends on.

use super::*;
use serde_json::json;

fn luna() -> Value {
    json!({
        "binary": "llama-server", "share_group": "spark",
        "intent": {"context": 65536, "parallel_slots": 2, "gpu_layers": 99, "flash_attention": true},
        "extra_flags": ["--jinja", "--lora", "/m/luna-f16.gguf"],
        "kv_type": "f16",
    })
}

fn familiar() -> Value {
    json!({
        "binary": "llama-server", "share_group": "spark",
        "intent": {"gpu_layers": 99, "flash_attention": true, "context": 65536, "parallel_slots": 2},
        "extra_flags": ["--jinja"],
    })
}

fn riko() -> Value {
    json!({
        "binary": "llama-server", "share_group": "spark",
        "intent": {"context": 24576, "parallel_slots": 4, "gpu_layers": 99, "flash_attention": true},
        "extra_flags": ["--jinja", "-a", "riko-9b-distill"],
        "lora": [{"path": "/m/riko-f16.gguf", "scale": 0.8}],
    })
}

fn familiar_stored() -> &'static str {
    r#"{"binary":"llama-server","share_group":"spark","intent":{"gpu_layers":99,"flash_attention":true,"context":65536,"parallel_slots":2},"extra_flags":["--jinja"]}"#
}

// ── profile inspection ──

#[test]
fn share_group_opts_in_other_binaries_or_no_group_dont() {
    assert!(is_sharing_profile(&luna()));
    assert!(!is_sharing_profile(
        &json!({"binary": "llama-server", "intent": {}})
    ));
    assert!(!is_sharing_profile(
        &json!({"binary": "sd-server", "share_group": "x"})
    ));
    assert!(!is_sharing_profile(
        &json!({"binary": "llama-server", "share_group": ""})
    ));
    assert!(!is_sharing_profile(&Value::Null));
    // A binary-less profile shares; any non-null group coerces to text.
    assert!(is_sharing_profile(&json!({"share_group": "g"})));
    assert!(is_sharing_profile(
        &json!({"binary": "llama-server", "share_group": 1})
    ));
}

#[test]
fn group_names() {
    assert!(valid_group_name(&json!("spark")));
    assert!(valid_group_name(&json!("b4-9b_q8.0")));
    assert!(!valid_group_name(&json!("Spark")));
    assert!(!valid_group_name(&json!("a b")));
    assert!(!valid_group_name(&json!("")));
    assert!(!valid_group_name(&json!(7)));
    assert!(valid_group_name(&json!("a".repeat(63))));
    assert!(!valid_group_name(&json!("a".repeat(64))));
}

#[test]
fn extra_flags_adapters_and_alias_pulled_out_rest_kept_in_order() {
    let s = split_extra_flags(&json!([
        "--jinja",
        "--lora",
        "/a.gguf,/b.gguf",
        "-a",
        "luna,x",
        "--lora-scaled",
        "/c.gguf:0.5",
        "--lora-init-without-apply",
        "--cache-ram",
        "64",
        "--reasoning-budget",
        "0"
    ]))
    .unwrap();
    assert_eq!(s.common.join(" "), "--jinja --reasoning-budget 0");
    assert_eq!(s.alias.as_deref(), Some("luna"));
    assert_eq!(s.adapters.len(), 3);
    assert_eq!(s.adapters[0].path, "/a.gguf");
    assert_eq!(s.adapters[1].scale, 1.0);
    assert_eq!(s.adapters[2].path, "/c.gguf");
    assert_eq!(s.adapters[2].scale, 0.5);
    // The first alias wins; --host/--port values are dropped.
    let s = split_extra_flags(&json!([
        "--alias", " x ", "-a", "y", "--host", "h", "--port", "1"
    ]))
    .unwrap();
    assert_eq!(s.alias.as_deref(), Some("x"));
    assert!(s.common.is_empty());
}

#[test]
fn extra_flags_context_slots_model_must_come_from_intent() {
    for flags in [
        json!(["-c", "8192"]),
        json!(["--parallel", "2"]),
        json!(["-m", "/x.gguf"]),
    ] {
        let error = split_extra_flags(&flags).unwrap_err();
        assert!(error.starts_with("sharing profile sets "), "{error}");
        assert!(error.ends_with("and the model via model_alias/default_model"));
    }
    assert_eq!(
        split_extra_flags(&json!(["--lora"])).unwrap_err(),
        "extra_flags: --lora needs a value"
    );
    assert_eq!(
        split_extra_flags(&json!(["--lora-scaled", "/a:1:2"])).unwrap_err(),
        "extra_flags: --lora-scaled expects FNAME:SCALE, got '/a:1:2'"
    );
}

#[test]
fn adapters_from_the_lora_field_and_flags_duplicates_refused() {
    let a = profile_adapters(&riko()).unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].scale, 0.8);
    assert_eq!(
        profile_adapters(&json!({"lora": "/x.gguf"})).unwrap()[0].path,
        "/x.gguf"
    );
    assert!(profile_adapters(&familiar()).unwrap().is_empty());
    let dup = json!({"lora": "/m/luna-f16.gguf", "extra_flags": ["--lora", "/m/luna-f16.gguf"]});
    assert_eq!(
        profile_adapters(&dup).unwrap_err(),
        "lora: adapter '/m/luna-f16.gguf' listed twice for one profile"
    );
    // Field first, then flags; object entries default to scale 1.
    let both = json!({"lora": ["/a", {"path": "/b"}], "extra_flags": ["--lora-scaled", "/c:0.25"]});
    let paths: Vec<_> = profile_adapters(&both)
        .unwrap()
        .into_iter()
        .map(|a| (a.path, a.scale))
        .collect();
    assert_eq!(
        paths,
        [("/a".into(), 1.0), ("/b".into(), 1.0), ("/c".into(), 0.25)]
    );
}

#[test]
fn adapter_paths_llama_server_cant_parse_are_refused() {
    assert_eq!(
        profile_adapters(&json!({"lora": "/x:y.gguf"})).unwrap_err(),
        "lora: adapter path '/x:y.gguf' contains ',' or ':' which llama-server can't parse in \
         --lora/--lora-scaled; rename or symlink it"
    );
    assert!(profile_adapters(&json!({"lora": "/x,y.gguf"})).is_err());
    assert_eq!(
        profile_adapters(&json!({"lora": 5})).unwrap_err(),
        "lora: must be a path, a list of paths, or a list of { path, scale }"
    );
    assert_eq!(
        profile_adapters(&json!({"lora": [5]})).unwrap_err(),
        "lora: entries must be paths or { path, scale }"
    );
    assert_eq!(
        profile_adapters(&json!({"lora": [{"scale": 1}]})).unwrap_err(),
        "lora: adapter path must be a non-empty string"
    );
}

#[test]
fn alias() {
    assert_eq!(
        profile_alias(&riko()).unwrap().as_deref(),
        Some("riko-9b-distill")
    );
    assert_eq!(profile_alias(&luna()).unwrap(), None);
}

#[test]
fn slots_and_per_slot_context_ceil() {
    assert_eq!(member_slots(&luna()).unwrap(), 2);
    assert_eq!(member_ctx_per_slot(&luna()).unwrap(), 32768);
    assert_eq!(
        member_ctx_per_slot(&json!({"intent": {"context": 4097, "parallel_slots": 2}})).unwrap(),
        2049
    );
    assert_eq!(
        member_slots(&json!({"intent": {"context": 4096}})).unwrap_err(),
        "sharing profile needs intent.parallel_slots"
    );
    assert_eq!(
        member_slots(&json!({"intent": {"parallel_slots": 0}})).unwrap_err(),
        "intent.parallel_slots must be >= 1"
    );
    assert_eq!(
        member_ctx_per_slot(&json!({"intent": {"parallel_slots": 1}})).unwrap_err(),
        "sharing profile needs intent.context"
    );
    // i32(): numeric strings parse, floats truncate.
    assert_eq!(
        member_ctx_per_slot(&json!({"intent": {"context": "9", "parallel_slots": 2.9}})).unwrap(),
        5
    );
}

#[test]
fn sharing_profile_error_cases() {
    assert_eq!(sharing_profile_error(&luna()), None);
    assert_eq!(
        sharing_profile_error(&json!({"binary": "llama-server"})),
        None
    );
    assert!(
        sharing_profile_error(&json!({"share_group": "spark", "intent": {"context": 1}})).is_some()
    );
    assert_eq!(
        sharing_profile_error(
            &json!({"share_group": "Bad Name", "intent": {"context": 1, "parallel_slots": 1}})
        )
        .as_deref(),
        Some("share_group must match [a-z0-9._-]{1,63}")
    );
}

// ── compatibility ──

#[test]
fn signature_ignores_context_slots_adapters_alias_and_intent_key_order() {
    assert_eq!(compat_signature(&luna()), compat_signature(&familiar()));
    assert_eq!(compat_signature(&luna()), compat_signature(&riko()));
    assert_eq!(
        compat_signature(&luna()).unwrap(),
        "intent{flash_attention=true;gpu_layers=99} flags[--jinja]"
    );
}

#[test]
fn signature_differs_on_server_settings() {
    let mut f = familiar();
    f["extra_flags"] = json!([]);
    assert_ne!(compat_signature(&f), compat_signature(&luna()));
    let mut g = familiar();
    g["intent"]["kv_cache_k"] = json!("q8_0");
    assert_ne!(compat_signature(&g), compat_signature(&luna()));
    // Hemlock `"" + 1.0` keeps the decimal point.
    let mut h = familiar();
    h["intent"]["gpu_layers"] = json!(99.0);
    assert_eq!(
        compat_signature(&h).unwrap(),
        "intent{flash_attention=true;gpu_layers=99.0} flags[--jinja]"
    );
}

#[test]
fn share_key_same_for_compatible_members_differs_by_model_gpus_group() {
    let k = share_key("spark", "/m/b4.gguf", &luna(), &[2]).unwrap();
    assert_eq!(
        k,
        share_key("spark", "/m/b4.gguf", &familiar(), &[2]).unwrap()
    );
    assert_ne!(
        k,
        share_key("spark", "/m/other.gguf", &familiar(), &[2]).unwrap()
    );
    assert_ne!(
        k,
        share_key("spark", "/m/b4.gguf", &familiar(), &[3]).unwrap()
    );
    assert_ne!(
        k,
        share_key("ember", "/m/b4.gguf", &familiar(), &[2]).unwrap()
    );
    assert!(k.starts_with("spark#"));
    assert_eq!(k.len(), "spark#".len() + 12);
    // sha256("/m/b4.gguf\n<signature>\n2"), first 12 hex digits.
    let digest =
        Sha256::digest(b"/m/b4.gguf\nintent{flash_attention=true;gpu_layers=99} flags[--jinja]\n2");
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(k, format!("spark#{}", &hex[..12]));
}

// ── sizing ──

#[test]
fn luna_and_familiar_four_slots_one_adapter() {
    let c = desired_config(&[luna(), familiar()]).unwrap();
    assert_eq!(c.slots, 4);
    assert_eq!(c.ctx_per_slot, 32768);
    assert_eq!(c.context, 131072);
    assert_eq!(c.adapters.join(","), "/m/luna-f16.gguf");
}

#[test]
fn adapters_keep_first_seen_order_per_slot_context_is_the_max() {
    let c = desired_config(&[luna(), riko(), familiar()]).unwrap();
    assert_eq!(c.adapters.join(","), "/m/luna-f16.gguf,/m/riko-f16.gguf");
    assert_eq!(c.slots, 8);
    assert_eq!(c.ctx_per_slot, 32768);
}

#[test]
fn covers_loaded_adapters_and_enough_slots_context() {
    let cur = desired_config(&[luna(), familiar()]).unwrap();
    assert!(config_covers(
        Some(&cur),
        &desired_config(&[luna()]).unwrap()
    ));
    assert!(config_covers(
        Some(&cur),
        &desired_config(&[familiar(), familiar()]).unwrap()
    ));
    assert!(!config_covers(
        Some(&cur),
        &desired_config(&[luna(), familiar(), familiar()]).unwrap()
    ));
    assert!(!config_covers(
        Some(&cur),
        &desired_config(&[riko()]).unwrap()
    ));
    assert!(!config_covers(None, &desired_config(&[luna()]).unwrap()));
}

#[test]
fn restart_config_keeps_surviving_adapters_order_and_drops_unwanted() {
    let cur = Config {
        adapters: vec!["/a".into(), "/b".into()],
        slots: 2,
        ctx_per_slot: 10,
        context: 20,
    };
    let want = Config {
        adapters: vec!["/c".into(), "/b".into()],
        slots: 3,
        ctx_per_slot: 8,
        context: 24,
    };
    let r = restart_config(Some(&cur), &want);
    assert_eq!(r.adapters.join(","), "/b,/c");
    assert_eq!(r.context, 24);
    assert_eq!(restart_config(None, &want).adapters, want.adapters);
}

// ── per-request selection ──

#[test]
fn member_adapter_at_its_scale_every_other_id_explicitly_zero() {
    let server = ["/m/luna-f16.gguf".to_owned(), "/m/riko-f16.gguf".to_owned()];
    assert_eq!(
        selection_json(&selection_for(&server, &profile_adapters(&luna()).unwrap())),
        r#"[{"id":0,"scale":1.0},{"id":1,"scale":0.0}]"#
    );
    assert_eq!(
        selection_json(&selection_for(&server, &profile_adapters(&riko()).unwrap())),
        r#"[{"id":0,"scale":0.0},{"id":1,"scale":0.8}]"#
    );
}

#[test]
fn no_lora_member_all_zeros_never_an_empty_list() {
    let sel = selection_for(
        &["/m/luna-f16.gguf".to_owned()],
        &profile_adapters(&familiar()).unwrap(),
    );
    assert_eq!(sel, [(0, 0.0)]);
    let parsed: Value = serde_json::from_str(&selection_json(&sel)).unwrap();
    assert_eq!(parsed[0]["id"], 0);
    assert_eq!(selection_json(&[]), "[]");
}

#[test]
fn injectable_endpoints_generation_posts_only() {
    assert!(is_injectable("POST", "/v1/chat/completions"));
    assert!(is_injectable("POST", "/completion?x=1"));
    assert!(is_injectable("POST", "/v1/embeddings"));
    assert!(is_injectable("POST", "/infill"));
    assert!(!is_injectable("GET", "/v1/chat/completions"));
    assert!(!is_injectable("POST", "/tokenize"));
    assert!(!is_injectable("POST", "/apply-template"));
    assert_eq!(strip_query("/a?b=c"), "/a");
    for path in INJECT_PATHS {
        assert!(is_injectable("POST", path));
    }
}

#[test]
fn refused_on_member_ports_global_adapter_scales_slot_save_restore() {
    assert!(blocked_reason("POST", "/lora-adapters").is_some());
    assert!(blocked_reason("POST", "/slots/0?action=restore").is_some());
    assert_eq!(blocked_reason("GET", "/lora-adapters"), None);
    assert_eq!(blocked_reason("GET", "/slots"), None);
    assert_eq!(blocked_reason("POST", "/completion"), None);
    assert!(
        blocked_reason("POST", "/lora-adapters?x")
            .unwrap()
            .starts_with("POST /lora-adapters is disabled")
    );
}

#[test]
fn inject_appended_as_the_last_key_bytes_kept() {
    let sel = r#"[{"id":0,"scale":0.0}]"#;
    let out = inject_lora(
        "{\"prompt\":\"héllo\",\"lora\":[{\"id\":0,\"scale\":1}]}\n".as_bytes(),
        sel,
    );
    assert_eq!(
        String::from_utf8(out.unwrap()).unwrap(),
        format!("{{\"prompt\":\"héllo\",\"lora\":[{{\"id\":0,\"scale\":1}}],\"lora\":{sel}}}")
    );
    assert_eq!(
        inject_lora(b"{}", sel).unwrap(),
        format!("{{\"lora\":{sel}}}").into_bytes()
    );
    assert_eq!(
        inject_lora(b"  { \"a\" : 1 }  ", sel).unwrap(),
        format!("{{ \"a\" : 1 ,\"lora\":{sel}}}").into_bytes()
    );
    assert_eq!(
        inject_lora(b" { } ", sel).unwrap(),
        format!("{{\"lora\":{sel}}}").into_bytes()
    );
}

#[test]
fn inject_non_object_bodies_are_left_alone() {
    assert_eq!(inject_lora(b"[1,2]", "[]"), None);
    assert_eq!(inject_lora(b"not json", "[]"), None);
    assert_eq!(inject_lora(b"{broken", "[]"), None);
    assert_eq!(inject_lora(b"", "[]"), None);
    assert_eq!(inject_lora(b"{\"a\":1}{}", "[]"), None);
    assert_eq!(inject_lora(b"{\"s\":\"\\ud800\"}", "[]"), None);
    assert_eq!(inject_lora(b"{\"a\":\"\xff\"}", "[]"), None);
}

#[test]
fn alias_rewrite_v1_models_models_props() {
    assert!(is_alias_rewrite("GET", "/v1/models"));
    assert!(is_alias_rewrite("GET", "/props"));
    assert!(is_alias_rewrite("GET", "/models?x"));
    assert!(!is_alias_rewrite("POST", "/props"));
    let m = rewrite_alias_json(
        "/v1/models",
        r#"{"object":"list","data":[{"id":"/m/b4.gguf","owned_by":"llamacpp"}],"models":[{"name":"/m/b4.gguf","model":"/m/b4.gguf"}]}"#,
        "riko-9b-distill",
    )
    .unwrap();
    // Member order is kept; only the named fields change.
    assert_eq!(
        m,
        r#"{"object":"list","data":[{"id":"riko-9b-distill","owned_by":"llamacpp"}],"models":[{"name":"riko-9b-distill","model":"riko-9b-distill"}]}"#
    );
    let p = rewrite_alias_json("/props", r#"{"model_alias":"x","n_ctx":4}"#, "luna").unwrap();
    assert_eq!(p, r#"{"model_alias":"luna","n_ctx":4}"#);
    assert_eq!(rewrite_alias_json("/v1/models", "nope", "a"), None);
    assert_eq!(rewrite_alias_json("/props", r#"{"n_ctx":4}"#, "a"), None);
    assert_eq!(rewrite_alias_json("/v1/models", r#"[1]"#, "a"), None);
    // Re-serialized in Hemlock spelling: integral floats lose ".0".
    assert_eq!(
        rewrite_alias_json(
            "/props",
            r#"{ "model_alias" : "x", "f": 2.0, "g": 0.5 }"#,
            "a\"b"
        )
        .unwrap(),
        r#"{"model_alias":"a\"b","f":2,"g":0.5}"#
    );
}

// ── shared server profile ──

#[test]
fn all_adapters_at_global_scale_zero_cache_ram_off_loopback_summed_size() {
    let cfg = desired_config(&[luna(), familiar()]).unwrap();
    let text = shared_server_profile(
        &familiar(),
        familiar_stored(),
        &cfg,
        "spark",
        "spark#abc",
        true,
        "/m/b4.gguf",
    )
    .unwrap();
    let p: Value = serde_json::from_str(&text).unwrap();
    assert!(is_shared_server_profile(&p));
    assert!(!is_sharing_profile(&p));
    assert_eq!(p["intent"]["context"], 131072);
    assert_eq!(p["intent"]["parallel_slots"], 4);
    assert_eq!(p["intent"]["gpu_layers"], 99);
    let flags: Vec<&str> = p["extra_flags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    assert_eq!(
        flags.join(" "),
        "--jinja --lora-scaled /m/luna-f16.gguf:0 --cache-ram 0"
    );
    assert_eq!(p["bind_host"], "127.0.0.1");
    assert_eq!(p["__shared_server"]["key"], "spark#abc");
    let sc = server_config(&p).unwrap();
    assert_eq!(sc.slots, 4);
    assert_eq!(sc.adapters.join(","), "/m/luna-f16.gguf");
    // Exact stored bytes: base intent order (minus context/slots), then the sizes.
    assert_eq!(
        text,
        concat!(
            r#"{"binary":"llama-server","intent":{"gpu_layers":99,"flash_attention":true,"context":131072,"parallel_slots":4},"#,
            r#""extra_flags":["--jinja","--lora-scaled","/m/luna-f16.gguf:0","--cache-ram","0"],"context":131072,"#,
            r#""kv_type":null,"bind_host":"127.0.0.1","__shared_server":{"group":"spark","key":"spark#abc","#,
            r#""signature":"intent{flash_attention=true;gpu_layers=99} flags[--jinja]","model_path":"/m/b4.gguf","#,
            r#""adapters":["/m/luna-f16.gguf"],"slots":4,"ctx_per_slot":32768,"context":131072,"cache_ram_off":true}}"#
        )
    );
}

#[test]
fn no_cache_ram_on_builds_that_dont_have_it() {
    let cfg = desired_config(&[familiar()]).unwrap();
    let text = shared_server_profile(
        &familiar(),
        familiar_stored(),
        &cfg,
        "spark",
        "k",
        false,
        "/m",
    )
    .unwrap();
    let p: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(p["extra_flags"], json!(["--jinja"]));
    assert_eq!(p["__shared_server"]["cache_ram_off"], false);
    assert_eq!(server_config(&json!({"binary": "llama-server"})), None);
}

#[test]
fn hemlock_concat_and_conversions() {
    assert_eq!(concat(&json!(1.0)), "1.0");
    assert_eq!(concat(&json!(0.8)), "0.8");
    assert_eq!(concat(&json!(1e20)), "1e+20");
    assert_eq!(concat(&json!(0.1 + 0.2)), "0.3");
    assert_eq!(concat(&json!(7)), "7");
    assert_eq!(concat(&json!(null)), "null");
    assert_eq!(
        concat(&json!({"b": 1.0, "a": [true]})),
        r#"{"a":[true],"b":1}"#
    );
    assert_eq!(to_i32(&json!("8")).unwrap(), 8);
    assert_eq!(to_i32(&json!(-2.9)).unwrap(), -2);
    assert!(to_i32(&json!(null)).is_err());
    assert_eq!(to_f64(&json!("0.5")).unwrap(), 0.5);
    assert_eq!(trim(" \t a \x0b\n"), "a");
}

/// Review r31 M1: the policy sees the path cpp-httplib routes, not the raw
/// percent-encoded target.
#[test]
fn encoded_member_paths_are_classified_as_llama_server_routes_them() {
    for target in [
        "/lora%2Dadapters",
        "/lora%2dadapters",
        "/%6Cora-adapters",
        "/lora%u002Dadapters",
        "/lora-adapters%3F?x=1",
    ] {
        assert!(path_is_encoded(target), "{target}");
    }
    // Single and lowercase-hex encodings classify as the decoded route.
    assert!(blocked_reason("POST", "/lora%2Dadapters").is_some());
    assert!(blocked_reason("POST", "/lora%2dadapters?x=1").is_some());
    assert!(blocked_reason("POST", "/slots%2F0").is_some());
    assert!(blocked_reason("POST", "/%73lots/0").is_some());
    assert!(is_injectable("POST", "/v1/chat/completion%73"));
    assert!(is_injectable("POST", "/v1%2Fchat%2Fcompletions"));
    assert!(is_injectable("POST", "/completion%u0073?stream=1"));
    assert!(is_alias_rewrite("GET", "/v1/model%73"));
    // Decoded once, like httplib: `%252D` routes as `/lora%2Dadapters`
    // (no handler), but it is still refused because decoding changes it.
    assert_eq!(routed_path("/lora%252Dadapters"), b"/lora%2Dadapters");
    assert!(path_is_encoded("/lora%252Dadapters"));
    // `+` is literal in a path; an encoded `?` stays in the path.
    assert_eq!(routed_path("/a+b?c+d"), b"/a+b");
    assert!(!path_is_encoded("/a+b?c%2Dd"));
    assert_eq!(routed_path("/completion%3Fx"), b"/completion?x");
    assert!(!is_injectable("POST", "/completion%3Fx"));
    // Escapes httplib keeps as written: not encoded, nothing to refuse.
    for target in ["/a%", "/a%2", "/a%zz", "/a%u12", "/a%uD800", "/a%u+123"] {
        assert_eq!(routed_path(target), target.as_bytes(), "{target}");
        assert!(!path_is_encoded(target), "{target}");
    }
    // %uXXXX → UTF-8, as httplib's to_utf8.
    assert_eq!(routed_path("/%u00e9%uFFFD"), "/é\u{FFFD}".as_bytes());
    assert_eq!(routed_path("/%FF"), b"/\xff");
    // Trailing slash and `//` are different literal routes in httplib.
    assert_eq!(blocked_reason("POST", "/lora-adapters/"), None);
    assert!(!is_injectable("POST", "//v1/chat/completions"));
}
