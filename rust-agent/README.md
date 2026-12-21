# Experimental Witchgrid Rust agent

This development-branch prototype exercises the offline `local` service lifecycle with disposable state and fake services. It covers declaration loading, spawn, list, stop, restart, and sequential handoff with the agent from Witchgrid v0.9.7, built with Hemlock. The loopback API exposes `/healthz`, `/local-services`, `/services`, `/services/stop`, and `/settings`. Deployment, production adoption, fleet-wide control-plane integration, readiness probing, GPU measurement, and nonlocal engines are outside this milestone.

## Optional CP registration

Use only a disposable loopback control plane (CP). The [stop integration test](../tests/integration/test_cp_stop_drain.py) uses private copies of two Hemlock CP binaries with fresh state and a fake worker. The agent parity suite uses a fake CP. With `WITCHGRID_CP_URL` unset or empty, Rust stays standalone. To enable boot and periodic `POST /register` requests, set both `WITCHGRID_CP_URL` and the advertised `WITCHGRID_AGENT_URL` to plain HTTP origins with literal loopback IPs and explicit nonzero ports. Omit trailing slashes, paths, credentials, queries and fragments. A nonempty `WITCHGRID_SHARED_SECRET` goes in both the bearer header and JSON `_auth_token`. Use synthetic credentials.

The agent sends its node ID, environment-only `HOSTNAME` (fallback `unknown`), advertised URL, Rust build label (`witchgrid-rust-agent/0.1.0`), persisted `auto_restart` and public local declarations read for each attempt. It omits role and all hardware, model, runtime, unmanaged-process and VRAM/GPU inventory. Each request has a two-second deadline through response headers. After boot, the agent waits `WITCHGRID_HEARTBEAT_SECONDS` between attempts, including after CP failures. Unset or empty selects 30 seconds. A supplied value must be a positive 32-bit integer in seconds or startup fails. Invalid registration URLs or credentials disable the sender. The local watchdog and HTTP handlers run independently of periodic network waits. Health reports HTTP availability only. [Verification and limits](PROGRESS.md#periodic-loopback-registration)

## Requirements and checks

Use Linux 6.9 or later (recommended) with mounted, readable procfs and permitted `pidfd_open` and `pidfd_send_signal` syscalls. On 6.9+ the process-group flag lets Rust signal the group tied to a verified pidfd even after its leader exits and is reaped, avoiding numeric PID reuse during stop. The version floor is for upstream Linux. Sandbox filters can still deny the syscalls. [Linux `pidfd_send_signal(2)` manual](https://man7.org/linux/man-pages/man2/pidfd_send_signal.2.html)

Older kernels (Linux 5.3+, e.g. the 6.8 kernels of Ubuntu 24.04 and 22.04 HWE) reject the group flag with `EINVAL`. The agent then uses a verified `kill(-pgid)` fallback instead of refusing to start. Right before every group signal it re-checks that the group is still the service's: the captured leader's pinned `/proc/<pid>` directory still has the recorded start ticks, PGID and SID and its pidfd accepts signal 0, or, once the leader is gone, no process holds the number and at least one live member of that session and process group started no earlier than the recorded leader and runs as the agent's UID. If nothing verifies, the group counts as gone and is not signalled. Residual window: Linux keeps a PGID out of PID allocation while any task still uses it, so a wrong group is hit only if the leader is reaped, every member exits and the number is reused for a new session leader between that check and `kill(2)`. This is narrower than v0.9.7's unguarded `kill(-pgid)`; 6.9+ closes it.

At startup the agent checks that procfs matches its PID namespace and reads the boot and process identity data it needs. It opens a pidfd for the verified leader of its own process group and calls `pidfd_send_signal` with the process-group flag and signal 0. If that alone fails with `EINVAL` and the same call without the flag succeeds, it selects the fallback and also sends `kill(-pgid, 0)` to its own group. Every other failure (no procfs, `pidfd_open` unavailable or denied, `EPERM`, a filter returning `EINVAL` for every `pidfd_send_signal`) exits before HTTP bind, state access or service reconciliation. The probe delivers no signal and starts no child. The chosen mode is logged once as `[agent] process-group signalling: ...`. Run the agent in a process group with a live, visible leader. A missing group leader or procfs mounted for a different PID namespace fails preflight.

`WITCHGRID_RUST_FORCE_PGID_FALLBACK=1` forces the fallback on 6.9+ kernels so its tests run anywhere (`WITCHGRID_RUST_FORCE_PGID_FALLBACK=1 cargo test`). Only test and debug builds honour it; release builds ignore it.

`WITCHGRID_TEST_CUDA_ROOT=<dir>` is a test seam for the engine install auto-detect: when set and non-empty, the fixed `/usr/local/cuda/bin/nvcc` probe becomes `<dir>/bin/nvcc` (`which nvcc` on PATH is still the fallback, and error texts still name `/usr/local/cuda/bin`). Unset or empty, the default, keeps v0.9.7's behaviour. `tests/hemlock_parity.py` sets it for the Rust agent and gives v0.9.7, which only reads the fixed path, the same fake root by bind-mounting it over `/usr/local` in a private user and mount namespace. Production units do not set it.

Rust and Cargo 1.94.0 were tested. Install a C compiler and linker (SQLite is compiled from the copy bundled by `libsqlite3-sys`). The fake workers use `/usr/bin/python3` (3.10+).

From `rust-agent/`, run the socket-free Rust checks and build the debug binary for the Python suite. The startup failure tests install seccomp filters on private agent subprocesses.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --locked
```

## Release parity fixture

Manually retrieve the `witchgrid-agent-linux-x86_64` asset from the Witchgrid v0.9.7 release (commit `bf54c615694463ba42e10b794ae2649388003ecb`). Store it outside the checkout and set `WITCHGRID_HEMLOCK_ORACLE` to its absolute path. The fixture checks the private copy against the pinned SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb` before making it executable. The explicit Python suite runs that copy with a fake loopback control plane, fake HTTP workers, and temporary state. Cargo checks and the Python oracle validation tests need no release binary. [Witchgrid v0.9.7 release](https://github.com/Schneewolf-Labs/Witchgrid/releases/tag/v0.9.7)

```sh
oracle="${WITCHGRID_HEMLOCK_ORACLE:?Set the absolute path to the v0.9.7 Linux x86-64 release binary}"
fixture=$(mktemp -d)
trap 'rmdir -- "$fixture"' EXIT
env -i HOME="$fixture" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/python3 -I tests/hemlock_parity.py
```

The full suite requires loopback sockets. Append `BootRegistrationRelease HeartbeatRegistrationRelease` to the sanitized command above to select the registration cases. To check the oracle path and checksum handling without sockets, run `/usr/bin/python3 -I tests/hemlock_parity.py OracleValidation`.

## Inspect CLI parity

`witchgrid-inspect <path-to-model.gguf>` is the Rust port of the v0.9.7 inspect CLI. To compare it with the release binary, retrieve the `witchgrid-inspect-linux-x86_64` asset from the same v0.9.7 release and store it outside the checkout. The suite copies it to a private temporary directory and checks the SHA-256 `386f5fec06f4f2df7af69887c5a2d3d245bccbf90aa309befd156e8b9fc3ea63` before running it. It generates synthetic GGUF fixtures (large sizes are sparse files) and runs both binaries on each one. Every run has a 20-second timeout and a 2 GiB address-space limit. The suite compares stdout, stderr and exit status, and prints the decided deviations. It takes about 90 seconds and needs no sockets beyond one Unix socket fixture.

```sh
cargo build --locked --bin witchgrid-inspect
oracle="${WITCHGRID_HEMLOCK_INSPECT_ORACLE:?Set the absolute path to the v0.9.7 witchgrid-inspect Linux x86-64 release binary}"
fixture=$(mktemp -d)
trap 'rmdir -- "$fixture"' EXIT
env -i HOME="$fixture" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_INSPECT_ORACLE="$oracle" /usr/bin/python3 -I tests/inspect_parity.py
```

Add `--record` to rewrite `tests/inspect_recorded.json`. `cargo test` replays that file without the oracle. To check only the oracle path and checksum handling, run `/usr/bin/python3 -I tests/inspect_parity.py OracleValidation`.

## Install, upgrade and rollback (Linux)

Linux x86-64 only (macOS is not packaged). Build the package with `scripts/package.sh [OUT_DIR]`. It runs a `--locked` release build and writes `witchgrid-rust-agent-<version>-linux-x86_64.tar.gz` and `SHA256SUMS`. The tarball holds both binaries, `install-agent.sh`, `systemd/` units, this README and `DEPENDENCIES.md`. The build is reproducible: build paths are remapped, `SOURCE_DATE_EPOCH` comes from the HEAD commit, and the tar is deterministic. `scripts/check-reproducible.sh` builds it twice and compares the hashes. `scripts/check-glibc-floor.sh` rejects binaries needing glibc newer than 2.35 (Ubuntu 22.04) or linking unexpected libraries.

Runtime needs: glibc ≥ 2.35, `libgcc_s`, no system SQLite (bundled SQLite 3.55.0 since the RUSTSEC-2026-0459 upgrade; see [DEPENDENCIES.md](DEPENDENCIES.md)), and Linux ≥ 6.9 recommended for pidfd group signals; older kernels use the verified `kill(-pgid)` fallback (see [Requirements](#requirements-and-checks)).

```sh
sha256sum -c SHA256SUMS && tar -xzf witchgrid-rust-agent-*-linux-x86_64.tar.gz && cd witchgrid-rust-agent-*/
./install-agent.sh                         # -> ~/.local/bin/witchgrid-agent (+ witchgrid-inspect)
./install-agent.sh --prefix /usr/local     # root must name the target
./install-agent.sh --dest "$HOME/witchgrid-agent"   # replace an existing Hemlock-layout install
./install-agent.sh --rollback [--prefix …|--dest …] # put FILE.prev back
```

- Each replacement writes a temporary file in the target directory, flushes it, and renames it over the target. A crash leaves the old or the new binary, never a mix. The next run removes stale `.NAME.tmp.*` files.
- The previous binary is kept as `FILE.prev`, which is the rollback source, and as `FILE.bak.<UTC time>`, which is never deleted. `--rollback` uses up `.prev` and keeps the replaced binary as another `.bak`.
- The script refuses symlinked or non-regular targets, non-x86-64-ELF sources, relative paths, and any target under `~/.witchgrid`. It never touches `~/.witchgrid` or any agent state. It never restarts anything unless you pass `--restart-unit witchgrid-agent [--user]`.
- Units: `systemd/witchgrid-agent.service` (system; edit `User=`, env in `/etc/witchgrid/agent.env`) and `systemd/witchgrid-agent.user.service` (installed as `~/.config/systemd/user/witchgrid-agent.service`; env in `~/.witchgrid/agent.env`; `loginctl enable-linger`). Both set `KillMode=process`, like the Hemlock guidance. A stop, restart or upgrade signals only the agent. Inference services keep running and the next agent adopts them without a respawn. The unit name matches the Hemlock agent's, so upgrading and rolling back between Hemlock v0.9.7 and Rust is a binary swap plus `systemctl [--user] restart witchgrid-agent`.
- Evidence: `tests/install_agent_test.py` covers the script edge cases (no oracle needed, runs in CI). `UpgradeRollbackRelease` in `tests/hemlock_parity.py` installs v0.9.7, upgrades to Rust, rolls back, and interrupts an upgrade, all through the script, and checks that the same workload PIDs are adopted.

## Limits and stop criteria

- Use trusted, private scratch directories for `HOME`, `WITCHGRID_DATA_DIR`, and `WITCHGRID_LOCAL_SERVICES`. Rust requires these absolute paths and a nonempty `WITCHGRID_NODE_ID`. Its file lock excludes a second Rust owner only. Reap the old owner and resolve pending stops before a handoff.
- A legacy adoption requires a live, verifiable leader and a TCP listener in its group. Wrappers that rewrite argv or move the listener out of the original group can fail that check. Descendants that leave the group and unpublished workers left by an agent crash are outside supervision.
- Treat a preflight failure, `identity_error`, or a `202` stop with `gone: false` as reasons to halt a handoff. Preflight checks the agent's startup context. Service-specific procfs restrictions, permission to send TERM or KILL, and later policy changes can still cause failures. Launch, adoption and stop still verify their target identities. A healthy `/healthz` response confirms HTTP availability. Review any unresolved group before continuing.
- Stop the experiment if parity changes the service identity or durable row across handoff, leaves an unexpected listener or worker, or affects the unrelated sentinel. See the verification record and compatibility details in [PROGRESS.md](PROGRESS.md).
