# Test cases backlog

Bugs and edge cases hit during development, tracking what is automated vs. still pending.
The legacy Hemlock implementation (tagged at `v0.9.7`) was retired in PR #75; Hemlock-specific
runtime regressions from that era are no longer applicable and have been removed.

## Multi-box and placement

1. ✅ **DONE** (`tests/integration/run_integration.sh`). **CP must not crash when the spawn payload's `model` path is unreadable from CP's filesystem.** Returns `422` with a helpful message and the CP stays up.
2. ✅ **DONE** (`tests/integration/run_integration.sh`). **Multi-node registration round-trips `agent_url` + hardware faithfully.** Each node keeps its own `agent_url` and hardware block without swapping. (Cross-box GPU diff is covered via fake `nvidia-smi` in `tests/integration/run_layout.sh`.)
3. ✅ **DONE** (`tests/integration/run_integration.sh`). **Stale agent falls out of placement after `WITCHGRID_STALE_NODE_SECONDS`.** Spawn aimed at downed node returns `503`; `/metrics` reports `witchgrid_node_up 0`; `/nodes` still shows it (visibility-only).
4. ✅ **DONE** (`tests/integration/run_integration.sh`). **Heartbeat advances `last_seen_at`.**

## Auto-spawn

5. ✅ **DONE** (`tests/integration/run_integration.sh` + `cp/src/llama.rs` `ColdStarts` unit tests). **Concurrent first-requests for the same unspawned profile.** Four simultaneous requests single-flight into a single spawn with no port collisions and all callers receive `200`.
6. **Auto-spawn refuses cleanly when no GPU has free VRAM.** Covered in unit tests (`cp/src/placement.rs`); worth adding an end-to-end `run_layout.sh` slice with fake `nvidia-smi` reporting 0 MB free → `503` on `/v1/llama/*`.
7. ✅ **DONE** (`tests/integration/run_integration.sh`). **Auto-spawn refuses with `503` when the profile has no resolvable model (`default_model: null` and alias absent from catalog).**
8. ✅ **DONE** (`tests/integration/run_integration.sh`). **Auto-spawn waits for `/health` to flip from `503` to `200` before proxying** (tested via `fake_llama_server.py --fake-load-seconds 2`).

## GGUF parser

9. ✅ **DONE** (`cp/src/gguf.rs`, `agent/src/catalog/`). **Mistral-Nemo metadata lie.** `claimed_context` returns `1024000`, `safe_context` caps at `131072` using `tests/fixtures/nemo_llama.gguf`.
10. ✅ **DONE** (`tests/integration/run_integration.sh`, `agent/tests/inventory.rs`). **CPU-only nodes report `role: "cpu"` and `gpus: []`.**
11. ✅ **DONE** (`cp/src/gguf.rs`). **`max_context_tokens` caps at `safe_context`** and returns `0` when weights + overhead exceed VRAM.
12. ✅ **DONE** (`cp/src/gguf.rs`, `agent/src/catalog/`). **Bad GGUF magic (`bad_magic.bin`) and unsupported version (`gguf_v2.gguf`) return clear errors.**

## Coexistence with non-Witchgrid processes

13. ✅ **DONE** (`tests/integration/run_integration.sh`). **`pick_port` detects OS-level port contention**, not just Witchgrid's own services table.
14. ✅ **DONE** (`cp/src/placement.rs`, `tests/integration/run_layout.sh`). **`pick_placement` and declarative layout account for VRAM consumed by non-Witchgrid processes** via `nvidia-smi` `free_mb` and per-process attribution.
15. ✅ **DONE** (`tests/integration/run_integration.sh`). **Spawn failure surfaces to operator quickly** (occupied port → `409`, bad binary/flags → `400`).

## Operability & security

16. ✅ **DONE** (`tests/integration/run_integration.sh`). **Multiple auto-port spawn requests on the same profile pick distinct ports.**
17. ✅ **DONE** (`agent/src/supervisor.rs` + `agent/src/supervisor_tests.rs`). **Agent reserves its own listen port and reaps/adopts orphaned processes on boot.**
18. ✅ **DONE** (`agent/src/engine.rs` + `tests/integration/run_integration.sh`, Issue #71). **Agent refuses file-writing `llama-server` `extra_flags` (`--log-file`, `--slot-save-path`, `-cdisk`, etc.) with `400`.**
19. ✅ **DONE** (`cp/src/dashboard.rs` + `tests/integration/run_integration.sh`). **Dashboard serves vendored PicoCSS, HTMX, and Alpine.js locally with zero external CDN dependencies.**
20. ✅ **DONE** (`cp/src/config.rs`, `agent/src/config.rs`). **`WITCHGRID_DATA_DIR` path resolution** is CWD-independent and logs the resolved DB path; add a dedicated unit test for fresh-DB warning formatting if needed.
