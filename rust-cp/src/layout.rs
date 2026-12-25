//! The declarative-layout planner, ported from v0.9.7 `cp/layout.hml`
//! (pure: no database, no HTTP).
//!
//! Given the fleet as it is (current units with measured VRAM per GPU) and
//! the layout the operator wants (desired units with estimated VRAM per
//! GPU), [`plan_layout`] produces an ordered list of steps
//! (`patch_profile`, `stop`, `start`, `restart`) such that projected
//! per-GPU usage never exceeds capacity − margin after any step. The
//! greedy ordering, tie-breaks, parking rule and every message follow the
//! release; `layout_api.rs` builds the inputs and executes the steps.
//!
//! Hemlock objects iterate in insertion order and that order decides ties
//! (which unit a start joins, which stop comes first, holder lists), so the
//! simulation keeps its maps in [`OMap`], an insertion-ordered map.

use serde_json::{Map, Value, json};

use crate::hjson::HValue;
use crate::hval::{self, concat};

const STOP_EST_S: f64 = 3.0;
const DEFAULT_STARTUP_S: f64 = 30.0;
const DEFAULT_MARGIN_MB: i64 = 512;
/// The release gives up after this many ordering rounds.
const MAX_ROUNDS: usize = 500;

// ── an insertion-ordered map ──────────────────────────────────────────

/// A small insertion-ordered map with Hemlock object semantics: assigning an
/// existing key keeps its position, deleting removes it, new keys append.
#[derive(Clone, Debug, PartialEq)]
pub struct OMap<T>(Vec<(String, T)>);

impl<T> Default for OMap<T> {
    fn default() -> Self {
        OMap(Vec::new())
    }
}

impl<T> OMap<T> {
    pub fn new() -> Self {
        OMap(Vec::new())
    }

    pub fn get(&self, key: &str) -> Option<&T> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut T> {
        self.0.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn has(&self, key: &str) -> bool {
        self.0.iter().any(|(k, _)| k == key)
    }

    pub fn set(&mut self, key: &str, value: T) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => self.0.push((key.to_owned(), value)),
        }
    }

    pub fn delete(&mut self, key: &str) -> Option<T> {
        let index = self.0.iter().position(|(k, _)| k == key)?;
        Some(self.0.remove(index).1)
    }

    pub fn keys(&self) -> Vec<String> {
        self.0.iter().map(|(k, _)| k.clone()).collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &T)> {
        self.0.iter().map(|(k, v)| (k, v))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl OMap<i64> {
    /// `{"<k>": MB}` as JSON (key order is not part of the contract).
    pub fn to_value(&self) -> Value {
        Value::Object(self.iter().map(|(k, v)| (k.clone(), json!(v))).collect())
    }

    /// A JSON object read with `ival` per member (non-objects are empty).
    pub fn from_value(value: &Value) -> Self {
        let mut out = OMap::new();
        if let Value::Object(map) = value {
            for (k, v) in map {
                out.set(k, ival(v));
            }
        }
        out
    }
}

// ── small helpers ─────────────────────────────────────────────────────

/// `gpu_key(node_id, idx)`: `"<node>:<idx>"`.
pub fn gpu_key(node_id: &str, index: &str) -> String {
    format!("{node_id}:{index}")
}

/// `ival(v)`: `i32(v)`, 0 for null. A value the release's `i32()` would
/// throw on also reads as 0 here (no agent or request sends one: request
/// shapes are validated first).
pub fn ival(value: &Value) -> i64 {
    if value.is_null() {
        return 0;
    }
    hval::to_i64(value).unwrap_or(0)
}

/// `sorted_ints(a)`: `i32()` of each element, ascending.
pub fn sorted_ints(list: &Value) -> Vec<i64> {
    let mut out: Vec<i64> = match list {
        Value::Array(items) => items.iter().map(ival).collect(),
        _ => Vec::new(),
    };
    out.sort_unstable();
    out
}

/// `same_gpus(a, b)`.
pub fn same_gpus(a: &Value, b: &Value) -> bool {
    sorted_ints(a) == sorted_ints(b)
}

/// `spread_mb(total, gpus)`: even split, remainder on the first GPU.
pub fn spread_mb(total: i64, gpus: &[i64]) -> OMap<i64> {
    let mut out = OMap::new();
    let mut g = gpus.to_vec();
    g.sort_unstable();
    if g.is_empty() {
        return out;
    }
    let n = g.len() as i64;
    let each = (total as f64 / n as f64).trunc() as i64;
    let rem = total - each * n;
    for (i, index) in g.iter().enumerate() {
        out.set(&index.to_string(), each + if i == 0 { rem } else { 0 });
    }
    out
}

/// `mb_total(m)`.
pub fn mb_total(mb: &Value) -> i64 {
    match mb {
        Value::Object(map) => map.values().map(ival).sum(),
        _ => 0,
    }
}

fn ints(list: &[i64]) -> Value {
    Value::Array(list.iter().map(|i| json!(i)).collect())
}

/// Hemlock `==` for two scalars: numbers compare by value.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        _ => a == b,
    }
}

/// `merge_patch(target, patch)`: JSON merge patch (RFC 7386) on ordered
/// values. Objects merge recursively, null deletes a key, anything else
/// (arrays included) replaces.
pub fn merge_patch(target: &HValue, patch: &HValue) -> HValue {
    let HValue::Obj(patch_fields) = patch else {
        return patch.clone();
    };
    let mut out: Vec<(String, HValue)> = match target {
        HValue::Obj(fields) => fields.clone(),
        _ => Vec::new(),
    };
    for (key, value) in patch_fields {
        let position = out.iter().position(|(k, _)| k == key);
        match value {
            HValue::Null => {
                if let Some(i) = position {
                    out.remove(i);
                }
            }
            HValue::Obj(_) => {
                let merged = merge_patch(position.map_or(&HValue::Null, |i| &out[i].1), value);
                match position {
                    Some(i) => out[i].1 = merged,
                    None => out.push((key.clone(), merged)),
                }
            }
            other => match position {
                Some(i) => out[i].1 = other.clone(),
                None => out.push((key.clone(), other.clone())),
            },
        }
    }
    HValue::Obj(out)
}

// ── request validation ────────────────────────────────────────────────

fn is_int(value: &Value) -> bool {
    hval::as_int(Some(value)).is_some()
}

fn num(value: &Value) -> f64 {
    value.as_f64().unwrap_or(f64::NAN)
}

fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|v| !v.is_null())
}

/// `validate_layout_request(body)`: an error string, or `None`.
pub fn validate_layout_request(body: &Value) -> Option<String> {
    if !body.is_object() {
        return Some("body must be a JSON object".into());
    }
    let Some(Value::Array(desired)) = get(body, "desired") else {
        return Some("desired must be an array of { profile, node_id, gpus, port? }".into());
    };
    let mut seen: Vec<String> = Vec::new();
    let mut ports: OMap<String> = OMap::new();
    for (i, e) in desired.iter().enumerate() {
        let at = format!("desired[{i}]");
        if !e.is_object() {
            return Some(format!("{at} must be an object"));
        }
        let profile = match get(e, "profile") {
            Some(Value::String(p)) if !p.is_empty() => p.clone(),
            _ => return Some(format!("{at}.profile (string) is required")),
        };
        if seen.contains(&profile) {
            return Some(format!(
                "profile '{profile}' is listed twice (one instance per profile)"
            ));
        }
        seen.push(profile.clone());
        let node_id = match get(e, "node_id") {
            Some(Value::String(n)) if !n.is_empty() => n.clone(),
            _ => return Some(format!("{at}.node_id (string) is required")),
        };
        let Some(Value::Array(gpus)) = get(e, "gpus") else {
            return Some(format!(
                "{at}.gpus must be an array of GPU indices ([] = CPU)"
            ));
        };
        for g in gpus {
            if !is_int(g) || num(g) < 0.0 || num(g) > 255.0 {
                return Some(format!("{at}.gpus must hold GPU indices"));
            }
        }
        if let Some(port) = get(e, "port") {
            if !is_int(port) || num(port) < 1024.0 || num(port) > 65535.0 {
                return Some(format!("{at}.port must be an integer 1024-65535"));
            }
            let key = format!("{node_id}:{}", concat(port));
            if let Some(holder) = ports.get(&key) {
                return Some(format!(
                    "port {} on {node_id} is used by both '{holder}' and '{profile}'",
                    concat(port)
                ));
            }
            ports.set(&key, profile.clone());
        }
        if let Some(vram) = get(e, "vram_mb")
            && !(is_int(vram) && num(vram) >= 0.0)
            && !vram.is_object()
        {
            return Some(format!(
                "{at}.vram_mb must be MB (integer, whole service) or {{\"<gpu>\": MB}}"
            ));
        }
    }
    if let Some(patches) = get(body, "profile_patches")
        && !patches.is_object()
    {
        return Some("profile_patches must be an object { profile: patch }".into());
    }
    if let Some(margin) = get(body, "margin_mb")
        && (!is_int(margin) || num(margin) < 0.0)
    {
        return Some("margin_mb must be a non-negative integer".into());
    }
    None
}

// ── planner inputs ────────────────────────────────────────────────────

/// A shared server's configuration, or a member's share of one.
#[derive(Clone, Debug, PartialEq)]
pub struct Share {
    pub adapters: Vec<Value>,
    pub slots: i64,
    pub ctx_per_slot: i64,
}

/// A unit member: a profile instance (current) or a wanted one (desired).
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub profile: String,
    pub port: Value,
    /// Service id (current members only).
    pub id: Value,
    pub fp: String,
    pub model_path: Value,
    pub share: Option<Share>,
    /// Seconds to healthy (desired members; `None` = 30).
    pub startup_s: Option<f64>,
}

/// A running process holding GPU memory.
#[derive(Clone, Debug, PartialEq)]
pub struct CurrentUnit {
    pub uid: String,
    /// `service`, `shared` or `stopping`.
    pub kind: String,
    pub node_id: String,
    /// As the agent reported them (shown back in `from`).
    pub gpus: Value,
    pub mb: OMap<i64>,
    pub group: Value,
    pub config: Option<Share>,
    /// Ports held by a stopping process.
    pub ports: Vec<Value>,
    pub members: Vec<Member>,
}

/// A process the layout wants.
#[derive(Clone, Debug, PartialEq)]
pub struct DesiredUnit {
    pub uid: String,
    /// `service` or `shared`.
    pub kind: String,
    pub node_id: String,
    pub gpus: Vec<i64>,
    pub mb: OMap<i64>,
    /// `mb` as estimated, shown as the start step's `est_mb`.
    pub mb_raw: Value,
    pub source: Value,
    pub group: Value,
    pub members: Vec<Member>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PatchStep {
    pub profile: String,
    pub patch: Value,
    pub restart: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlanInput {
    /// `None` = 512.
    pub margin_mb: Option<i64>,
    /// `None` = true.
    pub keep_unlisted: Option<bool>,
    /// `"<node>:<gpu>"` → total MB.
    pub capacity: OMap<i64>,
    /// `"<node>:<gpu>"` → MB nobody in `current` owns.
    pub fixed: OMap<i64>,
    pub current: Vec<CurrentUnit>,
    pub desired: Vec<DesiredUnit>,
    pub patches: Vec<PatchStep>,
}

// ── simulation state ──────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct Unit {
    uid: String,
    kind: String,
    node_id: String,
    mb: OMap<i64>,
    members: OMap<Member>,
    du: Option<String>,
    config: Option<Share>,
    slots_in_use: i64,
    cps_in_use: i64,
}

impl Unit {
    fn new(uid: String, kind: &str, node_id: &str, mb: &OMap<i64>) -> Self {
        Unit {
            uid,
            kind: kind.to_owned(),
            node_id: node_id.to_owned(),
            mb: mb.clone(),
            members: OMap::new(),
            du: None,
            config: None,
            slots_in_use: 0,
            cps_in_use: 0,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct State {
    usage: OMap<i64>,
    live: OMap<Unit>,
    located: OMap<String>,
    ports: OMap<String>,
}

fn port_key(node_id: &str, port: &Value) -> String {
    gpu_key(node_id, &concat(port))
}

fn add_mb(st: &mut State, node_id: &str, mb: &OMap<i64>, sign: i64) {
    for (g, v) in mb.iter() {
        let key = gpu_key(node_id, g);
        let now = st.usage.get(&key).copied().unwrap_or(0);
        st.usage.set(&key, now + sign * v);
    }
}

/// Remove `profile` from unit `uid`, freeing the unit when it was the last
/// member (stopping units are never freed).
fn drop_member(st: &mut State, uid: &str, profile: &str) {
    let Some(unit) = st.live.get_mut(uid) else {
        return;
    };
    if let Some(m) = unit.members.delete(profile) {
        if !m.port.is_null() {
            let key = port_key(&unit.node_id, &m.port);
            if st.ports.get(&key).map(String::as_str) == Some(profile) {
                st.ports.delete(&key);
            }
        }
        if let Some(share) = &m.share {
            unit.slots_in_use -= share.slots;
        }
    }
    free_if_empty(st, uid);
}

fn free_if_empty(st: &mut State, uid: &str) {
    let Some(unit) = st.live.get(uid) else { return };
    if unit.members.is_empty() && unit.kind != "stopping" {
        let (node, mb) = (unit.node_id.clone(), unit.mb.clone());
        add_mb(st, &node, &mb, -1);
        st.live.delete(uid);
    }
}

/// `sim_stop(st, profile)`.
fn sim_stop(st: &mut State, profile: &str) {
    let Some(uid) = st.located.delete(profile) else {
        return;
    };
    drop_member(st, &uid, profile);
}

struct Started {
    joined: bool,
    restarts: bool,
    reload_members: Vec<String>,
}

/// `join_config(u, dm)`: does member `dm` joining `u` restart it?
fn join_config(u: &Unit, dm: &Member) -> Option<Share> {
    let (Some(sh), Some(cur)) = (&dm.share, &u.config) else {
        return None;
    };
    let mut adapters = cur.adapters.clone();
    let mut missing = false;
    for a in &sh.adapters {
        if !adapters.iter().any(|b| same(a, b)) {
            adapters.push(a.clone());
            missing = true;
        }
    }
    let slots = u.slots_in_use + sh.slots;
    let cps = u.cps_in_use.max(sh.ctx_per_slot);
    let covered = !missing && slots <= cur.slots && cps <= cur.ctx_per_slot;
    (!covered).then_some(Share {
        adapters,
        slots,
        ctx_per_slot: cps,
    })
}

/// `sim_start(st, du, dm)`.
fn sim_start(st: &mut State, du: &DesiredUnit, dm: &Member) -> Started {
    let mut res = Started {
        joined: false,
        restarts: false,
        reload_members: Vec::new(),
    };
    let found = st
        .live
        .iter()
        .find(|(_, u)| u.du.as_deref() == Some(du.uid.as_str()))
        .map(|(k, _)| k.clone());
    let uid = match found {
        None => {
            let mut target = Unit::new(format!("d:{}", du.uid), &du.kind, &du.node_id, &du.mb);
            target.du = Some(du.uid.clone());
            target.config = dm.share.clone();
            let uid = target.uid.clone();
            st.live.set(&uid, target);
            add_mb(st, &du.node_id, &du.mb, 1);
            uid
        }
        Some(uid) => {
            res.joined = true;
            let mut delta = OMap::new();
            let node = {
                let Some(target) = st.live.get_mut(&uid) else {
                    return res;
                };
                // The unit grows to the desired size if that is bigger than
                // what it holds now (a shared server restarted larger).
                for (g, want) in du.mb.iter() {
                    let have = target.mb.get(g).copied().unwrap_or(0);
                    if *want > have {
                        delta.set(g, want - have);
                        target.mb.set(g, *want);
                    }
                }
                if let Some(config) = join_config(target, dm) {
                    res.restarts = true;
                    res.reload_members = target.members.keys();
                    target.config = Some(config);
                }
                target.node_id.clone()
            };
            add_mb(st, &node, &delta, 1);
            uid
        }
    };
    if let Some(target) = st.live.get_mut(&uid) {
        target.members.set(&dm.profile, dm.clone());
        if let Some(share) = &dm.share {
            target.slots_in_use += share.slots;
            target.cps_in_use = target.cps_in_use.max(share.ctx_per_slot);
        }
    }
    st.located.set(&dm.profile, uid);
    if !dm.port.is_null() {
        st.ports
            .set(&port_key(&du.node_id, &dm.port), dm.profile.clone());
    }
    res
}

/// `port_free(st, node_id, port, profile)`.
fn port_free(st: &State, node_id: &str, port: &Value, profile: &str) -> bool {
    if port.is_null() {
        return true;
    }
    st.ports
        .get(&port_key(node_id, port))
        .is_none_or(|holder| holder == profile)
}

/// `within`: no GPU that went up ended above capacity − margin.
fn within(before: &State, after: &State, cap: &OMap<i64>, margin: i64) -> bool {
    after.usage.iter().all(|(k, after_mb)| {
        let before_mb = before.usage.get(k).copied().unwrap_or(0);
        if *after_mb <= before_mb {
            return true;
        }
        match cap.get(k) {
            None => true,
            Some(total) => *after_mb <= total - margin,
        }
    })
}

fn projection(st: &State, cap: &OMap<i64>) -> Value {
    let mut keys = cap.keys();
    keys.sort();
    Value::Object(
        keys.into_iter()
            .map(|k| {
                let used = st.usage.get(&k).copied().unwrap_or(0);
                (k, json!(used))
            })
            .collect(),
    )
}

// ── the planner ───────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct Old {
    node_id: String,
    gpus: Value,
    port: Value,
    service_id: Value,
    model_path: Value,
    kind: String,
}

impl Old {
    fn to_value(&self) -> Value {
        json!({
            "node_id": self.node_id,
            "gpus": self.gpus,
            "port": self.port,
            "service_id": self.service_id,
            "model_path": self.model_path,
            "kind": self.kind,
        })
    }
}

#[derive(Clone, Debug)]
struct Change {
    kind: &'static str,
    profile: String,
    du: usize,
    dm: Member,
    old: Option<Old>,
    why: Option<String>,
}

struct Tried {
    state: State,
    start: Started,
    stopped_old: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Make before break: start the new copy, then stop the old one.
    Mbb,
    /// Break before make: stop the old copy (if running), then start.
    Bbm,
}

struct Planner<'a> {
    desired: &'a [DesiredUnit],
    cap: &'a OMap<i64>,
    margin: i64,
}

impl Planner<'_> {
    /// `try_change(st, a, mode, cap, margin)`.
    fn try_change(&self, st: &State, a: &Change, mode: Mode) -> Option<Tried> {
        let du = &self.desired[a.du];
        let mut t = st.clone();
        let old_running = a.old.is_some() && t.located.has(&a.profile);
        if mode == Mode::Mbb {
            let old = a.old.as_ref().filter(|_| old_running)?;
            // The old copy keeps its port; the new one must be elsewhere.
            if old.node_id == du.node_id && same(&old.port, &a.dm.port) {
                return None;
            }
            let before = t.clone();
            let held = t.located.delete(&a.profile)?;
            if !port_free(&t, &du.node_id, &a.dm.port, &a.profile) {
                return None;
            }
            let start = sim_start(&mut t, du, &a.dm);
            if !within(&before, &t, self.cap, self.margin) {
                return None;
            }
            // Stop the old copy (its unit loses this member).
            if let Some(unit) = t.live.get_mut(&held) {
                if let Some(m) = unit.members.delete(&a.profile)
                    && !m.port.is_null()
                {
                    let key = port_key(&unit.node_id, &m.port);
                    if t.ports.get(&key).map(String::as_str) == Some(a.profile.as_str()) {
                        t.ports.delete(&key);
                    }
                }
                free_if_empty(&mut t, &held);
            }
            // The new start registered the profile's port; restore it.
            if !a.dm.port.is_null() {
                t.ports
                    .set(&port_key(&du.node_id, &a.dm.port), a.profile.clone());
            }
            return Some(Tried {
                state: t,
                start,
                stopped_old: true,
            });
        }
        let mut stopped = false;
        if old_running {
            sim_stop(&mut t, &a.profile);
            stopped = true;
        }
        if !port_free(&t, &du.node_id, &a.dm.port, &a.profile) {
            return None;
        }
        let mid = t.clone();
        let start = sim_start(&mut t, du, &a.dm);
        if !within(&mid, &t, self.cap, self.margin) {
            return None;
        }
        Some(Tried {
            state: t,
            start,
            stopped_old: stopped,
        })
    }

    /// How many other pending changes fit (in either mode) in `st`.
    fn count_fitting(&self, st: &State, pending: &[Change], skip: usize) -> i64 {
        pending
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                *i != skip
                    && (self.try_change(st, p, Mode::Bbm).is_some()
                        || self.try_change(st, p, Mode::Mbb).is_some())
            })
            .count() as i64
    }
}

fn est_of(a: &Change) -> f64 {
    a.dm.startup_s.unwrap_or(DEFAULT_STARTUP_S)
}

fn stop_step(
    profile: &str,
    node_id: &str,
    gpus: &Value,
    port: &Value,
    service_id: &Value,
    reason: &str,
) -> Map<String, Value> {
    let mut s = Map::new();
    s.insert("op".into(), json!("stop"));
    s.insert("profile".into(), json!(profile));
    s.insert("node_id".into(), json!(node_id));
    s.insert("gpus".into(), ints(&sorted_ints(gpus)));
    s.insert("port".into(), port.clone());
    s.insert("service_id".into(), service_id.clone());
    s.insert("reason".into(), json!(reason));
    s.insert("est_s".into(), json!(STOP_EST_S));
    s
}

fn obj_get<'a>(map: &'a Map<String, Value>, key: &str) -> &'a Value {
    map.get(key).unwrap_or(&Value::Null)
}

/// Which running instance of each desired profile counts as its current one
/// (C66, issue #46): the first listed instance that already sits where the
/// layout wants it (same node and GPU set, and same port when the desired
/// member names one). Profiles with no such instance are absent, so the
/// first listed instance stays current, as in the release. The release
/// always took the first listed one, so after a make-before-break move to a
/// node sorting after the old one it stopped the new copy as an "extra",
/// restarted it on the next plan, and oscillated until the run gave up.
///
/// Returns profile → (index into `inp.current`, index into its `members`).
fn preferred_instances(inp: &PlanInput) -> OMap<(usize, usize)> {
    let mut out: OMap<(usize, usize)> = OMap::new();
    for du in &inp.desired {
        let want_gpus = ints(&du.gpus);
        for dm in &du.members {
            if out.has(&dm.profile) {
                continue;
            }
            let found = inp.current.iter().enumerate().find_map(|(ci, cu)| {
                if cu.node_id != du.node_id || !same_gpus(&cu.gpus, &want_gpus) {
                    return None;
                }
                cu.members
                    .iter()
                    .position(|m| {
                        m.profile == dm.profile
                            && (dm.port.is_null() || ival(&m.port) == ival(&dm.port))
                    })
                    .map(|mi| (ci, mi))
            });
            if let Some(pick) = found {
                out.set(&dm.profile, pick);
            }
        }
    }
    out
}

/// `plan_layout(inp)`.
pub fn plan_layout(inp: &PlanInput) -> Value {
    let margin = inp.margin_mb.unwrap_or(DEFAULT_MARGIN_MB);
    let keep_unlisted = inp.keep_unlisted.unwrap_or(true);
    let cap = &inp.capacity;
    let desired = &inp.desired;
    let planner = Planner {
        desired,
        cap,
        margin,
    };

    // ── initial state ──
    let mut st = State::default();
    for (k, _) in cap.iter() {
        st.usage.set(k, 0);
    }
    for (k, v) in inp.fixed.iter() {
        let now = st.usage.get(k).copied().unwrap_or(0);
        st.usage.set(k, now + v);
    }
    struct Cur<'a> {
        unit: String,
        m: &'a Member,
        cu: &'a CurrentUnit,
    }
    let preferred = preferred_instances(inp);
    let mut cur_by_profile: OMap<Cur> = OMap::new();
    let mut extras: Vec<Cur> = Vec::new();
    for (ci, cu) in inp.current.iter().enumerate() {
        let mut u = Unit::new(format!("c:{}", cu.uid), &cu.kind, &cu.node_id, &cu.mb);
        u.config = cu.config.clone();
        for (mi, m) in cu.members.iter().enumerate() {
            let is_extra = match preferred.get(&m.profile) {
                Some(&pick) => pick != (ci, mi),
                None => cur_by_profile.has(&m.profile),
            };
            if is_extra {
                extras.push(Cur {
                    unit: u.uid.clone(),
                    m,
                    cu,
                });
                if !m.port.is_null() {
                    st.ports.set(
                        &port_key(&cu.node_id, &m.port),
                        format!("(extra) {}", m.profile),
                    );
                }
                continue;
            }
            u.members.set(&m.profile, m.clone());
            if let Some(share) = &m.share {
                u.slots_in_use += share.slots;
                u.cps_in_use = u.cps_in_use.max(share.ctx_per_slot);
            }
            cur_by_profile.set(
                &m.profile,
                Cur {
                    unit: u.uid.clone(),
                    m,
                    cu,
                },
            );
            st.located.set(&m.profile, u.uid.clone());
            if !m.port.is_null() {
                st.ports
                    .set(&port_key(&cu.node_id, &m.port), m.profile.clone());
            }
        }
        for p in &cu.ports {
            st.ports
                .set(&port_key(&cu.node_id, p), "(stopping)".to_owned());
        }
        let (uid, node, mb) = (u.uid.clone(), u.node_id.clone(), u.mb.clone());
        st.live.set(&uid, u);
        add_mb(&mut st, &node, &mb, 1);
    }
    let initial = st.clone();

    // Desired member index and shared correspondence (same group, node,
    // GPU set, and no listed member of the server changes fingerprint).
    let mut listed: Vec<String> = Vec::new();
    for du in desired {
        for dm in &du.members {
            listed.push(dm.profile.clone());
        }
        if du.kind != "shared" {
            continue;
        }
        for cu in &inp.current {
            if cu.kind != "shared" || !same(&cu.group, &du.group) {
                continue;
            }
            if cu.node_id != du.node_id || !same_gpus(&cu.gpus, &ints(&du.gpus)) {
                continue;
            }
            let changed = cu.members.iter().any(|cm| {
                du.members
                    .iter()
                    .any(|dm| dm.profile == cm.profile && dm.fp != cm.fp && !cm.fp.is_empty())
            });
            if changed {
                continue;
            }
            if let Some(lu) = st.live.get_mut(&format!("c:{}", cu.uid))
                && lu.du.is_none()
            {
                lu.du = Some(du.uid.clone());
                break;
            }
        }
    }

    // ── classify ──
    let mut changes: Vec<Change> = Vec::new();
    struct PureStop<'a> {
        profile: String,
        reason: &'static str,
        m: &'a Member,
        cu: &'a CurrentUnit,
        extra_unit: Option<String>,
    }
    let mut pure_stops: Vec<PureStop> = Vec::new();
    let mut unchanged: Vec<Value> = Vec::new();
    let mut warnings: Vec<Value> = Vec::new();
    for (di, du) in desired.iter().enumerate() {
        for dm in &du.members {
            let Some(cur) = cur_by_profile.get(&dm.profile) else {
                changes.push(Change {
                    kind: "start",
                    profile: dm.profile.clone(),
                    du: di,
                    dm: dm.clone(),
                    old: None,
                    why: None,
                });
                continue;
            };
            let cu = cur.cu;
            let lu_du = st.live.get(&cur.unit).and_then(|u| u.du.clone());
            let same_place = cu.node_id == du.node_id
                && same_gpus(&cu.gpus, &ints(&du.gpus))
                && ival(&cur.m.port) == ival(&dm.port);
            let same_kind = if du.kind == "service" {
                cu.kind == "service"
            } else {
                cu.kind == "shared" && lu_du.as_deref() == Some(du.uid.as_str())
            };
            let old = Old {
                node_id: cu.node_id.clone(),
                gpus: if cu.gpus.is_null() {
                    json!([])
                } else {
                    cu.gpus.clone()
                },
                port: cur.m.port.clone(),
                service_id: cur.m.id.clone(),
                model_path: cur.m.model_path.clone(),
                kind: cu.kind.clone(),
            };
            // An agent too old to stamp fingerprints reports "": treat as
            // unchanged and say so.
            let mut fp_same = cur.m.fp == dm.fp;
            if cur.m.fp.is_empty() {
                fp_same = true;
                warnings.push(json!(format!(
                    "{}: its agent doesn't report profile fingerprints (older agent) — profile \
                     changes won't restart it; upgrade the agent",
                    dm.profile
                )));
            }
            if same_place && same_kind && fp_same {
                if du.kind == "service"
                    && let Some(lu) = st.live.get_mut(&cur.unit)
                {
                    lu.du = Some(du.uid.clone());
                }
                unchanged.push(json!(dm.profile));
                continue;
            }
            let kind = if same_place && du.kind == "service" && cu.kind == "service" {
                "restart"
            } else {
                "move"
            };
            let mut why = String::new();
            if !fp_same {
                why = "profile change".into();
            }
            if !same_place {
                let join = |g: &[i64]| g.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
                why = format!(
                    "{}placement {}[{}]:{} → {}[{}]:{}",
                    if why.is_empty() {
                        String::new()
                    } else {
                        format!("{why}, ")
                    },
                    cu.node_id,
                    join(&sorted_ints(&cu.gpus)),
                    concat(&cur.m.port),
                    du.node_id,
                    join(&du.gpus),
                    concat(&dm.port)
                );
            }
            if why.is_empty() {
                why = "joins/leaves a shared server".into();
            }
            changes.push(Change {
                kind,
                profile: dm.profile.clone(),
                du: di,
                dm: dm.clone(),
                old: Some(old),
                why: Some(why),
            });
        }
    }
    for (p, cur) in cur_by_profile.iter() {
        if listed.contains(p) || keep_unlisted {
            continue;
        }
        pure_stops.push(PureStop {
            profile: p.clone(),
            reason: "not in the layout",
            m: cur.m,
            cu: cur.cu,
            extra_unit: None,
        });
    }
    for x in &extras {
        if keep_unlisted && !listed.contains(&x.m.profile) {
            continue;
        }
        pure_stops.push(PureStop {
            profile: x.m.profile.clone(),
            reason: "extra instance",
            m: x.m,
            cu: x.cu,
            extra_unit: Some(x.unit.clone()),
        });
    }

    // ── end state must fit ──
    let mut fin = st.clone();
    for ps in &pure_stops {
        match &ps.extra_unit {
            Some(eu) => free_if_empty(&mut fin, eu),
            None => sim_stop(&mut fin, &ps.profile),
        }
    }
    for c in &changes {
        if c.old.is_some() {
            sim_stop(&mut fin, &c.profile);
        }
    }
    for c in &changes {
        sim_start(&mut fin, &desired[c.du], &c.dm);
    }
    let mut overflows = Vec::new();
    let mut fkeys = cap.keys();
    fkeys.sort();
    for k in &fkeys {
        let used = fin.usage.get(k).copied().unwrap_or(0);
        let total = cap.get(k).copied().unwrap_or(0);
        let usable = total - margin;
        if used <= usable {
            continue;
        }
        let mut holders = Vec::new();
        let mut held = 0;
        for (_, u) in fin.live.iter() {
            for (g, mb) in u.mb.iter() {
                if gpu_key(&u.node_id, g) != *k || *mb <= 0 {
                    continue;
                }
                let mut names: Vec<Value> = u.members.keys().into_iter().map(Value::from).collect();
                if names.is_empty() {
                    names.push(json!("(stopping process)"));
                }
                let mut source = json!("measured");
                if let Some(d) =
                    u.du.as_ref()
                        .and_then(|uid| desired.iter().find(|d| &d.uid == uid))
                    && u.uid == format!("d:{}", d.uid)
                {
                    source = if d.source.is_null() {
                        json!("estimate")
                    } else {
                        d.source.clone()
                    };
                }
                holders.push(json!({"profiles": names, "mb": mb, "source": source}));
                held += mb;
            }
        }
        let (node, gpu) = k.split_once(':').unwrap_or((k.as_str(), ""));
        overflows.push(json!({
            "node_id": node,
            "gpu": ival(&json!(gpu)),
            "projected_mb": used,
            "capacity_mb": total,
            "margin_mb": margin,
            "usable_mb": usable,
            "over_by_mb": used - usable,
            "other_mb": used - held,
            "holders": holders,
        }));
    }
    if !overflows.is_empty() {
        let parts: Vec<String> = overflows
            .iter()
            .map(|o| {
                format!(
                    "{} GPU {} by {} MB ({} of {} usable)",
                    concat(&o["node_id"]),
                    o["gpu"],
                    o["over_by_mb"],
                    o["projected_mb"],
                    o["usable_mb"]
                )
            })
            .collect();
        return json!({
            "ok": false,
            "error": format!("infeasible: the layout overflows {}", parts.join("; ")),
            "overflows": overflows,
            "final_mb": projection(&fin, cap),
        });
    }

    // ── order ──
    let mut steps: Vec<Map<String, Value>> = Vec::new();
    for pt in &inp.patches {
        let mut s = Map::new();
        s.insert("op".into(), json!("patch_profile"));
        s.insert("profile".into(), json!(pt.profile));
        s.insert("patch".into(), pt.patch.clone());
        s.insert("restart".into(), json!(pt.restart));
        s.insert("est_s".into(), json!(0.0));
        s.insert("projected_mb".into(), projection(&st, cap));
        steps.push(s);
    }
    for ps in &pure_stops {
        match &ps.extra_unit {
            Some(eu) => {
                if !ps.m.port.is_null() {
                    st.ports.delete(&port_key(&ps.cu.node_id, &ps.m.port));
                }
                if let Some(unit) = st.live.get_mut(eu) {
                    unit.members.delete(&ps.profile);
                }
                free_if_empty(&mut st, eu);
            }
            None => sim_stop(&mut st, &ps.profile),
        }
        let mut s = stop_step(
            &ps.profile,
            &ps.cu.node_id,
            &ps.cu.gpus,
            &ps.m.port,
            &ps.m.id,
            ps.reason,
        );
        s.insert("projected_mb".into(), projection(&st, cap));
        steps.push(s);
    }

    let mut pending = changes;
    let mut parked: Vec<String> = Vec::new();
    let mut rounds = 0;
    while !pending.is_empty() {
        rounds += 1;
        if rounds > MAX_ROUNDS {
            return json!({
                "ok": false,
                "error": "planner did not converge (internal)",
                "steps": steps,
            });
        }
        // Candidates that fit now; the one unblocking the most others wins.
        let mut best: Option<(usize, Mode, Tried)> = None;
        let mut best_score = -1;
        for (i, a) in pending.iter().enumerate() {
            let mut mode = Mode::Mbb;
            let mut r = planner.try_change(&st, a, Mode::Mbb);
            if r.is_none() {
                mode = Mode::Bbm;
                r = planner.try_change(&st, a, Mode::Bbm);
            }
            if let Some(r) = r {
                let score = planner.count_fitting(&r.state, &pending, i)
                    - planner.count_fitting(&st, &pending, i);
                if score > best_score {
                    best_score = score;
                    best = Some((i, mode, r));
                }
            }
        }
        if let Some((index, mode, res)) = best {
            let a = pending.remove(index);
            let du = &desired[a.du];
            let reason = if a.kind == "start" {
                if parked.contains(&a.profile) {
                    format!("parked earlier; {}", a.why.clone().unwrap_or_default())
                } else {
                    "not running".to_owned()
                }
            } else {
                a.why.clone().unwrap_or_default()
            };
            let mut start = Map::new();
            start.insert("op".into(), json!("start"));
            start.insert("profile".into(), json!(a.profile));
            start.insert("node_id".into(), json!(du.node_id));
            start.insert("gpus".into(), ints(&du.gpus));
            start.insert("port".into(), a.dm.port.clone());
            start.insert("est_mb".into(), du.mb_raw.clone());
            start.insert("est_source".into(), du.source.clone());
            start.insert("est_s".into(), json!(est_of(&a)));
            start.insert("reason".into(), json!(reason));
            if du.kind == "shared" {
                start.insert("shared_group".into(), du.group.clone());
                if res.start.joined {
                    start.insert("joins".into(), json!(true));
                }
                if res.start.restarts {
                    start.insert("restarts_shared".into(), json!(true));
                    start.insert("reload_members".into(), json!(res.start.reload_members));
                }
            }
            let old = a.old.clone();
            if a.kind == "restart" && res.stopped_old {
                start.insert("op".into(), json!("restart"));
                start.insert(
                    "from".into(),
                    old.as_ref().map_or(Value::Null, Old::to_value),
                );
                start.insert("est_s".into(), json!(STOP_EST_S + est_of(&a)));
                st = res.state;
                start.insert("projected_mb".into(), projection(&st, cap));
                steps.push(start);
                continue;
            }
            if mode == Mode::Mbb {
                st = res.state;
                start.insert("projected_mb".into(), projection(&st, cap));
                start.insert("make_before_break".into(), json!(true));
                steps.push(start);
                if let Some(old) = &old {
                    let mut s = stop_step(
                        &a.profile,
                        &old.node_id,
                        &old.gpus,
                        &old.port,
                        &old.service_id,
                        "moved (new copy already serving)",
                    );
                    s.insert("projected_mb".into(), projection(&st, cap));
                    steps.push(s);
                }
                continue;
            }
            if res.stopped_old
                && let Some(old) = &old
            {
                // Show the stop on its own (projection after the stop).
                let mut mid = st.clone();
                sim_stop(&mut mid, &a.profile);
                let mut s = stop_step(
                    &a.profile,
                    &old.node_id,
                    &old.gpus,
                    &old.port,
                    &old.service_id,
                    &format!("moving: {}", a.why.clone().unwrap_or_default()),
                );
                s.insert("then_start".into(), json!(true));
                s.insert("projected_mb".into(), projection(&mid, cap));
                steps.push(s);
            }
            st = res.state;
            start.insert("projected_mb".into(), projection(&st, cap));
            steps.push(start);
            continue;
        }
        // Nothing fits: park the old copy whose removal unblocks the
        // cheapest next change.
        let mut pick: Option<usize> = None;
        let mut pick_cost = 0.0;
        let mut pick_freed = -1;
        for (j, a) in pending.iter().enumerate() {
            if a.old.is_none() || !st.located.has(&a.profile) {
                continue;
            }
            let mut t = st.clone();
            sim_stop(&mut t, &a.profile);
            let mut cost = -1.0;
            for b in &pending {
                if planner.try_change(&t, b, Mode::Bbm).is_some() {
                    let c = est_of(b);
                    if cost < 0.0 || c < cost {
                        cost = c;
                    }
                }
            }
            let freed: i64 = st
                .usage
                .iter()
                .map(|(k, v)| v - t.usage.get(k).copied().unwrap_or(0))
                .sum();
            if cost >= 0.0 {
                if pick.is_none() || pick_cost < 0.0 || cost < pick_cost {
                    pick = Some(j);
                    pick_cost = cost;
                    pick_freed = freed;
                }
            } else if pick.is_none() || (pick_cost < 0.0 && freed > pick_freed) {
                pick = Some(j);
                pick_cost = -1.0;
                pick_freed = freed;
            }
        }
        let Some(pick) = pick else {
            let names: Vec<String> = pending
                .iter()
                .map(|a| {
                    let du = &desired[a.du];
                    match st.ports.get(&port_key(&du.node_id, &a.dm.port)) {
                        Some(holder) if *holder != a.profile => format!(
                            "{} (port {} on {} is held by {holder})",
                            a.profile,
                            concat(&a.dm.port),
                            du.node_id
                        ),
                        _ => a.profile.clone(),
                    }
                })
                .collect();
            return json!({
                "ok": false,
                "error": format!(
                    "no order fits within capacity − margin for: {} (end state fits; try a \
                     smaller margin_mb or stop something first)",
                    names.join(", ")
                ),
                "steps": steps,
                "final_mb": projection(&fin, cap),
            });
        };
        let a = &mut pending[pick];
        sim_stop(&mut st, &a.profile);
        parked.push(a.profile.clone());
        a.why = Some(format!(
            "was parked to make room; {}",
            a.why.clone().unwrap_or_default()
        ));
        if let Some(old) = &a.old {
            let mut s = stop_step(
                &a.profile,
                &old.node_id,
                &old.gpus,
                &old.port,
                &old.service_id,
                "parked: nothing fits until it moves; it restarts at its new place later",
            );
            s.insert("parked".into(), json!(true));
            s.insert("projected_mb".into(), projection(&st, cap));
            steps.push(s);
        }
    }

    // ── number, downtime ──
    for (i, s) in steps.iter_mut().enumerate() {
        s.insert("n".into(), json!(i + 1));
    }
    let est = |s: &Map<String, Value>| obj_get(s, "est_s").as_f64().unwrap_or(0.0);
    let text = |s: &Map<String, Value>, k: &str| obj_get(s, k).as_str().unwrap_or("").to_owned();
    let mut downtime = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for (si, s) in steps.iter().enumerate() {
        let op = text(s, "op");
        let profile = text(s, "profile");
        if op == "restart" {
            downtime.push(
                json!({"profile": profile, "expected_s": est(s), "kind": "restart",
                                 "steps": [s["n"]]}),
            );
        } else if op == "stop" && !seen.contains(&profile) {
            let mut total = est(s);
            let mut end = None;
            for later in &steps[si + 1..] {
                total += est(later);
                if text(later, "op") == "start" && text(later, "profile") == profile {
                    end = Some(later);
                    break;
                }
            }
            if let Some(end) = end {
                let kind = if obj_get(s, "parked") == &json!(true) {
                    "parked move"
                } else {
                    "move"
                };
                downtime.push(
                    json!({"profile": profile, "expected_s": total, "kind": kind,
                                     "steps": [s["n"], end["n"]]}),
                );
            } else if text(s, "reason") != "moved (new copy already serving)" {
                downtime.push(
                    json!({"profile": profile, "expected_s": -1.0, "kind": "stopped",
                                     "steps": [s["n"]]}),
                );
            }
            seen.push(profile.clone());
        }
        if op == "start"
            && obj_get(s, "restarts_shared") == &json!(true)
            && let Some(Value::Array(members)) = s.get("reload_members")
        {
            for p in members {
                downtime.push(json!({"profile": p, "expected_s": est(s),
                                     "kind": "shared server reload", "steps": [s["n"]]}));
            }
        }
    }
    let mut peak = OMap::new();
    for (k, _) in cap.iter() {
        peak.set(k, initial.usage.get(k).copied().unwrap_or(0));
    }
    for s in &steps {
        if let Some(Value::Object(pm)) = s.get("projected_mb") {
            for (k, v) in pm {
                let v = ival(v);
                if v > peak.get(k).copied().unwrap_or(0) {
                    peak.set(k, v);
                }
            }
        }
    }
    let usable: OMap<i64> = OMap(cap.iter().map(|(k, v)| (k.clone(), v - margin)).collect());
    json!({
        "ok": true,
        "noop": steps.is_empty(),
        "steps": steps,
        "unchanged": unchanged,
        "downtime": downtime,
        "initial_mb": projection(&initial, cap),
        "final_mb": projection(&st, cap),
        "peak_mb": peak.to_value(),
        "capacity_mb": cap.to_value(),
        "usable_mb": usable.to_value(),
        "margin_mb": margin,
        "warnings": warnings,
    })
}

#[cfg(test)]
#[path = "layout_tests.rs"]
mod tests;
