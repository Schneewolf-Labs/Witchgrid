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

Every route of the v0.9.7 route table is served; there is no `501` placeholder any more. Feature status is in [PARITY.md](PARITY.md); intentional differences are in [rust-agent/DEVIATIONS.md](../rust-agent/DEVIATIONS.md). It is not ready for production. Run it only against disposable state.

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

Rust and Cargo 1.94.0 were tested. Every dependency is already in `rust-agent`'s `Cargo.lock` at the same version, so the build works offline. `http-body` (axum's own dependency) is named directly only to implement the streamed response body. SQLite is compiled from the copy bundled by `libsqlite3-sys` (3.55.0), as in `rust-agent`.

## Checks

From `rust-cp/`:

```sh
cargo fmt --check
cargo clippy --offline --all-targets --locked -- -D warnings
cargo test --offline --locked
cargo build --offline --locked
```

`cargo test` runs the unit tests and `tests/cp_integration.rs`. The integration tests start the CP in process on `127.0.0.1:0`, with fake agents and workloads on loopback and the database in a private temporary directory.

## Release package

From `rust-cp/` (Linux x86-64, Rust 1.94.0, a C compiler for the bundled SQLite):

```sh
scripts/package.sh OUT_DIR               # honors CARGO_TARGET_DIR (default target/release-package)
scripts/check-reproducible.sh            # two clean builds, one from a copied tree: identical SHA256SUMS
scripts/check-glibc-floor.sh BINARY      # newest GLIBC_ symbol <= 2.35, NEEDED allow-list
scripts/verify-units.sh                  # unit == release unit except ExecStart; systemd-analyze verify
python3 -I scripts/gen-dependencies.py --check   # DEPENDENCIES.md current, licenses allowed
cargo deny --locked check licenses bans sources
```

`package.sh` writes `witchgrid-rust-cp-<version>-linux-x86_64.tar.gz` and its `SHA256SUMS`. The tarball holds `bin/witchgrid-rust-cp`, `systemd/witchgrid-cp.service` (the release's `scripts/witchgrid-cp.service` with only `ExecStart` changed, to the launcher), `witchgrid-rust-cp.sh` (the `docs/operations.md` launcher with the binary path changed), this README, `DEPENDENCIES.md` and an inner `SHA256SUMS`. The build is reproducible from the same commit and toolchain whatever the checkout path, `CARGO_HOME` or target directory: the binary embeds `../dashboard` and `../assets`, so the copied tree keeps `rust-cp/` beside them. Runtime needs on the CP host: glibc ≥ 2.35 (SQLite is bundled into the binary, unlike the release which `dlopen()`s the host's `libsqlite3.so.0`) and `curl` on `PATH` for the HuggingFace routes. The CI jobs `rust-cp (linux-x86_64)` (all of the above, artifact upload except on tags) and `rust-cp (macos-arm64)` (fmt, build, clippy, tests) mirror the Rust agent's.

## Install, upgrade and rollback

The Rust CP is a drop-in for the v0.9.7 CP: same environment, same `witchgrid.db` (it creates no table, column or row the release does not), same port and routes. Upgrading and rolling back are therefore a binary swap under the same unit, with no migration step. Agents and their inference services are not involved: a CP restart only interrupts heartbeats (agents retry) and CP-routed requests for the seconds the CP is down; workloads keep answering on their own ports. These steps follow the install layout of `docs/operations.md` (CP user `nbeerbower`, binaries in `$HOME`, working directory and DB in `~/witchgrid`, env in `~/.witchgrid/cp.env`). They are written from the differential evidence below and were not executed under a real systemd here. The warning at the top still applies: switching a production CP is an operator decision this runbook does not make.

**Upgrade (v0.9.7 → Rust).**

1. Check the package and keep the release binary where it is (`~/witchgrid-cp` stays the rollback target):
   ```sh
   sha256sum -c SHA256SUMS
   tar -xzf witchgrid-rust-cp-<version>-linux-x86_64.tar.gz && cd witchgrid-rust-cp-<version>-linux-x86_64
   sha256sum -c SHA256SUMS
   ```
2. Install the binary and launcher atomically (`mv`, never `cp` over a running binary):
   ```sh
   install -m 0755 bin/witchgrid-rust-cp ~/witchgrid-rust-cp.new && mv -f ~/witchgrid-rust-cp.new ~/witchgrid-rust-cp
   install -m 0755 witchgrid-rust-cp.sh ~/witchgrid-rust-cp.sh
   ```
3. Back up the database. Either take the most recent backup-loop file (`db_backup_*` settings), or after step 5's stop copy `~/witchgrid/witchgrid.db` (plus `-wal`/`-shm` if present) aside.
4. Keep the release unit and install the Rust one under the same name, so the user, working directory, DB, port and journal identifier stay the same:
   ```sh
   cp /etc/systemd/system/witchgrid-cp.service ~/witchgrid/witchgrid-cp.service.v0.9.7
   sudo install -m 0644 systemd/witchgrid-cp.service /etc/systemd/system/witchgrid-cp.service
   ```
5. `sudo systemctl daemon-reload && sudo systemctl restart witchgrid-cp`. The stop sends SIGTERM; the release checkpoints the WAL and exits, then the Rust CP opens the same file on the same port.
6. Verify: `journalctl -u witchgrid-cp` shows `witchgrid control plane 0.9.7 (rust)` and no `creating NEW database` line; `curl -s http://127.0.0.1:8765/healthz` answers `{"status":"ok","version":"0.9.7"}` (the wire version is the release's); `GET /nodes` lists the fleet as before and agents re-register within a heartbeat; `GET /resolve/<profile>` points at the same running services.

**Rollback (Rust → v0.9.7, same DB).** Put the release unit back and restart; nothing else changes:

```sh
sudo install -m 0644 ~/witchgrid/witchgrid-cp.service.v0.9.7 /etc/systemd/system/witchgrid-cp.service
sudo systemctl daemon-reload && sudo systemctl restart witchgrid-cp
```

Everything the Rust CP wrote (nodes, profiles and versions, pins, aliases, settings, layout and bench runs, measured VRAM, HF cards) is read back by the release unchanged. Restore the step 3 backup only if the database itself is damaged; it loses what was written since.

**Evidence** (`tests/cp_parity.py`, against the pinned v0.9.7 binary, loopback fakes; see [PARITY.md](PARITY.md#rows) "Persistence, WAL recovery, CP swap on one DB"):

- `CpSwap.test_upgrade_hemlock_to_rust`, `CpSwap.test_rollback_rust_to_hemlock`: stop, then start the other engine on the same DB and port. Workloads answer during the gap, the new CP sends no agent request while booting and no spawn or stop afterwards, and `/v1/llama` and `/resolve` reach the same services; equal to a same-engine restart.
- `Handoff.test_hemlock_db_opens_in_rust`, `Handoff.test_rust_db_opens_in_hemlock`, `Handoff.test_hemlock_rust_hemlock_round_trip`: populated databases (including work in flight at shutdown) give identical reads, rows and schema in either direction and after upgrade-write-rollback.
- `WalRecovery.*` (a killed CP's `-wal`/`-shm`), `BackupRestore.*` (a backup-loop file as the primary DB), `LegacySchema.*` (databases from every older release schema).

**Caveats.** A layout apply interrupted by the restart stays `running` and blocks new applies for 2 h, and a bench interrupted within 10 minutes of the restart is never reaped; both engines do this (reproduced release defects, listed in [PARITY.md at 03e3352](https://github.com/Schneewolf-Labs/Witchgrid/blob/03e3352/rust-cp/PARITY.md#reproduced-release-defects)). Only the CP is swapped here; the Rust agent has its own installer (`rust-agent/scripts/install-agent.sh`). Not exercised: a real systemd restart, a real fleet, macOS (no CP service template; the macOS job only builds and tests).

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

`WITCHGRID_RUST_CP_BIN=<absolute path>` runs another Rust build instead of `target/debug`. To run the packaged release binary, use `WITCHGRID_RUST_CP_PACKAGE=build bash scripts/ci-oracle.sh cp_parity [classes]` from the repository root. That builds the tarball with `scripts/package.sh` (or takes an absolute tarball path), unpacks it, checks its `SHA256SUMS` and points `WITCHGRID_RUST_CP_BIN` at `bin/witchgrid-rust-cp`.

The release CP calls `curl` and `sh` for its `/services` fan-out, so `PATH` must include `/usr/bin`. Every CP binds `127.0.0.1` on an ephemeral port and uses its own temporary data directory. To check the oracle path and checksum handling without sockets, run `/usr/bin/python3 -I tests/cp_parity.py OracleValidation`.

## Limits

- Inference proxy timing follows the release's source, not its binary (fixed release defect C61): a workload gets up to 600 s to send its response headers (v0.9.7 gives up with a 502 after 20 s, so a non-streaming generation longer than that failed there), a buffered request is bounded by 600 s as a whole, and a stream ends after 600 s without a chunk (v0.9.7: 60 s). Connecting is still bounded by 20 s. Bench repetitions also wait for headers (v0.9.7: 20 s), within their 120 s budget. When a client disconnects mid-stream, the Rust CP closes the upstream connection; the release keeps reading it.

- `https://` agent URLs are reached over rustls with certificate and host-name verification always on. Trust roots come from `$CURL_CA_BUNDLE`, else `$SSL_CERT_FILE`, else the system bundle. A configured file that is missing or unusable is never replaced by the system bundle: the agent is unreachable. Three differences from v0.9.7 are deliberate: POSTs (stop) work over https, a self-signed `CA:TRUE` certificate used as the server certificate is refused, and `CURL_CA_BUNDLE` alone trusts every call (C26 in [rust-agent/DEVIATIONS.md](../rust-agent/DEVIATIONS.md), formerly rust-cp difference 3).
- The HF routes read at most 64 MiB of curl output; the release reads any amount, with a scan whose time grows quadratically (over 5 minutes for 1 MiB).
- `/metrics` escapes label values and a failing bench completion stops the spawned service; the release does neither (C34, C35 in [rust-agent/DEVIATIONS.md](../rust-agent/DEVIATIONS.md)).
- Request bodies larger than 32 MiB are refused with 413. The release has no limit. Unmatched routes answer 404 without reading the body, and protected routes without a valid bearer read at most 4 MiB (then 401) before answering. A body must arrive in full within 30 s of its headers, or the CP answers 408 and closes the connection (C65).
- See [rust-agent/DEVIATIONS.md](../rust-agent/DEVIATIONS.md) for every intentional difference and [PARITY.md](PARITY.md) for what is not done.
