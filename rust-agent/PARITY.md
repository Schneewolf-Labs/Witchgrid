# Witchgrid Rust replacement parity

The Rust agent is an offline, Linux-only prototype for supervising declared `local` services. Replacement scope covers the agent, control plane (CP), dashboard, inspect CLI and release/operations surface. Keep the Hemlock implementation and v0.9.7 binaries available as references and for rollback. Bubbles, WAN, Qwen, and other inference programs stay in their existing languages. The [legacy Python Witchgrid implementation](../legacy-python/README.md) is historical reference material.

## Baselines and evidence

- **Release contract.** Witchgrid tag `v0.9.7` peels to `bf54c615694463ba42e10b794ae2649388003ecb`. Its [build workflow](../.github/workflows/build.yml) pins **Hemlock 2.16.0**. Source references below are repository-relative files and symbols at that release. Where documentation or comments describe older or aspirational behavior, the registered routes and call paths take precedence. Pin compiled-release observations separately from interpreter or source-rebuild results.
- **Actual binary oracle used by the Python fixture.** Linux x86-64 release asset `witchgrid-agent-linux-x86_64` from that tag, SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`. `rust-agent/tests/hemlock_parity.py::copy_verified_oracle` requires an explicit absolute `WITCHGRID_HEMLOCK_ORACLE` path and verifies the copied bytes before executing the private copy. The fixture uses a fake CP. The inspect CLI, other CP routes and macOS assets still need separately pinned differential evidence. [Release assets](https://github.com/Schneewolf-Labs/Witchgrid/releases/tag/v0.9.7)
- **Packaged CP oracle.** The [recording agent](../tests/integration/test_cp_stop_grace.py), [Rust-owned drain](../tests/integration/test_cp_stop_drain.py) and [injected hardware](../tests/integration/check_cp_inventory.py) tests check the private copy of Linux x86-64 `witchgrid-cp-linux-x86_64` from `WITCHGRID_HEMLOCK_CP_ORACLE` against SHA-256 `3c30cf3e3578749263eae400946a9103e5fed34d2a1f8e9112f595fe681259de` before running it. [Stop proxy comparison](PROGRESS.md#cp-stop-grace-forwarding)
- **Branch and main.** `oxana/rust-agent-prototype` at `e5a1d9555f4cd3153d6b8c3ce16b056b872438ad` has the same Hemlock application code, tests and workflow as the release, with a **0.9.6** label in `version.hml` and `README.md`. The locally fetched `origin/main` equals the v0.9.7 tag. Beyond merge base `9cebaf0744faaaf14752b9a8ca7c73f391585848` are `2fa726c` and merge `bf54c6156`. Their net changes are the two version labels. The live-heartbeat fix is already in the shared source at the merge base, despite the release commit subject. Preserve it and the v0.9.7 labels when integrating main. The earlier `git_pr_state` check trial-merged the committed baseline `ccb145c84` cleanly into fetched main `bf54c6156` before the startup increment was committed. For the log slice, the trial merge of committed starting HEAD `782c71f4b` against the same fetched main was clean and excluded the uncommitted log increment. Merged-tree runtime tests remain pending.
- **Operational scope.** The operational handoff `/home/nbeerbower/Projects/Juno/notes/witchgrid-rust-handoff-2026-12-12.md` records nine pinned services on schneewolf and three pinned local services on Merlin, direct and loopback consumers, a WAN drain and same-PID re-adoption. Preserve the chosen node, bind and port for direct consumers (including Lily :18080, Riko :18093 and Bubbles' local :19182/:8431). Preserve placement and layout for the full product. **v0.9.2 interoperability is open** for sabre/mac-mini. Decide the supported version matrix and operator upgrade path before release.
- **Status.** **Partial** means a Rust path exists with limited scope or known differences. **Absent** means the replacement path is missing. **Unverified** means a claim still needs runtime evidence. The original inventory used static inspection. Subsequent independent runtime evidence is recorded in [PROGRESS.md](PROGRESS.md).

## Agent contract

| Surface | v0.9.7 contract and source | Rust status and completion gate |
| --- | --- | --- |
| Startup, configuration and agent health | `agent/agent.hml::main, resolve_data_path, default_canonical_dir` requires `WITCHGRID_CP_URL` and `WITCHGRID_AGENT_URL`; binds `0.0.0.0:8766` by default; node ID defaults to detected hostname. `WITCHGRID_DATA_DIR` selects `witchgrid-agent.db` (CWD if unset); model and declaration dirs default under `~/.witchgrid`, with `/var/lib/witchgrid` fallback. Public `GET /healthz` returns `{"status":"ok"}`. | **Ported (Linux)**, [differential](PROGRESS.md#startup-database-and-http-envelope). `src/config.rs::Config::resolve` reads the v0.9.7 env names and defaults (required CP/agent URLs, `0.0.0.0:8766`, node = `hostname` from PATH else `unknown`, DB in CWD, `~/.witchgrid/{models,local-services}` with `/var/lib/witchgrid` fallback for an empty HOME, extras split like `split_paths`); nothing Rust-only is required. Missing URLs and unparseable port/heartbeat exit 1 before side effects, like the release; data and canonical dirs are created after preflight. Relative paths resolve once against the startup CWD (same files; Rust reports the absolute spelling). Decided differences: a non-IP host, a port outside 0–65535, a heartbeat ≤ 0 and a non-`http://` CP URL exit 1 at startup (v0.9.7: late exit after DB/registration, truncated bind, busy loop, silent non-registration). `GET /healthz` matches. Preflight before bind, the state lock and `Supervisor::open` requiring preflight are unchanged. `StartupConfigRelease` (6 tests, defaults in a private netns). |
| HTTP, auth and error envelope | `agent/agent.hml::agent_auth_check, cp_post_json` uses optional `WITCHGRID_SHARED_SECRET`; with it, match bearer or bounded JSON `_auth_token`, with a derived query credential on the `GET /models/` prefix whose handler serves only blobs. Missing/invalid auth on protected routes returns 401 JSON plus `WWW-Authenticate`. Outbound registration includes bearer and body fallback. `agent/http_server.hml::dispatch` matches exact before prefix, returns 404 for unmatched method/path (including old `/profiles`); parsing failures can produce 400, uncaught handler errors 500 JSON. The HTTP listener uses one request per connection and Content-Length bodies. The LoRA member proxy has its own HTTP behavior. | **Ported**, [differential](PROGRESS.md#startup-database-and-http-envelope). Auth as before (bearer or bounded JSON `_auth_token`, derived query credential on the blob route). Now equal: `401 OK` status line, 401 headers/body, empty-profile and unknown-ID stop texts, uncaught handler errors as 500 `{"error":"internal"}` with the detail logged. Kept and asserted in `HttpEnvelopeRelease`: Hyper `Date`; no body on HEAD; 431 for >~400 KiB of headers or >100 fields (release: unbounded); 400 for an unparseable, negative or conflicting Content-Length (release: no response / reads no body / last wins); chunked bodies decoded (release ignores them); 2 MiB JSON cap; a body cut short is never handled (release applies the prefix one read returned, also for a client that disconnects mid-body); 415 without `Content-Type: application/json` (the CP always sends it). Equal: a client stalled mid-headers is never timed out, and other requests are served while one handler blocks. |
| Register and heartbeat | `agent/agent.hml::register_with_cp, heartbeat_loop, live_put/live_get` sends boot and recurring `POST /register` (30 s by default, `WITCHGRID_HEARTBEAT_SECONDS`), tolerates CP failures and retries via heartbeat. Payload includes node/hostname/role/URL/version, hardware/model catalog/runtime, unmanaged processes, measured service/GPU usage, auto-restart, and public local declarations. Boot refreshes and writers publish `live:models`, `live:runtime`, `live:caps`, `live:scan_dirs`; next tick sees scan edits/rescans, successful pulls and activation; reconcile consumes fresh capabilities. Capabilities themselves have a separate route. | **Ported (Linux)**, [differential](PROGRESS.md#live-inventory-and-registration-payload). Boot and every heartbeat POST `node_id`, hostname, `agent_url`, the Rust build label, `auto_restart`, `local_services`, `models`, `runtime` and now `role`, `hardware`, `unmanaged_processes`, `service_vram` and `gpu_usage` (`src/live.rs`). Boot probes disks with the environment extras, heartbeats with the live scan list, as v0.9.7. Probes run on a blocking worker outside the supervisor lock. `InventoryRegistrationRelease` matches boot and two heartbeats; `BootRegistrationRelease`/`HeartbeatRegistrationRelease` now expect the inventory keys from both runtimes. Collector failures degrade a field and never skip a POST (see mismatches; v0.9.7 exits or stops heartbeating on a throwing probe). Any `http://` CP URL (LAN hosts included, as v0.9.7; TLS refused at startup), `hostname` from the release's `hostname` command; unchanged: 2 s response deadline, retry on the next tick. [Earlier injected-provider evidence](PROGRESS.md#linux-hardware-registration-provider). Open: macOS/Metal, wider interoperability. |
| Hardware, VRAM, unmanaged inventory | `agent/hardware.hml::probe, probe_gpus_*, probe_compute_apps, probe_unmanaged_procs` reports CPU, RAM, disk, temperature, NVIDIA, AMD and Metal/unified-memory information as available. `GET /vram` measures per-service/per-GPU usage on demand; `services.hml::measure_services, managed_pids` attribute PID, group/descendants and shared ownership, expose unassigned usage, update `/services` measurement fields. `POST /unmanaged/kill` requires a safe positive non-agent PID, refuses a running managed row (409), sends TERM (200 or 502). | **Ported (Linux)**, [differential](PROGRESS.md#live-inventory-and-registration-payload). The existing adapters are wired into production (`src/inventory/linux/native.rs`, `hardware.rs::sample_hardware_degraded`, `acquisition.rs::acquire_unmanaged_inventory_degraded`, `src/supervisor_inventory.rs`): commands resolve through the agent's `PATH`, procfs/sysfs are `/proc` and `/sys` (`NativeRoots::with_roots` is the test-only hook). `managed_pids`, `probe_unmanaged_procs` (ss ports, cmdline port, stat owner), `probe_compute_apps` and `measure_services` (PID/group/descendant attribution, first claimant, residual per GPU, server members) persist `vram_json`/`vram_measured_at`, which `GET /services` reports. `GET /vram` and `POST /unmanaged/kill` match v0.9.7 statuses/bodies/auth. Differential: `InventoryRegistrationRelease`, `InventoryServicesVramRelease` (llama, sd, local, shared server+member), `UnmanagedKillRelease`, `InventoryCollectorFailureRelease` (no/failing nvidia-smi, garbage rocm-smi, failing df), `InventoryCollectorCrashRelease`. Live sysfs temperature now read (links report size 0). Normalized: IDs, timestamps, temp root, ports, PIDs, free RAM and CPU temperature (type only). [Standalone-adapter evidence](PROGRESS.md#complete-standalone-linux-hardware-sample). Open: macOS/Metal, real GPU and live AMD qualification, RAM failure only unit-tested (no oracle hook). |
| Catalog and capabilities | `agent/models.hml::scan` reads canonical then extra scan dirs and builds GGUF metadata/aliases; parser and estimators in `cp/gguf.hml`. `GET /models`, `POST /rescan` → count; `GET /capabilities` is keyed by wire engine name, with public local metadata. Boot and activate refresh probes (`agent/agent.hml::do_rescan*, capabilities_for`, `agent/capabilities.hml::introspect, probe_version`). | **Ported.** `GET /models`, `POST /rescan`, `GET /capabilities` (byte order incl. `local`), `live:models/caps/runtime`, help/version probes for PATH, managed-install and missing engines [match v0.9.7](PROGRESS.md#model-catalog-capabilities-scan-dirs-and-delete). GGUF reads fail only where v0.9.7 indexes a missing byte: a trailing f32/f64 value, scalar-array body or array string body cut short at EOF is listed, a short integer scalar or any key after a short discard skips the file (`CatalogRelease` fixtures `trailing-*`, `after-short`; unit `hostile_counts_and_lengths_are_bounded_before_allocation`). `llama-server` and `sd-server` launch through the advertised capabilities (see Engine inventory); `whisper-server`/`piper` are advertised with empty capabilities and refused at launch exactly as in v0.9.7. `/{engine}_cpp/activate` refreshes capabilities and `live:caps` (see Engine install and activate). |
| Local declaration and publication | `agent/local_services.hml::validate_declaration, load_file/load_declarations/find_declaration, public_view`: one bounded JSON file per name, ASCII name/stem match, allowlisted keys (including `_comment`), executable absolute argv[0], optional cwd defaults to program directory, `~/` expansion there, port 1024–65535, limits on strings/argv/env/file size and writable modes. Defaults are empty description, `/health`, 0 MB, 60 s. `GET /local-services` returns `{dir,services,errors}`; view exposes program/cwd/env keys, placement and readiness metadata. Declaration re-read at spawn and when advertised. | **Ported (Linux)**, [differential](PROGRESS.md#local-service-lifecycle) (`src/declaration.rs`, `src/hjson.rs`). Check order, refusal texts (including the packaged JSON reader's), first-wins duplicate keys, code-point limits, `~/` concatenation, defaults, directory states, readdir listing order and `{dir,services,errors}`/view key order match v0.9.7; explicit `WITCHGRID_SHARED_SECRET` in `env` is now accepted like the release. Decided and asserted in `LocalDeclarationRelease`: a declaration symlink is refused as "not a regular file" (v0.9.7 follows it out of the checked directory); spawn re-checks directory trust (v0.9.7 only checks when listing); an unreadable file or directory is reported (v0.9.7 crashes); a raw NUL refuses as trailing data (v0.9.7 truncates); invalid UTF-8 becomes U+FFFD. [Dispatch](PROGRESS.md#agent-local-services-http-dispatch) unchanged. |
| Create and service list | `agent/services.hml::make_handlers, finish_spawn, list_services`: POST accepts inlined `profile`, optional `profile_name` (defaults `<unnamed>`), `model` for nonlocal, optional `port/gpus/tensor_split`. Port order is request → profile default → local declaration; local model is `local:<name>`; absent GPU list is empty. Success 201 with ID/profile/model path/PID/port/log/start/version. Missing fields 400, undeclared local 403, agent-reserved port and shared conflicts 409, immediate child death 502. GET lists running, failed and lingering stopped as `stopping`, with state/liveness, uptime, device/GPUs, fingerprint, VRAM and shared view. Spawn completion includes a two-second process survival check and immediate-exit diagnostics from the log tail. | **Ported (Linux)**, [differential](PROGRESS.md#local-service-lifecycle) (`Supervisor::start, spawn, list`, `src/wire.rs`). 201/400/403/409/502 bodies, find_declaration texts, port order (request → `default_port` → declaration, `profile.pin` ignored at create), two starts of one profile on distinct ports, retry after failure, log-tail diagnostics and listing (running, failed, lingering `stopping`, device/GPUs, fingerprint, VRAM) match v0.9.7 including key order. Decided and asserted in `ServiceCreateListRelease`: a port held by another group or below 1024 is refused before launch (409/400; v0.9.7 launches and returns 502 when the bind fails, and the CP passes either through as a failed start); logs stay under the data dir (texts name the stored path); a failed publication answers v0.9.7's 400 `SQL execution error: …` but kills the unpublished group (v0.9.7 leaves it running without a row). [Dispatch](PROGRESS.md#agent-services-http-dispatch) and envelope unchanged. |
| Local launch | `services.hml::spawn_local_service`, `local_services.hml::build_argv/build_env` spawn argv in its own session with explicit cwd and log streams. Ignore request model and argv-shaped profile fields. Substitute every `{port}`; inherit only base vars plus allowlisted vars with PATH fallback; declaration overrides inherited env; placement owns PORT and CUDA visibility. Pin yields ordered CSV, CPU intent or zero VRAM hides GPUs without a pin, otherwise inherit agent CUDA visibility. | **Ported (Linux)**, [differential](PROGRESS.md#local-service-lifecycle) (`Declaration::command`, `process::spawn`). `LocalLaunchEnvRelease` (`tests/fake_dump.py` records argv, full env, cwd, session, stdin) finds v0.9.7 and Rust equal per case: every `{port}` substitution (`{PORT}` literal), shell-like literal arg, base-var inheritance + `inherit_env` (absent vars skipped), PATH fallback, declaration env overriding inherited (`LANG`, explicit `WITCHGRID_SHARED_SECRET`), agent canary withheld, PORT owned by placement, CUDA visibility (pin → ordered CSV, CPU intent or 0 MB unpinned → empty, otherwise the agent's value, unset when the agent has none), cwd default (argv[0] dir) and `~/` cwd, ignored request model and argv-shaped profile fields, `#!/bin/sh` exec and non-exec wrappers (own session), no listener and a listener binding after 3 s (both 201, alive). Only temp root, ports and PIDs are normalized. No decided differences. |
| Settings, logs and port discovery | `GET/PUT /settings` persists `{auto_restart}` with default true, and the CP mirrors it. `GET /services/log/{id}` returns up to 32,768 bytes of plain text from the stored path. An empty ID returns 400, an unknown ID returns 404, and a missing or unreadable log returns an empty 200. Shared-secret protected `POST /port_check` returns `{port,available}` from an IPv4 wildcard bind with `SO_REUSEADDR`. See `services.hml::make_handlers, get_auto_restart` and `agent.hml::port_is_free`. | **Ported (Linux)**, [differential](PROGRESS.md#local-service-lifecycle). `SettingsLogsRelease`: `PUT /settings` matches v0.9.7 status, body and stored value for 21 bodies from both starting states (only JSON `true` enables, so `"true"` stores false; missing/null → 400 `auto_restart (bool) required`; malformed → 400 `bad json`; non-object → 500 `internal`); the approved write admission (duplicate/NUL keys → 422) still runs first. Log tail equal for symlinked, directory, unreadable and empty logs. Decided and asserted: past 2 GiB Rust serves the real last 32 KiB (v0.9.7's i32 offset throws → empty); a growing log never exceeds 32 KiB (v0.9.7 reads to EOF, observed 95 168 bytes); a FIFO log returns empty at once (v0.9.7 blocks the request). Settings handoff, dispatch, `/port_check` and log dispatch evidence unchanged ([settings handoff](PROGRESS.md#settings-persistence-across-sequential-owners) · [port](PROGRESS.md#post-port_check)). |
| Stop and durable intent | `POST /services/stop` body `{id,grace_s?,report?}`. `stop_service_report, terminate_verified` record intent before TERM, then KILL as needed. Omitted, null or negative grace selects 10 s. Blocked/ignored TERM shortens grace to at most 1 s. Up to 15 s after KILL. On a watchdog tick, `finish_stops` can escalate independently after 15 s. 204 when gone, 200 with requested report, 202 with report while outstanding, 404 for missing running ID. Shared report also carries role. | **Ported (Linux)**, [differential](PROGRESS.md#local-service-lifecycle) (`Stop::from_value`, `Supervisor::begin_stop`, `PendingStop::terminate`, `Supervisor::finish_stop`, `Supervisor::escalate_stopped`, `main.rs::stop`). `StopIntentRelease` finds v0.9.7 and Rust equal for: `id` missing/null → 400 `id required`, non-object body → 500, non-string/empty/unknown ID → 404; `grace_s` through `f64()` (numbers, bools, strtod-exact strings such as `" 5"`/`"0x10"`; junk, empty, `inf` → 500 before intent); `report` only when `true`; 204/200 bodies in v0.9.7 key order (plain, member, member-that-stopped-the-server; unit-tested); repeat after completion, a concurrent repeat during a drain and a repeat of a lingering `stopping` row → 404 (the Rust-only retry after a 202 is retired); SIGSTOPped leader killed after grace; watchdog SIGKILL of a lingering stopped group 15 s–1 h after `stopped_at`, on ticks only (not at boot; also unit-tested). Decided and asserted: an unrepresentable grace (1e300) → 400 before intent (v0.9.7 accepts and may wait forever); a TERM-ignoring leader gets the full requested grace (v0.9.7 cuts it to 1 s); Rust's 1 s tick kills a group whose leader exited and reaps the row (v0.9.7 lists it until its heartbeat reconcile); a verified lingering row stays listed past 1 h; after a handoff, a leader-gone group cannot be verified and is never signaled by bare PGID (v0.9.7 SIGKILLs the PGID number); Rust waits 2 s after KILL (v0.9.7 15 s) before answering 202. A group SIGKILL cannot empty (`StopStuckGroupRelease`, unprivileged stand-in for uninterruptible sleep: `tests/fake_zombie_group.py` leaves a zombie in the group whose parent moved to its own group and never reaps it): both answer 202 with the same report keys, order and values (`gone: false, killed: true`), row `stopped`, listing `stopping`, and re-send group SIGKILL on later ticks ≥15 s after `stopped_at` with the same `[watchdog] local service …` line (Rust label aligned), until the group empties. True D-state is not reproduced. [Dispatch](PROGRESS.md#agent-stop-http-dispatch), [WAN stops](PROGRESS.md#wan-long-graceful-stop), [Hemlock CP drain](PROGRESS.md#cp-stop-rpc-timeout) evidence unchanged. |
| Boot, reap and reconcile | `agent.hml::main, heartbeat_loop`; `services.hml::discover_orphan_* / reconcile_services / prune_service_history`: boot rebinds member ports, discovers eligible llama/sd orphans, reconciles running rows and retries on ticks. Auto-restart off suppresses respawn. Recover stored model/port/GPUs/split plus pin overrides only for this node (clear incompatible split); respect stopped intent, retire duplicates/dead history, park after five rapid attempts, reset after 120 s stable. | **Ported (Linux)**, [differential](PROGRESS.md#boot-reap-and-reconcile). `src/orphans.rs` (procfs predicates, fake-root tests) and `src/supervisor_boot.rs` (`discover_orphans`, `prune_history`, injectable clock) port `discover_orphan_{llama,sd}_servers`, `reap_zombie_services` and `prune_service_history`; the reconcile tick retires duplicates, honors auto-restart off and stopped intent, parks after five rapid attempts and resets after 120 s stable. `BootOrphanRelease`, `HistoryPruneRelease` and `ReconcilePolicyRelease` (9 tests) match v0.9.7 rows after normalization. Intentional differences are listed under [Observed mismatches](#observed-mismatches-and-decisions) (stricter orphan identity, in-flight stops never re-adopted, lingering stopped rows kept, unsupervised engines left alone). After a watchdog respawn of a llama/sd service or a shared LoRA server the superseded row is deleted in the same tick, as in v0.9.7: `EngineRestartRelease` and `SharedLoraLifecycleRelease` compare the full services row set. Log lines: `[adopt] … profile=NAME vVERSION — re-attached …`, `[watchdog] restarted NAME on port P (pid N, attempt K)`, `failed to restart NAME (attempt K): …`, crash-loop park and the engine `ignored SIGTERM … sending SIGKILL` wording now match v0.9.7; `BootOrphanRelease` and `ReconcilePolicyRelease` compare the distinct `[orphan]/[adopt]/[reconcile]/[watchdog]` lines (excluding v0.9.7's lines about the host's own llama-servers, which Rust's stricter orphan identity never scans, and the alt-build adopt line of the recorded difference, asserted present for v0.9.7 only). Reconcile vs shared-server change (decided, no observable end-state difference): v0.9.7 skips a tick while `SHARE_LOCK` is held (logging `shared-server change in progress; reconcile deferred to next tick`, excluded from the log comparison as timing) so a respawn cannot interleave with a join/restart; Rust runs joins, stops, creates and ticks behind one supervisor mutex, so a tick waits for the join instead and can never see the transient restart state. Differences are timing only: the deferral line, the skipped work running one heartbeat later in v0.9.7 versus right after the join in Rust, and Rust's heartbeat payload waiting on the same lock for the join's bounded spawn check (seconds, far under the 90 s stale window). Unit `reconcile_tick_during_a_server_swap_neither_respawns_nor_duplicates`. Fault injection (Rust-only, v0.9.7 by source reading): `crash_between_spawn_and_commit_leaves_a_foreign_group_alone` (row and identity commit together; an uncommitted group is never adopted or signalled; v0.9.7 likewise adopts only llama/sd orphans matching a dead/stopped row), `db_write_failure_during_publish_kills_the_launched_group` (release 400 text, group killed where v0.9.7 leaves it running), `concurrent_creates_on_one_port_one_wins_the_other_409`. Remaining: the macOS `ps` fallback (no procfs → Rust skips discovery). |
| Workload readiness | `cp/cp.hml::handle_service_ready, health_path_for_profile, health_path_for, wait_for_service_ready` distinguishes absent/loading/ready; probes directly without auth, requires HTTP 200. Default llama/local `/health`, sd `/sdapi/v1/options`, whisper/piper `/`; local uses advertised path/timeout (60 s default). Pinned local auto-spawn and one-shot readiness select the path via `local_decl_any`; unpinned local auto-spawn uses the chosen node's declaration. Ordinary auto-spawn allows 60 s and bench allows 120 s. `/resolve` returns the live direct endpoint and does not wait or spawn. | **CP readiness absent in Rust.** The agent advertises local health metadata and ordinary `POST /services` reports process survival. The [independently verified regression](PROGRESS.md#local-service-startup-agent-boundary) covers the agent boundary only. It passed against Rust and the checksum-pinned v0.9.7 agent with delayed bind, unready health beyond the declaration timeout, process and row continuity, and explicit stop. End-to-end CP readiness checks remain open. |

## Engines, install and model jobs

| Surface | v0.9.7 contract and source | Rust status and completion gate |
| --- | --- | --- |
| Engine inventory | `cp/cp.hml::KNOWN_BINARIES, validate_profile, seed_default_profiles` exposes `llama-server`, `sd-server`, `whisper-server`, `piper`, `local`. `share_group` is a llama mode. `agent/agent.hml::binary_path_for, capabilities_for` and `services.hml::spawn_service` determine what actually launches. | **Ported (release-equal refusal for whisper/piper).** Rust launches `local`, non-shared `llama-server` and `sd-server` (`src/engine.rs`), resolving each through `<HOME>/.witchgrid/<engine>/current` after `/{engine}_cpp/activate` (differential: activate b100→launch, activate b200→launch). `whisper-server`/`piper` get v0.9.7's empty-capabilities 400 (asserted). `share_group` profiles join a shared server as in v0.9.7 (see Shared LoRA). Unknown binaries and an explicit `"binary": null` get the empty-capabilities 400 (`null` in the text). A profile object without a `binary` key, sharing or not, gets v0.9.7's exact `400 {"error":"[agent.hml:2230] Object has no field 'binary' (use ?. for optional access)"}`. Rust raises it where the release does, after the profile+model, port and reserved-port checks (`EngineLaunchRelease` cases `no-binary`, `no-binary-intent`, `null-binary` assert the oracle exactly and Rust equal; unit `missing_binary_field_gets_the_release_field_error`). Rust's own occupied-port 409 still comes first. `whisper-server`/`piper` cannot launch in v0.9.7 either: `EngineLaunchRelease` asserts v0.9.7's exact empty-capabilities 400 for both and requires Rust's answer to be equal, so the refusal is the release contract, not a gap. |
| llama.cpp | `agent/intent.hml::render_argv` maps typed intents against actual parsed `--help` flags (including flash-attention dialects), then appends ordered literal `extra_flags`. `services.hml::spawn_service, find_mmproj_sibling` appends model/bind/port, optional projector and capability-gated tensor split; preserves GPU order, CPU hiding and selected binary. | **Ported (non-shared)**, [differential](PROGRESS.md#llama-server-and-sd-server-launch). `src/intent.rs` (intent table, short/long, both FA dialects, release error text) + `src/engine.rs` (`binary_path_for` fallback, empty-caps guard, `-m`/`--port`/`--host 0.0.0.0`, mmproj f16>q8>first in readdir order, explicit `--mmproj` skip, `-ts` gate). Argv/env/row/listing/log/stop/errors/respawn/handoff-both-ways equal to v0.9.7 on fake ELF engines. Intentional differences: engine children drop `WITCHGRID_SHARED_SECRET` (v0.9.7 inherits it); per-child env (v0.9.7 `unsetenv`s the agent's inherited `CUDA_VISIBLE_DEVICES` after any pinned spawn, so later unpinned children lose it; Rust keeps it); stricter adoption (start time, UID, exe+argv with PATH-resolved argv[0], expected CUDA/LD env, agent cwd, own session, listener); Rust placement refuses an occupied port; log stays under `WITCHGRID_DATA_DIR`; non-string `extra_flags`/non-array `tensor_split`/non-object `intent` → 400. Shared LoRA ported (own row). Gaps: orphan discovery (`discover_orphan_llama_servers`); superseded-row pruning after respawn (Rust keeps `dead`); real binaries/GPUs unqualified. Measured VRAM ported (`InventoryServicesVramRelease`). |
| Shared LoRA | `agent/lora_share.hml::share_key, compat_signature, desired_config, restart_config, selection_for`; `services.hml::join_shared, stop_member_locked, ensure_member_proxies`. One internal loopback server per compatible group/base/shape/GPU set, union adapters at global zero, aggregated slots and context; reuse when sufficient, otherwise reload and report loading. Logical member retains its port, selects scales per request and has separate row. Last leave stops server; stopping server affects all members. `agent/lora_proxy.hml::handle_one` isolates adapter mutations, rewrites aliases, and relays streaming. Rebind member proxies early after agent restart; they belong to the agent while the physical server can survive. | **Ported**, [differential](PROGRESS.md#shared-lora). `src/lora_share.rs` (pure logic, unit tests mirror `lora_share_test.hml`), `src/supervisor_shared.rs` (join/restart/leave/halt/shared view), `src/lora_proxy.rs` (member proxy: adapter pinning, 403 on POST `/lora-adapters` and `/slots/*`, alias rewrite, unbuffered SSE relay). `SharedLoraJoinRelease`, `SharedLoraProxyRelease`, `SharedLoraLifecycleRelease`, `SharedLoraHandoffRelease` (5 tests) match v0.9.7 for first join, reuse with the same PID, restart and loading, conflicts, pinned GPU keys, per-request scales at the fake upstream, alias, SSE, isolation, non-last and last leave, server stop, watchdog, proxy rebinding after an agent restart, and handoff in both directions. Intentional differences: member proxies bind the agent's loopback host (v0.9.7: 0.0.0.0). The member port is checked for a listener or a running row before the server starts (409; v0.9.7 starts the server, then returns 502). Free internal ports come from the kernel's listener table. Halting or stopping a shared server with an unverified process group returns 409, and `server_alive` is omitted for such groups. A non-array `extra_flags` returns 400. An unreadable alias lists as null (v0.9.7 returns 500). The signature sorts nested intent keys. A profile without `binary` gets v0.9.7's 400 field error (see Engine inventory). Weaker assertions: which 503 loading reason appears during a restart depends on timing, so the test accepts either of the two. **Isolation weakness carried over from v0.9.7:** an injectable body that the parser rejects (for example a float overflow) is forwarded without the `lora` pin, in both runtimes. Hardening to fail closed is queued. Measured VRAM: server rows measured with their `members`, member rows report `{}`/0/null as in v0.9.7 (`InventoryServicesVramRelease`). Gaps: superseded server rows are kept dead or stopped (v0.9.7 deletes them), and real GPU qualification (`tests/gpu/run_shared_lora_gpu.sh`) hasn't been done. |
| Stable diffusion | `services.hml::spawn_service, discover_orphan_sd_servers`: image profiles use model path and passthrough flags with empty intent, skip empty-caps rejection, use `--listen-port` and `-l 0.0.0.0`, supply co-located libs and omit tensor split. CP has image defaults and sd-specific readiness. | **Partial.** Launch ported and differential: empty intent + `extra_flags`, empty-caps exemption, `--listen-port`/`-l 0.0.0.0`, no mmproj/tensor split (`tensor_split_json` still stored), `LD_LIBRARY_PATH` = binary dir (or `.`) per child; row, listing, respawn and handoff both ways equal v0.9.7. Missing binary → 400 both (text runtime-specific). Orphan sd-server adoption ported (`BootOrphanRelease`). Measured VRAM ported (`InventoryServicesVramRelease`). Gaps: CP sd readiness, real packaged builds. |
| Whisper and Piper | `agent/whisper_cpp.hml` and `agent/piper_cpp.hml` provide source-build installs and resolution. CP seeds `audio-whisper-base` and `tts-piper-en`, supports explicit paths and root health. **Release gap:** `agent.hml::capabilities_for` returns empty for both even when installed; `services.hml::spawn_service` rejects empty capabilities except for sd/local. Reconcile can obtain presence stamps through `caps_for_binary` but the generic non-sd argv is llama-shaped. GGUF LLM catalog discovery does not establish audio/ONNX model support. | **Install ported; launch refusal matched.** `/whisper_cpp/*` and `/piper_cpp/*` install/installed/activate/flavor match v0.9.7 (`AudioInstallRelease`, `InstallHandoffRelease`), and activation sets the `{installed: true}` presence stamp. Launch still returns v0.9.7's 400 `agent has no parsed capabilities for whisper-server|piper (…)` without spawning. Working STT/TTS still needs approved engine-specific argv, model/voice paths and readiness. |
| Engine install and activate | For `llama_cpp`, `sd_cpp`, `whisper_cpp`, `piper_cpp`: POST `/{engine}/install`, GET `/installed` and `/flavor`, POST `/activate` under that prefix. Per-engine `make_handlers`: async 202 install job, status/diagnostics and recent jobs, installed tags/current path, activate selected tag and refresh capabilities for subsequent launches. `engine_common.hml::install_root_for, resolve_current, flip_current, ensure_install_schema` manages versioned per-engine locations under the user's Witchgrid tree and fallback to PATH. Llama/sd support prebuilt asset selection and source builds; whisper/piper source builds. Respect engine-specific CPU/CUDA/Vulkan/ROCm/Metal availability and tool/library prerequisites. Local declares independently installed programs. | **Ported** (`src/engine_install.rs`, `src/installs.rs`). Differential vs v0.9.7 with fake curl/tar/unzip/git/cmake/chmod/nproc/nvidia-smi/which on a private PATH (`LlamaInstallRelease SdInstallRelease AudioInstallRelease InstallHandoffRelease`): validation, 202/409/400 bodies, job rows through success and every failure point, tool argv+cwd, tree + modes, `/installed`, `/flavor` (cpu+gpu role), `/activate` + capability/live rescan, running PID survives activation, next launch uses the new binary, rows+tree handoff both ways. **Intentional:** tags must be one directory name (string, not empty/`.`/`..`/`current`, no `/`) and flavor a string, else 400 (v0.9.7 coerces and joins `../x` outside the root); `current` is renamed into place in-process, not `ln -sfn` (same layout; `ln` not needed); tool runs are bounded (6 h, 64 MiB/stream), own process group, stdin /dev/null; `/flavor` role comes from PATH nvidia-smi/rocm-smi only. `InstallInterruptRelease`: agent SIGKILLed while a source build blocks in the fake cmake, then restarted: both leave the job `building` forever, list it in `/installed` `recent_jobs`, answer `/flavor` equally and refuse a retry of the tag with 409 `target dir already exists: …` (equal; not unsafe, so not changed); the first heartbeat after `/llama_cpp/activate` (and the one after it, and `live:runtime`) carries the activated `runtime` in both. **Gaps:** auto-detect backend reads the host's `/usr/local/cuda/bin/nvcc` (identical for both agents, recorded not normalized). |
| Pull, download, delete, scan settings | `agent/transfers.hml::make_pull_handler, list_transfers`: POST `/models/pull` with alias and peer URL or Hugging Face repo/file, 202 with transfer ID/path, `GET /models/transfers` for status/counters/errors. Peer serves streaming `GET /models/{alias}/blob` with length/alias header and derived credential when enabled; bounded download to partial + publish; HF invokes `hf`/fallback CLI and moves to canonical path. `agent.hml::scan_dirs_get/scan_dirs_set, models_delete, do_rescan`: GET/POST `/scan-dirs` for canonical and extra paths, persist `scan_dirs_extra`, validate absolute and traversal-free, rescan after edits/delete/pull. POST `/models/delete` only accepts `.gguf` under known scan roots, including extra scan roots; status reflects invalid/forbidden/missing/failure. | **Ported** ([src/transfers.rs](src/transfers.rs), [evidence](PROGRESS.md#model-pull-transfers-and-peer-blob)). Scan dirs and `POST /models/delete` [match v0.9.7](PROGRESS.md#model-catalog-capabilities-scan-dirs-and-delete). Pull validation (all 400/500 classes incl. Hemlock octal `i32`), `model_transfers` schema/IDs/timestamps/list, `/models/` exact-then-prefix dispatch with the derived `?token=`, blob 200/401/404 headers, peer pulls Rust↔v0.9.7 with and without a secret, HF argv/errors/tail/subdir/missing binary, catalog+heartbeat propagation and row handoffs both ways match the oracle. Peer fetch is an in-process hyper client (no curl in v0.9.7; no new crates). Intentional differences, each asserted: delete via symlinked dir → 403, removal failure → 500; peer URL with userinfo or a non-LAN real authority (`http://user@8.8.8.8/`, `http://8.8.8.8?x=/`) → 400 (v0.9.7 202s and fetches); resolved peer addresses must be private/loopback; https peers fail (`https peers are not supported by the Rust agent`, no TLS); a stream ending before Content-Length/chunk end → error + partial removed (v0.9.7 publishes it complete); same-target pulls are serialized (v0.9.7 can crash on the shared `.partial` rename); partial opened `O_NOFOLLOW`; `hf` capture bounded (64 MiB/stream, 24 h); blob open failure → 500. Open: a `.partial` left by a killed agent is not swept at boot (same as v0.9.7); interrupted rows stay `downloading` (same). |

## Canonical fingerprints, SQLite and process handoff

| Surface | v0.9.7 contract and source | Rust status and completion gate |
| --- | --- | --- |
| Exact canonical bytes | `agent/fingerprint.hml::profile_fingerprint, canonical_json` selects `binary, intent, extra_flags, model_alias, default_model, lora, share_group, local_service, context, kv_type`. Excludes outer missing/null values, empty intent object and empty extra-flags array; keeps nested null/empty values and array order. Sort object keys recursively, serialize keys/scalars with Hemlock JSON, hash exact bytes with SHA-256 and take first 16 hex characters. Null profile gives empty fingerprint. CP consumes this for measured VRAM reuse and layout no-op/restart decisions (`cp/cp.hml::profile_fp_of, with_recorded_peak`, `cp/layout.hml::plan_layout`). A local declaration edit can change launch without changing the profile hash. | **Ported (Linux)** (`src/profile.rs`, `store.rs::Row::local_profile`). Rust regressions match all four [pinned corpus cases](tests/fingerprint_corpus.json) for source-derived canonical bytes before and after persistence, exact storage text and both hashes. Independent HTTP verification against the packaged v0.9.7 agent confirmed identical SQLite `profile_json` bytes, computed listing `profile_fp` hashes and process identities across Rust create and reopen, Hemlock takeover and Rust handback for those four cases. Independent key-case runs reproduced duplicate-key and escaped-NUL divergences. Independent packaged HTTP tests also confirmed exact SQLite `profile_json` bytes, matching listing hashes and same-process handoff in both creation directions for the four numeric rounding and cutover requests. Independent packaged HTTP tests characterized five raw JSON boundary requests at creation. The profile-nested extremes slice adds source-backed expectations for subnormal rounding, signed zero, maximum finite binary64 values and overflow. Independent full packaged v0.9.7 verification passed all 31 tests, confirming exact accepted-case storage/hashes and both-direction healthy handoffs, and the overflow error/launch divergence (Hemlock 400 after launch versus Rust 422 before launch). Generated corpus: `tests/gen_fingerprint_corpus.py` (seed 20261219) → `tests/fingerprint_generated.json`, 320 raw profiles varying every selected field except `binary`/`local_service` (fixed to `local`/`fake` so each launches; other values are refused before storage, see Engine inventory), outer null/missing/empty, nested null/empty, excluded fields, key order, unicode incl. astral and surrogate escapes, number spellings (-0, exponents, 2^53+1, 1e22, max finite). `FingerprintGeneratedRelease` creates each through both runtimes and compares status, error body, SQLite `profile_json` bytes and listing `profile_fp`: 304 accepted cases byte- and hash-equal. Decided: an object/array `__version` gets v0.9.7's exact 400 `Cannot bind value of type: object|array` (16 cases), but Rust refuses before launch where v0.9.7 has already spawned and leaves the process running. `generated_fingerprint_corpus_matches_recorded_v097` replays the recorded v0.9.7 bytes/hashes without the oracle. CP-side consumption is not part of this row. [Four-case verification](PROGRESS.md#rust-fingerprint-implementation) · [Key-case verification](PROGRESS.md#duplicate-and-escaped-nul-key-characterization) · [Numeric characterization](PROGRESS.md#numeric-rounding-and-exponent-cutovers) · [JSON boundary characterization](PROGRESS.md#raw-json-boundary-characterization) · [Nested numeric extremes](PROGRESS.md#profile-nested-numeric-extremes) |
| Agent database | `agent/services.hml::init_services_schema, init_agent_settings_schema`: `services` base ID/profile/model/PID/port/log/args/start columns plus nullable version/`profile_json`/GPU/split/stopped time/shared/VRAM fields, state default `running`, restart count default 0. The services table has no `profile_fp` column. Both agents compute the listing hash from `profile_json`. `agent_settings` holds string defaults, node ID, extra dirs and live snapshots. `transfers.hml::init_transfers_schema` adds `model_transfers`; `engine_common.hml::ensure_install_schema` creates `llama_cpp_installs`, `sd_cpp_installs`, `whisper_cpp_installs`, `piper_cpp_installs`. Agent boots with WAL, synchronous NORMAL, 5 s busy timeout and additive migrations. | **Ported**, [differential](PROGRESS.md#startup-database-and-http-envelope). `src/store.rs::migrate` runs v0.9.7's exact `services` CREATE and eleven ALTERs (only "duplicate column name" is ignored), `agent_settings` with the `auto_restart` seed, `model_transfers` + index and the four install tables, in the release's order, then the additive `rust_local_identity`; WAL, synchronous NORMAL, 5 s busy timeout; `node_id` setting recorded at boot. Fresh `sqlite_master` and rows equal the release's except the identity table (unit test + `AgentDatabaseRelease`). Fixtures from the actual SQL of v0.1.0, v0.5.0, v0.7.0, v0.8.0, v0.9.4, v0.9.7 and the previous Rust prototype (`tests/fixtures/agent_schema_history.json`) migrate idempotently, keeping an unknown column, whisper/piper history rows, settings, transfer and install rows. v0.9.7 → Rust → v0.9.7 → Rust handoff leaves identical dumps. `AgentDatabaseRobustnessRelease`: a garbage file makes both exit 1 without serving or rewriting it (`file is not a database`); a zero-length file, a v0.9.7 DB missing `services`, and a migration interrupted after four of the eleven ALTERs (with a history row) end in equal schema and rows; a WAL left by kill -9 (v0.9.7 or Rust writer, either reader) is recovered equally (the unflushed `auto_restart` write survives). No unsafe v0.9.7 behavior found, so no deviation. |
| Sequential takeover and rollback | `services.hml::spawn_local_service, process_alive, reconcile_services, terminate_verified` and `docs/operations.md` describe sessions surviving agent-only restart. Preserve the **same running workload process** across owner changes: service ID, PID/start identity, group/session, listener/endpoint, working configuration and durable row. In-agent LoRA proxies require rebinding; qualify the physical server separately. | **Ported (Linux)**, differential `TakeoverRelease` (7 tests) + unit `changed_boot_id_is_never_adopted_or_signaled`. Local + fake llama-server + fake sd-server at once, swapped v0.9.7→Rust→v0.9.7, Rust→v0.9.7→Rust and Rust→Rust (graceful and kill -9 with WAL): same ID, PID/start/PGID/SID, listing (alive, state, port, pid, profile_fp), durable row, direct traffic with no owner and after, no new spawn markers over several ticks, sentinel untouched, stop (group gone) and log tail after swap. Declaration edited between owners (both directions): adopted as-is, edit applies on next start only (equal). PID reuse (start ticks differ) and leader-gone: never adopted or signaled (`stale_identity_refuses_stop_before_changing_intent`, StopIntentRelease). Decided: Rust refuses to start while any same-UID process holds the agent DB open or the Rust lock is held (v0.9.7 has no owner lock and serves as a second writer); a backup restored over a live replacement lists the stale row identically, but v0.9.7 keeps respawning it onto the occupied port while Rust starts nothing. Reboot/namespace change only via the recorded boot ID (unit test); a real reboot is not exercised. Wrapper-exec takeover not separately exercised (launch covered by LocalLaunchEnvRelease). |
| Capability and platform safety | `agent/services.hml::host_has_proc, process_alive, terminate_verified` and `agent/sigmask.hml` show release process and signal behavior. Release packaging supports Linux x86-64 and macOS arm64. | **Partial** Linux; **absent** macOS process backend; **unverified** other Linux host/kernel/security combinations. `src/process.rs::Boot::read, Group::capture/signal/validate_legacy, spawn` rely on procfs, pidfds and group signaling. `ProcessCapabilities::preflight` checks procfs identity access and performs real pidfd group signal 0 against the verified leader of the agent's own group before startup side effects. Seccomp fixtures cover unsupported and denied operations. This check requires a live, visible group leader and leaves service-specific permissions and deployment host qualification open. Require identity-safe group operations on each supported backend without a bare-PID signaling fallback. Existing `abort_owned_launch` signals a negative PGID only for an unpublished, owned, unreaped child; review that cleanup independently from adopted-process signaling. |

## Control plane, UI, CLI and release

All rows below are **absent** from Rust. The reference routes are registered in `cp/cp.hml::main` (release lines 6671–6785). CP replacement follows agent compatibility.

| Surface | v0.9.7 contract and source | Completion gate |
| --- | --- | --- |
| Registry, startup and auth | `POST /register`, `GET /nodes`, `PATCH /api/nodes/{id}`, node-scoped `/api/nodes/{id}/llama_cpp/{action}` and `/auto-restart`. `handle_register` requires ID/hostname, validates advertised LAN HTTP(S) address, refreshes inventory and samples, retains operator active/disabled/draining state. 90 s stale default gates placement (`node_is_live`), independently of persisted state. `main, cp_auth_check, cp_*_json, cp_get*`: bind `0.0.0.0:8765`, CWD DB unless configured, public health/static, opt-in read/inference auth flags, bearer/body auth on writes and unscoped routes (including GET `/services` and MCP); agent proxies preserve timeouts and status/body. | Compare old/new peers with and without secret, per-route scopes, lifecycle state surviving heartbeat, timeout/staleness, address validation and actual version/update indicators. Verify per-node settings and installed runtime work with a v0.9.7 agent. Node CP install proxy is for llama.cpp; four install APIs live on the agent. |
| Profiles, aliases, pins and placement | GET/POST `/api/profiles`, GET/PUT/DELETE `/api/profiles/{name}`, GET/PUT `/api/profile-aliases`, DELETE `/api/profile-aliases/{alias}`. Seed defaults without overwriting user edits, version profile updates, resolve aliases at routing time. `POST /services` and `POST /api/placement_preview`: `validate_profile, pin_error, handle_spawn_proxy, pick_placement*, find_shared_join, pick_port`. Explicit placement and `ignore_pin` can override stored pin; implicit unavailable pin returns 503; device mode (auto/cpu/gpu), model override/alias/default, shared joins, CPU/GPU capacity and tensor splits affect placement. Port selection probes the owning agent for conflicts. | Compare CRUD/versioning, pin precedence including overrides, alias collisions, local declarations per node, explicit/default model, explicit and auto GPU/CPU selection, insufficient capacity, occupied ports and returned `node_id/placed_by/gpus/device`. Keep operator override semantics with Rust agents. The [packaged CP preview](PROGRESS.md#packaged-cp-hardware-registration) checked one local profile against changing injected free VRAM without launching a service. |
| Services and routing | GET `/services` fans out and retains cached rows tagged stale with unreachable/stale headers. POST `/services/stop`, POST `/unmanaged/kill`, GET `/services/log/{id}` proxy to owner. The packaged stop proxy sends only `id` plus optional CP authentication. It drops `grace_s` and `report`. GET `/resolve/{profile-or-alias}` returns direct host/port/base URL. GET `/api/ready/{profile-or-alias}` probes workload. `/v1/llama/{profile}/{suffix}` resolves, auto-spawns (including pinned/local and shared joins), waits on cold start, and forwards buffered JSON or SSE (600 s inference request timeout). See `collect_services, handle_list_services, handle_stop_proxy, find_service_for_profile, auto_spawn*, handle_llama_proxy` and `cp/http_server.hml::write_response`. | [Grace forwarding](PROGRESS.md#independent-cp-stop-review) passed independent review. The subsequent [stop deadline change](PROGRESS.md#cp-stop-rpc-timeout) has local loopback evidence only. Compare stale vs live routing through agent outage, cold-start contention, ready phases, no-spawn resolve, direct bind/port continuity, stop replies, log content type, buffered/streaming status and chunk ordering/disconnect/backpressure, with isolated upstreams. General binary/multipart proxying is outside the observed v0.9.7 proxy contract. |
| Layout planning and apply | GET `/api/layout`, POST `/api/layout/plan`, POST `/api/layout/apply`, GET `/api/layout/runs/{id}` (empty suffix lists recent runs). `cp/layout.hml::merge_patch, validate_layout_request, plan_layout`; `cp/cp.hml::layout_snapshot, layout_build, layout_apply_task, layout_rollback`. Desired profiles/node/GPU/port, optional profile patch, pins and `keep_unlisted` (default true), 512 MB margin. Uses observed plus estimated VRAM/startup, shared physical units and fixed/unmanaged usage. Orders make-before-break, break-before-make and parked moves, reports infeasible diagnostics/downtime, verifies stop/ready and measured capacity, replans and rolls back on failure. Apply requires confirmation, records run and results, returns 202 if still running, 409 for busy/failure or rollback, commits eligible pins/patches on convergence. | Golden cases for no-op, infeasible, version/fingerprint changes, port swap, cross-node move, shared reload, capacity bound at each step, stale/unreachable inputs, pin/unpin, retry/idempotency and rollback after injected failure. Exercise apply contention and CP crash/resume semantics with synthetic state. |
| Models, transfers and discovery | GET `/api/catalog`, `/api/transfers`; POST `/models/distribute`, `/models/delete`, `/api/scan-dirs`, `/models/pull_hf`, `/api/hf/{search,files,card,discover}`. `catalog_grouped, known_sources_for, handle_distribute, aggregated_transfers, handle_hf_*` group catalog across nodes, select valid sources/targets, fan out jobs, cache parsed cards/image references and filter discovery by configured authors. | Compare aggregation, source validation, quotas/partial outcomes, model aliases, missing models, scan-dir editing and errors with fake peers and mock HF. |
| Observability and bench | GET `/healthz`, `/metrics`, `/api/state`, `/events`, `/api/capabilities`, `/api/config`; GET/PUT `/api/settings`; POST/GET `/api/bench`, GET `/api/bench/{id}`. `handle_metrics, events_snapshot, handle_events, seed_default_settings, bench_task, reap_stale_bench_runs`: build/version, fleet and time-series telemetry, SSE refresh, tunable backup/discovery settings, target/profile build benchmark with readiness, repetitions/medians and cleanup; interrupted runs get recovery handling. | Compare wire payloads, metric names/labels, SSE refresh/reconnect, config/auth visibility, backup defaults and retention, bench success/error/cleanup, and timeouts. |
| Dashboard and assets | GET `/`, `/catalog`, `/transfers`, `/profiles`, `/bench`, `/utilities`, `/deploy`, `/settings`; GET `/assets/{styles.css,dashboard.js,logo.svg}`; GET `/ui/{nodes,services,layout,profiles,capabilities,catalog,bench,transfers,missing,stats}`. `cp/dashboard.hml`, `cp/embedded_assets.hml`, `dashboard/*`, `assets/logo.svg`, `scripts/embed_assets.sh` supply the in-binary shells and fragments. UI covers stale/failed nodes and services, resource charts, profile wizard/edit, deployment/placement preview, layout, model catalog/transfers, runtime and settings controls, log and bench views. | Exercise browser flows (including read protection and injected bearer deployment), markup escaping, static content types/paths, refresh and SSE, failure visibility and generated asset reproducibility. Test the packaged CP without source files. |
| MCP | POST `/mcp` buffered JSON-RPC initialize, ping, tool discovery/calls and notifications. GET returns 405 with `Allow: POST` after auth. `cp/mcp.hml::mcp_handle, mcp_dispatch`, `cp/cp.hml::mcp_tools, mcp_invoke` expose `list_nodes, list_services, list_profiles, list_catalog, fleet_status, resolve_profile, spawn_service, stop_service, get_layout, plan_layout, apply_layout, get_layout_run` on existing handlers. | Compare protocol negotiation, notifications, schemas, status/errors, auth and apply confirmation; replay an actual client exchange offline. |
| CP persistence and rollback | `cp/cp.hml::init_db` owns nodes, node models/samples/unmanaged/cache, profiles/aliases, VRAM measurements, layout/bench runs, HF card cache and CP settings. Additive columns/default seeding, WAL with 5 s busy timeout and NORMAL sync, `db_backup_loop` uses `VACUUM INTO` and retention (off by default); shutdown attempts `wal_checkpoint(TRUNCATE)`. See `docs/operations.md` for sidecar handling. | Round-trip copied synthetic legacy/current DBs through both implementations including WAL recovery, backups and restore, settings and pins, timestamps/versioning and pending jobs. Keep workload endpoints available during CP-only upgrade/rollback. |
| Inspect CLI and GGUF | `cp/inspect.hml::main` prints usage or GGUF header/name/arch/file size/tensors, trained vs corrected context and model shape, KV bytes/token and max contexts on common cards for q4_0/f16. `cp/gguf.hml` is also the catalog/planner metadata and sizing contract. | **Ported (Linux CLI)** ([evidence](PROGRESS.md#inspect-cli-and-engine-inventory-close-out)). `witchgrid-inspect` (`src/bin/witchgrid-inspect.rs`) runs `src/catalog/inspect.rs`. It reads GGUF the way the release does: short reads fail only when a missing byte is indexed (`Buffer index N out of bounds (length N)`), type tags and versions of 2^31 or more fail the `i32` conversion, lengths are checked as signed values, strings are Latin-1 with NULs dropped, and a later key wins unless it is an array or a dropped long string. The pure estimators `kv_bytes_per_elem`, `kv_per_token_bytes`, `claimed_context`, `safe_context` (Mistral-Nemo llama/1024000→131072) and `max_context_tokens` live in the library for CP reuse. They follow Hemlock's semantics: `/` always divides as f64, the checked `i64` conversion uses the runtime's NaN/Infinity/range messages, `f64(string)` parses like the runtime (`strtoll` base 0 or `strtod`), floats print as `%.15g` plus `.0`, and error buffers are 512/1024 bytes. `tests/inspect_parity.py` compares stdout, stderr and exit status exactly against the pinned v0.9.7 `witchgrid-inspect` (SHA-256 `386f5fec…3ea63`). It covers 434 generated byte fixtures: several archs, the override and its near misses, sparse 26–100 GB files where nothing or only some cards fit, every metadata value type for the shape, context and name keys, GQA/MHA and odd, zero or negative heads, string-typed numbers including NaN/Infinity/out-of-range contexts, all header and structure errors, hostile counts and lengths up to u64 max, nesting depth, short trailing values the release accepts, and every truncation offset. It also covers the command line: usage (exit 0), extra arguments, missing, dangling, empty, relative and non-UTF-8 paths, a directory, `/dev/null`, a socket, an unreadable file and the 511-byte truncation of path errors. `recorded_v097_outputs_replay` replays the 431 recorded outputs under `cargo test` without the oracle. Decided deviations, asserted on both sides: Rust refuses a FIFO (the release blocks in `open`), and refuses any key or string value over 256 KiB, or more than 4 MiB of them in one file (the release builds strings in quadratic time: about 1 s at 256 KiB, over 20 s at 1 MiB, hours at its 64 MiB cap). Rust reads the metadata twice, once for the architecture and once for the seven printed keys, so a file rewritten between the passes can differ. Not covered: `estimate_vram_mb` and `estimate_vram_from_ingredients` (CP placement), and macOS. Open catalog finding: the release accepts a short trailing f32/f64, a scalar array or a string body at EOF, but `src/catalog/gguf.rs` treats it as truncation. Not changed here. |
| Install, upgrade and supported targets | `.github/workflows/build.yml` builds agent/CP/inspect with Hemlock 2.16.0, stages Linux x86-64 (Ubuntu 22.04/glibc 2.35 floor) and macOS arm64 assets and `SHA256SUMS`. `docs/operations.md` and `scripts/witchgrid-cp.service` cover SQLite/runtime deps, env launchers, DB/model dirs, atomically replacing binaries with backups and recovering on restart. Linux systemd including user agents (`KillMode=process`) and pm2 (`--no-treekill`), macOS launchd (`AbandonProcessGroup=true`) preserve inference across agent-only restarts. | Build/test/install all three on both targets with clean package/dependency checks and reproducible checksums. Qualify process identity and recovery on each target and the Linux distro/kernel/glibc/policy combinations claimed (the prototype's upstream 6.9 group-signal floor alone cannot preserve the Ubuntu 22.04 platform promise). Test service-manager shutdown, reboot, same-process handoff, upgrades, backup/restore and rollback with scratch data. Review MSRV, licenses and dependencies before release. |

## Observed mismatches and decisions

- **CP stop grace.** The [reviewed Hemlock correction](PROGRESS.md#independent-cp-stop-review) forwards finite, nonnegative numeric `grace_s`. Omission, null, negatives and invalid types leave grace to the agent. Both CPs drop `report`. For an explicit override, the [working proxy](../cp/cp.hml#L2917) now uses a [separate deadline](PROGRESS.md#cp-stop-rpc-timeout) for one curl POST. Layout and the shared 60 s budget are unchanged. Rust CP remains absent.
- **Stop and process ownership.** The packaged CP dropped grace and the Rust agent escalated at its 10 s default. The packaged agent’s independent watchdog remains a separate issue. Hemlock's leader-based local liveness, numeric PID fallback, shortened TERM grace and retry policy differ from Rust's identity checks and bounded wait. Handle PID reuse and lost leaders safely. Retries after a 202 are retired (repeat → 404 as v0.9.7) and escalation runs on watchdog ticks for verified groups; timeouts are decided in the Stop row. Juno's reported long-lived sd helper zombie is an operational observation.
- **Open decision on long drains.** With one-second heartbeats, a 120 s grace and an 18 s fake drain, the [packaged watchdog](PROGRESS.md#repeated-stop-during-a-watchdog-tick) logged group SIGKILL at 15 s. The first request reported `gone: true, killed: false` without a completed drain. Rust kept the original grace and finished the drain with heartbeats active. Preserve that safety difference pending a decision on escalation and reporting.
- **Pin and validation rules (updated 2026-12-19, Oxana).** Agent create now ignores `profile.pin` and trusts the resolved port/GPUs like v0.9.7 (pins apply at CP placement and in agent recovery); the unique-profile-name refusal is gone, so two starts of one profile on distinct ports succeed. Remaining decided create/declaration differences (port held or below 1024 refused before launch, symlinked declarations refused, spawn-time directory trust, failed publication kills the group) are asserted in `ServiceCreateListRelease`/`LocalDeclarationRelease`; explicit `WITCHGRID_SHARED_SECRET` in a declaration's env is accepted like the release.
- **Local service lifecycle (2026-12-19, Oxana).** Stop payloads, reports and repeat stops now equal v0.9.7; escalation of lingering stopped groups moved from the retired retry-after-202 to the watchdog tick (verified groups only, never a bare PID/PGID). Decided and asserted differences for create, launch, settings/logs and stop are listed in their rows above; the stuck-group 202 + tick escalation path is asserted in `StopStuckGroupRelease`. [Summary](PROGRESS.md#local-service-lifecycle)
- **Stale state and version reporting.** Juno reported stale registry entries labeled active and missing version-skew visibility. Release source deliberately keeps administrative state separate from last-seen eligibility; `cp/dashboard.hml::render_nodes` already shows stale age and version drift/update hints. Verify both API and UI with stale and old peers before deciding on additional signaling. The schneewolf agent service-manager observation is unverified and is outside source evidence.
- **Advisory memory and proxy scope.** Declaration `vram_mb` guides placement. The release measures observed usage separately; it does not enforce a workload memory limit. Juno's WAN overrun motivates sizing/observability tests. The CP inference route is JSON-oriented with SSE; retain direct endpoint access for other protocols. Broader proxying and the whisper/piper spawn repair each need explicit product decisions.
- **Backward compatibility and hardening.** Decide v0.9.2 inclusion, unsupported platform behavior and any wire/schema corrections before calling the release a replacement. Record approved deviations with an owner and regression evidence.
- **JSON write admission.** Nina, relayed by Juno on 2026-12-15 at 06:20 EST, approved rejecting duplicate decoded object keys and keys containing NUL anywhere in a new JSON write with HTTP 422. For `POST /services`, `POST /services/stop` and `PUT /settings`, this includes nested objects, arrays and ignored fields. Malformed JSON returns HTTP 400. Lone surrogates and binary64 overflow return HTTP 4xx. The tested profile-value forms return 422 and the tested top-level overflow returns 400. Validation runs before the write handler. [Status cases and test results](PROGRESS.md#approved-json-admission-and-legacy-fingerprints)
- **Legacy listing fingerprints.** Rust derives the hash from the stored JSON text. It truncates keys at the first NUL, selects the first value for a shaping field, and emits every sorted occurrence of a nested key using that key's first value. The earlier sandbox hit `EPERM` on loopback. The independent packaged v0.9.7 run passed all 17 Python tests, confirming unchanged listing hashes, SQLite profile bytes and process identity for the covered legacy handoffs. [Independent commands and log](PROGRESS.md#independent-key-policy-verification)
- **Legacy operational fields.** Characterization found that Rust hid live rows with a duplicate `binary` or escaped-NUL `local_service` key and returned HTTP 400 on stop. Compatible decoding enables healthy listing, adoption, same-process handback and verified stop for both collisions. The supervisor's independent run passed fmt, strict offline Clippy, 15 unit and 4 preflight tests, the offline locked build and all 20 sanitized Python tests against pinned packaged v0.9.7 (92.099 seconds, exit 0), superseding the sandbox `EPERM`. The handoffs preserved exact SQLite profile bytes, hash, service ID, endpoint and process identities with zero extra launches. [Characterization](PROGRESS.md#legacy-operational-key-collisions) · [Independent verification](PROGRESS.md#legacy-operational-decoding)
- **Legacy operational recovery.** Boot and watchdog now recover verified-gone duplicate `binary` and escaped-NUL `local_service` rows. With auto-restart on, replacement preserves the operational entries in order, including the duplicate values, and truncates the escaped-NUL key to `local_service`. Rust prunes the old row in the transaction that publishes the replacement and its identity. With auto-restart off, Rust retains the row as dead with its original bytes and placement and launches nothing. Independent fmt, strict offline Clippy, 16 Rust unit + 4 preflight tests, locked build, and all 25 packaged v0.9.7 Python tests passed (193.040 seconds, exit 0), including both operational cases at boot/watchdog with auto-restart on/off. [Implementation and verification](PROGRESS.md#legacy-operational-recovery-parity)
- **Boot orphans, pruning and the LoRA pin (2026-12-19, Oxana).** Rust adopts an orphan only when argv[0] is the agent's resolved engine binary, `/proc/<pid>/exe` is that file, all four UIDs match, and launch verification (session leader, argv/env/cwd, listener) passes. v0.9.7 matches the engine name anywhere in argv[0] and adopts a second build at another path. PIDs with a recorded identity or held group count as tracked, so an in-flight stop is never re-adopted. A stopped row stays while its stop or group is live, at any age; v0.9.7 deletes it after 3600 s. Rust leaves whisper/piper/unknown-binary rows alone instead of reaping or respawning them. The shared-LoRA member proxy fails closed: a generation body it cannot pin (not a UTF-8 JSON object, unparseable) gets a 400 and nothing goes upstream, where v0.9.7 forwards it unpinned and a member could select another member's adapter. Each difference is asserted in `BootOrphanRelease` / `SharedLoraProxyRelease` or the unit tests.
- **Live inventory and unmanaged kill (2026-12-19, Oxana).** Collector failures: where v0.9.7's unguarded probes throw (malformed `nvidia-smi`/`rocm-smi` numbers, malformed `df` numbers, failed RAM read, malformed unmanaged-query PIDs) it exits 1 at boot and its heartbeat task dies silently later (observed and asserted for malformed `nvidia-smi` numbers in `InventoryCollectorCrashRelease`; the others by source reading). A malformed compute-app query is caught by `measure_vram` in both (empty measurement); Rust registers anyway with RAM 0, that vendor without cards (AMD still numbered after parsed NVIDIA rows), that disk skipped, `unmanaged_processes` `[]`, or the empty measurement, and logs `[hardware]/[inventory] degraded`. Rust bounds every probe command to 2 s and 64 KiB stdout (v0.9.7 waits and reads without limit); a non-UTF-8 cmdline is decoded lossily (v0.9.7 emits invalid JSON); `PATH` lookup skips relative/empty entries; no `system_profiler`/Metal fallback on Linux; CPU temperature is read from sysfs natively (v0.9.7 needs `sh` and `cat` on `PATH`, else null); `GET /vram` reads no RAM. Kill: v0.9.7 refuses only a running row's own PID and answers 200 even when `kill` fails (EPERM/ESRCH observed as 200; its 502 path was never reached); Rust also refuses (409, same body) every PID of a row in any state and every group member/descendant of a running row (asserted for a local worker), refuses another user's process with 403, and signals through a pidfd re-verified against the `/proc` entry so a recycled PID is never hit. Measurement keeps v0.9.7's lingering predicates (attribution only); a row without a TEXT id or with an out-of-range pid/port is skipped.
- **Startup, database and HTTP envelope (2026-12-19, Oxana).** Matched: env names/defaults, exit 1 on missing URLs or unparseable numbers, DB schema text/order/pragmas, `401 OK`, error texts, 500 `{"error":"internal"}`. Decided and asserted (`StartupConfigRelease`, `AgentDatabaseRelease`, `HttpEnvelopeRelease`): relative paths reported absolute; non-IP host, out-of-range port, heartbeat ≤ 0 and non-`http://` CP URL exit 1 at startup; Rust's `rust-agent.lock` and `rust_local_identity` are its only additions; only a "duplicate column name" ALTER failure is ignored; Hyper `Date` kept and HEAD bodies suppressed (RFC 9110); bounded headers (431), strict Content-Length (400), chunked decoded, 2 MiB JSON cap, truncated or abandoned bodies never applied (v0.9.7 applies the prefix of one read); 415 without a JSON content type kept (the CP always sends one). Member proxies still bind the agent host (v0.9.7: always `0.0.0.0`).

- **Takeover (2026-12-19).** Rust refuses to start (exit 1, 409 message) while the Rust lock is held or any same-UID process holds `witchgrid-agent.db` open; v0.9.7 takes no lock and runs as a second writer. After a DB backup is restored over a live replacement, v0.9.7 crash-loops respawns of the stale row onto the occupied port; Rust starts nothing. Both asserted in `TakeoverRelease`.

- **Structured `__version` (2026-12-20).** v0.9.7 binds `__version` as `profile_version`; an object/array fails that bind with 400 `Cannot bind value of type: …` after the process was spawned (left running, unpublished). Rust returns the same status and body before launch. Asserted in `FingerprintGeneratedRelease` (launch counts) and `structured_version_gets_the_release_bind_error_before_launch`. Scalars now match: Rust binds a string as TEXT, a float as REAL, a bool as 0/1 and null/missing as NULL (the INTEGER column affinity turns `"7"`, `3.0`, `1e3` into integers), echoes the profile value in the create response (floats in Hemlock spelling) and lists the column as stored; `VersionScalarRelease` compares status, created and listed `profile_version` (number spelling and kind kept) and the column type and quoted bytes for 13 cases, and unit `version_scalars_store_echo_and_list_like_the_release` pins them offline. Not covered: floats outside i64 or needing an exponent (Hemlock prints `1e+20`, Rust `1e20`).

## Existing tests and gaps

The independent projection run passed formatting, strict offline Clippy, 20 unit and 4 preflight tests, the locked offline build and all 35 Python tests against checksum-pinned packaged v0.9.7 (403.862 seconds, exit 0). Both agents stored the exact expected bytes and listed the source-derived hashes for the baseline, omissions and all-fields cases. For `intent.nested.keys`, both returned 201 on `POST /services`. Hemlock returned 500 with `{"error":"internal"}` on `GET /services`, while Rust returned 200 with `profile_fp` `753301634c15da41`. Exact SQLite bytes and live-worker checks passed on both agents. [Independent projection verification](PROGRESS.md#independent-projection-verification)

The three-request string-value slice covers escaped controls with an embedded NUL, Unicode encoding boundaries, and one literal U+001F byte in a value. Socket-free probes matched exact stored text and fingerprints for both engines on the two valid requests. The compiled Hemlock source accepted literal U+001F and stored it as `\u001f`. Rust's extractor returned an exact 400 error for the raw request and Rust computed the same listing fingerprint from the escaped stored text. The sandbox run hit `EPERM` before startup; independent full checksum-pinned packaged v0.9.7 verification subsequently passed all 33 tests (388.898 seconds), plus fmt, strict offline Clippy, 18 unit and 4 preflight tests and the locked build. Exact storage, fingerprints, raw-control errors and healthy same-process handoffs passed; production behavior is unchanged. [String-value corpus and evidence](PROGRESS.md#profile-string-values)

The pre-fix independent recovery characterization passed all 24 tests in the sanitized packaged v0.9.7 suite (169.758 seconds, exit 0), including all 16 boot and watchdog subcases. It recorded a duplicate-pin difference in placement, persisted bytes and prior-row pruning. The updated oracle requires release agreement in those checks and covers retirement with auto-restart off. The subsequent independent run verified those assertions in the 26-test packaged suite. [Characterization](PROGRESS.md#legacy-collision-crash-recovery) · [Duplicate-pin recovery](PROGRESS.md#legacy-duplicate-pin-recovery)

The independent 27-test packaged v0.9.7 characterization confirmed healthy handoff for all four legacy pin shapes, three boot recovery mismatches for nested keys and boot agreement for the top-level escaped-NUL `pin`. Rust now selects the first nested member after truncating keys at NUL, preserves pin member order when serializing a replacement, and retires the predecessor row and identity in the replacement transaction. The corrected fixture checks that disabling auto-restart preserves the exact pre-crash identity set, including the identity recorded during healthy Rust adoption. The independent retirement run passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (18 unit and 4 preflight), `cargo build --offline --locked`, and the full checksum-pinned packaged suite (28 tests in 354.207 seconds, exit 0). All 32 nested-pin recovery subcases reached their final launch and history assertions. [Characterization](PROGRESS.md#nested-pin-fields-and-escaped-nul-keys) · [Retirement verification](PROGRESS.md#nested-legacy-pin-recovery-parity) · [Independent log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-nested-pin-retirement-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-nested-pin-retirement-independent.rc)

Before the Rust fingerprint implementation, the independent fingerprint review passed all 9 Python tests, including both handoffs, and all 13 Rust tests. `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (sanitized `HOME` with explicit `CARGO_HOME` and `RUSTUP_HOME`) and `cargo build --offline --locked` all exited 0. [Independent review log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-independent.log)

The code-agent implementation run passed the five socket-free Python tests. The full run exited 1 with five passed and five socket errors. The fake CP's first loopback socket failed with `EPERM` before either agent started in those five cases. [Sandbox results](PROGRESS.md#rust-fingerprint-implementation)

Independent post-implementation review on 2026-12-13 passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, sanitized `cargo test --offline` (15 passed), `cargo build --offline --locked`, and the sanitized Python suite (10 passed) against the checksum-pinned packaged v0.9.7 agent. The run verified the HTTP corpus handoff that the sandbox blocked. [Independent review log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-compat-independent.log)

The supervisor's independent key-case review on 2026-12-13 exited 0 with 15 Rust tests and 12 Python tests passing against the checksum-pinned packaged v0.9.7 agent. Hemlock accepted duplicate `profile_name` with HTTP 201 and used the first value. Rust returned 422. The listing hash changed at takeover and reverted at handback for the Hemlock-created duplicate profile key and for escaped NUL key collisions created by either engine. Exact SQLite profile bytes and leader and worker identities stayed the same across each handoff. The earlier sandbox run exited 1 (5 passed, 7 errors) after the fake CP's first loopback socket failed with `EPERM` before either agent started in the affected cases. [Hashes and run commands](PROGRESS.md#duplicate-and-escaped-nul-key-characterization)

The independent numeric review passed formatting, strict Clippy, all 15 Rust tests, the offline locked build and all 14 Python tests against the checksum-pinned packaged v0.9.7 agent. Each of the four raw requests returned HTTP 201 at create and HTTP 200 on listing at every phase in Hemlock → Rust → Hemlock and Rust → Hemlock → Rust. In both directions, every case kept the same SQLite `profile_json` bytes, computed listing hash, service ID, live endpoint, and leader and worker PID, process group, session and start ticks across the owner swaps. The run supersedes the earlier sandbox result. That run verified the binary checksum and exited 1 with five passes and nine `EPERM` errors opening the fake CP loopback socket. Neither numeric scenario reached agent startup. [Numeric corpus and run details](PROGRESS.md#numeric-rounding-and-exponent-cutovers)

The lifecycle handoff tests compare selected HTTP listing fields, process identity, live direct endpoint/configuration and durable service columns (excluding refreshed VRAM observations). They exercise a single fake declaration/shape per scenario. The [isolated stop comparison](PROGRESS.md#cp-stop-rpc-timeout) has independent evidence. The [packaged CP restart case](PROGRESS.md#packaged-cp-outage-and-restart) has independent evidence from the original fixture, with one unresolved initial 409 and six passes. Independent loopback qualification of the port reservation correction passed five runs; the historical failure remains unexplained. Wider CP integration, exhaustive wire compatibility, DB migration, engine and platform parity remain open. [Verification history](PROGRESS.md)

| Suite and command | Existing coverage |
| --- | --- |
| From `rust-agent/`: `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test`, `cargo build --locked` | `src/process.rs`: `proc_stat_with_difficult_process_name`. `src/supervisor_tests.rs`: `declaration_validation_and_unsupported_engine`, `decimal_zero_gpu_layers_hides_unpinned_gpus`, `graceful_stop_drains_the_descendant_and_leaves_the_other_group_alive`, `stale_identity_refuses_stop_before_changing_intent`, `boot_recovers_pin_and_watchdog_parks_repeated_failed_launches`, `boot_recovers_persisted_placement_when_pin_names_another_node`, `immediate_exec_failure_does_not_publish_a_service`, `rust_reopens_active_service_with_the_same_persisted_identity`. `tests/preflight.rs` covers unsupported pidfd operations and denied group signaling and procfs access before startup side effects. |
| `cargo test --offline auth::` and sanitized `/usr/bin/python3 -I tests/hemlock_parity.py InboundAuthRelease` | Check disabled and enabled access, public health, header and JSON fallback, character bounds, query denial, exact challenges, write admission, denied side effects and credential exposure against private fixtures. The [verification record](PROGRESS.md#inbound-shared-secret-authentication) separates packaged HTTP observations from complete-body source checks. |
| Sanitized `tests/hemlock_parity.py HealthzRelease` | [Raw HTTP/1.1 checks](PROGRESS.md#agent-healthz-http-dispatch) against packaged v0.9.7 and Rust cover a valid bearer, empty and populated queries, seven method misses, status lines, header sets, body bytes and EOF. Existing `InboundAuthRelease` tests cover the other public GET auth cases. |
| `cargo test config:: store::` and sanitized `tests/hemlock_parity.py StartupConfigRelease AgentDatabaseRelease HttpEnvelopeRelease` | [Config resolution, schema migration from every release fixture, and 14 differential tests](PROGRESS.md#startup-database-and-http-envelope) against pinned v0.9.7: env defaults in a private user/net/mount namespace, exit statuses, DB dumps and handoffs, 401/error texts, header/body framing, disconnects and concurrency. |
| `cargo test registration::` and sanitized `tests/hemlock_parity.py BootRegistrationRelease` | The socket-free test checks the loopback origin restriction. The packaged fixture targets the exact envelope, credentials on/off, settings across boots, public fields and nonfatal failures. Rust cases also cover invalid credentials, redirect refusal and timeout. [Independent verification on 2026-12-16](PROGRESS.md#outbound-boot-registration) passed all four boot tests in the full sanitized v0.9.7 oracle suite (45 passed in 414.853 s). |
| `cargo test --offline registration::` and sanitized `tests/hemlock_parity.py HeartbeatRegistrationRelease` | Rust checks the default, interval validation and loopback URL rules. The packaged differential passed repeated auth, fresh settings/declarations on the next tick, and fake CP transport outage and recovery with service ownership preserved. The Rust-only stalled heartbeat case passed timeout and HTTP/supervisor availability checks. The [independent full run](PROGRESS.md#independent-heartbeat-verification) passed 51 tests in 596.596 s. |
| Sanitized `tests/hemlock_parity.py OracleValidation SettingsHandoffRelease` | The independent run passed all five tests in 6.692 s against pinned packaged v0.9.7, covering three oracle checks and both sequential settings handoffs. [Independent verification](PROGRESS.md#settings-persistence-across-sequential-owners) |
| Sanitized `tests/hemlock_parity.py OracleValidation SettingsDispatchRelease SettingsHandoffRelease InboundAuthRelease` | [All 12 passed](PROGRESS.md#agent-settings-http-dispatch) against pinned packaged v0.9.7. Raw HTTP/1.1 checks cover unset, empty and enabled secrets, dispatch before auth and extraction, exact headers and bytes, EOF and unchanged SQLite state after misses. |
| Sanitized `tests/hemlock_parity.py OracleValidation PortCheckRelease SettingsDispatchRelease` | [Nine tests passed](PROGRESS.md#agent-port_check-http-dispatch) against checksum-pinned packaged v0.9.7. The port test checks bare POST, empty and populated queries, eight method misses, auth order, headers, bytes and EOF with the secret unset, empty and enabled. Separate bind traces showed only the four expected probes per agent across those modes. |
| Sanitized `tests/hemlock_parity.py OracleValidation LocalServicesDispatchRelease` | [Packaged v0.9.7 and Rust](PROGRESS.md#agent-local-services-http-dispatch) passed 78 raw requests each across unset, empty and enabled secrets. Tests pin the response bytes, headers and EOF for bare GET, query misses and eight other methods. Traces showed ten opens of the private declaration per agent, matching the ten authorized GETs. |
| Sanitized `tests/hemlock_parity.py OracleValidation ServicesDispatchRelease` | [Packaged v0.9.7 and Rust](PROGRESS.md#agent-services-http-dispatch) passed 112 raw requests each with the secret unset, empty and enabled. Tests check GET and non-launching POST, auth before write extraction, query and method misses, exact headers and bodies through EOF, and empty private service tables before and after. |
| Sanitized `tests/hemlock_parity.py OracleValidation StopDispatchRelease` | [Packaged v0.9.7 and Rust](PROGRESS.md#agent-stop-http-dispatch) passed 85 raw requests each across unset, empty and enabled secrets. Tests use empty private service tables and a nonexistent ID to check bare POST auth, query and method misses, exact headers and bodies through EOF. |
| Sanitized `tests/hemlock_parity.py OracleValidation LongGraceRelease StopDispatchRelease ReleaseParity` | [Repeated stop](PROGRESS.md#repeated-stop-during-a-watchdog-tick) checks a zero-grace retry during a five-second drain, both response timings, stopped intent, process and group identity, heartbeat progress and cleanup without respawn. The [same-port start](PROGRESS.md#same-port-start-during-a-watchdog-tick) checks launch counts and reuse by a distinct profile after cleanup. The Rust unit test invokes reconcile explicitly and checks reservation without a listener, including after group exit before stop completion. |
| Sanitized `tests/run_inventory_source.py` with the pinned compiler and `--compute-apps-only` plus Cargo’s `tests/inventory.rs` executable | The [compute-app parser](PROGRESS.md#standalone-nvidia-compute-app-parser) and [Linux command adapter](PROGRESS.md#standalone-linux-nvidia-compute-app-command-adapter) matched the unmodified v0.9.7 probe on 13 arrays and seven exceptions. The tests check the exact query and invocation count, missing and nonzero commands, malformed rows, UUID lookup, octal and overflow. |
| Sanitized `tests/run_unmanaged_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | The [unmanaged parser](PROGRESS.md#standalone-nvidia-unmanaged-process-parser) and [Linux query adapter](PROGRESS.md#standalone-linux-nvidia-unmanaged-query-adapter) matched seven batches (12 rows) and seven exceptions from extracted v0.9.7 code with injected query and PID metadata. Hemlock reported a circular reference for repeated PIDs sharing a ports array. Rows were serialized individually after the batch returned. The later fixture-only batch differential below covers whole-array observations. Full-probe and registration serialization remain unverified. |
| Sanitized `tests/run_inventory_source.py` with the pinned compiler and `--ports-only` plus Cargo’s `tests/inventory.rs` executable | The [listening port parser](PROGRESS.md#standalone-listening-port-parser) and [Linux command adapter](PROGRESS.md#standalone-linux-listening-port-command-adapter) matched ten maps and two conversion exceptions from v0.9.7 `hardware.hml` lines 335–397. The source uses an in-memory command stub. The Rust comparison uses private fake executables to verify exact argv, one invocation and identical maps or typed parser errors. No socket or process inventory is collected by this comparison. |
| Sanitized `tests/run_cmdline_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [15 private byte cases](PROGRESS.md#standalone-command-line-byte-parser) matched extracted v0.9.7 `read_cmdline` with only its file path redirected. The comparison observes raw Hemlock string bytes, including malformed UTF-8. The [reader differential](PROGRESS.md#standalone-linux-command-line-file-reader) also uses the same private files and two limit fixtures to examine an intentional Rust overflow refusal. Live process metadata remains outside this evidence. |
| Sanitized `tests/run_process_metadata_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | The [metadata adapter](PROGRESS.md#fixture-only-per-pid-metadata-adapter) compares actual v0.9.7 `read_cmdline`, port helpers and `probe_unmanaged_procs` with file-to-metadata-to-individual-row Rust serialization. Nine of 13 file cases match row bytes exactly. Three malformed command lines retain their post-parser bytes in typed Rust errors, and one 65,537-byte file is explicitly refused. Listening ports and owner results are injected. |
| Sanitized `tests/run_unmanaged_batch_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Private per-PID batch composition](PROGRESS.md#fixture-only-unmanaged-batch-composition) exercises the pinned reader, port helpers and unmanaged probe with injected query, ports and owners. The actual whole-array serializer and independent row byte observations cover distinct and repeated PIDs, including the source circular-reference cases. Unsupported text and overflow remain typed Rust refusals. |
| Sanitized `tests/run_owner_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | The [owner-query adapter](PROGRESS.md#standalone-linux-owner-query-adapter) exercises actual v0.9.7 owner conversion with a private fake stat via Hemlock's process runtime and compares Rust owner name bytes and UID. Capture limits, deadlines and invalid UTF-8 are explicit prototype refusals. |
| Sanitized `tests/run_acquisition_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Fixture-only acquisition](PROGRESS.md#fixture-only-unmanaged-inventory-acquisition) checks the actual extracted listening-port and unmanaged probes, real Hemlock command execution restricted to private fake commands, private cmdline files and full-array/individual-row serialization. The fixture checks command ordering, selected PID acquisition, exact argument vectors, error propagation and documented divergences. See the replay status in PROGRESS. |
| Sanitized `tests/run_acquisition_source.py` with the pinned compiler, Cargo’s `tests/inventory.rs` executable and `--proc-root` | [Selected-PID cmdline paths](PROGRESS.md#selected-pid-cmdline-paths-under-a-synthetic-procfs-root) exercise the extracted v0.9.7 reader with only its procfs prefix redirected. Private trees cover signed decimal PID conversion, filtered rows, missing and disappearing paths, the exact input limit and typed refusals. The regular Rust suite also checks relative roots, final symlinks and FIFOs. |
| Sanitized `tests/run_service_pids_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Service PID membership](PROGRESS.md#standalone-service-pid-membership) matched six injected tables against the unmodified v0.9.7 `service_pid_set` function. The comparison checks unordered key membership, including the group, detached descendants, overlapping paths and cycles, absent root, empty table and literal noncanonical keys. |
| Sanitized `tests/run_app_claims_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Compute-app claims](PROGRESS.md#standalone-compute-app-claims) compare seven supplied service/app snapshots with the extracted v0.9.7 eligibility, claim and unclaimed-row loops. The source observation preserves service and app ordinals and remaining row order. |
| Sanitized `tests/run_gpu_accum_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Per-service GPU accumulation](PROGRESS.md#standalone-per-service-gpu-accumulation) compares nine supplied-claim fixtures against the two unmodified, checksum-pinned source lines (1226–1227). It checks map values and i32 result types, both signed limits, and overflow at the failing service/app/GPU ordinal. See PROGRESS for replay status. |
| Sanitized `tests/run_vram_total_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Per-service VRAM total](PROGRESS.md#standalone-per-service-vram-total) compares eight supplied-map fixtures using the unmodified checksum-pinned source (1131–1136). It observes ordered keys, null and empty maps, updates, i32 result types, and positive and negative intermediate overflow versus cancellation with identical map values. See PROGRESS for replay status. |
| Sanitized `tests/run_gpu_residual_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Per-GPU service and residual memory](PROGRESS.md#standalone-per-gpu-service-and-residual-memory) compares 16 supplied GPU/map cases with the unmodified checksum-pinned loop body (1262–1269). It observes result types, lazy fallback, signed limits, clamp and intermediate addition/subtraction errors in source order. See PROGRESS for replay status. |
| Sanitized `tests/run_gpu_compose_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Service usage and GPU residual composition](PROGRESS.md#standalone-service-usage-and-gpu-residual-composition) compares supplied claims and GPU rows using the exact pinned accumulation, total and residual fragments. It checks preserved service results, GPU arithmetic values and types, intermediate errors in encounter order and precedence of service failures over GPU failures. See PROGRESS for replay status. |
| Sanitized `tests/run_row_projection_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Ordinary measurement-row projection](PROGRESS.md#standalone-ordinary-measurement-row-projection) compares every decoded entry field using the exact pinned entry and parse-or-null fragments, with supplied successful usage, total and fingerprint. See PROGRESS for the input boundary and replay status. |
| Sanitized `tests/run_members_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Shared-server member extension](PROGRESS.md#fixture-only-shared-server-member-extension) compares nine supplied cases using the exact pinned member extension (1244–1252), the full decoded entry and the injected query/fingerprint call trace. See PROGRESS for replay status and input limits. |
| Sanitized `tests/run_gpu_projection_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [GPU measurement-row projection](PROGRESS.md#fixture-only-gpu-measurement-row-projection) compares the complete decoded seven-field rows using the exact pinned construction (1268–1269) and supplied metadata/arithmetic results. See PROGRESS for replay status. |
| Sanitized `tests/run_measurement_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Successful measurement-object assembly](PROGRESS.md#fixture-only-successful-measurement-object-assembly) compares the full decoded four-field object from the exact pinned return expression (1271) with supplied timestamp and ordered projected rows. See PROGRESS for replay status. |
| Sanitized `tests/run_projection_compose_source.py` with the pinned compiler and Cargo’s `tests/inventory.rs` executable | [Successful projection composition](PROGRESS.md#fixture-only-successful-projection-composition) compares complete measurement objects through the exact pinned service entry, member extension, GPU entry and return expressions, with supplied successful dependencies. See PROGRESS for replay status. |
| Sanitized `tests/run_inventory_source.py` with the pinned compiler and `--inputs-only` plus the Cargo library test binary | [Linux sampler inputs](PROGRESS.md#standalone-linux-hardware-inputs) matched all 60 pairs of canonical and scan paths across six v0.9.7 source sequences. A separate Rust test checks ordered disk changes across three successful private samples. |
| Sanitized `tests/run_inventory_source.py` with the pinned compiler, `--rust-test-bin`, `--packaged-cp` and `WITCHGRID_HEMLOCK_CP_ORACLE` | [Seven sequences](PROGRESS.md#packaged-cp-hardware-registration) check the authenticated Rust provider at boot and on changing heartbeats against a private v0.9.7 CP. Compare SQLite and `/nodes` with fresh source observations, then preview a 17,408 MB local profile through rejection, GPU 7 selection and rejection. |
| From repo root, sanitized `python3 -I tests/integration/test_cp_stop_grace.py` | [Packaged v0.9.7 and working Hemlock CP](PROGRESS.md#cp-stop-grace-forwarding) against a loopback recording agent, with auth enabled and disabled. Checks exact stop payloads, defaults, malformed and invalid cases, response forwarding and no outbound stop on rejection. Also checks explicit deadlines and no retry on a lost reply. |
| From repo root, sanitized `python3 -I tests/integration/test_cp_stop_drain.py` | [Both Hemlock CPs with Rust](PROGRESS.md#cp-stop-rpc-timeout) exercise real registration, authenticated stop, elapsed time, durable intent, drain markers and group exit. The workload is a local fake launched directly through Rust. |
| Sanitized `tests/hemlock_parity.py OracleValidation ServiceLogDispatchRelease` | [Packaged v0.9.7 and Rust](PROGRESS.md#agent-service-log-http-dispatch) passed 456 raw requests each with empty private service tables. Coverage includes unset, empty and enabled secrets, bearer and JSON auth, empty, encoded and query suffixes, eight method misses, exact headers and body bytes through EOF. |
| Sanitized `tests/hemlock_parity.py OracleValidation UnmatchedDispatchRelease` | [Packaged v0.9.7 and Rust](PROGRESS.md#agent-unmatched-target-fallback) passed 63 raw requests each with empty private service tables. Tests cover missing and encoded log separators, the retired `/profiles` route and unknown GET, HEAD and malformed POST requests across three secret modes. They check the 404 headers, body and EOF without requesting close. |
| Rust fingerprint regressions in `cargo test` | `pinned_fingerprint_corpus` checks every input and persisted canonical byte string, both hashes, and exact storage JSON. `corpus_profiles_persist_through_supervisor_reopen` exercises the HTTP JSON decoder, the normal supervisor launch path, persisted SQLite text and same-PID readoption for all cases using fake local services. |
| From `rust-agent/`: `/usr/bin/python3 -I tests/hemlock_parity.py` with sanitized env, scratch HOME and explicit verified oracle as in [README.md](README.md); append `OracleValidation` to run the path/checksum checks alone | `test_requires_explicit_absolute_file`, `test_rejects_bytes_that_do_not_match_the_pinned_release`, `test_verified_copy_accepts_path_with_spaces_and_is_private`; fixture regressions `test_request_uses_http_connection_and_closes_it`, `test_close_reaps_sentinel_when_inspect_fails_before_markers`; release tests `test_hemlock_rust_hemlock_handoff_then_rust_group_stop` and `test_rust_launch_can_be_readopted_and_stopped_by_hemlock`. The repeated handoff still requires Hemlock registration and a subsequent heartbeat. The separate boot cases check both agents. `FingerprintCorpus` verifies source-derived canonical bytes against the pinned hashes, and `FingerprintRelease` compares hash, exact SQLite profile JSON and process identity at create and reopen, including a Rust → Rust → packaged Hemlock → Rust sequence for every corpus case. |
| From repo root: `hemlock tests/run.hml` | Release unit suites `intent_test.hml`, `capabilities_test.hml`, `gguf_test.hml`, `transfers_test.hml`, `mcp_test.hml`, `local_services_test.hml`, `lora_share_test.hml`, `layout_test.hml`. These exercise release code. |
| Built Hemlock binaries: `bash tests/integration/run_integration.sh`, `bash tests/integration/run_shared_lora.sh`, `bash tests/integration/run_layout.sh` | Existing fake-backend reference cases for agent registration, spawn/list/resolve/readiness, streaming, local settings/placement/recovery, logical LoRA members, measured VRAM, layout apply/rollback and orphan/stale behavior. Use isolated HOME/data/ports; see [tests/README.md](../tests/README.md) and the scripts. Existing macOS CI compiles, runs unit tests and CP smoke; the fake-backend integration scripts are Linux CI jobs. |
| `tests/gpu/run_shared_lora_gpu.sh` with specified backend, base GGUF and two LoRAs | Opt-in reference qualification for dedicated vs shared output/cache behavior and memory. Requires separately authorized hardware/assets. |

Missing differentials are the matrix gates above. Use captured status/headers/body, canonical bytes/hash, argv/env, process/listener identity, and DB snapshots as appropriate. Pin binaries and checksums for both ends of each comparison. Use fake executables, private temp HOME/state/declarations and loopback CP/agent/upstreams first. Include process capability failures and one-owner rollback before mixed-fleet or hardware qualification.

## Measured composition increment (2026-12-18)

Fixture-only supplied-claim arithmetic now feeds complete successful measurement projection; 21 pinned-source cases and inherited regressions independently passed. Gate 3 remains partial: claims, selected rows, successful fingerprints, timestamp and unclaimed apps are supplied. No production callers or SQL/DB interleaving qualified. See [independent evidence](PROGRESS.md#fixture-only-measured-inventory-composition).

## Attributed composition increment (2026-12-18)

Fixture-only attribution now feeds measured inventory from one app slice, with original query indices and ordered unclaimed rows. Independent replay of commit `d0a2903` passed 18 pinned-source cases, 23 inherited runner invocations, formatting, strict Clippy and 133 Cargo tests (35 opt-in ignored). The 165-input manifest was verified before/after. Gate 3 remains partial with supplied PID sets, lingering results, query rows, successful fingerprints/member queries and timestamp. Native collection, SQL effects and production integration remain open. See [independent evidence](PROGRESS.md#fixture-only-attributed-inventory-composition).

## Ordered milestones

One bounded item per run. Record the command, versions, result/exit and next item. Split larger rows into small independently reviewable changes.

1. [x] Agent runtime preflight: test actual process identity/group signaling capability before HTTP readiness, state mutation or any worker spawn. Exercise denial paths with zero state writes and workers. No uname-only check or bare PID fallback.
2. [ ] Canonical profile fingerprints for the pinned local-profile cases. The four projection fixtures and packaged corpus regressions passed. Gate 2 stays open pending Nina’s approval of the nested `keys` listing deviation. Track verified-gone recovery of nonoperational shaping collisions under lifecycle/storage. [Canonical audit](CANONICAL_AUDIT.md) · [Independent projection verification](PROGRESS.md#independent-projection-verification)
3. [ ] Agent wire and fleet loop. [Inbound authentication](PROGRESS.md#inbound-shared-secret-authentication) has focused verification. [Authenticated boot registration](PROGRESS.md#outbound-boot-registration) is partial and independently verified on loopback only. [WAN long grace](PROGRESS.md#wan-long-graceful-stop) covers direct agent requests only. [Periodic loopback registration](PROGRESS.md#periodic-loopback-registration) is independently verified for the supported payload subset and retries against a fake loopback CP. The [stored-path log tail](PROGRESS.md#get-serviceslogid) passed independent packaged verification for the covered direct-agent cases. Its documented differences require disposition. [Sequential settings persistence](PROGRESS.md#settings-persistence-across-sequential-owners) passed focused independent verification. The [standalone Linux inventory adapter](PROGRESS.md#linux-cpu-ram-and-disk-collection-adapter) passed injected collection tests and the pinned disk source regression. The [standalone Linux `df` executor](PROGRESS.md#bounded-linux-df-executor) passed private process and pipe tests. The [hardware registration source boundary](PROGRESS.md#hardware-registration-source-boundary) establishes the reference shape and failure behavior. The [injected CPU-only registration slice](PROGRESS.md#injected-cpu-only-hardware-registration) passed independent loopback verification with null temperature. The [injected Linux temperature slice](PROGRESS.md#injected-linux-cpu-temperature) passed the expanded pinned source oracle and independent loopback verification. The [injected NVIDIA slice](PROGRESS.md#injected-nvidia-hardware-registration) extends this boundary to successful ordered GPU samples across boot and two heartbeats. The [mixed NVIDIA/AMD slice](PROGRESS.md#injected-mixed-nvidiaamd-hardware-registration) passed the pinned source and request-body comparisons for boot and two heartbeats. Independent review passed all six loopback sequences, including mixed boot and changing heartbeats; see the appended evidence in PROGRESS.md. The [linked sysfs registration test](PROGRESS.md#linked-sysfs-registration) passed the request-body and loopback checks with fresh filesystem reads. The [native Linux CPU/RAM/disk adapter](PROGRESS.md#native-linux-cpuramdisk-adapter) now composes syscall sampling and bounded disk execution. The [complete Linux hardware sampler](PROGRESS.md#complete-standalone-linux-hardware-sample) now feeds the [registration provider](PROGRESS.md#linux-hardware-registration-provider) in private fixtures. The pinned source, request-body, fake loopback and [packaged CP](PROGRESS.md#packaged-cp-hardware-registration) comparisons passed for successful injected registrations. The [standalone input adapter](PROGRESS.md#standalone-linux-hardware-inputs) covers the boot and live scan inputs under a trusted Linux root. Native activation still needs deployment path qualification, a live settings publisher, Nina’s decision on boot and heartbeat collection failures, disposition of bounded-command deviations and qualification of registry and placement behavior after failed collection. The [Hemlock CP → Rust stop comparison](PROGRESS.md#cp-stop-rpc-timeout) covers one authenticated loopback drain. The [packaged CP restart regression](PROGRESS.md#packaged-cp-outage-and-restart) passed five independent loopback runs after the fixture port reservation correction, with unchanged identity and fresh settings/declaration assertions. Wider CP interoperability, live GPU inventory, route and error parity, and readiness with v0.9.7 CP remain open.
4. [ ] Agent lifecycle/storage: safe stop and reaping, competing requests, boot/watchdog, fault-injected schema and interrupted starts/stops, sequential handoff and rollback.
5. [ ] Engine/IO slices: pinned llama and literal flags, shared LoRA, sd, whisper, piper, then transfers and install/activate; prove resource reporting and direct endpoint continuity for each applicable slice.
6. [ ] CP slices: registry/fleet auth and DB; profiles/pins/placement; planner/apply/rollback; routing/readiness/SSE; catalog, bench and MCP; dashboard/assets. Prove mixed v0.9.7 peers in both directions and resolve v0.9.2 support.
7. [ ] Inspect CLI, Linux/macOS release and operator gates: packaged artifacts/checksums, platform process/restart support, dependency/MSRV/license review, service-manager upgrade, backup and rollback drills.
8. [ ] Replacement review: branch and merged-to-current-main CI, compiled-release differential evidence or an approved deviation for every row, runbook and independent review. Track remaining live/hardware qualification as a separate authorized gate before declaring replacement ready.

## Sources inspected and uncertainty

Reviewed `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-plan.md` and the Juno handoff, the pinned Git refs and source diff, the agent source and CP route/handler, planner, MCP, dashboard/asset and inspect code paths cited above, release build and operations docs, Rust source, fixture code and existing test entry points. See [PROGRESS.md](PROGRESS.md) for the startup preflight tests and prior parity runs. Exact serializer behavior outside the pinned corpus, authorization-dependent HTTP behavior outside the tested cases, older peer compatibility, supported kernel/OS combinations, real DBs, engine hardware and production rollout remain unqualified by this review.

### Supplied process membership evidence

Gate 3 remains partial. Independent maintainer replay of the membership composition at `2d09dfc` completed rc0 on 2026-12-18 22:32:08 UTC. Formatting, both strict Clippy targets, 134 Cargo tests (36 opt-in ignored), 14 new pinned actual-source cases and inherited runner checks passed. Manifest `49f5e2f8df5508a83bd4553e4d0640ad49b5cd788f8326881a501d2d300b1165` verified 170 source/test/build inputs before/after. The helper derives eligible PID sets from a successful supplied typed table before arithmetic. Source membership/arithmetic interleaving, lingering decisions, SQL effects, native acquisition and production integration remain open. [Independent evidence](PROGRESS.md#fixture-only-supplied-process-membership-composition).

### Stopped-row lingering decision

Gate 3 partial. A standalone [supplied-input decision and ordered dependency trace](PROGRESS.md#fixture-only-stopped-row-lingering-decision) covers the v0.9.7 stopped-row rule with typed fields and successful dependencies. Independent maintainer replay is pending. Dynamic conversion and dependency errors, row selection, process/health acquisition and inventory integration remain open.

Independent maintainer replay subsequently completed rc0 at 2026-12-18T23:12:47Z (published `8b1556ace`), with 135 Cargo tests passed, 37 ignored, 18 new actual-source cases and 25 inherited runner invocations passed. The 175-path manifest `65f9a90187d1c7ebf278b71a3c308b8305de8303fbc5c01beb69de2a66bff705` verified before/after. [Independent evidence](PROGRESS.md#fixture-only-stopped-row-lingering-decision).

### Lingering and membership composition

Gate 3 partial. The [fixture-only composition](PROGRESS.md#fixture-only-lingering-and-membership-composition) applies the typed running/stopped non-member predicate, derives stopped-row lingering flags in query order, retains the original query indices and composes existing membership and attribution. It compares complete successful measurements and the ordered lingering dependency trace against pinned v0.9.7 source, with an isolated arithmetic overflow index case. Supplied typed rows, dependency results and process tables bound qualification; SQL selection/acquisition/effects, native process and health acquisition, profile parsing, general effect interleaving and production integration remain open. Independent maintainer replay pending.


Independent maintainer replay subsequently completed rc0 at 2026-12-18T23:52:48Z (published `4945cbbd58c25fb1199ef5e27d4c2582efafb966`), with 136 Cargo tests passed, 38 ignored, six actual-source cases and 26 inherited runner invocations passed. The 180-path manifest `063c7614bb2e97d10c16fe188e556a26404626089a4f0fe5829e157d4aa15232` verified before/after. [Independent evidence](PROGRESS.md#fixture-only-lingering-and-membership-composition).

### Supplied profile-text binary lookup

Gate 3 partial. The [fixture-only lookup](PROGRESS.md#fixture-only-supplied-profile-text-binary-lookup) covers the v0.9.7 `row_binary` source (1099–1103) for optional supplied text, common string/default cases and tested malformed inputs. Source dynamic non-string returns are explicitly refused by the typed Rust helper, with fixture assertions for both outcomes. General parser acceptance, dynamic types, SQL/native acquisition, downstream integration and production callers remain open. Independent maintainer replay pending.

Independent maintainer replay subsequently completed rc0 at 2026-12-19T00:31:46Z (published `f2154a313411567c08c8d442fe81eb066ffb310d`), with 137 Cargo tests passed, 39 opt-in ignored, 21 actual-source cases (17 string/default matches, four explicit Rust refusals) and 27 inherited runner invocations passed. The 185-path manifest `14a577800bb2af9479678f0ec663e4f536b61570a9aa3caea90c88ba3ced39d4` verified before/after. This supersedes the pending status above. Dynamic nonstring behavior remains an unapproved limitation. [Independent evidence](PROGRESS.md#fixture-only-supplied-profile-text-binary-lookup).

### Profile-text binary lookup and lingering decision

Gate 3 partial. The [fixture-only fallible decision](PROGRESS.md#fixture-only-binary-lookup-and-lingering-decision) supplies the existing typed profile-text lookup to the stopped-row rule, preserving the source guard and dependency order. Reached unsupported binary values produce explicit Rust refusal; skipped lookups do not refuse. The pinned source comparison covers successful supplied liveness/health results, ordered call traces and dynamic source values with explicit Rust refusal prefixes. See PROGRESS and the execution result for replay status. Independent maintainer review and execution remain pending. General parsing, dynamic types, SQL/native acquisition and wider inventory integration remain open.

Independent maintainer replay subsequently completed rc0 at 2026-12-19T01:12:47Z (published `a88195a596a681ef3aa0f00a95b5fed224d17b90`), with 138 Cargo tests passed, 40 opt-in ignored, 31 actual-source cases (26 decision/trace matches, five explicit Rust refusals) and 28 inherited runner invocations passed. The 190-path manifest `85b5bebc85bff549c5b9d72dfb6015b77d937c7152cb6d53861a0b2fc83a10fb` verified before/after. [Independent evidence](PROGRESS.md#fixture-only-binary-lookup-and-lingering-decision).

### Fallible binary lingering and membership composition

Gate 3 partial. The [fixture-only composition](PROGRESS.md#fixture-only-binary-lingering-and-membership-composition) combines lazy fallible profile lookup and stopped-row decisions with supplied eligible membership, preserving the original filtered query index and returning only a refusal when lookup reaches an unsupported binary. The new pinned-source comparison covers complete successful measurements, decision traces, isolated arithmetic error indices and explicit refusal prefixes. Dynamic types, general interleaved failure/effect equivalence, SQL, native acquisition and production integration remain open. See PROGRESS and the execution result for replay status. Independent maintainer verification remains pending.

Independent maintainer replay for published `bb399b899a247dc76538b46ee7fa40a680265e04` completed rc0 at 2026-12-19T01:52:57Z. Formatting, both strict Clippy targets, 139 Cargo tests (41 opt-in ignored), 11 actual-source cases (five full measurement matches, one isolated arithmetic error, five explicit Rust refusals) and all 29 inherited runner invocations passed. The 195-path manifest `8cd5201cfc228e911378c60900fd60972b74e69ccd566b32ca3bf2fe23f0b4f4` was verified before/after, preserving 190 inherited inputs except two additive declarations. [Independent evidence](PROGRESS.md#fixture-only-binary-lingering-and-membership-composition). This supersedes the pending status above. General interleaved failure/effect equivalence remains open.

### Decision, membership and arithmetic failure ordering (characterization)

Gate 3 partial. The [six bounded cases](PROGRESS.md#fixture-only-decision-membership-and-arithmetic-failure-order) characterize a concrete integration blocker. Pinned v0.9.7 source expands PID membership and fails i32 addition at query 2, original app 1/GPU 0, before it reaches query 3's unsupported binary lookup. Current Rust instead refuses at query 3 because all decisions precede arithmetic. A supported later lookup also executes early in Rust even when the returned arithmetic indices agree. Reversed order, guarded lookup, non-overflow and complete successful measurement controls bound these observations. The next pure composition change must perform row decision, membership, claiming, checked accumulation and total before the next row's decision, retaining shared claim state and original indices. General failure/effect equivalence, dynamic types, SQL/native effects and production integration remain open. Independent maintainer replay pending.

Independent maintainer replay of the characterization published at `3d275e30cbe32488c5fd3ade172aab26b1039c3a` completed rc0 at 2026-12-19T02:33:04Z in `/tmp/witchgrid-failure-order.4FBn5r4S`. Formatting, normal and inventory-target strict offline locked Clippy, and 140 Cargo tests (42 opt-in ignored) passed. All six fresh actual-source cases (two ordering differences, two reached-refusal controls, one guarded overflow and one whole successful measurement) and all 30 inherited runner invocations passed. The 198-path manifest `bf5a1ff972f869342c494c2202551a71c1508431a5aa723b25048868ae90b9c3` verified before/after, preserving 195 inherited paths except the additive test declaration; documentation hashes passed. Private HOME/data/declarations, pinned compiler, offline cache and fakes only; no sandbox failures. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-failure-order-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-failure-order-maintainer.rc) · [Cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md). This supersedes the pending characterization verification above. The observed row-order discrepancy remains the next bounded implementation correction.

### Ordered supplied-input composition correction

Gate 3 partial. The [additive corrected composition](PROGRESS.md#fixture-only-ordered-decision-membership-and-arithmetic-composition) completes each selected row's fallible decision, supplied membership, shared original-index claiming, checked accumulation and service total before the next decision. The six existing actual-source cases and all 11 inherited binary composition cases qualify the corrected path through additional assertions; the original characterization and inherited assertions are retained. Earlier accumulation or total overflow must prevent later lookup; reached unsupported binary values remain typed refusals. Final other-app/GPU assembly follows successful row arithmetic. See the linked replay result for execution status. Independent maintainer verification pending. General dynamic types, SQL/DB effect ordering, native acquisition and production integration remain open.

Independent maintainer replay of the ordered correction published at `769b37da852d2fc7ef29ad43b62cc77974ff73e6` (starting HEAD `3d275e30`) completed rc0 at 2026-12-19T03:12:48Z in `/tmp/witchgrid-ordered-compose.rBzF57EZ`. Formatting, both strict offline locked Clippy targets, 144 Cargo tests (44 opt-in ignored), six failure-order cases, 11 inherited binary-composition cases and all 31 existing runner invocations passed. The 199-path manifest `4bcf4cfde91e1023edc7a18f257a74ea00a8b2cc90c668e08d5d32ca8f7a270a` verified before/after, and documentation hashes passed. Two Rust-only controls cover service-total overflow precedence and delayed final GPU residual arithmetic. This supersedes the pending verification above. Dynamic nonstring behavior and SQL/native effects remain open. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ordered-compose-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ordered-compose-maintainer.rc).

### Supplied measurement persistence and effect inventory

Gate 3 partial. The [source-grounded inventory](MEASUREMENT_EFFECTS.md) identifies the first missing fallible effect at VRAM JSON/timestamp persistence between successful per-GPU accumulation and checked service total. Three actual-source fake-dependency cases assert the write payload and order, successful full measurement, failed write and successful write preceding total overflow. Fingerprinting and the shared-server member query remain supplied successful values in Rust. Next gate is the bounded fixture-only write callback; independent characterization replay pending. No new implementation or production/storage qualification.

Independent maintainer replay of the characterization at `3ed852112b0540f550a2247e0305f545991feada` completed rc0 at 2026-12-19T03:47:27Z in `/tmp/witchgrid-effect-inventory.wuVu3wEH` via `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-effect-inventory-replay.sh`. All three actual-source cases passed; the 199-input manifest `4bcf4cfde91e1023edc7a18f257a74ea00a8b2cc90c668e08d5d32ca8f7a270a` verified. There were no Rust changes or Cargo tests for that characterization milestone. This supersedes its pending verification status.

## Fixture-only fallible measurement write callback

Gate 3 partial · starting HEAD `3ed852112b0540f550a2247e0305f545991feada`. The additive `compose_ordered_inventory_with_write` boundary in [binary composition](src/inventory/binary_compose.rs) takes a supplied fallible callback with the original filtered query index, compact first-claim-order GPU JSON, measurement timestamp and row ID. Successful accumulation precedes the callback, including `{}` for an empty map; the checked total follows successful completion. Accumulation and total errors retain their existing query/app/key indices. A write refusal preserves the original query index and callback error and stops subsequent work. Completed fake writes remain observable on later failures. The existing pure ordered entry uses a no-op callback and the batched entry remains available. Fingerprints and member results remain supplied, and lazy per-row fingerprint, server member query and member fingerprint effects are the next gap. SQL selection, actual durability, native acquisition, dynamic/parser compatibility, platform/live qualification and production integration remain open.

The [write callback tests](tests/inventory/write_callback.rs) and [additive source runner](tests/run_write_callback_source.py) compare the three prior source effects and a same-GPU overflow before a write, retaining all inherited assertions. Replay artifacts are in `target/witchgrid-write-callback/` (replay.sh, replay.log, replay.rc, result.md). Independent maintainer verification of this implementation is pending.

Independent maintainer replay of the measurement write callback at `8b54fd4c1f1a51bcc619a5e4d25a907a133c8ff0` completed rc0 at 2026-12-19T04:26:07Z in `/tmp/witchgrid-write-callback.AZGqrz0Q` via `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-write-callback-replay.sh`. Formatting, strict offline locked Clippy (default and inventory), 146 Cargo tests (45 ignored), four actual-source write cases and the original filtered query-index precedence control, and 31 inherited runners passed. The 202-input manifest `4a76e246764aa1aeea0d1a045de222114346d5fa0e461490a335816f97757e4e` verified; 197 of 200 inherited inputs were byte identical, with three reviewed edits and two additions. This supersedes the pending write callback verification above.

## Fixture-only fallible per-row fingerprint callback

Gate 3 partial · starting HEAD `8b54fd4c1f1a51bcc619a5e4d25a907a133c8ff0`. The additive `compose_ordered_inventory_with_fingerprint` boundary in [binary composition](src/inventory/binary_compose.rs) calls a supplied fallible row fingerprint after successful per-GPU accumulation, write callback and checked service total, before the next selected row decision. It receives the original filtered query index, row metadata and stored profile JSON, and returns the fingerprint used for projection. A failure reports that index and the supplied error, stops subsequent work and leaves completed fake writes observable. The original pure and write entry points remain available with their supplied successful fingerprints.

The [six fixture cases](tests/inventory/fingerprint_callback.rs) and [actual-source runner](tests/run_fingerprint_callback_source.py) exercise complete success, first and later fingerprint failures, write failure, total overflow after a write, and accumulation overflow before a write. A filtered-out member and a selected PID-guarded row exercise the original query indices. The source runner extracts unchanged checksum-pinned v0.9.7 `measure_services`, `row_profile_fp`, `parse_or_null`, and other inherited helper bodies, injecting only fake dependencies and sentinel profile fingerprints. The server member query and member fingerprints are asserted separately in the source trace and remain pre-supplied in Rust. General parsed-value/type compatibility, actual fingerprint computation, lazy server member query/member fingerprint effects, SQL selection and persistence/readback, native acquisition and production integration remain open.

Replay artifacts are in `target/witchgrid-fingerprint-callback/` (replay.sh, replay.log, replay.rc, result.md). Independent maintainer verification of this milestone remains pending.

Independent maintainer replay of the fingerprint callback published at `0c7bac4930d80ec1943b81af69dc337fa9eeebbc` (starting HEAD `8b54fd4c1`) completed rc0 at 2026-12-19T05:35:52Z in `/tmp/witchgrid-fingerprint-callback.6m6GZhy3` via `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-callback-replay.sh`. Formatting, strict offline locked Clippy (normal and inventory), 147 Cargo tests (46 ignored), six actual-source fingerprint cases, four write cases and 31 earlier runner invocations passed (33 direct invocations). The 204-input manifest `0ea8295dc2dcf7d60a78e7407249efc8def91325bc112e474a6d98cd87d1c4e2` verified before/after; 199 of 202 inherited inputs were unchanged, with three reviewed edits and two additions. Documentation hashes and append-only prefixes verified. Private HOME/data/declarations/compiler/offline registry/target and fakes were used. The trial merge against main `bf54c6156` was clean; merged runtime untested. This supersedes the pending fingerprint verification above. [Maintainer cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md) · [Replay log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-callback-maintainer-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-callback-maintainer.rc).

## Fixture-only lazy server member effects

Gate 3 partial · starting HEAD `0c7bac4930d80ec1943b81af69dc337fa9eeebbc`. The additive `compose_ordered_inventory_with_members` boundary in [binary composition](src/inventory/binary_compose.rs) invokes a supplied fallible query only for an eligible exact-server row, after accumulation, fake write, total and row fingerprint. The callback receives the original filtered query index and supplied nullable share key. Each returned member is fingerprinted in its supplied result order, retaining the query and member indices on refusal. Successful returned profiles and fingerprints replace the pre-supplied member values. A refusal ends the loop immediately; earlier completed fake writes remain observable. The pure, write and row-fingerprint entry points remain available.

The [nine new fixture cases](tests/inventory/member_effects.rs) exercise full success (including null, JSON null and malformed member profile text), empty results with a null key, nonserver roles, filtered and guarded rows, query and first/later member-fingerprint refusal, and preceding accumulation/write/total/row-fingerprint failures. The [additive source runner](tests/run_member_effects_source.py) uses the inherited pinned extraction of unchanged v0.9.7 functions with fake query and sentinel fingerprint dependencies, comparing entire successful measurements and ordered failure/effect prefixes. The member callback represents the whole `row_profile_fp` operation, including the supplied parse outcome; the source sentinel is reached only for successful nonnull parsed values in this corpus. General parser/dynamic fingerprint equivalence, actual SQL member filtering/order and DB persistence/readback/concurrency, native acquisition and production integration remain open. Fake writes do not establish durability.

Replay artifacts are under `target/witchgrid-member-effects/` (replay.sh, replay.log, replay.rc, result.md). Independent maintainer review and execution remain pending. After review, the smallest next integration stage is isolated SQL row/member selection and write/readback qualification against private fixture databases, with downstream failures and concurrency still separately qualified. Gate 3 remains partial.

Author replay completed rc0 at 2026-12-19T06:15:57Z via `bash rust-agent/target/witchgrid-member-effects/replay.sh` in `/tmp/witchgrid-member-effects.pdNuSFJo`. Formatting, both strict offline locked Clippy targets, 148 Cargo tests (47 ignored), all 33 inherited direct runner invocations and nine new actual-source cases passed (two full successful measurements and seven refusal prefixes). The success corpus retains duplicate member profile values in supplied query order; the later refusal stops before the trailing member. The 206-input pre/post manifest `0a51537c63baa0dcb2eaf2a3a515651cbb95c6510a75dcb95f2b49a7a20cd7fb` matched byte-for-byte, with 202 of the 204 baseline inputs preserved and two reviewed edits plus two additions. All three historical document prefixes, replay-time documentation hashes and tracked non-Rust source inputs verified. Private HOME/data/declarations/compiler/offline registry/target and fakes only. No sandbox denial occurred. [Replay](target/witchgrid-member-effects/replay.log) · [Exit status](target/witchgrid-member-effects/replay.rc) · [Result](target/witchgrid-member-effects/result.md). Independent maintainer review remains pending. The smallest next integration stage is private fixture SQL member selection, share-key binding and result-order qualification with supplied fingerprints; actual persistence/readback and concurrency remain subsequent gates.

Independent maintainer replay of the fixture-only lazy server member effects at
`fbf7f869a161bff3505d44591873bbee10517163` completed rc 0 on
2026-12-19T06:41:04Z (cursor: witchgrid-rust-replacement-cursor.md).
Private HOME/data/declarations/compiler/offline registry/target replay passed
format, both locked offline Clippy checks, 148 tests (47 ignored), and all
34 direct actual-source runner invocations, including nine member-effects cases.
cargo_rc=0, totals_rc=0, validation_failures=0. The 206-path input manifest
SHA-256 `0a51537c63baa0dcb2eaf2a3a515651cbb95c6510a75dcb95f2b49a7a20cd7fb`
matched before/after. Of 204 inherited inputs, 202 were preserved, two reviewed
edits and two additions were checked; all three documentation prefixes and
tracked non-Rust source integrity were verified. The independent review checked
lazy query ordering, filtered indices, nullable key, empty results, null/malformed
profiles, duplicate members, earlier failures and completed fake-write prefixes.
Evidence is in the maintainer replay/summary logs and rc file under the cursor's
reviews directory. This supersedes the historical author-pending status of that
slice. Actual member SQL, fingerprint equivalence and persistence remained open
at that review; Gate 3 remains partial.

## Private-fixture SQL member selection

Gate 3 partial · starting HEAD `fbf7f869a161bff3505d44591873bbee10517163`.
The fixture/helper boundary `select_member_rows` in
[binary composition](src/inventory/binary_compose.rs) uses the existing
`rusqlite 0.37.0` dependency and the exact v0.9.7 SQL in
`agent/services.hml:1244–1252`. It binds a nullable share key, selects exact
running member roles, preserves ascending profile result order and returns
nullable profile JSON unchanged. Source schema declarations in lines 81–156
specify TEXT affinity, nonnull profile/state, nullable key/role/profile JSON
and default BINARY collation. Equal profiles have no specified relative order.

The [fixture cases](tests/fixtures/inventory_member_sql_cases.json),
[Rust checks](tests/inventory/member_sql.rs) and
[actual-source runner](tests/run_member_sql_source.py) exercise selection and
composition with supplied sentinel fingerprints. The test schema models only
the five relevant columns; Rust uses an in-memory connection, and Python
creates a private file which the compiled unchanged measurement loop queries
through actual Hemlock SQLite in read-only mode. The clock, main row query,
process dependencies and measurement writes remain supplied effects. The
Hemlock v2.16.0 SQLite module (commit
`c139c6c186002dbcd40616a5e24e729c6679e30c`, SHA-256
`9754803c414a73df381461d10d65b1eac739fc5a4c4300ce00804de102cdb36f`)
matches the installed module byte-for-byte. A private compiled capability
probe returned SQLite 3.37.2, nullable profile text for a quoted key and no
rows for a NULL binding. The module's `bind_value` binds strings with
`sqlite3_bind_text` and nulls with `sqlite3_bind_null`; `get_column_value`
returns SQL NULL and TEXT via the SQLite column API. The replay pins the
module, compiler, runtime and extracted source.

The corpus covers quoted and nonmatching keys, SQL NULL and empty keys,
case/prefix distinctions, excluded status/role values, malformed, empty,
JSON-null and SQL-null profile text, exact whitespace, binary profile order,
and duplicate names and rows. Equal-profile comparisons first check ascending
ordering and then compare the rows within ties as multisets. The Rust callback
observes its own exact result order. General parser/fingerprint equivalence,
arbitrary SQLite storage classes or embedded-NUL text, SQL main selection,
actual writes/readback and migrations/concurrency remain unqualified. There
is no production DB or HTTP wiring; native acquisition and other replacement
gates remain open. Independent maintainer review is pending.

Replay artifacts: `target/witchgrid-member-sql/` (replay.sh, replay.log,
replay.rc, result.md).

Author replay completed rc 0 at 2026-12-19T07:18:39Z in
`/tmp/witchgrid-member-sql.KWnCbhSI`. Formatting, default and inventory
strict offline locked Clippy, all 149 Cargo tests (48 ignored), all 34 inherited
direct source-runner invocations and eight new actual Hemlock SQL oracle cases
passed (35 direct invocations). Hemlock, Rust and Python report SQLite 3.37.2.
The source file fixture was opened read-only and its database hash matched
before/after. `cargo_rc=0 totals_rc=0 validation_failures=0`; no sandbox denial
was observed. The 209-input pre/post manifest SHA-256
`d585ec8476bd5528feaf1ec0d771793fc498b92486a0948b6da06085333574bf`
matched exactly. The 206-input starting manifest from the independent replay
was verified, with 204 byte-identical files, two additive edits and three
additions. Three historical document prefixes and replay-time hashes,
tracked non-Rust source integrity and Git diff whitespace checks passed.
[Replay](target/witchgrid-member-sql/replay.log) ·
[Exit status](target/witchgrid-member-sql/replay.rc) ·
[Result](target/witchgrid-member-sql/result.md).

Prior independent member-effects evidence is recorded in
`/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-member-effects-maintainer-{summary.log,replay.log,rc}`
(the exit file is `witchgrid-member-effects-maintainer.rc`). The cursor records
the clean trial merge of the earlier committed baseline against fetched main
`bf54c6156`; merged runtime remains untested. This SQL milestone still awaits
independent maintainer review. The smallest subsequent gate after that review
is private-fixture main measurement SQL row selection and returned-row
qualification, keeping writes and fingerprints supplied. Gate 3 remains partial.

## Private-fixture main measurement SQL selection

Gate 3 partial · starting HEAD `1997ffe451ecc0e3cc6b2e57eb08d2acf5c7bffc`.
The additive `inventory::main_sql::select_main_rows` helper uses the v0.9.7
`services.hml:1208–1213` SELECT with an empty binding list and SQLite's own
clock. The private fixture retains the selected schema affinities and
nullability from `services.hml:81–156`; the primary-key TEXT ID can be NULL in
an ordinary SQLite rowid table. The twelve returned fields preserve raw
nullable text and i64 INTEGER values, including nullable elapsed seconds.
No secondary tie ordering is imposed. The actual pinned Hemlock SQLite query
observes independently bracketed clock values, and Rust evaluates its own
query on the same private file with a read-only handle.

The new oracle checks running/stopped selection, exact member exclusion,
other/null roles, descending started_at groups, duplicate rows, malformed
and nullable JSON text, NULL/malformed stopped/start time effects, coalesce,
UTC offset and fractional seconds, stored `now`, future and ancient dates.
Elapsed times are validated against known base epochs and each execution's
actual SQLite clock bracket; the two elapsed values in one row must infer
the same instant when both bases are static. Equal-time groups compare as
multisets. A separate dynamic REAL PID fixture characterizes Hemlock's
dynamic return and the typed Rust refusal. Full dynamic storage classes,
embedded-NUL text, other SQLite time formats/boundaries and conversion to
downstream narrower typed fields remain unqualified. Fingerprint, write,
process, and all later effects remain supplied; no production wiring or
actual persistence, migration, concurrency, native acquisition or product
integration qualification. Independent review pending.

Replay artifacts: `target/witchgrid-main-sql/` (replay.sh, replay.log,
replay.rc, result.md).

Author replay completed rc 0 at 2026-12-19T08:30:33Z using private HOME,
data, declarations, compiler, offline registry and target in
`/tmp/witchgrid-main-sql.li8HBpDD`. `cargo fmt --check`,
`cargo clippy --offline --locked -- -D warnings`,
`cargo clippy --offline --locked --test inventory -- -D warnings` and
`cargo test --offline --locked --no-fail-fast` passed (150 passed, 49 ignored).
All 35 inherited direct source-runner invocations and 127 inherited grep
assertions were retained verbatim. All 36 direct source invocations passed,
including the main SQL oracle (16 selected rows, six exclusions, empty
result and one deliberate REAL-PID refusal). The source, Rust and fixture
creator reported SQLite 3.37.2. The three file databases were byte-identical
before and after both read-only queries. The qualified `started_at` column
is NOT NULL, and invalid start text can yield NULL elapsed values.

A separate focused replay delayed the Rust test executable by two seconds
without changing either query. The actual source clock bracket was
`1797669014..=1797669014` and Rust's was `1797669016..=1797669016`. The
qualified row comparison and file hashes still passed, demonstrating that
separately executed queries need not share a second. See
`target/witchgrid-main-sql/main-sql-cross-second.log`.

Starting 209-input manifest SHA-256
`d585ec8476bd5528feaf1ec0d771793fc498b92486a0948b6da06085333574bf`
matched the Oxana reference. 207 inputs are byte-identical, two module
registrations are exact additions and four files are new. The replay-time
213-input pre/post manifest SHA-256
`ff88b3be9e737e776dfd6f5f9bb440699c6f3b97bb4fbcc31150d44e5f17c35f`
matched. Historical document prefixes, replay-time document hashes, non-Rust
tracked source integrity and Git whitespace checks passed.
`cargo_rc=0 totals_rc=0 validation_failures=0`. No sandbox denial was observed.
[Replay](target/witchgrid-main-sql/replay.log) ·
[Exit status](target/witchgrid-main-sql/replay.rc) ·
[Result](target/witchgrid-main-sql/result.md).

Independent maintainer review and replay of this milestone are the immediate
next gate. After that, private-fixture VRAM write/readback qualification is
the next bounded technical gap (including persistence before later failure).
Gate 3 remains partial.

## Private-fixture VRAM storage

Gate 3 partial · starting HEAD `4c0b979321620d86b02cb5272cd8a69cf18f239b`.
The additive `inventory::vram_storage` helper executes the unchanged
`services.hml:1232–1233` UPDATE, binding compact encounter-order JSON, SQLite
datetime text and service ID in that order. The existing ordered composition
callback is preserved. The source oracle executes the pinned complete
`measure_services` with actual Hemlock SQLite imports and supplied process,
GPU and fingerprint effects. Reopened private files exercise the exact
`services.hml:1330–1332` persisted VRAM expressions, including a per-row
checked-total failure, using separate oracle and Rust databases. The gate
covers successful multiple writes (including `{}`), excluded and skipped
rows, earlier/current writes before a later total overflow, a trigger-aborted
UPDATE, and accumulation overflow before an attempted write.

The typed boundary is non-null unique NUL-free TEXT IDs, signed i32 app
inputs, distinct start times, SQL TEXT/NULL VRAM columns, SQL NULL or JSON
null and unique canonical nonnegative decimal i32 GPU keys with i32 values.
Readback preserves JSON encounter order for checked totals. Other dynamic
SQLite classes, malformed or arbitrary JSON, duplicate keys, embedded NUL,
coercions, full `list_services` selection/projection/failure propagation,
transaction modes, concurrency, crash/power-loss durability and migrations
remain unqualified. Only ordinary autocommit file close/reopen is tested.
No production wiring or native acquisition is added. Independent review
pending. Replay evidence under `target/witchgrid-vram-storage/`.

Author replay completed 2026-12-19T09:43:51Z with rc 0 in private scratch
`/tmp/witchgrid-vram-storage.SFp6NUB1`. Formatting, both strict offline
locked Clippy commands, full Cargo regression (151 passed, 50 ignored)
and all 37 pinned source invocations passed, retaining the 36 inherited
invocations and 130 inherited grep assertions. SQLite 3.37.2 reported by
all three implementations. The four storage cases matched after reopening
separate files: three successful updates, including `{}`; earlier and
current updates persisted on total overflow (readback also overflowed);
only the earlier update persisted on SQL trigger ABORT and accumulation
overflow. All excluded/skipped rows and non-VRAM columns matched their
initial snapshots. Starting manifest (213 inputs) matched the independent
reference `ff88b3be9e737e776dfd6f5f9bb440699c6f3b97bb4fbcc31150d44e5f17c35f`.
Replay pre/post 217-input manifest matched
`d220de1cf33b65ff04f9f3d6d7381c09e870f86fb0f6095a99651ae52030ac0b`.
Historical document prefixes, replay-time document hashes, tracked non-Rust
source integrity and Git whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. No sandbox denial observed. [Replay](target/witchgrid-vram-storage/replay.log) ·
[Exit status](target/witchgrid-vram-storage/replay.rc) ·
[Result](target/witchgrid-vram-storage/result.md).
Independent maintainer review and replay of this storage qualification are
the immediate next gate. Gate 3 remains partial.

## Private-fixture listing storage

Gate 3 partial · starting HEAD `26d5ad25f955466f58233c2e9bd60a035b628712`.
The additive `inventory::listing_storage` helper selects the eighteen fields
from the pinned v0.9.7 `services.hml:1274–1349` listing using actual SQLite.
The supplied effects run in source order: agent PID after selection,
stopped-row lingering decision before projection, process liveness only for
non-stopping rows, row fingerprint before the qualified persisted VRAM
projection, and supplied null shared_view after the completed entry. The
listing returns an error on a checked-total overflow without returning a
partial list. The new oracle runs the complete unchanged pinned listing
with actual SQLite and supplied effects against separate private reopened
files. The typed boundary is documented in the helper: unique non-null
NUL-free text IDs, ordinary NUL-free TEXT/NULL columns, i32 PID/port/version,
distinct starts and nullable INTEGER elapsed seconds, SQL NULL/empty text/
JSON null/nonnegative i32 GPU arrays, simple profile objects with
absent/null/string binary, and the inherited typed VRAM map boundary.
Arbitrary dynamic SQLite storage/JSON, general parser acceptance, tied starts,
non-null shared views, fingerprint computation, native liveness/lingering,
HTTP and production integration remain unqualified. Independent review
pending. Replay artifacts under `target/witchgrid-listing-storage/`.

Author replay completed 2026-12-19T10:58:34Z with rc 0 in private scratch
`/tmp/witchgrid-listing-storage.19MkCdvN`. Formatting, both strict offline
locked Clippy commands, full Cargo regression (152 passed, 51 ignored),
all 38 pinned actual-source invocations and 136 grep assertions passed,
retaining all 37 inherited invocations and 133 inherited assertions.
The three listing cases matched on separate reopened files (SQLite 3.37.2):
five successful projections in order (one stopped row skipped, three
excluded states), later-row checked-total overflow before cancellation
with no returned list or subsequent effects, and empty selection.
SQL NULL, JSON null, empty and nonempty maps, stopping state/stopped_at,
and supplied effect order matched. Listing read-only file hashes and
all non-VRAM/skipped/excluded snapshots passed. Starting 217-input
manifest matched the independent reference
`d220de1cf33b65ff04f9f3d6d7381c09e870f86fb0f6095a99651ae52030ac0b`.
Replay 221-input pre/post manifests matched
`dd532fb014b0544e644c7f1749fef2c68db6fd38a9994820f66937f628f9ccb7`.
Historical doc prefixes, replay-time doc hashes, non-Rust tracked source
integrity and Git whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. No sandbox denial observed. Initial replay rc 1
had only a module-registration rustfmt ordering failure; preserved in
`target/witchgrid-listing-storage/attempt1/`, then corrected and rerun.
[Replay](target/witchgrid-listing-storage/replay.log) ·
[Exit status](target/witchgrid-listing-storage/replay.rc) ·
[Result](target/witchgrid-listing-storage/result.md).
Independent maintainer review and replay of this listing integration are
the immediate next gate. Gate 3 remains partial.

## Private-fixture supplied listing shared views

Gate 3 partial. Starting HEAD `38f6e2f2aeaceaa5cc11eaee98386713188b0e2c`.
Extend the existing listing helper with supplied typed null/server/member views.
The pinned actual `services.hml:1274–1349` caller projects the full supplied
view, overriding member alive with agent PID equality and a true supplied
server_alive, even if the supplied lingering decision marked a row stopping.
Skipped stopped rows have no projection or later effects. Server views retain
ordinary liveness, and null views omit the shared field. The supplied callback
runs after fingerprint and successful VRAM total projection. Actual
shared_view SQL/discovery, fingerprint computation and native/HTTP integration
remain outside this fixture-only slice. Independent review pending.
Replay evidence under `target/witchgrid-listing-shared/`.

Author replay finished 2026-12-19T12:02:45Z, rc 0, from private scratch
`/tmp/witchgrid-listing-shared.5rr8wI5h`. `cargo fmt --check`, both strict
locked offline Clippy commands, and `cargo test --offline --locked
--no-fail-fast` (153 passed, 52 ignored) passed. All 39 actual-source
invocations and 139 replay assertions passed, including the inherited 38/136.
The new explicitly executed ignored test matches 13 ordered projections in
both agent-process-alive cases and a later VRAM-total overflow without a
returned list, without its shared callback or any trailing row effects.
Full callback traces, view values, null omission, stopped/failed handling,
and separate reopened read-only SQLite file hashes and row snapshots match.
The 221-input starting manifest matched
`dd532fb014b0544e644c7f1749fef2c68db6fd38a9994820f66937f628f9ccb7`;
225-input replay pre/post manifests matched
`da1a7e9db08300c42ca9378059e62783ed35064c3c8e288deba4909e0c7f89db`.
Historical document prefixes, replay-time document hashes, tracked non-Rust
integrity and Git whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. No sandbox denial observed. The initial replay
precheck failed on historical input enumeration and was corrected; log/rc
preserved under `target/witchgrid-listing-shared/attempt1/`.
[Replay](target/witchgrid-listing-shared/replay.log) ·
[Exit status](target/witchgrid-listing-shared/replay.rc) ·
[Result](target/witchgrid-listing-shared/result.md).
Independent review and replay pending. Gate 3 remains partial. The next
integration gate is private-fixture actual shared_view SQL/discovery using
supplied adapter and liveness effects.

## Private-fixture shared member discovery

Gate 3 partial · starting HEAD `2b2aa98b51a1c72e43f71ee357ce95daed342f9b`.
The additive [member helper](src/inventory/shared_member.rs) implements the
null guard and v0.9.7 `shared_view` member branch (2118, 2154–2169), using its
exact nullable-key SQL selection of the newest eligible running/failed
server. Supplied typed parse, adapter-path, alias and liveness effects follow
source order. Adapter acquisition/path failure is swallowed with earlier
paths retained, liveness runs only for a selected running server, and alias
and liveness refusals escape through the new helper's error type. The existing
listing callback contract is intact. Exact server role is outside the helper.
The [oracle](tests/run_shared_member_source.py) extracts the entire unchanged
2117–2170 function and executes the null/member branches with actual read-only
Hemlock SQLite. Fourteen fixtures cover nullable/quoted/mismatched keys,
newest failed versus older running, excluded states/roles, ordered and partial
adapter paths, alias/liveness/SQL refusals and both liveness outcomes. Distinct
TEXT starts, typed nullable profile metadata and supplied effects bound this
qualification. Tied timestamps, dynamic fields and native discovery remain
unqualified. [Replay](target/witchgrid-shared-member-discovery/replay.log) ·
[Exit status](target/witchgrid-shared-member-discovery/replay.rc) ·
[Result](target/witchgrid-shared-member-discovery/result.md). Independent
review and replay pending. The next bounded stage after review is separate
private-fixture server-role aggregation.

Author replay completed 2026-12-19T13:15:07Z, rc 0, private scratch
`/tmp/witchgrid-shared-member-discovery.EjWk9MMX`. Formatting, both strict
locked offline Clippy targets and Cargo tests passed (154 passed, 53 ignored).
All 40 actual-source invocations and 142 assertions passed, including all
39 inherited invocations/139 assertions and explicit execution of the new
14-case oracle. Exact SQL and bound arguments, callback traces, views and
refusal prefixes matched; separate reopened read-only SQLite hashes and row/
schema snapshots matched. The verified 225-input starting manifest is
`da1a7e9db08300c42ca9378059e62783ed35064c3c8e288deba4909e0c7f89db`.
The 230-input replay pre/post manifests match
`eeceb400344d94749ea5b635453c758510cca1b0509f6d9eb0ddedb27bb41367`.
Historical document prefixes, replay-time document hashes and tracked non-Rust
integrity passed. This evidence is appended after the replay-time document
snapshot. `cargo_rc=0 totals_rc=0 validation_failures=0`. Independent review
pending. Gate 3 remains partial.

## Private-fixture shared server aggregation

Gate 3 partial · starting HEAD `96cf57cb8146775693371187cdab88fd7c433a46`.
The additive [server helper](src/inventory/shared_server.rs) implements
v0.9.7 `shared_view` server-role aggregation (2119–2152). It executes the
two exact member SELECTs with nullable key binding, preserving distinct
start-ordered member names and the second query's SQLite result order for
supplied member effects. Both queries materialize before the member parse
loop. Slot failure or checked i32 addition overflow skips the context
effect and preserves the earlier total; context refusal retains the new
slot total. Later members continue, and context is the maximum starting
at zero. Supplied parse refusal and SQL errors escape. Typed absent/null
metadata and adapters use source defaults. Synthetic negative and extreme
integer returns and null parse outcomes exercise aggregation of supplied
effects; native parse/slot/context implementations remain unqualified.
Qualification covers the private read-only SQLite schema, TEXT/NULL keys
and profile data, non-null TEXT member names, i32 ports/metadata/effects
and distinct TEXT starts. Equal starts, arbitrary dynamic values, alternate
unordered SQLite query plans, concurrent mutation, native discovery and
listing/HTTP integration remain outside the measured boundary.

Author replay completed 2026-12-19T14:30:25Z, rc 0, private scratch
`/tmp/witchgrid-shared-server.PmO9m6M5`. Formatting, both strict locked
offline Clippy targets and Cargo tests passed (155 passed, 54 ignored).
All 41 pinned actual-source invocations and 145 assertions passed; all 40
inherited invocations/142 assertions and source pins retained. The full
unchanged `shared_view` 2117–2170 oracle matched 12 cases, including exact
query/binding/effect traces, null/empty/quoted/mismatched keys, excluded
roles/states, ordered projections, partial accumulation, overflow and
underflow continuation, both SQL failure stages and supplied parse refusal.
Separate reopened read-only SQLite hashes and schema/row snapshots matched.
The 230-input starting manifest matched
`eeceb400344d94749ea5b635453c758510cca1b0509f6d9eb0ddedb27bb41367`;
235-input replay pre/post manifests matched
`3ad7e21c500aa59f3491eba235d477424e218bbaf476f777d66763fcc62dafd4`.
Historical document prefixes, replay-time doc hashes, tracked non-Rust
integrity and Git whitespace checks passed.
`cargo_rc=0 totals_rc=0 validation_failures=0`. The first replay rc 1
was isolated to the supplied Hemlock effect wrapper and its dependent
assertions; saved under `target/witchgrid-shared-server/attempt1/`. The
corrected wrapper uses optional field access, i32 returns and trace value
snapshots to avoid repeated object references. No sandbox denial observed.
[Replay](target/witchgrid-shared-server/replay.log) ·
[Exit status](target/witchgrid-shared-server/replay.rc) ·
[Result](target/witchgrid-shared-server/result.md).
Independent maintainer diff review and replay are pending. Gate 3 remains
partial; this is the immediate next bounded gate.

## Private-fixture member capacity interpretation

Gate 3 partial. v0.9.7 `agent/lora_share.hml:195–211`, `member_slots` and
`member_ctx_per_slot`, have pure typed Rust implementations for nullable or
absent intent and missing/null or signed-i32 fields. Slots must be >= 1;
context may be signed, including zero. Context is required before slot
validation. Checked i32 addition occurs before subtraction and truncating
integer division. No general dynamic conversion, native aggregation wiring,
SQL, discovery, HTTP or spawn integration is qualified. Independent review
pending.

Author replay rc 0: 34 pinned source cases matched both helper results and
errors, 42 actual-source invocations/148 assertions passed (41/145 inherited),
156 Cargo tests passed/55 ignored, fmt and both strict offline locked Clippy
runs passed. Starting 235-input manifest and matching 239-input replay pre/post
manifests verified. [Result](target/witchgrid-member-capacity/result.md).
Independent review pending.

## Private-fixture shared server capacity composition

Gate 3 partial. The typed-intent entry point in
[shared_server.rs](src/inventory/shared_server.rs) composes the pure
`member_slots` and `member_ctx_per_slot` helpers with the previously
qualified server-role SQL selection and checked accumulation. The supplied
parse effect and existing supplied-capacity interface remain available.
Qualification is bounded to the existing read-only typed SQLite fixture,
nullable i32 intent fields and typed metadata. General dynamic conversion,
native discovery, HTTP and spawn integration remain open.
[Combined oracle](tests/run_capacity_compose_source.py) executes the
unchanged pinned capacity and shared_view fragments together. Independent
review pending.

Author replay rc 0, 14 combined cases passed against both unchanged
v0.9.7 source fragments. Read-only storage, nullable fields, lazy parse
order and checked capacity arithmetic matched within the typed boundary.
All 43 source invocations/151 assertions passed (42/148 inherited).
[Result](target/witchgrid-capacity-compose/result.md).
Author evidence pending independent review.

## Independent shared server capacity publication (2026-12-19)

The replacement cursor records independent replay rc 0 and publication of
`d0c550beb9e3f0b74fce2f35d09b3c117aea3ec4`. All 43 source invocations/151
assertions, 157 Cargo tests (56 ignored), strict offline Clippy and formatting,
storage and integrity checks passed. The 243-input manifests matched
`51ca802b6f2746acb6e6e4ffe21aa4461d15ad1820eb2828a0ad78162766b65c`.

## Private-fixture typed server listing composition

The additive listing entry point uses the qualified typed server aggregation
at the existing shared projection position, after VRAM validation. Member
and null-role rows retain the supplied view callback. The existing listing
entry point remains available. Parse and aggregation query errors terminate
the listing with row identity. Gate 3 remains partial, within the existing
typed private-fixture boundaries. Author validation and independent review
pending.

Author replay rc 0: six combined pinned source cases matched complete
listing output, lazy effects, error prefixes and storage immutability.
All 44 source invocations/154 assertions passed (43/151 inherited);
158 Cargo tests passed/57 ignored, formatting and strict offline locked
Clippy passed. [Result](target/witchgrid-list-compose/result.md).
Independent review pending.

## Independent typed server listing publication (2026-12-19)

The replacement cursor records independent replay rc 0 and publication of
`f587bb2037ce56e513d3a42e8ebc59bc3c442f86`. All 44 actual-source
invocations/154 assertions, 158 Cargo tests (57 ignored), formatting,
strict locked offline default/inventory Clippy and storage/integrity
checks passed. The 246-input pre/post manifests matched
`e87cbbfe8f19a4dc6a6bcf92a8ce7a04237f537138407ede94418b067d365c85`.
Merged runtime remains unverified.

## Private-fixture typed server and member listing composition

The additive combined listing entry point dispatches to qualified typed
server aggregation and member discovery at the existing lazy shared-view
projection after VRAM validation. Null-role rows bypass discovery.
Member SQL, liveness and alias errors retain row identity and the original
supplied error type. Server parse and member effects remain supplied,
including caught adapter acquisition/path refusals. Existing listing
interfaces and the qualified typed input bounds apply. Gate 3 partial.
Author validation and independent review pending.

Author replay rc 0, eight combined cases against the unchanged pinned
list_services/shared_view/capacity bodies. Complete listing, group/alias/
adapter projection, null-role and stopped-row laziness, latest failed
server, absent server, liveness and alias refusal, member VRAM precedence,
server parse refusal and empty selection matched. Separate reopened
read-only database hashes and schema/row snapshots matched.
45 source invocations/157 assertions passed (44/154 inherited);
159 Cargo tests passed/58 ignored; formatting and both strict locked
offline Clippy targets passed. [Result](target/witchgrid-list-member/result.md).
Independent review pending.

## Independent typed server and member listing publication (2026-12-19)

The replacement cursor records independent replay rc 0 and publication of
`8b52cfddadcf5fdf74de1565b5a5d5a3750611e2`. All 45 actual-source
invocations/157 assertions, 159 Cargo tests (58 ignored), formatting,
strict locked offline default/inventory Clippy, storage and integrity checks
passed. The 249-input pre/post manifests matched
`5ee931c2a9f69841ecfdbcdf628563f76cd02e4848534cf900366a45d64fb555`.
Merged runtime remains unverified.

## Private-fixture fallible stopped-row listing composition

Gate 3 partial. The additive `list_services_with_binary_lingering` entry
point invokes the qualified stopped-row binary decision at lazy listing
selection, before GPU pins, projection binary, liveness, fingerprint,
VRAM and shared discovery. All prior listing interfaces remain available.
The typed refusal retains row identity and the original `NonStringBinary`;
non-member stopped-row ages must fit i32 or be null, with a checked
conversion refusal outside this boundary. Member guards precede age
conversion. Liveness, health, fingerprints and profile parsing remain
supplied. General dynamic values and native integration remain open.

Author replay rc 0 at 2026-12-19T18:53:43Z. Formatting, strict locked
offline default/inventory Clippy and full locked offline Cargo suite
(160 passed, 59 ignored) passed. All 46 actual-source invocations/160
assertions passed, retaining 45/157 inherited. The 249-input starting
manifest verified; 253-input pre/post manifests matched
`58ae7dd7c3b47c645101748f4a13d3b8abfd4423fe62debacf5276ee8095a688`.
Historical document prefixes, replay-time doc hashes, tracked non-Rust
integrity and whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. Initial replay rc 1 was confined to strict Clippy
unused imports; retained under `target/witchgrid-list-lingering/attempt1/`.
The final replay runs the full Cargo suite and separate source fixtures
concurrently after compiling the inventory test. No sandbox denial observed.
[Replay](target/witchgrid-list-lingering/replay.sh) ·
[Log](target/witchgrid-list-lingering/replay.log) ·
[Exit status](target/witchgrid-list-lingering/replay.rc) ·
[Result](target/witchgrid-list-lingering/result.md).
Author evidence appended after replay-time snapshot. Independent maintainer
diff review and private replay are the immediate next stage. Gate 3 partial.

## Independent stopped-row listing publication (2026-12-19)

The replacement cursor records independent replay rc 0 and publication of
`da52f9d31e1ae0a0d762621237f11fda50d79fa5`. All 46 actual-source
invocations/160 assertions, 160 Cargo tests (59 ignored), formatting,
strict locked offline default/inventory Clippy, storage and integrity checks
passed. The 253-input pre/post manifests matched
`58ae7dd7c3b47c645101748f4a13d3b8abfd4423fe62debacf5276ee8095a688`.
Evidence is in `reviews/witchgrid-list-lingering-maintainer-artifacts/`.
Merged runtime remains unverified. Gate 3 partial.

## Private-fixture fallible row fingerprint listing composition

Gate 3 partial. `list_services_with_fingerprint` adds a supplied fallible
callback at the common listing projection point after stopped-row selection,
GPU pins, projection binary and liveness, before VRAM and typed shared
server/member discovery. Callback refusal retains the original typed error
and row ID, terminates the call and returns no partial listing. Prior public
interfaces retain their infallible callback. All existing fixture bounds
apply. The fingerprint algorithm and native integration remain outside this
slice.

Author replay rc 0 at 2026-12-19T20:01:02Z. Six new pinned-source cases
(2 full-result matches, 4 supplied callback refusal prefixes) and unrefused
source controls demonstrate the effect order, VRAM overflow and shared
projection. Rust-only GPU and projection binary precedence controls passed.
Separate read-only SQLite byte hashes and row/schema snapshots matched.
47 source invocations/163 grep assertions (46/160 inherited), 161 Cargo
tests passed/60 ignored, formatting and strict locked offline default and
inventory Clippy passed. [Result](target/witchgrid-list-fingerprint/result.md).
Independent maintainer review and isolated replay passed at 2026-12-19T20:36:39Z: fmt, strict locked offline default/inventory Clippy, 161 Cargo tests (60 ignored), all 47 source invocations/163 assertions, read-only storage and integrity checks. Evidence: `reviews/witchgrid-list-fingerprint-maintainer-replay.sh` and `reviews/witchgrid-list-fingerprint-maintainer-artifacts/`. Native and merged runtime integration remain unverified.
