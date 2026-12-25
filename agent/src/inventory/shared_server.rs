//! Private-fixture server branch of v0.9.7 shared_view.

use rusqlite::Connection;

use super::listing_storage::{SharedMemberName, SharedView};
use super::member_capacity::{MemberIntent, member_ctx_per_slot, member_slots};

/// Typed __shared_server metadata supplied by the parse effect.
/// Missing/null metadata and adapters use the source defaults.
#[derive(Default)]
pub struct ServerMetadata {
    pub group: Option<String>,
    pub adapters: Vec<String>,
    pub slots: Option<i32>,
    pub ctx_per_slot: Option<i32>,
    pub context: Option<i32>,
    pub cache_ram_off: Option<bool>,
}

pub struct ServerProfile<P> {
    pub metadata: Option<ServerMetadata>,
    pub parsed: P,
}

/// Supplied effects only. A null or malformed profile normally parses to None.
/// A supplied parse refusal escapes; slot and context refusals are swallowed.
pub trait ServerAggregationEffects {
    type Profile;
    type Error;

    fn parse_or_null(
        &mut self,
        raw: Option<&str>,
    ) -> Result<Option<ServerProfile<Self::Profile>>, Self::Error>;
    fn member_slots(&mut self, profile: Option<&Self::Profile>) -> Result<i32, Self::Error>;
    fn member_ctx_per_slot(&mut self, profile: Option<&Self::Profile>) -> Result<i32, Self::Error>;
}

#[derive(Debug)]
pub enum ServerAggregationError<E> {
    Parse(E),
    MembersQuery(rusqlite::Error),
    ProfilesQuery(rusqlite::Error),
}

/// Server-role only. Qualified for private read-only SQLite with NUL-free
/// TEXT/NULL key and profile_json, non-null TEXT profile, i32 port, distinct
/// TEXT starts, typed nullable metadata and signed i32 supplied effects.
/// The second SELECT deliberately has no ORDER BY; effects follow its
/// SQLite result order. Ties, arbitrary dynamic values, concurrent mutation,
/// native effects and integration with listing/HTTP are outside this boundary.
pub fn aggregate_shared_server<E: ServerAggregationEffects>(
    db: &Connection,
    share_key: Option<&str>,
    profile_json: Option<&str>,
    effects: &mut E,
) -> Result<SharedView, ServerAggregationError<E::Error>> {
    aggregate_shared_server_using(
        db,
        share_key,
        profile_json,
        effects,
        E::parse_or_null,
        |effects, profile| effects.member_slots(profile).ok(),
        |effects, profile| effects.member_ctx_per_slot(profile).ok(),
    )
}

/// Same private read-only fixture boundary, with a supplied lazy parse effect
/// returning typed nullable intent. Capacity is computed by the qualified pure
/// helpers; parse refusals still escape and capacity refusals are swallowed.
pub fn aggregate_shared_server_with_intents<E>(
    db: &Connection,
    share_key: Option<&str>,
    profile_json: Option<&str>,
    mut parse: impl FnMut(Option<&str>) -> Result<Option<ServerProfile<Option<MemberIntent>>>, E>,
) -> Result<SharedView, ServerAggregationError<E>> {
    aggregate_shared_server_using(
        db,
        share_key,
        profile_json,
        &mut parse,
        |parse, raw| parse(raw),
        |_, profile| member_slots(profile.and_then(Option::as_ref)).ok(),
        |_, profile| member_ctx_per_slot(profile.and_then(Option::as_ref)).ok(),
    )
}

fn aggregate_shared_server_using<S, P, E>(
    db: &Connection,
    share_key: Option<&str>,
    profile_json: Option<&str>,
    effects: &mut S,
    mut parse: impl FnMut(&mut S, Option<&str>) -> Result<Option<ServerProfile<P>>, E>,
    mut slots: impl FnMut(&mut S, Option<&P>) -> Option<i32>,
    mut context: impl FnMut(&mut S, Option<&P>) -> Option<i32>,
) -> Result<SharedView, ServerAggregationError<E>> {
    let metadata = parse(effects, profile_json)
        .map_err(ServerAggregationError::Parse)?
        .and_then(|profile| profile.metadata)
        .unwrap_or_default();

    let mut members_query = db
        .prepare(
            "select profile, port from services where share_key = ? and share_role = 'member' \
             and state = 'running' order by started_at asc",
        )
        .map_err(ServerAggregationError::MembersQuery)?;
    let members = members_query
        .query_map([share_key], |row| {
            Ok(SharedMemberName {
                profile: row.get(0)?,
                port: row.get(1)?,
            })
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(ServerAggregationError::MembersQuery)?;

    let mut profiles_query = db
        .prepare(
            "select profile_json from services where share_key = ? and share_role = 'member' \
             and state = 'running'",
        )
        .map_err(ServerAggregationError::ProfilesQuery)?;
    let profiles = profiles_query
        .query_map([share_key], |row| row.get::<_, Option<String>>(0))
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(ServerAggregationError::ProfilesQuery)?;

    let mut slots_in_use = 0_i32;
    let mut ctx_per_slot_in_use = 0;
    for raw in profiles {
        let profile = parse(effects, raw.as_deref()).map_err(ServerAggregationError::Parse)?;
        let parsed = profile.as_ref().map(|profile| &profile.parsed);

        // Hemlock throws on i32 overflow, before assignment or context lookup.
        let Some(slots) = slots(effects, parsed) else {
            continue;
        };
        let Some(total) = slots_in_use.checked_add(slots) else {
            continue;
        };
        slots_in_use = total;
        // The slot assignment survives a subsequent context refusal.
        if let Some(context) = context(effects, parsed) {
            ctx_per_slot_in_use = ctx_per_slot_in_use.max(context);
        }
    }

    Ok(SharedView::Server {
        group: metadata.group,
        key: share_key.map(str::to_owned),
        adapters: metadata.adapters,
        slots: metadata.slots,
        ctx_per_slot: metadata.ctx_per_slot,
        context: metadata.context,
        cache_ram_off: metadata.cache_ram_off,
        members,
        slots_in_use,
        ctx_per_slot_in_use,
    })
}
