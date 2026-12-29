//! Boot orphan discovery and history pruning: v0.9.7 `services.hml`
//! `discover_orphan_{llama,sd}_servers`, `prune_service_history` and
//! `stopped_row_lingering`. See `src/orphans.rs` for the procfs predicates.

use super::{ApiError, Managed, Result, Supervisor};
use crate::orphans::{self, STOP_ESCALATE_WINDOW_SECONDS, Target};
use crate::process::{self, Group};
use crate::store::{PruneCandidate, Row, RowKind, Store};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use witchgrid_agent::capabilities::Engine;

const PROC: &str = "/proc";

impl Supervisor {
    /// Epoch seconds for crash-loop accounting.
    pub(super) fn now(&self) -> i64 {
        self.clock.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs() as i64)
        })
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn set_clock(&mut self, epoch: Option<i64>) {
        self.clock = epoch;
    }

    /// v0.9.7 `!service_healthy(pid, "llama-server")` for a running row
    /// with no stored profile: the PID is gone or runs something else.
    pub(super) fn legacy_gone(&self, row: &Row) -> bool {
        let root = Path::new(PROC);
        !(orphans::process_alive(root, row.pid)
            && orphans::runs_binary_name(root, row.pid, "llama-server"))
    }

    /// v0.9.7 `prune_service_history`: delete terminal rows superseded by
    /// a running row of the same profile, or older than the history window,
    /// except a stopped row whose process is still there. Returns the count.
    pub(super) fn prune_history(&mut self) -> Result<u32> {
        let mut pruned = 0;
        for candidate in self.db.prune_candidates()? {
            if candidate.state == "stopped" && self.stopped_lingering(&candidate)? {
                continue;
            }
            self.db.prune(&candidate.id)?;
            pruned += 1;
        }
        Ok(pruned)
    }

    /// v0.9.7 `stopped_row_lingering`, plus Rust's own evidence: a stop in
    /// flight, a group this agent still holds, or a recorded identity whose
    /// exact process (boot ID and start ticks) is still present keeps the
    /// row whatever its age (v0.9.7 drops it after the escalation window).
    fn stopped_lingering(&mut self, row: &PruneCandidate) -> Result<bool> {
        if row.shared.as_deref() == Some("member") {
            return Ok(false);
        }
        if self.stopping.contains(&row.id) {
            return Ok(true);
        }
        if let Some(managed) = self.managed.get_mut(&row.id) {
            match super::observe_group(managed) {
                Ok(super::Observed::Gone) => {
                    self.managed.remove(&row.id);
                }
                _ => return Ok(true),
            }
        }
        if let Some((boot, pid, ticks)) = self.db.identity(&row.id)?
            && boot == self.boot.id
            && Group::capture(pid).is_ok_and(|group| group.ticks == ticks)
        {
            return Ok(true);
        }
        if row
            .since
            .is_some_and(|since| since > STOP_ESCALATE_WINDOW_SECONDS)
        {
            return Ok(false);
        }
        let pid = row.pid;
        if pid <= 1 || i64::from(pid) == i64::from(std::process::id()) {
            return Ok(false);
        }
        let binary = row
            .profile
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|profile| profile["binary"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "llama-server".to_owned());
        if matches!(binary.as_str(), "local" | "sabrewing") {
            return Ok(process::group_has_members(pid).unwrap_or(true));
        }
        let root = Path::new(PROC);
        if !orphans::process_alive(root, pid) {
            return Ok(false);
        }
        Ok(match binary.as_str() {
            "llama-server" | "sd-server" => orphans::runs_binary_name(root, pid, &binary),
            _ => true,
        })
    }

    /// v0.9.7 `discover_orphan_llama_servers` then `..._sd_servers`: re-attach
    /// our engine processes that outlived an agent to their newest dead or
    /// stopped history row on the same port and model. Rust adopts only a
    /// session leader running the resolved engine binary whose UID,
    /// executable, argv, environment, working directory and listener match
    /// the row, and records its identity in the same transaction.
    pub fn discover_orphans(&mut self) -> Result<u32> {
        self.discover_orphans_in(Path::new(PROC))
    }

    fn discover_orphans_in(&mut self, root: &Path) -> Result<u32> {
        let mut adopted = 0;
        let home = self.home.to_string_lossy().into_owned();
        for (engine, port_flag, label) in [
            (Engine::Llama, "--port", ""),
            (Engine::Sd, "--listen-port", "sd "),
        ] {
            let binary = engine.current_binary_path(&home);
            let Some(program) = crate::engine::resolve_program(&binary) else {
                continue;
            };
            let mut known: HashSet<i32> = self.db.running_pids()?.into_iter().collect();
            known.extend(self.db.identity_pids()?);
            known.extend(self.managed.values().map(|managed| managed.group.pid));
            let target = Target {
                binary: &binary,
                program: &program,
                port_flag,
            };
            for orphan in orphans::scan(root, &target, self.boot.uid, &known) {
                let model = orphan.model.as_deref().unwrap_or_default();
                let Some(id) = self.db.orphan_candidate(orphan.port, model)? else {
                    eprintln!(
                        "[orphan] {label}pid {} port={} model={} \u{2014} running but no matching \
                         history row. Kill manually or spawn a fresh service for the same profile.",
                        orphan.pid,
                        orphan.port,
                        orphan.model.as_deref().unwrap_or("?")
                    );
                    continue;
                };
                match self.adopt(&id, orphan.pid, engine) {
                    Ok((profile, version)) => {
                        adopted += 1;
                        // v0.9.7: `" v" + cand.profile_version` (null → "null").
                        eprintln!(
                            "[adopt] {label}pid {} port={} profile={profile} v{} \u{2014} re-attached \
                             to historical row {}\u{2026}",
                            orphan.pid,
                            orphan.port,
                            crate::store::version_text(&version),
                            id.get(..8).unwrap_or(&id)
                        );
                    }
                    Err(error) => {
                        eprintln!(
                            "[orphan] {label}pid {} port={} not adopted into {id}: {error}",
                            orphan.pid, orphan.port
                        );
                    }
                }
            }
        }
        Ok(adopted)
    }

    /// Adopt `pid` into history row `id`; returns the row's profile name and
    /// `profile_version` for the `[adopt]` line.
    fn adopt(&mut self, id: &str, pid: i32, engine: Engine) -> Result<(String, Value)> {
        let mut row = self
            .db
            .row(id)?
            .ok_or_else(|| ApiError::conflict("history row disappeared"))?;
        let (kind, profile) = row
            .supported_profile()
            .ok_or_else(|| ApiError::conflict("unsupported stored profile"))?;
        let binary = profile["binary"].as_str().unwrap_or_default();
        if kind != RowKind::Engine || binary != engine.name() {
            return Err(ApiError::conflict("history row is for another engine"));
        }
        let capture = Group::capture(pid).map_err(ApiError::conflict)?;
        row.pid = pid;
        self.verify_launch(&row, kind, &profile, &capture, false)?;
        let tx = self.db.0.transaction()?;
        let changed = tx.execute(
            "update services set pid = ?, state = 'running' where id = ? and state in ('dead', 'stopped')",
            rusqlite::params![pid, id],
        )?;
        if changed != 1 {
            return Err(ApiError::conflict("history row changed during adoption"));
        }
        tx.execute("delete from rust_local_identity where service_id = ?", [id])?;
        Store::save_identity(&tx, id, &self.boot.id, pid, capture.ticks)?;
        tx.commit()?;
        self.managed.insert(
            id.to_owned(),
            Managed {
                group: capture,
                child: None,
            },
        );
        Ok((row.name, row.version))
    }
}
