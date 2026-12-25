//! Private-fixture member/null branches of v0.9.7 shared_view.

use rusqlite::{Connection, OptionalExtension};

use super::listing_storage::SharedView;

/// Supplied parsed profile with typed share-group metadata and the caller's
/// parsed data for adapter and alias effects. None represents parse_or_null.
pub struct MemberProfile<P> {
    pub share_group: Option<String>,
    pub parsed: P,
}

/// Supplied effects only. The iterator models ordered path access, including
/// a refusal after earlier successful paths. Both acquisition and iteration
/// failures are caught by shared_view. Alias and liveness failures escape.
pub trait MemberDiscoveryEffects {
    type Profile;
    type Error;

    fn parse_or_null(&mut self, raw: Option<&str>) -> Option<MemberProfile<Self::Profile>>;
    fn profile_adapters(
        &mut self,
        profile: Option<&MemberProfile<Self::Profile>>,
    ) -> Result<impl Iterator<Item = Result<String, Self::Error>>, Self::Error>;
    fn process_alive(&mut self, pid: i32) -> Result<bool, Self::Error>;
    fn profile_alias(
        &mut self,
        profile: Option<&MemberProfile<Self::Profile>>,
    ) -> Result<Option<String>, Self::Error>;
}

#[derive(Debug)]
pub enum MemberDiscoveryError<E> {
    ServerRole,
    Sql(rusqlite::Error),
    Liveness(E),
    Alias(E),
}

/// Qualified fixture boundary: NUL-free TEXT/NULL share role/key/profile,
/// typed supplied group/alias/path strings, boolean liveness, non-null TEXT
/// server ID, i32 PID/port and distinct TEXT started_at values. Tied starts,
/// arbitrary dynamic values, native effects and server aggregation are outside
/// this boundary. The existing listing API retains its supplied-view contract.
pub fn discover_shared_member<E: MemberDiscoveryEffects>(
    db: &Connection,
    share_role: Option<&str>,
    share_key: Option<&str>,
    profile_json: Option<&str>,
    effects: &mut E,
) -> Result<Option<SharedView>, MemberDiscoveryError<E::Error>> {
    match share_role {
        None => return Ok(None),
        Some("server") => return Err(MemberDiscoveryError::ServerRole),
        Some(_) => {}
    }
    let profile = effects.parse_or_null(profile_json);
    let server = db
        .query_row(
            "select id, pid, port, state from services where share_key = ? and share_role = 'server' \
             and state in ('running', 'failed') order by started_at desc limit 1",
            [share_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i32>(1)?,
                    row.get::<_, i32>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .map_err(MemberDiscoveryError::Sql)?;
    let mut adapters = Vec::new();
    if let Ok(paths) = effects.profile_adapters(profile.as_ref()) {
        for path in paths {
            match path {
                Ok(path) => adapters.push(path),
                Err(_) => break,
            }
        }
    }
    let (server_id, server_port, server_alive) = match server {
        Some((id, pid, port, state)) => {
            let alive = state == "running"
                && effects
                    .process_alive(pid)
                    .map_err(MemberDiscoveryError::Liveness)?;
            (Some(id), Some(port), alive)
        }
        None => (None, None, false),
    };
    let alias = effects
        .profile_alias(profile.as_ref())
        .map_err(MemberDiscoveryError::Alias)?;
    Ok(Some(SharedView::Member {
        group: profile.and_then(|profile| profile.share_group),
        key: share_key.map(str::to_owned),
        server_id,
        server_port,
        server_alive,
        adapters,
        alias,
    }))
}
