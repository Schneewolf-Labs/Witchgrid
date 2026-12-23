//! The MCP server: v0.9.7 `cp/mcp.hml` (`mcp_handle`, `mcp_dispatch`) and
//! its CP side in `cp/cp.hml` (`handle_mcp`, `handle_mcp_get`,
//! `mcp_invoke`, `mcp_tools`).
//!
//! Streamable HTTP, buffered: one JSON-RPC message per `POST /mcp`, one
//! `application/json` answer. Every tool wraps the same Rust handler the
//! matching HTTP route uses, with a synthesized request (`mcp_req`), so
//! tools inherit that route's behavior. Values are handled with the Hemlock
//! value model (`hjson`/`hrt`), so member order and number spelling match
//! the release. Framing follows JSON-RPC 2.0 and MCP 2025-06-18 (issue #57,
//! where v0.9.7 answered 500 or silently; rust-agent/DEVIATIONS.md C76):
//!
//! - an empty body → 400 `-32700 empty request body`; unparsable → 400
//!   `-32700 parse error: invalid JSON`;
//! - any non-object (`null`, numbers, strings, booleans, and arrays, so
//!   batches too) → 200 `-32600`, id `null`;
//! - no `method` and no (non-null) `id` → 400 `-32600`; no `method` with an
//!   id → 200 `-32600 … missing method`;
//! - a message without an `id` member is a notification: 202, empty body
//!   (still labelled JSON), whatever its method;
//! - a bad `id` (not a string, number or `null`, or not finite) or a
//!   non-string `method` → `-32600`; non-object `params` → `-32602`;
//! - `tools/call` arguments are checked against the tool's advertised
//!   `inputSchema` (`check_schema`) before the tool runs → `-32602`.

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
    /// A JSON-RPC response object to serialize, answered 200.
    Answer(HValue),
    /// A JSON-RPC error the transport refuses: answered 400 (a message
    /// that is neither a request nor a notification).
    Refuse(HValue),
    /// A notification: 202 Accepted, no body.
    Silent,
    /// `tools/call` of a known tool, its arguments already checked against
    /// the tool's `inputSchema`.
    Call {
        id: HValue,
        name: &'static str,
        args: HValue,
    },
}

/// JSON-RPC 2.0 error codes.
pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;

/// Protocol revisions `initialize` echoes; any other string gets
/// `DEFAULT_PROTOCOL_VERSION` (the spec's version negotiation). The server
/// uses nothing newer than 2024-11-05 (tools only, buffered JSON answers).
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] =
    [DEFAULT_PROTOCOL_VERSION, "2025-03-26", "2024-11-05"];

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

/// The JSON Schema type name of a value (`integer` for integral numbers).
fn schema_type(value: &HValue) -> &'static str {
    match value {
        HValue::Null => "null",
        HValue::Bool(_) => "boolean",
        HValue::Int(_) => "integer",
        HValue::Float(f) if f.is_finite() && f.fract() == 0.0 => "integer",
        HValue::Float(_) => "number",
        HValue::Str(_) => "string",
        HValue::Arr(_) => "array",
        HValue::Obj(_) => "object",
    }
}

fn type_matches(expected: &str, value: &HValue) -> bool {
    let actual = schema_type(value);
    match expected {
        "number" => matches!(value, HValue::Int(_) | HValue::Float(_)),
        other => other == actual,
    }
}

/// Check `value` against the subset of JSON Schema the tool schemas use:
/// `type` (a name or a list of alternatives), `properties`, `required`,
/// `items` and `enum`. A `null` member counts as absent (the handlers
/// read members with `?.`, so a client's explicit `null` for an optional
/// argument keeps working).
/// `additionalProperties` is not enforced: members the schema does not
/// declare still reach the route handler, as before. `path` names the
/// value in the error (`arguments`, `arguments.desired[0].gpus`).
pub fn check_schema(schema: &HValue, value: &HValue, path: &str) -> Result<(), String> {
    let expected: Vec<&str> = match schema.get("type") {
        Some(HValue::Str(one)) => vec![one.as_str()],
        Some(HValue::Arr(any)) => any.iter().filter_map(HValue::as_str).collect(),
        _ => Vec::new(),
    };
    if !expected.is_empty() && !expected.iter().any(|name| type_matches(name, value)) {
        let first = expected[0];
        return Err(format!(
            "{path} must be {} {} (got {})",
            if first.starts_with(['a', 'e', 'i', 'o', 'u']) {
                "an"
            } else {
                "a"
            },
            expected.join(" or "),
            schema_type(value)
        ));
    }
    if let Some(HValue::Arr(allowed)) = schema.get("enum")
        && !allowed.contains(value)
    {
        let choices: Vec<String> = allowed.iter().map(HValue::stringify).collect();
        return Err(format!(
            "{path} must be one of {} (got {})",
            choices.join(", "),
            value.stringify()
        ));
    }
    match value {
        HValue::Obj(_) => {
            if let Some(HValue::Arr(required)) = schema.get("required") {
                for key in required.iter().filter_map(HValue::as_str) {
                    if value.field(key).is_none() {
                        return Err(format!("{path}.{key} is required"));
                    }
                }
            }
            if let Some(HValue::Obj(properties)) = schema.get("properties") {
                for (key, sub) in properties {
                    if let Some(member) = value.field(key) {
                        check_schema(sub, member, &format!("{path}.{key}"))?;
                    }
                }
            }
        }
        HValue::Arr(items) => {
            if let Some(sub) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    check_schema(sub, item, &format!("{path}[{index}]"))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// The parsed `TOOLS_JSON`.
fn tools() -> &'static HValue {
    static TOOLS: std::sync::LazyLock<HValue> = std::sync::LazyLock::new(|| {
        hjson::parse_str(TOOLS_JSON).expect("mcp_tools.json is valid JSON")
    });
    &TOOLS
}

/// The advertised `inputSchema` of a tool.
pub fn input_schema(name: &str) -> Option<&'static HValue> {
    schema_in(tools(), name)
}

fn schema_in<'a>(tools: &'a HValue, name: &str) -> Option<&'a HValue> {
    let HValue::Arr(items) = tools else {
        return None;
    };
    items
        .iter()
        .find(|tool| tool.get("name").and_then(HValue::as_str) == Some(name))
        .and_then(|tool| tool.get("inputSchema"))
}

/// The schema `tools/call` arguments are checked against: the advertised
/// `inputSchema` (served unchanged, as v0.9.7 does), widened where v0.9.7
/// accepts more than it advertises and acts on it. `spawn_service` `gpus`
/// may also be a string, forwarded to the agent as is, as `POST /services`
/// and v0.9.7's tool do (`"gpus":"0"` pins GPU 0 on a v0.9.7 agent).
pub fn accepted_schema(name: &str) -> Option<&'static HValue> {
    static ACCEPTED: std::sync::LazyLock<HValue> = std::sync::LazyLock::new(|| {
        let mut tools = tools().clone();
        if let HValue::Arr(items) = &mut tools
            && let Some(gpus) = items
                .iter_mut()
                .find(|tool| tool.get("name").and_then(HValue::as_str) == Some("spawn_service"))
                .and_then(|tool| tool.get_mut("inputSchema"))
                .and_then(|schema| schema.get_mut("properties"))
                .and_then(|properties| properties.get_mut("gpus"))
                .and_then(|gpus| gpus.get_mut("type"))
        {
            *gpus = HValue::Arr(vec![
                HValue::Str("array".into()),
                HValue::Str("string".into()),
            ]);
        }
        tools
    });
    schema_in(&ACCEPTED, name)
}

/// A JSON-RPC id is a string, a number or `null` (JSON-RPC 2.0 §4); an id
/// that cannot be written back (`1e400`) is refused as well.
fn valid_id(id: &HValue) -> bool {
    match id {
        HValue::Null | HValue::Int(_) | HValue::Str(_) => true,
        HValue::Float(f) => f.is_finite(),
        _ => false,
    }
}

/// `mcp_dispatch` without the invocation, following JSON-RPC 2.0 and the
/// MCP 2025-06-18 Streamable HTTP rules (issue #57; v0.9.7 answered a
/// batch or a non-object with a 500, and 202 to a message with neither an
/// id nor a method):
///
/// - a non-object (a batch too: 2025-06-18 dropped batching) → `-32600`,
///   id `null`;
/// - no `method` and no (non-null) `id` → refused (400) with `-32600`;
/// - a notification (a `method`, no `id` member) → 202, known or not;
/// - an `id` that is not a string, number or `null`, or a `method` that is
///   not a string → `-32600`;
/// - `params` that is not an object → `-32602`;
/// - `tools/call`: an unknown tool or arguments that do not match the
///   tool's `inputSchema` → `-32602`.
pub fn dispatch(msg: &HValue) -> Step {
    let HValue::Obj(_) = msg else {
        let message = match msg {
            HValue::Arr(_) => "invalid request: batches are not supported",
            _ => "invalid request: not an object",
        };
        return Step::Answer(rpc_error(HValue::Null, INVALID_REQUEST, message));
    };
    let id_member = msg.get("id");
    let Some(method) = msg.field("method") else {
        return match id_member {
            None | Some(HValue::Null) => Step::Refuse(rpc_error(
                HValue::Null,
                INVALID_REQUEST,
                "invalid request: no method and no id",
            )),
            Some(id) if !valid_id(id) => Step::Answer(rpc_error(
                HValue::Null,
                INVALID_REQUEST,
                "invalid request: id must be a string, number or null",
            )),
            Some(id) => Step::Answer(rpc_error(
                id.clone(),
                INVALID_REQUEST,
                "invalid request: missing method",
            )),
        };
    };
    // A notification: nothing to answer, whatever its method.
    let Some(id) = id_member else {
        return Step::Silent;
    };
    if !valid_id(id) {
        return Step::Answer(rpc_error(
            HValue::Null,
            INVALID_REQUEST,
            "invalid request: id must be a string, number or null",
        ));
    }
    let id = id.clone();
    let Some(method) = method.as_str() else {
        return Step::Answer(rpc_error(
            id,
            INVALID_REQUEST,
            "invalid request: method must be a string",
        ));
    };
    if !matches!(method, "initialize" | "ping" | "tools/list" | "tools/call") {
        let message = format!("method not found: {method}");
        return Step::Answer(rpc_error(id, METHOD_NOT_FOUND, &message));
    }
    let params = match msg.field("params") {
        None => None,
        Some(params @ HValue::Obj(_)) => Some(params),
        Some(other) => {
            let message = format!(
                "invalid params: params must be an object (got {})",
                schema_type(other)
            );
            return Step::Answer(rpc_error(id, INVALID_PARAMS, &message));
        }
    };
    let param = |key: &str| params.and_then(|params| params.field(key));
    match method {
        "initialize" => {
            let proto = match param("protocolVersion") {
                None => DEFAULT_PROTOCOL_VERSION,
                Some(HValue::Str(asked)) => SUPPORTED_PROTOCOL_VERSIONS
                    .iter()
                    .copied()
                    .find(|v| v == asked)
                    .unwrap_or(DEFAULT_PROTOCOL_VERSION),
                Some(other) => {
                    let message = format!(
                        "invalid params: protocolVersion must be a string (got {})",
                        schema_type(other)
                    );
                    return Step::Answer(rpc_error(id, INVALID_PARAMS, &message));
                }
            };
            Step::Answer(rpc_result(
                id,
                obj(vec![
                    ("protocolVersion", text(proto)),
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
            ))
        }
        "ping" => Step::Answer(rpc_result(id, HValue::Obj(Vec::new()))),
        "tools/list" => Step::Answer(rpc_result(id, obj(vec![("tools", tools().clone())]))),
        _ => {
            let Some(name) = param("name") else {
                return Step::Answer(rpc_error(
                    id,
                    INVALID_PARAMS,
                    "invalid params: tools/call needs a name",
                ));
            };
            let Some(tool) = TOOL_NAMES
                .iter()
                .copied()
                .find(|tool| name.as_str() == Some(tool))
            else {
                let message = format!("unknown tool: {}", name.concat_text());
                return Step::Answer(rpc_error(id, INVALID_PARAMS, &message));
            };
            let args = param("arguments")
                .cloned()
                .unwrap_or(HValue::Obj(Vec::new()));
            if let Some(schema) = accepted_schema(tool)
                && let Err(problem) = check_schema(schema, &args, "arguments")
            {
                let message = format!("invalid params: {tool}: {problem}");
                return Step::Answer(rpc_error(id, INVALID_PARAMS, &message));
            }
            Step::Call {
                id,
                name: tool,
                args,
            }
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
        headers: Default::default(),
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
        let error = rpc_error(HValue::Null, PARSE_ERROR, "empty request body");
        return Ok(json_reply(400, error.stringify()));
    }
    let Ok(msg) = hjson::parse_str(&req.body) else {
        let error = rpc_error(HValue::Null, PARSE_ERROR, "parse error: invalid JSON");
        return Ok(json_reply(400, error.stringify()));
    };
    let response = match dispatch(&msg) {
        Step::Silent => return Ok(json_reply(202, String::new())),
        Step::Refuse(error) => return Ok(json_reply(400, error.stringify())),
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

    fn step(body: &str) -> Step {
        dispatch(&hjson::parse_str(body).unwrap())
    }

    fn answer(body: &str) -> String {
        match step(body) {
            Step::Answer(value) => stringify(&value).unwrap(),
            other => panic!("not an answer: {other:?}"),
        }
    }

    /// The JSON-RPC error code of an answer.
    fn code(body: &str) -> i64 {
        match step(body) {
            Step::Answer(value) | Step::Refuse(value) => match value.get("error") {
                Some(error) => match error.get("code") {
                    Some(HValue::Int(code)) => *code,
                    other => panic!("no code in {other:?}"),
                },
                None => panic!("not an error: {}", value.stringify()),
            },
            other => panic!("not an answer: {other:?}"),
        }
    }

    #[test]
    fn non_objects_and_batches_are_invalid_requests_c76() {
        // Rule 1 (#57): never a thrown 500; -32600 with a null id.
        assert_eq!(
            answer("null"),
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: not an object"}}"#
        );
        for body in ["5", r#""abc""#, "true", "1.5"] {
            assert_eq!(
                answer(body),
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: not an object"}}"#,
                "{body}"
            );
        }
        for batch in [
            "[]",
            r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
            r#"[{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":2,"method":"tools/list"}]"#,
        ] {
            assert_eq!(
                answer(batch),
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: batches are not supported"}}"#,
                "{batch}"
            );
        }
    }

    #[test]
    fn no_id_and_no_method_is_refused_c76() {
        // Rule 2: neither a request nor a notification → 400 -32600.
        for body in ["{}", r#"{"id":null}"#, r#"{"jsonrpc":"2.0","params":{}}"#] {
            assert_eq!(
                step(body),
                Step::Refuse(rpc_error(
                    HValue::Null,
                    -32600,
                    "invalid request: no method and no id"
                )),
                "{body}"
            );
        }
        // An id without a method stays a 200 answer naming the id.
        assert_eq!(
            answer(r#"{"id":1,"method":null}"#),
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"invalid request: missing method"}}"#
        );
        assert_eq!(
            answer(r#"{"id":"r"}"#),
            r#"{"jsonrpc":"2.0","id":"r","error":{"code":-32600,"message":"invalid request: missing method"}}"#
        );
        assert_eq!(
            answer(r#"{"id":[1]}"#),
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: id must be a string, number or null"}}"#
        );
    }

    #[test]
    fn notifications_are_accepted_known_or_not_c76() {
        // Rule 3: a method and no id member → 202, nothing dispatched.
        for body in [
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/whatever"}"#,
            r#"{"jsonrpc":"2.0","method":"ping"}"#,
            r#"{"method":"nope","params":5}"#,
            r#"{"method":"tools/call","params":{"name":"stop_service"}}"#,
        ] {
            assert_eq!(step(body), Step::Silent, "{body}");
        }
    }

    #[test]
    fn ids_methods_and_params_follow_json_rpc_c76() {
        assert_eq!(
            answer(r#"{"id":null,"method":"ping"}"#),
            r#"{"jsonrpc":"2.0","id":null,"result":{}}"#
        );
        assert_eq!(
            answer(r#"{"id":1,"method":"ping","id":2}"#),
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#
        );
        assert_eq!(
            answer(r#"{"id":"é","method":"ping"}"#),
            r#"{"jsonrpc":"2.0","id":"é","result":{}}"#
        );
        assert_eq!(
            answer(r#"{"id":2.5,"method":"nope"}"#),
            r#"{"jsonrpc":"2.0","id":2.5,"error":{"code":-32601,"message":"method not found: nope"}}"#
        );
        // Ids that are not a string/number/null, or cannot be written back.
        for body in [
            r#"{"id":[1],"method":"ping"}"#,
            r#"{"id":{"a":1},"method":"ping"}"#,
            r#"{"id":true,"method":"ping"}"#,
            r#"{"id":1e400,"method":"ping"}"#,
        ] {
            assert_eq!(
                answer(body),
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: id must be a string, number or null"}}"#,
                "{body}"
            );
        }
        // A method that is not a string is an invalid request, not unknown.
        assert_eq!(
            answer(r#"{"id":2.5,"method":{"a":1}}"#),
            r#"{"jsonrpc":"2.0","id":2.5,"error":{"code":-32600,"message":"invalid request: method must be a string"}}"#
        );
        assert_eq!(code(r#"{"id":1,"method":true}"#), -32600);
        assert_eq!(code(r#"{"id":1,"method":5}"#), -32600);
        // params must be an object (positional params are not used).
        for body in [
            r#"{"id":1,"method":"initialize","params":[1]}"#,
            r#"{"id":1,"method":"initialize","params":5}"#,
            r#"{"id":1,"method":"tools/call","params":"x"}"#,
            r#"{"id":1,"method":"tools/list","params":[]}"#,
        ] {
            assert_eq!(code(body), -32602, "{body}");
        }
        assert!(
            answer(r#"{"id":1,"method":"tools/call","params":"x"}"#)
                .contains("params must be an object (got string)")
        );
        // An unknown method is -32601 whatever its params.
        assert_eq!(code(r#"{"id":1,"method":"nope","params":5}"#), -32601);
        assert_eq!(
            answer(r#"{"id":1,"method":"tools/list","params":null}"#),
            format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"tools":{TOOLS_JSON}}}}}"#)
        );
    }

    #[test]
    fn initialize_negotiates_the_protocol_version_c76() {
        assert_eq!(
            answer(r#"{"id":"x","method":"initialize"}"#),
            concat!(
                r#"{"jsonrpc":"2.0","id":"x","result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"witchgrid-cp","version":""#,
                env!("CARGO_PKG_VERSION"),
                r#""}}}"#
            )
        );
        // Rule 4: a supported version is echoed...
        for asked in SUPPORTED_PROTOCOL_VERSIONS {
            let body = format!(
                r#"{{"id":2,"method":"initialize","params":{{"protocolVersion":"{asked}"}}}}"#
            );
            assert!(
                answer(&body).contains(&format!(r#""protocolVersion":"{asked}","#)),
                "{asked}"
            );
        }
        // ...an unsupported one gets our latest...
        for asked in ["1999-01-01", "2030-01-01", ""] {
            let body = format!(
                r#"{{"id":2,"method":"initialize","params":{{"protocolVersion":"{asked}"}}}}"#
            );
            assert!(
                answer(&body).contains(r#""protocolVersion":"2025-06-18","#),
                "{asked}"
            );
        }
        // ...missing (or null) is our latest, and a non-string is -32602.
        assert!(
            answer(r#"{"id":2,"method":"initialize","params":{"protocolVersion":null}}"#)
                .contains(DEFAULT_PROTOCOL_VERSION)
        );
        assert!(
            answer(r#"{"id":2,"method":"initialize","params":{}}"#)
                .contains(DEFAULT_PROTOCOL_VERSION)
        );
        for proto in ["5", r#"{"x":[1,"a"]}"#, "true", r#"["2025-06-18"]"#] {
            let body = format!(
                r#"{{"id":2,"method":"initialize","params":{{"protocolVersion":{proto}}}}}"#
            );
            assert_eq!(code(&body), -32602, "{proto}");
        }
        assert_eq!(
            answer(r#"{"id":2,"method":"initialize","params":{"protocolVersion":5}}"#),
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"invalid params: protocolVersion must be a string (got integer)"}}"#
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
        assert_eq!(
            answer(r#"{"id":1,"method":"tools/call","params":{"name":"zzz"}}"#),
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"unknown tool: zzz"}}"#
        );
        assert_eq!(
            step(
                r#"{"id":7,"method":"tools/call","params":{"name":"list_nodes","arguments":null}}"#
            ),
            Step::Call {
                id: HValue::Int(7),
                name: "list_nodes",
                args: HValue::Obj(Vec::new())
            }
        );
        assert_eq!(
            step(
                r#"{"id":7,"method":"tools/call","params":{"name":"resolve_profile","arguments":{"profile":"chat"}}}"#
            ),
            Step::Call {
                id: HValue::Int(7),
                name: "resolve_profile",
                args: hjson::parse_str(r#"{"profile":"chat"}"#).unwrap()
            }
        );
    }

    fn call(name: &str, args: &str) -> String {
        format!(
            r#"{{"id":3,"method":"tools/call","params":{{"name":"{name}","arguments":{args}}}}}"#
        )
    }

    #[test]
    fn tool_arguments_are_checked_against_the_input_schema_c76() {
        // Rule 5: the {"profile":5} case from #57.
        assert_eq!(
            answer(&call("resolve_profile", r#"{"profile":5}"#)),
            r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"invalid params: resolve_profile: arguments.profile must be a string (got integer)"}}"#
        );
        for (name, args, problem) in [
            ("resolve_profile", "{}", "arguments.profile is required"),
            (
                "resolve_profile",
                r#"{"profile":null}"#,
                "arguments.profile is required",
            ),
            (
                "resolve_profile",
                r#"{"profile":{"a":1}}"#,
                "arguments.profile must be a string (got object)",
            ),
            (
                "resolve_profile",
                "[1]",
                "arguments must be an object (got array)",
            ),
            (
                "list_nodes",
                "[1,2]",
                "arguments must be an object (got array)",
            ),
            (
                "spawn_service",
                r#""x""#,
                "arguments must be an object (got string)",
            ),
            (
                "stop_service",
                "2.5",
                "arguments must be an object (got number)",
            ),
            (
                "spawn_service",
                "5000000000",
                "arguments must be an object (got integer)",
            ),
            ("spawn_service", "{}", "arguments.profile is required"),
            (
                "spawn_service",
                r#"{"profile":"chat","port":"80"}"#,
                "arguments.port must be an integer (got string)",
            ),
            (
                "spawn_service",
                r#"{"profile":"chat","port":80.5}"#,
                "arguments.port must be an integer (got number)",
            ),
            (
                "spawn_service",
                r#"{"profile":"chat","gpus":[0,"x"]}"#,
                "arguments.gpus[1] must be an integer (got string)",
            ),
            (
                "spawn_service",
                r#"{"profile":"chat","gpus":5}"#,
                "arguments.gpus must be an array or string (got integer)",
            ),
            (
                "spawn_service",
                r#"{"profile":"chat","gpus":{"0":1}}"#,
                "arguments.gpus must be an array or string (got object)",
            ),
            (
                "spawn_service",
                r#"{"profile":"chat","device":"tpu"}"#,
                r#"arguments.device must be one of "auto", "cpu", "gpu" (got "tpu")"#,
            ),
            (
                "stop_service",
                r#"{"id":"x"}"#,
                "arguments.node_id is required",
            ),
            (
                "get_layout_run",
                r#"{"run_id":5}"#,
                "arguments.run_id must be a string (got integer)",
            ),
            ("apply_layout", "{}", "arguments.desired is required"),
            (
                "apply_layout",
                r#"{"desired":[],"confirm":"yes"}"#,
                "arguments.confirm must be a boolean (got string)",
            ),
            (
                "apply_layout",
                r#"{"desired":[],"confirm":true,"wait_s":"soon"}"#,
                "arguments.wait_s must be an integer (got string)",
            ),
            (
                "plan_layout",
                r#"{"desired":"x"}"#,
                "arguments.desired must be an array (got string)",
            ),
            (
                "plan_layout",
                r#"{"desired":[5]}"#,
                "arguments.desired[0] must be an object (got integer)",
            ),
            (
                "plan_layout",
                r#"{"desired":[{"profile":"chat","node_id":"a"}]}"#,
                "arguments.desired[0].gpus is required",
            ),
            (
                "plan_layout",
                r#"{"desired":[{"profile":"chat","node_id":5,"gpus":[0]}]}"#,
                "arguments.desired[0].node_id must be a string (got integer)",
            ),
            (
                "plan_layout",
                r#"{"desired":[],"profile_patches":[]}"#,
                "arguments.profile_patches must be an object (got array)",
            ),
        ] {
            let body = call(name, args);
            assert_eq!(
                answer(&body),
                format!(
                    r#"{{"jsonrpc":"2.0","id":3,"error":{{"code":-32602,"message":"invalid params: {name}: {}"}}}}"#,
                    problem.replace('"', "\\\"")
                ),
                "{name} {args}"
            );
        }
        // Valid arguments reach the tool unchanged: optional members null
        // or absent, integral floats as integers, untyped and undeclared
        // members passed through to the route handler.
        for (name, args) in [
            ("list_nodes", "{}"),
            ("list_nodes", r#"{"extra":1}"#),
            ("get_layout_run", "{}"),
            ("get_layout_run", r#"{"run_id":null}"#),
            (
                "spawn_service",
                r#"{"profile":"chat","node_id":"a","gpus":[0,1.0],"port":19000,"device":"cpu"}"#,
            ),
            ("spawn_service", r#"{"profile":"nope","device":null}"#),
            // v0.9.7 forwards a string gpus to the agent (see accepted_schema).
            (
                "spawn_service",
                r#"{"profile":"chat","node_id":"gpu1","gpus":"0"}"#,
            ),
            ("stop_service", r#"{"id":"s","node_id":"ghost"}"#),
            (
                "plan_layout",
                r#"{"desired":[{"profile":"chat","node_id":"a","gpus":[],"vram_mb":{"0":100}}],"pin":false}"#,
            ),
            ("plan_layout", r#"{"desired":[],"x":1e400}"#),
            (
                "apply_layout",
                r#"{"desired":[],"confirm":true,"wait_s":null,"health_timeout_s":5}"#,
            ),
        ] {
            let Step::Call {
                name: called,
                args: got,
                ..
            } = step(&call(name, args))
            else {
                panic!("{name} {args} refused: {}", answer(&call(name, args)))
            };
            assert_eq!(called, name);
            assert_eq!(got, hjson::parse_str(args).unwrap(), "{name} {args}");
        }
        // Every advertised tool has a schema the checker reads, and the
        // advertised one is v0.9.7's: only the checked one is widened.
        for name in TOOL_NAMES {
            let schema = input_schema(name).unwrap();
            assert_eq!(schema.get("type").and_then(HValue::as_str), Some("object"));
            assert!(accepted_schema(name).is_some(), "{name}");
        }
        let advertised = input_schema("spawn_service").unwrap();
        let gpus = advertised.get("properties").and_then(|p| p.get("gpus"));
        assert_eq!(
            gpus.and_then(|g| g.get("type")).and_then(HValue::as_str),
            Some("array")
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
