//! v0.9.7 `agent/lora_share.hml`: the pure (no I/O) half of shared-base
//! LoRA serving. Several `llama-server` profiles that opt in with
//! `share_group` join ONE internal llama-server per (group, base model,
//! server settings, GPU set) with every member's adapters loaded at global
//! scale 0; each member keeps its own port, where the agent's proxy
//! (`lora_proxy.rs`) selects the member's adapter per request.
//!
//! Values follow the release's Hemlock semantics: `"" + v` coercion,
//! `i32()`/`f64()` conversions, insertion-ordered objects (the stored
//! profile text supplies member order) and Hemlock `stringify` spelling.

use crate::profile::{
    concat_float, hemlock_json, object_fields, storage_float, validate_legacy_json,
};
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::fmt::Write;

// ── Hemlock value semantics ─────────────────────────────────────────

/// Hemlock `stringify` of a decoded value. Object members are emitted in
/// key order (decoded values carry no member order; callers that need the
/// original order work from the stored text instead).
pub fn stringify(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, &mut out);
    out
}

fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Number(number) if number.is_f64() => {
            out.push_str(&storage_float(number.as_f64().unwrap_or_default()));
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index != 0 {
                    out.push(',');
                }
                write!(out, "{}:", Value::String(key.clone())).unwrap();
                write_value(item, out);
            }
            out.push('}');
        }
        other => write!(out, "{other}").unwrap(),
    }
}

/// Hemlock `"" + value`.
pub fn concat(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) if number.is_f64() => concat_float(number.as_f64().unwrap_or(0.0)),
        Value::Number(number) => number.to_string(),
        other => stringify(other),
    }
}

/// Hemlock `i32(value)`: numbers truncate, numeric strings parse.
/// Conversion error texts are this runtime's (the release's are its own).
pub fn to_i32(value: &Value) -> Result<i64, String> {
    match value {
        Value::Number(number) => Ok(number
            .as_i64()
            .unwrap_or_else(|| number.as_f64().unwrap_or(0.0).trunc() as i64)),
        Value::Bool(flag) => Ok(i64::from(*flag)),
        Value::String(text) => {
            let trimmed = text.trim();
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
                .ok_or_else(|| format!("Cannot parse '{text}' as integer"))
        }
        _ => Err("Cannot convert type to target type".to_owned()),
    }
}

/// Hemlock `f64(value)`.
pub fn to_f64(value: &Value) -> Result<f64, String> {
    match value {
        Value::Number(number) => Ok(number.as_f64().unwrap_or(0.0)),
        Value::Bool(flag) => Ok(if *flag { 1.0 } else { 0.0 }),
        Value::String(text) => text
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("Cannot parse '{text}' as number")),
        _ => Err("Cannot convert type to target type".to_owned()),
    }
}

/// Hemlock `string.trim()` (ASCII whitespace, including vertical tab).
pub fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b')
}

fn trim_bytes(bytes: &[u8]) -> &[u8] {
    let space = |b: &u8| b.is_ascii_whitespace() || *b == 0x0b;
    let start = bytes.iter().position(|b| !space(b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !space(b))
        .map_or(start, |i| i + 1);
    &bytes[start..end.max(start)]
}

// ── profile inspection ──────────────────────────────────────────────

/// `is_sharing_profile`: a llama-server (or binary-less) profile with a
/// non-empty `share_group`.
pub fn is_sharing_profile(profile: &Value) -> bool {
    if !profile.is_object() {
        return false;
    }
    let binary = &profile["binary"];
    if !binary.is_null() && binary != "llama-server" {
        return false;
    }
    let group = &profile["share_group"];
    !group.is_null() && !concat(group).is_empty()
}

/// `is_shared_server_profile`: synthesized by the agent for a shared server.
pub fn is_shared_server_profile(profile: &Value) -> bool {
    profile.is_object() && !profile["__shared_server"].is_null()
}

/// `valid_group_name`: `[a-z0-9._-]{1,63}`.
pub fn valid_group_name(group: &Value) -> bool {
    let Some(group) = group.as_str() else {
        return false;
    };
    !group.is_empty()
        && group.len() <= 63
        && group.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.')
        })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Adapter {
    pub path: String,
    pub scale: f64,
}

fn check_adapter_path(path: &Value) -> Result<&str, String> {
    let Some(text) = path.as_str().filter(|p| !p.is_empty()) else {
        return Err("lora: adapter path must be a non-empty string".to_owned());
    };
    if text.contains([',', ':']) {
        return Err(format!(
            "lora: adapter path '{text}' contains ',' or ':' which llama-server \
             can't parse in --lora/--lora-scaled; rename or symlink it"
        ));
    }
    Ok(text)
}

fn add_adapter(out: &mut Vec<Adapter>, path: &Value, scale: &Value) -> Result<(), String> {
    let path = check_adapter_path(path)?;
    let scale = if scale.is_null() { 1.0 } else { to_f64(scale)? };
    if out.iter().any(|a| a.path == path) {
        return Err(format!(
            "lora: adapter '{path}' listed twice for one profile"
        ));
    }
    out.push(Adapter {
        path: path.to_owned(),
        scale,
    });
    Ok(())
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

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Split {
    pub common: Vec<String>,
    pub adapters: Vec<Adapter>,
    pub alias: Option<String>,
}

fn flag_list(flags: &Value) -> Result<Vec<String>, String> {
    match flags {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => Ok(items.iter().map(concat).collect()),
        // The release indexes any value; Rust refuses non-array flags.
        _ => Err("extra_flags must be an array (Rust agent)".to_owned()),
    }
}

/// `split_extra_flags`: what the shared server keeps (common), the
/// adapters a profile asked for, and its first `-a`/`--alias` name.
pub fn split_extra_flags(flags: &Value) -> Result<Split, String> {
    let flags = flag_list(flags)?;
    let mut split = Split::default();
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
            match flag {
                "--lora" => {
                    for path in value.split(',') {
                        let path = trim(path);
                        if !path.is_empty() {
                            add_adapter(
                                &mut split.adapters,
                                &Value::from(path),
                                &Value::from(1.0),
                            )?;
                        }
                    }
                }
                "--lora-scaled" => {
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
                        let scale = Value::from(to_f64(&Value::from(parts[1]))?);
                        add_adapter(&mut split.adapters, &Value::from(parts[0]), &scale)?;
                    }
                }
                "-a" | "--alias" if split.alias.is_none() => {
                    let first = trim(value.split(',').next().unwrap_or_default());
                    if !first.is_empty() {
                        split.alias = Some(first.to_owned());
                    }
                }
                _ => {}
            }
            i += 2;
            continue;
        }
        split.common.push(flags[i].clone());
        i += 1;
    }
    Ok(split)
}

/// `profile_adapters`: the `lora` field (path, list of paths, or list of
/// `{ path, scale }`), then any `--lora` / `--lora-scaled` extra flags.
pub fn profile_adapters(profile: &Value) -> Result<Vec<Adapter>, String> {
    let mut out = Vec::new();
    match &profile["lora"] {
        Value::Null => {}
        Value::String(_) => add_adapter(&mut out, &profile["lora"], &Value::from(1.0))?,
        Value::Array(entries) => {
            for entry in entries {
                match entry {
                    Value::String(_) => add_adapter(&mut out, entry, &Value::from(1.0))?,
                    Value::Object(_) => add_adapter(&mut out, &entry["path"], &entry["scale"])?,
                    _ => return Err("lora: entries must be paths or { path, scale }".to_owned()),
                }
            }
        }
        _ => {
            return Err(
                "lora: must be a path, a list of paths, or a list of { path, scale }".to_owned(),
            );
        }
    }
    for adapter in split_extra_flags(&profile["extra_flags"])?.adapters {
        add_adapter(
            &mut out,
            &Value::from(adapter.path),
            &Value::from(adapter.scale),
        )?;
    }
    Ok(out)
}

/// `profile_alias`: the member's `-a` name, if any.
pub fn profile_alias(profile: &Value) -> Result<Option<String>, String> {
    Ok(split_extra_flags(&profile["extra_flags"])?.alias)
}

pub fn member_slots(profile: &Value) -> Result<i64, String> {
    let slots = &profile["intent"]["parallel_slots"];
    if slots.is_null() {
        return Err("sharing profile needs intent.parallel_slots".to_owned());
    }
    let slots = to_i32(slots)?;
    if slots < 1 {
        return Err("intent.parallel_slots must be >= 1".to_owned());
    }
    Ok(slots)
}

/// Per-slot context, rounded up so no member gets less than it would alone.
pub fn member_ctx_per_slot(profile: &Value) -> Result<i64, String> {
    let context = &profile["intent"]["context"];
    if context.is_null() {
        return Err("sharing profile needs intent.context".to_owned());
    }
    let context = to_i32(context)?;
    let slots = member_slots(profile)?;
    // Hemlock divides as floating point, then i32() truncates.
    Ok(((context + slots - 1) as f64 / slots as f64).trunc() as i64)
}

/// `sharing_profile_error`: why a sharing profile can't share, or None.
pub fn sharing_profile_error(profile: &Value) -> Option<String> {
    if !is_sharing_profile(profile) {
        return None;
    }
    if !valid_group_name(&profile["share_group"]) {
        return Some("share_group must match [a-z0-9._-]{1,63}".to_owned());
    }
    member_ctx_per_slot(profile)
        .and_then(|_| profile_adapters(profile))
        .err()
}

// ── compatibility ───────────────────────────────────────────────────

/// `compat_signature`: every intent except context/parallel_slots (sorted)
/// and every extra flag except adapters/alias.
pub fn compat_signature(profile: &Value) -> Result<String, String> {
    let mut parts = Vec::new();
    match &profile["intent"] {
        Value::Null => {}
        Value::Object(intent) => {
            // serde_json maps iterate in byte order, as Hemlock's sort().
            for (key, value) in intent {
                if key != "context" && key != "parallel_slots" {
                    parts.push(format!("{key}={}", concat(value)));
                }
            }
        }
        _ => return Err("intent must be an object (Rust agent)".to_owned()),
    }
    let split = split_extra_flags(&profile["extra_flags"])?;
    Ok(format!(
        "intent{{{}}} flags[{}]",
        parts.join(";"),
        split.common.join(" ")
    ))
}

/// `share_key`: `group#` + the first 12 hex digits of
/// sha256(model path, signature, GPU set).
pub fn share_key(
    group: &str,
    model_path: &str,
    profile: &Value,
    gpus: &[u32],
) -> Result<String, String> {
    let gpus: Vec<String> = gpus.iter().map(u32::to_string).collect();
    let signature = format!(
        "{model_path}\n{}\n{}",
        compat_signature(profile)?,
        gpus.join(",")
    );
    let digest = Sha256::digest(signature.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{group}#{}", &hex[..12]))
}

// ── sizing ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Config {
    pub adapters: Vec<String>,
    pub slots: i64,
    pub ctx_per_slot: i64,
    pub context: i64,
}

/// `desired_config`: slots summed, per-slot context = max, adapters in
/// first-seen order (existing ids stay stable across joins).
pub fn desired_config(members: &[Value]) -> Result<Config, String> {
    let mut config = Config::default();
    for member in members {
        config.slots += member_slots(member)?;
        config.ctx_per_slot = config.ctx_per_slot.max(member_ctx_per_slot(member)?);
        for adapter in profile_adapters(member)? {
            if !config.adapters.contains(&adapter.path) {
                config.adapters.push(adapter.path);
            }
        }
    }
    config.context = config.ctx_per_slot * config.slots;
    Ok(config)
}

/// `config_covers`: the running server already has every adapter and at
/// least as many slots and per-slot context.
pub fn config_covers(current: Option<&Config>, want: &Config) -> bool {
    let Some(current) = current else {
        return false;
    };
    want.adapters.iter().all(|a| current.adapters.contains(a))
        && current.slots >= want.slots
        && current.ctx_per_slot >= want.ctx_per_slot
}

/// `restart_config`: surviving adapters keep their ids, new ones append.
pub fn restart_config(current: Option<&Config>, want: &Config) -> Config {
    let mut adapters: Vec<String> = current
        .map(|c| {
            c.adapters
                .iter()
                .filter(|a| want.adapters.contains(a))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    for adapter in &want.adapters {
        if !adapters.contains(adapter) {
            adapters.push(adapter.clone());
        }
    }
    Config {
        adapters,
        slots: want.slots,
        ctx_per_slot: want.ctx_per_slot,
        context: want.ctx_per_slot * want.slots,
    }
}

// ── per-request selection ───────────────────────────────────────────

/// `selection_for`: every loaded adapter, the member's at its scale and all
/// others explicitly 0 (an empty list would mean "global scales").
pub fn selection_for(server_adapters: &[String], member: &[Adapter]) -> Vec<(usize, f64)> {
    server_adapters
        .iter()
        .enumerate()
        .map(|(id, path)| {
            let scale = member
                .iter()
                .rev()
                .find(|m| &m.path == path)
                .map_or(0.0, |m| m.scale);
            (id, scale)
        })
        .collect()
}

pub fn selection_json(selection: &[(usize, f64)]) -> String {
    let parts: Vec<String> = selection
        .iter()
        .map(|(id, scale)| format!("{{\"id\":{id},\"scale\":{}}}", concat_float(*scale)))
        .collect();
    format!("[{}]", parts.join(","))
}

pub const ENCODED_PATH: &str = "percent-encoded request paths are refused on a shared-LoRA member \
     port: llama-server routes the decoded path, so the member's policy could not see it";

const INJECT_PATHS: [&str; 16] = [
    "/completion",
    "/completions",
    "/v1/completions",
    "/chat/completions",
    "/v1/chat/completions",
    "/responses",
    "/v1/responses",
    "/v1/messages",
    "/infill",
    "/embedding",
    "/embeddings",
    "/v1/embeddings",
    "/rerank",
    "/reranking",
    "/v1/rerank",
    "/v1/reranking",
];

pub fn strip_query(target: &str) -> &str {
    target.split_once('?').map_or(target, |(path, _)| path)
}

/// The path llama-server routes on: cpp-httplib 0.62.0 (vendored in
/// llama.cpp as `vendor/cpp-httplib/httplib.cpp`) splits the target at the
/// first `?` (`Server::parse_request_line`, `detail::divide`) and then runs
/// `decode_path_component` on the left part, which:
/// - turns `%XX` (two hex digits, either case) into that byte,
/// - turns `%uXXXX` (four hex digits) into its UTF-8 bytes, except the
///   surrogates D800-DFFF (`to_utf8` returns 0), which stay as written,
/// - keeps any other `%` as is, and decodes exactly once (`%252D` → `%2D`),
/// - leaves `+` alone (it is a space only in the query).
///
/// Routes are then compared literally (`PathParamsMatcher::match`:
/// `request.path == pattern()`, or fragment-wise for `/slots/:id_slot`), so
/// `/lora-adapters/` and `//lora-adapters` are not routed to the handler.
pub fn routed_path(target: &str) -> Vec<u8> {
    let raw = strip_query(target).as_bytes();
    let hex = |at: usize, count: usize| -> Option<u32> {
        let digits = raw.get(at..at + count)?;
        digits.iter().try_fold(0u32, |value, &d| {
            Some(value * 16 + char::from(d).to_digit(16)?)
        })
    };
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 1 < raw.len() {
            if raw[i + 1] == b'u' {
                if let Some(c) = hex(i + 2, 4).and_then(char::from_u32) {
                    let mut buf = [0; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                    i += 6;
                    continue;
                }
            } else if let Some(byte) = hex(i + 1, 2) {
                out.push(byte as u8);
                i += 3;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

/// True when llama-server would route a different path than the bytes the
/// member proxy sees. The proxy refuses such requests (400): every policy
/// check then runs on exactly the path llama-server routes, so no spelling
/// of `/lora-adapters`, `/slots/*` or a generation path (single, double or
/// lowercase-hex encoding, encoded `/` or `?`) can bypass the 403 or the
/// adapter pin. No llama-server route contains a `%`, so nothing a client
/// legitimately needs is lost.
pub fn path_is_encoded(target: &str) -> bool {
    routed_path(target) != strip_query(target).as_bytes()
}

/// Generation POSTs whose JSON body gets the member's selection.
pub fn is_injectable(method: &str, target: &str) -> bool {
    let path = routed_path(target);
    method == "POST" && INJECT_PATHS.iter().any(|p| p.as_bytes() == path)
}

/// Requests a member port refuses: server-global state.
pub fn blocked_reason(method: &str, target: &str) -> Option<&'static str> {
    let path = routed_path(target);
    if method == "POST" && path == b"/lora-adapters" {
        return Some(
            "POST /lora-adapters is disabled on a shared-LoRA member port: the adapter scales \
             are server-wide; the member's adapter is selected per request",
        );
    }
    if method == "POST" && path.starts_with(b"/slots") {
        return Some(
            "slot save/restore/erase is disabled on a shared-LoRA member port: slots are \
             shared between members with different adapters",
        );
    }
    None
}

/// Responses rewritten to the member's alias.
pub fn is_alias_rewrite(method: &str, target: &str) -> bool {
    method == "GET"
        && matches!(
            &routed_path(target)[..],
            b"/v1/models" | b"/models" | b"/props"
        )
}

/// Hemlock `parse(text)`: accepted when the text is one JSON value Hemlock
/// would decode (strings validated; numbers as Rust can carry them).
fn hemlock_parse(text: &str) -> Option<&RawValue> {
    let raw: &RawValue = serde_json::from_str(text).ok()?;
    validate_legacy_json(raw).ok()?;
    Some(raw)
}

/// `inject_lora`: append the selection as the LAST key of a JSON-object
/// body (llama-server keeps the last duplicate, so a client `lora` is
/// overridden); the client's bytes are otherwise kept. None: not an object.
pub fn inject_lora(body: &[u8], selection: &str) -> Option<Vec<u8>> {
    let trimmed = trim_bytes(body);
    if trimmed.len() < 2 || trimmed[0] != b'{' || trimmed[trimmed.len() - 1] != b'}' {
        return None;
    }
    let text = std::str::from_utf8(trimmed).ok()?;
    let raw = hemlock_parse(text)?;
    let empty = object_fields(raw.get()).ok()?.is_empty();
    let mut out = Vec::with_capacity(trimmed.len() + selection.len() + 10);
    if empty {
        out.extend_from_slice(b"{\"lora\":");
    } else {
        out.extend_from_slice(&trimmed[..trimmed.len() - 1]);
        out.extend_from_slice(b",\"lora\":");
    }
    out.extend_from_slice(selection.as_bytes());
    out.push(b'}');
    Some(out)
}

/// An ordered JSON tree whose leaves are already in Hemlock spelling.
enum Node {
    Object(Vec<(String, Node)>),
    Array(Vec<Node>),
    Leaf(String),
}

impl Node {
    fn read(raw: &RawValue) -> serde_json::Result<Self> {
        let json = raw.get();
        Ok(match json.as_bytes()[0] {
            b'{' => Node::Object(
                object_fields(json)?
                    .into_iter()
                    .map(|(key, value)| Ok((key, Node::read(value)?)))
                    .collect::<serde_json::Result<_>>()?,
            ),
            b'[' => Node::Array(
                serde_json::from_str::<Vec<&RawValue>>(json)?
                    .into_iter()
                    .map(Node::read)
                    .collect::<serde_json::Result<_>>()?,
            ),
            _ => Node::Leaf(json.to_owned()),
        })
    }

    fn write(&self, out: &mut String) {
        match self {
            Node::Object(members) => {
                out.push('{');
                for (index, (key, value)) in members.iter().enumerate() {
                    if index != 0 {
                        out.push(',');
                    }
                    write!(out, "{}:", Value::String(key.clone())).unwrap();
                    value.write(out);
                }
                out.push('}');
            }
            Node::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Node::Leaf(text) => out.push_str(text),
        }
    }

    fn member(&mut self, key: &str) -> Option<&mut Node> {
        match self {
            // Hemlock lookups see the first member with the key.
            Node::Object(members) => members.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn set_if_present(&mut self, key: &str, leaf: &str) -> bool {
        match self.member(key) {
            Some(value) => {
                *value = Node::Leaf(leaf.to_owned());
                true
            }
            None => false,
        }
    }
}

/// `rewrite_alias_json`: name `alias` in a /v1/models, /models or /props
/// body, re-serialized as Hemlock does. None: nothing to rewrite / not JSON.
pub fn rewrite_alias_json(target: &str, body: &str, alias: &str) -> Option<String> {
    let raw = hemlock_parse(body)?;
    let normalized = hemlock_json(raw).ok()?;
    let normalized: &RawValue = serde_json::from_str(&normalized).ok()?;
    let mut root = Node::read(normalized).ok()?;
    if !matches!(root, Node::Object(_)) {
        return None;
    }
    let leaf = Value::String(alias.to_owned()).to_string();
    let mut changed = false;
    if strip_query(target) == "/props" {
        changed |= root.set_if_present("model_alias", &leaf);
    } else {
        if let Some(Node::Array(items)) = root.member("data") {
            for item in items {
                if matches!(item, Node::Object(_)) {
                    changed |= item.set_if_present("id", &leaf);
                }
            }
        }
        if let Some(Node::Array(items)) = root.member("models") {
            for item in items {
                if matches!(item, Node::Object(_)) {
                    changed |= item.set_if_present("name", &leaf);
                    changed |= item.set_if_present("model", &leaf);
                }
            }
        }
    }
    if !changed {
        return None;
    }
    let mut out = String::new();
    root.write(&mut out);
    Some(out)
}

// ── shared server profile ───────────────────────────────────────────

/// `shared_server_profile`, as the stored (Hemlock-serialized) JSON text.
/// `base_stored` is the base profile's stored text: it supplies the intent
/// member order and spellings that the release's object keeps.
pub fn shared_server_profile(
    base: &Value,
    base_stored: &str,
    config: &Config,
    group: &str,
    key: &str,
    cache_ram: bool,
    model_path: &str,
) -> Result<String, String> {
    let bad = |_| "profile must be a JSON object".to_owned();
    let fields = object_fields(base_stored).map_err(bad)?;
    let field = |name: &str| fields.iter().rfind(|(k, _)| k == name).map(|(_, v)| *v);
    let string = |text: &str| Value::String(text.to_owned()).to_string();

    let mut out = String::from("{\"binary\":\"llama-server\",\"intent\":{");
    let mut first = true;
    if let Some(intent) = field("intent").filter(|raw| raw.get() != "null") {
        if !intent.get().starts_with('{') {
            return Err("intent must be an object (Rust agent)".to_owned());
        }
        for (name, value) in object_fields(intent.get()).map_err(bad)? {
            if name == "context" || name == "parallel_slots" {
                continue;
            }
            if !first {
                out.push(',');
            }
            first = false;
            write!(out, "{}:{}", string(&name), value.get()).unwrap();
        }
    }
    if !first {
        out.push(',');
    }
    write!(
        out,
        "\"context\":{},\"parallel_slots\":{}}},\"extra_flags\":[",
        config.context, config.slots
    )
    .unwrap();
    let mut flags = split_extra_flags(&base["extra_flags"])?.common;
    for adapter in &config.adapters {
        flags.push("--lora-scaled".to_owned());
        flags.push(format!("{adapter}:0"));
    }
    if cache_ram {
        flags.push("--cache-ram".to_owned());
        flags.push("0".to_owned());
    }
    let flags: Vec<String> = flags.iter().map(|f| string(f)).collect();
    out.push_str(&flags.join(","));
    let kv_type = field("kv_type").map_or("null", RawValue::get);
    let adapters: Vec<String> = config.adapters.iter().map(|a| string(a)).collect();
    write!(
        out,
        "],\"context\":{},\"kv_type\":{kv_type},\"bind_host\":\"127.0.0.1\",\"__shared_server\":{{\
         \"group\":{},\"key\":{},\"signature\":{},\"model_path\":{},\"adapters\":[{}],\
         \"slots\":{},\"ctx_per_slot\":{},\"context\":{},\"cache_ram_off\":{cache_ram}}}}}",
        config.context,
        string(group),
        string(key),
        string(&compat_signature(base)?),
        string(model_path),
        adapters.join(","),
        config.slots,
        config.ctx_per_slot,
        config.context,
    )
    .unwrap();
    Ok(out)
}

fn number(value: &Value) -> i64 {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|f| f.trunc() as i64))
        .unwrap_or(0)
}

/// `server_config`: the config a server row was started with.
pub fn server_config(server_profile: &Value) -> Option<Config> {
    let shared = &server_profile["__shared_server"];
    if shared.is_null() {
        return None;
    }
    let adapters = shared["adapters"]
        .as_array()
        .map(|items| items.iter().map(concat).collect())
        .unwrap_or_default();
    Some(Config {
        adapters,
        slots: number(&shared["slots"]),
        ctx_per_slot: number(&shared["ctx_per_slot"]),
        context: number(&shared["context"]),
    })
}

#[cfg(test)]
#[path = "lora_share_tests.rs"]
mod tests;
