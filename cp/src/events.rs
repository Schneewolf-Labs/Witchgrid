//! `GET /api/state` and the `GET /events` SSE feed, following v0.9.7
//! `cp/cp.hml` (`events_snapshot`, `handle_state`, `handle_events`,
//! `SSE_POLL_SECONDS`, `SSE_KEEPALIVE_TICKS`).
//!
//! The snapshot asks every agent seen within the stale window for
//! `/services` with the `cp_get_fast` budget (3 s connect, 6 s total; the
//! Rust CP asks them concurrently and merges in registry order) and lists
//! every node with `up` = heartbeat within the window. Values are kept as
//! Hemlock trees so member order and number spelling match the release.
//!
//! The feed writes `retry: 3000`, then re-snapshots every poll period: a
//! changed payload is pushed as `event: state`, and after
//! `SSE_KEEPALIVE_TICKS` unchanged ticks a `: keepalive` comment is sent.
//! The producer task stops as soon as the client is gone (the body is
//! dropped), including while it sleeps or waits for agents, so no task or
//! agent polling outlives the connection.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::body::Bytes;
use tokio::sync::mpsc;

use crate::App;
use crate::hjson::{self, HValue};
use crate::hrt::{self, Item};
use crate::http::Reply;
use crate::hval::HResult;
use crate::llama::SseBody;
use crate::registry::list_all_agents;
use crate::rpc;

pub const PREAMBLE: &str = "retry: 3000\n\n";
pub const KEEPALIVE: &str = ": keepalive\n\n";

/// `e.key` on a listing entry: throws for a non-object or a missing member.
fn required(item: &Item, key: &str) -> Result<HValue, String> {
    match item {
        Item::Value(value @ HValue::Obj(_)) => value
            .get(key)
            .cloned()
            .ok_or_else(|| format!("Object has no field '{key}'")),
        Item::Value(value) => Err(hrt::property_error(key, hrt::type_name(value))),
        Item::Rune(_) => Err(hrt::property_error(key, "rune")),
    }
}

/// The compact entry for one listed service, or the error that ends that
/// agent's contribution (entries before it stay).
fn compact(item: &Item, node_id: &HValue) -> Result<HValue, String> {
    let id = required(item, "id")?;
    let profile = required(item, "profile")?;
    let port = required(item, "port")?;
    let alive = required(item, "alive")?;
    let device = item.opt("device")?.cloned().unwrap_or(HValue::Null);
    let state = item.opt("state")?.cloned().unwrap_or(HValue::Null);
    Ok(HValue::Obj(vec![
        ("id".into(), id),
        ("profile".into(), profile),
        ("node".into(), node_id.clone()),
        ("port".into(), port),
        ("alive".into(), alive),
        ("device".into(), device),
        ("state".into(), state),
    ]))
}

/// The services one agent contributes: its listing walked in order until
/// the first entry the release would throw on.
pub fn services_from_listing(body: &str, node_id: &HValue) -> Vec<HValue> {
    let mut out = Vec::new();
    let Ok(parsed) = hjson::parse_str(body) else {
        return out;
    };
    let Ok(items) = hrt::for_in(&parsed) else {
        return out;
    };
    for item in &items {
        match compact(item, node_id) {
            Ok(entry) => out.push(entry),
            Err(_) => break,
        }
    }
    out
}

/// `events_snapshot()`: `{services, nodes}`.
pub async fn snapshot(app: &Arc<App>) -> HResult<HValue> {
    let agents = list_all_agents(&app.db(), app.config.stale_node_seconds)?;
    let mut tasks = tokio::task::JoinSet::new();
    for (index, (_, url)) in agents.iter().enumerate() {
        let app = Arc::clone(app);
        let url = format!("{url}/services");
        tasks.spawn(async move { (index, rpc::get_fast(&app, &url).await) });
    }
    let mut responses = vec![None; agents.len()];
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, Ok(response))) = joined {
            responses[index] = Some(response);
        }
    }
    let mut services = Vec::new();
    for ((node_id, _), response) in agents.iter().zip(responses) {
        if let Some(response) = response.filter(rpc::is_2xx) {
            services.extend(services_from_listing(
                &response.body,
                &HValue::from_serde(node_id),
            ));
        }
    }
    let nodes = node_rows(&app.db(), app.config.stale_node_seconds)?;
    Ok(HValue::Obj(vec![
        ("services".into(), HValue::Arr(services)),
        ("nodes".into(), HValue::Arr(nodes)),
    ]))
}

/// Every node in table order with `up` (heartbeat within the window).
fn node_rows(db: &rusqlite::Connection, stale_seconds: i64) -> HResult<Vec<HValue>> {
    let mut statement = db.prepare(&format!(
        "select node_id, role, ({}) as up from nodes",
        crate::registry::HEARTBEAT_LIVE_SQL
    ))?;
    let rows: Vec<(
        rusqlite::types::Value,
        rusqlite::types::Value,
        rusqlite::types::Value,
    )> = statement
        .query_map([crate::registry::stale_window(stale_seconds)], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut reservations_by_node = crate::reservations::active_by_node(db)?;
    Ok(rows
        .into_iter()
        .map(|(node_id, role, up)| {
            let node_val = crate::settings::sql_value(node_id);
            let node_key = node_val.concat_text();
            let res_list: Vec<HValue> = reservations_by_node
                .remove(&node_key)
                .unwrap_or_default()
                .into_iter()
                .map(|r| r.to_stable_hval())
                .collect();
            let mut fields = vec![
                ("node_id".into(), node_val),
                ("role".into(), crate::settings::sql_value(role)),
                (
                    "up".into(),
                    HValue::Bool(crate::settings::sql_value(up) == HValue::Int(1)),
                ),
            ];
            if !res_list.is_empty() {
                fields.push(("reservations".into(), HValue::Arr(res_list)));
            }
            HValue::Obj(fields)
        })
        .collect())
}

/// `GET /api/state`.
pub async fn handle_state(app: &Arc<App>) -> HResult<Reply> {
    let snap = snapshot(app).await?;
    Ok(Reply::json(200, snap.stringify()).header("content-type", "application/json"))
}

/// What one tick sends, given the previous payload and unchanged-tick count.
pub fn tick(
    payload: String,
    last: &mut String,
    ticks: &mut u32,
    keepalive_ticks: u32,
) -> Option<String> {
    if payload != *last {
        let frame = format!("event: state\ndata: {payload}\n\n");
        *last = payload;
        *ticks = 0;
        return Some(frame);
    }
    *ticks += 1;
    if *ticks >= keepalive_ticks {
        *ticks = 0;
        return Some(KEEPALIVE.to_owned());
    }
    None
}

/// Counts a live producer for the lifetime of the value.
struct Live(Arc<App>);

impl Live {
    fn new(app: &Arc<App>) -> Self {
        app.sse_streams.fetch_add(1, Ordering::SeqCst);
        Live(Arc::clone(app))
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.0.sse_streams.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The feed until the client goes away, a snapshot fails, or the CP
/// starts shutting down. Ending on shutdown (rust-agent/DEVIATIONS.md
/// C51) closes the response, so the connection drain does not wait on an
/// open dashboard tab; the browser's EventSource reconnects on its own.
async fn produce(app: Arc<App>, tx: mpsc::Sender<Bytes>) {
    let _live = Live::new(&app);
    tokio::select! {
        () = app.shutting_down() => {}
        () = feed(&app, &tx) => {}
    }
}

async fn feed(app: &Arc<App>, tx: &mpsc::Sender<Bytes>) {
    if tx
        .send(Bytes::from_static(PREAMBLE.as_bytes()))
        .await
        .is_err()
    {
        return;
    }
    let mut last = String::new();
    let mut ticks = 0u32;
    loop {
        let snap = tokio::select! {
            _ = tx.closed() => return,
            snap = snapshot(app) => snap,
        };
        // An exception in the release's emit loop ends the connection.
        let Ok(snap) = snap else { return };
        if let Some(frame) = tick(
            snap.stringify(),
            &mut last,
            &mut ticks,
            app.tuning.sse_keepalive_ticks,
        ) && tx.send(Bytes::from(frame)).await.is_err()
        {
            return;
        }
        tokio::select! {
            _ = tx.closed() => return,
            _ = tokio::time::sleep(app.tuning.sse_poll) => {}
        }
    }
}

/// `GET /events`.
pub fn handle_events(app: &Arc<App>) -> Reply {
    let (tx, rx) = mpsc::channel::<Bytes>(1);
    tokio::spawn(produce(Arc::clone(app), tx));
    Reply::event_stream(SseBody::from_channel(rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_entries_keep_release_order_and_stop_at_the_first_bad_entry() {
        let node = HValue::Str("n1".into());
        let got = services_from_listing(
            r#"[{"id":"s1","profile":"p","port":18080,"alive":true,"device":"gpu","extra":1},
                {"id":"s2","profile":"q","port":1.5,"alive":1,"state":null},
                {"id":"s3","profile":"r","alive":true},
                {"id":"s4","profile":"s","port":1,"alive":true}]"#,
            &node,
        );
        assert_eq!(
            HValue::Arr(got).stringify(),
            r#"[{"id":"s1","profile":"p","node":"n1","port":18080,"alive":true,"device":"gpu","state":null},{"id":"s2","profile":"q","node":"n1","port":1.5,"alive":1,"device":null,"state":null}]"#
        );
        assert!(services_from_listing("not json", &node).is_empty());
        assert!(services_from_listing("5", &node).is_empty());
        assert!(services_from_listing("\"ab\"", &node).is_empty());
        let object = services_from_listing(
            r#"{"a":{"id":1,"profile":null,"port":null,"alive":null}}"#,
            &node,
        );
        assert_eq!(
            HValue::Arr(object).stringify(),
            r#"[{"id":1,"profile":null,"node":"n1","port":null,"alive":null,"device":null,"state":null}]"#
        );
        assert!(services_from_listing("[5, {}]", &node).is_empty());
    }

    #[test]
    fn ticks_push_changes_and_keepalive_after_unchanged_ticks() {
        let mut last = String::new();
        let mut ticks = 0;
        assert_eq!(
            tick("{}".into(), &mut last, &mut ticks, 3).as_deref(),
            Some("event: state\ndata: {}\n\n")
        );
        assert_eq!(tick("{}".into(), &mut last, &mut ticks, 3), None);
        assert_eq!(tick("{}".into(), &mut last, &mut ticks, 3), None);
        assert_eq!(
            tick("{}".into(), &mut last, &mut ticks, 3).as_deref(),
            Some(KEEPALIVE)
        );
        assert_eq!(tick("{}".into(), &mut last, &mut ticks, 3), None);
        assert_eq!(
            tick("{\"a\":1}".into(), &mut last, &mut ticks, 3).as_deref(),
            Some("event: state\ndata: {\"a\":1}\n\n")
        );
        assert_eq!(ticks, 0);
    }
}
