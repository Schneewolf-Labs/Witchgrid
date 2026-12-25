//! Pure inventory membership from v0.9.7 services.hml::service_pid_set.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;

/// The two fields retained by the source process table.
#[derive(Debug, Deserialize)]
pub struct ProcessTableEntry {
    pub ppid: i32,
    pub pgrp: i32,
}

/// Include the supplied PID, its group members and descendants of every member.
/// Table keys are literal strings; only the PID and parent fields are converted
/// to decimal strings. This snapshot is for inventory attribution only and
/// provides no process identity or authority to signal.
pub fn service_pid_set(pid: i32, table: &HashMap<String, ProcessTableEntry>) -> HashSet<String> {
    let root = pid.to_string();
    let mut pending = vec![root.as_str()];
    let mut children: HashMap<String, Vec<&str>> = HashMap::new();
    for (key, entry) in table {
        if entry.pgrp == pid {
            pending.push(key);
        }
        children
            .entry(entry.ppid.to_string())
            .or_default()
            .push(key);
    }

    let mut members = HashSet::new();
    while let Some(key) = pending.pop() {
        if members.insert(key.to_owned())
            && let Some(kids) = children.get(key)
        {
            pending.extend(kids);
        }
    }
    members
}
