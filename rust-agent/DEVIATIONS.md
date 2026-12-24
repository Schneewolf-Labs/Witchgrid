# Intentional differences (operators)

What an operator sees differently from v0.9.7 with the Rust agent and CP, and why it is better or safe. Bar (2026-12-22): v0.9.7's features, better behavior; reproduced v0.9.7 defects are fixed, not carried. IDs (C-numbers) are the ones code comments and tests cite. Evidence: [PARITY.md](PARITY.md), [rust-cp/PARITY.md](../rust-cp/PARITY.md). Older long-form text: [03e3352](https://github.com/Schneewolf-Labs/Witchgrid/blob/03e3352/rust-agent/DEVIATIONS.md).

## Both binaries

- **C30** (reversed, #72): each binary reports its own crate version (`/healthz`, `/api/config`, MCP `serverInfo`, `agent_version` `witchgrid-rust-agent/<v>`, `--version`). You can tell which build runs; a v0.9.7 CP badges Rust agents as drift.
- **C30 / C88** (#70): `/ui/nodes` drift badge compares a Rust agent with the CP's own version, others with `0.9.7`. Rust agents at the CP's version show no false `drift:` badge; real drift is still badged.
- **C2, C27, C33, C49, C50, C65**: bounded resources: 30 s header and body deadlines (408), 1024 connections, capped bodies, probes and tool output. A stalled or oversized request gets 408/413/431/502 instead of pinning memory or slots.
- **C1, C2, C13, C21, C27**: strict parsing: bad `Content-Length` 400, 415 without JSON type, duplicate/NUL JSON keys 422, bad startup config exits 1, install tag/flavor validated. Requests are never half-applied or misread.
- **C24**: canonical reason phrases (`401 Unauthorized`, not `401 OK`). Only the status line in logs differs; no v0.9.7 client reads the phrase.
- **C5** (log_path): new service logs go to `<WITCHGRID_DATA_DIR>/witchgrid-<id>.log`, not `/tmp`. Logs survive `/tmp` cleaning and avoid a world-writable dir; v0.9.7 rows keep their `/tmp` path.

## Agent

- **C42**: exec-wrapper rows created by v0.9.7 are not adopted or signaled after a swap (`alive=false`, `identity_error`, stop 409). Identity can't be proven, so restart those services under Rust (merlin: wan-host, bubbles).
- **C11, C49**: shared-LoRA member ports bind `WITCHGRID_AGENT_HOST` (default `0.0.0.0`, as v0.9.7) and serve at most 256 connections each. Same with the default host; a flood can't open unbounded tasks.
- **C11**: member ports refuse unpinnable generation bodies, percent-encoded paths and control bytes (400), and check the port before start (409). Closes adapter-pin and 403 bypasses.
- **C3**: a bad collector line degrades a report field (RAM 0, missing GPU) instead of stopping heartbeats; unmanaged kill is stricter (409 group members, 403 other users). One bad `nvidia-smi` line can't take a node offline.
- **C4**: symlinked local declarations are refused, trust is re-checked at spawn, unreadable files are reported in `/local-services`. Declarations can't be swapped under the check.
- **C5**: an occupied port or one below 1024 is refused before launch (409/400); a failed DB publish kills the launched group. No orphans or port fights.
- **C6**: log tail works past 2 GiB, stays capped at 32 KiB, and returns at once on a FIFO. Huge logs are readable and the request never blocks.
- **C7, C8**: stop honors the full `grace_s` (no 15 s watchdog SIGKILL), reaps leader-gone groups, never signals a bare PGID. Long drains (WAN renders) finish cleanly.
- **C9**: orphan adoption needs exe, argv, UIDs, session and listener to match; in-flight stops are never re-adopted. Fewer `[adopt]` lines; a foreign llama-server is never adopted.
- **C10**: engine children don't inherit `WITCHGRID_SHARED_SECRET`; CUDA env is per child; non-string `extra_flags` 400 (strings still raw, #71). The secret stays out of workloads.
- **C14**: https peer pulls work (rustls, fail-closed); userinfo/non-LAN peers 400; truncated pulls are errors, never published; same-target pulls serialized.
- **C15, C16**: a structured `__version` is refused before launch; the nested `keys` listing fingerprint differs where v0.9.7 answers 500. No leaked process or crashed listing.
- **C17, C20**: the agent exits 1 while another process holds its DB; adds `rust_local_identity` and `rust-agent.lock`. No second writer; a restored backup doesn't respawn onto busy ports.
- **C18**: kernels < 6.9 use a verified `kill(-pgid)` fallback (one startup log line). Supports 6.8 hosts (merlin) safely; a small PGID-reuse window remains.
- **C19**: `witchgrid-inspect` refuses FIFOs and caps key/string sizes. Hostile files can't hang it or exhaust memory.

## Control plane

- **C22, C54**: the stop proxy forwards `grace_s`/`report`; RPC budget max(60 s, grace + 30 s), cap 15 min. Long stops through the CP drain and succeed instead of 502 at 10 s.
- **C25**: JSON keys are sorted in non-profile bodies and stored JSON columns. Deterministic output; only key order differs. Pinned by `c25_json_keys_are_sorted_in_stored_columns_and_bodies` (rust-cp `tests/cp_integration.rs`).
- **C26, C45, C52**: https agent URLs work; `agent_url` userinfo 400; RPCs connect only to resolved LAN addresses. Odd `agent_url` spellings are refused at register, closing bearer-leak tricks.
- **C28, C44**: the stop RPC bounds TCP connect; hung agents get the full 60 s deadline (v0.9.7: 20 s). Deadlines match the source's intent; failure against a hung agent is slower. Pinned by `c28_stop_rpc_bounds_connect_and_waits_60_s` and `c28_stop_rpc_gives_a_hung_agent_the_full_60_s` (rust-cp `src/services.rs`).
- **C29**: `curl_auth.cfg` is never written and a stale copy is deleted at boot. The bearer never touches disk.
- **C31, C32, C43**: SSE and `/events` are chunked; the upstream closes when the client leaves; slow clients get backpressure. No runaway generation or unbounded buffering.
- **C34, C36, C46**: `/metrics` labels, dashboard slots, `onclick` strings and links are escaped; HF card image hosts are checked strictly. Closes series forgery and dashboard injection.
- **C35**: a failing bench completion stops its service. No leaked bench services.
- **C41**: fan-outs run concurrently (merge order unchanged); GPU subset search is bounded above 16 GPUs. Faster `/services` and `/ui/*`, bounded work.
- **C47**: concurrent cold starts of one profile share one spawn. One instance, no port collisions.
- **C51**: shutdown ends `/events`, drains in-flight requests up to 10 s, checkpoints the WAL. Clean, bounded restarts.
- **C53**: DB backup runs on its own read-only connection. Requests don't stall during a backup.
- **C55-C60**: a malformed agent or profile value shows `—` instead of a fleet-wide 500 on `/ui/profiles`, `/ui/nodes`, `/ui/services`, `/ui/transfers`, `/metrics`. One bad node can't blank the dashboard.
- **C62, C64**: GPUs without finite VRAM numbers or unparsable stored `hardware_json` are left out of sums/cards instead of 500ing `/ui/stats`, `/ui/nodes`, `/metrics`.
- **C63**: `/metrics` omits samples that are not finite numbers (v0.9.7 prints `true`, `hot`). The exposition stays valid, so the scrape isn't rejected.
- **C61**: `/v1/llama` and bench wait up to 600 s for headers and stream gaps (v0.9.7: 20 s / 60 s). Long non-streaming generations succeed instead of 502.
- **C65**: a request body must arrive within 30 s (else `408`, connection closed); unmatched routes 404 from the headers alone. Stalled uploads can't hold all 1024 slots; streams are unaffected.
- **C66** (#46): the layout planner treats the instance already at the target as current. Cross-node moves end `done` instead of restarting for 60 steps and rolling back.
- **C67** (#47): layout apply checks `wait_s` before creating a run (400, no row; MCP `-32602` since C76). A bad request is refused, not half-executed behind a 500.
- **C68** (#48): runs left `running` by a CP restart are marked `failed` ("interrupted by a CP restart") at startup. The layout API isn't locked for 2 h; check `GET /api/layout` for partial moves.
- **C69** (#49): `health_timeout_s` must be an integer 1-3600 (400 before any run). One request can't hold the layout API for hours.
- **C70** (#45, #68): readiness waits (cold start, local start, layout apply, bench) are wall-clock bounded. A hanging upstream can't stretch a 60 s wait to ~6 min.
- **C71** (#65, #66): `POST /api/bench` validates before writing a row (400 with reason); every run ends `complete` or `error`; a bad spawn reply stops the service on the bench port. No rows stuck in flight or leaked services.
- **C72** (#50, #68): `PUT /api/settings` validates the whole body first (400, nothing written) and lists unknown keys in `ignored`; unfinished bench rows become `error` at startup. A typo can't silently stop backups.
- **C73** (#42): `/v1/llama` cuts a body `_auth_token` before forwarding (rest byte-kept); it still admits the request. The shared secret no longer lands in llama-server logs.
- **C74** (#51-#53): failed HF card fetches are retried after 5 min (not cached 14 days); odd metadata gives a card, not 500; search/files/discover errors share one bounded `502 {error, body}`.
- **C75** (#54-#56): `/api/transfers` no longer 500s on a string answer; fan-outs name skipped nodes in `x-witchgrid-unreachable`; pulls to stale/disabled targets are refused; the catalog hides stale/URL-less nodes.
- **C76** (#57): MCP batches/non-objects are 200 `-32600` (not 500); no `method` and no `id` is 400; bad ids/methods `-32600`, bad `params` `-32602`. Clients get JSON-RPC errors they can read.
- **C76** (#57): MCP `initialize` echoes only supported `protocolVersion`s (else `2025-06-18`); `tools/call` checks arguments against `inputSchema` (`-32602`). The CP never claims an unsupported revision or acts on a forbidden value.
- **C77** (#37-#40, #43): `/v1/llama` relays upstream status/type/headers, 502s or aborts truncated bodies, keeps NULs, routes `p?q`, 404s unknown names, forwards client headers but never `Authorization` or the secret.
- **C78** (#24, #28, #44): catalog rows without GGUF ingredients are sized by weights (no 500); a non-object 2xx spawn reply is a 502 naming node and port; a pinned auto-spawn without reply `port` waits on the bound port.
- **C79** (#21, #29, #30, #35): path names/ids end at `?`; the llama_cpp proxy keeps the method and 400s non-JSON; auto-restart is an exact `PUT` of a JSON boolean; scan-dirs `"extra": null` reads. `{"auto_restart": 1}` no longer stops the watchdog.
- **C80** (#22, #34): pass-through agent replies keep a JSON or `text/plain` type, others are sniffed. Clients see what the agent sent, and no agent reply can run as HTML on the dashboard's origin.
- **C81** (#19): `/register` skips unreadable hardware samples (200, not 500); `GET /nodes` leaves out GPU entries it can't build. One node's bad report can't 500 the whole fleet listing.
- **C82** (#23): a catalog spawn that fits no GPU is `503 no GPU has enough free VRAM …` (v0.9.7: `400 no model resolved`). 503 means retry when capacity frees; 400 means fix the request.
- **C82** (#25): reply `device` follows the `gpus` sent; forced `device: cpu` sends `gpus: []`; an unknown stored `default_device` is refused (400, 503 on auto-spawn). The reply says where the service runs.
- **C83** (#26): lone `gpus` is 400; lone `node_id` places on that node; unknown/stale/drained nodes are refused; explicit spawns get a probed port, not `null`. The CP never places elsewhere than asked.
- **C83** (#27): a pinned `share_group` profile joins a joinable shared server on its pin before spawning new. A pin no longer defeats sharing.
- **C84** (#31): the `DELETE /api/profiles/{p}` 409 lists each busy node once. Clients parsing the list don't see phantom nodes.
- **C84** (#33): the placement preview resolves aliases and previews `default_model`-only profiles as `POST /services` places them. The preview names where a spawn would go.
- **C85** (#32): profile/alias writes refuse unaddressable names (400); deleting a missing alias 404; alias/profile collisions 409; stored invalid rows still read and delete. Routing can't break silently.
- **C87** (#63): dashboard pages and assets match the path before `?`, so `/profiles?prefill_alias=…` opens the prefilled editor instead of 404. API and `/ui/*` routes are unchanged.
- **C87** (#69): the backup loop survives unparsable settings (warning, v0.9.7 defaults), prunes only its own `witchgrid.db.bak.<ms>` files, and backs up 10 s after start unless one is recent. Backups keep happening.
- **C88** (#67): bench on a GPU-less node runs on CPU; `build_hash` is stored as text; bench rows are served whole (NUL as `\u0000`). CPU boxes can be benched and served rows are what is stored.
- **C89** (#70): unpinned catalog placement tries nodes by first registration, then `node_id`, and a two-instance cross-node layout move converges. Placement is reproducible and the preview names the spawn's node.
- **C91** (#61, #62): dashboard node pickers, `/ui/catalog` and `/ui/missing` offer only nodes the CP accepts as targets (new `GET /ui/targets`: spawn = live and active, pull = live and not disabled); live panels refresh on each `/events` push and after stop/toggle/kill/deploy (`wg-refresh` trigger; v0.9.7's `load` trigger requested nothing). Nodes are still drawn; `/nodes` unchanged.
- **C92**: the `/ui/transfers` (and `/ui/capabilities`) dashboard fragments ask agents with the 3 s / 6 s dashboard budget (`cp_get_fast`); v0.9.7 used `cp_get` (60 s). A slow or silent agent drops out of the fragment like an unreachable one instead of stalling the page; `GET /api/transfers` and `/api/capabilities` keep 60 s.
- **C94**: the dashboard closes its `/events` EventSource on `pagehide` and reopens it on a back/forward-cache restore (v0.9.7 never closes it); the first snapshot after a restore raises no toasts. A left page's stream no longer lingers.
- **C95** (#20): `GET /nodes` (and MCP `list_nodes`) adds a boolean `up` per node, true when it heartbeated within `WITCHGRID_STALE_NODE_SECONDS` (the rule behind the `/events` snapshot's `up`); `state` stays the administrative active/disabled/draining. A node that stopped heartbeating no longer looks like a plain `"active"`.
- **C96** (#73): workloads never inherit an agent descriptor >= 3 on Linux or macOS: the launch hook marks all of them close-on-exec (`close_range`, else an `fcntl` sweep to the `RLIMIT_NOFILE` soft limit, capped at 65536). v0.9.7 leaked non-CLOEXEC probe pipes into concurrent spawns, stalling the heartbeat until the workload exited.

## Old "rust-cp difference N" numbers

Code comments still cite these; they map to: 1 → C24; 2 → C25; 3 → C26; 4, 9, 11-14, 18, 20, 28 → C27; 5, 10, 21, 24, 26, 27, 32 → C41; 6 → C28; 7 → C29; 8 → C30; 15, 23 → C31; 16 → C32; 17 → C43; 19 → C33; 22 → C34; 25 → C35; 29-31 → C36; 33 → C44; 34 → C45; 35 → C46.
