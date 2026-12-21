# Experimental Witchgrid Rust control plane

This development-branch crate is the Rust replacement for the control plane (CP), built slice by slice. It reproduces the Witchgrid v0.9.7 Hemlock CP (`cp/cp.hml`) for:

- Startup, configuration, the shared-bearer auth and the SQLite database.
- The node registry: `POST /register`, `GET /nodes`, `PATCH /api/nodes/{id}`, `GET /healthz` and the 90-second staleness rule.
- `GET /services`, `POST /services/stop`, `GET /resolve/{profile-or-alias}` and `GET /api/ready/{profile-or-alias}`.
- Profiles and aliases: `GET`/`POST /api/profiles`, `GET`/`PUT`/`DELETE /api/profiles/{name}`, `GET`/`PUT /api/profile-aliases`, `DELETE /api/profile-aliases/{alias}`.
- Spawn and placement: `POST /services` and `POST /api/placement_preview`.
- Owner-agent proxies: `/api/nodes/{id}/llama_cpp/{action}`, `/api/nodes/{id}/auto-restart`, `POST /unmanaged/kill`, `GET /services/log/{node}/{id}`, `POST /api/scan-dirs`, `POST /models/delete`.
- The inference proxy `/v1/llama/{profile-or-alias}/{suffix}` (any method): routing to a live service, auto-spawn (catalog, default model, shared-LoRA join, pinned and local profiles) with the cold-start readiness wait, buffered passthrough and SSE streaming.
- Declarative layout: `GET /api/layout`, `POST /api/layout/plan`, `POST /api/layout/apply` and `GET /api/layout/runs/{id}` (planner, background apply with rollback, `layout_runs`), plus `profile_vram` measured sizes and the `est_mb` refresh on register.
- Settings and config: `GET`/`PUT /api/settings` (the `cp_settings` table, seeded with the release defaults) and `GET /api/config`.
- Models: `GET /api/capabilities`, `GET /api/catalog`, `POST /models/distribute`, `GET /api/transfers`.
- HuggingFace: `POST /api/hf/search`, `/api/hf/files`, `/api/hf/card` (with the 14-day `hf_card_cache`), `/api/hf/discover` and `POST /models/pull_hf`.
- Observability: `GET /metrics` (Prometheus text from the registry), `GET /api/state` and the `GET /events` SSE feed.
- Bench: `POST /api/bench`, `GET /api/bench`, `GET /api/bench/{id}` with the background bench task, plus the startup reaper for stale `running` rows.
- The SQLite auto-backup loop driven by the `db_backup_*` settings (`VACUUM INTO`, stamps, pruning).
- MCP: `POST /mcp` (buffered JSON-RPC: `initialize`, `ping`, notifications, `tools/list`, `tools/call` of the 12 release tools through the same handlers as the HTTP routes) and `GET /mcp` (405, `Allow: POST`).
- Dashboard: the pages `GET /`, `/catalog`, `/transfers`, `/profiles`, `/bench`, `/utilities`, `/deploy`, `/settings` and the assets `GET /assets/styles.css`, `/assets/dashboard.js`, `/assets/logo.svg` (public, the release's bytes), and the HTML fragments `GET /ui/nodes`, `/ui/services`, `/ui/layout`, `/ui/profiles`, `/ui/capabilities`, `/ui/catalog`, `/ui/bench`, `/ui/transfers`, `/ui/missing`, `/ui/stats` (read tier).

Every route of the v0.9.7 route table is served; there is no `501` placeholder any more. Scope, evidence and deviations are in [PARITY.md](PARITY.md). It is not ready for production. Run it only against disposable state.

## Running

```sh
cargo build --offline --locked
WITCHGRID_DATA_DIR=/path/to/scratch WITCHGRID_CP_HOST=127.0.0.1 WITCHGRID_CP_PORT=18765 \
  target/debug/witchgrid-rust-cp
```

The environment matches v0.9.7:

| Variable | Default | Meaning |
| --- | --- | --- |
| `WITCHGRID_CP_HOST` / `WITCHGRID_CP_PORT` | `0.0.0.0` / `8765` | Bind address. An empty value means the default. An unparsable port stops startup. |
| `WITCHGRID_DATA_DIR` | unset | Directory for `witchgrid.db` (trailing slashes stripped, created if missing). If unset, the CP uses `witchgrid.db` in the working directory and logs a warning before creating a new one. |
| `WITCHGRID_SHARED_SECRET` | unset | Enables auth. Callers present `Authorization: Bearer <secret>` or a JSON body `_auth_token`. The CP sends both to agents. |
| `WITCHGRID_AUTH_PROTECT_READ` / `_INFERENCE` | off | `1/true/yes/on` also gates read routes / `/v1/llama/*`. They do nothing without a secret. |
| `WITCHGRID_STALE_NODE_SECONDS` | `90` | Heartbeat staleness window. |
| `WITCHGRID_MEASURE_MIN_UPTIME_S` | `45` | Minimum uptime before a service's measured VRAM is recorded. |

The HuggingFace routes run `curl` from `PATH` exactly as v0.9.7 does (`curl -sSL --max-time 30 -w "\n%{http_code}" <url>`, no shell, no token), so `curl` must be installed for them. Its output is capped at 64 MiB.

The database opens with `busy_timeout=5000`, `journal_mode=WAL` and `synchronous=NORMAL`, as in v0.9.7. The CP creates every release table, with DDL copied verbatim from the release, plus the release's additive `ALTER`s. It seeds the 6 default settings and the 17 default profiles byte-for-byte as the release stores them (`src/default_profiles.json`, captured from a fresh release database) using insert-or-ignore. The release CP can open a Rust-created file, and the reverse also works. SIGTERM or SIGINT runs `PRAGMA wal_checkpoint(TRUNCATE)` and exits 0.

Rust and Cargo 1.94.0 were tested. Every dependency is already in `rust-agent`'s `Cargo.lock` at the same version, so the build works offline. `http-body` (axum's own dependency) is named directly only to implement the streamed response body. SQLite is linked from the system library, as in `rust-agent`.

## Checks

From `rust-cp/`:

```sh
cargo fmt --check
cargo clippy --offline --all-targets --locked -- -D warnings
cargo test --offline --locked
cargo build --offline --locked
```

`cargo test` runs the unit tests and `tests/cp_integration.rs`. The integration tests start the CP in process on `127.0.0.1:0`, with fake agents and workloads on loopback and the database in a private temporary directory.

## Differential parity suite

`tests/cp_parity.py` runs the v0.9.7 Hemlock CP release binary and the Rust CP against the same fake agents, fake workloads and request sequences. It compares status codes, the `content-type`, `www-authenticate`, `x-witchgrid-unreachable`, `x-witchgrid-stale` and `connection` headers, normalized JSON bodies (ports, timestamps and transport-error text are normalized) and SQLite rows. The `HfDiscovery` and `PullHf` classes put a fake `curl` first on both CPs' `PATH` (it records its argv and serves canned answers; the suite asserts it shadows any real curl), so no request reaches huggingface.co. The `LlamaProxy` class also compares the exact request bytes each fake workload received, SSE event sequences with their flush timing, readiness probe counts and the fake agents' request logs. It takes a few minutes longer than the rest, mostly the real 60 s auto-spawn readiness budget. `Metrics`, `State`, `Events`, `Bench` and `Backup` cover the observability slice; `Bench` (about 5 minutes, the real 120 s bench readiness budget) and `Backup` (about 4.5 minutes, two one-minute passes per engine) are the slowest classes. `Mcp` byte-compares JSON-RPC envelopes and replays a client exchange calling every tool.

**Oracle.** The oracle is the `witchgrid-cp-linux-x86_64` asset from the [v0.9.7 release](https://github.com/Schneewolf-Labs/Witchgrid/releases/tag/v0.9.7) (commit `bf54c615694463ba42e10b794ae2649388003ecb`, built by CI with Hemlock 2.16.0). Its pinned SHA-256 is:

```
3c30cf3e3578749263eae400946a9103e5fed34d2a1f8e9112f595fe681259de
```

This value matches the release's own `SHA256SUMS`. The suite copies the binary to a private directory, verifies the copy, then runs it. It never rebuilds the oracle from source, so the local Hemlock 2.18.0 is not involved. Fetch it read-only into a directory outside the checkout:

```sh
oracle_dir=$(mktemp -d)
gh release download v0.9.7 -R Schneewolf-Labs/Witchgrid -p witchgrid-cp-linux-x86_64 -D "$oracle_dir"
```

Then run the suite with a sanitized environment and a scratch `HOME`:

```sh
cargo build --offline --locked
fixture=$(mktemp -d)
env -i HOME="$fixture" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_CP_ORACLE="$oracle_dir/witchgrid-cp-linux-x86_64" \
  /usr/bin/python3 -I tests/cp_parity.py
rmdir "$fixture"
```

The release CP calls `curl` and `sh` for its `/services` fan-out, so `PATH` must include `/usr/bin`. Every CP binds `127.0.0.1` on an ephemeral port and uses its own temporary data directory. To check the oracle path and checksum handling without sockets, run `/usr/bin/python3 -I tests/cp_parity.py OracleValidation`.

## Limits

- Inference proxy timing follows the measured v0.9.7 binary, not its source: an upstream request fails with 502 when response headers take more than 20 s (so a non-streaming generation longer than that fails, as in the release), and a stream ends after 60 s without a chunk. When a client disconnects mid-stream, the Rust CP closes the upstream connection; the release keeps reading it.

- Outbound CP→agent calls support `http://` only. A registered `https://` agent URL is accepted, as in v0.9.7, but calls to it fail. They show up as unreachable or as a 502.
- `/register` does not refresh `profile_vram.est_mb` (the release's GGUF estimate for the measured profile). That value belongs to the placement slice.
- The HF routes read at most 64 MiB of curl output; the release reads any amount, with a scan whose time grows quadratically (over 5 minutes for 1 MiB).
- `/metrics` escapes label values and a failing bench completion stops the spawned service; the release does neither (safety deviations in [PARITY.md](PARITY.md)).
- Request bodies larger than 32 MiB are refused with 413. The release has no limit.
- See [PARITY.md](PARITY.md) for every observed difference and what is explicitly not done.
