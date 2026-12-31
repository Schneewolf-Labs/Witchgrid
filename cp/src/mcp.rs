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

/// Concise operator guidance advertised in `initialize.result.instructions`.
pub const SERVER_INSTRUCTIONS: &str = "Witchgrid inference cluster control plane. \
Start with fleet_status or get_layout (or read witchgrid://status, witchgrid://layout, or resource templates like witchgrid://profiles/{name}). \
Always dry-run before mutating: call preview_placement before spawn_service, and plan_layout before apply_layout (confirm: true). \
Use get_service_logs, check_ready, and probe_inference to diagnose or verify services; use restart_service for in-place restarts and engine_status to inspect node runtimes. \
Use reserve_node/release_reservation for leased training exclusions (with optional eviction) and set_node_state(state=\"draining\") before maintenance.";

/// The `tools` array advertised by `tools/list`.
pub const TOOLS_JSON: &str = include_str!("mcp_tools.json");

/// Tool names in `mcp_tools.json` order.
pub const TOOL_NAMES: [&str; 53] = [
    // Core 12 (preserved original order)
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
    // Fleet diagnostics, readiness, preview, config
    "check_ready",
    "preview_placement",
    "get_service_logs",
    "list_capabilities",
    "list_transfers",
    "get_config",
    "update_settings",
    // Node operations & hygiene
    "set_node_state",
    "set_node_auto_restart",
    "kill_unmanaged",
    "manage_scan_dirs",
    // Profiles & aliases
    "get_profile",
    "create_profile",
    "update_profile",
    "delete_profile",
    "list_aliases",
    "upsert_alias",
    "delete_alias",
    // Models, distribution, HuggingFace
    "distribute_model",
    "delete_model",
    "hf_search",
    "hf_files",
    "pull_hf_model",
    // Benchmarking
    "run_bench",
    "get_bench",
    // Fleet lifecycle, engines, HF discovery, idle, verification & metrics
    "delete_node",
    "rescan_node",
    "engine_status",
    "install_engine",
    "activate_engine",
    "hf_discover",
    "hf_card",
    "touch_idle",
    "get_idle_status",
    "restart_service",
    "probe_inference",
    "get_metrics",
    // Leased node/GPU reservations
    "list_reservations",
    "reserve_node",
    "renew_reservation",
    "release_reservation",
];

/// Read-only live resources exposed via `resources/list` and `resources/read`.
pub struct ResourceSpec {
    pub uri: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub mime_type: &'static str,
}

pub const RESOURCES: &[ResourceSpec] = &[
    ResourceSpec {
        uri: "witchgrid://status",
        name: "fleet-status",
        description: "Live fleet snapshot: registered nodes, running services, and recent events.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://nodes",
        name: "nodes",
        description: "Registered fleet nodes with GPU/VRAM/RAM/CPU hardware, liveness, and operator state.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://services",
        name: "services",
        description: "Running inference services across all nodes with profile, port, pid, device, and liveness.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://layout",
        name: "layout",
        description: "Measured per-GPU memory layout and the `desired` array accepted by plan_layout/apply_layout.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://profiles",
        name: "profiles",
        description: "All configured service profiles with intent, model_alias, device, and pins.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://aliases",
        name: "aliases",
        description: "Profile aliases mapping logical names to target profiles.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://catalog",
        name: "catalog",
        description: "GGUF model catalog aggregated across reachable nodes.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://capabilities",
        name: "capabilities",
        description: "Which nodes can run which profiles/models given hardware and cached files.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://transfers",
        name: "transfers",
        description: "In-flight and recent HuggingFace pulls and LAN peer model transfers.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://config",
        name: "config",
        description: "Control-plane version, auth flags, stale window, and runtime settings.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://metrics",
        name: "metrics",
        description: "Prometheus exposition metrics for fleet nodes, GPUs, memory, power, and temperature.",
        mime_type: "text/plain; version=0.0.4",
    },
    ResourceSpec {
        uri: "witchgrid://idle",
        name: "idle-status",
        description: "Idle scale-to-zero timers, in-flight request counts, and remaining idle windows.",
        mime_type: "application/json",
    },
    ResourceSpec {
        uri: "witchgrid://reservations",
        name: "reservations",
        description: "Active leased node and GPU reservations blocking placement and auto-spawn.",
        mime_type: "application/json",
    },
];

/// Parameterized resource templates exposed via `resources/templates/list`.
pub struct ResourceTemplateSpec {
    pub uri_template: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub mime_type: &'static str,
}

pub const RESOURCE_TEMPLATES: &[ResourceTemplateSpec] = &[
    ResourceTemplateSpec {
        uri_template: "witchgrid://profiles/{name}",
        name: "profile-detail",
        description: "Full JSON definition of a single service profile by name.",
        mime_type: "application/json",
    },
    ResourceTemplateSpec {
        uri_template: "witchgrid://services/{node_id}/{id}/logs",
        name: "service-logs",
        description: "Recent stdout/stderr log output for a running or exited service on a node.",
        mime_type: "text/plain",
    },
    ResourceTemplateSpec {
        uri_template: "witchgrid://layout/runs/{run_id}",
        name: "layout-run",
        description: "Status, step progress, and errors for a declarative layout apply run.",
        mime_type: "application/json",
    },
];

/// Built-in operator workflow prompts exposed via `prompts/list` and `prompts/get`.
pub struct PromptArgSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub required: bool,
}

pub struct PromptSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub arguments: &'static [PromptArgSpec],
}

pub const PROMPTS: &[PromptSpec] = &[
    PromptSpec {
        name: "fleet-triage",
        description: "Diagnose unhealthy or offline nodes, failed or loading services, and stray VRAM hogs.",
        arguments: &[PromptArgSpec {
            name: "node_id",
            description: "Optional node_id to focus triage on.",
            required: false,
        }],
    },
    PromptSpec {
        name: "rebalance-layout",
        description: "Inspect live GPU/RAM layout, draft a safe plan_layout for a desired workload goal, and review before applying.",
        arguments: &[PromptArgSpec {
            name: "goal",
            description: "Desired workload or placement change (e.g. 'run chat on gpu-node-1 GPU 0 with 64k context').",
            required: true,
        }],
    },
    PromptSpec {
        name: "deploy-model",
        description: "End-to-end workflow to locate or pull a GGUF, distribute if needed, configure profile, preview placement, deploy, and verify readiness.",
        arguments: &[
            PromptArgSpec {
                name: "model_or_profile",
                description: "Target model alias, HuggingFace query/repo, or profile name.",
                required: true,
            },
            PromptArgSpec {
                name: "target_node",
                description: "Optional preferred node_id.",
                required: false,
            },
            PromptArgSpec {
                name: "device",
                description: "Optional device preference: auto, gpu, or cpu.",
                required: false,
            },
        ],
    },
    PromptSpec {
        name: "drain-node",
        description: "Safely drain a node, migrate its running services to live peers via declarative layout, and verify zero services remain.",
        arguments: &[PromptArgSpec {
            name: "node_id",
            description: "Node id to drain for maintenance.",
            required: true,
        }],
    },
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
    /// `resources/read` of a known `witchgrid://` resource or template URI.
    ResourceRead { id: HValue, uri: String },
}

/// JSON-RPC 2.0 and MCP error codes.
pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const RESOURCE_NOT_FOUND: i64 = -32002;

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
    if !matches!(
        method,
        "initialize"
            | "ping"
            | "tools/list"
            | "tools/call"
            | "resources/list"
            | "resources/templates/list"
            | "resources/read"
            | "prompts/list"
            | "prompts/get"
    ) {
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
                        obj(vec![
                            ("tools", obj(vec![("listChanged", HValue::Bool(false))])),
                            (
                                "resources",
                                obj(vec![
                                    ("subscribe", HValue::Bool(false)),
                                    ("listChanged", HValue::Bool(false)),
                                ]),
                            ),
                            ("prompts", obj(vec![("listChanged", HValue::Bool(false))])),
                        ]),
                    ),
                    (
                        "serverInfo",
                        obj(vec![
                            ("name", text("witchgrid-cp")),
                            ("version", text(VERSION)),
                        ]),
                    ),
                    ("instructions", text(SERVER_INSTRUCTIONS)),
                ]),
            ))
        }
        "ping" => Step::Answer(rpc_result(id, HValue::Obj(Vec::new()))),
        "tools/list" => Step::Answer(rpc_result(id, obj(vec![("tools", tools().clone())]))),
        "resources/list" => {
            Step::Answer(rpc_result(id, obj(vec![("resources", resources_list())])))
        }
        "resources/templates/list" => Step::Answer(rpc_result(
            id,
            obj(vec![("resourceTemplates", resource_templates_list())]),
        )),
        "resources/read" => {
            let Some(uri) = param("uri") else {
                return Step::Answer(rpc_error(
                    id,
                    INVALID_PARAMS,
                    "invalid params: resources/read needs a uri",
                ));
            };
            let Some(uri_str) = uri.as_str() else {
                let message = format!(
                    "invalid params: uri must be a string (got {})",
                    schema_type(uri)
                );
                return Step::Answer(rpc_error(id, INVALID_PARAMS, &message));
            };
            if parse_resource_uri(uri_str).is_none() {
                let message = format!("resource not found: {uri_str}");
                return Step::Answer(rpc_error(id, RESOURCE_NOT_FOUND, &message));
            }
            Step::ResourceRead {
                id,
                uri: uri_str.to_owned(),
            }
        }
        "prompts/list" => Step::Answer(rpc_result(id, obj(vec![("prompts", prompts_list())]))),
        "prompts/get" => {
            let Some(name) = param("name") else {
                return Step::Answer(rpc_error(
                    id,
                    INVALID_PARAMS,
                    "invalid params: prompts/get needs a name",
                ));
            };
            let Some(prompt) = name
                .as_str()
                .and_then(|n| PROMPTS.iter().find(|p| p.name == n))
            else {
                let message = format!("unknown prompt: {}", name.concat_text());
                return Step::Answer(rpc_error(id, INVALID_PARAMS, &message));
            };
            let args = match param("arguments") {
                None => HValue::Obj(Vec::new()),
                Some(args @ HValue::Obj(_)) => args.clone(),
                Some(other) => {
                    let message = format!(
                        "invalid params: {}: arguments must be an object (got {})",
                        prompt.name,
                        schema_type(other)
                    );
                    return Step::Answer(rpc_error(id, INVALID_PARAMS, &message));
                }
            };
            match render_prompt(prompt, &args) {
                Ok(result) => Step::Answer(rpc_result(id, result)),
                Err(problem) => {
                    let message = format!("invalid params: {}: {problem}", prompt.name);
                    Step::Answer(rpc_error(id, INVALID_PARAMS, &message))
                }
            }
        }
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

fn resources_list() -> HValue {
    HValue::Arr(
        RESOURCES
            .iter()
            .map(|r| {
                obj(vec![
                    ("uri", text(r.uri)),
                    ("name", text(r.name)),
                    ("description", text(r.description)),
                    ("mimeType", text(r.mime_type)),
                ])
            })
            .collect(),
    )
}

fn resource_templates_list() -> HValue {
    HValue::Arr(
        RESOURCE_TEMPLATES
            .iter()
            .map(|t| {
                obj(vec![
                    ("uriTemplate", text(t.uri_template)),
                    ("name", text(t.name)),
                    ("description", text(t.description)),
                    ("mimeType", text(t.mime_type)),
                ])
            })
            .collect(),
    )
}

enum ParsedResource<'a> {
    Static(&'static ResourceSpec),
    Profile(&'a str),
    ServiceLogs { node_id: &'a str, id: &'a str },
    LayoutRun(&'a str),
}

fn parse_resource_uri(uri: &str) -> Option<ParsedResource<'_>> {
    if let Some(spec) = RESOURCES.iter().find(|r| r.uri == uri) {
        return Some(ParsedResource::Static(spec));
    }
    if let Some(name) = uri.strip_prefix("witchgrid://profiles/")
        && safe_segment("name", name).is_ok()
    {
        return Some(ParsedResource::Profile(name));
    }
    if let Some(rest) = uri.strip_prefix("witchgrid://services/")
        && let Some(inner) = rest.strip_suffix("/logs")
        && let Some((node_id, id)) = inner.split_once('/')
        && safe_segment("node_id", node_id).is_ok()
        && safe_segment("id", id).is_ok()
    {
        return Some(ParsedResource::ServiceLogs { node_id, id });
    }
    if let Some(run_id) = uri.strip_prefix("witchgrid://layout/runs/")
        && safe_segment("run_id", run_id).is_ok()
    {
        return Some(ParsedResource::LayoutRun(run_id));
    }
    None
}

fn prompts_list() -> HValue {
    HValue::Arr(
        PROMPTS
            .iter()
            .map(|p| {
                let args = HValue::Arr(
                    p.arguments
                        .iter()
                        .map(|a| {
                            obj(vec![
                                ("name", text(a.name)),
                                ("description", text(a.description)),
                                ("required", HValue::Bool(a.required)),
                            ])
                        })
                        .collect(),
                );
                obj(vec![
                    ("name", text(p.name)),
                    ("description", text(p.description)),
                    ("arguments", args),
                ])
            })
            .collect(),
    )
}

fn render_prompt(prompt: &PromptSpec, args: &HValue) -> Result<HValue, String> {
    let mut values: Vec<(&str, String)> = Vec::new();
    for spec in prompt.arguments {
        match args.field(spec.name) {
            None if spec.required => {
                return Err(format!("arguments.{} is required", spec.name));
            }
            None => {}
            Some(HValue::Str(s)) => values.push((spec.name, s.clone())),
            Some(other) => {
                return Err(format!(
                    "arguments.{} must be a string (got {})",
                    spec.name,
                    schema_type(other)
                ));
            }
        }
    }
    let get = |k: &str| {
        values
            .iter()
            .find(|(name, _)| *name == k)
            .map(|(_, v)| v.as_str())
    };
    let body = match prompt.name {
        "fleet-triage" => {
            let focus = get("node_id")
                .map(|n| format!(" Focus especially on node `{n}`."))
                .unwrap_or_default();
            format!(
                "Run a failure-first Witchgrid fleet triage.{focus}\n\
                 1. Call `fleet_status` (or read `witchgrid://status`) and `list_nodes` to identify stale/offline nodes, draining/disabled nodes, high GPU temps/VRAM pressure, and any unmanaged GPU processes.\n\
                 2. Call `list_services` and check for non-alive or unexpectedly stopped services.\n\
                 3. For any unhealthy or loading service, call `check_ready` and `get_service_logs` with `tail_lines: 80` to extract the root cause.\n\
                 4. Summarize findings concisely (healthy vs degraded), and propose exact remediation tool calls (e.g., `kill_unmanaged`, `stop_service`, `plan_layout`, or `set_node_state`) before executing destructive changes."
            )
        }
        "rebalance-layout" => {
            let goal = get("goal").unwrap_or("");
            format!(
                "Plan a safe Witchgrid layout change for this goal: {goal}\n\
                 1. Call `get_layout`, `list_profiles`, and `list_catalog` to inspect measured per-GPU VRAM, current `desired` entries, and which nodes already hold the required GGUF files.\n\
                 2. Construct an updated `desired` list (plus `profile_patches` if context/device/model settings need to change; use `gpus: []` for CPU placement).\n\
                 3. Call `plan_layout` (dry run) and inspect every step, projected GPU headroom, and expected service downtime.\n\
                 4. If infeasible due to missing files or VRAM overflow, report the exact bottleneck (suggesting `distribute_model`, context adjustment, or GPU move). Once feasible, present the plan and wait for confirmation before calling `apply_layout(confirm: true)`."
            )
        }
        "deploy-model" => {
            let target = get("model_or_profile").unwrap_or("");
            let node_hint = get("target_node")
                .map(|n| format!(" Preferred node: `{n}`."))
                .unwrap_or_default();
            let device_hint = get("device")
                .map(|d| format!(" Preferred device: `{d}`."))
                .unwrap_or_default();
            format!(
                "Deploy `{target}` on Witchgrid.{node_hint}{device_hint}\n\
                 1. Inspect `list_profiles`, `list_catalog`, and `list_capabilities` to see if a profile and GGUF already exist on the target node.\n\
                 2. If the GGUF is missing: either `distribute_model` from a LAN peer that has it, or use `hf_search` -> `hf_files` -> `pull_hf_model` and monitor with `list_transfers`.\n\
                 3. Ensure a profile exists (`get_profile` / `create_profile` / `update_profile`).\n\
                 4. Run `preview_placement` (or `get_layout` + `plan_layout` if rebalancing existing services) to confirm capacity before spawning.\n\
                 5. Deploy (`spawn_service` or `apply_layout(confirm: true)`), then verify with `resolve_profile` and `check_ready` (and `get_service_logs` if not ready)."
            )
        }
        "drain-node" => {
            let node = get("node_id").unwrap_or("");
            format!(
                "Safely drain Witchgrid node `{node}` for maintenance.\n\
                 1. Inspect `list_nodes`, `list_services`, and `get_layout` to see every service currently running on `{node}` and available capacity on live peers.\n\
                 2. Call `set_node_state(node_id: \"{node}\", state: \"draining\")` so no new workloads land on `{node}`.\n\
                 3. For any running services on `{node}`, verify target peer nodes have the required GGUFs (`list_catalog`, using `distribute_model` if needed), then run `plan_layout` moving those entries off `{node}`.\n\
                 4. After review, apply with `apply_layout(confirm: true)` (or `stop_service` if a service should simply stop) and confirm via `list_services` that zero services remain on `{node}`.\n\
                 5. Note the return-to-service step: `set_node_state(node_id: \"{node}\", state: \"active\")` once maintenance finishes."
            )
        }
        _ => String::new(),
    };
    Ok(obj(vec![
        ("description", text(prompt.description)),
        (
            "messages",
            HValue::Arr(vec![obj(vec![
                ("role", text("user")),
                (
                    "content",
                    obj(vec![("type", text("text")), ("text", text(&body))]),
                ),
            ])]),
        ),
    ]))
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

fn get(path: String) -> Req {
    synthesized("GET", path, String::new())
}

fn delete(path: String) -> Req {
    synthesized("DELETE", path, String::new())
}

fn post(path: &str, args: &HValue) -> Result<Req, Internal> {
    Ok(synthesized("POST", path.to_owned(), stringify(args)?))
}

fn put(path: String, body: &HValue) -> Result<Req, Internal> {
    Ok(synthesized("PUT", path, stringify(body)?))
}

fn patch(path: String, body: &HValue) -> Result<Req, Internal> {
    Ok(synthesized("PATCH", path, stringify(body)?))
}

/// `"" + (args?.key ?? "")`.
fn arg_text(args: &HValue, key: &str) -> Result<String, Internal> {
    Ok(hrt::opt(args, key)?.map_or_else(String::new, HValue::concat_text))
}

/// Reject empty or path-injecting identifiers before interpolating into a
/// synthesized route path.
fn safe_segment<'a>(label: &str, value: &'a str) -> Result<&'a str, Reply> {
    if value.is_empty()
        || value.contains('/')
        || value.contains('?')
        || value.contains('#')
        || value.contains('\0')
    {
        return Err(Reply::value(
            400,
            &serde_json::json!({"error": format!("invalid {label}: must be a non-empty path segment")}),
        ));
    }
    Ok(value)
}

/// Keep at most the last `max_lines` lines of `text`.
fn trim_tail_lines(body: &str, max_lines: usize) -> String {
    if max_lines == 0 {
        return String::new();
    }
    let lines: Vec<&str> = body.lines().collect();
    if lines.len() <= max_lines {
        return body.to_owned();
    }
    let mut out = lines[lines.len() - max_lines..].join("\n");
    if body.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// `mcp_invoke`: run one tool through the route's own handler.
async fn invoke(app: &Arc<App>, name: &str, args: &HValue) -> HResult<Reply> {
    match name {
        "list_nodes" => crate::registry::list_nodes(app),
        "list_services" => crate::services::list_services(app).await,
        "list_profiles" => crate::profiles::list_profiles(app),
        "list_catalog" => crate::models::list_catalog(app),
        "fleet_status" => Box::pin(crate::events::handle_state(app)).await,
        "resolve_profile" => {
            let path = format!("/resolve/{}", arg_text(args, "profile")?);
            crate::services::resolve_target(app, &path).await
        }
        "spawn_service" => {
            let req = post("/services", args)?;
            Box::pin(crate::placement::spawn(app, &req)).await
        }
        "stop_service" => crate::services::stop_service(app, &post("/services/stop", args)?).await,
        "get_layout" => Box::pin(crate::layout_api::get_layout(app)).await,
        "plan_layout" => {
            let req = post("/api/layout/plan", args)?;
            Box::pin(crate::layout_api::plan(app, &req)).await
        }
        "apply_layout" => {
            let mut a = args.clone();
            if hrt::opt(&a, "wait_s")?.is_none() {
                a.set("wait_s", HValue::Int(APPLY_WAIT_S))?;
            }
            let req = post("/api/layout/apply", &a)?;
            Box::pin(crate::layout_api::apply(app, &req)).await
        }
        // The argument is a name, not a URL: a `?` in it is kept (C79).
        "get_layout_run" => crate::layout_api::get_run_by_id(app, &arg_text(args, "run_id")?),
        "check_ready" => {
            let profile = arg_text(args, "profile")?;
            let profile = match safe_segment("profile", &profile) {
                Ok(p) => p,
                Err(reply) => return Ok(reply),
            };
            crate::services::ready(app, &get(format!("/api/ready/{profile}"))).await
        }
        "preview_placement" => {
            crate::placement::preview(app, &post("/api/placement_preview", args)?)
        }
        "get_service_logs" => {
            let node_id = arg_text(args, "node_id")?;
            let node_id = match safe_segment("node_id", &node_id) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            let id = arg_text(args, "id")?;
            if id.is_empty() || id.contains('?') || id.contains('\0') {
                return Ok(Reply::json(400, r#"{"error":"invalid service id"}"#));
            }
            let tail_lines = match hrt::opt(args, "tail_lines")? {
                None => None,
                Some(HValue::Int(n)) if *n > 0 => Some(*n as usize),
                Some(HValue::Float(f)) if f.is_finite() && f.fract() == 0.0 && *f > 0.0 => {
                    Some(*f as usize)
                }
                _ => {
                    return Ok(Reply::json(
                        400,
                        r#"{"error":"tail_lines must be a positive integer"}"#,
                    ));
                }
            };
            let mut reply =
                crate::proxies::service_log(app, &get(format!("/services/log/{node_id}/{id}")))
                    .await?;
            if let Some(limit) = tail_lines
                && (200..300).contains(&reply.status)
            {
                let text = match reply.raw.take() {
                    Some(raw) => String::from_utf8_lossy(&raw).into_owned(),
                    None => reply.body,
                };
                reply.body = trim_tail_lines(&text, limit);
            }
            Ok(reply)
        }
        "list_capabilities" => crate::models::list_capabilities(app).await,
        "list_transfers" => crate::models::list_transfers(app).await,
        "get_config" => crate::settings::get_config(app),
        "update_settings" => {
            let body = hrt::opt(args, "settings")?
                .cloned()
                .unwrap_or(HValue::Obj(Vec::new()));
            crate::settings::update_settings(app, &put("/api/settings".to_owned(), &body)?)
        }
        "set_node_state" => {
            let node_id = arg_text(args, "node_id")?;
            let node_id = match safe_segment("node_id", &node_id) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            let state = arg_text(args, "state")?;
            let body = obj(vec![("state", text(&state))]);
            crate::registry::patch_node(app, &patch(format!("/api/nodes/{node_id}"), &body)?)
        }
        "set_node_auto_restart" => {
            let node_id = arg_text(args, "node_id")?;
            let node_id = match safe_segment("node_id", &node_id) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            let on = hrt::opt(args, "auto_restart")?
                .cloned()
                .unwrap_or(HValue::Null);
            let body = obj(vec![("auto_restart", on)]);
            crate::proxies::node_subresource(
                app,
                &put(format!("/api/nodes/{node_id}/auto-restart"), &body)?,
            )
            .await
        }
        "kill_unmanaged" => {
            crate::proxies::kill_unmanaged(app, &post("/unmanaged/kill", args)?).await
        }
        "manage_scan_dirs" => crate::proxies::scan_dirs(app, &post("/api/scan-dirs", args)?).await,
        "get_profile" => {
            let name = arg_text(args, "name")?;
            let name = match safe_segment("name", &name) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            crate::profiles::get_profile(app, &get(format!("/api/profiles/{name}")))
        }
        "create_profile" => crate::profiles::create_profile(app, &post("/api/profiles", args)?),
        "update_profile" => {
            let name = arg_text(args, "name")?;
            let name = match safe_segment("name", &name) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            let body = hrt::opt(args, "profile")?
                .cloned()
                .unwrap_or(HValue::Obj(Vec::new()));
            crate::profiles::update_profile(app, &put(format!("/api/profiles/{name}"), &body)?)
        }
        "delete_profile" => {
            let name = arg_text(args, "name")?;
            let name = match safe_segment("name", &name) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            crate::profiles::delete_profile(app, &delete(format!("/api/profiles/{name}"))).await
        }
        "list_aliases" => crate::profiles::list_aliases(app),
        "upsert_alias" => {
            crate::profiles::upsert_alias(app, &put("/api/profile-aliases".to_owned(), args)?)
        }
        "delete_alias" => {
            let alias = arg_text(args, "alias")?;
            let alias = match safe_segment("alias", &alias) {
                Ok(a) => a,
                Err(reply) => return Ok(reply),
            };
            crate::profiles::delete_alias(app, &delete(format!("/api/profile-aliases/{alias}")))
        }
        "distribute_model" => {
            crate::models::distribute(app, &post("/models/distribute", args)?).await
        }
        "delete_model" => crate::proxies::model_delete(app, &post("/models/delete", args)?).await,
        "hf_search" => crate::hf::search(app, &post("/api/hf/search", args)?).await,
        "hf_files" => crate::hf::files(app, &post("/api/hf/files", args)?).await,
        "pull_hf_model" => crate::hf::pull_hf(app, &post("/models/pull_hf", args)?).await,
        "run_bench" => crate::bench::create(app, &post("/api/bench", args)?),
        "get_bench" => {
            let id = arg_text(args, "id")?;
            if id.is_empty() {
                crate::bench::list(app)
            } else {
                let id = match safe_segment("id", &id) {
                    Ok(v) => v,
                    Err(reply) => return Ok(reply),
                };
                crate::bench::get(app, &get(format!("/api/bench/{id}")))
            }
        }
        "delete_node" => {
            let node_id = arg_text(args, "node_id")?;
            let node_id = match safe_segment("node_id", &node_id) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            let force = matches!(hrt::opt(args, "force")?, Some(HValue::Bool(true)));
            let path = if force {
                format!("/api/nodes/{node_id}?force=true")
            } else {
                format!("/api/nodes/{node_id}")
            };
            crate::registry::delete_node(app, &delete(path))
        }
        "rescan_node" => {
            let node_id = arg_text(args, "node_id")?;
            let node_id = match safe_segment("node_id", &node_id) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            crate::proxies::node_subresource(
                app,
                &synthesized(
                    "POST",
                    format!("/api/nodes/{node_id}/rescan"),
                    String::new(),
                ),
            )
            .await
        }
        "engine_status" => Box::pin(invoke_engine_status(app, args)).await,
        "install_engine" => {
            let node_id = arg_text(args, "node_id")?;
            let node_id = match safe_segment("node_id", &node_id) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            let engine = engine_arg(args)?;
            let tag = arg_text(args, "tag")?;
            let flavor = arg_text(args, "flavor")?;
            let body = obj(vec![("tag", text(&tag)), ("flavor", text(&flavor))]);
            crate::proxies::node_subresource(
                app,
                &post(&format!("/api/nodes/{node_id}/{engine}/install"), &body)?,
            )
            .await
        }
        "activate_engine" => {
            let node_id = arg_text(args, "node_id")?;
            let node_id = match safe_segment("node_id", &node_id) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            let engine = engine_arg(args)?;
            let tag = arg_text(args, "tag")?;
            let body = obj(vec![("tag", text(&tag))]);
            crate::proxies::node_subresource(
                app,
                &post(&format!("/api/nodes/{node_id}/{engine}/activate"), &body)?,
            )
            .await
        }
        "hf_discover" => crate::hf::discover(app, &post("/api/hf/discover", args)?).await,
        "hf_card" => crate::hf::card(app, &post("/api/hf/card", args)?).await,
        "touch_idle" => {
            let profile = arg_text(args, "profile")?;
            let profile = match safe_segment("profile", &profile) {
                Ok(p) => p,
                Err(reply) => return Ok(reply),
            };
            crate::idle::touch_route(
                app,
                &synthesized("POST", format!("/api/idle/touch/{profile}"), String::new()),
            )
        }
        "get_idle_status" => crate::idle::status_route(app),
        "restart_service" => Box::pin(invoke_restart_service(app, args)).await,
        "probe_inference" => Box::pin(invoke_probe_inference(app, args)).await,
        "get_metrics" => crate::metrics::handle(app),
        "list_reservations" => {
            let node_id = arg_text(args, "node_id")?;
            let path = if node_id.is_empty() {
                "/api/reservations".to_owned()
            } else {
                let node_id = match safe_segment("node_id", &node_id) {
                    Ok(n) => n,
                    Err(reply) => return Ok(reply),
                };
                format!("/api/reservations?node_id={node_id}")
            };
            crate::reservations::list_reservations(app, &get(path))
        }
        "reserve_node" => {
            let node_id = arg_text(args, "node_id")?;
            let node_id = match safe_segment("node_id", &node_id) {
                Ok(n) => n,
                Err(reply) => return Ok(reply),
            };
            let req = post(&format!("/api/nodes/{node_id}/reservations"), args)?;
            Box::pin(crate::reservations::create_reservation(app, node_id, &req)).await
        }
        "renew_reservation" => {
            let id = arg_text(args, "id")?;
            let id = match safe_segment("id", &id) {
                Ok(v) => v,
                Err(reply) => return Ok(reply),
            };
            crate::reservations::renew_reservation(
                app,
                &post(&format!("/api/reservations/{id}/renew"), args)?,
            )
        }
        "release_reservation" => {
            let id = arg_text(args, "id")?;
            let id = match safe_segment("id", &id) {
                Ok(v) => v,
                Err(reply) => return Ok(reply),
            };
            crate::reservations::delete_reservation(app, &delete(format!("/api/reservations/{id}")))
        }
        other => Ok(Reply::value(
            404,
            &serde_json::json!({"error": format!("unknown tool: {other}")}),
        )),
    }
}

fn engine_arg(args: &HValue) -> Result<String, Internal> {
    let e = arg_text(args, "engine")?;
    if e.is_empty() {
        Ok("llama_cpp".to_owned())
    } else {
        Ok(e)
    }
}

async fn invoke_engine_status(app: &Arc<App>, args: &HValue) -> HResult<Reply> {
    let node_id = arg_text(args, "node_id")?;
    let node_id = match safe_segment("node_id", &node_id) {
        Ok(n) => n,
        Err(reply) => return Ok(reply),
    };
    let engine = engine_arg(args)?;
    let installed_reply = crate::proxies::node_subresource(
        app,
        &get(format!("/api/nodes/{node_id}/{engine}/installed")),
    )
    .await?;
    let flavor_reply = crate::proxies::node_subresource(
        app,
        &get(format!("/api/nodes/{node_id}/{engine}/flavor")),
    )
    .await?;
    let inst_ok = (200..300).contains(&installed_reply.status);
    let flav_ok = (200..300).contains(&flavor_reply.status);
    if !inst_ok && !flav_ok {
        return Ok(installed_reply);
    }
    let parse_reply = |r: &Reply| -> serde_json::Value {
        let text = match &r.raw {
            Some(raw) => String::from_utf8_lossy(raw).into_owned(),
            None => r.body.clone(),
        };
        serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text))
    };
    let inst_val = if inst_ok {
        parse_reply(&installed_reply)
    } else {
        serde_json::json!({"status": installed_reply.status, "error": parse_reply(&installed_reply)})
    };
    let flav_val = if flav_ok {
        parse_reply(&flavor_reply)
    } else {
        serde_json::json!({"status": flavor_reply.status, "error": parse_reply(&flavor_reply)})
    };
    let installed_list = inst_val
        .get("installed")
        .cloned()
        .unwrap_or_else(|| inst_val.clone());
    let current_path = inst_val
        .get("current_path")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    Ok(Reply::value(
        200,
        &serde_json::json!({
            "node_id": node_id,
            "engine": engine,
            "installed": installed_list,
            "current_path": current_path,
            "flavor": flav_val,
        }),
    ))
}

async fn invoke_restart_service(app: &Arc<App>, args: &HValue) -> HResult<Reply> {
    let id = arg_text(args, "id")?;
    let node_id = arg_text(args, "node_id")?;
    if id.is_empty() || node_id.is_empty() {
        return Ok(Reply::json(
            400,
            r#"{"error":"id and node_id are required"}"#,
        ));
    }
    let collected = crate::services::collect_services(app).await?;
    let Some(svc) = collected.services.iter().find(|s| {
        s.get("id").and_then(serde_json::Value::as_str) == Some(id.as_str())
            && s.get("node_id").and_then(serde_json::Value::as_str) == Some(node_id.as_str())
    }) else {
        return Ok(Reply::value(
            404,
            &serde_json::json!({"error": format!("service '{id}' not found on node '{node_id}'")}),
        ));
    };
    let Some(profile) = svc.get("profile").and_then(serde_json::Value::as_str) else {
        return Ok(Reply::value(
            500,
            &serde_json::json!({"error": format!("service '{id}' has no profile name")}),
        ));
    };
    let mut stop_fields = vec![("id", text(&id)), ("node_id", text(&node_id))];
    if let Some(grace) = hrt::opt(args, "grace_s")? {
        stop_fields.push(("grace_s", grace.clone()));
    }
    let stop_body = obj(stop_fields);
    let stop_reply =
        crate::services::stop_service(app, &post("/services/stop", &stop_body)?).await?;
    if !(200..300).contains(&stop_reply.status) {
        return Ok(stop_reply);
    }
    let mut spawn_fields = vec![("profile", text(profile)), ("node_id", text(&node_id))];
    if let Some(port) = svc.get("port").and_then(serde_json::Value::as_i64) {
        spawn_fields.push(("port", HValue::Int(port)));
    }
    let is_cpu = match svc.get("gpus") {
        Some(serde_json::Value::Array(arr)) if !arr.is_empty() => {
            let gpus: Vec<HValue> = arr
                .iter()
                .filter_map(|v| v.as_i64().map(HValue::Int))
                .collect();
            if !gpus.is_empty() {
                spawn_fields.push(("gpus", HValue::Arr(gpus)));
                false
            } else {
                true
            }
        }
        Some(serde_json::Value::String(s)) if !s.is_empty() => {
            spawn_fields.push(("gpus", text(s)));
            false
        }
        _ => true,
    };
    if is_cpu || svc.get("device").and_then(serde_json::Value::as_str) == Some("cpu") {
        spawn_fields.push(("device", text("cpu")));
    }
    let spawn_body = obj(spawn_fields);
    let spawn_reply = crate::placement::spawn(app, &post("/services", &spawn_body)?).await?;
    if !(200..300).contains(&spawn_reply.status) {
        return Ok(spawn_reply);
    }
    let spawned: serde_json::Value = serde_json::from_str(&spawn_reply.body)
        .unwrap_or_else(|_| serde_json::Value::String(spawn_reply.body.clone()));
    Ok(Reply::value(
        spawn_reply.status,
        &serde_json::json!({
            "restarted": true,
            "stopped_id": id,
            "service": spawned,
        }),
    ))
}

async fn invoke_probe_inference(app: &Arc<App>, args: &HValue) -> HResult<Reply> {
    let profile = arg_text(args, "profile")?;
    let profile = match safe_segment("profile", &profile) {
        Ok(p) => p,
        Err(reply) => return Ok(reply),
    };
    let prompt_in = arg_text(args, "prompt")?;
    let prompt = if prompt_in.is_empty() {
        "Reply with OK".to_owned()
    } else {
        prompt_in
    };
    let max_tokens = match hrt::opt(args, "max_tokens")? {
        Some(HValue::Int(n)) => (*n).clamp(1, 128),
        Some(HValue::Float(f)) if f.is_finite() => (*f as i64).clamp(1, 128),
        _ => 8,
    };
    let payload = serde_json::json!({
        "model": profile,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
        "stream": false,
    })
    .to_string();
    let mut req = synthesized("POST", "/v1/chat/completions".to_owned(), payload);
    req.headers.insert(
        "content-type",
        axum::http::HeaderValue::from_static("application/json"),
    );
    Box::pin(crate::llama::handle_for_profile(
        app,
        &req,
        profile,
        "/v1/chat/completions",
    ))
    .await
}

/// Read one live `witchgrid://` resource or template URI through its matching
/// route handler, returning `(reply, mime_type)`.
async fn read_resource(app: &Arc<App>, uri: &str) -> HResult<(Reply, &'static str)> {
    match parse_resource_uri(uri) {
        Some(ParsedResource::Static(spec)) => {
            let reply = match spec.uri {
                "witchgrid://status" => crate::events::handle_state(app).await?,
                "witchgrid://nodes" => crate::registry::list_nodes(app)?,
                "witchgrid://services" => crate::services::list_services(app).await?,
                "witchgrid://layout" => crate::layout_api::get_layout(app).await?,
                "witchgrid://profiles" => crate::profiles::list_profiles(app)?,
                "witchgrid://aliases" => crate::profiles::list_aliases(app)?,
                "witchgrid://catalog" => crate::models::list_catalog(app)?,
                "witchgrid://capabilities" => crate::models::list_capabilities(app).await?,
                "witchgrid://transfers" => crate::models::list_transfers(app).await?,
                "witchgrid://config" => crate::settings::get_config(app)?,
                "witchgrid://metrics" => crate::metrics::handle(app)?,
                "witchgrid://idle" => crate::idle::status_route(app)?,
                "witchgrid://reservations" => {
                    crate::reservations::list_reservations(app, &get("/api/reservations".into()))?
                }
                other => Reply::value(
                    404,
                    &serde_json::json!({"error": format!("unknown resource: {other}")}),
                ),
            };
            Ok((reply, spec.mime_type))
        }
        Some(ParsedResource::Profile(name)) => Ok((
            crate::profiles::get_profile(app, &get(format!("/api/profiles/{name}")))?,
            "application/json",
        )),
        Some(ParsedResource::ServiceLogs { node_id, id }) => Ok((
            crate::proxies::service_log(app, &get(format!("/services/log/{node_id}/{id}"))).await?,
            "text/plain",
        )),
        Some(ParsedResource::LayoutRun(run_id)) => Ok((
            crate::layout_api::get_run_by_id(app, run_id)?,
            "application/json",
        )),
        None => Ok((
            Reply::value(
                404,
                &serde_json::json!({"error": format!("unknown resource: {uri}")}),
            ),
            "application/json",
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
            let (status, body) = outcome(name, Box::pin(invoke(app, name, &args)).await);
            rpc_result(id, tool_result(status, &body))
        }
        Step::ResourceRead { id, uri } => {
            let (status, mime, body) = match read_resource(app, &uri).await {
                Ok((reply, mime)) => {
                    let (status, body) = outcome(&uri, Ok(reply));
                    (status, mime, body)
                }
                Err(err) => {
                    let (status, body) = outcome(&uri, Err(err));
                    (status, "application/json", body)
                }
            };
            if (200..300).contains(&status) {
                rpc_result(
                    id,
                    obj(vec![(
                        "contents",
                        HValue::Arr(vec![obj(vec![
                            ("uri", text(&uri)),
                            ("mimeType", text(mime)),
                            ("text", text(&body)),
                        ])]),
                    )]),
                )
            } else {
                rpc_error(id, RESOURCE_NOT_FOUND, &body)
            }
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
        let init_raw = answer(r#"{"id":"x","method":"initialize"}"#);
        let init = hjson::parse_str(&init_raw).unwrap();
        assert_eq!(init.get("id"), Some(&text("x")));
        let result = init.get("result").unwrap();
        assert_eq!(
            result.get("protocolVersion"),
            Some(&text(DEFAULT_PROTOCOL_VERSION))
        );
        assert_eq!(
            result.get("serverInfo"),
            Some(&obj(vec![
                ("name", text("witchgrid-cp")),
                ("version", text(env!("CARGO_PKG_VERSION"))),
            ]))
        );
        assert_eq!(result.get("instructions"), Some(&text(SERVER_INSTRUCTIONS)));
        let caps = result.get("capabilities").unwrap();
        assert!(caps.get("tools").is_some());
        assert!(caps.get("resources").is_some());
        assert!(caps.get("prompts").is_some());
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
            assert_eq!(keys, ["name", "description", "inputSchema", "annotations"]);
            let ann = item.get("annotations").unwrap();
            for hint in [
                "readOnlyHint",
                "destructiveHint",
                "idempotentHint",
                "openWorldHint",
            ] {
                assert!(
                    matches!(ann.get(hint), Some(HValue::Bool(_))),
                    "missing boolean {hint} on {}",
                    item.get("name").and_then(HValue::as_str).unwrap_or("?")
                );
            }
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
    fn resources_and_prompts_dispatch_and_validate() {
        // resources/list advertises all live witchgrid:// URIs.
        let rlist = hjson::parse_str(&answer(r#"{"id":1,"method":"resources/list"}"#)).unwrap();
        let HValue::Arr(res_items) = rlist.get("result").unwrap().get("resources").unwrap() else {
            panic!("resources must be an array");
        };
        assert_eq!(res_items.len(), RESOURCES.len());
        let tlist =
            hjson::parse_str(&answer(r#"{"id":1,"method":"resources/templates/list"}"#)).unwrap();
        let HValue::Arr(tmpl_items) = tlist
            .get("result")
            .unwrap()
            .get("resourceTemplates")
            .unwrap()
        else {
            panic!("resourceTemplates must be an array");
        };
        assert_eq!(tmpl_items.len(), RESOURCE_TEMPLATES.len());
        assert_eq!(
            step(r#"{"id":2,"method":"resources/read","params":{"uri":"witchgrid://status"}}"#),
            Step::ResourceRead {
                id: HValue::Int(2),
                uri: "witchgrid://status".to_owned(),
            }
        );
        assert_eq!(
            step(
                r#"{"id":2,"method":"resources/read","params":{"uri":"witchgrid://profiles/chat"}}"#
            ),
            Step::ResourceRead {
                id: HValue::Int(2),
                uri: "witchgrid://profiles/chat".to_owned(),
            }
        );
        assert_eq!(
            step(
                r#"{"id":2,"method":"resources/read","params":{"uri":"witchgrid://services/sabre/svc1/logs"}}"#
            ),
            Step::ResourceRead {
                id: HValue::Int(2),
                uri: "witchgrid://services/sabre/svc1/logs".to_owned(),
            }
        );
        assert_eq!(
            step(
                r#"{"id":2,"method":"resources/read","params":{"uri":"witchgrid://layout/runs/run-1"}}"#
            ),
            Step::ResourceRead {
                id: HValue::Int(2),
                uri: "witchgrid://layout/runs/run-1".to_owned(),
            }
        );
        assert_eq!(
            code(
                r#"{"id":2,"method":"resources/read","params":{"uri":"witchgrid://profiles/bad/path"}}"#
            ),
            RESOURCE_NOT_FOUND
        );
        assert_eq!(
            code(r#"{"id":2,"method":"resources/read","params":{"uri":"witchgrid://nope"}}"#),
            RESOURCE_NOT_FOUND
        );
        assert_eq!(
            code(r#"{"id":2,"method":"resources/read","params":{}}"#),
            INVALID_PARAMS
        );
        assert_eq!(
            code(r#"{"id":2,"method":"resources/read","params":{"uri":42}}"#),
            INVALID_PARAMS
        );

        // prompts/list + prompts/get.
        let plist = hjson::parse_str(&answer(r#"{"id":3,"method":"prompts/list"}"#)).unwrap();
        let HValue::Arr(p_items) = plist.get("result").unwrap().get("prompts").unwrap() else {
            panic!("prompts must be an array");
        };
        assert_eq!(p_items.len(), PROMPTS.len());
        let triage = answer(
            r#"{"id":4,"method":"prompts/get","params":{"name":"fleet-triage","arguments":{"node_id":"sabre"}}}"#,
        );
        assert!(
            triage.contains("Focus especially on node `sabre`."),
            "{triage}"
        );
        let drain = answer(
            r#"{"id":5,"method":"prompts/get","params":{"name":"drain-node","arguments":{"node_id":"kuzure"}}}"#,
        );
        assert!(
            drain.contains("Safely drain Witchgrid node `kuzure`"),
            "{drain}"
        );
        assert_eq!(
            code(r#"{"id":6,"method":"prompts/get","params":{"name":"drain-node"}}"#),
            INVALID_PARAMS
        );
        assert_eq!(
            code(
                r#"{"id":7,"method":"prompts/get","params":{"name":"drain-node","arguments":{"node_id":9}}}"#
            ),
            INVALID_PARAMS
        );
        assert_eq!(
            code(r#"{"id":8,"method":"prompts/get","params":{"name":"unknown-prompt"}}"#),
            INVALID_PARAMS
        );

        // Helpers: safe_segment and trim_tail_lines.
        assert!(safe_segment("node_id", "sabre").is_ok());
        assert!(safe_segment("node_id", "").is_err());
        assert!(safe_segment("node_id", "a/b").is_err());
        assert!(safe_segment("node_id", "a?b=1").is_err());
        assert_eq!(trim_tail_lines("a\nb\nc\nd\n", 2), "c\nd\n");
        assert_eq!(trim_tail_lines("a\nb", 5), "a\nb");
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
