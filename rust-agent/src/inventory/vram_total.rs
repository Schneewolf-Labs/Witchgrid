//! Pure per-service VRAM total from v0.9.7 services.hml:1131–1136.

use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, PartialEq, Eq)]
pub enum VramTotalError {
    InvalidKeyOrder,
    Overflow { key_index: usize },
}

/// Null and empty maps total zero. For a present map, supply its keys once
/// each in Hemlock's `m.keys()` order. For maps built by the accumulation
/// loop, this is first insertion order; updating a value keeps its position.
/// The accumulation helper's BTreeMap alone cannot recover that order.
/// Values are already i32. Check each addition in order and report the first
/// overflowing key's zero-based position, without returning a partial total.
/// Reject a key list that is not a permutation of the map's keys.
pub fn vram_total(
    usage: Option<(&BTreeMap<String, i32>, &[String])>,
) -> Result<i32, VramTotalError> {
    let Some((per, keys)) = usage else {
        return Ok(0);
    };
    if keys.len() != per.len()
        || !keys
            .iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .eq(per.keys())
    {
        return Err(VramTotalError::InvalidKeyOrder);
    }

    let mut total = 0_i32;
    for (key_index, key) in keys.iter().enumerate() {
        total = total
            .checked_add(per[key])
            .ok_or(VramTotalError::Overflow { key_index })?;
    }
    Ok(total)
}
