# Rust agent feature checklist (vs v0.9.7)

Bar: feature parity with v0.9.7, better where v0.9.7 is defective. Differences: [DEVIATIONS.md](DEVIATIONS.md). CP: [rust-cp/PARITY.md](../rust-cp/PARITY.md). Changelog: [PROGRESS.md](PROGRESS.md).

Older prose, including section names code comments still cite ("Observed mismatches", "Boot, reap and reconcile", …): [03e3352](https://github.com/Schneewolf-Labs/Witchgrid/blob/03e3352/rust-agent/PARITY.md).

Oracle: v0.9.7 `witchgrid-agent-linux-x86_64`, pinned in `scripts/ci-oracle.sh`. Python classes are in `tests/hemlock_parity.py` unless a file is named; snake_case names are Rust `#[test]` functions.

| Feature | Status | Test(s) |
| --- | --- | --- |
| Startup config, env names and defaults, `/healthz` | Ported | `StartupConfigRelease`, `HealthzRelease` |
| HTTP envelope (dispatch, 404/500 bodies, body limits) | Ported | `HttpEnvelopeRelease`, `UnmatchedDispatchRelease`, `a_stalled_request_body_gets_408_and_frees_its_slot` |
| Inbound auth (bearer, `_auth_token`, blob `?token=`) | Ported (`401 Unauthorized` line, C24) | `InboundAuthRelease`, `ModelsPrefixDispatchRelease`, `HttpEnvelopeRelease.test_unauthorized_status_line_headers_and_body`, `unauthorized_uses_the_canonical_reason_phrase` |
| Reports its real version (C30 reversed, #72) | Ported | `BootRegistrationRelease`, `HeartbeatRegistrationRelease`, `SettingsHandoffRelease`, `registration_reports_the_crate_version`, `tests/version.rs` |
| Register and heartbeat payload | Ported | `BootRegistrationRelease`, `HeartbeatRegistrationRelease`, `InventoryRegistrationRelease` |
| Interop with v0.9.7 and Rust CPs (six fleet cells) | Ported | `../rust-cp/tests/fleet_interop.py` `Matrix`, `AuthBoot` |
| v0.9.2 peers (synthetic requests) | Partial | `../rust-cp/tests/fleet_interop.py` `V092PeerCp`, `V092PeerAgent` (no real v0.9.2 binary: B6) |
| Hardware, VRAM and unmanaged inventory (Linux, fake tools) | Ported | `InventoryServicesVramRelease`, `UnmanagedKillRelease`, `InventoryCollectorFailureRelease`, `InventoryMemoryFailureRelease`, `InventoryCollectorCrashRelease` |
| Model catalog, capabilities, rescan | Ported | `CatalogRelease`, `CapabilitiesRelease`, `CatalogRegistrationRelease` |
| Scan dirs and model delete | Ported | `ScanDirsRelease`, `ModelDeleteRelease` |
| Pulls: http peers, blob serving, transfers list | Ported | `PullValidationRelease`, `PeerPullRelease`, `PeerDiesRelease`, `TransferHandoffRelease`, `../rust-cp/tests/fleet_interop.py` `ModelDistribute` |
| Pulls: https peers | Ported | `HttpsPeerPullRelease` (loopback), `../tests/hardware/https_ca_chain.py` (root → intermediate → leaf on a non-loopback IP and DNS name: B9) |
| Pulls: Hugging Face (`hf` CLI) | Ported | `HfPullRelease` (fake `hf`), `../tests/hardware/run_hf_pull_live.sh` (real HF: B5) |
| Local declarations and `/local-services` | Ported | `LocalDeclarationRelease`, `LocalServicesDispatchRelease` |
| Service create and listing | Ported | `ServiceCreateListRelease`, `ServicesDispatchRelease` |
| Local launch (argv, env, cwd, CUDA visibility) | Ported | `LocalLaunchEnvRelease`, `StartupReadinessRelease` |
| Workloads inherit no agent fd >= 3 (#73; Linux, macOS) | Ported (C96) | `workload_never_inherits_agent_descriptors`, `sweep_fallback_never_inherits_agent_descriptors`, `sweep_bound_is_the_soft_nofile_limit_capped` |
| Settings, log tail, `/port_check` | Ported | `SettingsLogsRelease`, `SettingsDispatchRelease`, `SettingsHandoffRelease`, `ServiceLogRelease`, `ServiceLogDispatchRelease`, `PortCheckRelease` |
| Stop and durable intent | Ported | `StopIntentRelease`, `StopDispatchRelease`, `StopStuckGroupRelease`, `LongGraceRelease` |
| Boot orphan adoption, history pruning, watchdog | Ported | `BootOrphanRelease`, `HistoryPruneRelease`, `ReconcilePolicyRelease`, `EngineRestartRelease` |
| Engine `llama-server` (intent argv, mmproj, tensor split) | Ported | `EngineLaunchRelease`, `EngineCapabilityVariantsRelease`, `EngineHandoffRelease`, `../rust-cp/tests/real_workload.py` `RealWorkload` (CPU only; semantic, green, manual) |
| Engine `sd-server` | Ported | `EngineLaunchRelease`, `BootOrphanRelease`, `../rust-cp/tests/cp_parity.py` `SdReadiness` (fake sd-server; real one: B3) |
| Engine `whisper-server` and `piper` launch | Missing | `EngineLaunchRelease` (refused exactly as v0.9.7 refuses; C12) |
| Engine `local` | Ported | `LocalLaunchEnvRelease`, `TakeoverRelease` |
| Shared LoRA: join, reuse, restart, leave | Ported | `SharedLoraJoinRelease`, `SharedLoraLifecycleRelease`, `SharedLoraHandoffRelease` |
| Shared LoRA: member proxy (pin, alias, SSE, 403s, cap) | Ported | `SharedLoraProxyRelease`, `unpinnable_generation_bodies_fail_closed`, `percent_encoded_paths_are_refused_before_the_upstream`, `control_bytes_and_non_token_header_names_are_refused`, `connections_past_the_cap_wait_for_a_free_slot` |
| Shared LoRA on a real GPU | Missing | `../tests/gpu/run_shared_lora_gpu.sh` (not run: B2) |
| Engine install/activate: llama, sd | Ported | `LlamaInstallRelease`, `SdInstallRelease`, `InstallHandoffRelease`, `InstallInterruptRelease` |
| Engine install/activate: whisper, piper | Ported | `AudioInstallRelease` |
| Canonical profile fingerprints | Ported | `FingerprintCorpus`, `FingerprintGeneratedRelease`, `FingerprintKeyRelease`, `FingerprintNumericRelease`, `JsonBoundaryRelease` |
| Agent DB schema, migrations, WAL recovery | Ported | `AgentDatabaseRelease`, `AgentDatabaseRobustnessRelease` |
| Sequential takeover v0.9.7 ↔ Rust (same PIDs) | Ported | `TakeoverRelease`, `changed_boot_id_is_never_adopted_or_signaled` |
| Install, upgrade, rollback scripts (Linux x86-64) | Ported | `tests/install_agent_test.py`, `UpgradeRollbackRelease`, `scripts/check-reproducible.sh`, `scripts/verify-units.sh` |
| Inspect CLI (`witchgrid-inspect`) | Ported | `tests/inspect_parity.py` `ByteFixtureParity`, `CommandLineParity`, `DeviationCases` |
| Linux process safety: pidfd (kernel ≥ 6.9) | Ported | `tests/preflight.rs`, `abort_kills_the_whole_live_group_and_reaps_the_leader` |
| Linux process safety: `kill(-pgid)` fallback (kernel < 6.9) | Ported | `pre_6_9_kernel_selects_the_verified_kill_fallback`; merlin canary 2026-12-23 (PR #74 comment 7985414898) |
| macOS arm64 build and clippy | Partial | CI `rust-agent` macos-15 job (often cancelled for runner capacity) |
| macOS probe parsers (`ps`, sysctl, `system_profiler`) | Ported | `tests/run_macos_source.py`, `tests/macos_source.rs` |
| macOS launchd plist | Partial | `tests/launchd_plist_test.py` (never loaded by a real launchd: B1) |
| B1 macOS arm64 runtime | Missing | none (no macOS hardware run yet) |
| B2 live GPU inventory: `/vram` matched `nvidia-smi` per PID | Ported | merlin canary 2026-12-23 (PR #74 comment 7985414898) |
| B2 GPU placement, tensor split, mmproj, layout apply, bench | Missing | none |
| B2 live AMD GPUs | Missing | none |
| B3 real sd-server, whisper-server, piper | Missing | none |
| B4 real kernel-6.8 host | Ported | merlin canary 2026-12-23 (PR #74 comment 7985414898) |
| B4 adoption across a real v0.9.7 → Rust swap | Ported | merlin canary 2026-12-23 (PR #74 comment 7985414898) (qwen-image only; exec-wrapper rows restarted, C42) |
| B4 agent restart re-adopts running services | Ported | merlin canary 2026-12-23 (PR #74 comment 7985414898) |
| B4 in-place Rust → Rust upgrade (install-agent.sh, adoption, stop/start, restart) | Ported | merlin upgrade 2026-12-24 (PR #74 comment 8041996940) |
| B4 stop and start of a real workload | Ported | merlin canary 2026-12-23 (PR #74 comment 7985414898) |
| B4 rollback to v0.9.7 on hardware (`install-agent.sh --rollback`) | Ported | merlin canary 2026-12-23 (PR #74 comment 7985414898) |
| B4 reboot or power loss | Missing | none |
| B5 real Hugging Face pull | Ported | `../tests/hardware/run_hf_pull_live.sh` (opt-in `WITCHGRID_LIVE_HF=1`; 2026-12-23: `ggml-org/tiny-llamas` `stories15M-q4_0.gguf`, sha256 and Rust == v0.9.7) |
| B6 real v0.9.2 binaries and legacy installs | Missing | none (no v0.9.2 artifact exists) |
| B8 true D-state stuck group | Partial | `../tests/hardware/dstate_stuck_group.py` (opt-in `WITCHGRID_HW_DSTATE=1`; 2026-12-23, kernel 7.2: group member parked in D by an unanswered FUSE READ (`fuse_stall.py`, fusermount3, no sudo), D before and >= 1 s after SIGKILL; stop 202 with the `StopStuckGroupRelease` report, row stopped / listed stopping, tick SIGKILLs, row unlisted and port free once the group empties, Rust == v0.9.7 except decided timing and Rust's 409 on the stuck port. the `kill(-pgid)` fallback also passes, forced on the debug build. Not covered: a real disk/NFS hang, an actual pre-6.9 kernel (merlin, 6.8)) |
| B9 https peers beyond loopback throwaway certs | Partial | `../tests/hardware/https_ca_chain.py` (opt-in `WITCHGRID_HW_HTTPS=1`; 2026-12-23: private root → intermediate → leaf on 192.168.122.1 and `wg-b9.test`, root-only bundle; untrusted root, SAN mismatch, expired leaf, missing intermediate fail closed on Rust and v0.9.7; agent and CP. Not covered: system trust store and public CAs, revocation, a second host) |
