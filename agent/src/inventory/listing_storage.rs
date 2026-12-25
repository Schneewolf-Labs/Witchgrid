//! Private-fixture list_services selection and projection from v0.9.7.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    binary_lingering::{BinaryLingeringInputs, stopped_row_binary_lingering},
    lingering::StoppedRow,
    member_capacity::MemberIntent,
    row_binary::{NonStringBinary, row_binary},
    shared_member::{MemberDiscoveryEffects, MemberDiscoveryError, discover_shared_member},
    shared_server::{ServerAggregationError, ServerProfile, aggregate_shared_server_with_intents},
    vram_storage::{VramReadError, read_vram},
};

/// Qualified inputs: unique non-null NUL-free TEXT IDs, ordinary NUL-free
/// TEXT/NULL columns, i32 PID/port/version, nullable INTEGER elapsed seconds,
/// distinct started_at strings. GPU pins are SQL NULL, empty text, JSON null
/// or arrays of nonnegative i32 indices. Profile JSON is SQL NULL or a
/// simple object with absent/null/string binary. VRAM uses read_vram's
/// typed map boundary. Other dynamic values and tied starts are unqualified.
#[derive(Debug, Serialize)]
pub struct ListingRow {
    pub id: String,
    pub profile: String,
    pub model_path: String,
    pub pid: i32,
    pub port: i32,
    pub log_path: String,
    pub started_at: String,
    pub profile_version: Option<i32>,
    pub gpus_json: Option<String>,
    pub state: String,
    pub profile_json: Option<String>,
    pub share_key: Option<String>,
    pub share_role: Option<String>,
    pub vram_json: Option<String>,
    pub vram_measured_at: Option<String>,
    pub stopped_at: Option<String>,
    pub since_s: Option<i64>,
    pub uptime_s: Option<i64>,
}

pub fn select_listing_rows(db: &rusqlite::Connection) -> rusqlite::Result<Vec<ListingRow>> {
    let mut statement = db.prepare(
        "select id, profile, model_path, pid, port, log_path, started_at, profile_version, gpus_json, state, profile_json, share_key, share_role, \
         vram_json, vram_measured_at, stopped_at, \
         (strftime('%s','now') - strftime('%s', coalesce(stopped_at, started_at))) as since_s, \
         (strftime('%s','now') - strftime('%s', started_at)) as uptime_s \
         from services where state in ('running', 'failed', 'stopped') order by started_at desc",
    )?;
    statement
        .query_map([], |row| {
            Ok(ListingRow {
                id: row.get(0)?,
                profile: row.get(1)?,
                model_path: row.get(2)?,
                pid: row.get(3)?,
                port: row.get(4)?,
                log_path: row.get(5)?,
                started_at: row.get(6)?,
                profile_version: row.get(7)?,
                gpus_json: row.get(8)?,
                state: row.get(9)?,
                profile_json: row.get(10)?,
                share_key: row.get(11)?,
                share_role: row.get(12)?,
                vram_json: row.get(13)?,
                vram_measured_at: row.get(14)?,
                stopped_at: row.get(15)?,
                since_s: row.get(16)?,
                uptime_s: row.get(17)?,
            })
        })?
        .collect()
}

/// Supplied listing shared values: the server/member object shapes from
/// shared_view, with NUL-free strings, i32 numeric fields, boolean flags,
/// nullable optional scalars and ordered arrays of typed names/ports/paths.
/// Missing scalar metadata is represented as JSON null. Arbitrary dynamic
/// objects, nonboolean server_alive and discovery of these values are outside
/// this boundary.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase", deny_unknown_fields)]
pub enum SharedView {
    Server {
        group: Option<String>,
        key: Option<String>,
        adapters: Vec<String>,
        slots: Option<i32>,
        ctx_per_slot: Option<i32>,
        context: Option<i32>,
        cache_ram_off: Option<bool>,
        members: Vec<SharedMemberName>,
        slots_in_use: i32,
        ctx_per_slot_in_use: i32,
    },
    Member {
        group: Option<String>,
        key: Option<String>,
        server_id: Option<String>,
        server_port: Option<i32>,
        server_alive: bool,
        adapters: Vec<String>,
        alias: Option<String>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedMemberName {
    pub profile: String,
    pub port: i32,
}

/// Supplied successful effects, invoked in source order.
pub trait ListingEffects {
    fn get_pid(&mut self) -> i32;
    fn stopped_row_lingering(&mut self, row: &ListingRow) -> bool;
    fn process_alive(&mut self, pid: i32) -> bool;
    fn row_profile_fp(&mut self, profile_json: Option<&str>) -> String;
    /// Existing null-only callers can retain their callback unchanged.
    fn shared_view_null(&mut self, _db: &rusqlite::Connection, _row: &ListingRow) {}

    fn shared_view(&mut self, db: &rusqlite::Connection, row: &ListingRow) -> Option<SharedView> {
        self.shared_view_null(db, row);
        None
    }
}

#[derive(Debug)]
pub enum ListingError {
    Sql(rusqlite::Error),
    Gpus { id: String },
    Binary { id: String, error: NonStringBinary },
    Vram { id: String, error: VramReadError },
}

/// Errors from the additive typed-server listing entry point.
#[derive(Debug)]
pub enum ListingCompositionError<E> {
    Listing(ListingError),
    Server {
        id: String,
        error: ServerAggregationError<E>,
    },
}

impl<E> From<ListingError> for ListingCompositionError<E> {
    fn from(error: ListingError) -> Self {
        Self::Listing(error)
    }
}

/// Errors from the combined typed listing entry point. Retain independent
/// supplied server parse and member discovery error types.
#[derive(Debug)]
pub enum ListingDiscoveryError<S, M> {
    Composition(ListingCompositionError<S>),
    Member {
        id: String,
        error: MemberDiscoveryError<M>,
    },
}

impl<S, M> From<ListingError> for ListingDiscoveryError<S, M> {
    fn from(error: ListingError) -> Self {
        Self::Composition(error.into())
    }
}

/// Errors from the fixture-only listing with fallible stopped-row selection.
#[derive(Debug)]
pub enum ListingLingeringError<S, M> {
    Discovery(ListingDiscoveryError<S, M>),
    Age {
        id: String,
        error: std::num::TryFromIntError,
    },
    Binary {
        id: String,
        error: NonStringBinary,
    },
}

impl<S, M> From<ListingError> for ListingLingeringError<S, M> {
    fn from(error: ListingError) -> Self {
        Self::Discovery(error.into())
    }
}

/// Errors from listing with the supplied fallible row fingerprint callback.
#[derive(Debug)]
pub enum ListingFingerprintError<S, M, F> {
    Lingering(ListingLingeringError<S, M>),
    Fingerprint { id: String, error: F },
}

impl<S, M, F> From<ListingError> for ListingFingerprintError<S, M, F> {
    fn from(error: ListingError) -> Self {
        Self::Lingering(error.into())
    }
}

fn gpu_pins(raw: Option<&str>) -> Option<Vec<i32>> {
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
        return Some(Vec::new());
    };
    let pins = serde_json::from_str::<Option<Vec<i32>>>(raw)
        .ok()?
        .unwrap_or_default();
    pins.iter().all(|index| *index >= 0).then_some(pins)
}

/// Execute selection then list projection with supplied non-DB effects.
/// A failed row terminates the call with an error and no returned partial list.
pub fn list_services(
    db: &rusqlite::Connection,
    effects: &mut impl ListingEffects,
) -> Result<Vec<Value>, ListingError> {
    list_services_using(
        db,
        effects,
        supplied_lingering,
        supplied_fingerprint,
        |db, row, effects| Ok(effects.shared_view(db, row)),
    )
}

/// Compose the qualified typed server aggregation at the existing lazy shared
/// projection point. Non-server rows continue through the supplied view
/// callback (null-role rows must supply None for source equivalence).
/// The supplied parse effect is reached only for included server rows and
/// their running members. The listing and aggregation fixture bounds apply.
pub fn list_services_with_intents<S: ListingEffects, E>(
    db: &rusqlite::Connection,
    effects: &mut S,
    mut parse: impl FnMut(
        &mut S,
        Option<&str>,
    ) -> Result<Option<ServerProfile<Option<MemberIntent>>>, E>,
) -> Result<Vec<Value>, ListingCompositionError<E>> {
    list_services_using(
        db,
        effects,
        supplied_lingering,
        supplied_fingerprint,
        |db, row, effects| {
            if row.share_role.as_deref() == Some("server") {
                listing_server(db, row, effects, &mut parse).map(Some)
            } else {
                Ok(effects.shared_view(db, row))
            }
        },
    )
}

/// Compose both qualified shared branches at the lazy shared projection
/// point. Null-role rows return no shared view without invoking discovery
/// effects. Listing, server aggregation and member discovery fixture bounds
/// all apply. Both existing supplied-view listing interfaces are retained.
pub fn list_services_with_discovery<S: ListingEffects + MemberDiscoveryEffects, E>(
    db: &rusqlite::Connection,
    effects: &mut S,
    mut parse: impl FnMut(
        &mut S,
        Option<&str>,
    ) -> Result<Option<ServerProfile<Option<MemberIntent>>>, E>,
) -> Result<Vec<Value>, ListingDiscoveryError<E, S::Error>> {
    list_services_using(
        db,
        effects,
        supplied_lingering,
        supplied_fingerprint,
        |db, row, effects| listing_discovery(db, row, effects, &mut parse),
    )
}

/// Compose the qualified fallible lookup at stopped-row selection, alongside
/// typed shared discovery. Elapsed seconds for non-member stopped rows must
/// be null or fit i32. Outside that boundary the conversion is refused.
/// Liveness, health, fingerprints and profile parsing remain supplied.
/// Implementations supply consistent get_pid and process_alive dependencies
/// across the listing, lingering and discovery traits.
pub fn list_services_with_binary_lingering<
    S: ListingEffects + BinaryLingeringInputs + MemberDiscoveryEffects,
    E,
>(
    db: &rusqlite::Connection,
    effects: &mut S,
    mut parse: impl FnMut(
        &mut S,
        Option<&str>,
    ) -> Result<Option<ServerProfile<Option<MemberIntent>>>, E>,
) -> Result<Vec<Value>, ListingLingeringError<E, S::Error>> {
    list_services_using(
        db,
        effects,
        listing_lingering,
        supplied_fingerprint,
        |db, row, effects| {
            listing_discovery(db, row, effects, &mut parse)
                .map_err(ListingLingeringError::Discovery)
        },
    )
}

/// Fixture-only fallible row fingerprint composition alongside qualified
/// stopped-row selection and typed shared discovery. The callback receives
/// the selected row (including nullable stored profile text) after GPU pins,
/// projection binary and liveness, before VRAM and shared discovery. A refusal
/// retains the original error and row ID and returns no partial listing.
pub fn list_services_with_fingerprint<
    S: ListingEffects + BinaryLingeringInputs + MemberDiscoveryEffects,
    E,
    F,
>(
    db: &rusqlite::Connection,
    effects: &mut S,
    mut parse: impl FnMut(
        &mut S,
        Option<&str>,
    ) -> Result<Option<ServerProfile<Option<MemberIntent>>>, E>,
    mut fingerprint: impl FnMut(&mut S, &ListingRow) -> Result<String, F>,
) -> Result<Vec<Value>, ListingFingerprintError<E, S::Error, F>> {
    list_services_using(
        db,
        effects,
        |row, effects| listing_lingering(row, effects).map_err(ListingFingerprintError::Lingering),
        |row, effects| {
            fingerprint(effects, row).map_err(|error| ListingFingerprintError::Fingerprint {
                id: row.id.clone(),
                error,
            })
        },
        |db, row, effects| {
            listing_discovery(db, row, effects, &mut parse)
                .map_err(ListingLingeringError::Discovery)
                .map_err(ListingFingerprintError::Lingering)
        },
    )
}

fn listing_lingering<S: BinaryLingeringInputs + MemberDiscoveryEffects, E>(
    row: &ListingRow,
    effects: &mut S,
) -> Result<bool, ListingLingeringError<E, S::Error>> {
    let share_role = row.share_role.as_deref();
    // The member guard precedes the source age conversion.
    let since_s = if share_role == Some("member") {
        None
    } else {
        row.since_s
            .map(i32::try_from)
            .transpose()
            .map_err(|error| ListingLingeringError::Age {
                id: row.id.clone(),
                error,
            })?
    };
    stopped_row_binary_lingering(
        &StoppedRow {
            share_role,
            since_s,
            pid: row.pid,
            profile_json: row.profile_json.as_deref(),
        },
        effects,
    )
    .map_err(|error| ListingLingeringError::Binary {
        id: row.id.clone(),
        error,
    })
}

fn supplied_fingerprint<S: ListingEffects, E>(
    row: &ListingRow,
    effects: &mut S,
) -> Result<String, E> {
    Ok(effects.row_profile_fp(row.profile_json.as_deref()))
}

fn supplied_lingering<S: ListingEffects, E>(row: &ListingRow, effects: &mut S) -> Result<bool, E> {
    Ok(effects.stopped_row_lingering(row))
}

fn listing_discovery<S: ListingEffects + MemberDiscoveryEffects, E>(
    db: &rusqlite::Connection,
    row: &ListingRow,
    effects: &mut S,
    parse: &mut impl FnMut(
        &mut S,
        Option<&str>,
    ) -> Result<Option<ServerProfile<Option<MemberIntent>>>, E>,
) -> Result<Option<SharedView>, ListingDiscoveryError<E, S::Error>> {
    if row.share_role.as_deref() == Some("server") {
        listing_server(db, row, effects, parse)
            .map(Some)
            .map_err(ListingDiscoveryError::Composition)
    } else {
        discover_shared_member(
            db,
            row.share_role.as_deref(),
            row.share_key.as_deref(),
            row.profile_json.as_deref(),
            effects,
        )
        .map_err(|error| ListingDiscoveryError::Member {
            id: row.id.clone(),
            error,
        })
    }
}

fn listing_server<S, E>(
    db: &rusqlite::Connection,
    row: &ListingRow,
    effects: &mut S,
    parse: &mut impl FnMut(
        &mut S,
        Option<&str>,
    ) -> Result<Option<ServerProfile<Option<MemberIntent>>>, E>,
) -> Result<SharedView, ListingCompositionError<E>> {
    aggregate_shared_server_with_intents(
        db,
        row.share_key.as_deref(),
        row.profile_json.as_deref(),
        |raw| parse(effects, raw),
    )
    .map_err(|error| ListingCompositionError::Server {
        id: row.id.clone(),
        error,
    })
}

fn list_services_using<S: ListingEffects, E: From<ListingError>>(
    db: &rusqlite::Connection,
    effects: &mut S,
    mut lingering: impl FnMut(&ListingRow, &mut S) -> Result<bool, E>,
    mut fingerprint: impl FnMut(&ListingRow, &mut S) -> Result<String, E>,
    mut shared_view: impl FnMut(
        &rusqlite::Connection,
        &ListingRow,
        &mut S,
    ) -> Result<Option<SharedView>, E>,
) -> Result<Vec<Value>, E> {
    let rows = select_listing_rows(db).map_err(ListingError::Sql)?;
    let me = effects.get_pid();
    let mut out = Vec::new();
    for row in rows {
        let stopping = row.state == "stopped";
        if stopping && !lingering(&row, effects)? {
            continue;
        }
        let gpus = gpu_pins(row.gpus_json.as_deref())
            .ok_or_else(|| ListingError::Gpus { id: row.id.clone() })?;
        let binary =
            row_binary(row.profile_json.as_deref()).map_err(|error| ListingError::Binary {
                id: row.id.clone(),
                error,
            })?;
        let alive = !stopping && effects.process_alive(row.pid);
        let fp = fingerprint(&row, effects)?;
        let vram = read_vram(row.vram_json.as_deref(), row.vram_measured_at.as_deref()).map_err(
            |error| ListingError::Vram {
                id: row.id.clone(),
                error,
            },
        )?;
        let mut entry = json!({
            "id": row.id, "profile": row.profile, "model_path": row.model_path,
            "pid": row.pid, "port": row.port, "log_path": row.log_path,
            "started_at": row.started_at, "profile_version": row.profile_version,
            "device": if gpus.is_empty() { "cpu" } else { "gpu" }, "gpus": gpus,
            "state": if stopping { "stopping" } else { &row.state },
            "binary": binary, "alive": alive, "uptime_s": row.uptime_s,
            "profile_fp": fp, "vram_mb": vram.vram_mb,
            "vram_total_mb": vram.vram_total_mb, "vram_measured_at": vram.vram_measured_at,
        });
        if stopping {
            entry["stopped_at"] = json!(row.stopped_at);
        }
        if let Some(shared) = shared_view(db, &row, effects)? {
            if let SharedView::Member { server_alive, .. } = &shared {
                entry["alive"] = json!(row.pid == me && *server_alive);
            }
            entry["shared"] = json!(shared);
        }
        out.push(entry);
    }
    Ok(out)
}
