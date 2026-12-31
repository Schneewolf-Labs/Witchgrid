//! Bench runs, following v0.9.7 `cp/cp.hml` (`handle_create_bench`,
//! `handle_list_bench`, `handle_get_bench`, `bench_row_to_obj`,
//! `bench_task`, `median`, `fetch_node_build_hash`,
//! `estimate_vram_from_ingredients_or_path`; the startup reaper is
//! [`crate::db::reap_stale_bench_runs`]).
//!
//! `POST /api/bench` inserts a `queued` row and starts a detached task that
//! resolves the model on the target node, picks a GPU subset, spawns the
//! profile there through the agent (`pick_port`, `cp_post_json`), waits for
//! `/health` (120 s wall clock, C70), fires `repetitions` sequential `/completion`
//! requests, stops the service and records the medians. Spawn, port and
//! readiness reuse the placement and inference-proxy code paths
//! (`placement::pick_port`, `llama::spawn_payload`,
//! `llama::wait_for_service_ready`, `llama::buffered_exchange` with the
//! libwebsockets request head).
//!
//! Fixed release defects (C71, #65, #66). v0.9.7 answers 202 before it
//! checks anything and leaves a row `queued`/`spawning`/`running` whenever
//! its task throws. Here the request is checked before any row exists: the
//! typed parameters (the release's conversions, then `n_predict`
//! [`N_PREDICT_MIN`]..=[`N_PREDICT_MAX`] and `repetitions`
//! [`REPETITIONS_MIN`]..=[`REPETITIONS_MAX`]), the profile, its
//! `default_port` and whether the estimate can size it on the target; bad
//! input is a 400 `{"error": …}` and no row. Whatever still fails inside
//! the task ends the row in the release's own terminal `error` status with
//! completed_at set. A 2xx spawn reply without a usable `id` (not JSON, no
//! `id`, not an object) is such an error; the service is then looked up by
//! the port the bench picked in the agent's `GET /services` and stopped by
//! its id, and the error text says whether it was found.
//!
//! Safety deviation (C35): when the repetitions fail (a 2xx completion that
//! is not a JSON object, a `content` that is not a string, …), the release's
//! task dies with the spawned service still running, and the agent's
//! watchdog keeps that service alive indefinitely. The Rust task stops the
//! service before giving up.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use rusqlite::types::Value as Sql;
use serde_json::Value;

use crate::App;
use crate::hjson::{self, HValue};
use crate::hrt;
use crate::http::{Reply, Req};
use crate::hval::{self, HResult, Internal};
use crate::llama;
use crate::placement::{self, pick_gpu_subset, pick_port};
use crate::profiles::fetch_profile_by_name;
use crate::registry::{extract_host, lookup_agent};
use crate::rpc;

/// `BENCH_REQUEST_TIMEOUT_MS`.
pub const BENCH_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a bench completion may take to send its response headers: the
/// inference proxy's 600 s ([`llama::UPSTREAM_HEADERS`]). Fixed release
/// defect C61: the v0.9.7 binary gives its libwebsockets requests 20 s for
/// the headers whatever the budget passed, and llama-server sends nothing
/// on a non-streaming completion until it has finished, so a repetition
/// with a large `n_predict` failed there. Each repetition as a whole is
/// still bounded by [`BENCH_REQUEST_TIMEOUT`] (the release source's 120 s).
pub const BENCH_UPSTREAM_HEADERS: Duration = llama::UPSTREAM_HEADERS;
/// `estimate_vram_from_ingredients_or_path` fallback: `1.5 * 8000.0`.
pub const FALLBACK_ESTIMATE_MB: f64 = 1.5 * 8000.0;
/// The libwebsockets transport failure text the release records.
pub const TRANSPORT_FAILURE: &str = "HTTP request failed or timed out";
const EXCERPT_CHARS: usize = 500;

const COLUMNS: &str = "id, node_id, profile_name, build_hash, prompt, n_predict, \
     repetitions, ttft_ms_median, tok_per_sec_median, total_ms_median, \
     tokens_predicted_median, output_excerpt, status, error, \
     started_at, completed_at";

const KEYS: [&str; 16] = [
    "id",
    "node_id",
    "profile_name",
    "build_hash",
    "prompt",
    "n_predict",
    "repetitions",
    "ttft_ms_median",
    "tok_per_sec_median",
    "total_ms_median",
    "tokens_predicted_median",
    "output_excerpt",
    "status",
    "error",
    "started_at",
    "completed_at",
];

fn bind(value: &HValue) -> HResult<Sql> {
    hval::bind(&value.to_serde())
}

// ── Hemlock conversions ───────────────────────────────────────────────

/// Passing a value to a `string`-typed parameter: scalars become their
/// `"" + v` text (`true` → `"true"`, `5` → `"5"`).
pub fn to_string_param(value: &HValue) -> Result<String, String> {
    match value {
        HValue::Arr(_) | HValue::Obj(_) | HValue::Null => Err(format!(
            "Cannot convert {} to string",
            hrt::type_name(value)
        )),
        other => Ok(other.concat_text()),
    }
}

/// Passing a value to an `i32`-typed parameter: integers in range, floats
/// truncated, booleans as 0/1. Strings (even `"7"`) and out-of-range
/// numbers throw, with the runtime's texts (measured on v0.9.7 through
/// MCP tool errors, rust-cp difference 28).
pub fn to_i32_param(value: &HValue) -> Result<i64, String> {
    let n = match value {
        HValue::Int(i) => *i,
        HValue::Float(f) if f.is_finite() => f.trunc() as i64,
        HValue::Bool(b) => i64::from(*b),
        HValue::Str(_) => {
            return Err(
                "Cannot convert string to i32 via type annotation. Use i32(\"...\") instead."
                    .to_owned(),
            );
        }
        other => return Err(format!("Cannot convert {} to i32", hrt::type_name(other))),
    };
    i32::try_from(n)
        .map(i64::from)
        .map_err(|_| format!("Value {n} out of range for i32 [-2147483648, 2147483647]"))
}

/// Explicit `i32(v)`: strings are parsed, the result must fit an i32.
pub fn to_i32(value: &HValue) -> Result<i64, String> {
    let n = hval::to_i64(&value.to_serde()).map_err(|Internal(e)| e)?;
    i32::try_from(n)
        .map(i64::from)
        .map_err(|_| format!("Value {n} out of range for i32"))
}

/// Explicit `f64(v)`.
pub fn to_f64(value: &HValue) -> Result<f64, String> {
    crate::gguf::to_f64(&value.to_serde()).map_err(|Internal(e)| e)
}

/// A numeric operand of `>`; anything else throws.
fn number(value: &HValue) -> Result<f64, String> {
    match value {
        HValue::Int(i) => Ok(*i as f64),
        HValue::Float(f) => Ok(*f),
        other => Err(format!("Cannot compare {}", hrt::type_name(other))),
    }
}

/// `median(xs)`: sorted numerically; the middle value, the mean of the two
/// middle values, or 0 for an empty list.
pub fn median(xs: &[HValue]) -> Result<f64, String> {
    if xs.is_empty() {
        return Ok(0.0);
    }
    let mut values = xs.iter().map(to_f64).collect::<Result<Vec<_>, _>>()?;
    values.sort_by(f64::total_cmp);
    let n = values.len();
    let mid = n / 2;
    Ok(if n % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    })
}

/// The first rep's `content`, cut to 500 characters.
pub fn excerpt(content: &HValue) -> Result<String, String> {
    match content {
        HValue::Str(text) => Ok(text.chars().take(EXCERPT_CHARS).collect()),
        other => Err(format!(
            "excerpt: content of type {} is not a string",
            hrt::type_name(other)
        )),
    }
}

// ── handlers ──────────────────────────────────────────────────────────

/// Bounds for the typed bench parameters (C71, #65). `n_predict` covers a
/// one-token probe up to a full 128 Ki context; `repetitions` 1000 runs is
/// well past any useful median (each repetition may take up to 120 s).
pub const N_PREDICT_MIN: i64 = 1;
pub const N_PREDICT_MAX: i64 = 131_072;
pub const REPETITIONS_MIN: i64 = 1;
pub const REPETITIONS_MAX: i64 = 1000;

fn bad_request(message: String) -> Reply {
    Reply::json(
        400,
        HValue::Obj(vec![("error".into(), HValue::Str(message))]).stringify(),
    )
}

/// A typed integer parameter, read with the release's conversion
/// ([`to_i32_param`]: integers, finite floats truncated, booleans as 0/1)
/// and then bounded.
fn bounded(value: &HValue, key: &str, min: i64, max: i64) -> Result<i64, String> {
    to_i32_param(value)
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("{key} must be an integer {min}-{max}"))
}

/// What the request asks for, checked before any row exists (C71, #65).
struct Checked {
    node: String,
    profile: String,
    prompt: String,
    n_predict: i64,
    repetitions: i64,
    device: Option<String>,
}

/// Everything the task would otherwise only find out after the 202: the
/// typed parameters, the profile, its `default_port` and whether the
/// estimate can size it on the target. `Ok(Err(message))` is a 400.
fn check(
    app: &Arc<App>,
    target_node: &HValue,
    profile_name: &HValue,
    prompt: &HValue,
    n_predict: &HValue,
    repetitions: &HValue,
    device: Option<&HValue>,
) -> HResult<Result<Checked, String>> {
    let text = |value: &HValue, key: &str| {
        to_string_param(value).map_err(|_| format!("{key} must be a string"))
    };
    let checked = (|| -> Result<Checked, String> {
        let device = match device {
            None | Some(HValue::Null) => None,
            Some(v) => {
                let d = text(v, "device")?;
                if !matches!(d.as_str(), "auto" | "cpu" | "gpu") {
                    return Err("device must be one of: auto, cpu, gpu".into());
                }
                Some(d)
            }
        };
        Ok(Checked {
            node: text(target_node, "target_node")?,
            profile: text(profile_name, "profile_name")?,
            prompt: text(prompt, "prompt")?,
            n_predict: bounded(n_predict, "n_predict", N_PREDICT_MIN, N_PREDICT_MAX)?,
            repetitions: bounded(repetitions, "repetitions", REPETITIONS_MIN, REPETITIONS_MAX)?,
            device,
        })
    })();
    let checked = match checked {
        Ok(checked) => checked,
        Err(message) => return Ok(Err(message)),
    };
    let db = app.db();
    let name = Value::String(checked.profile.clone());
    let Some(profile) = fetch_profile_by_name(&db, &name)? else {
        return Ok(Err(format!("unknown profile: {}", checked.profile)));
    };
    let profile = profile.to_serde();
    let port = hval::opt(&profile, "default_port")?;
    let Some(port) = port else {
        return Ok(Err(format!(
            "profile {} has no default_port (bench spawns on it)",
            checked.profile
        )));
    };
    if !to_i32_param(&HValue::from_serde(port)).is_ok_and(|p| (1..=65535).contains(&p)) {
        return Ok(Err(format!(
            "profile {} default_port must be an integer 1-65535",
            checked.profile
        )));
    }
    if let Err(Internal(why)) = estimate_or_fallback(&db, &profile, &checked.node) {
        return Ok(Err(format!(
            "profile {} cannot be sized on node {} (needs context and kv_type): {why}",
            checked.profile, checked.node
        )));
    }
    Ok(Ok(checked))
}

/// `POST /api/bench {target_node, profile_name, prompt, n_predict?, repetitions?, device?}`.
pub fn create(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let Ok(payload) = hjson::parse_str(&req.body) else {
        return Ok(Reply::json(400, r#"{"error":"bad json"}"#));
    };
    if !matches!(payload, HValue::Obj(_) | HValue::Null) {
        return Ok(bad_request("body must be a JSON object".into()));
    }
    let get = |key: &str| hrt::opt(&payload, key).map(|v| v.cloned());
    let target_node = get("target_node").map_err(Internal)?;
    let profile_name = get("profile_name").map_err(Internal)?;
    let prompt = get("prompt").map_err(Internal)?;
    let n_predict = get("n_predict")
        .map_err(Internal)?
        .unwrap_or(HValue::Int(100));
    let repetitions = get("repetitions")
        .map_err(Internal)?
        .unwrap_or(HValue::Int(3));
    let device = get("device").map_err(Internal)?;
    let (Some(target_node), Some(profile_name), Some(prompt)) = (target_node, profile_name, prompt)
    else {
        return Ok(Reply::json(
            400,
            r#"{"error":"target_node, profile_name, prompt required"}"#,
        ));
    };
    let checked = match check(
        app,
        &target_node,
        &profile_name,
        &prompt,
        &n_predict,
        &repetitions,
        device.as_ref(),
    )? {
        Ok(checked) => checked,
        Err(message) => return Ok(bad_request(message)),
    };
    let id = {
        let db = app.db();
        let id: String = db.query_row("select hex(randomblob(8)) as id", [], |r| r.get(0))?;
        let now = crate::db::iso_now(&db)?;
        db.execute(
            "insert into bench_runs \
             (id, node_id, profile_name, prompt, n_predict, repetitions, status, started_at) \
             values (?, ?, ?, ?, ?, ?, 'queued', ?)",
            (
                &id,
                bind(&target_node)?,
                bind(&profile_name)?,
                bind(&prompt)?,
                bind(&n_predict)?,
                bind(&repetitions)?,
                &now,
            ),
        )?;
        id
    };
    let run = Run {
        app: Arc::clone(app),
        id: id.clone(),
        node: checked.node,
        profile: checked.profile,
        prompt: checked.prompt,
        n_predict: checked.n_predict,
        repetitions: checked.repetitions,
        device: checked.device,
    };
    tokio::spawn(async move {
        let outcome = run.execute().await;
        if let Err(error) = outcome {
            // Whatever ended the task, the row ends `error` with its
            // completed_at (C71, #65): never `queued`/`spawning`/`running`.
            eprintln!("[bench {}] aborted: {error}", run.id);
            if let Err(db_error) = run.set_error(&format!("bench aborted: {error}")) {
                eprintln!("[bench {}] could not record the error: {db_error}", run.id);
            }
        }
    });
    let body = HValue::Obj(vec![
        ("bench_id".into(), HValue::Str(id)),
        ("target_node".into(), target_node),
        ("profile_name".into(), profile_name),
    ]);
    Ok(Reply::json(202, body.stringify()))
}

fn row_object(row: &rusqlite::Row<'_>) -> rusqlite::Result<HValue> {
    let mut fields = Vec::with_capacity(KEYS.len());
    for (i, key) in KEYS.iter().enumerate() {
        fields.push((
            (*key).to_owned(),
            // C88 (#67): stored text is served whole, a NUL as `\u0000`;
            // v0.9.7 reads text through a C string and cuts it there.
            crate::settings::sql_value(row.get::<_, Sql>(i)?),
        ));
    }
    Ok(HValue::Obj(fields))
}

/// `GET /api/bench`: the 100 most recent runs.
pub fn list(app: &Arc<App>) -> HResult<Reply> {
    let db = app.db();
    let mut statement = db.prepare(&format!(
        "select {COLUMNS} from bench_runs order by started_at desc limit 100"
    ))?;
    let rows = statement
        .query_map([], row_object)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Reply::json(200, HValue::Arr(rows).stringify()))
}

/// `GET /api/bench/{id}`: the id is the remainder of the path, without
/// the query (C79, #21; v0.9.7 looks up `id?x=1`).
pub fn get(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let id = req.route_path().get("/api/bench/".len()..).unwrap_or("");
    if id.is_empty() {
        return Ok(Reply::json(400, r#"{"error":"bench id required"}"#));
    }
    let db = app.db();
    let mut statement = db.prepare(&format!("select {COLUMNS} from bench_runs where id = ?"))?;
    let rows = statement
        .query_map([id], row_object)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(match rows.into_iter().next() {
        Some(row) => Reply::json(200, row.stringify()),
        None => Reply::json(
            404,
            HValue::Obj(vec![(
                "error".into(),
                HValue::Str(format!("no such bench: {id}")),
            )])
            .stringify(),
        ),
    })
}

// ── the task ──────────────────────────────────────────────────────────

struct Run {
    app: Arc<App>,
    id: String,
    node: String,
    profile: String,
    prompt: String,
    n_predict: i64,
    repetitions: i64,
    device: Option<String>,
}

/// Per-rep samples.
#[derive(Default, Debug, Clone, PartialEq)]
pub struct Samples {
    pub ttft: Vec<HValue>,
    pub total: Vec<HValue>,
    pub tokens: Vec<HValue>,
    pub toksec: Vec<HValue>,
    pub first_output: Option<String>,
}

/// The four medians recorded on completion.
#[derive(Debug, Clone, PartialEq)]
pub struct Medians {
    pub ttft: f64,
    pub toksec: f64,
    pub total: f64,
    pub tokens: i64,
}

impl Samples {
    /// Fold one successful (2xx) completion answer into the samples, as
    /// the release's loop body does. `Err` is where the release throws.
    pub fn record(&mut self, body: &HValue, t_total_ms: i64) -> Result<(), String> {
        let timings = hrt::opt(body, "timings")?.cloned();
        let predicted_n = hrt::opt(body, "tokens_predicted")?
            .cloned()
            .unwrap_or(HValue::Int(0));
        let timings = timings.unwrap_or(HValue::Null);
        let predicted_ms = hrt::opt(&timings, "predicted_ms")?
            .cloned()
            .unwrap_or(HValue::Float(t_total_ms as f64));
        let prompt_ms = hrt::opt(&timings, "prompt_ms")?
            .cloned()
            .unwrap_or(HValue::Float(0.0));
        self.ttft.push(HValue::Int(to_i32(&prompt_ms)?));
        self.total.push(HValue::Int(t_total_ms));
        self.tokens.push(predicted_n.clone());
        if number(&predicted_ms)? > 0.0 && number(&predicted_n)? > 0.0 {
            let rate = to_f64(&predicted_n)? * 1000.0 / number(&predicted_ms)?;
            self.toksec.push(HValue::Float(rate));
        }
        if self.first_output.is_none() {
            let content = hrt::opt(body, "content")?
                .cloned()
                .unwrap_or(HValue::Str(String::new()));
            self.first_output = Some(excerpt(&content)?);
        }
        Ok(())
    }

    pub fn medians(&self) -> Result<Medians, String> {
        let tokens = median(&self.tokens)?;
        Ok(Medians {
            ttft: median(&self.ttft)?,
            toksec: if self.toksec.is_empty() {
                0.0
            } else {
                median(&self.toksec)?
            },
            total: median(&self.total)?,
            tokens: to_i32(&HValue::Float(tokens))?,
        })
    }
}

fn e(error: Internal) -> String {
    error.0
}

impl Run {
    /// End the row in v0.9.7's terminal `error` status, with its
    /// completed_at (C71, #65; the release leaves completed_at null).
    fn set_error(&self, message: &str) -> Result<(), String> {
        let db = self.app.db();
        let now = crate::db::iso_now(&db).map_err(|err| err.to_string())?;
        db.execute(
            "update bench_runs set status='error', error=?, completed_at=? where id=?",
            (message, now, &self.id),
        )
        .map(|_| ())
        .map_err(|err| err.to_string())
    }

    /// A 2xx spawn reply without a usable service id (C71, #66): the row
    /// ends `error` at once; then the service the agent may well be running
    /// on `port` is looked up in its `GET /services` and stopped by id, and
    /// the outcome is appended to the error text.
    async fn unusable_spawn_reply(
        &self,
        agent_url: &str,
        port: &Value,
        why: &str,
    ) -> Result<(), String> {
        let base = format!("spawn reply has no service id ({why})");
        self.set_error(&base)?;
        let port_text = hval::concat(port);
        let cleanup = match rpc::get(&self.app, &format!("{agent_url}/services")).await {
            Err(_) => format!("could not list services to stop: {TRANSPORT_FAILURE}"),
            Ok(r) if !rpc::is_2xx(&r) => {
                format!("could not list services to stop: HTTP {}", r.status)
            }
            Ok(r) => match serde_json::from_str::<Value>(&r.body) {
                Ok(Value::Array(services)) => {
                    let ids: Vec<Value> = services
                        .iter()
                        .filter(|s| s.get("port").is_some_and(|p| hval::concat(p) == port_text))
                        .filter_map(|s| s.get("id").filter(|id| !id.is_null()).cloned())
                        .collect();
                    for id in &ids {
                        self.stop(agent_url, &HValue::from_serde(id)).await;
                    }
                    if ids.is_empty() {
                        format!("no service on port {port_text} found to stop")
                    } else {
                        let named: Vec<String> = ids.iter().map(hval::concat).collect();
                        format!("stopped service {} on port {port_text}", named.join(", "))
                    }
                }
                _ => "could not list services to stop: the agent's reply is not a JSON array"
                    .to_owned(),
            },
        };
        self.set_error(&format!("{base}; {cleanup}"))
    }

    /// The release's `bench_task`. `Err` is an exception that ends the task.
    async fn execute(&self) -> Result<(), String> {
        let name = Value::String(self.profile.clone());
        let stored = fetch_profile_by_name(&self.app.db(), &name).map_err(e)?;
        let Some(mut profile_h) = stored else {
            return self.set_error(&format!("unknown profile: {}", self.profile));
        };
        let req_device = self.device.as_deref().map(|d| Value::String(d.to_owned()));
        let resolved_device =
            placement::resolve_device(req_device.as_ref(), &profile_h.to_serde()).map_err(e)?;
        placement::apply_device(&mut profile_h, &resolved_device).map_err(e)?;
        let profile = profile_h.to_serde();
        let node_key = Sql::Text(self.node.clone());
        let agent_url = lookup_agent(&self.app.db(), &node_key).map_err(e)?;
        let Some(agent_url) = agent_url else {
            return self.set_error(&format!("no agent for node: {}", self.node));
        };

        let (model, gpus, split) = {
            let db = self.app.db();
            let model = resolve_model(&db, &profile, &self.node).map_err(e)?;
            let Some(model) = model else {
                drop(db);
                return self.set_error(&format!(
                    "no model resolvable for profile {} on node {}",
                    self.profile, self.node
                ));
            };
            let placed = pick_gpus(&db, &profile, &self.node, &resolved_device).map_err(e)?;
            (model, placed.0, placed.1)
        };
        let Some(gpus) = gpus else {
            return self.set_error(&format!(
                "bench: no GPU subset on {} fits this profile",
                self.node
            ));
        };

        let build_hash = build_hash_text(&fetch_node_build_hash(&self.app.db(), &self.node)?);
        self.app
            .db()
            .execute(
                "update bench_runs set status='spawning', build_hash=? where id=?",
                (build_hash, &self.id),
            )
            .map_err(|err| err.to_string())?;

        let default_port = hval::req(&profile, "default_port").map_err(e)?.clone();
        let port = pick_port(&self.app, &agent_url, &default_port)
            .await
            .map_err(e)?;
        let payload =
            llama::spawn_payload(&self.profile, profile_h, Some(&model), &port, &gpus, &split);
        let spawned = rpc::post_json(&self.app, &format!("{agent_url}/services"), &payload).await;
        let response = match spawned {
            Err(_) => return self.set_error(&format!("spawn failed: {TRANSPORT_FAILURE}")),
            Ok(r) if !rpc::is_2xx(&r) => {
                return self.set_error(&format!("spawn HTTP {}: {}", r.status, r.body));
            }
            Ok(r) => r,
        };
        let svc_id = match spawned_id(&response.body) {
            Ok(id) => id,
            Err(why) => return self.unusable_spawn_reply(&agent_url, &port, &why).await,
        };
        let host = extract_host(&agent_url).to_owned();
        let iterations = self.app.tuning.bench_ready_timeout_s;
        if !llama::wait_for_service_ready(&host, &port, "/health", iterations).await {
            self.stop(&agent_url, &svc_id).await;
            return self.set_error(&format!("service didn't become ready in {iterations}s"));
        }
        self.app
            .db()
            .execute(
                "update bench_runs set status='running' where id=?",
                [&self.id],
            )
            .map_err(|err| err.to_string())?;

        let samples = match self.repetitions(&host, &port).await {
            Ok(samples) => samples,
            Err(error) => {
                // Safety deviation (C35): the release dies here with the
                // service still running. Stop it; the caller ends the row
                // `error` (C71).
                self.stop(&agent_url, &svc_id).await;
                return Err(error);
            }
        };
        self.stop(&agent_url, &svc_id).await;
        let medians = samples.medians()?;
        let db = self.app.db();
        let now = crate::db::iso_now(&db).map_err(|err| err.to_string())?;
        db.execute(
            "update bench_runs \
             set status='complete', ttft_ms_median=?, tok_per_sec_median=?, \
             total_ms_median=?, tokens_predicted_median=?, output_excerpt=?, \
             completed_at=? \
             where id=?",
            (
                medians.ttft,
                medians.toksec,
                medians.total,
                medians.tokens,
                samples.first_output.unwrap_or_default(),
                now,
                &self.id,
            ),
        )
        .map_err(|err| err.to_string())?;
        println!(
            "[bench] {} complete: median {} tok/s on {}",
            self.id, medians.toksec as i64, self.node
        );
        Ok(())
    }

    /// `cp_post_json(<agent>/services/stop, {id})`, errors ignored.
    async fn stop(&self, agent_url: &str, svc_id: &HValue) {
        let body = HValue::Obj(vec![("id".into(), svc_id.clone())]);
        let _ = rpc::post_json(&self.app, &format!("{agent_url}/services/stop"), &body).await;
    }

    async fn repetitions(&self, host: &str, port: &Value) -> Result<Samples, String> {
        let url = format!("http://{host}:{}/completion", hval::concat(port));
        let body = HValue::Obj(vec![
            ("prompt".into(), HValue::Str(self.prompt.clone())),
            ("n_predict".into(), HValue::Int(self.n_predict)),
            ("stream".into(), HValue::Bool(false)),
        ])
        .stringify();
        let head = llama::upstream_head("POST", "/completion", host, body.len(), false);
        let mut samples = Samples::default();
        let mut r = 0;
        while r < self.repetitions {
            r += 1;
            let t0 = Instant::now();
            let answer = completion(&url, &head, body.as_bytes()).await;
            let Some((status, bytes)) = answer else {
                eprintln!(
                    "[bench {}] rep {} failed: {TRANSPORT_FAILURE}",
                    self.id,
                    r - 1
                );
                continue;
            };
            let t_total = i64::try_from(t0.elapsed().as_millis()).unwrap_or(i64::MAX);
            if !(200..300).contains(&status) {
                eprintln!("[bench {}] rep {} HTTP {status}", self.id, r - 1);
                continue;
            }
            let text = String::from_utf8_lossy(llama::c_string(&bytes)).into_owned();
            let parsed = hjson::parse_str(&text)?;
            samples.record(&parsed, t_total)?;
        }
        Ok(samples)
    }
}

/// The service id in a 2xx spawn reply, or why there is none (C71, #66).
pub fn spawned_id(body: &str) -> Result<HValue, String> {
    match hjson::parse_str(body) {
        Err(_) => Err("reply is not JSON".to_owned()),
        Ok(svc @ HValue::Obj(_)) => svc
            .field("id")
            .cloned()
            .ok_or_else(|| "reply has no id".to_owned()),
        Ok(HValue::Arr(_)) => Err("reply is a JSON array".to_owned()),
        Ok(_) => Err("reply is not a JSON object".to_owned()),
    }
}

/// One repetition's `POST /completion`: the whole answer, or `None` for the
/// release's transport failure (the repetition is logged and skipped).
/// Headers are waited for up to [`BENCH_UPSTREAM_HEADERS`], the whole
/// exchange up to [`BENCH_REQUEST_TIMEOUT`].
async fn completion(url: &str, head: &str, body: &[u8]) -> Option<(u16, Vec<u8>)> {
    tokio::time::timeout(
        BENCH_REQUEST_TIMEOUT,
        llama::buffered_exchange(url, head, body, "POST", BENCH_UPSTREAM_HEADERS),
    )
    .await
    .ok()
    .flatten()
}

/// The model for the target: the profile's `model_alias` in that node's
/// catalog, else `default_model`.
fn resolve_model(db: &Connection, profile: &Value, node: &str) -> HResult<Option<Value>> {
    let mut model = None;
    if let Some(alias) = hval::opt(profile, "model_alias")? {
        let rows = placement::rows(
            db,
            "select path from node_models where node_id = ? and alias = ?",
            vec![Sql::Text(node.to_owned()), hval::bind(alias)?],
        )?;
        if let Some(row) = rows.first() {
            model = Some(hval::req(row, "path")?.clone());
        }
    }
    if model.as_ref().is_none_or(Value::is_null) {
        model = hval::opt(profile, "default_model")?.cloned();
    }
    Ok(model)
}

/// The GPU subset on the target (`None` when nothing fits or the node has
/// no row) and its tensor split (only for more than one GPU).
fn pick_gpus(
    db: &Connection,
    profile: &Value,
    node: &str,
    device: &Value,
) -> HResult<(Option<Value>, Value)> {
    let rows = placement::rows(
        db,
        "select hardware_json from nodes where node_id = ?",
        vec![Sql::Text(node.to_owned())],
    )?;
    let Some(row) = rows.first() else {
        return Ok((None, Value::Null));
    };
    let gpu_layers_zero = hval::opt(profile, "intent")?
        .and_then(|intent| hval::opt(intent, "gpu_layers").ok().flatten())
        .is_some_and(|v| matches!(v, Value::Number(n) if n.as_f64() == Some(0.0)));
    if device.as_str() == Some("cpu") || (device.as_str() != Some("gpu") && gpu_layers_zero) {
        return Ok((Some(Value::Array(Vec::new())), Value::Null));
    }
    let hw_text = hval::concat(hval::req(row, "hardware_json")?);
    let hw = hjson::parse_str(&hw_text).map_err(Internal)?.to_serde();
    let gpus = hval::opt(&hw, "gpus")?
        .cloned()
        .unwrap_or(Value::Array(Vec::new()));
    // C88 (#67): a node with no GPUs runs the bench on CPU (no GPU set,
    // no split), as placement does for a CPU-only node; v0.9.7 refuses it
    // with "no GPU subset ... fits". If the caller explicitly demanded
    // `device: "gpu"`, refuse instead of silently falling back to CPU.
    if gpus.as_array().is_some_and(Vec::is_empty) {
        if device.as_str() == Some("gpu") {
            return Ok((None, Value::Null));
        }
        return Ok((Some(Value::Array(Vec::new())), Value::Null));
    }
    let est = estimate_or_fallback(db, profile, node)?;
    Ok(match pick_gpu_subset(&gpus, est)? {
        Some(subset) => {
            let split = if subset.indices.len() > 1 {
                Value::Array(subset.tensor_split)
            } else {
                Value::Null
            };
            (Some(Value::Array(subset.indices)), split)
        }
        None => (None, Value::Null),
    })
}

/// `estimate_vram_from_ingredients_or_path`.
fn estimate_or_fallback(db: &Connection, profile: &Value, node: &str) -> HResult<f64> {
    if let Some(alias) = hval::opt(profile, "model_alias")? {
        let rows = placement::rows(
            db,
            "select size_mb, architecture, n_layers, n_heads, n_kv_heads, embedding_length \
             from node_models where node_id = ? and alias = ?",
            vec![Sql::Text(node.to_owned()), hval::bind(alias)?],
        )?;
        if let Some(row) = rows.first() {
            let (context, kv) = crate::gguf::profile_context_and_kv(profile)?;
            return Ok(crate::gguf::estimate_from_ingredients(row, context, &kv)?.total_mb);
        }
    }
    Ok(FALLBACK_ESTIMATE_MB)
}

/// C88 (#67): `build_hash` is a string (a git short hash) or null. A
/// string is stored as is; a number an agent reports is stored as its JSON
/// text (`12345`, `1.5`), which is what the column's TEXT affinity would
/// make of it anyway, so clients always read a string and a v0.9.7 CP
/// rolled back onto the database reads the same text. Anything else
/// (boolean, object, array) is not a build hash and is stored as null.
pub fn build_hash_text(value: &HValue) -> Option<String> {
    match value {
        HValue::Str(text) => Some(text.clone()),
        HValue::Int(_) | HValue::Float(_) => Some(value.stringify()),
        _ => None,
    }
}

/// `fetch_node_build_hash`: `runtime_json.llama_server.build_hash`.
fn fetch_node_build_hash(db: &Connection, node: &str) -> Result<HValue, String> {
    let rows = placement::rows(
        db,
        "select runtime_json from nodes where node_id = ?",
        vec![Sql::Text(node.to_owned())],
    )
    .map_err(e)?;
    let Some(text) = rows
        .first()
        .and_then(|r| r.get("runtime_json"))
        .filter(|v| !v.is_null())
    else {
        return Ok(HValue::Null);
    };
    let runtime = hjson::parse_str(&hval::concat(text))?;
    let server = hrt::opt(&runtime, "llama_server")?.cloned();
    match server {
        None => Ok(HValue::Null),
        Some(server) => Ok(hrt::opt(&server, "build_hash")?
            .cloned()
            .unwrap_or(HValue::Null)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(text: &str) -> HValue {
        hjson::parse_str(text).unwrap()
    }

    #[test]
    fn build_hash_is_stored_as_text_c88() {
        assert_eq!(
            build_hash_text(&h("\"e15efe007\"")),
            Some("e15efe007".into())
        );
        assert_eq!(build_hash_text(&h("12345")), Some("12345".into()));
        assert_eq!(build_hash_text(&h("1.5")), Some("1.5".into()));
        assert_eq!(build_hash_text(&h("null")), None);
        assert_eq!(build_hash_text(&h("true")), None);
        assert_eq!(build_hash_text(&h("{\"a\":1}")), None);
    }

    #[test]
    fn typed_parameter_conversions_follow_the_release() {
        assert_eq!(to_i32_param(&h("7")), Ok(7));
        assert_eq!(to_i32_param(&h("2.9")), Ok(2));
        assert_eq!(to_i32_param(&h("true")), Ok(1));
        assert!(to_i32_param(&h("\"7\"")).is_err());
        assert!(to_i32_param(&h("3000000000")).is_err());
        assert_eq!(to_string_param(&h("5")).unwrap(), "5");
        assert_eq!(to_string_param(&h("true")).unwrap(), "true");
        assert_eq!(to_string_param(&h("1.5")).unwrap(), "1.5");
        assert_eq!(to_string_param(&h("\"p\"")).unwrap(), "p");
        // The runtime's texts, as v0.9.7 MCP tool errors show them.
        assert_eq!(
            to_i32_param(&h("\"7\"")).unwrap_err(),
            "Cannot convert string to i32 via type annotation. Use i32(\"...\") instead."
        );
        assert_eq!(
            to_i32_param(&h("null")).unwrap_err(),
            "Cannot convert null to i32"
        );
        assert_eq!(
            to_i32_param(&h("[1]")).unwrap_err(),
            "Cannot convert array to i32"
        );
        assert_eq!(
            to_i32_param(&h("5000000000")).unwrap_err(),
            "Value 5000000000 out of range for i32 [-2147483648, 2147483647]"
        );
        assert_eq!(
            to_string_param(&h("{}")).unwrap_err(),
            "Cannot convert object to string"
        );
        assert_eq!(to_i32(&h("\"4\"")), Ok(4));
        assert_eq!(to_i32(&h("12.7")), Ok(12));
    }

    #[test]
    fn typed_parameters_are_bounded_c71() {
        let bound = |v: &str| bounded(&h(v), "repetitions", 1, 1000);
        assert_eq!(bound("1"), Ok(1));
        assert_eq!(bound("1000"), Ok(1000));
        assert_eq!(bound("2.9"), Ok(2));
        assert_eq!(bound("true"), Ok(1));
        for bad in ["0", "-1", "1001", "3000000000", "\"3\"", "[3]", "{}"] {
            assert_eq!(
                bound(bad),
                Err("repetitions must be an integer 1-1000".to_owned()),
                "{bad}"
            );
        }
    }

    #[test]
    fn spawn_replies_without_a_usable_id_are_named_c71() {
        assert_eq!(
            spawned_id(r#"{"id":"svc-b"}"#),
            Ok(HValue::Str("svc-b".into()))
        );
        assert_eq!(spawned_id(r#"{"id":42}"#), Ok(HValue::Int(42)));
        assert_eq!(spawned_id("notjson"), Err("reply is not JSON".to_owned()));
        assert_eq!(spawned_id("{}"), Err("reply has no id".to_owned()));
        assert_eq!(
            spawned_id(r#"{"id":null}"#),
            Err("reply has no id".to_owned())
        );
        assert_eq!(spawned_id("[1]"), Err("reply is a JSON array".to_owned()));
        assert_eq!(
            spawned_id("5"),
            Err("reply is not a JSON object".to_owned())
        );
    }

    #[test]
    fn medians_sort_numerically_and_average_the_middle_pair() {
        assert_eq!(median(&[]), Ok(0.0));
        assert_eq!(median(&[h("12"), h("3"), h("100")]), Ok(12.0));
        assert_eq!(median(&[h("10"), h("5.5"), h("20")]), Ok(10.0));
        assert_eq!(median(&[h("1"), h("0"), h("1"), h("0")]), Ok(0.5));
        assert_eq!(median(&[h("\"3\"")]), Ok(3.0));
        assert!(median(&[h("[1]")]).is_err());
    }

    #[test]
    fn the_excerpt_keeps_a_nul_c88() {
        // The excerpt keeps the NUL, and the read paths serve it whole
        // (C88, #67; cp_integration::bench_cpu_nodes_numeric_build_hash_and_nul_text_c88).
        assert_eq!(excerpt(&h(r#""a\u0000b""#)), Ok("a\0b".to_owned()));
        assert_eq!(HValue::Str("a\0b".into()).stringify(), r#""a\u0000b""#);
    }

    #[test]
    fn samples_record_timings_fallbacks_and_excerpts() {
        let mut s = Samples::default();
        for (body, ms) in [
            (
                r#"{"content":"hello","tokens_predicted":10,"timings":{"prompt_ms":12.7,"predicted_ms":500.0}}"#,
                3,
            ),
            (
                r#"{"content":"x","tokens_predicted":20,"timings":{"prompt_ms":3,"predicted_ms":1000}}"#,
                5,
            ),
            (
                r#"{"content":"y","tokens_predicted":5.5,"timings":{"prompt_ms":100.9,"predicted_ms":250}}"#,
                1,
            ),
        ] {
            s.record(&h(body), ms).unwrap();
        }
        assert_eq!(s.first_output.as_deref(), Some("hello"));
        assert_eq!(
            s.medians().unwrap(),
            Medians {
                ttft: 12.0,
                toksec: 20.0,
                total: 3.0,
                tokens: 10
            }
        );

        // No timings: wall clock for predicted_ms, 0 for prompt_ms.
        let mut s = Samples::default();
        s.record(&h(r#"{"tokens_predicted":4}"#), 200).unwrap();
        assert_eq!(s.toksec, vec![HValue::Float(20.0)]);
        assert_eq!(s.first_output.as_deref(), Some(""));
        // Strings go through explicit i32()/f64(); a zero rate is skipped.
        let mut s = Samples::default();
        let long = "é".repeat(600);
        s.record(
            &h(&format!(
                r#"{{"content":"{long}","tokens_predicted":"3","timings":{{"prompt_ms":"4","predicted_ms":0}}}}"#
            )),
            1,
        )
        .unwrap();
        assert_eq!(
            s.first_output.as_ref().map(|t| t.chars().count()),
            Some(500)
        );
        assert_eq!(
            s.medians().unwrap(),
            Medians {
                ttft: 4.0,
                toksec: 0.0,
                total: 1.0,
                tokens: 3
            }
        );
        // Shapes the release throws on.
        for bad in [
            "[1]",
            r#"{"content":5,"tokens_predicted":3}"#,
            r#"{"timings":[1]}"#,
            r#"{"tokens_predicted":1,"timings":{"predicted_ms":"5"}}"#,
        ] {
            assert!(Samples::default().record(&h(bad), 1).is_err(), "{bad}");
        }
        // Empty runs record zeros.
        assert_eq!(
            Samples::default().medians().unwrap(),
            Medians {
                ttft: 0.0,
                toksec: 0.0,
                total: 0.0,
                tokens: 0
            }
        );
    }

    // ── completion deadlines (C61), on a paused clock ──────────────────

    use crate::llama::fake_workload::{Act, scripted_workload};

    const ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\n\r\n{\"content\":\"ok\"}";

    async fn timed_completion(target: &crate::services::Target) -> (Option<(u16, Vec<u8>)>, u64) {
        let url = format!(
            "http://{}:{}/completion",
            target.host,
            hval::concat(&target.port)
        );
        let head = llama::upstream_head("POST", "/completion", &target.host, 2, false);
        let start = tokio::time::Instant::now();
        let answer = completion(&url, &head, b"{}").await;
        (answer, start.elapsed().as_secs())
    }

    #[tokio::test(start_paused = true)]
    async fn completion_headers_after_30_s_are_waited_for() {
        // v0.9.7 fails the repetition at 20 s without headers (C61).
        let target =
            scripted_workload(vec![Act::Wait(Duration::from_secs(30)), Act::Send(ANSWER)]).await;
        let (answer, waited) = timed_completion(&target).await;
        assert_eq!(answer, Some((200, br#"{"content":"ok"}"#.to_vec())));
        assert_eq!(waited, 30);
        assert_eq!(BENCH_UPSTREAM_HEADERS, Duration::from_secs(600));
    }

    #[tokio::test(start_paused = true)]
    async fn completion_past_the_deadline_is_the_transport_failure() {
        // Headers that never come, or come after the repetition's budget,
        // are the same `None` (logged as TRANSPORT_FAILURE and skipped) at
        // BENCH_REQUEST_TIMEOUT.
        for script in [
            vec![Act::Hang],
            vec![Act::Wait(Duration::from_secs(130)), Act::Send(ANSWER)],
        ] {
            let target = scripted_workload(script).await;
            let (answer, waited) = timed_completion(&target).await;
            assert_eq!(answer, None);
            assert_eq!(waited, BENCH_REQUEST_TIMEOUT.as_secs());
        }
        // A refused connection is the same failure, at once (in memory:
        // see client::memory for why not loopback on a paused clock).
        let target = crate::llama::fake_workload::refusing_workload();
        assert_eq!(timed_completion(&target).await, (None, 0));
    }

    #[tokio::test]
    async fn a_refused_loopback_completion_fails_at_once_in_real_time() {
        let target = crate::llama::fake_workload::refusing_loopback();
        let start = std::time::Instant::now();
        assert_eq!(timed_completion(&target).await.0, None);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn the_completion_deadlines_are_the_c61_values() {
        assert_eq!(BENCH_UPSTREAM_HEADERS, Duration::from_secs(600));
        assert_eq!(BENCH_REQUEST_TIMEOUT, Duration::from_secs(120));
    }
}
