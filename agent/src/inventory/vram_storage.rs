//! Private-fixture VRAM storage and the persisted fields of list_services.

use std::{collections::BTreeMap, fmt};

use serde::{
    Deserialize, Serialize,
    de::{MapAccess, Visitor},
};

use super::vram_total::{VramTotalError, vram_total};

/// Execute the unchanged measurement UPDATE. Supply compact JSON from the
/// ordered measurement callback, a SQLite datetime timestamp and a non-null,
/// NUL-free TEXT ID. The caller owns the connection; qualification uses a
/// private file in autocommit mode. Do not total the map before writing it.
pub fn write_vram(
    db: &rusqlite::Connection,
    per: &str,
    measured_at: &str,
    id: &str,
) -> rusqlite::Result<()> {
    db.execute(
        "update services set vram_json = ?, vram_measured_at = ? where id = ?",
        [per, measured_at, id],
    )?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PersistedVram<'a> {
    pub vram_mb: BTreeMap<String, i32>,
    pub vram_total_mb: i32,
    pub vram_measured_at: Option<&'a str>,
}

#[derive(Debug)]
pub enum VramReadError {
    UnsupportedJson(serde_json::Error),
    UnsupportedKey(String),
    DuplicateKey(String),
    Total(VramTotalError),
}

// serde_json::Value sorts object keys with the current features. Preserve
// encounter order for checked addition, including an overflow before cancellation.
struct OrderedMap(Vec<(String, i32)>);

impl<'de> Deserialize<'de> for OrderedMap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor;
        impl<'de> Visitor<'de> for MapVisitor {
            type Value = OrderedMap;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object with signed i32 values")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<OrderedMap, M::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(OrderedMap(entries))
            }
        }
        deserializer.deserialize_map(MapVisitor)
    }
}

/// Project services.hml:1330–1332 from stored TEXT/NULL. Qualify SQL NULL,
/// JSON null and unique canonical nonnegative decimal i32 GPU keys with i32
/// values. Other JSON and dynamic SQLite storage classes are outside this
/// typed boundary. A valid map can still fail the checked total on readback.
pub fn read_vram<'a>(
    raw: Option<&str>,
    measured_at: Option<&'a str>,
) -> Result<PersistedVram<'a>, VramReadError> {
    let mut per = BTreeMap::new();
    let mut keys = Vec::new();
    if let Some(raw) = raw {
        let parsed: Option<OrderedMap> =
            serde_json::from_str(raw).map_err(VramReadError::UnsupportedJson)?;
        if let Some(OrderedMap(entries)) = parsed {
            for (key, value) in entries {
                if !key
                    .parse::<i32>()
                    .is_ok_and(|index| index >= 0 && index.to_string() == key)
                {
                    return Err(VramReadError::UnsupportedKey(key));
                }
                if per.insert(key.clone(), value).is_some() {
                    return Err(VramReadError::DuplicateKey(key));
                }
                keys.push(key);
            }
        }
    }
    let total = vram_total(Some((&per, &keys))).map_err(VramReadError::Total)?;
    Ok(PersistedVram {
        vram_mb: per,
        vram_total_mb: total,
        vram_measured_at: measured_at,
    })
}
