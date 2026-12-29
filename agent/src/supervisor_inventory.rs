//! Live inventory on the supervisor: v0.9.7 `services.hml` `managed_pids`,
//! `measure_services` (with its row writes) and `kill_unmanaged`. The host
//! probes themselves run without the supervisor (`src/live.rs`).

use super::{Supervisor, process};
use crate::orphans;
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use witchgrid_agent::inventory::{
    binary_compose::{
        BinaryLingeringCandidate, MemberEffectsCandidate, compose_ordered_inventory_with_members,
        select_member_rows,
    },
    binary_lingering::BinaryLingeringInputs,
    compute_apps::ComputeApp,
    gpu_residual::GpuMemory,
    linux::{NativeRoots, group_member_pids, read_proc_table},
    main_sql::select_main_rows,
    measured_compose::{SelectedMeasurementGpu, SelectedMeasurementService},
    row_binary::row_binary,
    row_projection::MeasurementMetadata,
    service_pids::service_pid_set,
    unmanaged::hemlock_i32,
    vram_storage::write_vram,
};

const MANAGED: &str = "that pid is a managed witchgrid service \u{2014} use stop";

/// v0.9.7 `stopped_row_lingering`'s process predicates on the native procfs.
struct Lingering<'a> {
    proc_root: &'a Path,
}

impl BinaryLingeringInputs for Lingering<'_> {
    fn get_pid(&mut self) -> i32 {
        std::process::id() as i32
    }

    fn observe_row_binary(&mut self, _: Option<&str>) {}

    // `signal_group(pid, 0)`: kill(-pid, 0) succeeds.
    fn group_alive(&mut self, pid: i32) -> bool {
        // SAFETY: signal 0 only checks for existence and permission.
        pid > 1 && unsafe { libc::kill(-pid, 0) } == 0
    }

    fn process_alive(&mut self, pid: i32) -> bool {
        orphans::process_alive(self.proc_root, pid)
    }

    // `service_healthy`: sd/llama must still run that binary; others need a live PID.
    fn service_healthy(&mut self, pid: i32, binary: &str) -> bool {
        orphans::process_alive(self.proc_root, pid)
            && match binary {
                "sd-server" | "llama-server" => {
                    orphans::runs_binary_name(self.proc_root, pid, binary)
                }
                _ => true,
            }
    }
}

fn fingerprint(profile_json: Option<&str>) -> String {
    // `row_profile_fp`: "" for a missing or unparseable profile.
    profile_json
        .and_then(|profile| crate::profile::fingerprint(profile).ok())
        .unwrap_or_default()
}

/// The empty measurement `measure_vram` reports when measuring throws.
pub fn failed_measurement() -> Value {
    json!({ "services": [], "gpus": [], "other": [] })
}

impl Supervisor {
    pub fn native_roots(&self) -> &NativeRoots {
        &self.roots
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn set_native_roots(&mut self, roots: NativeRoots) {
        self.roots = roots;
    }

    /// The live scan directories (`live:scan_dirs` in v0.9.7) and canonical dir.
    pub fn disk_dirs(&self) -> (String, Vec<String>) {
        (
            self.catalog.canonical().to_owned(),
            self.catalog.extra_dirs().to_vec(),
        )
    }

    /// v0.9.7 `managed_pids` (`collect_known_pids`): the PID of every row in
    /// any state, plus the other members of each running `local` row's
    /// process group.
    pub fn known_pids(&self) -> rusqlite::Result<Vec<i32>> {
        let mut statement = self
            .db
            .0
            .prepare("select pid, state, profile_json from services")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut table = None;
        let mut out = Vec::new();
        for (pid, state, profile) in rows {
            let Ok(pid) = i32::try_from(pid) else {
                continue;
            };
            out.push(pid);
            if state == "running"
                && matches!(
                    row_binary(profile.as_deref()).as_deref(),
                    Ok("local" | "sabrewing")
                )
            {
                let table = table.get_or_insert_with(|| read_proc_table(self.roots.proc_root()));
                out.extend(
                    group_member_pids(table, pid)
                        .into_iter()
                        .filter(|&member| member != pid),
                );
            }
        }
        Ok(out)
    }

    /// v0.9.7 `measure_vram(db, gpus)`: `measure_services` over the probed
    /// GPUs and compute apps, persisting each measured row's `vram_json` and
    /// `vram_measured_at`. Any failure reports the empty measurement.
    pub fn measure(&self, gpus: &[Value], apps: &Result<Vec<ComputeApp>, String>) -> Value {
        let result = apps
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|apps| self.measure_services(gpus, apps));
        result.unwrap_or_else(|error| {
            eprintln!("[vram] measure failed: {error}");
            failed_measurement()
        })
    }

    fn measure_services(&self, gpus: &[Value], apps: &[ComputeApp]) -> Result<Value, String> {
        let db = &self.db.0;
        let text = |error: rusqlite::Error| error.to_string();
        let now: String = db
            .query_row("select datetime('now')", [], |row| row.get(0))
            .map_err(text)?;
        let table = read_proc_table(self.roots.proc_root());
        let rows = select_main_rows(db).map_err(text)?;
        let gpus = gpus
            .iter()
            .map(|gpu| {
                Ok(SelectedMeasurementGpu {
                    memory: serde_json::from_value::<GpuMemory>(gpu.clone())
                        .map_err(|error| format!("gpu row: {error}"))?,
                    name: gpu["name"].as_str(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let proc_root = self.roots.proc_root();
        let mut candidates = Vec::new();
        for row in &rows {
            // Rust rows always have a TEXT id and i32 pid/port.
            let (Some(id), Ok(pid), Ok(port)) = (
                row.id.as_deref(),
                i32::try_from(row.pid),
                i32::try_from(row.port),
            ) else {
                eprintln!("[vram] skipping a services row with an unsupported id/pid/port");
                continue;
            };
            candidates.push(MemberEffectsCandidate {
                candidate: BinaryLingeringCandidate {
                    service: SelectedMeasurementService {
                        row: MeasurementMetadata {
                            id,
                            profile: &row.profile,
                            port,
                            pid,
                            state: &row.state,
                            gpus_json: row.gpus_json.as_deref(),
                            uptime_s: row.uptime_s,
                            profile_fp: "",
                        },
                        share_role: row.share_role.as_deref(),
                        members: &[],
                    },
                    since_s: row
                        .since_s
                        .map(|since| i32::try_from(since).unwrap_or(i32::MAX)),
                    profile_json: row.profile_json.as_deref(),
                    inputs: Lingering { proc_root },
                },
                share_key: row.share_key.as_deref(),
            });
        }
        compose_ordered_inventory_with_members(
            &now,
            &mut candidates,
            apps,
            Some(gpus),
            std::process::id() as i32,
            &table,
            (
                |_, per: &str, at: &str, id: &str| write_vram(db, per, at, id).map_err(text),
                |_, _: &MeasurementMetadata<'_>, profile: Option<&str>| Ok(fingerprint(profile)),
                |_, share_key: Option<&str>| select_member_rows(db, share_key).map_err(text),
                |_, _, member: &witchgrid_agent::inventory::binary_compose::MemberQueryRow| {
                    Ok(fingerprint(member.profile_json.as_deref()))
                },
            ),
        )
        .map_err(|error| format!("{error:?}"))
    }

    /// Every PID that belongs to a service this agent manages: the
    /// v0.9.7 known-PID set plus each running row's process group and
    /// descendants (the measurement attribution set).
    fn managed_pid_set(&self) -> rusqlite::Result<HashSet<i32>> {
        let mut managed: HashSet<i32> = self.known_pids()?.into_iter().collect();
        let table = read_proc_table(self.roots.proc_root());
        for pid in self.db.running_pids()? {
            if pid > 1 && u32::try_from(pid).ok() != Some(std::process::id()) {
                managed.extend(
                    service_pid_set(pid, &table)
                        .iter()
                        .filter_map(|member| member.parse::<i32>().ok()),
                );
            }
        }
        Ok(managed)
    }

    /// `POST /unmanaged/kill { pid }` with v0.9.7's statuses and bodies.
    /// Rust is stricter about what it signals (PARITY "Observed mismatches"):
    /// any PID it would attribute to a managed service is refused with the
    /// release's 409, a process of another user is refused with 403, and the
    /// signal goes through a pidfd so a recycled PID is never hit.
    pub fn kill_unmanaged(&self, body: &[u8]) -> (StatusCode, Value) {
        let internal = || {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "internal" }),
            )
        };
        let bad = |message: &str| (StatusCode::BAD_REQUEST, json!({ "error": message }));
        let Ok(payload) = serde_json::from_slice::<Value>(body) else {
            return internal();
        };
        let pid = match &payload {
            Value::Null => &Value::Null,
            Value::Object(map) => map.get("pid").unwrap_or(&Value::Null),
            _ => return internal(),
        };
        if pid.is_null() {
            return bad("pid required");
        }
        let Some(pid) = hemlock_pid(pid) else {
            return internal();
        };
        if pid < 2 {
            return bad("pid must be >= 2 (group/broadcast kills refused)");
        }
        if u32::try_from(pid).ok() == Some(std::process::id()) {
            return bad("refusing to kill the agent itself");
        }
        match self.managed_pid_set() {
            Ok(managed) if managed.contains(&pid) => {
                return (StatusCode::CONFLICT, json!({ "error": MANAGED }));
            }
            Ok(_) => {}
            Err(_) => return internal(),
        }
        match process::terminate_unmanaged(pid) {
            Ok(process::UnmanagedTerm::Signaled | process::UnmanagedTerm::Gone) => {
                (StatusCode::OK, json!({ "ok": true }))
            }
            Ok(process::UnmanagedTerm::OtherUser) => (
                StatusCode::FORBIDDEN,
                json!({ "error": "refusing to signal another user's process" }),
            ),
            Err(error) => (
                StatusCode::BAD_GATEWAY,
                json!({ "error": format!("kill failed: {error}") }),
            ),
        }
    }
}

/// Hemlock's `i32(payload.pid)`: integers in range, truncated floats,
/// booleans as 1/0, and base-zero numeric strings. None where it throws.
fn hemlock_pid(value: &Value) -> Option<i32> {
    match value {
        Value::Bool(flag) => Some(i32::from(*flag)),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                i32::try_from(int).ok()
            } else if number.is_u64() {
                None
            } else {
                let float = number.as_f64()?.trunc();
                (f64::from(i32::MIN)..=f64::from(i32::MAX))
                    .contains(&float)
                    .then_some(float as i32)
            }
        }
        Value::String(text) => hemlock_i32(text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_conversion_matches_the_release_coercions() {
        for (value, pid) in [
            (json!(12), Some(12)),
            (json!(true), Some(1)),
            (json!(false), Some(0)),
            (json!(3.7), Some(3)),
            (json!(-2.5), Some(-2)),
            (json!("12"), Some(12)),
            (json!("  2147483632"), Some(2147483632)),
            (json!("0x7FFFFFF0"), Some(0x7FFFFFF0)),
            (json!("2147483632.9"), Some(2147483632)),
            (json!(2147483647), Some(i32::MAX)),
            (json!(2147483648_i64), None),
            (json!(6442450928_i64), None),
            (json!(u64::MAX), None),
            (json!(1e300), None),
            (json!(""), None),
            (json!("2147483632abc"), None),
            (json!("9999999999"), None),
            (json!({}), None),
            (json!([]), None),
        ] {
            assert_eq!(hemlock_pid(&value), pid, "{value}");
        }
    }
}
