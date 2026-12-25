# Rust replacement changelog

Newest first, one line per chunk: C-number (or commit), what, why. History and the full session log (about 4,700 lines) are in git; [03e3352](https://github.com/Schneewolf-Labs/Witchgrid/blob/03e3352/rust-agent/PROGRESS.md) is the last commit that has the log. Status: [PARITY.md](PARITY.md), [rust-cp/PARITY.md](../rust-cp/PARITY.md). Differences: [DEVIATIONS.md](DEVIATIONS.md).

## 2026-12-24

- B4: merlin's Rust agent upgraded in place 59e7324 → e47fa3e (binary sha256 bd3c5938…a24c4) with `install-agent.sh`: idle-gated, checksummed backups first, qwen-image adopted (same PID/start/pgid), K5/K6/K8/K9 green, 60-min soak 13/13 clean; v0.9.7 and 59e7324 binaries kept as rollback targets (RUNBOOK on merlin). PR #74 comment 8041996940.
- `real_workload.py` ported to semantic comparison (semantic_http `Reply`, run ids masked, measured `est_s`/`expected_s` checked not compared, `/v1/llama` media type per C80) and green, 14/14; still a manual run (CI has no llama-server).
- No dead source tests: new oracle suite `source_regressions` runs all 47 `rust-agent/tests/run_*_source.py` (52 runs, ~2.5 min), including `check_cp_inventory.py` via `run_inventory_source.py --packaged-cp`; a coverage check fails the suite if a script is missing from the list. CI builds Hemlock v2.16.0 from the git-verified tag commit `c139c6c` (compiler digests differ by build path, so the drivers take that build's digests; source pins unchanged). Fixes: the inventory driver sets the agent's required URL env; `check_cp_inventory` expects the CP's `services`/`services_mb`/`other_mb` GPU fields exactly; the six listing tests check each side's `sqlite_version()` against its own engine (Rust bundles SQLite since 14df087) instead of requiring the two to be equal. Left out: `real_workload.py` (stale harness, needs llama-server) and the opt-in hardware tests.
- CI hygiene (Lyra review): new `advisories.yml` runs `cargo deny check advisories` for both crates on PRs and weekly, apart from the build gate; `tests/integration/test_cp_stop_drain.py` and `test_cp_reconnect.py` now run in CI as oracle suites `cp_stop_drain` / `cp_reconnect`. The reconnect snapshot predated heartbeat VRAM storage: it now waits for the first measurement, keeps `vram_json` exact and only requires `vram_measured_at` to stay set and move forward. `check_cp_inventory.py` stayed out of CI here; see `source_regressions` above.

## 2026-12-23

- B8: true D-state stuck group (`tests/hardware/dstate_stuck_group.py`, opt-in `WITCHGRID_HW_DSTATE=1`, FUSE READ that never answers). Found and fixed: the watchdog's stopped-group escalation waited `KILL_WAIT` (2 s) under the supervisor on every tick, so `GET /services` took up to 1.9 s for up to an hour per unkillable group (v0.9.7: 1 ms); it now re-sends SIGKILL without waiting, like v0.9.7 `finish_stops`.
- Same stall class closed in `reconcile()`: a running row whose leader died while its group lingers, and the rollback pass, no longer wait `KILL_WAIT` under the supervisor per tick (were ~2.006 s/tick); the port stays reserved and the row respawns on the first tick that sees the group empty (at most one tick later). Tests: `a_lingering_running_group_is_killed_without_waiting_and_respawned_once_empty`, `an_unkillable_rollback_group_never_waits_under_the_supervisor`.
- B5: real Hugging Face pull (`tests/hardware/run_hf_pull_live.sh`, opt-in `WITCHGRID_LIVE_HF=1`): Rust and v0.9.7 each pull `ggml-org/tiny-llamas` `stories15M-q4_0.gguf` with the real `hf` in a temp HOME; sha256/size match HF and `/models/pull`, `/models/transfers` and `/models` agree semantically. No Rust change needed.
- C95 (#20): `/nodes` adds `up` (live by the CP's heartbeat rule) next to the administrative `state`.
- C94: the dashboard closes its /events EventSource on pagehide and reopens it on a bfcache restore.
- C93: oracle harness: fake-agent listen backlog 128, ghost port held by a bound non-listening socket, NetworkQuiet names in-flight requests and their age and retires requests aborted by a navigation, so the dashboard flake is fixed and the ghost node is deterministically unreachable.
- C92: `/ui/transfers` and `/ui/capabilities` fan out with the 3 s / 6 s dashboard budget (`models::Budget`), API routes keep 60 s, so one slow agent no longer holds a polled fragment for a minute.
- C91: dashboard offers only nodes the CP accepts as spawn/pull targets (`GET /ui/targets`, #61) and refreshes live panels on pushes and after actions via a `wg-refresh` trigger (#62), so stale/disabled/URL-less nodes aren't offered and panels don't lag 30 s.
- C90: PROGRESS, both PARITY checklists and DEVIATIONS trimmed to changelog / checklist / operator list, to make the parity-and-better bar readable.
- C89: unpinned catalog placement by first registration, two-instance cross-node layout move converges (#70), so placement is reproducible and moves finish.
- C88: bench on CPU-only nodes, `build_hash` stored as text, NUL-safe bench reads (#67); `/ui/nodes` drift badge accepts Rust agents at the CP's version (#70 in part).
- C87: dashboard pages match the path before `?` (#63); the backup loop survives bad settings, prunes only its own files, backs up soon after start (#69).
- C85: profile and alias names validated on write, missing-alias delete 404, alias/profile collisions 409 (#32), so names stay routable.
- C84: the profile-delete 409 lists each busy node once (#31); the placement preview resolves aliases and `default_model`-only profiles (#33).
- C83: explicit placement is checked (#26); a pinned sharing profile joins a shared server on its pin first (#27).
- C82: a catalog spawn no GPU can hold is 503, not 400 (#23); spawn reply `device` follows the `gpus` sent, unknown `default_device` refused (#25).
- C81: malformed hardware no longer fails a heartbeat or the node listing (#19).
- C80: pass-through agent replies keep or sniff their Content-Type (#22, #34), so no agent reply runs as HTML on the CP origin.
- C79: path names exclude the query, llama_cpp proxy keeps the method, auto-restart is an exact boolean `PUT`, scan-dirs `extra: null` reads (#21, #29, #30, #35).
- C78: catalog rows without ingredients are sized by weights, non-object spawn replies are named 502s, pinned replies without port recover it (#24, #28, #44).
- C77: `/v1/llama` relays upstream status/type/headers, refuses truncated bodies, keeps NULs, 404s unknown names, filters client headers (#37-#40, #43).
- C76: MCP framing, protocol negotiation and `inputSchema` checks follow JSON-RPC/MCP (#57), so clients get readable errors, never a 500.
- C75: fleet reads and pulls: transfers merge, `x-witchgrid-unreachable`, pull targets and replies, catalog filter (#54-#56).
- C74: HF card cache keeps only successful fetches, odd metadata is 200, one bounded 502 error shape (#51-#53).
- C73: the body `_auth_token` admits an inference request but is no longer forwarded to the workload (#42).
- C70-C72: readiness wall-clock bounded (#45); bench validates first and always finishes rows (#65, #66, #68); settings validated before any write (#50).
- C67-C69: layout apply checks `wait_s`/`health_timeout_s` before a run; restart-orphaned runs end `failed` (#47-#49).
- C66: the layout planner treats the instance already in place as current, so cross-node moves converge (#46).
- C65: 30 s request-body deadline on the CP (408), so stalled uploads can't hold connection slots.
- C62-C64 (3b07c90): `/ui/stats`, `/metrics`, `/ui/nodes` survive missing GPU numbers, non-numeric samples, unparsable stored hardware.
- C30 reversed (#72): both crates report their own `CARGO_PKG_VERSION`; `--version` on all three binaries, so operators can tell builds apart.
- C24: agent 401 status line is `401 Unauthorized` (was `401 OK`; no client reads the phrase).
- merlin canary: Rust agent (CI artifact 59e7324) under the production v0.9.7 CP on 2× RTX 3090, kernel 6.8 (`kill(-pgid)` fallback). Source: PR #74 comment 7985414898.
- merlin canary results: qwen-image adopted, WAN render OK, stop/start and agent-restart re-adoption OK, `/vram` = `nvidia-smi`, 60 min soak 13/13, real `--rollback` worked; Rust left running.
- C61 (03e3352): `/v1/llama` and bench wait 600 s for headers and stream gaps (#36), so long generations proxy.
- C55-C60 (4faa345): `/ui/*` fragments and `/metrics` survive malformed agent data.
- C51-C54 (3a187e4): bounded CP shutdown drain, LAN-checked agent RPC addresses, backup on its own connection, `grace_s` read like the agent.
- C49, C50 (ea0278f): member ports capped at 256 connections, 30 s agent request-body deadline, explicit NSpid check.
- C48 reserved: exec-wrapper adoption (bdb8506) reverted in 2d40b41; C42 fail-closed stands.

## 2026-12-22

- Direction: feature parity plus better behavior; reproduced defects fixed, not carried (C37 reversed); the real version is reported (C30 reversed).
- C47 (48d7a39): concurrent cold starts of one profile share one spawn (#41).
- d104273, b9b2ada, 5c2bde7, 5bb5aa8: oracle suites compare HTTP and DOM semantically, not byte-for-byte.
- 59e7324: collision-proof pid/port normalization and Content-Length handling in the oracles.
- b4afa1e: fixture fix for a v0.9.7 heartbeat stalled by a workload holding its probe pipes.
- 24ff881: temporary branch push trigger dropped; CI runs on the PR.
- C23 (56ab3be): Hemlock CP stop-grace fix split out to PR #18.
- Issues #19-#70 filed for reproduced defects, #71 (`extra_flags` deny-list), #72 (Rust CP version).

## 2026-12-21

- CI 50923197384 at bdd1094 all green (hemlock_parity 164/164, cp_parity 107, inspect 17/17, fleet_interop 14/14, dashboard_browser 12/12).
- Review r31 (0 critical, 0 high): encoded member paths (dd2a793), member-port bounds (e9784ee), CP auth before body (84ac089).
- r31 lows: 30 s header timeout and 1024-connection cap (70b3fb1), bounded lingering close, member-port head bytes, HF image authority, incremental RPC parser.
- C45 (6a85840, 16afc2c): `agent_url` userinfo refused; oversized chunk sizes refused.
- 3f4de9c: `McpSdkClient` runs in CI against a hash-pinned `mcp` SDK venv.
- C14, C26 (260c40d, 73c89d9): https peer pulls (agent) and https agent URLs (CP) over rustls.
- C29 (3f0d550): the Rust CP never keeps the bearer in `curl_auth.cfg`.
- C18 (bdb6770, 19061c9, f09974f): verified `kill(-pgid)` fallback for kernels < 6.9.
- 94cab7e: `abort_owned_launch` never signals a reaped leader's number.
- cab855d, f1f8767, 715f3cb: real llama-server (CPU) adoption, mixed fleet, layout apply on both CPs (`real_workload.py`).
- f700572, db2f61e, 233c9eb, 5a66a37: dashboard in headless Chrome and Firefox, error branches, packaged binary, `/events` reconnect.
- C27 (ff732ed, a402a6a): rust-cp differences 4, 9, 11-14, 18, 20, 28 characterized and matched where possible.
- f7c4342, 338ca9b: routing through an agent outage, SSE backpressure, backup-loop edges.
- b260223, ffa6482, b848614: packaged-CP persistence, fake CUDA root auto-detect, real-agent `/models/distribute`.
- macOS: `/etc/ssl/cert.pem` trust (422aec4, abaecb1), MAXPATHLEN cwd (5bd1db3); CI macOS leg on macos-15.

## Vendored dashboard assets (pins cited by `scripts/ci-oracle.sh` and `rust-cp/tests/dashboard_browser.py`)

- `htmx.org@2.0.4/dist/htmx.min.js` sha256 `e209dda5c8235479f3166defc7750e1dbcd5a5c1808b7792fc2e6733768fb447` (equal to the npm tarball `htmx.org-2.0.4.tgz`, registry `dist.integrity` `sha512-HLxMCdfXDOJirs3vBZl/ZLoY+c7PfM4Ahr2Ad4YXh6d22T5ltbTXFFkpx9Tgb2vvmWFMbIc3LqN2ToNkZJvyYQ==`).
- `alpinejs@3.14.3/dist/cdn.min.js` sha256 `689f513978d11d69f4d33794f7296c9a586a2e55de79bb447cddbc3f474f9f07` (equal to the npm tarball `alpinejs-3.14.3.tgz`, registry `dist.integrity` `sha512-cL8JBEDAm4UeVjTN5QnFl8QgMGUwxFn1GvQvu3RtfAHUrAPRahGihrsWpKnEK9L0QMqsAPk/R8MylMWKHaK33A==`).
- `@picocss/pico@2.1.1/css/pico.min.css` (served as `@2`) sha256 `fbc9a63fc9fc9f72d12fd7fc9806e11fa9f77ae4f9cad146b27003a1119ba3db`.

## 2026-12-20: Rust CP port, inspect CLI, macOS build, packaging

- 77b9631: profiles, aliases, spawn and placement, node proxies.
- 3d39cb5: `/v1/llama` proxy with auto-spawn, readiness wait and SSE.
- 6908043: declarative layout (plan, apply, rollback) and measured `profile_vram`.
- c4b284a: settings, config, catalog, transfers and Hugging Face routes.
- a9ae9dc: `/metrics`, `/api/state`, `/events`, bench and the DB backup loop.
- 5351aaa: MCP server over `POST /mcp`.
- 2b30c8a: dashboard pages, assets and `/ui/*` fragments.
- Rust CP persistence and rollback on a shared DB; release packaging (reproducible tarball, glibc floor, systemd unit).
- 5b33b27: `witchgrid-inspect` CLI and the v0.9.7 missing-binary field error.
- 6e61cb6, cf6e131: generated canonical-bytes corpus; catalog, `__version`, reconcile-log and DB-robustness gaps closed.
- 92db3bc, df2466f: macOS probe parsers and an aarch64-apple-darwin build and lint (runtime unverified).
- c665330: the heartbeat no longer waits behind a start's readiness check.
- Agent install, upgrade and rollback scripts for Linux x86-64 (`install-agent.sh`, `.prev` backups, `--rollback`).

## 2026-12-19: agent feature port

- 1e9fdc8, 524a9a5: model catalog, capabilities, scan dirs and delete.
- b1e8067: model pull, transfers and peer blob serving.
- C10 (0628d39, 0260cc9): llama-server and sd-server launch; the shared secret kept out of engine children.
- 7b197c0: engine install and activate for llama, sd, whisper and piper.
- C11 (59da733, 26d4624): shared-base LoRA serving; unpinnable generation bodies refused.
- e849e00: boot orphan discovery, history pruning and the reconcile watchdog.
- b5cc891: live inventory, measured VRAM and the full registration payload.
- 405626b, 7273aef, 63c7cfa: v0.9.7 env and defaults, DB schema chain, 401 line and error bodies.
- fcb2453, 94601ac, d5224ef, 75a665b: local declarations, create/list wire, settings, stop payloads as v0.9.7.
- C17 (52999bb): second-writer refusal and differential sequential takeover.

## 2026-12-12 to 2026-12-18: prototype, fingerprints, auth, registration

- Canonical profile fingerprints matched on the pinned corpus (key-case, numeric, JSON-boundary, string-value cases).
- C21: JSON write admission (422 for duplicate and NUL keys).
- Legacy operational-key collisions, crash recovery and nested-pin recovery match v0.9.7 at handoff.
- Inbound shared-secret auth, outbound boot registration, periodic loopback registration.
- WAN long graceful stop, `/port_check`, log tail, settings persistence across owners, HTTP dispatch of every agent route.
- Linux hardware, NVIDIA/AMD, port, cmdline and owner parsers checked against the extracted v0.9.7 source.
- CP stop-grace forwarding and stop RPC timeout characterized against the packaged v0.9.7 CP.
- Offline Rust agent prototype for `local` service lifecycle testing (2026-12-12); runtime pidfd preflight runs before any state change.
