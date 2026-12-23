# Rust replacement changelog

The full session log (about 4,700 lines) stays in git. [03e3352](https://github.com/Schneewolf-Labs/Witchgrid/blob/03e3352/rust-agent/PROGRESS.md) is the last commit that has it.

Newest first, one line per item. Status by feature: [PARITY.md](PARITY.md), [rust-cp/PARITY.md](../rust-cp/PARITY.md). Intentional differences: [DEVIATIONS.md](DEVIATIONS.md).

## 2026-12-23: real version, canonical 401, C62-C64

- C82: a catalog spawn no GPU can hold is 503, not 400 (#23); the spawn reply's `device` follows the `gpus` sent, forced CPU sends `gpus: []`, an unknown stored `default_device` is refused (#25).
- C84: `DELETE /api/profiles/{p}`'s 409 lists each busy node once (#31); the placement preview resolves alias names and places `default_model`-only profiles as spawn does (#33).
- C83: explicit placement is checked (lone `gpus` 400, lone `node_id` places on that node, unknown/stale/drained nodes refused, local declarations required, a port picked instead of `null`) (#26); a pinned sharing profile joins a shared server on its pin before spawning new (#27).
- Both crates report their own `CARGO_PKG_VERSION` (C30 reversed, issue #72): CP `/healthz`, `/api/config`, MCP `serverInfo`, `witchgrid_build_info`, startup logs, agent `agent_version` `witchgrid-rust-agent/<version>`; `--version` on all three binaries. The `/ui/nodes` drift badge still compares with `0.9.7` (redesign is a follow-up).
- The agent's 401 status line is `401 Unauthorized` (was `401 OK`, byte-equal to v0.9.7; no v0.9.7 client reads the reason phrase).
- 3b07c90: `/ui/stats`, `/metrics` and `/ui/nodes` survive missing GPU numbers, non-numeric samples and unparsable stored hardware (C62-C64).

## 2026-12-23: merlin hardware canary (Rust agent under the production v0.9.7 CP)

- Rust agent on merlin (2× RTX 3090), registered to the v0.9.7 CP, which shows `witchgrid-rust-agent/0.1.0` as active. The kernel is 6.8.0, so the canary exercised the pre-6.9 `kill(-pgid)` fallback, not pidfd.
- Binary: the CI artifact built at 59e7324 (installed sha256 `876f1b30ad02fdc1…`). The canary ran on a later head (2d40b41). `rust-agent/src` and `Cargo.*` were unchanged between them. ea0278f (C49/C50) is not in this binary.
- Adoption shown for qwen-image (same PID, start time, pgid); wan-host and bubbles restarted under Rust per C42.
- qwen-image request: 200, PNG. A real WAN render direct to :8431 produced an mp4 in 301 s, including the cold start.
- qwen-image stopped through the agent and started through the CP: down 64 s, then a 1024² image returned 200. After an agent restart, 3 rows were re-adopted with PIDs, pgid and lstart unchanged, and the CP heartbeat stayed fresh.
- `/vram` matched `nvidia-smi` per PID (wan 14552 MiB on GPU0, qwen 18528 MiB on GPU1). 60 min soak: 13/13 OK. The 30 min post-soak watch was OK at report time.
- The first Phase 4C attempt auto-rolled back because of a bug in the canary health-check script (a TypeError, not the agent). So a real hardware rollback to v0.9.7 (`install-agent.sh --rollback`) ran, and it worked. The retry was clean.
- Rust has been left running on merlin per Nina's 21:18 addendum. Source: PR #74 comment 7985414898.

## 2026-12-23: hardening and fixed release defects (Lyra review, 12-22 direction)

- Fleet reads and pulls: `/api/transfers` no longer 500s on an agent's string answer and keeps a node's valid entries; both fan-outs name the nodes they left out in `x-witchgrid-unreachable`; distribute and `pull_hf` refuse non-string, stale and disabled targets, report an accepted pull whatever its body, and answer agent errors with the CP's JSON content type; `/api/catalog` drops models of stale and URL-less nodes (C75, issues #54-#56).
- HF: a card from a failed fetch is no longer cached for 14 days (only in memory, 5 min; a stale row is served instead), odd card metadata is a 200 instead of a 500, and search/files/discover share one bounded `502 {error, body}` error shape (C74, issues #51-#53).
- The inference proxy no longer forwards a body `_auth_token` to the workload: the member is cut out (rest of the body byte-kept, `Content-Length` recomputed), and it still admits the request as in v0.9.7 (C73, issue #42).
- Layout apply checks `wait_s` and `health_timeout_s` (1-3600 s) before creating a run (400, no row), and runs left `running` by a CP restart are finished as `failed` at startup instead of blocking applies for 2 h (C67-C69, issues #47-#49).
- Cross-node layout moves converge: the planner treats the instance already in place as current, so a move to a later-sorting node no longer oscillates until the 60-step cap and rolls back (C66, issue #46).
- 03e3352: `/v1/llama` and bench wait the 600 s budget for headers and stream gaps (C61, issue #36).
- 4faa345: `/ui/*` fragments and `/metrics` survive malformed agent data (C55-C60).
- 3a187e4: CP bounded shutdown drain (C51), LAN-checked agent RPC addresses (C52), backup on its own connection (C53), `grace_s` read like the agent (C54).
- ea0278f: agent member ports capped at 256 connections (C49), 30 s request-body deadline (C50), explicit NSpid check.
- bdb8506 (adopt exec-wrapper rows) was reverted in 2d40b41. C48 stays reserved, and C42 fail-closed stands.

## 2026-12-22: product direction, decisions, semantic oracles

- Nina's bar: feature parity plus better behavior. Reproduced defects are fixed, not carried (C37 reversed), and the real version is reported (C30 reversed).
- 48d7a39: concurrent cold starts of one profile share one spawn (C47, issue #41).
- d104273, b9b2ada, 5c2bde7, 5bb5aa8: `hemlock_parity`, `fleet_interop`, `cp_parity` and `dashboard_browser` compare HTTP and DOM semantically, not byte-for-byte.
- 59e7324: pid/port normalization and Content-Length handling made collision-proof in the oracles.
- b4afa1e: fixture fix for the v0.9.7 heartbeat stalled by a workload holding its probe pipes (a release defect).
- 24ff881: the temporary branch push trigger was dropped; CI runs on the PR.
- 56ab3be: the Hemlock CP stop-grace fix was split out to PR #18 (C23).
- Deviation decisions recorded; issues #19-#70 filed for reproduced defects, #71 (`extra_flags` deny-list), #72 (Rust CP version).

## 2026-12-21: independent review r31, CI green, close-out

- CI 50923197384 at bdd1094: every job green (hemlock_parity 164/164, cp_parity 107, inspect 17/17, fleet_interop 14/14, dashboard_browser 12/12).
- Review r31: 0 critical, 0 high. Mediums fixed in dd2a793 (encoded member paths), e9784ee (member-port bounds) and 84ac089 (CP auth before body).
- r31 lows: 70b3fb1 (30 s header timeout and 1024-connection cap on both servers), cc4fa72/ba7abf2 (bounded lingering close), 708e8bf (member-port head bytes), cfa79bf (HF image authority), 189621e (incremental RPC parser).
- 6a85840, 16afc2c: `agent_url` userinfo refused (C45), oversized chunk sizes refused.
- 3f4de9c: `McpSdkClient` runs in CI against a hash-pinned `mcp` SDK venv.
- 260c40d, 73c89d9: https peer pulls (agent) and https agent URLs (CP) over rustls (C14, C26).
- 3f0d550: the Rust CP never keeps the bearer in `curl_auth.cfg` (C29).
- bdb6770, 19061c9, f09974f: verified `kill(-pgid)` fallback for kernels < 6.9 (C18).
- 94cab7e: `abort_owned_launch` never signals a reaped leader's number.
- cab855d, f1f8767, 715f3cb: real llama-server (CPU) adoption, mixed fleet and layout apply on both CPs (`real_workload.py`).
- f700572, db2f61e, 233c9eb, 5a66a37: dashboard in headless Chrome and Firefox, error branches, packaged binary, `/events` reconnect.
- ff732ed, a402a6a: rust-cp differences 4, 9, 11-14, 18, 20, 28 characterized and matched where possible (C27).
- f7c4342, 338ca9b: routing through an agent outage, SSE backpressure, backup-loop edges.
- b260223, ffa6482, b848614: persistence on the packaged CP, fake CUDA root auto-detect, real-agent `/models/distribute`.
- macOS: `/etc/ssl/cert.pem` trust (422aec4, abaecb1), MAXPATHLEN cwd (5bd1db3); CI macOS leg moved to macos-15.

## Rust CP: vendored htmx/Alpine browser run (2026-12-21)

Kept because `scripts/ci-oracle.sh` and `rust-cp/tests/dashboard_browser.py` cite these pins.

- `htmx.org@2.0.4/dist/htmx.min.js` sha256 `e209dda5c8235479f3166defc7750e1dbcd5a5c1808b7792fc2e6733768fb447` (equal to the npm tarball `htmx.org-2.0.4.tgz`, registry `dist.integrity` `sha512-HLxMCdfXDOJirs3vBZl/ZLoY+c7PfM4Ahr2Ad4YXh6d22T5ltbTXFFkpx9Tgb2vvmWFMbIc3LqN2ToNkZJvyYQ==`).
- `alpinejs@3.14.3/dist/cdn.min.js` sha256 `689f513978d11d69f4d33794f7296c9a586a2e55de79bb447cddbc3f474f9f07` (equal to the npm tarball `alpinejs-3.14.3.tgz`, registry `dist.integrity` `sha512-cL8JBEDAm4UeVjTN5QnFl8QgMGUwxFn1GvQvu3RtfAHUrAPRahGihrsWpKnEK9L0QMqsAPk/R8MylMWKHaK33A==`).
- `@picocss/pico@2.1.1/css/pico.min.css` (served as `@2`) sha256 `fbc9a63fc9fc9f72d12fd7fc9806e11fa9f77ae4f9cad146b27003a1119ba3db`.

## 2026-12-20: Rust CP port, inspect CLI, macOS build, packaging

- 77b9631: profiles, aliases, spawn and placement, and node proxies.
- 3d39cb5: `/v1/llama` proxy with auto-spawn, readiness wait and SSE.
- 6908043: declarative layout (plan, apply, rollback) and measured `profile_vram`.
- c4b284a: settings, config, catalog, transfers and Hugging Face routes.
- a9ae9dc: `/metrics`, `/api/state`, `/events`, bench and the DB backup loop.
- 5351aaa: MCP server over `POST /mcp`.
- 2b30c8a: dashboard pages, assets and `/ui/*` fragments.
- Rust CP persistence and rollback on a shared DB, plus release packaging (reproducible tarball, glibc floor, systemd unit).
- 5b33b27: `witchgrid-inspect` CLI and the v0.9.7 missing-binary field error.
- 6e61cb6, cf6e131: generated canonical-bytes corpus; catalog, `__version`, reconcile-log and DB-robustness gaps closed.
- 92db3bc, df2466f: macOS probe parsers and an aarch64-apple-darwin build and lint (runtime unverified).
- c665330: the heartbeat no longer waits behind a start's readiness check.
- Agent install, upgrade and rollback scripts for Linux x86-64 (`install-agent.sh`, `.prev` backups, `--rollback`).

## 2026-12-19: agent feature port

- 1e9fdc8, 524a9a5: model catalog, capabilities, scan dirs and delete.
- b1e8067: model pull, transfers and peer blob serving.
- 0628d39, 0260cc9: llama-server and sd-server launch; the shared secret is kept out of engine children.
- 7b197c0: engine install and activate for llama, sd, whisper and piper.
- 59da733, 26d4624: shared-base LoRA serving; unpinnable generation bodies are refused.
- e849e00: boot orphan discovery, history pruning and the reconcile watchdog.
- b5cc891: live inventory, measured VRAM and the full registration payload.
- 405626b, 7273aef, 63c7cfa: v0.9.7 env and defaults, DB schema chain, 401 line and error bodies.
- fcb2453, 94601ac, d5224ef, 75a665b: local declarations, create/list wire, settings, and stop payloads matching v0.9.7.
- 52999bb: second-writer refusal and differential sequential takeover.
- Fixture-only inventory and listing composition slices (Gate 3), superseded by the production wiring above.

## 2026-12-13 to 2026-12-18: fingerprints, auth, registration

- Canonical profile fingerprints matched on the pinned corpus, with key-case, numeric, JSON-boundary and string-value characterizations.
- 2026-12-15: Nina approved JSON write admission (422 for duplicate and NUL keys, C21).
- Legacy operational-key collisions, crash recovery and nested-pin recovery match v0.9.7 at handoff.
- Inbound shared-secret auth, outbound boot registration and periodic loopback registration.
- WAN long graceful stop, `/port_check`, the log tail, settings persistence across owners, and the HTTP dispatch of every agent route.
- Standalone Linux hardware, NVIDIA/AMD, port, cmdline and owner parsers checked against the extracted v0.9.7 source.
- CP stop-grace forwarding and the stop RPC timeout characterized against the packaged v0.9.7 CP.

## 2026-12-12: prototype approved

- Nina approved the offline Rust agent prototype for `local` service lifecycle testing. Branch publication followed on 2026-12-13.
- Runtime process-capability preflight (pidfd group signal) runs before any state change.
