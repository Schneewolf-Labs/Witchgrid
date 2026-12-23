//! The MCP server: v0.9.7 `cp/mcp.hml` (`mcp_handle`, `mcp_dispatch`) and
//! its CP side in `cp/cp.hml` (`handle_mcp`, `handle_mcp_get`,
//! `mcp_invoke`, `mcp_tools`).
//!
//! Streamable HTTP, buffered: one JSON-RPC message per `POST /mcp`, one
//! `application/json` answer. Every tool wraps the same Rust handler the
//! matching HTTP route uses, with a synthesized request (`mcp_req`), so
//! tools inherit that route's behavior. Values are handled with the Hemlock
//! value model (`hjson`/`hrt`), so member order, number spelling and the
//! runtime's error texts match the release:
//!
//! - an empty body → 400 `-32700 empty request body`; unparsable → 400
//!   `-32700 parse error: invalid JSON`;
//! - JSON `null` → 200 `-32600 invalid request: not an object`;
//! - any other non-object (arrays, so batches too, numbers, strings,
//!   booleans) → `msg?.method` throws → 500 `{"error":"internal"}`;
//! - no `method`: with a non-null `id` → `-32600 … missing method`, else
//!   silent; a message without an `id` member is a notification;
//!   notifications answer 202 with an empty body (still labelled JSON);
//! - an answer holding a non-finite number (an `id` of `1e400`) cannot be
//!   serialized → 500 `{"error":"internal"}`.

use std::sync::Arc;

use crate::App;
use crate::config::VERSION;
use crate::hjson::{self, HValue};
use crate::hrt;
use crate::http::{Reply, Req};
use crate::hval::{HResult, Internal};

/// `DEFAULT_PROTOCOL_VERSION`: answered when `initialize` pins none.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

/// The `tools` array exactly as v0.9.7 serializes `tools_catalog(mcp_tools())`
/// (captured from the release binary's `tools/list` answer).
pub const TOOLS_JSON: &str = include_str!("mcp_tools.json");

/// Tool names in `mcp_tools()` order.
pub const TOOL_NAMES: [&str; 12] = [
    "list_nodes",
    "list_services",
    "list_profiles",
    "list_catalog",
    "fleet_status",
    "resolve_profile",
    "spawn_service",
    "get_layout",
    "plan_layout",
    "apply_layout",
    "get_layout_run",
    "stop_service",
];

/// `mcp_invoke`'s default `wait_s` for `apply_layout`.
pub const APPLY_WAIT_S: i64 = 120;

/// The `GET /mcp` answer body.
pub const GET_BODY: &str = r#"{"error":"GET not supported; POST JSON-RPC to /mcp"}"#;

/// What one decoded message asks for.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// A JSON-RPC response object to serialize.
    Answer(HValue),
    /// A notification (or an id-less non-request): no reply body.
    Silent,
    /// `tools/call` of a known tool.
    Call {
        id: HValue,
        name: &'static str,
        args: HValue,
    },
}

fn obj(fields: Vec<(&str, HValue)>) -> HValue {
    HValue::Obj(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

fn text(value: &str) -> HValue {
    HValue::Str(value.to_owned())
}

/// `rpc_result(id, result)`.
pub fn rpc_result(id: HValue, result: HValue) -> HValue {
    obj(vec![
        ("jsonrpc", text("2.0")),
        ("id", id),
        ("result", result),
    ])
}

/// `rpc_error(id, code, message)`.
pub fn rpc_error(id: HValue, code: i64, message: &str) -> HValue {
    obj(vec![
        ("jsonrpc", text("2.0")),
        ("id", id),
        (
            "error",
            obj(vec![
                ("code", HValue::Int(code)),
                ("message", text(message)),
            ]),
        ),
    ])
}

/// `tool_result(status, body)`: one text block, `isError` off 2xx.
pub fn tool_result(status: u16, body: &str) -> HValue {
    obj(vec![
        (
            "content",
            HValue::Arr(vec![obj(vec![
                ("type", text("text")),
                ("text", text(body)),
            ])]),
        ),
        ("isError", HValue::Bool(!(200..300).contains(&status))),
    ])
}

fn finite(value: &HValue) -> bool {
    match value {
        HValue::Float(f) => f.is_finite(),
        HValue::Arr(items) => items.iter().all(finite),
        HValue::Obj(fields) => fields.iter().all(|(_, v)| finite(v)),
        _ => true,
    }
}

/// Hemlock `stringify(value)`, including its refusal of NaN and infinities.
pub fn stringify(value: &HValue) -> Result<String, String> {
    if finite(value) {
        Ok(value.stringify())
    } else {
        Err("JSON stringify error: serialize() cannot represent NaN or Infinity in JSON".into())
    }
}

/// `mcp_dispatch` without the invocation. `Err` is a Hemlock exception
/// (the handler's uncaught throw, so a 500).
pub fn dispatch(msg: &HValue) -> Result<Step, String> {
    if *msg == HValue::Null {
        return Ok(Step::Answer(rpc_error(
            HValue::Null,
            -32600,
            "invalid request: not an object",
        )));
    }
    let method = hrt::opt(msg, "method")?;
    let id = hrt::opt(msg, "id")?.cloned().unwrap_or(HValue::Null);
    let Some(method) = method else {
        if id != HValue::Null {
            return Ok(Step::Answer(rpc_error(
                id,
                -32600,
                "invalid request: missing method",
            )));
        }
        return Ok(Step::Silent);
    };
    // `msg` is an object here: `?.` threw for anything else.
    if msg.get("id").is_none() {
        return Ok(Step::Silent);
    }
    let params = hrt::opt(msg, "params")?;
    let param = |key: &str| -> Result<Option<&HValue>, String> {
        match params {
            Some(params) => hrt::opt(params, key),
            None => Ok(None),
        }
    };
    match method.as_str() {
        Some("initialize") => {
            let proto = param("protocolVersion")?
                .cloned()
                .unwrap_or_else(|| text(DEFAULT_PROTOCOL_VERSION));
            Ok(Step::Answer(rpc_result(
                id,
                obj(vec![
                    ("protocolVersion", proto),
                    (
                        "capabilities",
                        obj(vec![(
                            "tools",
                            obj(vec![("listChanged", HValue::Bool(false))]),
                        )]),
                    ),
                    (
                        "serverInfo",
                        obj(vec![
                            ("name", text("witchgrid-cp")),
                            ("version", text(VERSION)),
                        ]),
                    ),
                ]),
            )))
        }
        Some("ping") => Ok(Step::Answer(rpc_result(id, HValue::Obj(Vec::new())))),
        Some("tools/list") => {
            let tools = hjson::parse_str(TOOLS_JSON)?;
            Ok(Step::Answer(rpc_result(id, obj(vec![("tools", tools)]))))
        }
        Some("tools/call") => {
            let Some(name) = param("name")? else {
                return Ok(Step::Answer(rpc_error(
                    id,
                    -32602,
                    "invalid params: tools/call needs a name",
                )));
            };
            let Some(tool) = TOOL_NAMES
                .iter()
                .copied()
                .find(|tool| name.as_str() == Some(tool))
            else {
                let message = format!("unknown tool: {}", name.concat_text());
                return Ok(Step::Answer(rpc_error(id, -32602, &message)));
            };
            let args = param("arguments")?
                .cloned()
                .unwrap_or(HValue::Obj(Vec::new()));
            Ok(Step::Call {
                id,
                name: tool,
                args,
            })
        }
        _ => {
            let message = format!("method not found: {}", method.concat_text());
            Ok(Step::Answer(rpc_error(id, -32601, &message)))
        }
    }
}

/// `mcp_req(verb, target, body)`.
fn synthesized(method: &str, path: String, body: String) -> Req {
    Req {
        method: method.to_owned(),
        path,
        authorization: None,
        raw: body.clone().into_bytes(),
        body,
    }
}

fn get(path: &str) -> Req {
    synthesized("GET", path.to_owned(), String::new())
}

fn post(path: &str, args: &HValue) -> Result<Req, Internal> {
    Ok(synthesized("POST", path.to_owned(), stringify(args)?))
}

/// `"" + (args?.key ?? "")`.
fn arg_text(args: &HValue, key: &str) -> Result<String, Internal> {
    Ok(hrt::opt(args, key)?.map_or_else(String::new, HValue::concat_text))
}

/// `mcp_invoke`: run one tool through the route's own handler.
async fn invoke(app: &Arc<App>, name: &str, args: &HValue) -> HResult<Reply> {
    match name {
        "list_nodes" => crate::registry::list_nodes(app),
        "list_services" => crate::services::list_services(app).await,
        "list_profiles" => crate::profiles::list_profiles(app),
        "list_catalog" => crate::models::list_catalog(app),
        "fleet_status" => crate::events::handle_state(app).await,
        "resolve_profile" => {
            let path = format!("/resolve/{}", arg_text(args, "profile")?);
            crate::services::resolve(app, &synthesized("GET", path, String::new())).await
        }
        "spawn_service" => crate::placement::spawn(app, &post("/services", args)?).await,
        "stop_service" => crate::services::stop_service(app, &post("/services/stop", args)?).await,
        "get_layout" => crate::layout_api::get_layout(app).await,
        "plan_layout" => crate::layout_api::plan(app, &post("/api/layout/plan", args)?).await,
        "apply_layout" => {
            let mut a = args.clone();
            if hrt::opt(&a, "wait_s")?.is_none() {
                a.set("wait_s", HValue::Int(APPLY_WAIT_S))?;
            }
            crate::layout_api::apply(app, &post("/api/layout/apply", &a)?).await
        }
        "get_layout_run" => {
            let path = format!("/api/layout/runs/{}", arg_text(args, "run_id")?);
            crate::layout_api::get_run(app, &get(&path))
        }
        other => Ok(Reply::value(
            404,
            &serde_json::json!({"error": format!("unknown tool: {other}")}),
        )),
    }
}

/// The `{status, body}` a tool produced; a thrown tool is a 500 whose body
/// names it (`tool '<name>' failed: <error>`).
pub fn outcome(name: &str, result: HResult<Reply>) -> (u16, String) {
    match result {
        Ok(reply) => {
            let body = match reply.raw {
                Some(raw) => String::from_utf8_lossy(&raw).into_owned(),
                None => reply.body,
            };
            (reply.status, body)
        }
        Err(Internal(error)) => {
            let message = obj(vec![(
                "error",
                text(&format!("tool '{name}' failed: {error}")),
            )]);
            (500, message.stringify())
        }
    }
}

fn json_reply(status: u16, body: String) -> Reply {
    Reply::json(status, body).header("content-type", "application/json")
}

/// `POST /mcp` (`handle_mcp` → `mcp_handle`).
pub async fn handle(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    if req.body.is_empty() {
        let error = rpc_error(HValue::Null, -32700, "empty request body");
        return Ok(json_reply(400, error.stringify()));
    }
    let Ok(msg) = hjson::parse_str(&req.body) else {
        let error = rpc_error(HValue::Null, -32700, "parse error: invalid JSON");
        return Ok(json_reply(400, error.stringify()));
    };
    let response = match dispatch(&msg).map_err(Internal)? {
        Step::Silent => return Ok(json_reply(202, String::new())),
        Step::Answer(response) => response,
        Step::Call { id, name, args } => {
            let (status, body) = outcome(name, invoke(app, name, &args).await);
            rpc_result(id, tool_result(status, &body))
        }
    };
    Ok(json_reply(200, stringify(&response).map_err(Internal)?))
}

/// `GET /mcp` (`handle_mcp_get`): no server-initiated stream.
pub fn handle_get() -> Reply {
    json_reply(405, GET_BODY.to_owned()).header("allow", "POST")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(body: &str) -> Result<Step, String> {
        dispatch(&hjson::parse_str(body).unwrap())
    }

    fn answer(body: &str) -> String {
        match step(body).unwrap() {
            Step::Answer(value) => stringify(&value).unwrap(),
            other => panic!("not an answer: {other:?}"),
        }
    }

    #[test]
    fn framing_and_error_envelopes_follow_the_release() {
        assert_eq!(
            answer("null"),
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: not an object"}}"#
        );
        for thrown in [
            "5",
            r#""abc""#,
            "[]",
            r#"[{"id":1,"method":"ping"}]"#,
            "true",
        ] {
            assert!(step(thrown).is_err(), "{thrown}");
        }
        assert_eq!(step("{}").unwrap(), Step::Silent);
        assert_eq!(step(r#"{"id":null}"#).unwrap(), Step::Silent);
        assert_eq!(step(r#"{"method":"ping"}"#).unwrap(), Step::Silent);
        assert_eq!(
            step(r#"{"method":"nope","params":5}"#).unwrap(),
            Step::Silent
        );
        assert_eq!(
            answer(r#"{"id":1,"method":null}"#),
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"invalid request: missing method"}}"#
        );
        assert_eq!(
            answer(r#"{"id":null,"method":"ping"}"#),
            r#"{"jsonrpc":"2.0","id":null,"result":{}}"#
        );
        assert_eq!(
            answer(r#"{"id":1,"method":"ping","id":2}"#),
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#
        );
        assert_eq!(
            answer(r#"{"id":2.5,"method":{"a":1}}"#),
            r#"{"jsonrpc":"2.0","id":2.5,"error":{"code":-32601,"message":"method not found: {\"a\":1}"}}"#
        );
        assert_eq!(
            answer(r#"{"id":[1],"method":true}"#),
            r#"{"jsonrpc":"2.0","id":[1],"error":{"code":-32601,"message":"method not found: true"}}"#
        );
        assert!(step(r#"{"id":1,"method":"initialize","params":[1]}"#).is_err());
        assert!(step(r#"{"id":1,"method":"tools/call","params":"x"}"#).is_err());
        let infinite = step(r#"{"id":1e400,"method":"ping"}"#).unwrap();
        let Step::Answer(infinite) = infinite else {
            panic!("expected an answer")
        };
        assert!(
            stringify(&infinite)
                .unwrap_err()
                .contains("NaN or Infinity")
        );
    }

    #[test]
    fn initialize_negotiates_like_the_release() {
        assert_eq!(
            answer(r#"{"id":"x","method":"initialize"}"#),
            concat!(
                r#"{"jsonrpc":"2.0","id":"x","result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"witchgrid-cp","version":""#,
                env!("CARGO_PKG_VERSION"),
                r#""}}}"#
            )
        );
        assert!(
            answer(r#"{"id":2,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#)
                .contains(r#""protocolVersion":"2024-11-05","#)
        );
        assert!(
            answer(r#"{"id":2,"method":"initialize","params":{"protocolVersion":{"x":[1,"a"]}}}"#)
                .contains(r#""protocolVersion":{"x":[1,"a"]},"#)
        );
        assert!(
            answer(r#"{"id":2,"method":"initialize","params":{"protocolVersion":null}}"#)
                .contains(DEFAULT_PROTOCOL_VERSION)
        );
    }

    #[test]
    fn tool_schema_is_the_release_catalog() {
        let tools = hjson::parse_str(TOOLS_JSON).unwrap();
        let HValue::Arr(items) = &tools else {
            panic!("tools must be an array")
        };
        let names: Vec<&str> = items
            .iter()
            .map(|t| t.get("name").and_then(HValue::as_str).unwrap())
            .collect();
        assert_eq!(names, TOOL_NAMES);
        for item in items {
            let keys: Vec<&str> = match item {
                HValue::Obj(fields) => fields.iter().map(|(k, _)| k.as_str()).collect(),
                _ => panic!("tool must be an object"),
            };
            assert_eq!(keys, ["name", "description", "inputSchema"]);
        }
        // Round-trips byte for byte through the release writer.
        assert_eq!(tools.stringify(), TOOLS_JSON);
        let listed = answer(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        assert_eq!(
            listed,
            format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"tools":{TOOLS_JSON}}}}}"#)
        );
        assert!(TOOLS_JSON.contains(r#""apply_layout","description":"Execute plan_layout's plan"#));
        assert!(TOOLS_JSON.contains(r#""required":["desired","confirm"]"#));
    }

    #[test]
    fn tool_calls_resolve_names_and_arguments() {
        assert_eq!(
            answer(r#"{"id":1,"method":"tools/call"}"#),
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"invalid params: tools/call needs a name"}}"#
        );
        assert_eq!(
            answer(r#"{"id":1,"method":"tools/call","params":{"name":1.5}}"#),
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"unknown tool: 1.5"}}"#
        );
        assert!(
            answer(r#"{"id":1,"method":"tools/call","params":{"name":"zzz"}}"#)
                .contains("unknown tool: zzz")
        );
        assert_eq!(
            step(
                r#"{"id":7,"method":"tools/call","params":{"name":"list_nodes","arguments":null}}"#
            )
            .unwrap(),
            Step::Call {
                id: HValue::Int(7),
                name: "list_nodes",
                args: HValue::Obj(Vec::new())
            }
        );
        assert_eq!(
            step(r#"{"id":7,"method":"tools/call","params":{"name":"spawn_service","arguments":"x"}}"#)
                .unwrap(),
            Step::Call {
                id: HValue::Int(7),
                name: "spawn_service",
                args: text("x")
            }
        );
    }

    #[test]
    fn tool_results_and_thrown_tools() {
        assert_eq!(
            tool_result(404, r#"{"a":1}"#).stringify(),
            r#"{"content":[{"type":"text","text":"{\"a\":1}"}],"isError":true}"#
        );
        assert_eq!(
            tool_result(204, "").stringify(),
            r#"{"content":[{"type":"text","text":""}],"isError":false}"#
        );
        assert!(
            tool_result(199, "")
                .stringify()
                .ends_with(r#""isError":true}"#)
        );
        let thrown = outcome(
            "resolve_profile",
            Err(Internal(hrt::property_error("profile", "array"))),
        );
        assert_eq!(
            thrown,
            (
                500,
                r#"{"error":"tool 'resolve_profile' failed: Property access requires object (trying to get 'profile' from type array)"}"#
                    .to_owned()
            )
        );
        assert_eq!(
            arg_text(
                &hjson::parse_str(r#"{"profile":{"a":1}}"#).unwrap(),
                "profile"
            )
            .unwrap(),
            r#"{"a":1}"#
        );
        assert_eq!(arg_text(&HValue::Obj(Vec::new()), "run_id").unwrap(), "");
        assert!(arg_text(&HValue::Int(5), "profile").is_err());
    }
}
