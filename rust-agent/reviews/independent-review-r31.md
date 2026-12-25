# Witchgrid Rust replacement — independent security/correctness review r31

- Branch `oxana/rust-agent-prototype`, HEAD `9005af3`.
- Read-only: no edits, no checkout, no Python suites, no live DB, no SSH, no GPU.
- Cargo ran only with `CARGO_TARGET_DIR=/tmp/wg-review-target`.
- Scope: the trust boundaries of `rust-agent/` and `rust-cp/`. Three parallel review slices covered parsing, paths/SSRF and unsafe/signals/TLS/SQL. The auth review was done directly. I re-read the cited lines for every medium finding and for the CP LAN, hf_host and chunked-decoder findings.

**Totals: critical 0 · high 0 · medium 3 · low 6 · info 8**

## Findings

| # | Sev | Crate | File:line | What | Why it matters (concrete trigger) | Suggested fix |
|---|---|---|---|---|---|---|
| 1 | medium | rust-agent | `src/lora_share.rs:519-543` (`strip_query`, `is_injectable`, `blocked_reason`); used at `src/lora_proxy.rs:627-628,647` | The shared-LoRA member-port policy compares the **raw, undecoded** request target. llama-server's cpp-httplib routes on the percent-decoded path (`vendor/cpp-httplib/httplib.cpp:9126-9128`, `decode_path_component`; I took this from the local llama.cpp checkout and did not re-verify it). | **Trigger 1:** `POST /lora%2Dadapters` on an unauthenticated member port gets past the 403 and changes the server-wide adapter scales for every member. **Trigger 2:** `POST /v1/chat/completion%73` with `{"lora":[{"id":<other member>,"scale":1}]}` is not classed as injectable. It goes through unpinned and runs with another member's adapter, which defeats the isolation hardening in `rust-agent/PARITY.md` ("Isolation fix"). The same request also works through CP `/v1/llama/{profile}/lora%2Dadapters`, because the CP forwards the raw suffix (`rust-cp/src/llama.rs:69-74`). Probably also present in v0.9.7, which compares raw strings too. It is not listed in DEVIATIONS or PARITY. | Percent-decode the path (case-insensitive hex) before `strip_query`, `blocked_reason`, `is_injectable` and the alias rewrite, or refuse any target containing `%` with a 400. |
| 2 | medium | rust-agent | `src/lora_proxy.rs:275-289` (`line`), `:407-431` (chunked loop) | `Reader.buf` is never compacted. `line()` bounds only the current line (64 KiB). The trailer loop (`:416-420`) has no count or total limit. Chunk-extension bytes are not counted against `MAX_BODY_BYTES`. The only time limit is the per-read client timeout; there is no overall deadline. | An unauthenticated client on a member port sends `Transfer-Encoding: chunked`, then `0\r\n`, then `a\r\n` forever. Alternatively it repeats `1;<60 KB ext>\r\nX\r\n`. Agent RSS grows without limit until the agent, which supervises every service, is OOM-killed. | Drain consumed bytes, cap total bytes per request (head + framing + body), cap the trailer count, and add a whole-request deadline. |
| 3 | medium | rust-cp | `src/http.rs:374-387` (body read) runs before `find_route`/`auth::check` at `:284-292` | Every request body, up to 32 MiB (`MAX_BODY_BYTES`, `:20`), is buffered **before** route matching and auth. It is then copied twice: `raw.to_vec()` plus `from_utf8_lossy`, and 0xFF bytes expand ×3. | N unauthenticated connections each send `POST /x` with `Content-Length: 33554431` and stop one byte short. With no read timeout (#4), each pins about 32–160 MiB, so about 100 connections exhaust a few GB before a 404 or 401 is ever produced. The 32 MiB cap is decided (rust-cp difference 4 / C27); the pre-auth, pre-route buffering and the copy amplification are not. | Match the route and check header auth before reading the body (the `_auth_token` fallback only needs the body when no valid bearer is present). Keep a single copy. Use a much smaller limit for non-inference routes and unmatched paths. |
| 4 | low | both | `rust-cp/src/lib.rs:124`, `rust-agent/src/main.rs:586` (`axum::serve`) | `axum::serve` installs no hyper timer, so hyper's default header-read timeout is silently inactive. There is no idle timeout and no connection cap. | Thousands of connections each trickle one header byte every few minutes. This exhausts file descriptors, after which the agent cannot open sqlite, logs or spawn, and the CP cannot accept connections. No auth is needed. | Serve through `hyper_util` with `TokioTimer` + `header_read_timeout`, add a body read deadline, and cap concurrent connections (a semaphore or `tower::limit`). |
| 5 | low | rust-cp | `src/client.rs:417-426` (`decode_chunked`) | `size` comes from an unbounded `usize::from_str_radix`. `size + 2` (`:422`, `:426`) wraps in release builds (no `[profile]` section, so overflow checks are off), and then `&data[..size]` (`:425`) panics. | An agent, or anyone who can `/register` when no secret is set, or an on-path host on plain-HTTP LAN, answers a CP RPC with `HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nx`. Fan-out callers (`events.rs:97`, `services.rs:117`) drop the panicked task as "unreachable". In detached `apply_task` (`layout_api.rs:1722`) the layout run dies mid-move without rollback. | `size.checked_add(2)` and reject `size > MAX_RESPONSE_BYTES`. |
| 6 | low | rust-cp | `src/client.rs:323-339` → `parse_response` `:343-407` | After every 16 KiB read, the whole buffer is re-scanned for the header end and re-decoded from the start, which is quadratic. | An agent sends a 64 MiB chunked response in small chunks. That costs about 4096 full passes over up to 64 MiB, minutes of CPU per RPC, on the CP's runtime threads. | Remember the header offset and decode incrementally, as `Upstream::take_decoded` already does. |
| 7 | low | rust-agent | `src/lora_proxy.rs:371-380`, `:508-516` | The proxy splits the request head on CRLF only and forwards header names and values verbatim, including bare LF and other control bytes. | `X-A: a\nContent-Length: 0`. The vendored httplib skips LF-only lines, so the current build is not desynced. A llama-server built with `CPPHTTPLIB_ALLOW_LF_AS_LINE_TERMINATOR`, or an older httplib, would see a second header. Only the impact depends on the build. | Reject a header with CR, LF or NUL in its name or value, or a non-token name, with a 400. |
| 8 | low | rust-cp | `src/registry.rs:32-44` (`extract_host`), `:185` (`host_is_lan`); `src/client.rs:86` (userinfo dropped); `src/rpc.rs` bearer on every call | The `agent_url` LAN check runs on a different parse than the one the client connects with, and hostnames pass without resolution. | `/register` with `agent_url` = `http://x@8.8.8.8:8766`. `extract_host` yields `x@8.8.8.8`, which is non-numeric and therefore treated as a hostname, so it passes. The client then connects to `8.8.8.8` and later RPCs carry `Authorization: Bearer <secret>`. With auth on, registering needs the secret, so this is not an escalation, but the "LAN address" guarantee is not real. Matches v0.9.7's string logic. The Rust agent fixed this class of bug for peer pulls (DEVIATIONS C14); the CP did not. | Validate with the client's own `parse_url`, refuse userinfo, and LAN-check the address actually connected to (resolve once, as `transfers::download_with` does). |
| 9 | low | rust-cp | `src/hf.rs:218-225` (`hf_host_ok`) | The host is split only on `/` and `:`, so `?` or `#` in the authority passes the check. | A model README containing `![](https://evil.com?.huggingface.co/a.png)` is accepted, cached in `hf_card_cache` and rendered as an `<img>` in the operator's dashboard, i.e. a tracking pixel or attacker-chosen image host. The CP itself never fetches it. Pre-existing in v0.9.7. | End the authority at the first `/`, `?` or `#`, and refuse `@` and `\`. |
| 10 | info | rust-agent | `src/engine.rs:176-182` | `extra_flags` is passed raw into the engine argv (the documented escape hatch; DEVIATIONS C10 covers only its shape). | A profile editor, or anyone on the LAN when auth is off, sets `extra_flags: ["--log-file", "/home/u/.bashrc"]` or `--slot-save-path`. This overwrites files the agent user can write, with content partly controlled through prompts. It is not command execution: the binary stays fixed. | Document as an accepted risk, or deny-list file-writing flags. |
| 11 | info | rust-agent | `src/transfers.rs:537-547,705-719` | Peer pulls accept loopback URLs, because loopback is in the LAN set by design, and the derived peer token goes to whichever LAN host is named. | An authenticated `POST /models/pull` with `http://127.0.0.1:<port>/…` stores that local service's GET body as `<alias>.gguf`. The caller is already authenticated and the bearer itself is not sent. | Optional: exclude the agent's own and engine ports, or loopback. |
| 12 | info | rust-agent | `src/transfers.rs:512` | `.lock().expect("lock")` on the global `LOCKS` map (poisoned-mutex unwrap). | If a pull thread panics while holding the lock, every later pull panics. | `lock().unwrap_or_else(PoisonError::into_inner)`. |
| 13 | info | rust-agent | `src/transfers.rs:742` | The `// SAFETY:` note says `strerror` returns a static string. That only holds for known errno values on glibc, and this code runs on a multithreaded tokio worker. | No trigger: the errno always comes from a failed spawn/exec. | Use `io::Error::from_raw_os_error(e)` (as `engine_install.rs:501-506` already does) or reword the note. |
| 14 | info | rust-cp | crate root / `Cargo.toml` | rust-cp contains zero `unsafe`, but nothing enforces that. | None today. | Add `[lints.rust] unsafe_code = "forbid"`. |
| 15 | info | rust-agent | `src/supervisor_inventory.rs:46` | `kill(-pid, 0)` liveness probe on a DB-row PID with no identity check. | Signal 0 delivers nothing and `pid > 1` is required. At worst a reused PID makes a stale row look alive. Matches v0.9.7 `group_alive`. | None required. |
| 16 | info | rust-cp | `src/http.rs:200-267` (ROUTES), `src/auth.rs:45-49` | With `WITCHGRID_SHARED_SECRET` set but `WITCHGRID_AUTH_PROTECT_READ` unset, Read-tier routes are open. These include `/services/log/{node}/{id}` (proxied to the agent with the CP's bearer), `/api/config`, `/events` and `/api/layout/plan`. `/v1/llama/*` (Inference tier, open by default) can auto-spawn services. | This matches the v0.9.7 table tier-for-tier (I diffed it against `cp/cp.hml:6718-6834`) and is documented in rust-cp/PARITY.md "Auth". It is not a bug; it is listed so the default posture is visible. `/api/config` never exposes the secret (`settings.rs:106-138`). | Consider a louder boot warning when a secret is set without `PROTECT_READ`. |
| 17 | info | both | `Cargo.lock` | `cargo deny` reports yanked crates. Agent (4): `serde`, `serde_core`, `serde_derive` 1.0.229, `pin-project-lite`. CP (2): `serde_core`, `pin-project-lite`. | No advisories. Yanked versions block a future `cargo update -p` and signal an upstream problem. | `cargo update -p` to the next non-yanked patch versions and re-run deny. |

## Checked and fine

**Auth (priority 1)**
- **Agent `auth.rs`:**
  - Secret and derived token are SHA-256'd and compared with `subtle::ct_eq`.
  - Empty or unset secret disables auth; `" "` does not.
  - Bearer is case-sensitive; the last `Authorization` header wins, as in v0.9.7.
  - The `?token=` derived digest (`peer_token`) is accepted only when `query == true`, which only the `/models/` blob route passes (`transfers.rs:1003-1008`). `/models/transfers?token=…` falls to the Blob route and serves only catalog-alias lookups.
  - Body `_auth_token` fallback is capped at 4 MiB and replays the exact bytes.
- **Agent route wiring (`main.rs:399-566`):**
  - Every route except `/healthz` carries `route_layer(protected)`.
  - `exact_dispatch` rejects HEAD and any query string before auth.
  - The log routes have auth and their own HEAD override.
  - The fallback returns 404 without auth.
- **CP `auth.rs` / `http.rs`:**
  - Tiers are Public/Read/Inference/Control, and the route table is identical tier-for-tier to `cp/cp.hml:6718-6834`.
  - Auth runs after route match. The raw target, including the query, is matched, so `/register?x` is a 404 and cannot reach a handler with a weaker tier.
  - The digest comparison uses `==` on SHA-256 outputs. That is not constant-time, but only digest bytes leak, never secret bytes, which is acceptable.
- **CP→agent proxies (`proxies.rs:50-161`, `rpc.rs`):** the bearer goes only to registered agent URLs. `/services/log/` passes the suffix through, and the agent treats the whole suffix as a bound SQL id, so no confused-deputy path rewrite was found.
- **Inference proxy:** never forwards the CP bearer or client headers to the workload (PARITY "Upstream request" / "Inference auth").
- **MCP (`mcp.rs:236-260`):** `/mcp` is Control tier and synthesized requests call handlers directly. Every tool's route is at or below Control, so there is no escalation.

**Untrusted input (priority 2)**
- **Agent body limits:** `axum` Json/Bytes default to 2 MB. `WriteJson` rejects duplicate keys.
- **JSON parsing:** serde_json depth is 128. Both hjson modules have a depth of 1000, with in-bounds slicing.
- **GGUF parsers:**
  - CP `gguf.rs:57-200`: string and array counts are bounded by size and by file length before allocation, KV count ≤ 1 Mi, skip depth 64.
  - Agent `catalog/gguf.rs:160-346`: streamed strings, counts checked, no overflow, FIFO and non-regular files rejected.
  - `inspect.rs`: caps per a decided deviation (PARITY:68).
- **`lora_proxy` framing:** hop-by-hop headers and CL/TE are stripped and the head rebuilt with a fresh Content-Length and `Connection: close`, so there is no smuggling path. Content-Length and chunk sizes are capped at 64 MiB before `need()`.
- **CP llama proxy:** upstream head built from hyper-validated parts; response headers capped at 1 MiB and bodies at 64 MiB. `client.rs:298` rejects CR/LF in outbound header names and values.
- **Paths:**
  - `/models/delete` (`models.rs:114-167,348-384`): `O_PATH|O_DIRECTORY` parent, `/proc/self/fd` root check, `unlinkat` without following links; the symlink 403 is C14.
  - `/scan-dirs`: absolute paths only, no `..`.
  - Scan `find`: roots starting with `-` are refused.
  - Log tail: path from the DB row, `O_NONBLOCK`, regular files only, 32 KiB.
  - Blob: catalog alias lookup.
- **Peer pull (`transfers.rs:569-690`):**
  - Resolve once, then connect to the LAN-checked IP, with IPv4-mapped IPv6 handled.
  - No redirects; TLS fails closed.
  - `.partial` opened with `O_NOFOLLOW`, then fsync and rename.
- **HF argv:**
  - Agent: `hf download --local-dir <canon> -- <repo> <file>` with a leading-`-` rule.
  - CP: `curl` with a fixed argv, no shell, and a 64 MiB cap; repo, author and file are checked against allowlists.
- **Engine installs:** `tag_text` refuses `.`, `..`, `current`, `/` and NUL; URLs are fixed to `https://github.com`; the symlink swap is a rename.
- **Local services:** the request supplies only a validated name. argv, cwd and env come solely from the declaration file, with the env cleared except for an inherit list and an absolute `argv[0]`.

**Panics (priority 3)**
- Plain `cargo clippy --all-targets -D warnings` is clean in both crates.
- Pedantic panic lints on non-test code: agent 63 hits, CP 68 hits. I sampled the request-reachable ones and they are bounded by construction or guarded:
  - CP: `bench.rs:151` (empty list guarded at `:143`), `events.rs:99`/`services.rs:119` (index from `enumerate`), `registry.rs:502-529` (14-column rows), `llama.rs:81` (`find` offset), `lora_share.rs:103-139` (`len` checks), `placement.rs:149-190`, `layout.rs`/`layout_api.rs` indices, `ui.rs:268`, `fingerprint.rs:89` (32-byte digest), `client.rs:79-80`/`:397` (guarded).
  - Agent: `command.rs:118-199`, `engine_install.rs:492` (internal constant argv), `catalog.rs:108` (fixed key table).
- The only reachable panic found is #5.

**Unsafe (priority 4):** every `unsafe` block in rust-agent has a `// SAFETY:` comment with a correct invariant. Exceptions: `models.rs:663` (test-only) and the #13 wording. Sites checked:
- `process.rs:40` (pre_exec is async-signal-safe), `:67/:74/:85/:100/:104/:156`
- `process/linux.rs:45,169,278,370,375,384,403,453,536,831`
- `command.rs:69,80,81,114,177,187`
- `gpu_command.rs:56,108,118`
- `inventory/linux.rs:58,219,226,230`
- `models.rs:148,153,163,182`
- `supervisor.rs:129,131`
- `hjson.rs:122`, `port_check.rs:108`
- `catalog/inspect.rs:388,597,602,618-635,729`
- macOS FFI: `macos.rs:259`, `process/macos.rs:97-534`
- rust-cp has no `unsafe`.

**Process signaling (priority 5)**
- On Linux ≥ 6.9 every group signal goes through `pidfd` with `PIDFD_SIGNAL_PROCESS_GROUP`.
- The fallback `verified_for_kill` re-checks `/proc` start ticks, PGID, SID and UID. Its residual TOCTOU window is documented in C18.
- `Group::capture` refuses pid ≤ 1 and the agent itself, and requires pgid == sid == pid.
- DB-reload adoption requires a (boot_id, pid, ticks) match or a full `verify_launch`.
- No bare-PGID fallback (C7), no `waitpid(-1)`, no global SIGCHLD reaper.
- `terminate_unmanaged` pins a pidfd and requires the UID to match.

**TLS (priority 6)**
- rustls 0.23 with ring and `with_root_certificates` in both crates.
- No `danger`, `NoVerifier` or `accept_invalid` anywhere.
- `ServerName` is used for host-name verification.
- A configured but missing or empty `CURL_CA_BUNDLE`/`SSL_CERT_FILE` fails closed with no system fallback, and the failure is cached as `Err`.
- The `curl` invocations do not use `-k`.

**SQL (priority 7):** every `format!` SQL interpolates only `'static` identifiers:
- `engine_install.rs:116,628,689,693`
- `store.rs:257,350`
- `bench.rs:280,296`
- `placement.rs:483,501`
- `profile_vram.rs:310,320`

All other queries bind parameters. `VACUUM INTO` binds its path (`backup.rs:102`).

**Dependencies (priority 8):** `cargo deny check` passes all sections in both crates. The only warnings are the yanked crates in #17.

## Command results

Every command ran with `CARGO_TARGET_DIR=/tmp/wg-review-target`, once in each crate.

| Command | rust-agent | rust-cp |
|---|---|---|
| `cargo clippy --locked --all-targets -- -D warnings` | exit 0, 0 lints | exit 0, 0 lints |
| `cargo clippy --locked --all-targets -- -D warnings -W clippy::unwrap_used -W clippy::expect_used -W clippy::indexing_slicing` | exit 101: lib 63 errors; lib test 317 (mostly test `unwrap`) | exit 101: lib 68 errors; lib test 542 |
| `cargo clippy --locked --lib --bins` with the same `-W` flags | exit 101, 63 errors: 31 indexing, 26 slicing, 4 expect, 2 unwrap | exit 101, 68 errors: 41 indexing, 24 slicing, 3 expect |
| `cargo deny --offline check` | exit 0: advisories ok, bans ok, licenses ok, sources ok; 4 `warning[yanked]` | exit 0: advisories ok, bans ok, licenses ok, sources ok; 2 `warning[yanked]` |
| `cargo deny check advisories` (fetched the advisory DB) | exit 0: advisories ok | exit 0: advisories ok |

`cargo audit` is not installed; `cargo deny`'s advisories check covers the same RustSec database.

Logs: `/tmp/wg-review-clippy-{,prod-,plain-}*.log`, `/tmp/wg-review-deny{,-adv}-*.log`.

## Disposition (2026-12-21)

- Fixed: #1 (M1) dd2a793, #2 (M2) e9784ee, #3 (M3) 84ac089, #5 (chunk-size overflow) 16afc2c, #8 (CP `agent_url` userinfo, rust-cp difference 34) 6a85840.
- Fixed (low, A22): #4 70b3fb1 (hyper http1 + `TokioTimer` 30 s header-read timeout, 1024-connection cap; bodies and streamed responses untimed) plus the bounded lingering close it needed on macOS (ba7abf2 member proxy, cc4fa72 both servers: ≤ 4 MiB / 2 s); #6 189621e (incremental parser, differential test against the old whole-buffer parser); #7 708e8bf (400 for CR/LF/NUL in a head line or a non-token name, C11); #9 cfa79bf (rust-cp difference 35).
- Fixed (info): #12 1200862, #13 3c5a42c, #14 e56a9d3, #17 02566ce (`cargo deny` clean, no yanked crates).
- Accepted / no change (info): #10 (`extra_flags` is the documented escape hatch; listed for Nina with C10), #11 (loopback pulls need an authenticated caller and send no bearer), #15 (matches v0.9.7 `group_alive`), #16 (matches the v0.9.7 tier table; documented in rust-cp/PARITY.md "Auth").
