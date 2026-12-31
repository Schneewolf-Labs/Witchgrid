---
name: witchgrid-layout
description: Use when placing, spawning, moving, rebalancing, or stopping Witchgrid inference services across GPUs and CPU nodes using declarative layouts or capacity previews.
---

# witchgrid-layout

Runbook for placing, moving, scaling, and stopping Witchgrid inference services without GPU OOMs or surprise downtime.

## Golden Rule: Dry-Run Before Mutating

- **Declarative multi-service changes / moves / tight VRAM:** `get_layout` -> edit `desired` -> `plan_layout` -> verify steps/headroom/downtime -> `apply_layout(confirm: true)`.
- **Single ad-hoc spawn:** `preview_placement` -> inspect chosen `node_id`, `gpu_indices` / `cpu_only`, and `est_mb` -> `spawn_service` -> verify with `check_ready`.

Prefer `plan_layout` + `apply_layout` over manual `stop_service` + `spawn_service` whenever moving services, changing profile settings (like context length), or packing tight GPUs: `apply_layout` re-measures real VRAM after every step, waits for health, and automatically rolls back on failure.

## Declarative Layout Workflow

1. **Fetch measured state:** Call `get_layout` (or read `witchgrid://layout`).
   - Each GPU shows `total_mb`, `used_mb`, `free_mb`, and **measured** per-service MB.
   - `desired` lists all currently running services in the exact schema `plan_layout` and `apply_layout` accept:
     ```json
     {"profile": "chat", "node_id": "gpu-node-1", "gpus": [0]}
     ```
   - Use `"gpus": []` to place a service on CPU, or `"gpus": [0, 1]` for multi-GPU tensor split.
2. **Edit `desired` and optional `profile_patches`:**
   - Keep `keep_unlisted: true` (default) to touch only the profiles you list; set `keep_unlisted: false` ONLY when you explicitly want to stop every running service absent from `desired`.
   - Use `profile_patches` to atomically adjust profile intent before restarting, e.g.:
     ```json
     "profile_patches": {"chat": {"intent": {"context": 65536}}}
     ```
     (Pass `null` for a key inside a merge patch to delete it.)
   - Keep `pin: true` (default) so respawns stick to the chosen node/GPUs, or `pin: false` for a temporary placement.
   - `margin_mb` defaults to `512` MB free headroom kept on every GPU at every intermediate step.
3. **Dry-run with `plan_layout` (or `/deploy` Declarative layout UI):**
   - Inspect the ordered steps (`patch_profile`, `stop`, `start`, `restart`), projected GPU MB after each step, and expected service downtime.
   - `plan_layout` enforces both per-GPU VRAM headroom and per-node CPU RAM budgets (returns `409` if desired `gpus: []` services exceed `ram_total_mb - margin_mb`, and warns when exceeding `ram_free_mb - margin_mb`).
   - If `plan_layout` reports an overflow, it names the exact GPU or node RAM bottleneck. Fix by moving a service, shrinking `intent.context`, switching a lightweight model to `gpus: []` (CPU), or ensuring the GGUF exists on the destination node (`list_catalog` / `distribute_model`).
4. **Apply with `apply_layout`:**
   - Pass the exact same `desired` / `profile_patches` / flags plus `"confirm": true`.
   - Default `wait_s` is `120` s and `health_timeout_s` is `300` s. If a large model load exceeds `wait_s`, `apply_layout` returns a `run_id`; poll `get_layout_run(run_id)` (or read `witchgrid://layout/runs/{run_id}`) until `status` reaches `done` or `failed` (rolled back).
   - Applying the already-running layout is a safe no-op.
   - The `/deploy` Web UI also exposes `load live layout` -> `plan (dry run)` -> `apply layout` and recent layout run history.

## Ad-Hoc Spawn, Restart & Stop

1. **Preview capacity first:**
   - `preview_placement(profile_name, node_id?, device?)` checks live nodes, GGUF availability, and VRAM/RAM fit without mutating anything.
2. **Spawn or restart in place:**
   - Auto-placed: `spawn_service(profile, device?)`
   - Pinned: `spawn_service(profile, node_id, gpus=[0], port?, model?, device?)` (use `gpus: []` + `device: "cpu"` for CPU placement).
   - In-place restart (same node, GPUs, and port): `restart_service(id, node_id, grace_s?)`.
3. **Verify live serving:**
   - `resolve_profile(profile)` -> returns `host`, `port`, `base_url`.
   - `check_ready(profile)` -> poll until `ready: true` (`phase: "ready"`), then `probe_inference(profile)` to confirm end-to-end token generation. If stuck in `loading` or `no-service`, inspect `get_service_logs(node_id, id, tail_lines=80)`.
4. **Stop cleanly:**
   - Look up `id` and `node_id` from `list_services`.
   - Call `stop_service(id, node_id, grace_s?)` (default graceful SIGTERM drain before SIGKILL).

## Node Drain & Migration Recipe

1. `set_node_state(node_id="<host>", state="draining")`
2. `get_layout` + `list_catalog` — check which services live on `<host>` and confirm their GGUFs exist on target peers (if missing, run `distribute_model` and wait on `list_transfers`).
3. Build `desired` moving those profiles to live peer nodes/GPUs, then run `plan_layout`.
4. Confirm zero overflows and acceptable downtime, then run `apply_layout(confirm: true)`.
5. Verify via `list_services` that `<host>` runs 0 services.
