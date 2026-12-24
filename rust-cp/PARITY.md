# Rust CP feature checklist (vs v0.9.7)

Bar: feature parity with v0.9.7, better where v0.9.7 is defective. What each C-number changes for an operator: [rust-agent/DEVIATIONS.md](../rust-agent/DEVIATIONS.md). Agent: [rust-agent/PARITY.md](../rust-agent/PARITY.md).

Older prose (numbered differences 1-35, the reproduced-defect list behind issues #19-#70, v0.9.2 shape analysis): [03e3352](https://github.com/Schneewolf-Labs/Witchgrid/blob/03e3352/rust-cp/PARITY.md).

Python classes are in `tests/cp_parity.py` unless a file is named. snake_case names are Rust `#[test]` functions in `tests/cp_integration.rs` or unit tests under `src/` (module prefix dropped). `…` means more tests cover the row.

## Rows

| Feature | Status | Test(s) |
| --- | --- | --- |
| Startup config, `WITCHGRID_CP_HOST`/`_PORT`, data dir | Ported | `Database.test_fresh_schema_and_seeded_profiles_match`, `curl_auth_cfg_is_resolved_like_the_db_and_retired` |
| SQLite schema, seeding, legacy migrations | Ported | `Database`, `LegacySchema`, `schema_is_idempotent_and_seeds_once` |
| Auth tiers (bearer, `_auth_token`, `PROTECT_READ`/`_INFERENCE`) | Ported | `Auth`, `auth_tiers_with_shared_secret` |
| Dispatch (exact-then-prefix, raw target) | Ported | `Routing.test_health_unknown_and_raw_target_matching` |
| `POST /register`, heartbeats, `GET /nodes`, node PATCH | Ported (C81, #19) | `Registry.test_register_validation`, `Registry.test_malformed_hardware_keeps_heartbeats_and_listing_on_rust_c81`, `Registry.test_patch_node_statuses`, `Registry.test_agent_url_userinfo_and_connected_host`, … |
| Staleness window | Ported | `Registry.test_stale_nodes_stay_listed_with_operator_state`, `staleness_gates_live_nodes_and_fanout` |
| `/services` fan-out and stale cache | Ported | `Services.test_fanout_stale_cache_and_headers` |
| Stop proxy (forwards `grace_s`/`report`) | Ported | `Services.test_stop_proxy`, `stop_forwards_grace_and_report_to_the_owning_agent`, `stop_budget_reads_grace_like_the_agent` |
| `/resolve`, `/api/ready` | Ported | `Resolve.test_resolve_and_ready_health_paths`, `SdReadiness` |
| Profiles, versions, aliases | Ported (C85 fixed, #32) | `Names.test_invalid_names_missing_alias_and_collisions`, `name_rules_c85`, `profile_and_alias_names_are_validated_on_write`, `Profiles.test_aliases_and_collisions`, … |
| Spawn and capacity-aware placement, preview | Ported | `Spawn.test_validation_catalog_capacity_and_ports`, `Preview.test_placement_preview_matrix`, `Preview.test_many_gpu_nodes_pick_the_same_subset` |
| Node-scoped and owner proxies (llama_cpp, auto-restart, kill, log, scan-dirs, delete) | Ported | `Proxies.test_node_llama_cpp_and_auto_restart`, `Proxies.test_kill_log_scan_dirs_and_model_delete` |
| `/v1/llama` buffered proxy | Ported | `LlamaProxy.test_existing_service_buffered_forwarding`, `LlamaProxy.test_slow_headers_and_long_stream_gaps` |
| `/v1/llama` SSE streaming | Ported | `LlamaProxy.test_sse_streaming_order_framing_and_disconnect`, `SseBackpressure.test_slow_client_on_a_fast_stream` |
| Auto-spawn (catalog, pinned, local, shared join) and readiness | Ported | `LlamaProxy.test_auto_spawn_branches_and_readiness`, `LlamaProxy.test_concurrent_cold_start_spawns_once` |
| Inference auth tier | Ported (C73) | `LlamaProxy.test_inference_auth_tier`, `llama_proxy_inference_auth_tier` |
| Routing through an agent outage | Ported | `AgentOutage.test_routing_while_the_agent_is_down_hung_stale_and_back` |
| https agent URLs | Ported (private CA chain on a non-loopback IP and DNS name; public CA, second host: B9 Partial) | `AgentTransport.test_https_agent_with_a_trusted_certificate`, `../tests/hardware/https_ca_chain.py` (opt-in `WITCHGRID_HW_HTTPS=1`) |
| Shared LoRA join placement (`find_shared_join`) | Ported | `LlamaProxy.test_auto_spawn_branches_and_readiness`, `Layout.test_document_shapes_shared_servers_and_stopping_processes` |
| Layout planner | Ported (C66) | `layout::tests::*`, `the_instance_already_in_place_is_current_not_the_first_listed`, `cross_node_move_to_a_later_node_converges`, `Layout.test_document_and_plan_golden_cases`, … |
| Layout apply, runs, rollback | Ported (C66-C69) | `Layout.test_apply_cross_node_move_converges_on_rust_c66`, `layout_apply_refuses_bad_wait_s_and_health_timeout_before_starting`, `layout_runs_left_running_are_failed_at_startup_c68`, `Layout.test_apply_rolls_back_when_health_never_comes`, … |
| Measured `profile_vram` sizing | Ported | `ProfileVram.test_measurements_est_mb_refresh_and_sizing` |
| Catalog, capabilities, transfers fan-out | Ported (C75) | `Catalog.test_catalog_capabilities_and_transfers` |
| `/models/distribute` (peer pulls) | Ported (C75) | `Distribute.test_sources_validation_and_agent_replies`, `fleet_interop.py` `ModelDistribute` |
| Hugging Face search, files, card, discover, `pull_hf` | Ported (C74, C75; fake curl, real HF: B5) | `HfDiscovery.test_search_files_card_and_discover`, `HfDiscovery.test_card_image_authority_tricks`, `PullHf.test_validation_aliases_and_agent_replies` |
| Settings and `/api/config` | Ported (C72) | `Settings.test_seed_list_update_config_and_restart`, `settings_seed_update_config_and_trusted_authors` |
| `/metrics` | Ported (C63, C64) | `non_numeric_and_non_finite_samples_are_omitted`, `unparsable_stored_hardware_reads_as_no_report`, `metrics_omit_non_numeric_samples`, `metrics_skip_malformed_gpu_entries_for_their_node_only`, … |
| `/api/state`, `/events` | Ported | `State.test_snapshot_shapes_unreachable_slow_and_stale_agents`, `Events.test_preamble_changes_keepalive_and_client_disconnect` |
| Bench | Ported (C72, C88) | `Bench.test_validation_lifecycle_error_paths_and_cleanup`, `Bench.test_slow_completion_headers`, `Bench.test_rows_left_in_flight_are_finished_at_startup_on_rust_c72` |
| DB backup loop | Ported (C87) | `Backup.test_interval_naming_stamps_and_pruning`, `BackupEdges.test_unsafe_dir_mkdir_failure_and_unparsable_settings`, `backup_loop_writes_stamps_prunes_and_survives_bad_settings_c87`, `the_shared_connection_stays_usable_while_a_backup_runs` |
| Persistence, WAL recovery, CP swap on one DB | Ported | `Handoff`, `WalRecovery`, `BackupRestore`, `CpSwap` |
| Bounded request bodies (30 s body deadline, 408) | Ported (C65) | `a_stalled_body_on_a_matched_route_gets_408_and_closes`, `a_stalled_auth_token_body_gets_408_and_closes`, `an_unmatched_route_answers_404_without_waiting_for_the_body`, `stalled_bodies_do_not_hold_the_connection_cap`, … |
| Graceful shutdown (bounded drain, WAL checkpoint) | Ported | `shutdown_ends_open_event_streams_and_checkpoints_the_wal`, `shutdown_drain_is_bounded_by_the_drain_timeout` |
| MCP server (`POST`/`GET /mcp`, all tools) | Ported (Python SDK only; other clients: B7) | `Mcp.test_framing_errors_and_tool_argument_shapes`, `Mcp.test_client_replay_every_tool`, `McpSdkClient`, `mcp_tools_spawn_stop_plan_and_apply_through_the_route_handlers`, … |
| MCP batches and non-objects | Ported (fixed: C76, #57) | `non_objects_and_batches_are_invalid_requests_c76`, `mcp_framing_auth_and_read_tools_match_their_routes`, `Mcp.test_framing_errors_and_tool_argument_shapes` (`MCP_FRAMING_C76`) |
| MCP message without `method` and `id`; bad ids, methods, `params` | Ported (fixed: C76, #57) | `no_id_and_no_method_is_refused_c76`, `ids_methods_and_params_follow_json_rpc_c76`, `mcp_framing_auth_and_read_tools_match_their_routes`, `Mcp.test_framing_errors_and_tool_argument_shapes` |
| MCP notifications | Ported (C76, #57) | `notifications_are_accepted_known_or_not_c76`, `mcp_framing_auth_and_read_tools_match_their_routes`, `Mcp.test_framing_errors_and_tool_argument_shapes` |
| MCP `initialize` protocol version negotiation | Ported (fixed: C76, #57) | `initialize_negotiates_the_protocol_version_c76`, `mcp_framing_auth_and_read_tools_match_their_routes`, `Mcp.test_framing_errors_and_tool_argument_shapes`, `McpSdkClient` |
| MCP `tools/call` arguments checked against `inputSchema` | Ported (fixed: C76, #57) | `tool_arguments_are_checked_against_the_input_schema_c76`, `tool_calls_resolve_names_and_arguments`, `Mcp.test_framing_errors_and_tool_argument_shapes`, `McpSdkClient`, … |
| Dashboard pages and assets | Ported (C91 pages and the C94 script differ from v0.9.7, release digests pinned) | `served_assets_match_the_release_bytes_except_c91_c94`, `dashboard_browser.py` `DashboardBrowser`, `EventsLifecycle` (C94), `FirefoxPages`, `PackagedBinary`, `DashboardPages.test_pages_and_assets_match_the_repo_files` |
| `/ui/*` fragments | Ported (C62, C64) | `UiFragments.test_stats_and_nodes_survive_bad_gpu_numbers_and_unparsable_hardware`, `ui_stats_survive_gpus_without_usable_vram_numbers`, `metrics_ui_nodes_and_stats_survive_unparsable_stored_hardware`, `UiFragments.test_hostile_agent_strings`, … |
| Dashboard actions, polls, `/events` reconnect | Ported | `dashboard_browser.py` `ActionErrors`, `ProtectedReads`, `EventsReconnect` |
| CLI (`witchgrid-inspect`, shipped with the agent) | Ported | `../rust-agent/tests/inspect_parity.py` `ByteFixtureParity`, `CommandLineParity` |
| Fleet interop (CP × agent, six cells) | Ported | `fleet_interop.py` `Matrix`, `AuthBoot` |
| v0.9.2 peers | Partial (synthetic; real binaries: B6) | `fleet_interop.py` `V092PeerCp`, `V092PeerAgent` |
| Real llama-server workload (CPU) | Ported | `real_workload.py` `RealWorkload`, `LayoutApply`, `Adoption`, `MixedFleet` (semantic comparison, green; manual, not in CI) |
| Fixing reproduced v0.9.7 defects | Ported (every filed defect #19-#70, #72, #73 fixed: C30, C47, C55-C64, C66-C85, C87-C89, C91, C95, C96; none carried) | `catalog_placement_ignores_node_models_insertion_order_c89`, `two_instance_cross_node_move_converges_c89`, `Handoff.*`, `LegacySchema.*`, … |
| Readiness wall-clock bounded | Ported (fixed: C70, #45) | `Layout.test_apply_health_wait_is_wall_clock_bounded_on_rust_c70`, `readiness_is_wall_clock_bounded_against_a_hanging_upstream_c70`, `readiness_succeeds_once_health_answers_200` |
| Bench readiness wall-clock bounded | Ported (fixed: C70, #68 readiness half) | `bench_readiness_is_wall_clock_bounded_against_a_hanging_upstream_c70` |
| Bench validates before 202, errors are terminal | Ported (fixed: C71, #65) | `bench_refuses_bad_input_before_writing_a_row_c71`, `typed_parameters_are_bounded_c71`, `Bench.test_readiness_timeout_stops_the_service`, `bench_validation_error_paths_and_cleanup`, … |
| Bench spawn replies without an id | Ported (fixed: C71, #66) | `bench_unusable_spawn_replies_are_errors_and_cleaned_up_c71`, `spawn_replies_without_a_usable_id_are_named_c71`, `Bench.test_validation_lifecycle_error_paths_and_cleanup` |
| Settings validated before any write, unknown keys `ignored` | Ported (fixed: C72, #50) | `bad_bodies_are_refused_whole_c72`, `the_dashboard_bodies_are_accepted_c72`, `valid_bodies_are_written_in_body_order_as_text_c72`, `Settings.test_seed_list_update_config_and_restart`, … |
| Bench rows left in flight by a restart | Ported (fixed: C72, #68 stale-rows half) | `bench_runs_left_in_flight_are_errors_at_startup_c72`, `bench_rows_left_in_flight_are_finished_at_startup_c72`, `Bench.test_rows_left_in_flight_are_finished_at_startup_on_rust_c72`, `Handoff.*`, … |
| Bench on CPU-only nodes, `build_hash` text, NUL-safe reads | Ported (fixed: C88, #67) | `build_hash_is_stored_as_text_c88`, `the_excerpt_keeps_a_nul_c88`, `bench_cpu_nodes_numeric_build_hash_and_nul_text_c88`, `Bench.test_validation_lifecycle_error_paths_and_cleanup`, … |
| `/ui/nodes` drift badge for Rust agents; auto-restart GET 405 | Ported (fixed: C88, #70 in part; C79) | `rust_agents_at_this_version_draw_no_drift_badge_c88`, `fleet_interop.py` `1.ui-drift-badges-as-expected-per-cp-c88`, `real_workload.py` `M1.ui-drift-badges-as-expected-per-cp-c88` |
| Unpinned catalog placement by registration order | Ported (fixed: C89, #70) | `catalog_placement_ignores_node_models_insertion_order_c89`, `unpinned_catalog_placement_ignores_heartbeat_order_and_matches_the_preview_c89`, `fleet_interop.py` `8c.unpinned-both-fit-as-expected-per-cp-c89` |
| Layout cross-node move with two live instances | Ported (fixed: C89, #70) | `two_instance_cross_node_move_converges_c89`, `fleet_interop.py` `8c.cross-node-move-as-expected-per-cp-c89` |
| HF card cache keeps only successful fetches | Ported (fixed: C74, #51) | `card_fetch_outcomes_c74`, `failed_cards_expire_and_are_bounded_c74`, `hf_card_failed_fetch_is_not_persisted_c74`, `hf_card_failed_fetch_is_retried_from_memory_c74`, … |
| HF card with odd metadata and tags is 200 | Ported (fixed: C74, #52) | `non_object_metadata_and_odd_tags_give_a_card_c74`, `cards_from_metadata`, `hf_card_odd_metadata_and_tags_are_200_c74`, `HfDiscovery.test_search_files_card_and_discover` |
| HF search, files, discover share one bounded 502 | Ported (fixed: C74, #53) | `upstream_error_bodies_are_bounded_on_a_char_boundary_c74`, `hf_upstream_errors_share_a_bounded_shape_c74`, `hf_routes_exec_curl_from_path_with_the_release_argv`, `HfDiscovery.test_search_files_card_and_discover` |
| Transfers and capabilities fan-out, `x-witchgrid-unreachable` | Ported (fixed: C75, #54) | `transfers_merge_keeps_objects_and_fails_non_arrays_c75`, `unreachable_header_names_nodes_as_one_valid_value_c75`, `fan_outs_name_failed_nodes_and_keep_valid_transfers_c75`, `Lab.take_unreachable`, … |
| Pull targets, replies | Ported (fixed: C75, #55) | `pull_replies_pass_objects_wrap_the_rest_and_keep_errors_c75`, `distribute_and_pull_hf_refuse_unusable_targets_c75`, `pull_replies_report_acceptance_and_keep_agent_errors_c75`, `PullHf.test_validation_aliases_and_agent_replies`, … |
| Catalog lists reachable nodes only | Ported (fixed: C75, #56) | `catalog_reachable_skips_stale_and_urlless_nodes_c75`, `catalog_lists_only_reachable_nodes_c75`, `Catalog.test_catalog_capabilities_and_transfers`, `DashboardBrowser.test_pages_render_and_poll_the_same_on_both_cps` |
| Body `_auth_token` admits but is not forwarded | Ported (fixed: C73, #42) | `the_body_token_is_not_forwarded_c73`, `llama_proxy_body_token_authorizes_but_is_not_forwarded_c73`, `llama_proxy_inference_auth_tier`, `LlamaProxy.test_inference_auth_tier` |
| `/v1/llama` upstream relay, whole bodies, names, headers | Ported (fixed: C77, #37-#40, #43) | `llama::tests::*_c77`, `llama_proxy_does_not_pass_a_truncated_body_as_complete_c77`, `llama_proxy_never_forwards_the_cp_secret_in_headers_c77`, `RcDifferences.test_diff_14_response_extras`, … |
| Catalog rows without ingredients, non-object spawn replies, pinned reply without port | Ported (fixed: C78, #24, #28, #44) | `catalog_rows_without_ingredients_are_sized_by_weights_c78`, `non_object_spawn_replies_are_named_502s_c78`, `pinned_spawn_port_recovers_the_port_the_agent_binds_c78`, … |
| Path names exclude the query, llama_cpp method/bodies, auto-restart PUT, scan-dirs null | Ported (fixed: C79, #21, #29, #30, #35) | `the_query_is_split_off_the_path_c79`, `llama_cpp_bodies_c79`, `auto_restart_takes_only_booleans_c79`, `scan_dirs_null_extra_reads_c79`, … |
| Pass-through agent replies keep or sniff Content-Type | Ported (fixed: C80, #22, #34) | `agent_content_types_are_relayed_or_sniffed_c80`, `relay_keeps_the_agent_status_body_and_type_c80`, `log_proxy_relays_the_agent_content_type_c80`, `pass_through_replies_relay_the_agent_content_type_c80`, … |
| Malformed hardware vs heartbeat, `GET /nodes` | Ported (fixed: C81, #19) | `hardware_samples_skip_what_cannot_be_read_c81`, `gpu_view_skips_unbuildable_entries_c81`, `nodes_survive_malformed_hardware_c81`, `Registry.test_malformed_hardware_keeps_heartbeats_and_listing_on_rust_c81`, … |
| Catalog spawn no GPU can hold is 503 | Ported (fixed: C82, #23) | `spawn_capacity_errors_and_device_follow_what_is_sent_c82`, `spawn_and_preview_place_catalog_rows_without_ingredients_c78`, `Spawn.test_validation_catalog_capacity_and_ports` |
| Spawn reply `device` follows `gpus`; forced CPU; unknown `default_device` refused | Ported (fixed: C82, #25) | `spawn_device_follows_the_gpus_sent_c82`, `unknown_stored_default_device_is_refused_c82`, `spawn_capacity_errors_and_device_follow_what_is_sent_c82`, `Spawn.test_pins_and_devices`, … |
| Explicit placement checked (`gpus`, `node_id`, local, port) | Ported (fixed: C83, #26) | `explicit_and_node_only_placement_and_pinned_shared_join_c83`, `Spawn.test_validation_catalog_capacity_and_ports`, `Spawn.test_pins_and_devices`, `Spawn.test_path_local_and_shared_placement`, … |
| Pinned sharing profile joins a shared server first | Ported (fixed: C83, #27) | `explicit_and_node_only_placement_and_pinned_shared_join_c83`, `Spawn.test_path_local_and_shared_placement` (`C83_LOCAL_SENT`, `shared-pinned`) |
| `DELETE /api/profiles/{p}` 409 lists each node once | Ported (fixed: C84, #31) | `profile_delete_names_each_busy_node_once_c84`, `Profiles.test_delete_with_live_services_names_each_node_once` |
| Placement preview resolves aliases and `default_model` profiles | Ported (fixed: C84, #33) | `preview_resolves_aliases_and_default_model_profiles_c84`, `Preview.test_placement_preview_matrix`, `RcDifferences.test_diff_11_request_bodies_end_at_the_first_nul` |
| Dashboard pages match the path before the query | Ported (fixed: C87, #63) | `pages_match_the_path_before_the_query_c87`, `pages_with_a_query_serve_the_page_c87`, `DashboardPages.test_pages_and_assets_match_the_repo_files`, `DashboardBrowser.test_every_dashboard_action_matches_on_both_cps` |
| Dashboard targets: pickers, `/ui/catalog`, `/ui/missing` offer only nodes the CP accepts | Ported (fixed: C91, #61) | `dashboard_targets_are_live_nodes_only_but_every_node_is_drawn_c91`, `node_pickers_offer_only_live_targets_c91`, `UiFragments.test_fragments_for_a_realistic_fleet`, `UiFragments.test_hostile_agent_strings`, `dashboard_browser.py` `c91_normalize`, … |
| Dashboard live panels refresh on `/events` pushes and after stop/toggle/kill/deploy | Ported (fixed: C91, #62) | `live_panels_refresh_on_a_custom_trigger_c91`, `DashboardBrowser.test_events_pushes_refresh_the_same_on_both_cps` (`LIVE_REFRESH_AFTER_PUSH`), `DashboardBrowser.test_every_dashboard_action_matches_on_both_cps` (`C91_DIRECT_REFRESH`), … |
| `GET /nodes` liveness next to operator `state` (handoff defect 2) | Ported (fixed: C95, #20) | `nodes_report_liveness_next_to_operator_state_c95`, `Registry.test_stale_nodes_stay_listed_with_operator_state`, `Lab.take_up`, … |
| Backup loop settings, names, timing | Ported (fixed: C87, #69) | `foreign_names_are_never_counted_or_pruned_c87`, `unparsable_settings_fall_back_to_the_defaults_with_a_warning_c87`, `the_first_pass_waits_only_for_a_recent_backup_c87`, `the_first_backup_comes_shortly_after_startup_c87`, … |
| Reports its real version (C30 reversed, #72) | Ported | `health_unknown_routes_and_out_of_slice_routes`, `metrics::tests::*`, `initialize_negotiates_the_protocol_version_c76`, `tests/version.rs`, … |
| Linux x86-64 package, reproducible build, glibc floor, unit | Ported | `scripts/check-reproducible.sh`, `scripts/check-glibc-floor.sh`, `scripts/verify-units.sh` |
| CP install under a real systemd | Missing | none (runbook in `README.md` not run on hardware: B4) |
| Rust CP on production hardware | Missing | none (merlin canary ran the Rust agent under the v0.9.7 CP) |
| macOS arm64 build | Partial | CI `rust-cp` macos-15 job (often cancelled for runner capacity) |
| macOS arm64 runtime and package | Missing | none (no macOS hardware run yet; not packaged: B1) |
