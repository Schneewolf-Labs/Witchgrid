# Witchgrid Agent

Per-node supervisor (`witchgrid-agent`) and standalone GGUF inspector CLI (`witchgrid-inspect`).

## CP registration

`WITCHGRID_CP_URL` and `WITCHGRID_AGENT_URL` are required; a missing one exits 1. The CP URL must be `http://` (LAN hosts included) with no userinfo, query, or fragment, else startup exits 1. A nonempty `WITCHGRID_SHARED_SECRET` is sent in both the `Authorization: Bearer` header and JSON `_auth_token`.

The agent reports its node ID, hostname (`hostname` from `PATH`, fallback `unknown`), advertised URL, role, version label (`witchgrid-agent/<version>`), persisted `auto_restart`, public `local` service declarations, and hardware, model, runtime, unmanaged-process, and VRAM/GPU inventory. Each request has a two-second deadline through response headers. After boot, the agent waits `WITCHGRID_HEARTBEAT_SECONDS` between attempts (default 30 s; must be a positive 32-bit integer). The local watchdog and HTTP handlers run independently of periodic heartbeats.

## Requirements and checks

Use Linux 6.9 or later (recommended) with mounted, readable procfs and permitted `pidfd_open` and `pidfd_send_signal` syscalls. On 6.9+ the process-group flag lets the agent signal the group tied to a verified pidfd even after its leader exits and is reaped, avoiding numeric PID reuse during stop.

Older kernels (Linux 5.3+, e.g. Ubuntu 22.04/24.04 6.8 kernels) reject the group flag with `EINVAL`. The agent then selects a verified `kill(-pgid)` fallback: right before every group signal it re-checks that the group is still the service's (pinned `/proc/<pid>` start ticks, PGID, SID, and UID).

At startup the agent runs preflight checks verifying procfs matches its PID namespace and probing `pidfd_send_signal` with signal 0 on its own process group. The chosen mode is logged once as `[agent] process-group signalling: ...`.

Test-only environment seams (honoured only in test and debug builds; ignored in release builds):

- `WITCHGRID_RUST_FORCE_PGID_FALLBACK=1`: forces the `kill(-pgid)` fallback on 6.9+ kernels so its tests run on any host (`WITCHGRID_RUST_FORCE_PGID_FALLBACK=1 cargo test -p witchgrid-agent --bin witchgrid-agent`).
- `WITCHGRID_TEST_CUDA_ROOT=<dir>`: overrides the fixed `/usr/local/cuda/bin/nvcc` probe with `<dir>/bin/nvcc` during engine-install tests.

MSRV is Rust 1.94 (`rust-version` in `Cargo.toml`). A C compiler and linker are required at build time for the bundled SQLite (`libsqlite3-sys`) and `ring`.

From the repository root:

```sh
cargo fmt --all --check
cargo clippy -p witchgrid-agent --all-targets --locked -- -D warnings
cargo test -p witchgrid-agent --locked
cargo build -p witchgrid-agent --locked
```

## Install, upgrade and rollback (Linux)

Build the reproducible Linux x86-64 release package from the repository root with `agent/scripts/package.sh [OUT_DIR]`. It runs a `--locked` release build and writes `witchgrid-agent-<version>-linux-x86_64.tar.gz` and `SHA256SUMS`. The tarball holds `bin/{witchgrid-agent,witchgrid-inspect}`, `install-agent.sh`, `systemd/` units, this README, and `DEPENDENCIES.md`. `agent/scripts/check-reproducible.sh` builds twice from independent paths and requires identical hashes; `agent/scripts/check-glibc-floor.sh` enforces the glibc 2.35 (Ubuntu 22.04) floor and `NEEDED` allow-list.

Runtime requirements: glibc ≥ 2.35, `libgcc_s`, no system SQLite (bundled SQLite 3.55.0; see [DEPENDENCIES.md](DEPENDENCIES.md)), and Linux ≥ 6.9 recommended (5.3+ supported via fallback).

```sh
sha256sum -c SHA256SUMS && tar -xzf witchgrid-agent-*-linux-x86_64.tar.gz && cd witchgrid-agent-*/
./install-agent.sh                                  # -> ~/.local/bin/witchgrid-agent (+ witchgrid-inspect)
./install-agent.sh --prefix /usr/local              # system-wide install
./install-agent.sh --dest "$HOME/witchgrid-agent"   # custom destination path
./install-agent.sh --rollback [--prefix …|--dest …] # restore FILE.prev
```

- Each replacement writes a temporary file in the target directory, flushes it, and renames it atomically over the target.
- The previous binary is kept as `FILE.prev` (rollback source) and as `FILE.bak.<UTC time>`.
- The script refuses symlinked or non-regular targets, non-x86-64-ELF sources, relative paths, and any target under `~/.witchgrid`. It never restarts any service unless `--restart-unit witchgrid-agent [--user]` is passed.
- Units: `packaging/witchgrid-agent.service` (system; env in `/etc/witchgrid/agent.env`) and `packaging/witchgrid-agent.user.service` (`~/.config/systemd/user/witchgrid-agent.service`; env in `~/.witchgrid/agent.env`; `loginctl enable-linger`). Both set `KillMode=process` so stopping or upgrading the agent leaves running inference services alive to be adopted by the restarted agent. On macOS, `packaging/ai.flammen.witchgrid-agent.plist` sets `AbandonProcessGroup = true` for the same reason.
- `tests/install_agent_test.py` and `tests/launchd_plist_test.py` test installer edge cases and launchd plist invariants offline.

## Operational notes

- Use trusted, private directories for `HOME`, `WITCHGRID_DATA_DIR`, and `WITCHGRID_LOCAL_SERVICES`. The agent acquires `agent.lock` and refuses to start if another process holds `witchgrid-agent.db` open.
- Adoption requires a live, verifiable leader and a TCP listener in its group. Wrappers that rewrite argv or move the listener out of the original group can fail verification.
- Treat a preflight failure, `identity_error`, or a `202` stop with `gone: false` as reasons to inspect the host before continuing.
