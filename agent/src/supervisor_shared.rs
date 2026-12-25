//! v0.9.7 `services.hml` shared-base LoRA lifecycle: `join_shared`,
//! `restart_shared`, `halt_server`, `ensure_member_proxies`,
//! `stop_member_locked`, `stop_server_locked` and `shared_view`.
//!
//! A sharing profile is served by ONE internal llama-server row per share
//! key (`share_role = 'server'`) with every member's adapters at global
//! scale 0. Each member keeps its own port: a `share_role = 'member'` row
//! whose pid is the agent's own, served by an in-agent proxy
//! (`lora_proxy.rs`). The supervisor mutex serializes every membership
//! change and the watchdog tick (the release's SHARE_LOCK).

use super::*;
use crate::lora_share::{
    Config, compat_signature, concat, config_covers, desired_config, member_ctx_per_slot,
    member_slots, profile_adapters, profile_alias, restart_config, server_config, share_key,
    shared_server_profile, sharing_profile_error,
};
use rusqlite::OptionalExtension;
use std::net::SocketAddr;

const DEFAULT_SHARED_PORT_BASE: u16 = 18700;
const HALT_TERM_GRACE: Duration = Duration::from_secs(1);

fn parse_or_null(text: Option<&str>) -> Value {
    text.and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or(Value::Null)
}

fn agent_pid() -> i64 {
    i64::from(std::process::id())
}

impl Supervisor {
    /// `server_row_by_key`: the newest running server row for a key.
    fn server_by_key(&self, key: &str) -> Result<Option<Row>> {
        let id: Option<String> = self
            .db
            .0
            .query_row(
                "select id from services where share_key = ? and share_role = 'server' \
                 and state = 'running' order by started_at desc limit 1",
                [key],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(None);
        };
        Ok(self.db.rows()?.into_iter().find(|row| row.id == id))
    }

    /// `member_profs`: running members' profiles in join order.
    fn member_profiles(&self, key: &str) -> Result<Vec<Value>> {
        let mut statement = self.db.0.prepare(
            "select profile_json from services where share_key = ? and share_role = 'member' \
             and state = 'running' order by started_at asc, rowid asc",
        )?;
        let rows = statement.query_map([key], |row| row.get::<_, Option<String>>(0))?;
        let mut out = Vec::new();
        for text in rows {
            if let Some(profile) = text?.and_then(|t| serde_json::from_str(&t).ok()) {
                out.push(profile);
            }
        }
        Ok(out)
    }

    /// `pick_internal_port`: loopback ports for shared servers start at
    /// `WITCHGRID_SHARED_PORT_BASE` (default 18700) and walk up 200.
    fn pick_internal_port(&self) -> Result<u16> {
        let base = match std::env::var("WITCHGRID_SHARED_PORT_BASE") {
            Ok(value) if !value.is_empty() => value.trim().parse::<u16>().map_err(|_| {
                ApiError::bad("WITCHGRID_SHARED_PORT_BASE must be a port number (Rust agent)")
            })?,
            _ => DEFAULT_SHARED_PORT_BASE,
        };
        let mut statement = self
            .db
            .0
            .prepare("select port from services where state in ('running', 'failed')")?;
        let used: HashSet<i64> = statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for offset in 0..200u16 {
            let Some(port) = base.checked_add(offset) else {
                break;
            };
            // The release probes with a bind on 0.0.0.0; Rust asks the
            // kernel's socket tables for a listener instead.
            if !used.contains(&i64::from(port))
                && port != self.port
                && !process::port_has_listener(port).map_err(ApiError::internal)?
            {
                return Ok(port);
            }
        }
        Err(ApiError::conflict(format!(
            "share: no free internal port in {base}-{}",
            u32::from(base) + 199
        )))
    }

    /// Launch a shared server from its stored profile text.
    fn spawn_server(
        &mut self,
        group: &str,
        stored: String,
        model: &str,
        port: u16,
        gpus: Vec<u32>,
        tensor_split: Option<String>,
    ) -> Result<Value> {
        let profile: Value = serde_json::from_str(&stored).map_err(ApiError::bad)?;
        let kind = self.engine_kind(&profile, &stored, model.to_owned(), port, tensor_split)?;
        let launch = Launch {
            name: format!("shared:{group}"),
            profile,
            stored_profile: stored,
            kind,
            port,
            gpus,
        };
        self.spawn(launch, None)
    }

    /// `halt_server`: stop a shared server and wait for it (its VRAM must be
    /// free before a replacement loads): SIGTERM, one second, then SIGKILL.
    fn halt_server(&mut self, row: &Row) -> Result<()> {
        if let Some((kind, profile)) = row.supported_profile()
            && kind == RowKind::Engine
        {
            match self.observe(row, kind, &profile)? {
                Observed::Unverified(reason) => {
                    return Err(ApiError::conflict(format!(
                        "refusing to signal an unverified group: {reason}"
                    )));
                }
                Observed::Gone => {}
                Observed::Live | Observed::Lingering => {
                    if let Some(mut managed) = self.managed.remove(&row.id) {
                        let gone = (|| {
                            managed.group.signal(libc::SIGTERM)?;
                            if process::wait_gone(
                                &managed.group,
                                &mut managed.child,
                                HALT_TERM_GRACE,
                            )? {
                                return Ok(true);
                            }
                            managed.group.signal(libc::SIGKILL)?;
                            process::wait_gone(&managed.group, &mut managed.child, KILL_WAIT)
                        })()
                        .unwrap_or_else(|error: io::Error| {
                            eprintln!("[share] halting {}: {error}", row.id);
                            false
                        });
                        if !gone {
                            // Keep the group so listings show it as stopping.
                            self.managed.insert(row.id.clone(), managed);
                        }
                    }
                }
            }
        }
        self.db.stop_intent(&row.id)?;
        if !self.managed.contains_key(&row.id) {
            self.db.forget_identity(&row.id)?;
        }
        Ok(())
    }

    /// `restart_shared`: stop-then-start with a bigger config; on failure
    /// bring the previous config back so the other members keep serving.
    #[allow(clippy::too_many_arguments)]
    fn restart_shared(
        &mut self,
        server: &Row,
        config: &Config,
        base: &Profile,
        group: &str,
        key: &str,
        cache_ram: bool,
        model: &str,
    ) -> Result<()> {
        let gpus = server.placement_gpus().map_err(ApiError::bad)?;
        let split = server.tensor_split.clone();
        eprintln!(
            "[share] restarting {key}: {} adapter(s), {} slot(s) x {} ctx",
            config.adapters.len(),
            config.slots,
            config.ctx_per_slot
        );
        self.halt_server(server)?;
        let started = (|| {
            let stored = shared_server_profile(
                &base.value,
                &base.stored,
                config,
                group,
                key,
                cache_ram,
                model,
            )
            .map_err(ApiError::bad)?;
            let port = self.pick_internal_port()?;
            self.spawn_server(group, stored, model, port, gpus.clone(), split.clone())
        })();
        if let Err(error) = started {
            eprintln!(
                "[share] restart of {key} failed: {error} \u{2014} restoring the previous config"
            );
            let restored = (|| {
                let stored = server.profile.clone().unwrap_or_default();
                let port = self.pick_internal_port()?;
                self.spawn_server(group, stored, model, port, gpus, split)
            })();
            if let Err(again) = restored {
                eprintln!("[share] restoring {key} failed too: {again}");
            }
            return Err(error);
        }
        Ok(())
    }

    /// `join_shared`: start or join the shared server for a sharing
    /// profile and serve the member through a proxy on its own port.
    pub(super) fn join_shared(
        &mut self,
        name: &str,
        profile: Profile,
        model: String,
        port: u16,
        gpus: Vec<u32>,
        tensor_split: Option<String>,
    ) -> Result<Value> {
        let prof = &profile.value;
        if let Some(error) = sharing_profile_error(prof) {
            return Err(ApiError::conflict(format!("share: {error}")));
        }
        let empty = Default::default();
        let flags = engine::capabilities_for(self.catalog.caps(), &prof["binary"], &empty);
        if let Some(items) = prof["extra_flags"].as_array() {
            let extra: Vec<String> = items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            engine::validate_llama_extra_flags(&extra, flags).map_err(ApiError::bad)?;
        }
        if flags.get("lora-scaled").is_none() {
            return Err(ApiError::conflict(
                "share: this llama-server has no --lora-scaled (needed to load adapters at \
                 global scale 0); upgrade llama.cpp on this node",
            ));
        }
        let cache_ram = flags.get("cache-ram").is_some();
        let group = concat(&prof["share_group"]);
        let key = share_key(&group, &model, prof, &gpus).map_err(ApiError::bad)?;
        let signature = compat_signature(prof).map_err(ApiError::bad)?;

        // Same group + base model already served with different server
        // settings is a profile mismatch: refuse with the difference.
        let servers: Vec<(Option<String>, String)> = {
            let mut statement = self.db.0.prepare(
                "select profile_json, model_path from services \
                 where share_role = 'server' and state = 'running'",
            )?;
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        for (text, server_model) in servers {
            let shared = &parse_or_null(text.as_deref())["__shared_server"];
            if shared.is_null() || shared["group"] != group.as_str() || server_model != model {
                continue;
            }
            if !shared["signature"].is_null() && shared["signature"] != signature.as_str() {
                return Err(ApiError::conflict(format!(
                    "share: share_group '{group}' already serves {model} with {}; '{name}' has \
                     {signature} \u{2014} make the settings match or use another share_group",
                    concat(&shared["signature"])
                )));
            }
        }

        let mut server = self.server_by_key(&key)?;
        let mut members = self.member_profiles(&key)?;
        members.push(prof.clone());
        let want = desired_config(&members).map_err(ApiError::bad)?;
        let mut restarted = false;
        if let Some(running) = &server {
            let current = server_config(&parse_or_null(running.profile.as_deref()));
            if config_covers(current.as_ref(), &want) {
                eprintln!("[share] {name} joins {key} (no restart needed)");
            } else {
                let config = restart_config(current.as_ref(), &want);
                self.restart_shared(running, &config, &profile, &group, &key, cache_ram, &model)?;
                restarted = true;
                server = self.server_by_key(&key)?;
            }
        } else {
            let internal = self.pick_internal_port()?;
            let stored = shared_server_profile(
                prof,
                &profile.stored,
                &want,
                &group,
                &key,
                cache_ram,
                &model,
            )
            .map_err(ApiError::bad)?;
            self.spawn_server(&group, stored, &model, internal, gpus, tensor_split)?;
            server = self.server_by_key(&key)?;
            eprintln!("[share] started shared server {key} on 127.0.0.1:{internal} for {name}");
        }
        let server = server.ok_or_else(|| {
            ApiError::conflict(format!("share: shared server for {key} is not running"))
        })?;

        let (id, now): (String, String) =
            self.db
                .0
                .query_row("select hex(randomblob(16)), datetime('now')", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
        let version = crate::store::version_param(&prof["__version"]);
        let echoed = crate::store::version_echo(&prof["__version"]);
        self.db.0.execute(
            "insert into services (id, profile, model_path, pid, port, log_path, args_json, \
             started_at, profile_version, profile_json, gpus_json, tensor_split_json, state, \
             share_key, share_role) values (?, ?, ?, ?, ?, ?, '[]', ?, ?, ?, ?, ?, 'running', ?, 'member')",
            params![id, name, model, agent_pid(), port, server.log, now, version, profile.stored,
                server.gpus, server.tensor_split, key],
        )?;
        if let Err(error) = self.start_proxy(&id, port) {
            self.db
                .0
                .execute("update services set state = 'dead' where id = ?", [&id])?;
            if self.member_profiles(&key)?.is_empty() {
                self.halt_server(&server)?;
            }
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                format!("spawn died immediately: member port {port} could not be bound ({error})"),
            ));
        }
        Ok(json!({
            "id": id, "profile": name, "model_path": model, "pid": agent_pid(), "port": port,
            "log_path": server.log, "started_at": now, "profile_version": echoed,
            "shared": {
                "role": "member", "group": group, "key": key, "server_id": server.id,
                "server_port": server.port, "restarted": restarted,
            },
        }))
    }

    fn start_proxy(&mut self, id: &str, port: u16) -> io::Result<()> {
        let runtime = self
            .runtime
            .clone()
            .ok_or_else(|| io::Error::other("no async runtime for member proxies"))?;
        if let Some((_, task)) = self.proxies.remove(id) {
            task.abort();
        }
        let db = self.data.join("witchgrid-agent.db");
        let task = crate::lora_proxy::start(&runtime, self.proxy_host, db, id, port)?;
        self.proxies.insert(id.to_owned(), (port, task));
        Ok(())
    }

    /// `stop_member_proxy`: close the member port and wait (briefly) until
    /// it is free again.
    fn stop_proxy(&mut self, id: &str, port: u16) {
        let Some((_, task)) = self.proxies.remove(id) else {
            return;
        };
        task.abort();
        let address = SocketAddr::new(probe_host(self.proxy_host), port);
        for _ in 0..20 {
            if std::net::TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn proxy_alive(&self, id: &str, port: u16) -> bool {
        self.proxies
            .get(id)
            .is_some_and(|(bound, task)| *bound == port && !task.is_finished())
    }

    /// `ensure_member_proxies`: every running member's port is served by
    /// THIS agent process. After an agent restart (or a handoff) every
    /// member's stored pid is the previous owner's, so all are re-bound; a
    /// member whose server is gone for good is retired.
    pub fn ensure_member_proxies(&mut self) -> Result<u32> {
        let members: Vec<(String, String, u16, i64, Option<String>)> = {
            let mut statement = self.db.0.prepare(
                "select id, profile, port, pid, share_key from services \
                 where share_role = 'member' and state = 'running'",
            )?;
            statement
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut started = 0;
        for (id, profile, port, pid, key) in members {
            let server: Option<String> = self
                .db
                .0
                .query_row(
                    "select id from services where share_key = ? and share_role = 'server' \
                     and state in ('running', 'failed') limit 1",
                    [&key],
                    |row| row.get(0),
                )
                .optional()?;
            if server.is_none() {
                self.db
                    .0
                    .execute("update services set state = 'dead' where id = ?", [&id])?;
                if let Some((_, task)) = self.proxies.remove(&id) {
                    task.abort();
                }
                eprintln!("[share] member {profile} retired: its shared server is gone");
                continue;
            }
            if pid == agent_pid() && self.proxy_alive(&id, port) {
                continue;
            }
            self.db.0.execute(
                "update services set pid = ? where id = ?",
                params![agent_pid(), id],
            )?;
            match self.start_proxy(&id, port) {
                Ok(()) => started += 1,
                Err(error) => {
                    eprintln!("[share] member {profile}: port {port} not re-bound: {error}");
                }
            }
        }
        Ok(started)
    }

    /// `reap_zombie_services` for members (watchdog off): a member is alive
    /// only while its proxy belongs to this process.
    pub(super) fn reap_foreign_members(&mut self) -> Result<()> {
        self.db.0.execute(
            "update services set state = 'dead' where share_role = 'member' \
             and state = 'running' and pid <> ?",
            [agent_pid()],
        )?;
        Ok(())
    }

    /// `stop_member_locked`: close the member's port; stop the server when
    /// it was the last member (the report is then the server's).
    pub(super) fn stop_member(&mut self, row: Row, grace: Duration) -> Result<PendingStop> {
        self.db.stop_intent(&row.id)?;
        self.stop_proxy(&row.id, row.port);
        let key = row.share_key.clone().unwrap_or_default();
        if self.member_profiles(&key)?.is_empty()
            && let Some(server) = self.server_by_key(&key)?
        {
            eprintln!("[share] last member left {key} \u{2014} stopping the shared server");
            let server_id = server.id.clone();
            let mut stop = self.begin_stop_row(server, grace)?;
            stop.report.id = row.id;
            stop.report.role = Some("member");
            stop.report.server_stopped = Some(true);
            stop.report.server_id = Some(server_id);
            return Ok(stop);
        }
        Ok(PendingStop {
            report: StopReport {
                id: row.id,
                pid: None,
                found: true,
                gone: true,
                killed: false,
                sigterm_unreceivable: false,
                waited_s: 0.0,
                error: None,
                role: Some("member"),
                server_stopped: Some(false),
                server_id: None,
            },
            managed: None,
            grace,
            target: None,
            members_of: None,
        })
    }

    /// `stop_server_locked`, after the server is gone: stop every member.
    pub(super) fn stop_members_of(&mut self, key: &str) -> Result<()> {
        let members: Vec<(String, u16)> = {
            let mut statement = self.db.0.prepare(
                "select id, port from services where share_key = ? and share_role = 'member' \
                 and state = 'running'",
            )?;
            statement
                .query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        for (id, port) in members {
            self.db.stop_intent(&id)?;
            self.stop_proxy(&id, port);
        }
        Ok(())
    }

    /// Is the server row up (v0.9.7 `process_alive` of its pid)? Rust
    /// withholds liveness from a group it cannot verify.
    fn server_alive(&mut self, id: &str) -> Result<bool> {
        let Some(row) = self.db.rows()?.into_iter().find(|row| row.id == id) else {
            return Ok(false);
        };
        let Some((kind, profile)) = row
            .supported_profile()
            .filter(|(k, _)| *k == RowKind::Engine)
        else {
            return Ok(false);
        };
        Ok(matches!(
            self.observe(&row, kind, &profile)?,
            Observed::Live
        ))
    }

    /// `shared_view`: the `/services` view of a shared row.
    pub(super) fn shared_view(&mut self, row: &Row) -> Result<Value> {
        let key = row.share_key.clone();
        let profile = parse_or_null(row.profile.as_deref());
        if row.shared.as_deref() == Some("server") {
            let shared = match &profile["__shared_server"] {
                Value::Null => json!({}),
                shared => shared.clone(),
            };
            let names: Vec<Value> = {
                let mut statement = self.db.0.prepare(
                    "select profile, port from services where share_key = ? and \
                     share_role = 'member' and state = 'running' order by started_at asc",
                )?;
                statement
                    .query_map([&key], |r| {
                        Ok(json!({"profile": r.get::<_, String>(0)?, "port": r.get::<_, i64>(1)?}))
                    })?
                    .collect::<rusqlite::Result<_>>()?
            };
            let texts: Vec<Option<String>> = {
                let mut statement = self.db.0.prepare(
                    "select profile_json from services where share_key = ? and \
                     share_role = 'member' and state = 'running'",
                )?;
                statement
                    .query_map([&key], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            let (mut slots, mut per_slot) = (0, 0);
            for text in texts {
                let member = parse_or_null(text.as_deref());
                if let Ok(n) = member_slots(&member) {
                    slots += n;
                    if let Ok(c) = member_ctx_per_slot(&member) {
                        per_slot = per_slot.max(c);
                    }
                }
            }
            let adapters = match &shared["adapters"] {
                Value::Null => json!([]),
                adapters => adapters.clone(),
            };
            return Ok(json!({
                "role": "server", "group": shared["group"], "key": key, "adapters": adapters,
                "slots": shared["slots"], "ctx_per_slot": shared["ctx_per_slot"],
                "context": shared["context"], "cache_ram_off": shared["cache_ram_off"],
                "members": names, "slots_in_use": slots, "ctx_per_slot_in_use": per_slot,
            }));
        }
        let server: Option<(String, i64, String)> = self
            .db
            .0
            .query_row(
                "select id, pid, port, state from services where share_key = ? and \
                 share_role = 'server' and state in ('running', 'failed') \
                 order by started_at desc limit 1",
                [&key],
                |r| Ok((r.get(0)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let alive = match &server {
            Some((id, _, state)) if state == "running" => self.server_alive(id)?,
            _ => false,
        };
        let adapters: Vec<String> = profile_adapters(&profile)
            .map(|a| a.into_iter().map(|a| a.path).collect())
            .unwrap_or_default();
        Ok(json!({
            "role": "member", "group": profile["share_group"], "key": key,
            "server_id": server.as_ref().map(|s| &s.0), "server_port": server.as_ref().map(|s| s.1),
            "server_alive": alive, "adapters": adapters,
            "alias": profile_alias(&profile).ok().flatten(),
        }))
    }
}

/// Where to connect to see whether a listener bound on `bind` is still up.
/// A wildcard bind (`0.0.0.0` / `::`) is probed on loopback of the same
/// family: connecting to the unspecified address itself fails at once on
/// macOS (EADDRNOTAVAIL), which would end the port-release wait early.
fn probe_host(bind: IpAddr) -> IpAddr {
    match bind {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        other => other,
    }
}

#[cfg(test)]
mod probe_host_tests {
    use super::probe_host;
    use std::net::IpAddr;

    #[test]
    fn wildcard_binds_are_probed_on_loopback() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(probe_host(ip("0.0.0.0")), ip("127.0.0.1"));
        assert_eq!(probe_host(ip("::")), ip("::1"));
        assert_eq!(probe_host(ip("127.0.0.1")), ip("127.0.0.1"));
        assert_eq!(probe_host(ip("192.168.1.20")), ip("192.168.1.20"));
        assert_eq!(probe_host(ip("::1")), ip("::1"));
        assert_eq!(probe_host(ip("fe80::1")), ip("fe80::1"));
    }
}
