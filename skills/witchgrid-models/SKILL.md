---
name: witchgrid-models
description: Use when searching, pulling, distributing, deleting, or benchmarking GGUF models, or creating and updating Witchgrid service profiles and aliases.
---

# witchgrid-models

Runbook for managing the GGUF model catalog, HuggingFace downloads, LAN peer distribution, profiles, zero-downtime aliases, and hardware benchmarks on Witchgrid.

## Inspect Before Downloading

1. Call `list_catalog` (or read `witchgrid://catalog`) to check whether the GGUF already exists on **any** reachable node.
   - If another LAN node already holds it, **copy over LAN with `distribute_model`** instead of re-downloading from HuggingFace.
2. Call `list_capabilities` to see which nodes can run each profile with current binaries and disk files.
3. Call `list_transfers` to verify no duplicate download or peer copy is already in flight.
4. If local GGUFs were added on disk or live outside default paths, trigger `rescan_node(node_id)` for an immediate catalog refresh, or inspect/update scan directories with `manage_scan_dirs(node_id, extra?)` (omitting `extra` reads; passing `extra: [...]` updates and triggers a rescan).

## Pulling & Distributing GGUF Models

- **From HuggingFace:**
  1. `hf_discover(sort?, limit?)` to browse trending/popular GGUFs, `hf_search(q)` to search by query, and `hf_card(repo)` to inspect a repo's model card summary (trusted quantizers are configured in `hf_trusted_authors`, inspectable via `get_config`).
  2. `hf_files(repo)` — inspect exact quant filenames and byte sizes (`Q4_K_M`, `Q6_K`, `Q8_0`, etc.) against target node free disk and VRAM/RAM (`list_nodes`).
  3. `pull_hf_model(repo, file, target_node, alias?)` — starts an async download on `target_node`.
  4. Poll `list_transfers` until complete, then verify the alias appears in `list_catalog`.
- **LAN peer copy:**
  - `distribute_model(alias, target_node)` pulls from a peer node that already has `alias` (even if that peer is `draining` or `disabled`, as long as its agent is reachable). Track with `list_transfers`.
- **Cleanup:**
  - Confirm no running service or active profile depends on the file (`list_services`, `list_profiles`), then call `delete_model(node_id, path)` using the exact `path` from `list_catalog`.

## Profiles & Zero-Downtime Aliases

- **Inspect:** `list_profiles`, `get_profile(name)` (or read `witchgrid://profiles/{name}`), `list_aliases`.
- **Create:** `create_profile(name, profile)` — specify `intent` (e.g. `role`, `context`, `slots`), `model_alias` (preferred over hardcoded `default_model` so placement works across nodes), `device` (`"auto"`, `"gpu"`, or `"cpu"`), optional `idle_timeout_secs`, and optional `pin`.
- **Update safely:** Always call `get_profile(name)` first, modify the returned object, and send the complete object to `update_profile(name, profile)` (replaces the stored spec and bumps its version; the `/profiles` Web UI also preserves advanced fields like `share_group`, `arch`, `pin`, and `idle_timeout_secs`). For live services that must restart with the new config, prefer `plan_layout` + `apply_layout` with `profile_patches` for atomic rollback.
- **Delete:** `delete_profile(name)` refuses (`409`) if any alias points to it or any service is still running it — re-point/delete aliases (`delete_alias`) and stop services first.
- **Zero-downtime model swap via aliases:**
  1. Create the new versioned profile (e.g. `chat-qwen3-v2`) and spawn it alongside the current profile (`preview_placement` -> `spawn_service` or `plan_layout` -> `apply_layout`).
  2. Wait until `check_ready(profile="chat-qwen3-v2")` returns `ready: true`, and optionally verify generation via `probe_inference("chat-qwen3-v2")`.
  3. Atomically re-point the client-facing alias: `upsert_alias(alias_name="chat", target_profile="chat-qwen3-v2")`.
  4. Confirm traffic resolves to the new endpoint (`resolve_profile("chat")` or `GET /v1/models`), then stop the old service (`stop_service`).

## Benchmarking New Models or Hardware

Before committing a new quant or node to production:
1. Call `run_bench(target_node, profile_name, prompt, device?, n_predict=100, repetitions=3)` — pass `device: "cpu"` or `"gpu"` to compare CPU vs GPU throughput even on GPU nodes (also available in `/bench`).
2. Poll `get_bench(id)` (or `get_bench()` to compare recent runs) and check prompt-eval tok/s, generation tok/s, and TTFT.
3. Verify GPU/CPU temps and memory headroom in `list_nodes` under load before pinning the profile into the steady-state layout.
