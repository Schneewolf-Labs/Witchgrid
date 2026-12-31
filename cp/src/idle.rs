//! Opt-in idle scale-to-zero reaper for profiles with `idle_timeout_secs`.
//!
//! Profiles without `idle_timeout_secs` (or with `null`) are never touched.
//! When a profile opts in (`idle_timeout_secs >= 1`), the proxy tracks active
//! requests (both buffered and streaming SSE) and last activity per resolved
//! profile name. Once no requests are in flight, no cold start is active, and
//! inactivity reaches `idle_timeout_secs`, the reaper asks the owning agent to
//! `POST /services/stop { id }`. Because the agent marks `state = 'stopped'`,
//! its watchdog will not respawn the service; the next `/v1/llama/{profile}/*`
//! request cold-starts it automatically on demand.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::Connection;
use serde_json::Value;
use tokio::time::Instant;

use crate::App;
use crate::hjson::HValue;
use crate::http::{Reply, Req};
use crate::hval::{HResult, as_int, bind, concat, opt};
use crate::profiles::all_profiles_map;
use crate::registry::lookup_agent;
use crate::rpc;
use crate::services::{alias_from, collect_services, resolve_profile_name};

/// Per-profile activity state held in memory on [`App`].
#[derive(Default)]
pub struct IdleTracker {
    state: Mutex<HashMap<String, ProfileActivity>>,
}

#[derive(Debug, Clone)]
struct ProfileActivity {
    in_flight: usize,
    last_activity: Instant,
}

/// RAII guard held across an active `/v1/llama/{profile}/*` request (including
/// the entire lifetime of a streamed SSE response). Dropping it decrements
/// `in_flight` and refreshes `last_activity` to now.
pub struct ActivityGuard {
    app: Arc<App>,
    profile: String,
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        let mut state = self.app.idle.lock();
        let entry = state
            .entry(self.profile.clone())
            .or_insert_with(|| ProfileActivity {
                in_flight: 0,
                last_activity: Instant::now(),
            });
        entry.in_flight = entry.in_flight.saturating_sub(1);
        entry.last_activity = Instant::now();
    }
}

impl IdleTracker {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, ProfileActivity>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Mark a request as in flight for `profile` until the returned guard drops.
    pub fn begin_request(&self, app: &Arc<App>, profile: &str) -> ActivityGuard {
        let now = Instant::now();
        {
            let mut state = self.lock();
            let entry = state
                .entry(profile.to_owned())
                .or_insert_with(|| ProfileActivity {
                    in_flight: 0,
                    last_activity: now,
                });
            entry.in_flight += 1;
            entry.last_activity = now;
        }
        ActivityGuard {
            app: Arc::clone(app),
            profile: profile.to_owned(),
        }
    }

    /// Refresh `last_activity` (e.g. when a cold start finishes).
    pub fn touch(&self, profile: &str) {
        let now = Instant::now();
        let mut state = self.lock();
        let entry = state
            .entry(profile.to_owned())
            .or_insert_with(|| ProfileActivity {
                in_flight: 0,
                last_activity: now,
            });
        entry.last_activity = now;
    }

    /// Clear tracked state after the reaper stops a service so a future spawn
    /// starts fresh.
    pub fn clear(&self, profile: &str) {
        self.lock().remove(profile);
    }

    /// True while at least one proxied request (buffered or streaming) is open.
    pub fn has_in_flight(&self, profile: &str) -> bool {
        self.lock()
            .get(profile)
            .is_some_and(|entry| entry.in_flight > 0)
    }

    /// True when `profile` has no in-flight requests and has been idle for at
    /// least `timeout`. For services started outside `/v1/llama` (no tracked
    /// activity yet), falls back to the service's reported `uptime_s` (or
    /// starts a fresh window if `uptime_s` is absent).
    pub fn should_reap(&self, profile: &str, timeout: Duration, uptime_s: Option<f64>) -> bool {
        let now = Instant::now();
        let mut state = self.lock();
        if let Some(entry) = state.get(profile) {
            if entry.in_flight > 0 {
                return false;
            }
            return now.saturating_duration_since(entry.last_activity) >= timeout;
        }
        match uptime_s {
            Some(uptime) if uptime.is_finite() && uptime >= 0.0 => uptime >= timeout.as_secs_f64(),
            _ => {
                // Unknown uptime and no proxy activity yet: start a full window
                // from first observation rather than stopping immediately.
                state.insert(
                    profile.to_owned(),
                    ProfileActivity {
                        in_flight: 0,
                        last_activity: now,
                    },
                );
                false
            }
        }
    }
}

/// `POST /api/idle/touch/{profile-or-alias}`: lightweight activity heartbeat
/// for clients that promoted to a direct workload URL via `/resolve/{profile}`
/// so the idle reaper's `idle_timeout_secs` window stays accurate without
/// routing inference traffic through the CP.
pub fn touch_route(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    const MISSING: &str = r#"{"error":"profile required: /api/idle/touch/{profile-or-alias}"}"#;
    let Some(alias) = alias_from(req.route_path(), "/api/idle/touch/").filter(|a| !a.is_empty())
    else {
        return Ok(Reply::json(400, MISSING));
    };
    let profile_name = resolve_profile_name(&app.db(), &alias)?;
    app.idle.touch(&profile_name);
    Ok(Reply::value(
        200,
        &serde_json::json!({
            "ok": true,
            "profile": profile_name,
            "alias": alias,
        }),
    ))
}

/// `GET /api/idle`: inspect idle scale-to-zero timeouts, in-flight request
/// counts, and remaining idle windows for configured or active profiles.
pub fn status_route(app: &Arc<App>) -> HResult<Reply> {
    let timeouts = {
        let db = app.db();
        configured_timeouts(&db)
    };
    let now = Instant::now();
    let tracked: HashMap<String, (usize, u64)> = {
        let state = app.idle.lock();
        state
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    (
                        v.in_flight,
                        now.saturating_duration_since(v.last_activity).as_secs(),
                    ),
                )
            })
            .collect()
    };
    let mut names: Vec<String> = timeouts.keys().cloned().collect();
    for name in tracked.keys() {
        if !timeouts.contains_key(name) {
            names.push(name.clone());
        }
    }
    names.sort();
    let rows: Vec<Value> = names
        .into_iter()
        .map(|name| {
            let timeout_secs = timeouts.get(&name).map(|d| d.as_secs());
            let (in_flight, idle_for_secs, is_tracked) = match tracked.get(&name) {
                Some(&(in_flight, idle_for)) => (in_flight, Some(idle_for), true),
                None => (0, None, false),
            };
            let remaining_secs = match (timeout_secs, in_flight, idle_for_secs) {
                (Some(t), 0, Some(idle)) => Some(t.saturating_sub(idle)),
                (Some(t), n, _) if n > 0 => Some(t),
                _ => None,
            };
            serde_json::json!({
                "profile": name,
                "idle_timeout_secs": timeout_secs,
                "in_flight": in_flight,
                "idle_for_secs": idle_for_secs,
                "remaining_secs": remaining_secs,
                "tracked": is_tracked,
            })
        })
        .collect();
    Ok(Reply::value(200, &serde_json::json!({ "profiles": rows })))
}

/// Read all profiles that have a valid positive `idle_timeout_secs`.
fn configured_timeouts(db: &Connection) -> HashMap<String, Duration> {
    let mut out = HashMap::new();
    let Ok(HValue::Obj(profiles)) = all_profiles_map(db) else {
        return out;
    };
    for (name, profile_h) in profiles {
        let profile = profile_h.to_serde();
        if let Ok(Some(raw)) = opt(&profile, "idle_timeout_secs")
            && let Some(secs) = as_int(Some(raw))
            && secs >= 1
        {
            out.insert(name, Duration::from_secs(secs as u64));
        }
    }
    out
}

/// Run one idle-reaping sweep across the fleet. Returns the number of services
/// stopped.
pub async fn reap_once(app: &Arc<App>) -> usize {
    let timeouts = {
        let db = app.db();
        configured_timeouts(&db)
    };
    if timeouts.is_empty() {
        return 0;
    }

    let collected = match collect_services(app).await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("[idle] collect_services failed: {err:?}");
            return 0;
        }
    };

    let mut stopped = 0;
    for svc in collected.services {
        if svc.get("state").and_then(Value::as_str) != Some("running") {
            continue;
        }
        let Some(profile) = svc.get("profile").and_then(Value::as_str) else {
            continue;
        };
        let Some(&timeout) = timeouts.get(profile) else {
            continue;
        };
        let Some(id) = svc.get("id").filter(|v| !v.is_null()) else {
            continue;
        };
        let Some(node_id) = svc.get("node_id").filter(|v| !v.is_null()) else {
            continue;
        };
        let uptime_s = svc.get("uptime_s").and_then(Value::as_f64);

        if app.cold_starts.is_in_flight(profile)
            || !app.idle.should_reap(profile, timeout, uptime_s)
        {
            continue;
        }

        let agent_url = {
            let db = app.db();
            match bind(node_id).and_then(|key| lookup_agent(&db, &key)) {
                Ok(Some(url)) => url,
                _ => continue,
            }
        };

        // Re-check immediately before stopping in case a request arrived while
        // we were inspecting services or looking up the node.
        if app.idle.has_in_flight(profile)
            || app.cold_starts.is_in_flight(profile)
            || !app.idle.should_reap(profile, timeout, uptime_s)
        {
            continue;
        }

        let payload = HValue::Obj(vec![("id".into(), HValue::from_serde(id))]);
        match rpc::post_json(app, &format!("{agent_url}/services/stop"), &payload).await {
            Ok(resp) if rpc::is_2xx(&resp) => {
                app.cold_starts.invalidate(profile);
                app.target_cache.invalidate(profile);
                app.idle.clear(profile);
                stopped += 1;
                println!(
                    "[idle] stopped {profile} ({}) on {} after {}s idle",
                    concat(id),
                    concat(node_id),
                    timeout.as_secs()
                );
            }
            Ok(resp) => {
                eprintln!(
                    "[idle] stop {profile} ({}) on {} returned HTTP {}",
                    concat(id),
                    concat(node_id),
                    resp.status
                );
            }
            Err(err) => {
                eprintln!(
                    "[idle] stop {profile} ({}) on {} failed: {err}",
                    concat(id),
                    concat(node_id)
                );
            }
        }
    }
    stopped
}

/// Background reaper loop spawned at CP startup. Exits cleanly when
/// [`App::begin_shutdown`] is called.
pub async fn run(app: Arc<App>) {
    let poll = app.tuning.idle_poll;
    loop {
        tokio::select! {
            _ = app.shutting_down() => return,
            _ = tokio::time::sleep(poll) => {}
        }
        reap_once(&app).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db;
    use axum::Router;
    use axum::body::Bytes;
    use axum::routing::{get, post};
    use serde_json::json;
    use std::path::Path;
    use tokio::net::TcpListener;

    fn test_app() -> Arc<App> {
        let conn = db::open(Path::new(":memory:")).unwrap();
        let cfg = Config::from_lookup(|_| None).unwrap();
        App::new(cfg, conn)
    }

    #[tokio::test(start_paused = true)]
    async fn activity_guard_blocks_reaping_until_drop_plus_timeout() {
        let app = test_app();
        let timeout = Duration::from_secs(60);

        let guard = app.idle.begin_request(&app, "kintsugi");
        assert!(app.idle.has_in_flight("kintsugi"));

        // Even 5 minutes into a long stream, in_flight blocks reaping.
        tokio::time::advance(Duration::from_secs(300)).await;
        assert!(!app.idle.should_reap("kintsugi", timeout, Some(600.0)));

        // Stream finishes: last_activity resets to now.
        drop(guard);
        assert!(!app.idle.has_in_flight("kintsugi"));
        assert!(!app.idle.should_reap("kintsugi", timeout, Some(600.0)));

        // 59s later: still not idle enough.
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(!app.idle.should_reap("kintsugi", timeout, Some(600.0)));

        // 60s after stream end: eligible to reap.
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(app.idle.should_reap("kintsugi", timeout, Some(600.0)));
    }

    #[tokio::test(start_paused = true)]
    async fn untracked_service_uses_uptime_or_starts_window() {
        let app = test_app();
        let timeout = Duration::from_secs(120);

        // Freshly started manually: not idle yet.
        assert!(!app.idle.should_reap("manual", timeout, Some(30.0)));
        // Running for 120s with no proxy hits: eligible.
        assert!(app.idle.should_reap("manual", timeout, Some(120.0)));
        // Missing uptime starts a fresh window from first observation.
        assert!(!app.idle.should_reap("nouptime", timeout, None));
        tokio::time::advance(Duration::from_secs(120)).await;
        assert!(app.idle.should_reap("nouptime", timeout, None));
    }

    #[tokio::test]
    async fn reap_once_stops_only_idle_opted_in_services() {
        let stopped_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stopped_clone = Arc::clone(&stopped_ids);

        let fake_agent = Router::new()
            .route(
                "/services",
                get(|| async {
                    json!([
                        {"id": "svc-idle", "profile": "idle-prof", "state": "running", "uptime_s": 120.0},
                        {"id": "svc-busy", "profile": "busy-prof", "state": "running", "uptime_s": 120.0},
                        {"id": "svc-perm", "profile": "perm-prof", "state": "running", "uptime_s": 9999.0}
                    ])
                    .to_string()
                }),
            )
            .route(
                "/services/stop",
                post(move |body: Bytes| {
                    let stopped_clone = Arc::clone(&stopped_clone);
                    async move {
                        if let Ok(parsed) = serde_json::from_slice::<Value>(&body)
                            && let Some(id) = parsed.get("id").and_then(Value::as_str)
                        {
                            stopped_clone.lock().unwrap().push(id.to_owned());
                        }
                        r#"{"ok":true}"#
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, fake_agent).await;
        });

        let app = test_app();
        {
            let db = app.db();
            db.execute(
                "insert into nodes (node_id, hostname, role, hardware_json, agent_url, \
                 registered_at, last_seen_at, state) \
                 values ('n1', 'n1.local', 'worker', '{}', ?, datetime('now'), datetime('now'), 'active')",
                [format!("http://{addr}")],
            )
            .unwrap();
            for (name, pjson) in [
                (
                    "idle-prof",
                    r#"{"binary":"sabrewing","idle_timeout_secs":60}"#,
                ),
                (
                    "busy-prof",
                    r#"{"binary":"sabrewing","idle_timeout_secs":60}"#,
                ),
                ("perm-prof", r#"{"binary":"llama-server"}"#),
            ] {
                db.execute(
                    "insert into profiles (name, profile_json, version, created_at, updated_at) \
                     values (?, ?, 1, datetime('now'), datetime('now'))",
                    [name, pjson],
                )
                .unwrap();
            }
        }

        // Hold an active request guard on busy-prof so it must NOT be reaped.
        let _busy_guard = app.idle.begin_request(&app, "busy-prof");

        let count = reap_once(&app).await;
        assert_eq!(count, 1);
        assert_eq!(*stopped_ids.lock().unwrap(), vec!["svc-idle".to_owned()]);
    }

    #[test]
    fn touch_route_resolves_alias_and_prevents_reap() {
        let app = test_app();
        app.db()
            .execute(
                "insert into profile_aliases (alias_name, target_profile, created_at, updated_at) \
                 values ('kira-alias', 'kintsugi-v2', datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();
        let req = Req {
            method: "POST".to_owned(),
            path: "/api/idle/touch/kira-alias".to_owned(),
            headers: axum::http::HeaderMap::new(),
            authorization: None,
            body: String::new(),
            raw: Vec::new(),
        };
        let reply = touch_route(&app, &req).unwrap();
        assert_eq!(reply.status, 200);
        let parsed: Value = serde_json::from_str(&reply.body).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["profile"], "kintsugi-v2");
        assert_eq!(parsed["alias"], "kira-alias");
        // Even with a large reported uptime_s, the touch resets the idle window.
        assert!(
            !app.idle
                .should_reap("kintsugi-v2", Duration::from_secs(60), Some(9999.0))
        );
    }
}
