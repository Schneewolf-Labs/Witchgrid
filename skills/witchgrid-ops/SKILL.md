---
name: witchgrid-ops
description: Use when inspecting Witchgrid fleet health, diagnosing failed or loading inference services, checking logs, killing stray VRAM hogs, or managing node states and agents.
---

# witchgrid-ops

Operational runbook for inspecting, triaging, and maintaining a Witchgrid v1.0.0 inference cluster via MCP (`POST /mcp`) or direct control-plane HTTP.

## Connecting to Witchgrid

- **Control plane endpoints:**
  - Local on control-plane host: `http://127.0.0.1:8765`
  - LAN hosts: `http://<cp-host>:8765`
  - MCP Streamable HTTP endpoint: `POST <cp_url>/mcp` (JSON-RPC 2.0, MCP `2025-06-18`, 53 tools)
  - OpenAI-compatible root endpoints: `GET <cp_url>/v1/models`, `POST <cp_url>/v1/chat/completions`, `/v1/completions`, `/v1/embeddings` (route by `model` name or alias; `/v1/llama/{profile}/*` also supported)
  - Web dashboard: `<cp_url>/`
- **Auth:** When `auth_enabled: true` (`get_config`), pass `Authorization: Bearer <WITCHGRID_SHARED_SECRET>` on `POST /mcp` and control-tier HTTP routes. In the Web UI, click the topbar auth button to enter a session-scoped bearer token (stored in `sessionStorage` only). Never echo or commit secrets into TOML or logs.
- **MCP config example (`egirl` / TOML):**
  ```toml
  [mcp.servers.witchgrid]
  url = "http://127.0.0.1:8765/mcp"
  # headers = { Authorization = "Bearer $WITCHGRID_SHARED_SECRET" }
  ```
  Restart long-running daemons (`egirl-serve`) after upgrading `witchgrid-cp` so newly added MCP tools are refreshed.
- **Read-only live MCP resources (13):** `witchgrid://status`, `witchgrid://nodes`, `witchgrid://services`, `witchgrid://layout`, `witchgrid://profiles`, `witchgrid://aliases`, `witchgrid://catalog`, `witchgrid://capabilities`, `witchgrid://transfers`, `witchgrid://config`, `witchgrid://metrics`, `witchgrid://idle`, `witchgrid://reservations`.
- **MCP resource templates (3):** `witchgrid://profiles/{name}`, `witchgrid://services/{node_id}/{id}/logs`, `witchgrid://layout/runs/{run_id}`.
- **Built-in MCP prompts:** `fleet-triage`, `rebalance-layout`, `deploy-model`, `drain-node`.

## Failure-First Fleet Triage

Run this sequence whenever inference fails, slows down, or a node looks unhealthy:

1. **Snapshot the fleet:** Call `fleet_status` (or read `witchgrid://status`) and `list_nodes`.
   - Check `liveness` (`live` vs `stale`, `stale_node_seconds` defaults to 90s) and `state` (`active`, `draining`, `disabled`).
   - Check GPU temps, VRAM free MB, system RAM free MB, and any `unmanaged` GPU processes holding VRAM outside Witchgrid.
2. **Audit running services:** Call `list_services`.
   - Flag any row with `alive: false` or running on a `stale` node.
   - Check `resolve_profile(profile)` to see where traffic is routing and `check_ready(profile)` to distinguish `ready`, `loading`, and `no-service`.
3. **Pull logs & verify inference:** Call `get_service_logs(node_id, id, tail_lines=80)` (or read `witchgrid://services/{node_id}/{id}/logs`).
   - Look for CUDA/ROCm/Metal OOM, missing GGUF path, invalid llama-server flag, port bind conflict, or slow model load.
   - Never blindly respawn in a loop before reading the error tail.
   - Once `check_ready(profile)` is `ready`, call `probe_inference(profile)` to confirm real end-to-end token generation through the proxy, or `restart_service(id, node_id)` for a clean in-place restart on the same node, GPUs, and port.
4. **Clear stray VRAM hogs (if confirmed safe):**
   - Verify the PID and process name in `list_nodes` (`unmanaged` entries) so you do not kill a training job or unrelated lab workload.
   - Call `kill_unmanaged(node_id, pid)` to reclaim stuck GPU memory.
5. **Idle timers & Prometheus metrics:**
   - Call `get_idle_status` (or `GET /api/idle`) to inspect scale-to-zero timers and in-flight counts; call `touch_idle(profile)` to extend an active window.
   - Call `get_metrics` (or read `witchgrid://metrics`) for live Prometheus node/GPU/memory/power/temperature gauges.

## Node Lifecycle, Engines & Maintenance

- **Drain before maintenance:**
  1. `set_node_state(node_id, state="draining")` — blocks new placements while keeping active services alive.
  2. Migrate or stop workloads on that node (use `witchgrid-layout` skill with `plan_layout` + `apply_layout`).
  3. Confirm zero services remain via `list_services`.
  4. When maintenance finishes: `set_node_state(node_id, state="active")`.
- **Disable or delete a node:** `set_node_state(node_id, state="disabled")` keeps the node visible for inspection and peer model reads while excluding it from placement. To remove a permanently stale or decommissioned node from the DB, call `delete_node(node_id)` (refuses live nodes with `409` unless `force: true`).
- **Leased node/GPU reservations (training exclusion):** External workloads (e.g. Merlina) can call `reserve_node(node_id, owner, reason?, job_id?, gpus?, ttl_s?, evict?)` (or `POST /api/nodes/{node_id}/reservations`) to block placement, auto-spawn, and layout starts on a whole node (omit `gpus`) or specific GPU indices. Leases auto-expire if the owner crashes, renew via `renew_reservation(id, ttl_s?)`, and release via `release_reservation(id)`. Passing `reservation_id` to `spawn_service` / `POST /services` lets the lease holder spawn its own worker onto the reserved hardware.
- **Catalog rescan & engine builds:** Trigger an immediate GGUF rescan with `rescan_node(node_id)`. Inspect or update engine binaries (`llama_cpp`, `sd_cpp`, `whisper_cpp`, `piper_cpp`) on any node with `engine_status(node_id, engine?)`, `install_engine(node_id, tag, flavor, engine?)`, and `activate_engine(node_id, tag, engine?)`.
- **Auto-restart watchdog:** Toggle per-node crash recovery with `set_node_auto_restart(node_id, auto_restart=true|false)`. Turn it off while debugging a crash-looping engine so logs stay clean.
- **Runtime settings & backups:** Inspect with `get_config`. Update allowed runtime keys (`db_backup_interval_min`, `db_backup_dir`, `db_backup_keep`, `hf_trusted_authors`) via `update_settings`.

## Hardware & Device Nuances

- **CPU-only nodes:** Nodes with zero GPUs (`gpus: []`) are first-class inference targets. With `device: "auto"`, pinning a CPU-only node automatically selects CPU execution; set `device: "cpu"` to force CPU even on GPU hosts, or `device: "gpu"` to forbid CPU fallback.
- **Mixed-vendor GPU hosts (e.g. NVIDIA + AMD on one host):** `witchgrid-agent` maps global GPU indices to vendor-local indices and sets `CUDA_VISIBLE_DEVICES`, `HIP_VISIBLE_DEVICES`/`ROCR_VISIBLE_DEVICES`, and `GGML_VK_VISIBLE_DEVICES` so workloads only see their assigned vendor device(s) (or none in CPU mode).
- **Unified-memory nodes (e.g. DGX Spark / Apple Silicon):** GPU and system RAM share one physical pool. Avoid stacking large GPU + CPU workloads on the same unified-memory host without checking total free memory in `list_nodes` and `get_layout`.

## Service Supervision & Upgrades (Host-Level)

- **Control plane host:**
  - `systemctl --user status witchgrid-cp.service`
  - Atomic binary swap: `install -m 755 target/release/witchgrid-cp ~/witchgrid-cp.new && mv ~/witchgrid-cp.new ~/witchgrid-cp && systemctl --user restart witchgrid-cp.service`
  - Verify live: `curl -sS http://127.0.0.1:8765/healthz` -> `{"status":"ok","version":"1.0.0"}`.
- **Agents:** Agents run with `KillMode=process` (systemd) or detached process groups so restarting `witchgrid-agent` does **not** kill running `llama-server` / inference children; the restarted agent re-adopts live PIDs from its SQLite state.
