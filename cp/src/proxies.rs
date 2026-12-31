//! Owner-agent proxies, following v0.9.7 `cp/cp.hml`:
//! `parse_node_lcpp_path` / `handle_node_llama_cpp`,
//! `handle_node_auto_restart`, `handle_kill_unmanaged_proxy`,
//! `handle_service_log`, `handle_scan_dirs_proxy` and
//! `handle_model_delete_proxy`.
//!
//! Each looks up the node's agent URL (404 when unknown or URL-less),
//! forwards one request and passes the agent's status and body through;
//! a transport failure is `502 agent unreachable: …`. The reply keeps the
//! agent's own `Content-Type` (fixed release defects C80, #22 #34: see
//! [`relay`]). Node ids and the
//! log's service id come from the path without its query (C79, #21); a
//! query is forwarded to the agent as v0.9.7 forwards it.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::App;
use crate::client;
use crate::hjson::HValue;
use crate::http::{Reply, Req};
use crate::hval::{HResult, bind, concat, opt};
use crate::profiles::parse_body;
use crate::registry::lookup_agent;
use crate::rpc;

fn unreachable(error: &str) -> Reply {
    Reply::value(
        502,
        &json!({"error": format!("agent unreachable: {error}")}),
    )
}

fn passthrough(result: Result<client::Response, String>) -> Reply {
    match result {
        Ok(response) => relay(response),
        Err(error) => unreachable(&error),
    }
}

/// An agent reply passed through by the CP: the agent's status and body
/// with [`relayed_content_type`]. Every CP route that answers with an
/// agent's body uses this; replies the CP builds itself keep their own
/// `application/json`.
pub fn relay(response: client::Response) -> Reply {
    let content_type = relayed_content_type(response.content_type.as_deref(), &response.body);
    let reply = Reply::json(response.status, response.body);
    match content_type {
        Some(content_type) => reply.header("content-type", content_type),
        None => reply,
    }
}

/// The `Content-Type` of a passed-through agent reply (fixed release
/// defects C80, #22 #34). v0.9.7 labels every pass-through
/// `application/json`, plain text included (#22), and the service-log
/// proxy `text/plain`, a JSON 404 included (#34).
///
/// - An empty body has none (as every CP reply).
/// - The agent's own type is relayed when it is JSON (`application/json`,
///   `application/*+json`) or `text/plain`, parameters kept.
/// - Otherwise (none sent, or a type a browser could run as active content
///   on the CP's origin, the dashboard's, such as `text/html`; C75 review)
///   it is sniffed from the body: JSON is `application/json`, anything else
///   `text/plain; charset=utf-8`.
pub fn relayed_content_type(declared: Option<&str>, body: &str) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    if let Some(declared) = declared.filter(|value| relayable(value)) {
        return Some(declared.to_owned());
    }
    Some(
        if serde_json::from_str::<Value>(body).is_ok() {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        }
        .to_owned(),
    )
}

/// A declared agent type the CP relays as it is: a JSON or plain-text
/// media type, in visible ASCII (a valid header value).
fn relayable(value: &str) -> bool {
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b == b'\t' || (0x20..0x7f).contains(&b))
    {
        return false;
    }
    let essence = value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    essence == "text/plain"
        || essence == "application/json"
        || essence
            .strip_prefix("application/")
            .is_some_and(|sub| sub.ends_with("+json") && sub.len() > "+json".len())
}

fn no_agent(label: &str, node: &str) -> Reply {
    Reply::value(
        404,
        &json!({"error": format!("no agent for {label}: {node}")}),
    )
}

fn agent_for(app: &App, node_id: &Value) -> HResult<Option<String>> {
    lookup_agent(&app.db(), &bind(node_id)?)
}

/// Engine install prefixes exposed by the agent (`agent/src/engine_install.rs`).
const ENGINE_PREFIXES: &[&str] = &["llama_cpp", "sd_cpp", "whisper_cpp", "piper_cpp"];

/// `/api/nodes/{id}/...` for every method but PATCH (and single-segment DELETE).
pub async fn node_subresource(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let path = req.route_path();
    for engine in ENGINE_PREFIXES {
        let marker = format!("/{engine}/");
        if path.contains(&marker) {
            return node_engine(app, req, engine).await;
        }
    }
    let rest = path.get("/api/nodes/".len()..).unwrap_or("");
    match rest.split_once('/') {
        Some((node_id, "auto-restart")) if !node_id.is_empty() => {
            node_auto_restart(app, req, node_id).await
        }
        Some((node_id, "rescan")) if !node_id.is_empty() => node_rescan(app, req, node_id).await,
        // No node id (v0.9.7's own 404 for a missing segment).
        None if rest == "auto-restart" => Ok(expected_auto_restart()),
        Some(("", "auto-restart")) => Ok(expected_auto_restart()),
        _ => Ok(Reply::json(404, r#"{"error":"not found"}"#)),
    }
}

fn expected_auto_restart() -> Reply {
    Reply::json(404, r#"{"error":"expected /api/nodes/{id}/auto-restart"}"#)
}

/// Parse `/api/nodes/{node_id}/{engine}/{action}` into `(node_id, action)`.
fn parse_node_engine_path(path: &str, engine: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("/api/nodes/")?;
    let (node_id, after) = rest.split_once('/')?;
    if node_id.is_empty() {
        return None;
    }
    let prefix = format!("{engine}/");
    let action = after.strip_prefix(&prefix)?;
    Some((node_id.to_owned(), action.to_owned()))
}

/// `parse_node_lcpp_path` of the path without its query: `(node_id,
/// action)` or `None`.
#[cfg_attr(not(test), allow(dead_code))]
fn parse_node_lcpp_path(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("/api/nodes/")?;
    let (node_id, after) = rest.split_once('/')?;
    let action = after.strip_prefix("llama_cpp/")?;
    Some((node_id.to_owned(), action.to_owned()))
}

/// `/api/nodes/{id}/{engine}/{action}`: proxies `GET installed`, `GET flavor`,
/// `POST install {tag, flavor}`, and `POST activate {tag}` for any supported
/// engine (`llama_cpp`, `sd_cpp`, `whisper_cpp`, `piper_cpp`) through to the
/// owning agent.
///
/// Fixed release defect C79 (#29) is preserved identically across all engines.
async fn node_engine(app: &Arc<App>, req: &Req, engine: &str) -> HResult<Reply> {
    let parsed = if engine == "llama_cpp" {
        parse_node_lcpp_path(req.route_path())
    } else {
        parse_node_engine_path(req.route_path(), engine)
    };
    let Some((node_id, action)) = parsed else {
        return Ok(Reply::value(
            404,
            &json!({"error": format!("expected /api/nodes/{{id}}/{engine}/{{action}}")}),
        ));
    };
    let Some(agent_url) = agent_for(app, &Value::String(node_id.clone()))? else {
        return Ok(no_agent("node_id", &node_id));
    };
    let body = match llama_cpp_body(req) {
        Ok(body) => body,
        Err(reply) => return Ok(reply),
    };
    let target = format!("{agent_url}/{engine}/{action}{}", req.query());
    let method = req.method.as_str();
    Ok(passthrough(match body {
        LcppBody::Object(object) => rpc::send_json(app, method, &target, &object).await,
        LcppBody::Raw(raw) => rpc::send_raw(app, method, &target, Some(raw)).await,
        LcppBody::None => rpc::send_raw(app, method, &target, None).await,
    }))
}

/// `POST /api/nodes/{id}/rescan`: trigger an immediate GGUF catalog rescan on
/// the owning agent (`POST {agent_url}/rescan`).
async fn node_rescan(app: &Arc<App>, req: &Req, node_id: &str) -> HResult<Reply> {
    if req.method != "POST" {
        return Ok(Reply::value(
            405,
            &json!({"error": format!(
                "method not allowed: {} /api/nodes/{{id}}/rescan; use POST",
                req.method
            )}),
        )
        .header("allow", "POST"));
    }
    let Some(agent_url) = agent_for(app, &Value::String(node_id.to_owned()))? else {
        return Ok(no_agent("node_id", node_id));
    };
    let body = HValue::Obj(Vec::new());
    Ok(passthrough(
        rpc::post_json(app, &format!("{agent_url}/rescan"), &body).await,
    ))
}

/// What the llama_cpp proxy sends on (C79, #29).
#[derive(Debug, PartialEq)]
enum LcppBody<'a> {
    /// A JSON object: re-serialized with `_auth_token` (as v0.9.7).
    Object(HValue),
    /// Any other JSON value, byte for byte.
    Raw(&'a str),
    /// Nothing: a GET or HEAD, or an empty body.
    None,
}

fn llama_cpp_body(req: &Req) -> Result<LcppBody<'_>, Reply> {
    if matches!(req.method.as_str(), "GET" | "HEAD") || req.body.is_empty() {
        return Ok(LcppBody::None);
    }
    match crate::hjson::parse_str(&req.body) {
        Ok(object @ HValue::Obj(_)) => Ok(LcppBody::Object(object)),
        Ok(_) => Ok(LcppBody::Raw(&req.body)),
        Err(error) => Err(Reply::value(
            400,
            &json!({"error": format!("bad json: {error}")}),
        )),
    }
}

/// `PUT /api/nodes/{id}/auto-restart {"auto_restart": true|false}`: the
/// dashboard's per-node toggle (and the documented curl), proxied to the
/// agent's `PUT /settings`; the node row follows a 2xx.
///
/// Fixed release defect C79 (#30). v0.9.7 takes any method and any path
/// containing `/auto-restart` after a node segment
/// (`/api/nodes/n1/x/auto-restart-y`), and enables only on a literal
/// `true`, so `{"auto_restart": 1}` disables. Here only that exact path
/// is the route ([`node_subresource`]); a method other than PUT is `405`
/// with `Allow: PUT` (no client sends another: a GET used to be `400 bad
/// json`, #70); a value that is not a JSON boolean, or a body that is not
/// an object, is a 400 naming what was expected, and the agent is not
/// called. A missing or `null` value keeps v0.9.7's 400.
async fn node_auto_restart(app: &Arc<App>, req: &Req, node_id: &str) -> HResult<Reply> {
    if req.method != "PUT" {
        return Ok(Reply::value(
            405,
            &json!({"error": format!(
                "method not allowed: {} /api/nodes/{{id}}/auto-restart; use PUT with {{\"auto_restart\": true|false}}",
                req.method
            )}),
        )
        .header("allow", "PUT"));
    }
    let Ok((_, payload)) = parse_body(&req.body) else {
        return Ok(Reply::json(400, r#"{"error":"bad json"}"#));
    };
    let on = match auto_restart_value(&payload) {
        Ok(on) => on,
        Err(reply) => return Ok(reply),
    };
    let Some(agent_url) = agent_for(app, &Value::String(node_id.to_owned()))? else {
        return Ok(no_agent("node_id", node_id));
    };
    let body = HValue::Obj(vec![("auto_restart".into(), HValue::Bool(on))]);
    match rpc::put_json(app, &format!("{agent_url}/settings"), &body).await {
        Ok(response) => {
            if rpc::is_2xx(&response) {
                app.db().execute(
                    "update nodes set auto_restart = ? where node_id = ?",
                    (i64::from(on), node_id),
                )?;
            }
            Ok(relay(response))
        }
        Err(error) => Ok(unreachable(&error)),
    }
}

/// The `auto_restart` of a toggle body (C79, #30): a JSON boolean, else a
/// 400 that says what is wanted.
fn auto_restart_value(payload: &Value) -> Result<bool, Reply> {
    let got = match payload {
        Value::Null => None,
        Value::Object(map) => map.get("auto_restart").filter(|v| !v.is_null()),
        _ => {
            return Err(Reply::value(
                400,
                &json!({"error": format!(
                    "body must be a JSON object {{\"auto_restart\": true|false}} (got {})",
                    json_kind(payload)
                )}),
            ));
        }
    };
    match got {
        None => Err(Reply::json(
            400,
            r#"{"error":"auto_restart (bool) required"}"#,
        )),
        Some(Value::Bool(on)) => Ok(*on),
        Some(other) => Err(Reply::value(
            400,
            &json!({"error": format!(
                "auto_restart must be a JSON boolean, true or false (got {})",
                json_kind(other)
            )}),
        )),
    }
}

/// A JSON value's kind, for error text.
fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// `POST /unmanaged/kill {node_id, pid}`.
pub async fn kill_unmanaged(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let (_, payload) = parse_body(&req.body)?;
    let (Some(pid), Some(node_id)) = (opt(&payload, "pid")?, opt(&payload, "node_id")?) else {
        return Ok(Reply::json(400, r#"{"error":"pid+node_id required"}"#));
    };
    let Some(agent_url) = agent_for(app, node_id)? else {
        return Ok(no_agent("node_id", &concat(node_id)));
    };
    let body = HValue::Obj(vec![("pid".into(), HValue::from_serde(pid))]);
    Ok(passthrough(
        rpc::post_json(app, &format!("{agent_url}/unmanaged/kill"), &body).await,
    ))
}

/// `GET /services/log/{node}/{id}`: the agent's log, relayed with the
/// agent's own content type (text/plain for a log, JSON for its 404 or
/// other errors; fixed release defect C80, #34: v0.9.7 labels every answer
/// `text/plain`).
pub async fn service_log(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let rest = req.route_path().get("/services/log/".len()..).unwrap_or("");
    let Some((node_id, id)) = rest.split_once('/').filter(|(node, _)| !node.is_empty()) else {
        return Ok(Reply::json(
            400,
            r#"{"error":"expected /services/log/{node}/{id}"}"#,
        ));
    };
    let Some(agent_url) = agent_for(app, &Value::String(node_id.to_owned()))? else {
        return Ok(no_agent("node", node_id));
    };
    Ok(
        match rpc::get(
            app,
            &format!("{agent_url}/services/log/{id}{}", req.query()),
        )
        .await
        {
            Ok(response) => relay(response),
            Err(error) => unreachable(&error),
        },
    )
}

/// `POST /api/scan-dirs {node_id, extra?}`: the catalog page's scan-dir
/// editor. With `extra` it saves (the agent's `POST /scan-dirs {extra}`),
/// without it it reads (`GET /scan-dirs`).
///
/// Fixed release defect C79 (#35): an `extra` of `null` is absent, so it
/// reads. v0.9.7 posts `{"extra": null}`, which both agents refuse (400
/// "extra (array of paths) required"): null never meant "save nothing".
pub async fn scan_dirs(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let (tree, payload) = parse_body(&req.body)?;
    let Some(node_id) = opt(&payload, "node_id")? else {
        return Ok(Reply::json(400, r#"{"error":"node_id required"}"#));
    };
    let Some(agent_url) = agent_for(app, node_id)? else {
        return Ok(no_agent("node_id", &concat(node_id)));
    };
    let url = format!("{agent_url}/scan-dirs");
    if let Some(extra) = tree.get("extra").filter(|extra| **extra != HValue::Null) {
        let body = HValue::Obj(vec![("extra".into(), extra.clone())]);
        return Ok(passthrough(rpc::post_json(app, &url, &body).await));
    }
    Ok(passthrough(rpc::get(app, &url).await))
}

/// `POST /models/delete {node_id, path}`.
pub async fn model_delete(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let (_, payload) = parse_body(&req.body)?;
    let (Some(node_id), Some(path)) = (opt(&payload, "node_id")?, opt(&payload, "path")?) else {
        return Ok(Reply::json(400, r#"{"error":"node_id+path required"}"#));
    };
    let Some(agent_url) = agent_for(app, node_id)? else {
        return Ok(no_agent("node_id", &concat(node_id)));
    };
    let body = HValue::Obj(vec![("path".into(), HValue::from_serde(path))]);
    Ok(passthrough(
        rpc::post_json(app, &format!("{agent_url}/models/delete"), &body).await,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llama_cpp_paths() {
        assert_eq!(
            parse_node_lcpp_path("/api/nodes/n1/llama_cpp/install"),
            Some(("n1".into(), "install".into()))
        );
        assert_eq!(
            parse_node_lcpp_path("/api/nodes/n1/llama_cpp/"),
            Some(("n1".into(), String::new()))
        );
        assert_eq!(parse_node_lcpp_path("/api/nodes/n1/x/llama_cpp/a"), None);
        assert_eq!(parse_node_lcpp_path("/api/nodes/llama_cpp/"), None);
    }

    /// C79 (#30): only a JSON boolean sets auto_restart; anything else is
    /// a 400 that names what it got.
    #[test]
    fn auto_restart_takes_only_booleans_c79() {
        let value = |text: &str| {
            let (_, payload) = parse_body(text).unwrap();
            auto_restart_value(&payload).map_err(|reply| (reply.status, reply.body))
        };
        assert_eq!(value(r#"{"auto_restart":true}"#), Ok(true));
        assert_eq!(value(r#"{"auto_restart":false}"#), Ok(false));
        assert_eq!(value(r#"{"x":1,"auto_restart":true}"#), Ok(true));
        let required = Err((
            400,
            r#"{"error":"auto_restart (bool) required"}"#.to_owned(),
        ));
        for text in ["{}", r#"{"auto_restart":null}"#, "null"] {
            assert_eq!(value(text), required, "{text}");
        }
        for (text, kind) in [
            (r#"{"auto_restart":1}"#, "a number"),
            (r#"{"auto_restart":0}"#, "a number"),
            (r#"{"auto_restart":"true"}"#, "a string"),
            (r#"{"auto_restart":[true]}"#, "an array"),
            (r#"{"auto_restart":{}}"#, "an object"),
        ] {
            let error = format!("auto_restart must be a JSON boolean, true or false (got {kind})");
            assert_eq!(
                value(text),
                Err((400, json!({"error": error}).to_string())),
                "{text}"
            );
        }
        for (text, kind) in [
            ("[1]", "an array"),
            ("5", "a number"),
            ("true", "a boolean"),
        ] {
            let error = format!(
                r#"body must be a JSON object {{"auto_restart": true|false}} (got {kind})"#
            );
            assert_eq!(
                value(text),
                Err((400, json!({"error": error}).to_string())),
                "{text}"
            );
        }
    }

    fn req(method: &str, body: &str) -> Req {
        Req {
            method: method.into(),
            path: "/api/nodes/n1/llama_cpp/install".into(),
            authorization: None,
            body: body.into(),
            raw: body.as_bytes().to_vec(),
            headers: Default::default(),
        }
    }

    /// C79 (#29): objects are re-serialized (and get the token), other JSON
    /// passes untouched, GET/HEAD and empty bodies send nothing, and a body
    /// that is not JSON is a 400 naming the parse error.
    #[test]
    fn llama_cpp_bodies_c79() {
        let body = |method: &str, text: &str| {
            let req = req(method, text);
            llama_cpp_body(&req).map(|b| format!("{b:?}"))
        };
        assert_eq!(
            body("POST", r#"{"tag":"b1"}"#).unwrap(),
            format!(
                "{:?}",
                LcppBody::Object(HValue::Obj(vec![("tag".into(), HValue::Str("b1".into()))]))
            )
        );
        for raw in ["[1]", "[]", "[1,2]", "5", "true", r#""s""#, "null"] {
            assert_eq!(body("PUT", raw).unwrap(), format!("Raw({raw:?})"), "{raw}");
        }
        assert_eq!(body("POST", "").unwrap(), "None");
        assert_eq!(body("DELETE", "").unwrap(), "None");
        assert_eq!(body("GET", "nope").unwrap(), "None");
        assert_eq!(body("HEAD", "[1]").unwrap(), "None");
        for bad in ["nope", "{", " ", "{} x"] {
            let reply = llama_cpp_body(&req("POST", bad)).unwrap_err();
            assert_eq!(reply.status, 400, "{bad}");
            assert!(
                reply.body.starts_with(r#"{"error":"bad json: "#),
                "{}",
                reply.body
            );
        }
    }

    #[test]
    fn agent_content_types_are_relayed_or_sniffed_c80() {
        let plain = "text/plain; charset=utf-8";
        for (declared, body, want) in [
            // The agent's own JSON or plain-text type, parameters kept.
            (Some("text/plain"), "log line\n", Some("text/plain")),
            (Some("text/plain; charset=utf-8"), "x", Some(plain)),
            (
                Some("TEXT/Plain ; charset=latin1"),
                "x",
                Some("TEXT/Plain ; charset=latin1"),
            ),
            (
                Some("application/json"),
                r#"{"error":"no such service"}"#,
                Some("application/json"),
            ),
            (
                Some("application/json; charset=utf-8"),
                "[]",
                Some("application/json; charset=utf-8"),
            ),
            (
                Some("application/problem+json"),
                "{}",
                Some("application/problem+json"),
            ),
            // A declared type is the agent's word, even over the body's look.
            (Some("application/json"), "busy", Some("application/json")),
            (Some("text/plain"), r#"{"a":1}"#, Some("text/plain")),
            // None sent: sniffed.
            (None, r#"{"ok":true}"#, Some("application/json")),
            (None, " [1, 2] ", Some("application/json")),
            (None, "5", Some("application/json")),
            (None, "not json", Some(plain)),
            (None, r#"{"cut":"#, Some(plain)),
            // Active or unknown types are never relayed: sniffed instead.
            (Some("text/html"), "<script>x</script>", Some(plain)),
            (Some("text/html"), r#"{"a":1}"#, Some("application/json")),
            (Some("image/svg+xml"), "<svg/>", Some(plain)),
            (Some("application/xml"), "<a/>", Some(plain)),
            (Some("application/+json"), "x", Some(plain)),
            (Some("text/plainx"), "x", Some(plain)),
            (Some(""), "x", Some(plain)),
            (Some("text/plain\u{1}"), "x", Some(plain)),
            (Some("text/plain; charset=é"), "x", Some(plain)),
            // An empty body has no type, declared or not.
            (Some("application/json"), "", None),
            (None, "", None),
        ] {
            assert_eq!(
                relayed_content_type(declared, body).as_deref(),
                want,
                "{declared:?} {body:?}"
            );
        }
    }

    #[test]
    fn relay_keeps_the_agent_status_body_and_type_c80() {
        let relayed = |status: u16, body: &str, declared: Option<&str>| {
            let reply = relay(client::Response {
                status,
                body: body.into(),
                content_type: declared.map(str::to_owned),
            });
            (reply.status, reply.body, reply.headers)
        };
        let typed = |value: &str| vec![("content-type".to_owned(), value.to_owned())];
        assert_eq!(
            relayed(200, "a\nb\n", Some("text/plain; charset=utf-8")),
            (200, "a\nb\n".into(), typed("text/plain; charset=utf-8"))
        );
        assert_eq!(
            relayed(
                404,
                r#"{"error":"no such service: x"}"#,
                Some("application/json")
            ),
            (
                404,
                r#"{"error":"no such service: x"}"#.into(),
                typed("application/json")
            )
        );
        assert_eq!(
            relayed(500, "boom", None),
            (500, "boom".into(), typed("text/plain; charset=utf-8"))
        );
        assert_eq!(
            relayed(204, "", Some("application/json")),
            (204, String::new(), vec![])
        );
    }
}
