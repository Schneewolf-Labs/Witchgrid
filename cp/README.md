# Witchgrid Control Plane

Central control plane daemon (`witchgrid-cp`):

- Startup, configuration, optional shared-bearer auth, and SQLite persistence (`witchgrid.db`).
- Node registry: `POST /register`, `GET /nodes`, `PATCH /api/nodes/{id}`, `GET /healthz`, and the configurable staleness window (default 90 s).
- Service proxy and routing: `GET /services`, `POST /services`, `POST /services/stop`, `POST /api/placement_preview`, `GET /resolve/{profile-or-alias}`, `GET /api/ready/{profile-or-alias}`.
- Profiles and aliases: `GET`/`POST /api/profiles`, `GET`/`PUT`/`DELETE /api/profiles/{name}`, `GET`/`PUT /api/profile-aliases`, `DELETE /api/profile-aliases/{alias}`.
- Owner-agent proxies: `/api/nodes/{id}/llama_cpp/{action}`, `/api/nodes/{id}/auto-restart`, `POST /unmanaged/kill`, `GET /services/log/{node}/{id}`, `POST /api/scan-dirs`, `POST /models/delete`.
- Inference proxy `/v1/llama/{profile-or-alias}/{suffix}`: routing to a live service, auto-spawn (catalog, default model, shared-LoRA join, pinned and local profiles) with readiness wait, buffered passthrough, and unbuffered SSE streaming.
- Declarative layout: `GET /api/layout`, `POST /api/layout/plan`, `POST /api/layout/apply`, `GET /api/layout/runs/{id}`, measured `profile_vram`, and sticky pins.
- Settings and config: `GET`/`PUT /api/settings`, `GET /api/config`.
- Models & HuggingFace: `GET /api/capabilities`, `GET /api/catalog`, `POST /models/distribute`, `GET /api/transfers`, `POST /api/hf/{search,files,card,discover}`, `POST /models/pull_hf`.
- Observability & bench: `GET /metrics` (Prometheus), `GET /api/state`, `GET /events` (SSE), `POST`/`GET /api/bench`, SQLite auto-backup loop (`VACUUM INTO`).
- MCP: `POST /mcp` (Streamable HTTP JSON-RPC exposing the 12 fleet tools).
- Embedded HTMX dashboard: `dashboard/*` and `assets/logo.svg` compiled directly into the binary via `include_bytes!`.

## Running

```sh
cargo build -p witchgrid-cp --locked
WITCHGRID_DATA_DIR=/path/to/data WITCHGRID_CP_HOST=127.0.0.1 WITCHGRID_CP_PORT=8765 \
  target/debug/witchgrid-cp
```

### Environment variables

| Variable | Default | Meaning |
| --- | --- | --- |
| `WITCHGRID_CP_HOST` / `WITCHGRID_CP_PORT` | `0.0.0.0` / `8765` | Bind address. An empty value uses the default; an unparsable port fails startup. |
| `WITCHGRID_DATA_DIR` | unset | Directory for `witchgrid.db` (created if missing). If unset, uses `witchgrid.db` in the working directory and warns before creating a new DB. |
| `WITCHGRID_SHARED_SECRET` | unset | Enables auth. Callers present `Authorization: Bearer <secret>` or JSON body `_auth_token`. |
| `WITCHGRID_AUTH_PROTECT_READ` / `_INFERENCE` | off | `1/true/yes/on` also gates read routes / `/v1/llama/*`. Ignored when no secret is set. |
| `WITCHGRID_STALE_NODE_SECONDS` | `90` | Heartbeat staleness window. |
| `WITCHGRID_MEASURE_MIN_UPTIME_S` | `45` | Minimum uptime before a service's measured VRAM is recorded. |

The HuggingFace routes invoke `curl` from `PATH` (`curl -sSL --max-time 30 -w "\n%{http_code}" <url>`, no shell, output capped at 64 MiB).

SQLite opens with `busy_timeout=5000`, `journal_mode=WAL`, and `synchronous=NORMAL`. SIGTERM or SIGINT runs `PRAGMA wal_checkpoint(TRUNCATE)` and exits cleanly.

## Checks

From the repository root (MSRV Rust 1.94 + a C compiler for bundled SQLite and `ring`):

```sh
cargo fmt --all --check
cargo clippy -p witchgrid-cp --all-targets --locked -- -D warnings
cargo test -p witchgrid-cp --locked
cargo build -p witchgrid-cp --locked
```

`cargo test` runs unit tests and `cp/tests/cp_integration.rs` in-process on `127.0.0.1:0` with temporary SQLite databases.

## Release package

From the repository root (Linux x86-64):

```sh
cp/scripts/package.sh OUT_DIR                       # honors CARGO_TARGET_DIR (default target/release-package)
cp/scripts/check-reproducible.sh                    # two clean builds from distinct paths: identical SHA256SUMS
cp/scripts/check-glibc-floor.sh BINARY              # newest GLIBC_ symbol <= 2.35, NEEDED allow-list
cp/scripts/verify-units.sh                          # systemd-analyze verify on packaging/witchgrid-cp.service
python3 -I cp/scripts/gen-dependencies.py --check   # DEPENDENCIES.md current, licenses allowed
cargo deny --locked check licenses bans sources
```

`package.sh` writes `witchgrid-cp-<version>-linux-x86_64.tar.gz` and `SHA256SUMS`. The tarball holds `bin/witchgrid-cp`, `systemd/witchgrid-cp.service`, `witchgrid-cp.sh` (launcher), this README, `DEPENDENCIES.md`, and an inner `SHA256SUMS`. Runtime requirements on the CP host: glibc ≥ 2.35 (SQLite is bundled into the binary) and `curl` on `PATH` for HuggingFace routes.

## Install and upgrade

Following the `docs/operations.md` layout (binaries in `$HOME`, working directory and DB in `~/witchgrid`, env in `~/.witchgrid/cp.env`):

1. Verify and unpack the tarball:
   ```sh
   sha256sum -c SHA256SUMS
   tar -xzf witchgrid-cp-<version>-linux-x86_64.tar.gz && cd witchgrid-cp-<version>-linux-x86_64
   sha256sum -c SHA256SUMS
   ```
2. Install the binary and launcher atomically (`mv`, never `cp` over a running binary):
   ```sh
   install -m 0755 bin/witchgrid-cp ~/witchgrid-cp.new && mv -f ~/witchgrid-cp.new ~/witchgrid-cp
   install -m 0755 witchgrid-cp.sh ~/witchgrid-cp.sh
   ```
3. Install or update the systemd unit if needed:
   ```sh
   sudo install -m 0644 systemd/witchgrid-cp.service /etc/systemd/system/witchgrid-cp.service
   sudo systemctl daemon-reload
   ```
4. Restart: `sudo systemctl restart witchgrid-cp` (SIGTERM checkpoints the WAL cleanly before exit).
5. Verify: `journalctl -u witchgrid-cp -n 20`, `curl -fsS http://127.0.0.1:8765/healthz`, and `curl -fsS http://127.0.0.1:8765/nodes`.

## Operational limits

- Inference proxy timeouts: 20 s connect, 600 s header/buffered/stream-idle deadline. Disconnecting clients close the upstream connection.
- `https://` agent URLs use `rustls` with certificate and hostname verification always on; trust roots come from `$CURL_CA_BUNDLE`, else `$SSL_CERT_FILE`, else the system CA bundle (missing configured bundles fail closed).
- Request bodies larger than 32 MiB return `413`; protected routes without a valid bearer read at most 4 MiB before returning `401`; bodies must complete within 30 s (`408`).
