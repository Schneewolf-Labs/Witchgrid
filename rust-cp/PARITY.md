# Rust CP feature checklist (vs v0.9.7)

Bar: feature parity with v0.9.7, better where v0.9.7 is defective. Intentional differences (including the numbered "rust-cp difference N" that code comments cite): [rust-agent/DEVIATIONS.md](../rust-agent/DEVIATIONS.md). Agent checklist: [rust-agent/PARITY.md](../rust-agent/PARITY.md). The earlier prose (numbered differences 1-35, the reproduced-defect list behind issues #19-#70, v0.9.2 shape analysis) is at [03e3352](https://github.com/Schneewolf-Labs/Witchgrid/blob/03e3352/rust-cp/PARITY.md). Python classes are in `tests/cp_parity.py` unless a file is named; `cp_integration::` names are in `tests/cp_integration.rs`, other snake_case names are unit tests under `src/`.

## Rows

| Feature | Status | Test(s) |
| --- | --- | --- |
| Startup config, `WITCHGRID_CP_HOST`/`_PORT`, data dir | Ported | `Database.test_fresh_schema_and_seeded_profiles_match`, `curl_auth_cfg_is_resolved_like_the_db_and_retired` |
| SQLite schema, seeding, legacy migrations | Ported | `Database`, `LegacySchema`, `db::tests::schema_is_idempotent_and_seeds_once` |
| Auth tiers (bearer, `_auth_token`, `PROTECT_READ`/`_INFERENCE`) | Ported | `Auth`, `cp_integration::auth_tiers_with_shared_secret` |
| Dispatch (exact-then-prefix, raw target) | Ported | `Routing.test_health_unknown_and_raw_target_matching` |
| `POST /register`, heartbeats, `GET /nodes`, node PATCH | Ported | `Registry.test_register_validation`, `Registry.test_patch_node_statuses`, `Registry.test_agent_url_userinfo_and_connected_host`, `cp_integration::inventory_refresh_and_gpu_usage_view` |
| Staleness window | Ported | `Registry.test_stale_nodes_stay_listed_with_operator_state`, `cp_integration::staleness_gates_live_nodes_and_fanout` |
| `/services` fan-out and stale cache | Ported | `Services.test_fanout_stale_cache_and_headers` |
| Stop proxy (forwards `grace_s`/`report`) | Ported | `Services.test_stop_proxy`, `cp_integration::stop_forwards_grace_and_report_to_the_owning_agent`, `stop_budget_reads_grace_like_the_agent` |
| `/resolve`, `/api/ready` | Ported | `Resolve.test_resolve_and_ready_health_paths`, `SdReadiness` |
| Profiles, versions, aliases | Ported | `Profiles.test_crud_validation_versioning_and_seeding`, `Profiles.test_aliases_and_collisions` |
| Spawn and capacity-aware placement, preview | Ported | `Spawn.test_validation_catalog_capacity_and_ports`, `Preview.test_placement_preview_matrix`, `Preview.test_many_gpu_nodes_pick_the_same_subset` |
| Node-scoped and owner proxies (llama_cpp, auto-restart, kill, log, scan-dirs, delete) | Ported | `Proxies.test_node_llama_cpp_and_auto_restart`, `Proxies.test_kill_log_scan_dirs_and_model_delete` |
| `/v1/llama` buffered proxy | Ported | `LlamaProxy.test_existing_service_buffered_forwarding`, `LlamaProxy.test_slow_headers_and_long_stream_gaps` |
| `/v1/llama` SSE streaming | Ported | `LlamaProxy.test_sse_streaming_order_framing_and_disconnect`, `SseBackpressure.test_slow_client_on_a_fast_stream` |
| Auto-spawn (catalog, pinned, local, shared join) and readiness | Ported | `LlamaProxy.test_auto_spawn_branches_and_readiness`, `LlamaProxy.test_concurrent_cold_start_spawns_once` |
| Inference auth tier | Ported | `LlamaProxy.test_inference_auth_tier`, `cp_integration::llama_proxy_inference_auth_tier` |
| Routing through an agent outage | Ported | `AgentOutage.test_routing_while_the_agent_is_down_hung_stale_and_back` |
| https agent URLs | Ported | `AgentTransport.test_https_agent_with_a_trusted_certificate` (loopback certs only: B9) |
| Shared LoRA join placement (`find_shared_join`) | Ported | `LlamaProxy.test_auto_spawn_branches_and_readiness`, `Layout.test_document_shapes_shared_servers_and_stopping_processes` |
| Layout planner (C66: the instance already in place is current) | Ported | `layout::tests::*` (C66: `the_instance_already_in_place_is_current_not_the_first_listed`, `cross_node_move_to_a_later_node_converges`, `cross_node_move_to_an_earlier_node_converges`, `same_node_moves_converge`), `Layout.test_document_and_plan_golden_cases` |
| Layout apply, runs, rollback | Ported | `Layout.test_apply_happy_path_pins_and_runs`, `Layout.test_apply_rolls_back_when_health_never_comes`, `Layout.test_apply_cross_node_move_converges_on_rust_c66` (C66), `Layout.test_apply_in_background_and_busy_runs` (C67), `Layout.test_apply_refuses_out_of_range_health_timeout_on_rust_c69` (C69), `RcDifferences.test_diff_28_mcp_thrown_texts` (C67), `Handoff.*` and `LegacySchema.*` (C68: a run left `running` is `failed` after a Rust start; a release rolled back onto it reads it and is not blocked), `cp_integration::layout_apply_refuses_bad_wait_s_and_health_timeout_before_starting` (C67, C69), `cp_integration::layout_runs_interrupted_by_a_restart_are_finished_at_startup` (C68), `cp_integration::layout_apply_background_runs_and_busy_guard`, `layout_api::tests::apply_inputs_are_checked_before_a_run_starts_c67_c69`, `db::tests::layout_runs_left_running_are_failed_at_startup_c68`, `real_workload.py` `LayoutApply` |
| Measured `profile_vram` sizing | Ported | `ProfileVram.test_measurements_est_mb_refresh_and_sizing` |
| Catalog, capabilities, transfers fan-out | Ported | `Catalog.test_catalog_capabilities_and_transfers` |
| `/models/distribute` (peer pulls) | Ported | `Distribute.test_sources_validation_and_agent_replies`, `fleet_interop.py` `ModelDistribute` |
| Hugging Face search, files, card, discover, `pull_hf` | Ported | `HfDiscovery.test_search_files_card_and_discover`, `HfDiscovery.test_card_image_authority_tricks`, `PullHf.test_validation_aliases_and_agent_replies` (fake curl; real HF: B5) |
| Settings and `/api/config` | Ported | `Settings.test_seed_list_update_config_and_restart` |
| `/metrics` | Ported | `Metrics.test_exposition_numbers_staleness_and_label_injection`, `metrics_skip_malformed_gpu_entries_for_their_node_only`, `metrics_omit_non_numeric_samples` (C63), `metrics::tests::non_numeric_and_non_finite_samples_are_omitted` (C63), `metrics::tests::unparsable_stored_hardware_reads_as_no_report` (C64) |
| `/api/state`, `/events` | Ported | `State.test_snapshot_shapes_unreachable_slow_and_stale_agents`, `Events.test_preamble_changes_keepalive_and_client_disconnect` |
| Bench | Ported | `Bench.test_validation_lifecycle_error_paths_and_cleanup`, `Bench.test_slow_completion_headers`, `Bench.test_stale_running_rows_are_reaped_at_startup` |
| DB backup loop | Ported | `Backup.test_interval_naming_stamps_and_pruning`, `BackupEdges.test_unsafe_dir_mkdir_failure_and_unparsable_settings`, `the_shared_connection_stays_usable_while_a_backup_runs` |
| Persistence, WAL recovery, CP swap on one DB | Ported | `Handoff`, `WalRecovery`, `BackupRestore`, `CpSwap` |
| Bounded request bodies (C65: 30 s body deadline, 408 + close; unmatched routes 404 without reading the body) | Ported | `server::tests::a_stalled_body_on_a_matched_route_gets_408_and_closes`, `a_stalled_auth_token_body_gets_408_and_closes`, `an_unmatched_route_answers_404_without_waiting_for_the_body`, `stalled_bodies_do_not_hold_the_connection_cap`, `a_slow_body_inside_the_deadline_still_succeeds` |
| Graceful shutdown (bounded drain, WAL checkpoint) | Ported | `cp_integration::shutdown_ends_open_event_streams_and_checkpoints_the_wal`, `shutdown_drain_is_bounded_by_the_drain_timeout` |
| MCP server (`POST`/`GET /mcp`, all tools) | Ported | `Mcp.test_framing_errors_and_tool_argument_shapes`, `McpSdkClient` (Python SDK only; other clients: B7) |
| Dashboard pages and assets | Ported | `dashboard_browser.py` `DashboardBrowser`, `FirefoxPages`, `PackagedBinary` |
| `/ui/*` fragments | Ported | `UiFragments.test_hostile_agent_strings`, `UiFragments.test_fragment_edge_values_and_release_errors`, `UiFragments.test_stats_and_nodes_survive_bad_gpu_numbers_and_unparsable_hardware` (C62, C64), `ui_stats_survive_gpus_without_usable_vram_numbers` (C62), `metrics_ui_nodes_and_stats_survive_unparsable_stored_hardware` (C64) |
| Dashboard actions, polls, `/events` reconnect | Ported | `dashboard_browser.py` `ActionErrors`, `ProtectedReads`, `EventsReconnect` |
| CLI (`witchgrid-inspect`, shipped with the agent) | Ported | `../rust-agent/tests/inspect_parity.py` `ByteFixtureParity`, `CommandLineParity` |
| Fleet interop (CP × agent, six cells) | Ported | `fleet_interop.py` `Matrix`, `AuthBoot` |
| v0.9.2 peers | Partial | `fleet_interop.py` `V092PeerCp`, `V092PeerAgent` (synthetic; real binaries: B6) |
| Real llama-server workload (CPU) | Ported | `real_workload.py` `RealWorkload`, `Adoption`, `MixedFleet` |
| Fixing reproduced v0.9.7 defects | Partial | C47, C55-C64 and C66-C71 fixed (`LlamaProxy.test_concurrent_cold_start_spawns_once`, `UiFragments.test_fragment_edge_values_and_release_errors`, `UiFragments.test_stats_and_nodes_survive_bad_gpu_numbers_and_unparsable_hardware`, `Layout.test_apply_cross_node_move_converges_on_rust_c66`, `Layout.test_apply_in_background_and_busy_runs`, `Layout.test_apply_refuses_out_of_range_health_timeout_on_rust_c69`, `Bench.test_validation_lifecycle_error_paths_and_cleanup`, `Handoff.*`, `LegacySchema.*`); 43 still reproduced (issues #19-#70, list at 03e3352; its layout-apply entries for `wait_s` (#47), the restart-orphaned run (#48) and unbounded `health_timeout_s` (#49), and its bench entries for late validation and non-terminal error rows (#65) and spawn replies without an id (#66), are fixed) |
| Readiness wall-clock bounded (C70, #45) | Fixed | `Layout.test_apply_health_wait_is_wall_clock_bounded_on_rust_c70`, `llama::tests::readiness_is_wall_clock_bounded_against_a_hanging_upstream_c70`, `llama::tests::readiness_succeeds_once_health_answers_200` |
| Bench readiness wall-clock bounded (C70, #68 readiness half; stale rows not covered) | Fixed | `cp_integration::bench_readiness_is_wall_clock_bounded_against_a_hanging_upstream_c70` |
| Bench validates before 202, errors are terminal (C71, #65) | Fixed | `cp_integration::bench_refuses_bad_input_before_writing_a_row_c71`, `cp_integration::bench_validation_error_paths_and_cleanup`, `bench::tests::typed_parameters_are_bounded_c71`, `Bench.test_validation_lifecycle_error_paths_and_cleanup`, `Bench.test_readiness_timeout_stops_the_service` |
| Bench spawn replies without an id are errors, service stopped by port (C71, #66) | Fixed | `cp_integration::bench_unusable_spawn_replies_are_errors_and_cleaned_up_c71`, `bench::tests::spawn_replies_without_a_usable_id_are_named_c71`, `Bench.test_validation_lifecycle_error_paths_and_cleanup` |
| Reports its real version (C30 reversed, #72) | Ported | `/healthz`, `/api/config`, MCP `serverInfo`, `witchgrid_build_info` report the crate version: `cp_integration::health_unknown_routes_and_out_of_slice_routes` and the other pinned cp_integration tests, `metrics::tests::*`, `mcp::tests::initialize_negotiates_like_the_release`; each CP its own version in cp_parity (`Lab.reports_cp_version`) and dashboard_browser (`cp_version_mask`, 34/34 on 53e1514); `--version` and startup log: `tests/version.rs`. The `/ui/nodes` drift badge still compares with `0.9.7` (DEVIATIONS C30). |
| Linux x86-64 package, reproducible build, glibc floor, unit | Ported | `scripts/check-reproducible.sh`, `scripts/check-glibc-floor.sh`, `scripts/verify-units.sh` |
| CP install under a real systemd | Missing | none (runbook in `README.md` not run on hardware: B4) |
| Rust CP on production hardware | Missing | none (merlin canary ran the Rust agent under the v0.9.7 CP) |
| macOS arm64 build | Partial | CI `rust-cp` macos-15 job (often cancelled for runner capacity) |
| macOS arm64 runtime and package | Missing | none (no macOS hardware run yet; not packaged: B1) |
