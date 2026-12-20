# Experimental Witchgrid Rust agent

This development-branch prototype exercises the offline `local` service lifecycle with disposable state and fake services. It covers declaration loading, spawn, list, stop, restart, and sequential handoff with the agent from Witchgrid v0.9.7, built with Hemlock. The loopback API exposes `/healthz`, `/local-services`, `/services`, `/services/stop`, and `/settings`. Deployment, production adoption, fleet-wide control-plane integration, readiness probing, GPU measurement, and nonlocal engines are outside this milestone.

## Optional CP registration

Use only a disposable loopback control plane (CP). The [stop integration test](../tests/integration/test_cp_stop_drain.py) uses private copies of two Hemlock CP binaries with fresh state and a fake worker. The agent parity suite uses a fake CP. With `WITCHGRID_CP_URL` unset or empty, Rust stays standalone. To enable boot and periodic `POST /register` requests, set both `WITCHGRID_CP_URL` and the advertised `WITCHGRID_AGENT_URL` to plain HTTP origins with literal loopback IPs and explicit nonzero ports. Omit trailing slashes, paths, credentials, queries and fragments. A nonempty `WITCHGRID_SHARED_SECRET` goes in both the bearer header and JSON `_auth_token`. Use synthetic credentials.

The agent sends its node ID, environment-only `HOSTNAME` (fallback `unknown`), advertised URL, Rust build label (`witchgrid-rust-agent/0.1.0`), persisted `auto_restart` and public local declarations read for each attempt. It omits role and all hardware, model, runtime, unmanaged-process and VRAM/GPU inventory. Each request has a two-second deadline through response headers. After boot, the agent waits `WITCHGRID_HEARTBEAT_SECONDS` between attempts, including after CP failures. Unset or empty selects 30 seconds. A supplied value must be a positive 32-bit integer in seconds or startup fails. Invalid registration URLs or credentials disable the sender. The local watchdog and HTTP handlers run independently of periodic network waits. Health reports HTTP availability only. [Verification and limits](PROGRESS.md#periodic-loopback-registration)

## Requirements and checks

Use Linux 6.9 or later with mounted, readable procfs and permitted `pidfd_open` and `pidfd_send_signal` syscalls. The process-group flag lets Rust signal the group tied to a verified pidfd even after its leader exits and is reaped, avoiding numeric PID reuse during stop. The version floor is for upstream Linux. Sandbox filters can still deny the syscalls. [Linux `pidfd_send_signal(2)` manual](https://man7.org/linux/man-pages/man2/pidfd_send_signal.2.html)

At startup the agent checks that procfs matches its PID namespace and reads the boot and process identity data it needs. It opens a pidfd for the verified leader of its own process group and calls `pidfd_send_signal` with the process-group flag and signal 0. A failure exits before HTTP bind, state access or service reconciliation. The probe delivers no signal and starts no child. Run the agent in a process group with a live, visible leader. A missing group leader or procfs mounted for a different PID namespace fails preflight.

Rust and Cargo 1.94.0 were tested. Install system SQLite development files and a linker. The fake workers use `/usr/bin/python3` (3.10+).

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

## Limits and stop criteria

- Use trusted, private scratch directories for `HOME`, `WITCHGRID_DATA_DIR`, and `WITCHGRID_LOCAL_SERVICES`. Rust requires these absolute paths and a nonempty `WITCHGRID_NODE_ID`. Its file lock excludes a second Rust owner only. Reap the old owner and resolve pending stops before a handoff.
- A legacy adoption requires a live, verifiable leader and a TCP listener in its group. Wrappers that rewrite argv or move the listener out of the original group can fail that check. Descendants that leave the group and unpublished workers left by an agent crash are outside supervision.
- Treat a preflight failure, `identity_error`, or a `202` stop with `gone: false` as reasons to halt a handoff. Preflight checks the agent's startup context. Service-specific procfs restrictions, permission to send TERM or KILL, and later policy changes can still cause failures. Launch, adoption and stop still verify their target identities. A healthy `/healthz` response confirms HTTP availability. Review any unresolved group before continuing.
- Stop the experiment if parity changes the service identity or durable row across handoff, leaves an unexpected listener or worker, or affects the unrelated sentinel. See the verification record and compatibility details in [PROGRESS.md](PROGRESS.md).
