# Offline Rust agent verification

Nina approved the offline prototype on 2026-12-12 and development branch publication on 2026-12-13. The scope is disposable `local` service lifecycle testing on `oxana/rust-agent-prototype`.

## Evidence

- On 2026-12-13 the operator independently passed `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` (7 tests), `cargo build --locked`, and the Python suite (4 tests) on the pre-finalization prototype.
- The operator's Python run covered two fixture regressions and both handoff cases against the compiled v0.9.7 release. Hemlock → Rust → Hemlock → Rust retained service identity, endpoint, configuration, fingerprint, and durable SQLite fields before Rust drained the group with an unrelated sentinel surviving. Rust → Hemlock likewise retained the running service and let Hemlock stop it gracefully. The fixture used temporary data, fake services, and loopback traffic.
- After finalization, the operator independently reran `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test`, and `cargo build --locked`: all exited 0, with 9 Rust tests passed and none failed or ignored. The sanitized Python suite with an explicit `WITCHGRID_HEMLOCK_ORACLE` passed all 7 tests, including both real release handoffs, both fixture regressions, and three oracle path/checksum checks. This run used Rust 1.94.0 on Linux 7.2.10-sabre+; older kernels and deployment hosts have not been qualified.

## Runtime process capability preflight

- Startup now checks procfs identity access, opens a pidfd for the verified leader of the agent's process group, and sends group signal 0 before binding HTTP. The successful check is required to open the supervisor's state.
- On Rust and Cargo 1.94.0 and Linux 7.2.10-sabre+, `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` (13 passed), and `cargo build --locked` exited 0. Four startup tests used seccomp to simulate unsupported `pidfd_open`, unsupported and denied process-group signaling, and denied procfs enumeration. They reject socket and process creation and check for unchanged private state and no readiness output.
- Independent review reran `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` (13 passed), and `cargo build --locked`, then the README's sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` with the pinned v0.9.7 oracle: all 7 Python tests passed, including both same-process handoff/rollback cases. Only private fixtures and loopback were used. The code agent's sandbox could run only the 3 oracle validation tests; this independent run closes that regression gap. Extra `cargo clippy --all-targets -- -D warnings` remains blocked by the pre-existing test-module placement of `abort_owned_launch`. The next ordered milestone is exact canonical float and string compatibility.

## v0.9.7 contract review

- Declaration keys, defaults, argv substitution, and placement environment match the covered local launch contract. Finalization aligned string limits with Hemlock's Unicode code-point counts and treated numeric `gpu_layers` zero as CPU-only for unpinned launches. Rust additionally rejects symlink declarations and declaration directories, group- or world-writable declaration directories at spawn, and an explicit `WITCHGRID_SHARED_SECRET` in `env`.
- Fingerprints use the same shaping fields, recursive key order, null and empty-field rules, and 16 hex digits of SHA-256. Before the corpus compatibility work below, float spelling differed in shaping values. The Hemlock formatter emits `1e-07` where `serde_json` emits `1e-7`. Fingerprints serve listing and comparison only in this prototype.
- The `services` and `agent_settings` columns match the v0.9.7 schema. `rust_local_identity` adds boot ID and process start ticks. Healthy imported rows retain their durable service fields. Finalization made boot and watchdog recovery use persisted port and GPU placement when a stored pin names another node. New starts enforce explicit pins and reject a port or profile name with a running row. Logs for Rust launches live under the scratch data directory.
- Rust originally limited stop grace to 60 seconds. [WAN long graceful stop](#wan-long-graceful-stop) removes that ceiling. Rust waits up to two seconds after KILL and leaves a still-present group visible for an explicit retry. Hemlock v0.9.7 can shorten grace when the leader blocks or ignores TERM, waits up to 15 seconds after KILL, and retries via its watchdog. Its local liveness accepts an existing PID, and its group signaling can fall back to a numeric PID. Rust refuses unverified identities. The reviewed CP drops forwarded `grace_s`. The offline fixture calls the agent directly.
- The startup check covers the agent's own process context. Identity and signal checks at launch, legacy verification and stop still matter for each service. A previously recorded Rust leader can appear live from procfs even if a later signal is denied. In that case a stop can record intent and then return HTTP 202 with a signaling error.

## Fingerprint oracle discovery

The [four-case corpus](tests/fingerprint_corpus.json) keeps raw profile JSON, canonical UTF-8 text before and after persistence, serialized profile text and 16-digit hash expectations. These values come from compiling the v0.9.7 `agent/fingerprint.hml` with Hemlock v2.16.0 source at `c139c6c186002dbcd40616a5e24e729c6679e30c`. The [source probe](tests/fingerprint_source.hml) models `parse → stringify → parse` from `finish_spawn` and `row_profile_fp`. The packaged agent computes the `profile_fp` in `GET /services` from the stored `profile_json`. The canonical hash input bytes remain source-derived because the packaged release does not expose them directly.

| Case | Listing hash confirmed by the packaged release | Finding |
| --- | --- | --- |
| Signed zero and integral floats | `4dc54d43cac237c6` | Direct canonicalization keeps `-0.0` and `1.0` for floats. Storage spells negative float zero `-0` and integral floats as integers. Hemlock reparses these as integers, collapsing the sign of zero and the integral float distinction. Rust keeps float spellings for new rows and parses imported `-0` as float negative zero. |
| Exponents and precision | `0cda71c14ec8576f` | Hemlock's scalar output uses 15 significant digits, including `1e-07`, `1e+15` and a rounded subnormal. Its storage formatter uses up to 17 digits to round-trip floats. Rust differs in precision, exponent padding and decimal cutovers. |
| Integer boundaries | `2b7d8b8c7d95815a` | Hemlock preserves signed 64-bit integers, including integers above the exact binary64 range. Values outside signed 64-bit range become binary64. Rust retains positive integers through `u64::MAX`. |
| Unicode, escaping and nested keys | `698e1e287256062c` | Literal and escaped Unicode decode to the same bytes. Combining sequences stay distinct, slash is literal, controls are escaped, keys are recursively sorted and arrays retain order. The current Rust formatter matches this case. |

The code agent's temporary socket-free probe used `store.rs::fingerprint` and locked build artifacts for serde_json 1.0.154. It reported differences in the three numeric cases for both a simulated Rust create/reload and an import of the source probe's stored JSON. It reported a match for the string case on both paths. The probe did not exercise the Rust HTTP server or database, and the independent reviewer did not rerun it. Rust production code remained unchanged during fingerprint discovery and review.

The original code-agent sandbox run used Python 3.10.12 and Linux 7.2.10-sabre+, a scratch HOME and the v0.9.7 binary from the staging path. From `rust-agent/` it ran the following commands.

```sh
fixture=$(mktemp -d /tmp/witchgrid-fp-suite.XXXXXX)
trap 'rmdir -- "$fixture"' EXIT
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
env -i HOME="$fixture" PATH=/usr/bin:/bin LANG=C \
  /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation FingerprintCorpus \
  FixtureRegressions.test_request_uses_http_connection_and_closes_it
env -i HOME="$fixture" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py FingerprintRelease
env -i HOME="$fixture" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py
```

The original commands exited **0** (5 passed), **1** (socket denied before release startup) and **1** (5 passed, 4 socket errors), respectively. The sandbox verified the packaged binary's checksum and denied the fake CP's first socket creation, so that run captured no release fingerprints.

The subsequent independent run of the full Python suite against the checksum-pinned packaged v0.9.7 agent exited **0** with all 9 tests passing, including both Hemlock/Rust handoffs. All four listed `profile_fp` hashes and the exact SQLite `profile_json` text matched the corpus at create and after reopening the agent. The reviewer also passed all 13 Rust tests. `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (sanitized `HOME` with explicit `CARGO_HOME` and `RUSTUP_HOME`) and `cargo build --offline --locked` all exited **0**. [Independent review log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-independent.log)

To reproduce the source capture with a local compiler built from the Hemlock commit above, set `HEMLOCKC` to its absolute path and run from the Witchgrid root. The source capture and JSON comparison exited 0 and matched all four cases.

```sh
scratch=$(mktemp -d /tmp/witchgrid-fp-source.XXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
mkdir "$scratch/home"
git show v0.9.7:agent/fingerprint.hml > "$scratch/fingerprint.hml"
cp rust-agent/tests/fingerprint_source.hml "$scratch/"
corpus="$PWD/rust-agent/tests/fingerprint_corpus.json"
(cd "$scratch" && env -i HOME="$scratch/home" PATH=/usr/bin:/bin LANG=C \
  "$HEMLOCKC" fingerprint_source.hml -o fingerprint-source) &&
env -i HOME="$scratch/home" PATH=/usr/bin:/bin LANG=C FINGERPRINT_CORPUS="$corpus" \
  "$scratch/fingerprint-source" > "$scratch/replay.jsonl" &&
/usr/bin/python3 -I - "$corpus" "$scratch/replay.jsonl" <<'PY'
import json
import sys
from pathlib import Path

corpus = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
capture = [json.loads(line) for line in Path(sys.argv[2]).read_text(encoding="utf-8").split("\n") if line]
expected = [{key: value for key, value in case.items() if key != "profile_json"} for case in corpus]
assert capture == expected
PY
```

## Rust fingerprint implementation

- The Rust profile decoder preserves exact signed 64-bit integers and distinguishes raw integer `-0` from floating `-0.0` or `-0e0`. Integers outside that range become finite binary64 values where representable. Fingerprints render floats with 15 significant digits and sort object keys recursively. SQLite writes preserve input object order and use Hemlock's 15–17 digit round-trip formatting, which can turn integral floats into integers on reload. Opening an existing live row leaves its stored bytes intact.
- Rust tests check all four immutable corpus cases for raw and reloaded canonical bytes, both hashes and exact stored profile JSON. The supervisor test decodes each HTTP JSON body, launches a fake service, checks the real scratch SQLite row and reopens the supervisor with the same service PID. These are code-agent checks on Rust and Cargo 1.94.0 and Linux 7.2.10-sabre+. The independent review above predates this implementation.
- From `rust-agent/`, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (15 passed) and `cargo build --offline --locked` exited **0**. Tests used an empty environment with a temporary HOME and explicit Cargo and Rustup cache paths.
- The sanitized Python 3.10.12 command above with `OracleValidation FingerprintCorpus FixtureRegressions.test_request_uses_http_connection_and_closes_it` exited **0** (5 passed). The full `/usr/bin/python3 -I tests/hemlock_parity.py` with the same pinned packaged oracle exited **1** (5 passed, 5 errors). The fake CP's first loopback socket failed with `EPERM` in each socket-dependent case, including the new Rust HTTP create, Rust reopen, Hemlock takeover and Rust handback. Neither agent was started by the blocked cases.

Independent post-implementation review (2026-12-13): `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, sanitized `cargo test --offline` (15 passed), `cargo build --offline --locked`, and sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` with the pinned packaged oracle (10 passed) all exited 0. Log: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-compat-independent.log`. The new HTTP corpus test passed Rust create/reopen → Hemlock takeover → Rust handback with identical hashes, exact stored profile JSON and process identities. This supersedes the sandbox-only HTTP limitation above and in PARITY.md. That run covered the four-case corpus. The subsequent key-case review is recorded below.

## Duplicate and escaped NUL key characterization

The [three raw-request fixtures](tests/fingerprint_key_cases.json) pin expected HTTP statuses, exact SQLite `profile_json` bytes and `GET /services` fingerprints by creating and listing engine. The fixtures retain pre-policy Rust observations alongside current expectations. For accepted requests `FingerprintKeyRelease` checks the same row, live endpoint, leader and worker PID, group, session and start ticks across takeover and handback. Database IDs and process markers also check for a row or launch from a rejected request.

| Raw case | Packaged v0.9.7 result | Rust result before approval |
| --- | --- | --- |
| Duplicate `profile_name` in the request envelope | 201, first name used | 422 |
| Duplicate key in `profile.intent` | 201, both members stored in wire order, fingerprint repeats the first value | 201, only the last member stored and hashed |
| Plain key and a key with the same prefix followed by `\u0000` | 201, both members stored under the plain key, fingerprint repeats the first value | 201, both distinct keys stored and hashed |

The supervisor independently reproduced the source-derived expectations on 2026-12-13 against the checksum-pinned packaged v0.9.7 agent. `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, sanitized `cargo test --offline` (15 passed), `cargo build --offline --locked` and the sanitized Python suite (12 passed) all exited **0**. [Review log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-key-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-key-independent.rc)

For each accepted case, the SQLite profile bytes and leader and worker PID, process group, session and start ticks stayed the same through takeover and handback.

| Raw case | Creator | `profile_fp` at create → takeover → handback |
| --- | --- | --- |
| Duplicate key in `profile.intent` | Hemlock | `f02d5320fdc16df0` → `1f79e389128ee69c` → `f02d5320fdc16df0` |
| Duplicate key in `profile.intent` | Rust | `1f79e389128ee69c` throughout |
| Escaped NUL key collision | Hemlock | `dcfcb38cde6ee9b1` → `8608a501b988b157` → `dcfcb38cde6ee9b1` |
| Escaped NUL key collision | Rust | `923d75d6f8bab646` → `dcfcb38cde6ee9b1` → `923d75d6f8bab646` |
| Duplicate `profile_name` | Hemlock | `08761aa9ec0effa8` throughout |

Milestone 2 remained unchecked after characterization. [Approval and subsequent changes](#approved-json-admission-and-legacy-fingerprints)

In the earlier sandbox run on Python 3.10.12 and Linux 7.2.10-sabre+, the offline locked Rust build exited **0**. The full Python suite exited **1** with **5 passed and 7 errors**. Each error was `EPERM` opening the fake CP's first loopback socket, before either agent started in those cases. Append `FingerprintKeyRelease` to the Python command below to run only the two key-case tests.

```sh
cd /home/nbeerbower/Projects/Witchgrid/rust-agent
scratch=$(mktemp -d /tmp/witchgrid-key-review.XXXXXX) || exit
trap 'rmdir "$scratch"' EXIT
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
env -i HOME="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
  CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
  cargo build --offline --locked &&
env -i HOME="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py
```

## Numeric rounding and exponent cutovers

The [four raw requests](tests/fingerprint_numeric_cases.json) cover a binary64 parsing midpoint, two 15-significant-digit formatting ties with their adjacent binary64 values, and the decimal/exponent cutovers near `1e-4` and `1e15`. Each case includes both signs.

### Independent packaged v0.9.7 run

`cargo fmt --check`, `cargo clippy --offline -- -D warnings`, sanitized `cargo test --offline` (11 unit and 4 preflight tests), `cargo build --offline --locked`, and the sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` suite (14 passed) all exited **0**. The Python fixture used the checksum-pinned packaged v0.9.7 Linux x86-64 agent, the built Rust agent, disposable local services and the fake loopback CP. Both `FingerprintNumericRelease` tests passed. [Independent log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-numeric-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-numeric-independent.rc)

Each of the four requests returned HTTP 201 from `POST /services` in both creation directions. `GET /services` returned HTTP 200 at create, takeover and handback in Hemlock → Rust → Hemlock and Rust → Hemlock → Rust. In all 24 observations, the SQLite `services` table stored `profile_json` and had no `profile_fp` column. Each listing computed `profile_fp` from `profile_json`. Both directions recorded byte-identical profile JSON and the same listing hash for each case at all three phases. The stored JSON was `{"binary":"local","local_service":"fake","intent":{"values":…}}` with the exact array text below in place of `…`.

| Case | Observed listing hash in both directions and all phases | Exact stored `intent.values` array |
| --- | --- | --- |
| `binary64_midpoint` | `9891cdd64d64a062` | `[1,1,1.0000000000000002,-1,-1,-1.0000000000000002]` |
| `significant_digit_ties` | `686fffeabd27b922` | `[1.0000305175781248,1.000030517578125,1.0000305175781252,1.0000915527343748,1.000091552734375,1.0000915527343752,-1.0000305175781248,-1.000030517578125,-1.0000305175781252,-1.0000915527343748,-1.000091552734375,-1.0000915527343752]` |
| `small_exponent_cutover` | `dc882da2b7913a53` | `[9.99999999999999e-05,9.999999999999999e-05,0.0001,0.00010000000000000002,-9.99999999999999e-05,-9.999999999999999e-05,-0.0001,-0.00010000000000000002]` |
| `large_exponent_cutover` | `eab6d6c961121158` | `[999999999999999.4,999999999999999.5,999999999999999.6,999999999999999.9,1e+15,1000000000000000.1,-999999999999999.4,-999999999999999.5,-999999999999999.6,-999999999999999.9,-1e+15,-1000000000000000.1]` |

The passing fixture checks confirm the outgoing owner exited before its replacement started, the original service ID stayed running and alive, and the same direct endpoint answered with the original worker. The SQLite and listing ID sets and the launch markers stayed consistent with one launch per service. The log records the same leader and worker tuples at all three phases for each origin. Each tuple is ordered as PID, process group, session and start ticks.

| Case | Hemlock → Rust → Hemlock, leader / worker | Rust → Hemlock → Rust, leader / worker |
| --- | --- | --- |
| `binary64_midpoint` | `3702816, 3702816, 3702816, 525834773` / `3702817, 3702816, 3702816, 525834778` | `3703532, 3703532, 3703532, 525835731` / `3703541, 3703532, 3703532, 525835734` |
| `significant_digit_ties` | `3702948, 3702948, 3702948, 525834974` / `3702957, 3702948, 3702948, 525834978` | `3703586, 3703586, 3703586, 525835937` / `3703588, 3703586, 3703586, 525835941` |
| `small_exponent_cutover` | `3703094, 3703094, 3703094, 525835174` / `3703096, 3703094, 3703094, 525835178` | `3703695, 3703695, 3703695, 525836144` / `3703715, 3703695, 3703695, 525836147` |
| `large_exponent_cutover` | `3703216, 3703216, 3703216, 525835375` / `3703217, 3703216, 3703216, 525835379` | `3703730, 3703730, 3703730, 525836349` / `3703731, 3703730, 3703730, 525836353` |

### Temporary probes and earlier sandbox run

The socket-free [source probe](tests/fingerprint_source.hml) compiled against the v0.9.7 fingerprint source with Hemlock v2.16.0 at `c139c6c186002dbcd40616a5e24e729c6679e30c`. Its input used `name` and `profile_json` entries, with the profile text extracted directly from `request_json` to preserve the numeric tokens. A scratch Rust probe used `Profile`, `read_stored` and `fingerprint` from the branch with the locked dependencies. Both probes produced identical serialized bytes and identical hashes after reparsing in all four cases. The binary64 midpoint case changes from `6e0d638808c6c18a` before serialization to `9891cdd64d64a062` after reload in both probes. Values that round to exactly ±1 serialize as integer tokens, which change the canonical form on reload.

| Case | Probe hash after reload | Probe behavior |
| --- | --- | --- |
| Binary64 midpoint | `9891cdd64d64a062` | The exact midpoint rounds to ±1. The token just beyond it in magnitude rounds to the next binary64 value. |
| 15-digit formatting ties | `686fffeabd27b922` | The final retained digit rounds to even at both exact ties. Storage retains the precision needed to distinguish the adjacent values. |
| Small exponent cutover | `dc882da2b7913a53` | At 15 digits, the immediate neighbor below `1e-4` rounds to decimal `0.0001` while the farther input stays in exponent notation. |
| Large exponent cutover | `eab6d6c961121158` | At 15 digits, the tie at `999999999999999.5` rounds to `1e+15`. The adjacent value below the tie stays decimal. Storage uses additional decimal digits for some values whose canonical form uses an exponent. |

In a disposable copy of the Rust crate, the source probe replay was supplied to the existing corpus tests. Both `cargo test --offline --locked --bin witchgrid-rust-agent pinned_fingerprint_corpus` and `cargo test --offline --locked --bin witchgrid-rust-agent corpus_profiles_persist_through_supervisor_reopen` exited **0**. This verified the canonical bytes and hashes, exact Rust SQLite profile bytes and same service PID through a Rust supervisor reopen for all four numeric cases.

On Linux 7.2.10-sabre+ with Rust and Cargo 1.94.0 and Python 3.10.12, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (15 passed) and `cargo build --offline --locked` exited **0** using a scratch HOME and the sanitized Cargo environment above. The full Python command above verified the packaged oracle SHA-256 and exited **1** with **5 passed and 9 errors**. All nine errors were `EPERM` opening the fake CP's loopback socket. The targeted run with `FingerprintNumericRelease` exited **1** with two socket errors at the same step.

Both numeric scenarios stopped before agent startup in that sandbox. The independent run above supersedes the sandbox limitation and establishes HTTP, SQLite, listing hash and process handoff results for these four requests. The canonical input bytes and rounding explanations come from the probes.

## Raw JSON boundary characterization

Both creators matched the expected `POST /services` statuses for all [five raw requests](tests/json_boundary_cases.json).

| Raw case | Packaged v0.9.7 status | Rust status |
| --- | --- | --- |
| Trailing comma in the profile | 500 | 400 |
| Lone `\uD800` or `\uDC00` in an intent value | 500 for each | 422 for each |
| Top-level `1e309` | 500 | 400 |
| `[1e-400,-1e-400]` in `intent.values` | 201 | 201 |

The four rejections left no extra listing entries, SQLite service rows or workload process markers in either run. Each creator stored the exact underflow bytes `{"binary":"local","local_service":"fake","intent":{"values":[0,-0]}}` and listed hash `e3092d43f7cb37da` with a live worker. These five cases exercised creation only. Handoff was untested for this corpus.

For top-level overflow, the compiled Hemlock source converts the token to infinity and throws when the create handler reads a field from it. Rust rejects the token during decoding. The scalar keeps the request on a pre-launch path. Overflow nested in a launchable profile remains untested and was excluded because v0.9.7 spawns before serializing `profile_json`, so a serialization failure could occur after launch.

The first independent harness attempt stopped at `cargo fmt --check` because rustup could not find its default toolchain with a scratch `HOME` and without `CARGO_HOME` and `RUSTUP_HOME`. The corrected `env -i` invocation supplied both paths with a scratch `HOME` and required no config changes. [Initial harness log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-malformed-independent-env-error.log)

The corrected independent run passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline`, `cargo build --offline --locked` and the full sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` suite (16 passed) against the checksum-pinned packaged v0.9.7 Linux x86-64 agent. The Rust log counts 15 suite tests plus the temporary `json_boundary_probe`. A subsequent `cargo clean -p witchgrid-rust-agent` eliminated the stale probe artifact; rebuilding and rerunning fmt, strict Clippy, all 15 Rust tests, the locked build and all 16 packaged-oracle Python tests passed (clean-run exit 0). [Independent run](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-malformed-independent.log) · [Exit status (0)](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-malformed-independent.rc) · [Clean Rust run](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-malformed-clean.log)

A socket-free probe built with Hemlock v2.16.0 at `c139c6c186002dbcd40616a5e24e729c6679e30c` called the v0.9.7 `dispatch` and create handler for the rejected inputs. It returned 500 with `{"error":"internal"}` in all four cases. The probe checked the accepted case through parse, stringify and fingerprint after reparse. The matching Rust probe used Axum `Json<Start>::from_bytes` and checked the underflow serialization and reloaded hash. Both probes exited 0.

On Linux 7.2.10-sabre+ with Rust and Cargo 1.94.0, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (15 passed) and `cargo build --offline --locked` exited 0 with a sanitized temporary HOME and explicit `CARGO_HOME` and `RUSTUP_HOME`.

In the earlier sandbox, the sanitized Python 3.10.12 subset `OracleValidation FingerprintCorpus FixtureRegressions.test_request_uses_http_connection_and_closes_it` passed all 5 tests. `JsonBoundaryRelease` exited 1 (2 errors), and the full suite exited 1 (5 passed, 11 errors). The fixture verified the oracle checksum, then hit `EPERM` opening the fake CP socket before either agent started. The independent packaged run supersedes this limitation.

## Approved JSON admission and legacy fingerprints

Nina approved the JSON write admission policy via Juno on 2026-12-15 at 06:20 EST. Rust returns HTTP 422 for duplicate decoded object keys and NUL-containing keys in new service creation, stop and settings requests. This includes objects inside arrays and fields the handlers ignore. The existing boundary cases retain 400 for malformed syntax and the top-level `1e309`, and 422 for lone surrogates in profile values. The Rust-only case for overflow nested in a launchable profile returns 422. Finite underflow continues to be accepted.

Rust derives the listing fingerprint from the stored profile text, following the packaged release's first-value lookup and repeated sorted key output. Escaped NUL keys are interpreted at their prefixes. The regression uses Hemlock's persisted duplicate and NUL-collision forms and the pre-policy Rust text containing a literal `\u0000` escape. The actual-release tests require matching hashes, exact SQLite profile bytes, the same service ID and live endpoint, and the same leader and worker PIDs, process groups, sessions and start ticks. The pre-policy Rust case restores the characterized text into an already-running private fixture before the first listing. At this milestone the operational decoder still lacked takeover qualification for collisions in launch and adoption fields. [Subsequent verification](#legacy-operational-decoding)

The earlier sandbox run passed all four Cargo checks, including 17 Rust tests. The full packaged-oracle suite exited 1 with five passes and 12 cases blocked by `EPERM` on the fake CP's first loopback socket. The oracle checksum had already been verified, and neither agent started in the blocked cases.

### Independent key policy verification

The supervisor run exited **0**. Formatting, strict offline Clippy, all 17 Rust tests (13 unit and 4 preflight), the offline locked build and all 17 tests in the sanitized, checksum-pinned v0.9.7 Python suite passed. The Python suite verified HTTP 422 with no extra rows or launches for the covered rejections, and preserved listing hashes, exact SQLite profile bytes and process identity for the covered legacy takeover and handback cases. [Independent log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-key-policy-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-key-policy-independent.rc)

```sh
cd /home/nbeerbower/Projects/Witchgrid/rust-agent || exit
scratch=$(mktemp -d /tmp/witchgrid-key-policy-independent.XXXXXX) || exit
trap 'rmdir -- "$scratch"' EXIT
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
env -i HOME="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
  CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
  bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
env -i HOME="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py
```

At the end of that milestone, Gate 2 remained open for operational key collisions and uncovered canonical edge cases. Profile-nested overflow has Rust coverage only because v0.9.7 can spawn before serialization.

## Legacy operational key collisions

In the characterization milestone, the supervisor independently passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (13 unit and 4 preflight tests), `cargo build --offline --locked` and the full checksum-pinned v0.9.7 Python oracle suite (20 tests in 82.943 seconds). The three `LegacyOperationalKeyRelease` tests confirmed two operational mismatches and one healthy live adoption. This was a test-only milestone that ended at Rust takeover. [Independent log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-adoption-keys-independent.log) · [Exit status (0)](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-adoption-keys-independent.rc)

| Raw profile case | Observed packaged v0.9.7 behavior | Observed Rust behavior before the fix | Qualification |
|---|---|---|---|
| `binary: local` followed by `b\u0069nary: unsupported-fixture` | Starts and relists the local service using the first decoded `binary`. Stores both entries under `binary`. | Last decoded `binary` fails the stored local-engine check. Listing omits the live row, stop returns 400, and no Rust identity is recorded. | Operational mismatch. The test requires the same live endpoint, row and process group with zero respawns. |
| `local_service\u0000tail: fake` followed by `local_service: undeclared` | Starts `local:fake`, serializes both entries under `local_service`, and relists the live service when the original escaped text is seeded offline. | Exact `local_service` lookup in the seeded row yields `undeclared`, which conflicts with stored `model_path=local:fake`. Listing omits the live row, stop returns 400, and no Rust identity is recorded. | Operational mismatch. The test checks the release serialization and exact byte preservation after the one offline seed. |
| Same-node `pin` with a different port followed by another-node `p\u0069n` | The healthy service stays at the request port. Both `pin` members are stored. | The healthy service is adopted at the same port and keeps the same hash. | Healthy live placement verified. The later crash differential confirmed that Hemlock applies the first pin's same-node port and Rust uses stored placement. [Crash recovery](#legacy-collision-crash-recovery) |

The listing fingerprint was `08761aa9ec0effa8` wherever the service was visible. The fingerprint excludes `pin`. In both refusal cases, `GET /services` returned HTTP 200 with an empty list, and `POST /services/stop` returned HTTP 400 with `unsupported stored engine or profile`. All three cases preserved the durable row, byte-for-byte SQLite `profile_json` read as a BLOB, the service ID, the endpoint and the leader and worker PIDs, groups, sessions and start ticks. The escaped-NUL case made one offline seed and checked exact byte preservation thereafter. Process markers confirmed zero respawns across boot and periodic reconciliation with auto-restart enabled, including after each stop refusal. The fake CP handles registration only.

In the earlier sandbox on Linux `7.2.10-sabre+` with Python 3.10.12, the oracle copy passed checksum verification before the fake CP's first loopback socket failed with `EPERM`. Neither agent started in the blocked cases. The focused Python run exited 1 with 5 passes and 3 socket errors. The full Python run exited 1 with 5 passes and 15 socket errors. With Rust and Cargo 1.94.0, formatting, strict offline Clippy, offline Rust tests (17 passed) and the offline locked build exited 0.

Planner behavior when a live row is omitted from inventory remains unverified. The following commands record the earlier sandbox run.

```sh
(
  set -e
  cd /home/nbeerbower/Projects/Witchgrid/rust-agent
  scratch=$(mktemp -d /tmp/witchgrid-operational-keys.XXXXXX)
  trap 'rmdir -- "$scratch"' EXIT
  oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
  env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
    CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
    bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
  env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C \
    CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup WITCHGRID_HEMLOCK_ORACLE="$oracle" \
    /usr/bin/python3 -I tests/hemlock_parity.py
)
```

## Legacy operational decoding

Rust now resolves `binary` and `local_service` in stored profiles using the first matching decoded key after NUL truncation. This enables healthy listing, adoption, handback and stop for the two collision cases. The row must be non-shared and its model path must match the decoded local service. Adoption and signaling require process identity verification. Fingerprinting still uses the stored profile text, and HTTP write admission still rejects duplicate decoded keys and keys containing NUL.

The two `LegacyOperationalKeyRelease` parity regressions now require Hemlock creation and reopen, Rust takeover, Hemlock handback and Rust readoption of the original leader and worker. They compare exact SQLite profile bytes, listing hash `08761aa9ec0effa8`, service ID, endpoint, durable fields and process identities. The Rust stop assertions require a graceful report, exit of both processes, a closed endpoint, a surviving unrelated loopback service and durable stop intent. Process markers check for zero extra launches through the owner swaps and after stop with auto-restart on. Both original raw requests must still return HTTP 422 on a Rust create. The duplicate `pin` test still covers healthy takeover only.

On Linux `7.2.10-sabre+` with Rust and Cargo `1.94.0`, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (15 unit and 4 preflight tests) and `cargo build --offline --locked` exited 0. The socket-free Rust tests pass for both stored forms with a Rust-recorded identity, including listing after reopen, matching hash and raw profile text, and graceful leader and worker exit. The collision rows with stale timestamps or a missing TCP listener are listed as unverified and refuse stop with HTTP 409 at the supervisor boundary. They keep their running state and acquire no Rust identity.

The earlier sandbox run of the full Python 3.10.12 suite verified the packaged binary checksum on private copies, then exited 1 with 5 passes and 15 cases blocked by `EPERM` on the fake CP's first loopback socket before agent startup.

The supervisor reviewed the implementation diff and independently passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (15 unit and 4 preflight tests), `cargo build --offline --locked` and the sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` suite against the checksum-pinned packaged v0.9.7 agent (20 tests in 92.099 seconds, exit 0). This supersedes the sandbox result and verifies the healthy handback and stop assertions for both collision cases. That run covered healthy duplicate `pin` takeover. The later review verified crash recovery behavior. [Independent log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-legacy-decode-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-legacy-decode-independent.rc) · [Crash recovery](#legacy-collision-crash-recovery)

At this point the newly recognized `binary` and `local_service` collision rows were still ineligible for automatic recovery. [Recovery implementation](#legacy-operational-recovery-parity)

## Legacy collision crash recovery

The original [LegacyRecoveryRelease](tests/hemlock_parity.py) characterization added four tests with 16 subcases. Each starts a fake local service with packaged v0.9.7 in disposable state. Boot cases kill the workload leader and worker with the agent offline, then start the engine under test. The release heartbeat is delayed to isolate boot reconciliation. Live cases confirm healthy adoption and crash the same workload with the tested owner still running. The NUL case restores the prior writer's literal `\u0000` escape while the private DB has no owner.

The independent review passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (15 unit and 4 preflight tests), and `cargo build --offline --locked`. The full sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` suite against the checksum-pinned packaged v0.9.7 agent passed all 24 tests in 169.758 seconds with exit 0. The run supersedes the earlier sandbox `EPERM` and confirmed all 16 boot and live-watchdog subcases. [Independent log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-recovery-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-recovery-independent.rc)

| Case in both boot and live watchdog | Observed packaged v0.9.7 behavior | Observed Rust behavior |
| --- | --- | --- |
| Duplicate `binary`, auto-restart on | One replacement at the stored port with GPU list `[1]`. New running row, restart count 1, both binary keys stored and the old row pruned. | Zero replacements. Original bytes and placement retained in a running row with restart count 0 and `alive: false`. |
| Escaped-NUL `local_service`, auto-restart on | Same replacement and pruning behavior. The replacement stores the two keys as plain `local_service`. | Zero replacements. Original escaped bytes and placement retained in a running row with restart count 0 and `alive: false`. |
| Duplicate `pin`, auto-restart on | One replacement follows the first, same-node pin to its port with GPU list `[4,2]`. Both pins stay in the replacement bytes and the old row is pruned. | One replacement keeps the old port and GPU list `[1]` because the last pin names another node. The replacement stores only that pin. The old row remains dead with both pins intact. |
| Duplicate `binary`, auto-restart off | Zero replacements. Original row retained as dead, with unchanged bytes and placement, and omitted from listing. | Zero replacements. Original row still running with `alive: false`, unchanged bytes and placement. |

The fixture checks exact SQLite profile bytes, service IDs, restart counts, listing state and fingerprint, live endpoints and CUDA visibility strings, leader and worker PID/group/session/start ticks, and cumulative launch markers. Rust identity records distinguish live adoption, a boot with a dead legacy PID, and a replacement. GPU indices only exercise the fake service's environment.

In the earlier sandbox on Linux 7.2.10-sabre+ with Rust and Cargo 1.94.0, formatting, strict offline Clippy, offline Rust tests (15 unit and 4 preflight), and the offline locked build exited 0. With Python 3.10.12, the socket-free subset passed all five tests. The focused release run exited 1 with 16 socket errors. The full 24-test suite exited 1 with five passes and 31 socket errors, including subcases. Every socket error was `EPERM` opening the fake CP's first socket, after the packaged checksum check and before either agent started.

Independent replay on a loopback-capable host uses a scratch HOME and the same checked release path.

~~~sh
(
  set -e
  cd /home/nbeerbower/Projects/Witchgrid/rust-agent
  scratch=$(mktemp -d /tmp/witchgrid-recovery.XXXXXX)
  trap 'rmdir -- "$scratch"' EXIT
  oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
  env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
    CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
    bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
  env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
    /usr/bin/python3 -I tests/hemlock_parity.py LegacyRecoveryRelease
  env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
    /usr/bin/python3 -I tests/hemlock_parity.py
)
~~~

## Legacy operational recovery parity

Boot and watchdog reconciliation now use the same first-value operational decode as listing and adoption. Recovery proceeds when the old group is verified gone, including after the existing pidfd-based cleanup of a known lingering group. With auto-restart enabled, the replacement uses the stored port and GPU list for the two fixtures, increments the restart count to 1, and stores both operational keys in order with their original values. The duplicate `binary` stays duplicated. The escaped `local_service\u0000tail` is written as `local_service`, producing two plain keys. The previous row is pruned in the transaction that publishes the replacement and its identity. With auto-restart disabled, the old row becomes dead and drops out of listing with its original bytes and placement intact and zero new launches.

The updated `LegacyRecoveryRelease` requires the same replacement and retirement outcomes from both engines for the two operational cases. It checks exact SQLite bytes and row state, restart count, listing fingerprint, endpoint and CUDA visibility, process identities, and launch markers. It now also covers escaped-NUL retirement with auto-restart disabled at boot and on the watchdog. The duplicate `pin` recovery test retains its characterized differences in placement, bytes and history. Existing healthy handoff, stop, and HTTP 422 write admission assertions still apply.

On Linux `7.2.10-sabre+` with Rust and Cargo `1.94.0`, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (16 unit and 4 preflight tests), and `cargo build --offline --locked` exited 0 using the scratch environment above. The socket-free Rust recovery test covers both stored profiles, both reconciliation phases and both auto-restart settings. The stale identity test checks that reconciliation preserves unverified profiles, PIDs, states and restart counts under both settings.

With Python `3.10.12`, the focused command `/usr/bin/python3 -I tests/hemlock_parity.py LegacyRecoveryRelease` exited 1 with 20 blocked subcases across five tests. The full command `/usr/bin/python3 -I tests/hemlock_parity.py` exited 1 with five passes and 35 socket errors across 25 tests, counting subcases. Every socket error was `EPERM` creating the fake CP's first loopback socket after the private packaged v0.9.7 copy passed checksum verification. Neither agent started in those cases.

Independent supervisor review passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (16 unit + 4 preflight), `cargo build --offline --locked`, and the full sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` against checksum-pinned packaged v0.9.7 (25 tests in 193.040 seconds, exit 0). This supersedes sandbox EPERM and verifies both operational collision cases at boot and watchdog with auto-restart on/off, while retaining the duplicate-pin divergence assertions. Commands use the scratch environment above. Evidence: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-recovery-fix-independent.log` and `.rc`. All seven changed files independently reviewed. Starting-tip trial merge into fetched main bf54c6156 was clean; merged-tree execution remains unverified.

At that milestone, duplicate-pin placement, serialization, and replacement history were the next Gate 2 slice.

## Legacy duplicate-pin recovery

Boot and watchdog use the first decoded top-level `pin`. Its port and ordered GPU list override persisted placement when that pin names this node. A successful replacement preserves both pin entries in their original order and prunes the superseded row and identity in the transaction that publishes the replacement and its identity. Recovery still requires the old group to be verified gone. Healthy rows keep their existing placement and bytes, and new duplicate-key writes still return HTTP 422.

The updated `LegacyRecoveryRelease` requires the same exact replacement profile bytes, pruned history, restart count, listing fingerprint, endpoint, CUDA visibility and launch count from both engines. It still verifies both workload process identities, Rust identity rows, and closed unused endpoints. The new auto-restart-off case checks that the old row is retired with its original bytes and placement and zero new launches. The socket-free Rust regression covers boot and watchdog with auto-restart on and off, including a live pass before the crash. The stale-identity regression now includes a duplicate-pin row and confirms that it stays unresolved without a replacement.

On Linux `7.2.10-sabre+` with Rust and Cargo `1.94.0`, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline`, and `cargo build --offline --locked` all exited 0 in the documented scratch environment. The Rust tests passed 17 unit tests in 26.67 seconds and four preflight tests in 0.02 seconds, with zero failures or ignored tests.

With Python `3.10.12` and the checksum-pinned v0.9.7 agent, `/usr/bin/python3 -I tests/hemlock_parity.py LegacyRecoveryRelease` exited 1 (`Ran 6 tests in 0.273s`, `FAILED (errors=24)`). `/usr/bin/python3 -I tests/hemlock_parity.py` exited 1 (`Ran 26 tests in 0.419s`, `FAILED (errors=39)`, five socket-free tests passed). All errors were `PermissionError: [Errno 1] Operation not permitted` at the fake CP's first loopback socket, after checksum verification and before either agent started. The socket cases are blocked in this sandbox.

Independent review supersedes the sandbox result: `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (17 unit + 4 preflight), `cargo build --offline --locked`, and the sanitized full packaged v0.9.7 Python suite (26 tests, 198.395 seconds) passed, exit 0. Evidence: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-pin-fix-independent2.log` and `.rc`. The full suite includes all six LegacyRecoveryRelease tests. An initial detached verification failed process preflight because its process-group leader had exited; no Python cases ran. Rerunning under `setsid bash` supplied the documented live group leader, without changing source or assertions. All six changed files independently reviewed. Starting-tip trial merge into fetched main bf54c6156 was clean; merged-tree execution remains unverified.

The pending packaged-run statements in PARITY.md are superseded by this evidence. Gate 2 stays open. Next bounded characterization: legacy nested duplicate pin fields (`node_id`, `port`, `gpus`) and escaped-NUL pin keys, testing healthy handoff and verified-gone recovery against packaged v0.9.7 before implementation. These forms are not qualified by the top-level duplicate-pin tests. Broader canonical compatibility and general age-based or cross-row history pruning remain open.

## Nested pin fields and escaped NUL keys

The test-only milestone adds one [packaged differential test](tests/hemlock_parity.py) with four shapes and separate boot fixtures for both engines. Each starts with packaged v0.9.7, an explicit request port and `[1]`, and distinct candidate pin ports. For escaped-NUL cases the fixture first checks the release's normalized create bytes, then restores the original literal escape in the private DB with the owner reaped. The Rust boot fixtures also exercise healthy Hemlock reopen → Rust takeover → Hemlock handback. Each hop asserts one unchanged durable row and its exact profile BLOB, listing fingerprint `08761aa9ec0effa8`, ordered placement and endpoint, leader and worker PIDs, groups, sessions and start ticks, the expected Rust identity records, and zero extra launches.

For boot, the test uses pidfds to kill the verified leader and worker with the agent offline, waits for the original group and endpoints to disappear, and delays the Hemlock heartbeat to isolate startup. The test requires exactly one replacement with a new service ID and process identities, restart count 1, fingerprint `08761aa9ec0effa8`, the expected bind, argv and CUDA visibility in the fake process, and the exact SQLite profile BLOB, row history and identity table contents. The new cases run with auto-restart enabled. Watchdog reconciliation for these shapes remains unverified.

The table gives the boot assertions supported by the socket-free probes and source review. `request`, `first` and `second` denote distinct loopback ports allocated per fixture. History follows the source paths below and awaits packaged execution.

| Legacy shape | Packaged Hemlock expectation | Current Rust expectation |
| --- | --- | --- |
| Duplicate nested `node_id`, this node first and another node second | First port and `[4,2]`. Both node keys stored. Predecessor pruned. | Request port and `[1]`. Only the other node key stored. Predecessor retained dead with original bytes. |
| Duplicate nested `port` and `gpus` under this node | First port and `[4,2]`. Both sets of members stored. Predecessor pruned. | Second port and `[7]`. Only the last values stored. Predecessor retained dead with original bytes. |
| Top-level `pin\u0000tail` before plain `pin` | First port and `[4,2]`. Two plain `pin` members stored in order. Predecessor pruned. | First port and `[4,2]`. Two plain `pin` members stored in order. Predecessor pruned. |
| Nested `port\u0000tail` and `gpus\u0000tail` before their plain counterparts | First port and `[4,2]`. Both sets stored under plain keys. Predecessor pruned. | Second port and `[7]`. Escaped and plain members both preserved. Predecessor retained dead with original bytes. |

At Hemlock `v2.16.0` (`c139c6c186002dbcd40616a5e24e729c6679e30c`), `runtime/src/builtins_serialization.c::json_parse_object` appends members in order and copies keys as C strings. Its object serializer walks those members. `runtime/src/builtins_object.c::object_lookup_field` returns the first matching parsed member. Witchgrid `v0.9.7:agent/services.hml::reconcile_services_locked` skips healthy services and applies same-node pin overrides to dead ones. `spawn_local_service` writes the serialized profile and `prune_service_history` removes a superseded dead row. `agent/fingerprint.hml::profile_fingerprint` excludes `pin`. At Rust `44d719704`, `src/profile.rs::read_stored_operational` selects the first top-level pin by truncated key, then `parse_value` uses ordinary last-value insertion inside it. `recovery_profile` and `store_object` preserve special top-level members and signal predecessor pruning for their collisions. Their nested path keeps the last exact duplicate and preserves distinct escaped keys. `src/supervisor.rs::reconcile` applies pin overrides for a same-node match, and `spawn` publishes the replacement and retires the prior identity in the same transaction.

Two temporary socket-free probes exited 0 for all four profiles emitted by `pin_field_profiles` with ports 19097 and 19098 and request port 19096. Hemlockc 2.16.0 compiled the tagged `fingerprint.hml` beside a probe checking `stringify(parse(wire))`, `stringify(parse(source))`, `profile.pin` access and `profile_fingerprint`. A Rust probe compiled the checkout's `src/profile.rs` against the existing locked build artifacts and checked `read_stored_operational`, the selected placement, `recovery_profile` bytes and prune flag, and the input and output fingerprints. Both matched the table's byte and placement expectations. SQLite, HTTP, launch and history assertions still require the packaged run.

On Linux `7.2.10-sabre+` with Python `3.10.12`, the focused packaged invocation below exited 1 with eight `PermissionError: [Errno 1] Operation not permitted` subcase errors at the fake CP socket. The full suite exited 1 with 27 tests, five passes and 47 socket errors counting subcases. Each affected fixture reached the pinned oracle checksum check before socket creation. Neither agent started in those fixtures. The socket-free subset below passed all five tests. `git diff --check` passed.

Run from the repository root on a loopback-capable host. For detached execution, keep a live process-group leader as in the earlier independent run.

```sh
cd /home/nbeerbower/Projects/Witchgrid/rust-agent
scratch=$(mktemp -d /tmp/witchgrid-pin-fields.XXXXXX)
trap 'rmdir -- "$scratch"' EXIT
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py LegacyRecoveryRelease.test_pin_fields_healthy_rollback_and_boot_recovery
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation FingerprintCorpus \
  FixtureRegressions.test_request_uses_http_connection_and_closes_it
```

Independent verification supersedes the sandbox runtime result: `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (17 unit + 4 preflight), `cargo build --offline --locked`, and the sanitized full packaged v0.9.7 suite passed (27 Python tests, 241.031 seconds, exit 0). Evidence: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-nested-pin-independent.log` and `.rc`. The verifier ran under `nohup setsid bash` with a live process-group leader. All eight new subcases passed their differential assertions, confirming the three nested recovery mismatches and the top-level escaped-NUL agreement in the table; healthy rollback preserved the exact row and process identities. Production Rust is unchanged. All three changed files independently reviewed; starting-tip trial merge against fetched main bf54c6156 was clean, but merged-tree execution remains unverified. Pending independent-execution statements above and in PARITY.md are superseded by this paragraph.

Gate 2 stays open. The next bounded slice is recovery parity for nested pin decoding, serialization and predecessor retirement, preserving healthy rollback and the existing HTTP write policy. Extend these assertions to require equality only after fixing the implementation; qualify watchdog and auto-restart-off behavior for the same shapes.

## Nested legacy pin recovery parity

Stored pin decoding now uses the first value for each NUL-truncated key. On verified-gone recovery, the same-node pin supplies its first port and ordered GPUs. Replacement serialization preserves each pin member and its value in storage order, with escaped-NUL key suffixes removed. The existing replacement transaction deletes the superseded row and its identity when it publishes the replacement. Healthy adoption preserves the original row and auto-restart off marks the original row dead without rewriting profile bytes or placement. New HTTP writes continue to reject duplicate and NUL-containing keys.

The packaged fixture requires the same expected outcomes from both engines across all four characterized shapes, boot and watchdog, and both auto-restart settings (32 subcases). The Rust boot fixtures retain the healthy Hemlock → Rust → Hemlock handback assertions. The matrix checks stored bytes, listing fingerprint, placement and worker environment, service and process identities, row history and launch counts. The socket-free Rust supervisor test covers the four shapes in 16 boot/watchdog and auto-restart subcases using the normal supervisor and private SQLite state.

Run from `rust-agent/` with scratch HOME and data. The fixture copies the v0.9.7 binary into each private fixture and verifies SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`.

```sh
scratch=$(mktemp -d /tmp/witchgrid-nested-pin-cargo.XXXXXX)
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
  CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
  bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
rmdir -- "$scratch"

scratch=$(mktemp -d /tmp/witchgrid-nested-pin-oracle.XXXXXX)
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py \
  LegacyRecoveryRelease.test_pin_fields_boot_and_watchdog_with_auto_restart_disabled \
  LegacyRecoveryRelease.test_pin_fields_healthy_rollback_boot_and_watchdog_recovery
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation FingerprintCorpus \
  FixtureRegressions.test_request_uses_http_connection_and_closes_it
rmdir -- "$scratch"
```

On Linux 7.2.10-sabre+ with Rust and Cargo 1.94.0, formatting, strict offline Clippy, offline tests (18 unit and 4 preflight), and the offline locked build all exited 0. The new socket-free supervisor cases passed in the full Rust run. `git diff --check` exited 0.

With Python 3.10.12, the focused suite exited 1 (8 tests, 56 subcase errors), and the full suite exited 1 (28 tests, 71 errors including subcases). Each error was `EPERM` on the fake CP's first loopback socket after checking the packaged oracle checksum and before either agent started. The socket-free subset exited 0 with all five tests passing.

The independent review passed all four Cargo checks (18 unit and 4 preflight tests). The full sanitized packaged v0.9.7 run completed 28 tests in 352.714 seconds with four failures. All four used Rust boot with auto-restart disabled. The fixture expected an empty identity table after the healthy handoff had already inserted the predecessor identity. Those failures interrupted the final history and launch checks in the affected subcases. [Independent log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-nested-pin-fix-independent.log)

Rust's healthy adoption records the verified service ID, boot ID, PID and process start ticks via `Supervisor::observe` and `Store::save_identity`. With auto-restart off, `Supervisor::reconcile` calls `Store::mark`, which updates only `services.state`. The successful replacement path in `Supervisor::spawn` deletes the predecessor identity in the transaction that publishes the new row and identity. The nested pin fixture now captures the complete identity set after handoff and immediately before the crash. It checks the captured tuple against the live predecessor for Rust paths and checks for an empty set for Hemlock-only paths. With auto-restart off it requires that exact set after reconciliation. With auto-restart enabled it still requires the exact new Rust identity as the sole entry. [Adoption](src/supervisor.rs#L281) · [Identity insert](src/store.rs#L178) · [Disabled reconciliation](src/supervisor.rs#L610) · [State update](src/store.rs#L193) · [Replacement transaction](src/supervisor.rs#L472)

After the fixture correction, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (18 unit and 4 preflight), `cargo build --offline --locked` and `git diff --check` exited 0. The targeted sanitized packaged run above verified the pinned binary and exited 1 with 32 subcase errors across the two tests. The sandbox returned `EPERM` on the fake control plane's first loopback socket in every subcase, before agent startup. Independent rerun supersedes that sandbox limitation: `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (18 unit + 4 preflight), `cargo build --offline --locked`, and the full sanitized packaged v0.9.7 suite passed (28 tests, 354.207 seconds, exit 0). Evidence: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-nested-pin-retirement-independent.log` and `.rc`. All 32 nested-pin recovery subcases reached their strict final launch/history assertions; healthy handoff checks also passed. The full five-file diff was independently reviewed; no dependencies or unsafe code added. Starting-tip trial merge against fetched main bf54c6156 was clean. Gate 2, broader canonical compatibility, general history pruning and merged-tree execution remain open.

## Profile-nested numeric extremes

The [five-request corpus](tests/fingerprint_numeric_extremes.json) keeps raw number tokens inside a launchable local profile's `intent.values`. It adds the binary64 half-minimum-subnormal boundary, integer versus floating signed-zero spellings, both maximum finite values and both overflow signs. The earlier corpus covers underflow far below that boundary and the top-level overflow path. The previous packaged Rust-only positive nested-overflow check moves into the two-engine overflow test.

| Case | Source-backed stored `intent.values` for both creators | Persisted listing fingerprint expected from both owners |
| --- | --- | --- |
| `subnormal_rounding` | `[0,-0,4.94065645841247e-324,-4.94065645841247e-324]` | `1bd249d28e1b1cc3` |
| `signed_zero_forms` | `[0,0,0,-0,0,-0]` | `cffed72e9ac2a064` |
| `max_finite` | `[1.7976931348623157e+308,-1.7976931348623157e+308]` | `0f246f15ca2d15dd` |

The accepted cases expect HTTP 201 and exact SQLite profile bytes. Both handoff directions require HTTP 200 listings with the same service ID, profile name, port, fingerprint, live endpoint, leader and worker PIDs, group, session and start ticks at create, takeover and handback. The test also counts the original process markers at every phase. Floating negative zero is serialized as `-0`, which reparses as integer zero for the listing hash. The signed-zero case also shows that an incoming integer `-0` already serializes as `0`.

Hemlock's v2.16.0 scanner uses `strtoll` for integer tokens and `strtod` for exponent and fractional tokens (`src/shared/json_number.h:64–89` at `c139c6c186002dbcd40616a5e24e729c6679e30c`). Its compiled runtime tries 15 through 17 significant digits for storage and rejects non-finite values (`runtime/src/builtins_serialization.c:172–227,482–496`). `stdlib/json.hml:23–59` adds the `JSON stringify error: ` prefix for object serialization. Witchgrid v0.9.7 at `bf54c615694463ba42e10b794ae2649388003ecb` launches the local group before `finish_spawn` attempts to serialize and insert the profile (`agent/services.hml:900–946,982–1033`). The create handler catches this failure and selects 400 (`agent/services.hml:2184–2248`). Listings fingerprint the stored profile after parsing (`agent/services.hml:1138–1142,1274–1326` and `agent/fingerprint.hml:24–42,64–77`). Rust's typed `WriteJson` extraction calls `Profile` deserialization before `Supervisor::start`. The profile parser rejects non-finite values and uses matching finite storage formatting for these inputs. [Extractor](src/main.rs#L33) · [Profile deserializer](src/profile.rs#L13) · [Scalar decoder](src/profile.rs#L116) · [Storage formatting](src/profile.rs#L303) · [Fingerprint](src/profile.rs#L429)

Both overflow signs have the same differential expectations. Hemlock returns 400 with exact body `{"error":"JSON stringify error: serialize() cannot represent NaN or Infinity in JSON"}` after starting the fake workload, with an empty listing and no SQLite service row. The packaged test requires exactly two live group members with matching marker identities and a responding loopback worker. Rust returns 422 with its exact Axum decoded-profile error, including columns 125 and 126 respectively, with an empty listing and no service rows, identity rows or process markers. The fixture gives each overflow attempt fresh state and uses process-identity-checked teardown for an untracked fake workload. The approved JSON write admission policy is unchanged.

### Verification

The socket-free [fingerprint probe](tests/fingerprint_source.hml), compiled from the revisions above, reproduced the exact storage and persisted hashes in the table. A separate compiled v0.9.7 source probe invoked `http_server.hml::dispatch` and `services.hml::make_handlers` with a private SQLite file and a bounded, socket-free fake executable. Both overflow signs produced the exact 400 body, an empty SQL result, an empty list and a live fake process at return. A scratch Rust test invoked `WriteJson<Start>::from_request` and checked the stored bytes and reloaded hashes through `Profile` and `fingerprint`. It reproduced all three accepted expectations and both exact 422 bodies. The direct source probe used a single fake process. The leader and worker assertions, live HTTP responses and healthy handoffs against the packaged agents still require loopback.

Run from `rust-agent/`.

```sh
scratch=$(mktemp -d /tmp/witchgrid-numeric-extremes-cargo.XXXXXX)
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
  CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
  bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
rmdir -- "$scratch"

scratch=$(mktemp -d /tmp/witchgrid-numeric-extremes-oracle.XXXXXX)
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$oracle"
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py FingerprintNumericExtremesRelease
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation FingerprintCorpus \
  FixtureRegressions.test_request_uses_http_connection_and_closes_it
rmdir -- "$scratch"
git diff --check
```

Formatting, strict offline Clippy, offline tests (18 unit and 4 preflight), the offline locked build and `git diff --check` exited 0. The socket-free Python subset passed all five tests. The packaged binary matched SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`. The focused packaged run exited 1 with six `EPERM` errors across three tests. Each fixture verified the package checksum and then failed opening the fake CP's first loopback socket before either agent started. The full packaged suite for this slice remains unrun.

Independent coordinator verification supersedes the sandbox limitation: `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (18 unit + 4 preflight), `cargo build --offline --locked`, and the full sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` packaged v0.9.7 run passed (31 tests, 376.846 seconds, exit 0). Evidence: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-numeric-extremes-independent.log` and `.rc`. Both-direction accepted-case handoffs and exact overflow error/launch assertions passed. Reviewed tests/docs only; production behavior unchanged. Starting-tip trial merge against fetched main bf54c6156 was clean; merged-tree execution remains unverified. Gate 2 remains open. Next bounded slice: inventory existing string-value coverage, then characterize a small missing control-escape/Unicode value corpus against the packaged oracle, including exact storage/fingerprints and healthy handoffs; do not change write policy or generalize beyond tested inputs.

## Profile string values

The [three-request corpus](tests/fingerprint_string_values.json) places strings in a local profile's `intent.values`. The earlier corpus already covers common escapes, composed and combining text, U+2028/U+2029, an emoji and a NUL in `extra_flags`. The new NUL case puts text on both sides of the NUL and adds hexadecimal spellings for short escapes and lowercase storage of other control escapes. The raw JSON boundary corpus already exercises lone surrogates.

| Case | Source-backed create behavior and stored `intent.values` | Fingerprint from stored bytes |
| --- | --- | --- |
| `escaped_controls` | Both 201. Exact array `["pre\u0000post","\b\t\n\f\r","\u000b\u001b\u001e"]`. | `52a8edd0139f0b3f` |
| `unicode_scalars` | Both 201. Stored as literal UTF-8 for U+007F, U+0080, U+07FF, U+0800, U+D7FF, U+E000, U+FFFF, U+10000 and U+10FFFF, in that order. The last two enter as the minimum and maximum surrogate pairs. U+FFFF and U+10FFFF are noncharacters. The corpus pins the complete UTF-8 profile text. | `28ffa568dcce4cec` |
| `raw_control` | Hemlock 201 and storage `["before\u001fafter"]` from a literal U+001F wire byte. Rust 400 in request extraction before launch, with exact body `Failed to parse the request body as JSON: control character (\u0000-\u001F) found while parsing a string at line 1 column 108`. | `b276611decdc1348` from Hemlock's stored text in both engines |

Hemlock v2.16.0 at `c139c6c186002dbcd40616a5e24e729c6679e30c` scans string bytes to the closing quote and copies an unescaped nonzero control byte. Its escape decoder combines surrogate pairs, emits UTF-8 and passes the decoded byte length to the string constructor. Its serializer uses that length, including for NUL inside a value, and emits short escapes or lowercase hexadecimal escapes for C0 controls. Witchgrid v0.9.7 reads the raw body, parses it in the create handler, stringifies the profile for SQLite and parses the stored profile to compute the listing hash. Rust's `WriteJson` first uses serde_json's `RawValue` scanner, which rejects the unescaped control byte before typed decoding. [Hemlock decoder and serializer](https://github.com/hemlang/hemlock/blob/c139c6c186002dbcd40616a5e24e729c6679e30c/runtime/src/builtins_serialization.c) · [HTTP body](../agent/http_server.hml#L67) · [Create handler](../agent/services.hml#L2184) · [Profile storage](../agent/services.hml#L933) · [Fingerprint](../agent/fingerprint.hml) · [Rust extraction](src/main.rs#L33)

The packaged fixture asserts exact SQLite bytes and listing fingerprints after create, takeover and handback. Both creation directions cover the two accepted requests. The Hemlock creation direction also covers takeover and handback for the row created from the literal control byte. The same direct endpoint, service ID, leader and worker PIDs, group, session, start ticks and launch-marker count must survive each handoff. For the Rust rejection, the exact response body and exact sets of listed and stored services and the marker count cover the expectation that the rejected request creates no row or workload. These assertions characterize the existing JSON write policy.

### Verification

The socket-free [fingerprint probe](tests/fingerprint_source.hml) reproduced all three Hemlock storage strings and fingerprints. A compiled source probe called v0.9.7 `http_server.hml::dispatch` and `services.hml::make_handlers` using a private SQLite DB and a bounded fake process with no listener. All three creates returned 201 and their 200 listings and SQLite bytes matched the corpus. A scratch Rust test called `WriteJson<Start>::from_request`, compared both successful storage strings and the exact 400 response, and verified all three Rust fingerprints from Hemlock's stored text. These checks used compiled source and the Rust extractor. Packaged HTTP behavior and process handoffs for this slice still require runtime verification.

Run from `rust-agent/`.

```sh
scratch=$(mktemp -d /tmp/witchgrid-string-cargo.XXXXXX)
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
  CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
  bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
rmdir -- "$scratch"

scratch=$(mktemp -d /tmp/witchgrid-string-oracle.XXXXXX)
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$oracle"
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py FingerprintStringValuesRelease
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation FingerprintCorpus \
  FixtureRegressions.test_request_uses_http_connection_and_closes_it
rmdir -- "$scratch"
git diff --check
```

On Linux 7.2.10-sabre+ with Rust and Cargo 1.94.0, all four Cargo checks and `git diff --check` exited 0. The Rust tests passed 18 unit and 4 preflight cases. Python 3.10.12 passed all five socket-free tests. The package matched SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`. Both focused cases verified the copied package and failed opening the fake CP's first loopback socket with `EPERM` (exit 1, two errors before either agent started). The full packaged run for this slice remains unrun.

Gate 2 remains open. The smallest next check is an independent run of `FingerprintStringValuesRelease` against the pinned package on a loopback-capable runner. The latest coordinator `git_pr_state` reported a clean trial merge against fetched main `bf54c6156`. Merged-tree execution remains unverified.

Independent coordinator verification supersedes the sandbox limitation: `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (18 unit + 4 preflight), `cargo build --offline --locked`, and the full sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` against checksum-pinned packaged v0.9.7 passed (33 tests, 388.898 seconds, exit 0). Durable command, output and status: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-string-values-independent.sh`, `.log`, `.rc`. Exact UTF-8 storage/fingerprints and both-direction accepted-request healthy handoffs passed; Hemlock's literal U+001F request succeeds and its escaped stored row survives Rust takeover/handback, while Rust rejects the raw request with the pinned 400 body and no additional workload or service row. Reviewed four-file tests/docs increment; no production policy change. Starting-tip trial merge against fetched main bf54c6156 was clean; merged execution unverified. Next bounded milestone is a source-to-corpus Gate 2 closure audit, documenting concrete remaining canonical paths or required approved deviations; do not claim universal compatibility or open a replacement PR.

## Profile projection and keys listing

The [four-fixture corpus](tests/fingerprint_projection.json) starts from `7dceb0c` on `oxana/rust-agent-prototype`. The first three pin exact projected UTF-8, direct and reloaded hashes, and complete, ordered `profile_json` text.

| Case | Projection | Direct and reloaded hash |
| --- | --- | --- |
| `baseline` | Only `binary` and `local_service` | `08761aa9ec0effa8` |
| `omissions_and_metadata` | Same bytes as the baseline. The six null shaping fields, empty intent object, empty extra-flags array, and placement and bookkeeping metadata are present in storage. | `08761aa9ec0effa8` |
| `all_shaping_fields` | All ten shaping fields. The intent retains nested `false`, an empty array, an empty object, and null. The extra-flags order is preserved. | `61c58c5383e7f63f` |

The [source probe](tests/fingerprint_projection_source.hml) hashes the explicitly projected canonical bytes and verifies the digests against v0.9.7 `profile_fingerprint` on the full input and after a `stringify` and parse round trip. It checks exact storage text. The compiler and runtime artifacts from the prior numeric-extremes source review were reused. All 326 archived files under Hemlock's `src`, `include`, `runtime` and `stdlib` matched v2.16.0. The tagged Witchgrid probe exited 0 and printed the three hash pairs above.

The fourth fixture places the string member `keys` inside `intent.nested` and exercises recursive canonicalization. The Rust supervisor test observed the live listing and exact stored text. A separate socket-free probe compiled from tagged Witchgrid source called `http_server.hml::dispatch` and `services.hml::make_handlers` with a private SQLite file and a bounded fake sleeper. It exited 0 after confirming 201, exact stored text, and 500 with the pinned body. The dispatcher logged `Cannot call non-function value (type: string)`.

### Verification

Compile the source probe from the repository root using the prior Hemlock v2.16.0 build.

```sh
crate="$PWD/rust-agent"
compiler=/tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc
scratch=$(mktemp -d /tmp/witchgrid-projection-source.XXXXXX)
git archive v0.9.7 agent cp | tar -x -C "$scratch"
cp "$crate/tests/fingerprint_projection_source.hml" "$scratch/agent/"
(
  cd "$scratch" &&
  env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C \
    "$compiler" agent/fingerprint_projection_source.hml -o projection-source &&
  env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C \
    FINGERPRINT_CORPUS="$crate/tests/fingerprint_projection.json" ./projection-source
)
/usr/bin/python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1])' "$scratch"
```

Run the Rust and packaged checks from `rust-agent/`.

```sh
scratch=$(mktemp -d /tmp/witchgrid-projection-cargo.XXXXXX)
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
  CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
  bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
rmdir -- "$scratch"

scratch=$(mktemp -d /tmp/witchgrid-projection-oracle.XXXXXX)
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$oracle"
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation FingerprintCorpus \
  FixtureRegressions.test_request_uses_http_connection_and_closes_it
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/python3 -I tests/hemlock_parity.py FingerprintProjectionRelease
rmdir -- "$scratch"
git diff --check
```

All four Cargo checks exited 0 (20 unit tests and 4 preflight tests passed). The socket-free Python subset passed all five tests. The package matched SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`. The focused packaged run exited 1 with four subcase errors across two tests. Each verified the private package copy and then hit `EPERM` opening the fake CP's first loopback socket before either agent started.

### Independent projection verification

On 2026-12-15 the independent run from `rust-agent/` superseded the sandbox failure. Formatting, strict offline Clippy, 20 unit tests, 4 preflight tests and the locked offline build passed. The full suite against the checksum-pinned packaged v0.9.7 agent reported `Ran 35 tests in 403.862s` and `OK`. The session exited 0.

The runner used the following commands and environment.

```sh
set -eu
scratch=$(mktemp -d /tmp/witchgrid-string-independent.XXXXXX)
trap 'rmdir "$scratch"' EXIT
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64 /usr/bin/python3 -I tests/hemlock_parity.py
```

Both [`FingerprintProjectionRelease` tests](tests/hemlock_parity.py#L570) passed. For the first three fixtures, both agents stored the exact SQLite `profile_json` bytes and returned live rows with the source-derived hashes in the table above. For `keys_shadows_method`, both returned 201 on `POST /services`. Hemlock returned 500 with the exact body `{"error":"internal"}` on `GET /services`. Rust returned 200 with one live, running row and `profile_fp` `753301634c15da41`. Both stored the expected bytes, and each fake worker responded after listing with a distinct PID in the created service’s process group.

Evidence under `/home/nbeerbower/.egirl/personas/oxana/reviews/` includes `witchgrid-projection-independent.sh`, `witchgrid-projection-independent-session.log` (projection results at lines 124–127, suite summary at 341–343) and `witchgrid-projection-independent-session.rc` (`0`).

Gate 2 stays open pending Nina’s approval of the nested `keys` listing deviation. Broader wire and recovery work remains open. The trial merge against fetched main `bf54c6156` was clean. No tests ran on the merged tree.

## Inbound shared-secret authentication

On 2026-12-16 the working tree based on `b082f213167c7bb260bd1b4d33053106811c10eb` added inbound authentication to six method/path pairs. [Method routing](src/main.rs) applies [the check](src/auth.rs) to GET `/local-services`, GET and POST `/services`, POST `/services/stop`, and GET and PUT `/settings`. GET `/healthz` remains public. The reference [agent auth check](../agent/agent.hml#L119) and [dispatch](../agent/http_server.hml#L161) match tag `v0.9.7` at `bf54c615694463ba42e10b794ae2649388003ecb`.

Rust reads `WITCHGRID_SHARED_SECRET` at startup and keeps only its SHA-256 digest in middleware state. Unset and empty values leave access open. The last Authorization field must have the exact `Bearer ` prefix after HTTP whitespace trimming. Rust compares digests with `subtle` 2.6.1. An absent or invalid bearer still permits a top-level `_auth_token` in a nonempty JSON body shorter than 1,048,576 Unicode code points. Collection is bounded at 4,194,300 bytes, the maximum UTF-8 size below that cutoff. A valid bearer bypasses fallback collection. The existing Axum write limits and `WriteJson` validation still apply to the original bytes. Denial returns 401, `application/json`, `{"error":"unauthorized"}` and `WWW-Authenticate: Bearer realm="witchgrid"`.

The [release tests](tests/hemlock_parity.py#L1391) use temporary state, a fake loopback CP, synthetic credentials and a private checksum-verified copy of the packaged agent. The CP discards the reference agent's outbound body credential. The suite checks the following behavior.

- Unset and empty secrets allow reads and writes. Missing and incorrect credentials leave health public and protected requests unauthorized. Malformed writes reach extraction only after authentication.
- Hemlock uses the first matching decoded member, truncates keys at NUL and converts non-null tokens to text. The two agents agree on the tested string, integer, array and object examples. A valid fallback with a duplicate decoded key in an ignored object still produces Rust's approved 422 and leaves settings unchanged. Hemlock accepts that write. Rust also rejects ambiguous keys inside a container used as the credential. Arbitrary malformed JSON and coercions remain unqualified.
- Denied settings and service writes leave the setting, stored rows, launch markers, listener and running fake worker unchanged. An authenticated create preserves the pinned signed-zero profile bytes and listing fingerprint. A valid stop succeeds. The tests check normal response bodies and headers, agent logs, SQLite dumps and worker inspection for fixture credentials and verify that the worker did not inherit the secret.
- Query credentials never authorize these routes. The release matched the full target and returned 404 for the tested queries. Rust initially returned 401 without header or body credentials and 405 for `DELETE /settings`. Both returned 404 for `/profiles`. The [settings dispatch follow-up](#agent-settings-http-dispatch) supersedes the two `/settings` differences only.

### Body limit evidence

The first scratch probe failed opening the fake CP socket in the sandbox (`EPERM`, exit 1). With loopback allowed, reading a full response to a large request hit `ConnectionResetError` (exit 1). The packaged parser [reads once](../agent/http_server.hml#L67) and can close with input outstanding. The HTTP regression requires real status lines and checks settings afterward. Both agents accepted a 1,048,575-byte request with a complete JSON prefix and trailing whitespace, and denied a 1,048,576-byte request with the credential at the end. A short read can produce those same results. The packaged test alone cannot establish the exact decoded cutoff.

A separate temporary probe compiled the tagged `env_or`, `shared_secret`, `auth_match` and `agent_auth_check` functions with the tagged HTTP dispatcher and a stub 200 handler. With complete bodies and the credential after padding, it returned 200 at 1,048,575 code points and 401 at 1,048,576 for both ASCII and multibyte UTF-8 (2,097,095 and 2,097,097 bytes in the multibyte pair). Rust's HTTP tests check both boundaries with the credential at the end. Its unit tests also cover four-byte characters, over-limit collection, header precedence and byte-for-byte replay.

### Verification commands

Run from `rust-agent/` with a fresh scratch directory for each environment.

```sh
(
  set -eux
  scratch=$(mktemp -d /tmp/witchgrid-auth-check.XXXXXX)
  trap 'rmdir -- "$scratch"' EXIT
  uname -sr
  git rev-parse HEAD
  git diff --check
  env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
    CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
    bash -c 'rustc --version && cargo --version && cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
  sha256sum target/debug/witchgrid-rust-agent
) &&
(
  set -eux
  scratch=$(mktemp -d /tmp/witchgrid-auth-check.XXXXXX)
  trap 'rmdir -- "$scratch"' EXIT
  oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
  sha256sum "$oracle" target/debug/witchgrid-rust-agent
  /usr/bin/python3 --version
  env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
    /usr/bin/python3 -I tests/hemlock_parity.py InboundAuthRelease OracleValidation FixtureRegressions FingerprintCorpus FingerprintKeyRelease JsonBoundaryRelease FingerprintProjectionRelease ReleaseParity
)
```

On Linux 7.2.10-sabre+ with Rust and Cargo 1.94.0 and Python 3.10.12, formatting, strict offline Clippy, 26 unit tests, 4 preflight tests, the locked build, the source probe and `git diff --check` passed. The selected packaged run passed all 21 tests in 57.595 seconds, including six `InboundAuthRelease` cases. Each verification script exited 0. The packaged SHA-256 was `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`. The debug Rust binary SHA-256 was `58a8aa5dffbdb48e0e13e74cf01b98b58d82fdf2dd65dfcf1b39f2c18e34114a`.

The [Cargo log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-auth-b082f21-20261216-cargo.log), [source probe script](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-auth-b082f21-20261216-source.sh), [source log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-auth-b082f21-20261216-source.log) and [packaged log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-auth-b082f21-20261216-oracle.log) have adjacent `.sh` and `.rc` files. The source probe used the existing temporary Hemlock compiler identified in its log. The packaged run requires no compiler.

Independent review completed on 2026-12-16: `witchgrid-auth-independent.sh` ran `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (26 unit and 4 preflight tests), `cargo build --offline --locked`, and the full sanitized packaged-oracle Python suite (41 tests in 420.556 seconds). All passed; `reviews/witchgrid-auth-independent.rc` is 0 and the adjacent log contains the command output. The runner has exited. Review covered the full Rust and Python fixture diff, the added `subtle` lock entry, and the source-probe script/output; existing regression assertions were preserved. The source-probe evidence is distinct from packaged HTTP evidence, whose short-read limitation still applies.

This remains partial Gate 3 evidence. The trial merge against fetched main `bf54c6156` was clean, but no tests ran on the merged tree. Gate 2 remains open. The [next slice](#outbound-boot-registration) covered outbound authenticated registration against a fake loopback CP. Query/method dispatch differences remain tracked, not approved. Outbound auth, registration, heartbeat, model routes and live operation remain outside this change.

## Outbound boot registration

**2026-12-16 · Gate 3 partial · working tree based on `bd2a5bb`.** Independent verification passed for the six-field Rust boot request against a fake loopback CP only. Real CP compatibility remains unverified.

### Tagged v0.9.7 source contract

[Agent startup](../agent/agent.hml#L440) requires nonempty `WITCHGRID_CP_URL` and `WITCHGRID_AGENT_URL`. It runs `hostname`, trims successful output and falls back to `unknown` on failure. The node ID defaults to this hostname. After opening state and probing inventory, [boot](../agent/agent.hml#L633) calls [`register_with_cp`](../agent/agent.hml#L245) before starting the heartbeat and reconciling services.

[`cp_post_json`](../agent/agent.hml#L178) converts the payload with `json_tree`, adds a top-level `_auth_token` for a nonempty shared secret, stringifies it and calls `post` on the CP URL plus `/register`. It requests `Content-Type: application/json` and, when enabled, `Authorization: Bearer <secret>`. Empty or unset secrets omit both credentials. The source comments warn about dropped headers. With auth enabled, the fake CP received both credentials from the packaged agent and Rust. [CP auth](../cp/cp.hml#L264) accepts a matching bearer or the body fallback for nonempty bodies under 1,048,576 characters. Any 2xx succeeds. Hemlock logs the response body and tolerates non-2xx and transport failures. Its next attempt comes from the heartbeat, normally after 30 seconds.

| Boot fields | Hemlock source | Rust subset |
| --- | --- | --- |
| `node_id`, `hostname`, `agent_url`, `agent_version` | Configured or detected identity, advertised URL and release version `0.9.7` | Explicit node ID, trimmed environment-only `HOSTNAME` or `unknown`, configured URL and Cargo build label `witchgrid-rust-agent/0.1.0` |
| `auto_restart`, `local_services` | Persisted boolean, default true, and [public declarations](../agent/local_services.hml#L404) | Reads the setting and publishes only the public array with name, description, program, cwd, env keys, port, health path, VRAM hint and startup timeout. Excludes argv tails, env values and load errors. |
| `role`, `hardware`, `models`, `runtime`, `unmanaged_processes`, `service_vram`, `gpu_usage` | Probed role and hardware, scanned catalog, detected runtime, unmanaged processes and measured service/GPU arrays | All seven omitted. No role inference, placeholder samples or empty inventory claims. |

[CP ingestion](../cp/cp.hml#L1490) requires non-null node ID and hostname and checks a supplied nonempty agent URL for HTTP(S) and a LAN host. Missing role defaults to `worker`, hardware to `{}` and runtime to null. Omitted model and unmanaged-process lists skip replacement. Omitting both measurement arrays skips their update. Partial registration could therefore replace some metadata and leave other data stale. Use a fake CP only.

### Implementation and fixture limits

[Rust startup](src/main.rs) retains preflight, loopback bind and locked state opening before [registration](src/registration.rs), then reconciles and serves HTTP. An empty or absent CP URL keeps standalone mode. Both URLs must be plain HTTP origins with literal loopback IPs and explicit nonzero ports. Invalid configuration or an unrepresentable credential skips the POST. The direct `hyper-util` HTTP/1 client has a two-second deadline through response headers. Rust checks 2xx, discards the response body and continues after failures. The boot-only baseline had no redirects, retries, heartbeat or live inventory refresh. The local watchdog ran independently. [Periodic registration was added separately.](#periodic-loopback-registration)

[`BootRegistrationRelease`](tests/hemlock_parity.py) targets the checksum-pinned agent and Rust with private HOME/state and a fake loopback CP. The handler records credential comparisons and inventory types, discarding the wire tokens and inventory values. The cases check enabled, unset and empty auth, exact public fields, persisted restart policy and nonfatal rejection. Rust cases also check invalid bearer handling, redirects, reflected secrets and timeout.

The shared fixture removed host `hostname`, `df`, `ss`, `sh` and `cat` symlinks from its private PATH to avoid reading the host name, disk statistics, listening sockets and thermal sensors through external probes. The authenticated boot case supplies a private `hostname` script with an absolute shell interpreter. Other cases exercise the fallback. Hemlock can still read CPU and memory via its runtime. The fixture retains `id`, `stat` and `ps` for process checks. Earlier tests inherit the narrower PATH and may see different hostname and inventory values. The full independent suite passed with the narrower PATH and all previous assertions retained.

### Verification record

On 2026-12-16, `reviews/witchgrid-registration-independent.sh` passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (27 unit and 4 preflight tests) and `cargo build --offline --locked`. The full sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` run against the checksum-pinned packaged v0.9.7 agent passed all 45 tests in 414.853 seconds, including all four `BootRegistrationRelease` tests. The runner exited with status 0 (`reviews/witchgrid-registration-independent.rc` and adjacent `.log`).

This pass supersedes the earlier sandbox run (`reviews/witchgrid-registration-agent-evidence/oracle-sandbox.log`). That 17-test selection exited 1 with 29 subcase errors because the sandbox denied the fake CP socket with `EPERM` before the affected agents started.

`git_pr_state` reported a clean trial merge against main `bf54c6156` for the committed baseline `bd2a5bb` only. It excluded the uncommitted registration changes. No tests ran on the merged tree.

## WAN long graceful stop

**2026-12-16 · Gate 3 partial · working tree based on `a08a94f`.** The v0.9.7 [stop handler](../agent/services.hml#L2254) and [termination path](../agent/services.hml#L1476) have no 60 s ceiling. Omitted, null and negative grace select 10 s. Zero allows immediate escalation. Rust keeps typed numeric input and validates finite, representable durations before recording intent. [Elapsed-time polling](src/process.rs#L529) avoids overflow when a duration fits Rust's `Duration` but adding it to an `Instant` would panic. The supervisor still holds its lock through the wait, including after a client disconnect.

[`LongGraceRelease`](tests/hemlock_parity.py) starts a private fake wrapper and loopback worker under Rust. The packaged v0.9.7 cases hand that same group to Hemlock before stopping it. The fixture subreaper collects orphaned children. Hemlock's test interval is 180 s to isolate its direct handler. At normal cadence [`finish_stops`](../agent/services.hml#L1536) can kill a still-draining group on a tick once the stop is 15 s old. This test does not establish long drains at that cadence. [CP forwarding](../cp/cp.hml#L2878) remains a separate gap. The proxy sends only `id`, dropping `grace_s` and `report`.

Invalid `"bad"`, `[]` and bare `NaN` returned 500 from the package and 422, 422 and 400 respectively from Rust. Rust also rejected `true` and `"120"` with 422 and `1e309` and `1e300` with 400. The tests check unchanged durable fields, worker identity and absence of TERM for each rejection. A separate missing-ID probe returned 404 from Hemlock for `false`, `"120"`, `1e309` and `1e300`. That only establishes parsing through lookup. Rust retains its stricter admission.

Verification ran from `rust-agent/` on Linux `7.2.10-sabre+` with Rust/Cargo 1.94.0, Python 3.10.12, the [pinned package](PARITY.md#baselines-and-evidence) and disposable state only.

```sh
umask 077
scratch=$(mktemp -d /tmp/witchgrid-long-grace.XXXXXXXX)
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
  CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
  bash -exc 'rustc --version && cargo --version && cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64 \
  /usr/bin/python3 -I tests/hemlock_parity.py LongGraceRelease ReleaseParity.test_rust_launch_can_be_readopted_and_stopped_by_hemlock OracleValidation
```

Formatting, strict offline Clippy, 28 unit and 4 preflight tests and the locked build exited 0. The initial sandbox handoff test exited 1 with `PermissionError: [Errno 1] Operation not permitted` creating the fake CP socket. Its approved loopback rerun passed. The first new selection failed two subcases because the test compared an HTTP response object to an integer. The isolated case passed after checking `response.status`.

The final targeted packaged run passed 7 tests in 162.408 s (exit 0). Both agents completed a real 61 s drain with 120 s grace and a short drain with 180 s grace, reported KILL after 0.5 s grace for a slower worker, and returned 204 for a negative grace with a quick drain. After disconnect during TERM handling, both retained the committed stop timestamp and finished either a graceful drain or forced shutdown. The wrapper and worker identities disappeared with no extra launch markers. The full Python suite and real WAN were not run.

### Independent preflight diagnosis

The original [independent run](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-long-grace-independent.log) passed formatting and Clippy, then exited 101 with 12 unit tests passing and all 16 supervisor tests failing at preflight in 0.07 s. The failure reproduced when the runner belonged to a process group whose leader had exited and been reaped. The test process retained its PGID and could read its own procfs entries, but `File::open("/proc/<pgid>")` in [`probe_proc_identity`](src/process.rs#L92) returned `ENOENT` before the pidfd checks or any fixture exec. The original log did not record its PGID or the failing path, so the original leader PID cannot be confirmed.

A [controlled launcher](/tmp/witchgrid-long-grace-diagnosis/reproduce.py) held the test process until the session leader was reaped. With the original sanitized Cargo environment it reproduced the same failure with one test and `--test-threads=1`, then reproduced the 12-pass/16-fail split in 0.07 s with default concurrency. With a live leader and an empty `PATH`, the existing `immediate_exec_failure_does_not_publish_a_service` test reached its worker failure assertions and passed. The successful code-agent Cargo log also used `env -i` with the same `PATH`. The harness fix keeps a live, visible process-group leader for the entire Cargo sequence. The preflight guard and test assertions are unchanged. [Reproduction output](/tmp/witchgrid-long-grace-diagnosis/reproduce.log)

In the supplied harness, replace the Cargo `bash -c` entry point with `/usr/bin/setsid --wait /bin/bash -c` and prefix the Python command with `/usr/bin/setsid --wait`. The independent rerun used these commands from `rust-agent/` with a private scratch directory for each command.

```sh
umask 077
scratch=$(mktemp -d /tmp/witchgrid-long-grace-independent.XXXXXX)
trap 'rmdir -- "$scratch"' EXIT
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
  CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
  /usr/bin/setsid --wait /bin/bash -exc 'ps -o pid,ppid,pgid,sid,stat,args -p "$$"; rustc --version; cargo --version; cargo fmt --check; cargo clippy --offline -- -D warnings; cargo test --offline; cargo build --offline --locked'
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64 \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/hemlock_parity.py
```

On Linux `7.2.10-sabre+` with Rust/Cargo 1.94.0, the verifier shell had matching PID, PGID and SID. Formatting, strict offline Clippy, all 28 unit tests (54.68 s), all 4 preflight tests and the locked offline build exited 0. [Cargo output](/tmp/witchgrid-long-grace-diagnosis/cargo.log) · [Exit status](/tmp/witchgrid-long-grace-diagnosis/cargo.rc)

The full packaged v0.9.7 suite ran 48 test methods and exited 1. All 121 errors came from the shell sandbox denying the fake control plane's first IPv4 loopback socket with `EPERM`, before agent startup. The three oracle validation tests passed. The full packaged behavioral run still needs a loopback-capable runner. The earlier seven-test targeted result remained the available packaged long-grace evidence until the independent run below. [Oracle output](/tmp/witchgrid-long-grace-diagnosis/oracle.log) · [Exit status](/tmp/witchgrid-long-grace-diagnosis/oracle.rc)

### Independent long-grace verification

The loopback-capable independent run completed successfully; its exit status and output were reviewed on 2026-12-16. The runner used `/usr/bin/setsid --wait /bin/bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-long-grace-independent.sh` to keep the session/group leader alive. That script ran the sanitized commands above (without nested `setsid`), sharing one disposable HOME/TMPDIR across Cargo and Python. `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (28 unit tests in 52.88 s and 4 preflight tests), and `cargo build --offline --locked` passed. The complete `/usr/bin/python3 -I tests/hemlock_parity.py` packaged-v0.9.7 suite passed all 48 tests in 573.263 s. Combined runner exit: 0; runner PID 2383409 is gone. [Independent output](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-long-grace-session-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-long-grace-session-independent.rc)

Reviewed source/test changes preserve identity guards and existing assertions. `git_pr_state` fetched main `bf54c6156` and trial-merged the committed baseline `a08a94f` cleanly; uncommitted long-grace changes were excluded and no merged-tree tests ran. Real WAN, normal-cadence Hemlock long drains, and CP grace forwarding remain unqualified. This closes only the bounded direct-agent long-grace increment, not Gate 3 or full replacement. Next: bounded heartbeat/retry/reconnect work per the approved priorities.

## Periodic loopback registration

**2026-12-16 · Gate 3 partial · working tree based on `cd11001db`.** The pinned `v0.9.7` tag peels to `bf54c615694463ba42e10b794ae2649388003ecb`. At that tag, [`agent/agent.hml`](../agent/agent.hml#L83) defaults unset or empty `WITCHGRID_HEARTBEAT_SECONDS` to 30 and converts an override with `i32`. [`heartbeat_loop`](../agent/agent.hml#L323) sleeps before each attempt, reconciles and finishes pending stops, refreshes its inventory, then calls the same authenticated `POST /register` helper as boot. It reads `auto_restart` and public declarations for each request and keeps looping after CP errors.

[The Rust sender](src/registration.rs) reuses the direct HTTP/1 request path and its two-second deadline through response headers for boot and each tick. It discards response bodies, refuses redirects and disables immediate transport retries. Each new attempt snapshots persisted `auto_restart` and re-reads public declarations using the existing supervisor operations. The supervisor mutex is released before the request is built and sent. After the boot POST, Rust runs boot reconciliation, then starts the periodic task and independent one-second watchdog. In the tagged source, the heartbeat task starts before boot reconciliation and runs the supervisor work on each heartbeat. Rust rejects invalid, nonpositive or out-of-range interval overrides at startup. The release source has no explicit positive interval check. Rust keeps optional registration and literal loopback HTTP, environment-based hostname and its own build label. It omits `role`, `hardware`, `models`, `runtime`, `unmanaged_processes`, `service_vram` and `gpu_usage`. Real CP interoperability, reconnect state and live inventory remain open.

[`HeartbeatRegistrationRelease`](tests/hemlock_parity.py) uses the checksum-pinned v0.9.7 package and existing private fixtures. It gates one heartbeat response while updating settings and atomically replacing the declaration, then checks auth, cadence and the exact next payload. The outage case drops registered requests without responding, restores replies and checks that HTTP, the direct worker endpoint, process identities and durable service ownership persist. A Rust-only case stalls a heartbeat and checks the timeout, public HTTP and authenticated supervisor access. The existing boot rejection test uses a long heartbeat interval to keep its original single-request assertion focused on immediate retries.

### Sandbox verification attempt

On Linux `7.2.10-sabre+` with Rust/Cargo 1.94.0, formatting, strict offline Clippy, sanitized Cargo tests (29 unit and 4 preflight tests), and the locked offline build passed. An additional Clippy run with `--all-targets` exited 101 on the pre-existing `items_after_test_module` lint in [`src/process.rs`](src/process.rs#L554).

With Python 3.10.12, the targeted command below exited 1 after 10 test methods. All three oracle path/checksum tests passed. The remaining seven methods produced 13 errors at the fake CP's first IPv4 loopback socket with `EPERM`, before either agent started. The package at the supplied path matched the pinned SHA-256. The independent run below exercised the differential assertions and the full packaged suite.

Run from `rust-agent/` with a private scratch HOME/TMPDIR and a live session/group leader.

```sh
set -eu
scratch=$(mktemp -d /tmp/witchgrid-heartbeat.XXXXXX)
trap 'rmdir -- "$scratch"' EXIT
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
  CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup \
  /usr/bin/setsid --wait /bin/bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64 \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation BootRegistrationRelease HeartbeatRegistrationRelease
```

### Independent heartbeat verification

The independent run completed on 2026-12-16 and exited 0. From `rust-agent/`, the runner used `env -i` and a shared private scratch directory for `HOME` and `TMPDIR`. It passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (29 unit and 4 preflight tests), and `cargo build --offline --locked`. The full sanitized `/usr/bin/python3 -I tests/hemlock_parity.py` suite against the checksum-pinned packaged v0.9.7 oracle passed all 51 tests in 596.596 s. [Runner script](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-long-grace-independent.sh) · [Independent output](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-heartbeat-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-heartbeat-independent.rc)

All three heartbeat cases passed. The agents sent authenticated periodic requests with fresh settings and declarations and retained service ownership through a fake CP transport outage and recovery. The stalled-heartbeat case verified Rust's timeout and continued HTTP and supervisor availability. Gate 3 remains partial. The evidence covers the supported payload subset over loopback HTTP. Real CP interoperability, reconnect state and live inventory remain open.

On 2026-12-16, `git_pr_state` fetched main at `bf54c6156` and trial-merged the committed baseline `cd11001db` cleanly. The trial merge excluded the uncommitted heartbeat increment. Merged-tree tests remain unrun.

## Local service startup agent boundary

**2026-12-16 · Gate 3 partial · working tree based on `ccb145c84`.** The v0.9.7 agent (`bf54c615694463ba42e10b794ae2649388003ecb`) advertises the declaration’s `health_path` and `startup_timeout_s`. For ordinary `POST /services`, local spawn calls `finish_spawn`, which checks process survival after two seconds and publishes the running row before create returns HTTP 201. Rust’s ordinary create follows the same two-second survival boundary. [Public declaration](../agent/local_services.hml#L404) · [Local spawn](../agent/services.hml#L982) · [Survival check and publication](../agent/services.hml#L900) · [Agent create response](../agent/services.hml#L2229) · [Rust spawn](src/supervisor.rs#L464)

The tagged CP owns workload readiness. `auto_spawn_local` reads the selected node’s declaration and calls `wait_for_service_ready` after a successful agent create. `auto_spawn_pinned` likewise waits after create and uses the selected node’s local timeout and the profile’s health-path lookup. The helper sends direct unauthenticated GETs and accepts HTTP 200. `/api/ready/{profile}` is a separate one-shot CP probe. CP readiness remains absent in Rust. [Local auto-spawn](../cp/cp.hml#L3409) · [Pinned auto-spawn](../cp/cp.hml#L3385) · [Profile path lookup](../cp/cp.hml#L2514) · [Polling](../cp/cp.hml#L3238) · [One-shot readiness](../cp/cp.hml#L3184)

[`StartupReadinessRelease`](tests/hemlock_parity.py) sends identical authenticated `POST /services` requests to the checksum-pinned packaged Hemlock agent and the Rust agent. It checks the public declaration and expects HTTP 201 after the process survival window while loopback connections are still refused. The test then opens the fake workload listener, checks HTTP 204 on the declared path beyond the advertised timeout, and allows HTTP 200. It checks the original leader and worker identities, process group, service record and durable lifecycle fields throughout, then checks that `/services/stop` drains and reaps both processes. All workload GETs come from the test. The loopback registration stub only accepts agent registrations. This regression covers the agent boundary only.

The earlier sandbox run verified the pinned SHA-256 and passed three oracle validation tests in the focused Python selection. Both startup engine subcases and both handoff tests hit `PermissionError: [Errno 1] Operation not permitted` on the first IPv4 socket at fixture setup, before either agent launched.

Independent verification from `rust-agent/` exited 0 in a sanitized scratch environment. `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (29 unit tests and 4 preflight tests), and `cargo build --offline --locked` all passed. The full `/usr/bin/python3 -I tests/hemlock_parity.py` suite against the checksum-pinned packaged v0.9.7 agent passed all 52 tests in 606.992 seconds, including `StartupReadinessRelease` and both handoff tests. [Independent verification log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-startup-boundary-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-startup-boundary-independent.rc)

`git_pr_state` trial-merged the committed baseline `ccb145c84` cleanly into fetched main `bf54c6156`. The trial merge excluded the uncommitted startup increment. Merged-tree tests remain unrun.

## POST /port_check

**2026-12-16 · Gate 3 partial · working tree based on `9c8e1a0`.** The Rust route runs the existing shared-secret middleware before validating the port payload. It opens an IPv4 TCP socket with Tokio, attempts `SO_REUSEADDR`, binds to `0.0.0.0` and drops the socket. As in the tagged probe, socket creation failure is optimistic, option failure still allows the bind attempt, and bind failure returns `available: false`. The probe uses no supervisor state. [Rust route](src/port_check.rs) · [Tagged bind probe](../agent/agent.hml#L398) · [Tagged handler](../agent/agent.hml#L980)

The tagged handler returns 400 with `{"error":"bad json"}` for parse failures and 400 with `{"error":"port required"}` for a null root or an absent or null port. Non-null, non-object roots or failed `i32` conversions yield 500 with `{"error":"internal"}` through dispatch. A successful conversion echoes the original parsed value, then binds using the low 16 bits of the converted integer. For example, port 65536 probes port 0. The implementation reuses the existing first-member lookup and float formatting. The existing libc dependency supplies the release's C numeric string conversions. The packaged binary's handler and runtime calls were inspected statically after verifying its SHA-256. [Dispatcher](../agent/http_server.hml#L161) · [JSON helpers](src/profile.rs)

[`PortCheckRelease`](tests/hemlock_parity.py) asserts exact status, JSON bytes, content type and auth challenge for both engines, with a checksum-verified private copy of v0.9.7. Its four tests cover an occupied agent port, a free port, an unrelated loopback socket before and after listening and after close, `TIME_WAIT` with and without prior reuse, payload errors and coercions, and bearer/body-token auth before validation. The tests use the existing disposable HOME, data, declarations and fake loopback CP. At this stage Rust kept Axum's existing body limit, request framing and path-only dispatch. The [port dispatch follow-up](#agent-port_check-http-dispatch) covers method and query matching. General HTTP parity remains open.

The initial sandbox run passed formatting, strict offline Clippy, all 30 Rust unit tests including `port_payload_conversion`, all four preflight tests, the locked offline build and `git diff --check` on Linux `7.2.10-sabre+` with Rust and Cargo 1.94.0. The focused Python 3.10.12 run of `OracleValidation PortCheckRelease` exited 1. All three oracle validation tests passed. Each of the eight `PortCheckRelease` engine subcases verified the private oracle copy and hit `PermissionError: [Errno 1] Operation not permitted` on the fake CP's first IPv4 socket before either agent started. The sandbox run stopped at fixture setup for those subcases.

The independent wrapper completed with exit 0 on a loopback-capable runner. Formatting, strict offline Clippy, 30 Rust unit tests, four preflight tests and the locked offline build passed. All four focused `PortCheckRelease` tests passed in 4.519 seconds against Rust and the checksum-pinned packaged v0.9.7 Linux x86-64 agent. The full Python suite passed all 56 tests in 610.459 seconds. The wrapper used a sanitized environment with a private scratch HOME and TMPDIR. [Reproduction script](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-port-check-independent.sh) · [Output](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-port-check-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-port-check-independent.rc)

The independent wrapper contains these exact commands. Reproduce on a loopback-capable runner with a live process-group leader and the pinned package at the stated path.

```sh
#!/bin/bash
set -euxo pipefail
cd /home/nbeerbower/Projects/Witchgrid/rust-agent
scratch=$(mktemp -d /tmp/witchgrid-port-check-independent.XXXXXX)
trap 'rmdir -- "$scratch"' EXIT
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64 /usr/bin/python3 -I tests/hemlock_parity.py PortCheckRelease
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64 /usr/bin/python3 -I tests/hemlock_parity.py
```

Merged-tree testing for this milestone remains pending. Other platforms, end-to-end CP placement and broader product replacement remain open.

## GET /services/log/{id}

**2026-12-16 · Gate 3 partial · working tree based on `782c71f4b`.** The tagged v0.9.7 GET prefix route runs the existing shared-secret check before handling the request. An empty suffix returns 400 with `{"error":"id required"}`. An unknown ID returns 404 with `{"error":"no such service"}`. The handler looks up `log_path` by the raw request-target suffix, regardless of service state. A found row returns 200 with `text/plain; charset=utf-8`, including an empty body for a blank path, missing file, empty file or read failure. [Tagged route](../agent/agent.hml#L842) · [Tagged handler](../agent/services.hml#L2344)

The checksum-verified packaged binary calls `hml_file_read_all` from `read_log_tail`. Hemlock 2.16.0 builds a string from the bytes up to the first NUL and ordinarily sends those bytes directly, including invalid UTF-8 and partial code points at the cutoff. Rust uses the request suffix only as a bound SQLite parameter. It opens the stored path and caps the read at 32,768 bytes even if the log grows, uses full-width file offsets and skips non-regular files. Rust sends continuation-only malformed tails as bytes. The tagged writer can declare a byte length but skip the body for that input because it counts non-continuation bytes for the write condition. General HTTP method handling and CP forwarding remain outside this slice. [Rust route](src/main.rs) · [Stored lookup](src/store.rs) · [Bounded reader](src/supervisor.rs) · [Tagged writer](../agent/http_server.hml#L82)

[`ServiceLogRelease`](tests/hemlock_parity.py) adds three focused differential tests against both agents using the existing checksum-pinned fixture, synthetic SQLite rows and private log files. They assert status, media type, byte length, body and the auth challenge. The cases cover missing IDs, paths and files, lookup of a dead row using a raw suffix, exact and over-cap sizes, UTF-8, embedded NUL and malformed bytes, as well as bearer and body-token auth and denial before lookup.

### Verification

In the original sandbox run on Linux `7.2.10-sabre+` with Rust and Cargo 1.94.0, the first Cargo run stopped in Clippy with exit 101. `OriginalUri` was unavailable with the crate's Axum features (E0432 and the follow-on E0282). After switching to the existing `Uri` extractor, formatting, strict offline Clippy, 31 unit tests, four preflight tests and the locked offline build passed. `git diff --check` also passed.

The original sandbox's focused Python 3.10.12 run exited 1. All three `OracleValidation` tests passed. All six `ServiceLogRelease` engine subcases failed at the fake CP's first IPv4 socket with `PermissionError: [Errno 1] Operation not permitted` before either agent started. The sandbox run reached no packaged HTTP assertions and did not include the full Python suite.

Independent verification of the log working tree exited 0. Formatting, strict offline Clippy, 31 Rust unit tests, four Rust preflight tests and the locked offline build passed. The focused packaged run passed all six tests in 3.382 seconds, including all three `ServiceLogRelease` tests and their Rust and Hemlock subcases. The full checksum-pinned v0.9.7 Linux x86-64 oracle suite passed all 59 tests in 616.913 seconds (`OK`). The runner used fresh scratch `HOME` and `TMPDIR`, an isolated environment and `setsid --wait`. The exact script, transcript and exit status are recorded in `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-log-tail-independent.sh`, `.log` and `.rc`.

```sh
set -euxo pipefail
cd /home/nbeerbower/Projects/Witchgrid/rust-agent
scratch=$(mktemp -d /tmp/witchgrid-log-independent.XXXXXX)
trap 'rmdir -- "$scratch"' EXIT
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup /usr/bin/setsid --wait /bin/bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64 /usr/bin/setsid --wait /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation ServiceLogRelease
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64 /usr/bin/setsid --wait /usr/bin/python3 -I tests/hemlock_parity.py
```

The passing cases cover the tested direct-agent behavior with synthetic rows, private files and a fake loopback CP. The regular-file restriction, full-width offsets, strict 32,768-byte cap during concurrent growth and continuation-only wire behavior remain differences requiring disposition. Gate 3 and full replacement parity remain open, including general HTTP routing, real CP log forwarding and other platforms.

The trial merge of the committed starting HEAD `782c71f4b` against fetched main `bf54c6156` was clean. It excluded the uncommitted log increment. Merged-tree runtime tests remain pending.

## Settings persistence across sequential owners

**2026-12-16 · Gate 3 partial · working tree based on `fdff15360`.** `SettingsHandoffRelease` adds two Hemlock v0.9.7 → Rust → Hemlock sequences. Both start with a fresh synthetic SQLite database created by the packaged agent and use the fixture's private HOME, TMPDIR, data and declarations. One case carries `false` into Rust and `true` back into Hemlock. The other toggles back to `true` in the first Hemlock process, then carries `true` into Rust and `false` back into Hemlock. Each phase checks the HTTP status and JSON boolean, the stored text value and the owner's boot registration. Each PUT also checks readback and a subsequent heartbeat at the fake loopback CP. The fixture reaps each owner and checks that it exited before opening the next phase. No workloads are declared or started. [Fixture](tests/hemlock_parity.py)

### Verification

The initial sandbox run passed the three `OracleValidation` tests and exited 1 after both handoff cases hit `EPERM` creating the fake CP's first IPv4 socket, before agent startup. Independent runtime verification superseded that result and exited 0. `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (31 unit and 4 preflight tests) and `cargo build --offline --locked` all passed. The focused `OracleValidation SettingsHandoffRelease` run passed all five tests in 6.692 seconds (`OK`) against the checksum-pinned packaged v0.9.7 Linux x86-64 agent. [Reproduction script](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-settings-handoff-independent.sh) · [Output](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-settings-handoff-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-settings-handoff-independent.rc)

The reviewed test-only diff adds the two cases without changing existing fixtures or assertions. The full Python suite was not rerun for this slice. The last full run was the [log milestone](#get-serviceslogid) with 59 passing tests in 616.913 seconds. Settings payload coercions, concurrent ownership and real CP mirroring remain open.

The independent wrapper used a sanitized environment, private scratch HOME and TMPDIR, and `setsid --wait` for both commands.

```sh
set -euxo pipefail
cd /home/nbeerbower/Projects/Witchgrid/rust-agent
scratch=$(mktemp -d /tmp/witchgrid-settings-independent.XXXXXX)
trap 'rmdir -- "$scratch"' EXIT
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C CARGO_HOME=/home/nbeerbower/.cargo RUSTUP_HOME=/home/nbeerbower/.rustup /usr/bin/setsid --wait /bin/bash -c 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64 /usr/bin/setsid --wait /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation SettingsHandoffRelease
```

The latest `git_pr_state` reported a clean trial merge with no overlap between committed starting HEAD `fdff15360` and fetched main `bf54c6156`. It excluded the uncommitted settings increment. Merged-tree runtime verification remains pending.

Gate 3 remains open. The next bounded slice is offline inventory and capabilities source and fixture work. Start with the CPU, RAM and disk probe schema using synthetic command output and procfs inputs. GPU probes and live state are outside this slice.

## Offline CPU, RAM and disk parsers

**2026-12-16 · Gate 3 partial · working tree based on `1e8fad247`.** The inventory schema covers `cpu_cores`, nullable `cpu_temp_c`, `ram_total_mb`, `ram_free_mb` and `disks`. Disk entries retain the requested `path`, `canonical` or `scan` role, and `total_mb` and `free_mb`. All `*_mb` fields are whole MiB. The module is compiled through the offline Rust integration test. The agent's runtime and registration payload are unchanged. [Schema and parsers](src/inventory.rs) · [Rust fixtures](tests/inventory.rs)

- Logical CPU count comes from decimal text with a one-core fallback. Synthetic Linux sensor lines use the hottest plausible reading from a known CPU sensor, falling back to the hottest plausible reading from any sensor. The parser truncates milli-°C before applying the 20–120 °C range. Unavailable temperature serializes as `null`, including for macOS fixtures. [Tagged hardware source](../agent/hardware.hml#L596)
- Synthetic Linux `MemTotal`, `MemFree` and `Buffers` approximate the shape of the pinned runtime's `sysinfo` values for parser fixtures. The fixture sums `MemFree + Buffers` and uses KiB input. The native adapter follows the runtime's separate `sysinfo` calls and applies each call's `mem_unit`. The macOS fixtures map `hw.memsize` bytes and `vm_stat` page size, free pages and inactive pages to the runtime's `sysctl` and Mach calls. An explicitly unavailable VM sample uses the source's 10% fallback. Malformed or unrepresentable RAM text yields an absent sample. These are fixture mappings derived from Hemlock 2.16.0 at `c139c6c186002dbcd40616a5e24e729c6679e30c`, `runtime/src/builtins_io.c::hml_cpu_count, hml_total_memory, hml_free_memory`.
- The disk parser requires a newline in stdout and picks the last nonempty line whose trimmed text does not start with `Filesystem`. It splits on literal spaces, trims each piece, discards empty pieces and requires at least five fields. It reads only fields 1 (total) and 3 (available), counting from zero. Both byte counts are signed and truncate toward zero when converted to whole MiB. Canonical comes first, followed by scan paths in input order, including duplicates. [Tagged disk parser](../agent/hardware.hml#L242)
- Missing paths and failed commands supply no stdout. Those inputs, header-only output and rows with fewer than five fields yield no entry. A malformed selected number returns `DiskParseError` with the path, field and error kind, and fails the batch. A wrapped row can therefore be unavailable or invalid depending on how many fields remain on its last line.
- Overflow samples are unsupported. Rust returns `OutOfRange` for a byte count outside signed `i64` or a whole-MiB count outside signed `i32`. The two pinned source overflow fixtures also throw. This slice covers signed decimal byte text as emitted by `df -B1`. Hemlock's other numeric spellings, including base-zero octal/hexadecimal and floating-point forms, are outside that fixture contract. Native BSD `df` units remain unverified.

### Verification and evidence limits

The correction passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo clippy --offline --test inventory -- -D warnings`, `cargo test --offline` (31 unit, six inventory and four preflight tests) and `cargo build --offline --locked` under Rust and Cargo 1.94.0 with a sanitized temporary HOME and TMPDIR. The inventory-target Clippy check covers the module because the integration test imports it directly. The earlier `--all-targets` run found a pre-existing `items_after_test_module` lint in `src/process.rs` and the correction left that file untouched.

The [offline source runner](tests/run_inventory_source.py) verifies the compiler checksum, extracts unmodified `agent/hardware.hml` from the pinned v0.9.7 commit and compiles the [probe harness](tests/inventory_source.hml) beside it. The compiled probe runs in a private directory with only a fixture `df` on PATH. The run passed the ordered batch and all 14 cases in the [shared corpus](tests/fixtures/inventory_disk_cases.json), including positive and negative counts, literal-space tokenization, ignored columns, malformed total and free values, both overflow boundaries and two wrapped-row shapes. The runner asserts full disk arrays and exact Hemlock exception text. Rust reads the same corpus and asserts disk arrays or typed errors.

Replay from the repository root with the pinned Hemlock 2.16.0 compiler:

```sh
/usr/bin/python3 -I rust-agent/tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc
```

CPU count, RAM and temperature evidence remains source-derived with synthetic Rust fixtures. The macOS fixtures ran on Linux. The earlier `/usr/bin/python3 -I tests/hemlock_parity.py OracleValidation` run passed three path and checksum tests for the packaged v0.9.7 Linux x86-64 agent. Static inspection confirmed hardware symbols and calls to `sysconf` and `sysinfo`. Packaged inventory startup, native macOS sampling and end-to-end inventory remain unverified.

Independent review reran all five Cargo commands above, the source oracle (ordered batch and 14 cases), and the three packaged `OracleValidation` harness checks; all passed, exit 0. Exact wrapper, output and exit status: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-inventory-correction-independent.{sh,log,rc}`. The harness checks do not execute packaged inventory. No full HTTP suite or merged-tree runtime tests were run for this offline-only increment. The trial merge of starting HEAD `1e8fad247` into fetched main `bf54c6156` was clean; it excluded this uncommitted increment.

## Linux CPU, RAM and disk collection adapter

**2026-12-16 · Gate 3 partial · working tree based on `705d43bec`.** The library exposes standalone Linux collection and an entry point with injected inputs. The agent still omits hardware from boot and heartbeat registration. [Adapter](src/inventory/linux.rs) · [Integration tests](tests/inventory.rs)

- CPU uses `libc::sysconf(_SC_NPROCESSORS_ONLN)` with a fallback of one for results below one, followed by the same `i32` narrowing as Hemlock 2.16.0 `runtime/src/builtins_io.c::hml_cpu_count`.
- RAM uses separate `libc::sysinfo` reads for `totalram * mem_unit` and `(freeram + bufferram) * mem_unit`, following `hml_total_memory` and `hml_free_memory`. It adds the free and buffer counts before truncating bytes to whole MiB, as in `hardware.hml::probe`. Hemlock exits on either syscall failure. Rust returns `MemoryUnavailable` with the field and OS error. Values outside signed `i64` bytes or signed `i32` MiB return `MemoryOutOfRange` for that field. [Pinned hardware probe](../agent/hardware.hml#L646)
- Disk collection checks each path with the equivalent of the release's `stat` existence check. Any failed check skips the path. The runner receives `df`, `-B1`, `--` and the path as separate argv entries. Rust adds `--` to protect option-like operands. The runner supplies `None` for command failure and stdout on success. The existing parser skips unavailable or structurally incomplete samples and stops at the first invalid selected number with the typed path, field and error kind. Canonical precedes scans, including duplicates. CPU temperature is `null`. [Pinned disk probe](../agent/hardware.hml#L242)

### Verification

From `rust-agent/`, with Rust and Cargo 1.94.0, a sanitized environment and private `HOME` and `TMPDIR`, these commands exited 0:

```sh
cargo fmt --check
cargo clippy --offline -- -D warnings
cargo clippy --offline --test inventory -- -D warnings
cargo test --offline
```

Rust passed 31 agent unit tests, 11 inventory integration tests and 4 preflight tests. The five new inventory tests inject CPU, RAM, path existence and `df` results. They cover separate RAM reads and unit scaling, CPU fallback, RAM error and range handling, disk order and unavailable samples, literal path arguments, and stopping at the first invalid disk sample.

From the repository root, the checksum-verified Hemlock 2.16.0 source oracle exited 0 for the ordered batch and all 14 disk cases:

```sh
/usr/bin/python3 -I rust-agent/tests/run_inventory_source.py /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc
```

The oracle exercises only pinned disk behavior with a fixture `df`. Native CPU/RAM calls were compiled and linted, with source-derived fixture evidence for conversions and fallbacks. Live hardware sampling, packaged inventory and boot/heartbeat inventory remain unverified. The next slice needs a real `df` executor with bounded output, timeout and child reaping, then boot and heartbeat payload tests through a fake loopback CP with an explicit policy for collection errors. Temperature, macOS collection, GPU and unmanaged-process inventory remain open.

## Bounded Linux df executor

**2026-12-16 · Gate 3 partial · working tree based on `4297c27c8`.** The library exposes `inventory::linux::run_df` for the existing injected seam. Callers supply a trusted absolute executable path. The executor passes `-B1`, `--` and the path as literal arguments via `Command`, sets `LC_ALL=C` and discards stderr. Boot and heartbeat registration still omit hardware. [Executor](src/inventory/linux/df.rs)

The executor accepts up to 65,536 bytes of complete UTF-8 stdout from a successful exit, with a two-second deadline for the command and stdout capture. Spawn, exit, pipe, timeout, encoding and output-limit failures yield an unavailable sample. Successfully decoded output still goes through the existing parser, preserving typed errors for invalid selected numbers. The nonblocking reader uses the same deadline after the child exits, so stdout inherited by a descendant cannot stall capture. After a capture failure the executor closes the reader, kills the direct child if it is still running and waits to reap it. Cleanup covers the direct child. The deadline governs capture and initiates cleanup, which still depends on Linux completing process exit.

The unchanged [Hemlock source oracle](tests/run_inventory_source.py) expects two operands after the executable, `-B1` and the path, as in the pinned `hardware.hml`. Rust preserves its existing `--` before the path. The Rust process fixture separately asserts all three operands, including a single option-like path containing spaces and shell metacharacters. The checksum-verified Hemlock 2.16.0 compiler ran the pinned v0.9.7 inventory source against the private fixture `df` and passed the full ordered batch and all 14 disk cases. [Rust process tests](tests/inventory_df.rs)

With Rust and Cargo 1.94.0, a private `HOME` and `TMPDIR`, and an isolated offline Cargo cache and target directory, the following commands exited 0 from `rust-agent/`.

```sh
cargo fmt --check
cargo clippy --offline -- -D warnings
cargo clippy --offline --test inventory --test inventory_df -- -D warnings
cargo test --offline
```

All 54 Rust tests passed, including seven new process fixture tests and one injected read-error test. Process tests cover literal arguments, missing executable, nonzero exit, invalid UTF-8, exactly 65,536 bytes and one additional byte, terminating an active writer on overflow, timing out a hanging child after stdout closes, inherited stdout after child exit, and collection's unavailable and invalid numeric outcomes. Tests check direct child reaping via `/proc`. The separate `cargo clippy --offline --all-targets -- -D warnings` exited 101 on the existing `items_after_test_module` lint in `src/process.rs`. The packaged HTTP oracle, loopback delivery and native hardware sampling were outside this run.

Independent review reran `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, targeted Clippy for both inventory integration tests, `cargo test --offline`, and `cargo build --offline --locked`; all passed with sanitized temporary HOME. The unchanged checksum-verified source oracle again passed the ordered batch and 14 disk cases. `hemlock_parity.py OracleValidation` passed three harness/checksum checks only, not packaged inventory execution. Reviewed the full executor, new process fixtures and documentation without weakening source or test assertions. The starting branch trial-merged cleanly against fetched main `bf54c6156`; merged-tree runtime tests were not rerun for this standalone increment. Direct-child cleanup is covered; descendant termination is not promised by this trusted-executable seam.

## Hardware registration source boundary

**2026-12-16 · Gate 3 partial · working tree based on `0a66b490c`.** The Linux x86-64 oracle verifies SHA-256 for the Hemlock 2.16.0 compiler, linked runtime archive and four source blobs extracted from v0.9.7 commit `bf54c615694463ba42e10b794ae2649388003ecb`. It compiles the unmodified hardware module, the exact boot probe and registration statements, and the full `heartbeat_loop`, `register_with_cp` and `cp_post_json` functions. The fixture joins the heartbeat task and captures the serialized payload at a stubbed `post`. Boot samples its initial extra dirs before the settings override, while the reference heartbeat reads `live:scan_dirs` each tick. The fixture supplies that lookup and changes the CPU and scan samples on the second tick. [Runner](tests/run_inventory_source.py) · [Hemlock fixture](tests/inventory_registration_source.hml) · [Syscall samples](tests/inventory_registration_syscalls.c)

| Injected sample | Observed at boot and heartbeat |
| --- | --- |
| CPU-only success | The top-level `role` and `hardware.role` are both `"cpu"`. The hardware object also contains integer `cpu_cores`, `ram_total_mb` and `ram_free_mb`, nullable `cpu_temp_c` (here `null`), `gpus: []` and `disks`. Disk rows contain exactly `path`, `role`, `total_mb` and `free_mb`. Canonical precedes scans, including duplicates. |
| Unavailable versus out-of-range CPU | A `sysconf` result of `-1` becomes one core. The injected positive value `2147483648` narrows to `-2147483648` in this pinned x86-64 runtime. Both serialize and reach the POST stub. |
| Unavailable versus out-of-range RAM | The runtime uses separate `sysinfo` reads with each sample's `mem_unit`, combines free RAM and buffers before truncating to whole MiB, and serializes successful zero counts. Failure of either read exits the process with status 1 and the corresponding diagnostic. Signed-representable byte counts that yield out-of-range i32 MiB throw before POST. |
| Unavailable versus invalid disk | Missing paths, nonzero `df` exit, header-only and too-short rows are skipped, including when they leave an empty `disks` array. Malformed selected total or free numbers and byte or MiB overflow throw before POST, with no partial snapshot. |

The boot probe is outside `register_with_cp`'s transport catch. On heartbeat the probe is outside the per-POST catch, so an invalid probe ends the extracted task and the failing tick sends nothing. The first heartbeat's valid POST is observed before each injected failure. The joined fixture establishes the exception boundary. Packaged behavior of the detached task and full agent startup is still open.

From the repository root, both commands exited 0. The oracle passed the existing ordered batch and 14 disk cases, plus 13 hardware cases at each registration boundary.

```sh
/usr/bin/python3 -I rust-agent/tests/run_inventory_source.py /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc
git diff --check
```

The sandbox run used private `/tmp` directories and isolated HOME, with a fixture-only executable path at runtime. Linker wrappers supply Linux CPU and RAM inputs and mask the two thermal paths. The fixture stubs POST delivery, DB reads and unrelated agent work. It opens no socket or DB and invokes no native GPU or thermal tools. Actual HTTP delivery, packaged execution, native sampling and Rust registration integration remain unverified. No Rust files changed, so Cargo format, lint and tests were outside the code-agent run.

Independent review reran the source oracle with isolated HOME/TMPDIR and `python3 -I`; all 13 cases at each boundary plus the unchanged ordered batch and 14 disk cases passed (exit 0). A separate independent replay ran `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, and inventory-target Clippy successfully, but `cargo test --offline` failed in the pre-existing `inventory_df::over_limit_writer_is_killed_and_reaped_before_timeout`: reading its expected child-PID file at `tests/inventory_df.rs:39` returned ENOENT. Six other df tests passed. That run did not establish the cause, and its chained build and OracleValidation steps did not run. Subsequent diagnosis reproduced ETXTBSY while executing the fixture; the test-only serialization fix was published separately in `2386fcc2a`, with assertions preserved and no production Rust changes. After that fix, independent review reran `bash reviews/witchgrid-inventory-correction-independent.sh` from the reviewer workspace on 2026-12-16 (log: `reviews/witchgrid-source-final-independent.log`, rc 0). With isolated HOME/TMPDIR, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo clippy --offline --test inventory -- -D warnings`, `cargo test --offline`, and `cargo build --offline --locked` all passed. The source oracle again passed 13 cases at each boundary, the ordered batch and 14 disk cases. `hemlock_parity.py OracleValidation` passed three harness/checksum checks, not the full packaged runtime suite. The branch trial merge against fetched main `bf54c6156` was clean; merged-tree tests were not rerun for this source-only increment.

## Injected CPU-only hardware registration

**2026-12-16 · Gate 3 partial · working tree based on `e2ea7c0`.** Boot and heartbeat use the same Rust request builder. When given a successful CPU-only sampler, it calls the sampler once per request, serializes the complete hardware object, and copies `hardware.role` into the top-level `role`. The normal registration constructor leaves the sampler unset, so normal requests omit both fields. Only the test supplies samples. [Request builder and test](src/registration.rs) · [Boot wiring](src/main.rs)

The source runner feeds the actual observed `role` and `hardware` values from the pinned ordered boot and first heartbeat into the focused Rust test. Boot has eight cores, a canonical disk and two scan rows, including a repeated path. The first heartbeat has seven cores and the canonical disk alone. The Rust test uses the existing injected Linux collection adapter and compares both complete objects as received at `POST /register` by a fake loopback CP. All 13 source cases at each registration boundary and the ordered batch plus 14 disk cases still run before the Rust comparison. [Source runner](tests/run_inventory_source.py)

The focused test is opt-in because it needs the pinned source observations and a loopback socket. After `cargo test --offline` from `rust-agent/`, pass the absolute path shown for the `src/main.rs` unit-test executable to the runner from the repository root.

```sh
/usr/bin/python3 -I rust-agent/tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --rust-test-bin /absolute/path/to/witchgrid_rust_agent-TEST_HASH
```

`cargo fmt --check`, `cargo clippy --offline -- -D warnings`, and `cargo test --offline` exited 0 under a clean environment with private HOME, data and declaration paths. Cargo passed 54 tests and left the focused loopback test for the source runner. The pinned source oracle passed all cases. The focused invocation ran one Rust test and exited 101 from the test executable when the sandbox denied the fake CP bind with `EPERM`. The HTTP payload comparisons could not run. The packaged v0.9.7 binary matched the pinned SHA-256, and all three `OracleValidation` harness checks passed. Packaged hardware registration was outside this run.

**Independent review, 2026-12-16.** Reviewer reran `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, inventory-target strict clippy, `cargo test --offline`, and `cargo build --offline --locked`: all passed. The source runner with `--rust-test-bin` passed all source cases and the actual Rust loopback boot/heartbeat hardware comparison (one focused test). Packaged `BootRegistrationRelease` and `HeartbeatRegistrationRelease` passed seven tests; `OracleValidation` passed three. Private HOME/TMPDIR and fixture data only. Evidence: reviewer logs `witchgrid-nominal-hardware-independent.log` and `witchgrid-hardware-posts-independent.log`, both rc 0. The sandbox bind failure above was resolved by this independent execution, not by weakening assertions. Trial merge against fetched main `bf54c6156` was clean before this increment; merged-tree execution and packaged hardware collection remain unverified.

**Remaining gate.** Decide the treatment of out-of-range CPU and typed collection errors before enabling native sampling. The reference exits for failed RAM reads and probe errors can escape before POST. Suppressing one registration attempt, keeping the supervisor available and sampling again on the next heartbeat remains a proposed Rust policy. Native sampling, packaged hardware registration, temperature, macOS and GPU inventory are outside this slice.

## Injected Linux CPU temperature

**2026-12-16 · Gate 3 partial · working tree based on `2f285a1`.** The Linux collector accepts optional fixture sensor stdout and passes it through the existing `parse_cpu_temp` when assembling a successful snapshot. The standalone native adapter supplies no temperature sample, and normal registration supplies no hardware sampler. CPU narrowing and typed collection errors keep their existing behavior. [Linux collector](src/inventory/linux.rs) · [Registration fixture](src/registration.rs)

The checksum-pinned Hemlock 2.16.0 source fixture masks host thermal directories and substitutes a private `sh` that emits fixture stdout. The unmodified v0.9.7 probe produced `null` with no sensors, 61 °C from the hottest valid CPU-named sensor despite a hotter board reading, and 51 °C from the hottest plausible fallback zone when the CPU reading was out of range. The runner checks complete source registrations and passes the captured top-level role and complete hardware objects to Rust. The opt-in Rust test compares both received POSTs for preference followed by fallback, the reverse sequence, and the original absent-sensor sequence. [Source runner](tests/run_inventory_source.py) · [Syscall fixture](tests/inventory_registration_syscalls.c)

From `rust-agent/`, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, and `cargo test --offline` exited 0 with Rust and Cargo 1.94.0. Cargo passed 55 tests, including the new socket-free collection test, and left the loopback test opt-in. The run used isolated HOME, TMPDIR, data and declarations. `git diff --check` passed from the repository root.

From the repository root, the following source-only command exited 0 with Python 3.10.12. It passed 15 cases each at boot and heartbeat and the ordered batch plus all 14 disk cases.

```sh
/usr/bin/python3 -I rust-agent/tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc
```

The combined command below repeated the successful source checks. The sandbox denied the first Rust fixture's fake CP bind with `EPERM` before agent startup. The Rust test exited 101 and the runner exited 1, so the POST comparisons remain unverified. Run the same command on a loopback-capable runner after building the tests with `cargo test --offline` from `rust-agent/`. Use the absolute path Cargo prints for the `src/main.rs` test executable if its hash differs. The runner creates private HOME, TMPDIR, declarations and per-case data.

```sh
/usr/bin/python3 -I rust-agent/tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --rust-test-bin "$PWD/rust-agent/target/debug/deps/witchgrid_rust_agent-4e74dbf457ccb61e"
```

**Independent review, 2026-12-16.** All eight changed files reviewed; `witchgrid-cpu-temperature-independent.log` and `.rc` record exit 0. Reviewer ran `bash reviews/witchgrid-inventory-correction-independent.sh`: fmt, strict clippy (including inventory test target), all Cargo tests, locked offline build, source oracle and packaged OracleValidation (three tests) passed. Then the combined source command above with `--rust-test-bin` passed all three Rust loopback sequences: preference → fallback, fallback → preference, and absent → absent. Complete hardware and role comparisons remain intact. These independent executions resolve the sandbox bind denial, without changing assertions. Source checks passed 15 boot and 15 heartbeat cases plus the ordered disk batch and 14 disk cases. All fixtures used private HOME/data; no live sensor reads. Trial merge against fetched main `bf54c6156` was clean before this increment; merged-tree tests and packaged hardware registration were not run.

Live sensors, native sampling, packaged hardware registration, GPU inventory and real CP interoperability remain outside this milestone.

## Standalone NVIDIA CSV inventory

**2026-12-16 · Gate 3 partial · working tree based on `6cbdabed5`.** The Rust library exposes `inventory::nvidia::parse_nvidia_csv` for supplied stdout and exit status. Rows retain command order and the nine NVIDIA wire fields, including checked `used_mb`. An unavailable command or nonzero exit yields an empty list. Blank and short rows are skipped. The source reads power only when both power columns exist and reads temperature from the eighth column. Missing, empty and `[N/A]` readings serialize as null. [Parser](src/inventory/nvidia.rs) · [Shared cases](tests/fixtures/inventory_nvidia_cases.json)

The existing [source runner](tests/run_inventory_source.py) loads `agent/hardware.hml` directly from Witchgrid v0.9.7 commit `bf54c615694463ba42e10b794ae2649388003ecb` and calls its unmodified `probe_gpus_nvidia` in the compiled [fixture](tests/inventory_source.hml). The fixture uses the existing Linux x86-64 Hemlock 2.16.0 compiler and runtime pins. The runner checks the SHA-256 of the source blob (`0dc021a8c74e4880b54f5410fe066ca7100aa0807567a8738191c5af28092b7e`), `hemlockc` (`68123ac01687d14e2bae20123c1d3f4f24269b1b7c59ff446a6d5d055deef884`) and `libhemlock_runtime.a` (`b7797f9e60c88891aface160c3a492007b1f7fda9aa990e55c586ee3e305d929`). The private `nvidia-smi` validates the exact query arguments before emitting fixture stdout and returning a fixture exit code. The missing-command case uses an empty private PATH. The runner checks the actual source observations and feeds them to the Rust test over stdin.

Malformed numbers and signed 32-bit overflow fail the whole batch. Rust reports the line, field and error kind, and the runner checks Hemlock's exception text separately. Rust accepts decimal integer text and finite decimal power readings. Base-auto integer forms and float-to-integer coercion are unsupported. In the differential cases, Hemlock reads index `010` as 8 and truncates temperature `45.8` to 45. Rust returns `UnsupportedNumberFormat` for both. Non-finite power readings produce typed Rust errors. Full numeric coercion and byte-level JSON formatting parity remain open.

### Verification

From `rust-agent/`, with Rust and Cargo 1.94.0 and private HOME, TMPDIR, Cargo registry copy and target directory:

```sh
cargo fmt --check
cargo clippy --offline -- -D warnings
cargo clippy --offline --test inventory -- -D warnings
cargo test --offline
```

All four commands exited 0. Cargo passed 56 tests, including `nvidia_samples_match_shared_fixtures`. Cargo left the NVIDIA differential and the existing Rust loopback test opt-in. The command below runs the NVIDIA differential. No verification command encountered a sandbox denial.

From the repository root:

```sh
/usr/bin/python3 -I rust-agent/tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --rust-nvidia-test-bin /tmp/witchgrid-nvidia-check.zr2Fi9/target/debug/deps/inventory-bf640b48f058fa29
git diff --check
```

The source run passed 11 NVIDIA cases, the ordered disk batch and all 14 disk cases, and 15 hardware cases each at the existing stubbed boot and heartbeat boundaries. `nvidia_samples_match_pinned_source` passed with the actual NVIDIA observations. Use the absolute path reported by Cargo for the inventory integration test executable when rerunning with a different target directory.

Native command execution and collection, registration integration, packaged NVIDIA evidence, AMD and Metal inventory, and GPU workload or PID attribution remain open.

**Independent review, 2026-12-17.** Reviewed all eight changed/new files against the source probe. `reviews/witchgrid-nvidia-independent.{log,rc}` in the maintainer workspace records exit 0: `bash reviews/witchgrid-inventory-correction-independent.sh` passed fmt, strict offline clippy (including inventory target), Cargo tests, locked offline build, the source oracle and packaged OracleValidation (three tests). Then `env -i PATH=/usr/bin:/bin LANG=C python3 -I tests/run_inventory_source.py /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc --rust-nvidia-test-bin /home/nbeerbower/Projects/Witchgrid/rust-agent/target/debug/deps/inventory-bf640b48f058fa29` passed the 11 NVIDIA observations and Rust comparison, preserving the explicit unsupported-number cases rather than treating them as parity. Source checks also passed 15 boot plus 15 heartbeat cases and ordered disk plus 14 disk cases. No native GPU execution or registration activation. Latest-main trial merge was clean before this increment; merged-tree execution, packaged NVIDIA behavior and full runtime suite were not tested.

## Standalone Linux NVIDIA command adapter

**2026-12-17 · Gate 3 partial · working tree based on `8ce70e7`.** `inventory::linux::run_nvidia_smi` takes a trusted absolute executable path and passes the pinned two-argument query directly to it with `LC_ALL=C` and null stdin and stderr. It shares the nonblocking pipe setup with `df`. Capture accepts up to 65,536 bytes of UTF-8 stdout, with a two-second deadline for complete stdout and command exit. The adapter signals its dedicated process group before reaping the direct child, including when a descendant holds stdout open after the leader exits. The caller can parse the captured stdout and exit code through the existing parser. Missing executables, capture failure and unsuccessful commands yield empty GPU lists. Successful malformed or overflowing numeric samples still return typed errors. The base-auto index `010` and fractional temperature `45.8` still return `UnsupportedNumberFormat`. [Adapter](src/inventory/linux/nvidia.rs) · [Process fixtures](tests/inventory/nvidia_command.rs)

The shared corpus exercises the parser directly and through fake executables that enforce the exact query arguments. Process fixtures also check the exact output cap, overflow by one byte, termination of an active writer, a timeout after stdout closes, cleanup when a descendant inherits stdout, and direct child reaping. The pinned source run passed 11 NVIDIA cases and the Rust differential through both entry points. The same run passed the ordered disk batch, 14 disk cases, and 15 hardware cases each at the extracted boot and heartbeat boundaries. The runner used private HOME and TMPDIR, with `PATH=/usr/bin:/bin` for compilation and fixture-only PATHs for the source probes. [Oracle and compiler pins](#standalone-nvidia-csv-inventory)

From `rust-agent/`, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo clippy --offline --test inventory --test inventory_df -- -D warnings`, and `cargo test --offline` all exited 0 with private HOME and TMPDIR. Cargo passed 60 tests and left the NVIDIA differential and loopback hardware test opt-in. The source runner executed the NVIDIA differential separately and exited 0:

```sh
scratch=/tmp/witchgrid-nvidia-adapter.zEfZPs
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  /usr/bin/python3 -I tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --rust-nvidia-test-bin "$scratch/target/debug/deps/inventory-bf640b48f058fa29"
```

The adapter is standalone. Live GPU validation, registration and its collection failure policy, packaged NVIDIA evidence, AMD and Metal, and GPU PID attribution remain open. Cleanup targets members of the dedicated process group, which covers the tested inherited-stdout case.

## Injected NVIDIA hardware registration

**2026-12-17 · Gate 3 partial · working tree based on `5a623fc`.** The Linux test-only injector builds a complete CPU, RAM, disk and GPU snapshot for each registration request. It reuses the Linux CPU/RAM/disk collector and NVIDIA CSV parser. The ordered GPU list determines `hardware.role`, which the request builder copies to the top-level `role`. The sampler is compiled only into Linux tests. [Registration fixture](src/registration.rs)

The existing checksum-pinned v0.9.7 Hemlock source fixture ran the extracted boot and heartbeat code with its unmodified hardware probe. A private `nvidia-smi` checked the exact query and returned successful stdout. The new cases observed a boot with empty stdout and a boot with GPU indices `[7, 2]`. Two heartbeats returned `[7, 2]` followed by `[2, 7]` with changed free/used memory and temperatures for both cards. Each successful probe invoked the fake command once. Both Rust sequences use the same captured heartbeats and compare both role fields and the full hardware object against the actual Hemlock observations. The three existing CPU-only sequences still run. [Source runner](tests/run_inventory_source.py)

From `rust-agent/`, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo clippy --offline --test inventory --test inventory_df -- -D warnings`, and `cargo test --offline` passed with private HOME and TMPDIR and Rust 1.94.0. Cargo reported 60 passed and three opt-in tests. The additional `cargo clippy --offline --all-targets -- -D warnings` command failed on the existing `items_after_test_module` lint in `src/process.rs`. No lint allowance was added.

From the repository root, running the command below without the two test binary flags exited 0. It passed 15 existing cases each at boot and heartbeat, the ordered disk batch and all 14 disk cases, all 11 standalone NVIDIA cases, and the new two NVIDIA boot cases and two heartbeat posts. With both flags, all source checks passed again, the standalone Rust NVIDIA differential passed, and the socket-free Rust request-body comparison passed all five sequences. The sandbox denied the fake CP listener bind with `EPERM` before agent startup in all five loopback runs. Each loopback test executable invocation exited 101, and the combined runner exited 1. HTTP delivery and scheduling for these new sequences remain unverified.

```sh
scratch=/tmp/witchgrid-nvidia-registration.gP63uY
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  /usr/bin/python3 -I rust-agent/tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --rust-nvidia-test-bin "$scratch/target/debug/deps/inventory-bf640b48f058fa29" \
  --rust-test-bin "$scratch/target/debug/deps/witchgrid_rust_agent-4e74dbf457ccb61e"
```

**Next gate.** On a runner that permits loopback binds, build the tests and rerun the combined command with Cargo's absolute test executable paths. Confirm receipt at the fake CP of boot plus both heartbeats in each NVIDIA sequence, with both roles and the complete hardware object equal to the pinned observations. Native sampling, failure policy and unsupported numeric coercions, packaged hardware registration, other GPU vendors, PID attribution and real CP interoperability remain outside this slice.

### Independent NVIDIA registration verification

The subsequent unsandboxed, isolated review run supersedes the loopback blocker above: all five request-body and all five fake-CP sequences passed, including boot plus two changing NVIDIA heartbeats. `reviews/witchgrid-nvidia-registration-loopback.{log,rc}` records exit 0. Command from `rust-agent/`: `env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C /usr/bin/setsid --wait python3 -I tests/run_inventory_source.py /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc --rust-test-bin "$PWD/target/debug/deps/witchgrid_rust_agent-4e74dbf457ccb61e" --rust-nvidia-test-bin "$PWD/target/debug/deps/inventory-bf640b48f058fa29"`, with private `mktemp` scratch. Parser and fake NVIDIA command comparisons also passed.

`bash reviews/witchgrid-inventory-correction-independent.sh` independently passed fmt, strict default and inventory-target clippy, cargo test, locked offline build, source regressions and three packaged oracle validation tests (exit 0; `reviews/witchgrid-nvidia-registration-independent.log`). No full packaged runtime suite or merged-tree tests rerun. No native collector activation. The reported existing all-target lint remains open. Next bounded implementation gate: source-backed standalone Linux AMD inventory, fake inputs only; retain NVIDIA numeric gaps and collection failure decisions explicitly.

## Standalone AMD JSON inventory

**2026-12-17 · Gate 3 partial · working tree based on `573a276`.** The pure `inventory::amd::parse_amd_json` accepts injected `rocm-smi` stdout and status plus `start_index`. It emits the eight fields from v0.9.7 `agent/hardware.hml:99–171`. The AMD schema always emits a null `power_limit_w` and has no `used_mb` field. The parser follows top-level JSON member order using a local Serde visitor. A card key supplies its UUID, and numbering starts at the caller's index. It subtracts used bytes before dividing by 1,048,576, truncates the result, and clamps negative free MB to zero. Average package power takes precedence over current socket power. Edge temperature takes precedence over junction temperature and truncates fractional degrees. An absent or null series defaults to `?`. A series beginning with `0x` uses `AMD <SKU>` when SKU is available. [Parser](src/inventory/amd.rs)

The seven shared cases cover unsorted keys, nonzero starting index, all fields and fallbacks, empty stdout, an empty object, null, invalid JSON, a nonzero exit with valid JSON stdout and an unavailable command. The runner compiles and calls the unmodified `probe_gpus_amd` from the checksum-pinned v0.9.7 source with the pinned Hemlock compiler and runtime. A private fake executable asserts the exact argument vector and records each invocation. The unavailable-command case uses an empty private PATH. The runner checks source output against the fixtures and sends the actual observations to the Rust integration test. The AMD and NVIDIA differentials both passed, as did the existing ordered disk batch, 14 disk cases, 15 hardware cases each at the extracted boot and heartbeat boundaries, two successful NVIDIA boot cases and two changing NVIDIA heartbeat posts. [Shared cases](tests/fixtures/inventory_amd_cases.json) · [Source runner](tests/run_inventory_source.py) · [Existing checksum pins](#standalone-nvidia-csv-inventory)

The supported document is an object of card objects with unique member names. Supported readings are strings, null or absent. Byte counts use decimal i64 strings without leading zeroes, and sensors use finite decimal float strings. Duplicate JSON members, other document shapes or reading types, malformed numeric text, Hemlock-specific string coercion, and extreme values that require overflow or narrowing semantics remain outside the verified contract. Rust uses typed errors for unsupported selected readings and out-of-range conversions. The ordinary Cargo tests exercise a typed unsupported-reading error independently of the source differential.

All four Cargo commands below exited 0 with Cargo 1.94.0. The test suite passed 62 tests and left four opt-in tests ignored. The two parser differentials ran separately. The Cargo home contained a private copy of the offline registry cache and toolchain links for the Cargo subcommands.

```sh
scratch=/tmp/witchgrid-amd-cargo.DU478Y
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
export HOME="$scratch/home" TMPDIR="$scratch/tmp" CARGO_HOME="$scratch/cargo"
export CARGO_TARGET_DIR="$scratch/target" PATH=/usr/bin:/bin LANG=C
export RUSTC="$toolchain/rustc" RUSTDOC="$toolchain/rustdoc" RUSTFMT="$toolchain/rustfmt"
cd rust-agent
"$toolchain/cargo" fmt --check
"$toolchain/cargo" clippy --offline -- -D warnings
"$toolchain/cargo" clippy --offline --test inventory --test inventory_df -- -D warnings
"$toolchain/cargo" test --offline
```

The source differential exited 0 with this command from the repository root. The runner created its own private HOME and TMPDIR and used fixture-only PATHs for the probes.

```sh
scratch=/tmp/witchgrid-amd-oracle.Wtei80
inventory_test=/tmp/witchgrid-amd-cargo.DU478Y/target/debug/deps/inventory-bf640b48f058fa29
env -i HOME="$scratch" TMPDIR="$scratch" PATH=/usr/bin:/bin LANG=C python3 -I rust-agent/tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --rust-amd-test-bin "$inventory_test" --rust-nvidia-test-bin "$inventory_test"
```

The subsequent [standalone Linux AMD command adapter](#standalone-linux-amd-command-adapter) qualifies the fixed argv, capture bounds and child cleanup with private fakes.

Independent review passed on 2026-12-17: `bash reviews/witchgrid-inventory-correction-independent.sh` (workspace-relative review script) ran fmt, default and inventory-target strict clippy, all offline Cargo tests, locked offline build, source regressions and three packaged OracleValidation tests. `reviews/witchgrid-amd-parser-independent.{log,rc}` records exit 0. A separate isolated source run with `--rust-amd-test-bin` and `--rust-nvidia-test-bin` both pointing to the freshly built `target/debug/deps/inventory-bf640b48f058fa29` passed the seven AMD and eleven NVIDIA observations against Rust; `reviews/witchgrid-amd-parser-differential.{log,rc}` records exact command and exit 0. Reviewed all eight changed/new files; no oracle checksums or assertions weakened. No full packaged runtime suite, merged-tree tests, live hardware or native registration qualification in this slice. Trial merge of starting HEAD against fetched main bf54c6156 was clean.

## Standalone Linux AMD command adapter

**2026-12-17 · Gate 3 partial · working tree based on `53c17d3`.** `inventory::linux::run_rocm_smi` accepts a trusted absolute executable path and invokes it directly with `--showmeminfo vram --showproductname --showpower --showtemp --json`, matching v0.9.7 `probe_gpus_amd`. It shares NVIDIA's command capture with `LC_ALL=C`, null stdin and stderr, a 65,536-byte UTF-8 stdout limit, and a two-second deadline for stdout and process exit. Cleanup signals the dedicated process group before reaping the direct child. Unavailable captures and nonzero exits yield empty GPU lists through the existing parser. The caller supplies `start_index`, and the parser's typed errors and numeric policy still apply. [AMD adapter](src/inventory/linux/amd.rs) · [Shared capture](src/inventory/linux/gpu_command.rs)

Private fake executables assert the exact argv and test the exact stdout limit, overflow, active writer cleanup, invalid UTF-8, signal exit, stderr disposal, a timeout after stdout closes, and a timeout when a descendant holds stdout open. The seven existing AMD fixtures run through the parser and command adapter, including cards in non-sorted key order numbered from index 7, missing and failed commands, and empty or invalid responses. The source differential supplies fresh observations from the checksum-pinned compiler, runtime and v0.9.7 source to both Rust paths. [AMD process tests](tests/inventory/amd_command.rs) · [Source runner](tests/run_inventory_source.py)

Validation followed the isolation in `reviews/witchgrid-inventory-correction-independent.sh`, using a private HOME, TMPDIR, Cargo cache copy and target directory. The source runner used `PATH=/usr/bin:/bin` for compilation and fixture-only PATHs for the source probes. From `rust-agent/`:

```sh
cargo fmt --check
cargo clippy --offline -- -D warnings
cargo clippy --offline --test inventory --test inventory_df -- -D warnings
cargo test --offline
cargo build --offline --locked

scratch=/tmp/witchgrid-amd-command.ssMzWh
inventory_test="$scratch/target/debug/deps/inventory-bf640b48f058fa29"
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --rust-amd-test-bin "$inventory_test" --rust-nvidia-test-bin "$inventory_test"
```

All five Cargo commands and `git diff --check` exited 0. Cargo passed 68 tests and left four opt-in tests ignored. The source runner exited 0 after running both GPU differentials, with seven AMD and eleven NVIDIA cases matched. The existing source regressions passed the ordered disk batch and 14 disk cases, 15 hardware cases each at the extracted boot and heartbeat boundaries, and two NVIDIA boot cases plus two changing heartbeat posts.

The subsequent [mixed registration slice](#injected-mixed-nvidiaamd-hardware-registration) compares combined GPU order, AMD index offset and both role fields against the pinned source. This adapter slice covers standalone command execution with private fakes and the existing source regressions.

Independent review on 2026-12-17 passed `bash reviews/witchgrid-inventory-correction-independent.sh`: fmt, default and inventory-target strict clippy, all offline Cargo tests (68 passed, four opt-in ignored), locked offline build, source regressions and three packaged OracleValidation tests. Evidence: workspace `reviews/witchgrid-amd-adapter-independent.{log,rc}` (exit 0). A separate isolated run of `tests/run_inventory_source.py` with `--rust-amd-test-bin` and `--rust-nvidia-test-bin` both pointing to the freshly built `target/debug/deps/inventory-bf640b48f058fa29` passed both actual source comparisons (seven AMD, eleven NVIDIA); exact command and exit 0 are in `reviews/witchgrid-amd-adapter-differential.{log,rc}`. Reviewed all nine changed/new files; shared capture is the existing NVIDIA implementation parameterized by argv, and assertions/checksums are not weakened. Trial merge of starting HEAD with fetched main bf54c6156 was clean. No full packaged runtime suite, merged-tree test run, all-target clippy or live hardware qualification; the pre-existing all-target lint remains open.

## Injected mixed NVIDIA/AMD hardware registration

**2026-12-17 · Gate 3 partial · working tree based on `6d138cb`.** One successful sequence covers boot and two heartbeats from the extracted v0.9.7 registration code. The unmodified source hardware probe uses private GPU executables that check their argument vectors. Boot and the first heartbeat report NVIDIA indices `[7, 5]` followed by AMD `card10` and `card2` at indices `[2, 3]`. The second heartbeat reports NVIDIA index `7` with updated memory and temperature, followed by AMD `card2` and `card10` at indices `[1, 2]`. AMD `card2` also reports updated free memory and temperature. The source fixture checks one query per vendor per sample. [Source runner](tests/run_inventory_source.py)

The Linux test-only sampler runs the existing standalone NVIDIA and AMD adapters against private executables for each mixed snapshot. It appends AMD rows after NVIDIA rows and uses the current NVIDIA row count as AMD's `start_index`. The Rust request-body comparison matched the actual source observations for the complete hardware object, including GPU order and both `role` fields. Both roles were `"gpu"` throughout. The five existing CPU and NVIDIA request-body sequences also passed. [Registration fixture](src/registration.rs)

The source runner exited 0 with both standalone adapter flags and passed all prior source regressions, seven AMD and eleven NVIDIA differential cases, and the added mixed boot and two heartbeat observations. With the registration test binary supplied, all six Rust request-body sequences passed. Each fake loopback CP bind failed with `EPERM` before agent startup, so each loopback test exited 101 and the combined runner exited 1. Actual mixed HTTP delivery and heartbeat scheduling remain unverified. Native collection, packaged hardware registration and real CP interoperability remain open.

All four Cargo checks and `git diff --check` exited 0. Cargo passed 68 tests and left four opt-in tests for the source runner. Validation followed `witchgrid-inventory-correction-independent.sh` with private HOME and TMPDIR, a private copy of the offline Cargo registry, and a private Cargo target directory. From `rust-agent/`:

```sh
scratch=/tmp/witchgrid-mixed-cargo.HgiFBp
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/home/nbeerbower/.cargo/bin:/usr/bin:/bin LANG=C \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME=/home/nbeerbower/.rustup CARGO_TARGET_DIR="$scratch/target" \
  /usr/bin/setsid --wait /bin/bash -c '
cargo fmt --check
cargo clippy --offline -- -D warnings
cargo clippy --offline --test inventory --test inventory_df -- -D warnings
cargo test --offline
'

inventory_test="$scratch/target/debug/deps/inventory-bf640b48f058fa29"
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --rust-test-bin "$scratch/target/debug/deps/witchgrid_rust_agent-4e74dbf457ccb61e" \
  --rust-amd-test-bin "$inventory_test" --rust-nvidia-test-bin "$inventory_test"
```

The successful source and standalone adapter run used the same command with the `--rust-test-bin` line omitted.

Independent review on 2026-12-17 subsequently passed `bash reviews/witchgrid-mixed-gpu-independent.sh` (workspace evidence `.log`/`.rc`, exit 0): fmt, default strict clippy plus inventory and inventory_df targets, offline tests (68 passed, four opt-in ignored), locked build, source regressions, and three packaged OracleValidation tests. The full source runner used absolute paths to freshly built Cargo binaries and passed both GPU adapter differentials plus all six request-body and all six actual loopback sequences, including mixed boot and two changing heartbeats. This resolves the sandbox-only HTTP verification gap above; it is not real CP or native collection qualification. The first independent invocation used relative test paths and was correctly rejected; retained as `witchgrid-mixed-gpu-independent-first.log`, then corrected and rerun in full. Reviewed the four-file diff: only test injection and fixtures, source checksums and assertions preserved. Trial merge of starting HEAD with fetched main bf54c6156 was clean; no merged-tree tests or full packaged runtime suite this run.

## Standalone Linux GPU composition

**2026-12-17 · Gate 3 partial · working tree based on `dff4afc`.** [`inventory::linux::run_gpu_commands`](src/inventory/linux/gpus.rs) accepts two trusted absolute executable paths and runs the existing bounded NVIDIA and AMD adapters in order. The returned capture's `parse()` keeps each vendor's row order and wire fields, with AMD numbering starting at the current parsed NVIDIA count. It preserves each parser's typed errors. Only the [test injector](src/registration.rs) uses this helper for registration. Normal boot and heartbeat still omit hardware and role.

The [direct Rust comparison](tests/inventory.rs) reused the [source runner's](tests/run_inventory_source.py) actual mixed boot and heartbeat observations from checksum-pinned v0.9.7 source compiled with Hemlock 2.16.0. The full GPU arrays matched at all three samples. NVIDIA indices `[7, 5]` preceded AMD indices `[2, 3]` at boot and the first heartbeat. The second heartbeat had NVIDIA `[7]` followed by AMD `[1, 2]` in reversed card order. The private executables recorded exactly one NVIDIA query followed by one AMD query per sample.

From `rust-agent/` with Rust and Cargo 1.94.0, Python 3.10.12, private HOME and TMPDIR, a copied offline Cargo registry and a fresh target directory, these checks exited 0. Use the absolute inventory test executable printed by Cargo.

```sh
cargo fmt --check
cargo clippy --offline -- -D warnings
cargo clippy --offline --test inventory --test inventory_df -- -D warnings
cargo test --offline
inventory_test="$CARGO_TARGET_DIR/debug/deps/inventory-bf640b48f058fa29"
env -i HOME="$HOME" TMPDIR="$TMPDIR" PATH=/usr/bin:/bin LANG=C \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --rust-mixed-test-bin "$inventory_test" --rust-nvidia-test-bin "$inventory_test" \
  --rust-amd-test-bin "$inventory_test"
/usr/bin/python3 -I tests/hemlock_parity.py OracleValidation
git diff --check
```

Cargo passed 68 tests with five opt-in tests ignored. The source run passed all three GPU comparisons, including the 11 NVIDIA and seven AMD cases, and all existing disk and registration source checks. The three oracle path and checksum tests passed. A separate socket-free replay fed all six fresh source sequences to `injected_hardware_matches_source_in_request_body` and passed the complete hardware and role assertions. Independent review subsequently passed on 2026-12-17 (`witchgrid-composition-independent.log`/`.rc` in the review workspace, exit 0): `bash reviews/witchgrid-mixed-gpu-independent.sh`, followed by the source runner with all four absolute Rust test-binary flags, including `--rust-mixed-test-bin`. This reran fmt, default strict offline clippy plus inventory and inventory_df target checks, offline tests, locked build, and three packaged OracleValidation checks. Fresh pinned-source observations matched the direct composition helper, NVIDIA and AMD adapters, all six request-body sequences and all six actual loopback sequences. Private HOME/TMPDIR and sanitized environment were retained. Reviewed all seven changed files; no source checksum or existing assertion was weakened. Starting HEAD trial-merged cleanly with fetched main bf54c6156; merged-tree tests and the full packaged runtime suite were not run. The prior native code-agent process and children were absent; its final tool result was unavailable, so validation rests on the inspected diff and independent log, not its completion claim. Live sampling, packaged hardware registration and collection failure policy remain open.

## Standalone Linux CPU temperature acquisition

**2026-12-17 · Gate 3 partial · based on `ed4574800`.** [`inventory::linux::read_cpu_temp`](src/inventory/linux/cpu_temp.rs) takes an explicit absolute path to a trusted, static synthetic sysfs tree. It pairs `class/hwmon/hwmon*/name` with each `temp*_input` and `class/thermal/thermal_zone*/type` with `temp`. The existing `parse_cpu_temp` chooses the hottest plausible CPU-named reading across both classes, then the hottest plausible reading from either class if none qualifies. The range is 20–120 °C after truncating millidegrees.

The [Rust tests](tests/inventory_cpu_temp.rs) check fresh reads, skipped symlinks and the acquisition bounds. Attributes over 256 bytes are skipped. Scanning more than 1,024 directory entries across both classes, including unrelated entries, yields no sample. These limits apply to the Rust helper only. It uses ordinary directories and regular UTF-8 files. Real sysfs links, live sensor reads and nondecimal numeric coercions remain unverified.

The [focused runner](tests/run_inventory_source.py) checks the existing source, compiler and runtime hashes, then extracts v0.9.7 `probe_cpu_temp`. In a temporary copy it changes just the four `/sys/class/` prefixes to `class/` for the two existence checks and two globs. The probe runs in each fixture root with only `sh` and `cat` on PATH. The [nine trees](tests/fixtures/inventory_cpu_temp_cases.json) cover missing or incomplete sensors, glob filtering, all five preferred names, competing readings, invalid values, both range endpoints and fallback to a zone or board. Rust reads the same trees and compares with the fresh source observations. The [earlier registration tests](#injected-linux-cpu-temperature) still inject stdout.

From the repository root with Rust and Cargo 1.94.0 and Python 3.10.12, the verification commands below exited 0. The private directory came from `mktemp -d /tmp/witchgrid-temp-acquisition.XXXXXXXX`. Subdirectories `home`, `tmp` and `cargo` were created with mode 0700, and `cp -a /tmp/witchgrid-gpu-compose.g0Xbwzuz/cargo/registry "$scratch/cargo/"` supplied the offline cache. For a fresh run use the absolute test binary printed by Cargo.

```sh
cd rust-agent
scratch=/tmp/witchgrid-temp-acquisition.M5ilwB75
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  CARGO_HOME="$scratch/cargo" CARGO_TARGET_DIR="$scratch/target" \
  PATH="$toolchain:/usr/bin:/bin" LANG=C /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check
cargo clippy --offline -- -D warnings
cargo clippy --offline --test inventory_cpu_temp -- -D warnings
cargo test --offline'
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --cpu-temp-only "$scratch/target/debug/deps/inventory_cpu_temp-74b9c0d3038d3944"
git diff --check
```

Cargo passed 71 tests with six opt-in tests ignored. The focused oracle passed all nine source expectations and the opt-in Rust differential. Normal collection, boot and heartbeat remain unchanged. Native sampling, registration error handling, packaged hardware registration and real CP interoperability remain open. The broader registration and GPU source oracles and packaged runtime suite were outside this run.

## Synthetic sysfs class links

**2026-12-17 · Gate 3 partial · based on `c73d8af`.** The [standalone reader](src/inventory/linux/cpu_temp.rs) still requires an absolute, trusted, private fixture root that stays fixed during each call. In addition to ordinary directories, `class/hwmon/hwmon*` and `class/thermal/thermal_zone*` can each be one relative link of up to 1,024 bytes to `../../devices/...`. The reader checks the ordinary link's size before reading its target, then walks from the root through real directories only. It skips absolute targets, further `..` components, nested links, loops, missing targets and linked attributes. This assumes an ordinary static filesystem and offers no protection against concurrent replacement.

The shared 1,024-entry scan budget includes unrelated entries and counts each hwmon alias's children again. Overflow discards the sample. Regular UTF-8 attributes still have a 256-byte limit with one extra byte read to detect overflow. [Rust-only tests](tests/inventory_cpu_temp.rs) cover those bounds, redirects and traversal into a fabricated sibling, invalid links and fallback. The shell has no such containment guarantee.

The [source runner](tests/run_inventory_source.py) now builds the device files before creating class links. It retains all checksum, source relocation, stderr and result checks. The pinned v0.9.7 probe, built with Hemlock 2.16.0 and run with real `sh` and `cat`, produced 63 °C for linked platform hwmon, 66 °C for a CPU zone competing with PCI hwmon and 52 °C for thermal fallback with a dangling link and an implausible reading. Before the reader change, the first new Rust comparison failed at 96 °C versus 63 °C. Afterward all [12 trees](tests/fixtures/inventory_cpu_temp_cases.json) matched.

Verification used Rust and Cargo 1.94.0 and Python 3.10.12. From the repository root, setup printed `/tmp/witchgrid-temp-links.fG11jIKi`. For a repeat run keep the new scratch path and use the test binary printed by Cargo.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-temp-links.XXXXXXXX)
printf '%s\n' "$scratch"
mkdir -m 700 "$scratch"/{home,tmp,cargo,rustup}
cp -a /tmp/witchgrid-temp-acquisition.M5ilwB75/cargo/registry "$scratch/cargo/"
cd rust-agent
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" CARGO_TARGET_DIR="$scratch/target" \
  PATH="$toolchain:/usr/bin:/bin" LANG=C /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check
cargo clippy --offline -- -D warnings
cargo clippy --offline --test inventory_cpu_temp -- -D warnings
cargo test --offline
/usr/bin/python3 -I tests/run_inventory_source.py \
  /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc \
  --cpu-temp-only "$CARGO_TARGET_DIR/debug/deps/inventory_cpu_temp-74b9c0d3038d3944"'
git diff --check
```

All final checks exited 0 with no sandbox blocks. Cargo passed 74 tests and ignored six opt-in tests. The focused runner then passed the 12 source expectations and the opt-in Rust CPU differential on those same trees. Only fabricated trees were used. Runtime sampling and collection failure policy are unchanged. Live sysfs qualification, hardware registration and real CP interoperability remain open.

Independent review on 2026-12-17 passed `bash reviews/witchgrid-inventory-correction-independent.sh`, followed by strict clippy for `inventory_cpu_temp` and the focused source runner with the absolute freshly built CPU test binary. Workspace evidence: `witchgrid-cpu-links-independent.log` and `.rc` (0). This reran fmt, default strict offline clippy plus inventory/CPU targets, offline tests, locked build, broader hardware/disk/GPU source expectations, three packaged OracleValidation tests and all 12 direct CPU acquisition differentials, with private HOME/TMPDIR and sanitized environment. Broader Rust registration/GPU comparisons, the full packaged runtime suite, all-target lint and merged-tree tests were not rerun. Reviewed all six changed files; source checksums and assertions were preserved. Starting HEAD c73d8af39 trial-merged cleanly against fetched main bf54c6156. No live collection or runtime integration is claimed.

## Linked sysfs registration

**2026-12-17 · Gate 3 partial · based on `391fb163c`.** The existing Linux [registration test sampler](src/registration.rs) calls [`read_cpu_temp`](src/inventory/linux/cpu_temp.rs) inside each request when the sample names a private sysfs root. It rejects simultaneous sensor stdout. The earlier stdout fixtures remain separate. Normal registration still omits hardware and role.

The [source runner](tests/run_inventory_source.py) builds the same [linked trees](tests/fixtures/inventory_cpu_temp_cases.json) as the direct CPU differential. It verifies the existing compiler, runtime and v0.9.7 source hashes and compiles the unchanged hardware module with the extracted boot and heartbeat code. The [stat wrapper](tests/inventory_registration_syscalls.c) maps the two class directory checks to the current tree. A private `sh` wrapper relocates only the two `/sys/class/` prefixes in the source command and executes it with `/bin/sh` and `cat` in that tree. The runner checks one shell probe per tree in order, three distinct readings and each complete source event. No sensor stdout is supplied to either implementation for this sequence.

| Sample | Tree | °C | Cores | Disk rows |
| --- | --- | ---: | ---: | ---: |
| Boot | `linked-platform-hwmon` | 63 | 8 | 3 |
| First heartbeat | `linked-cpu-zone-beats-pci-hwmon` | 66 | 7 | 1 |
| Second heartbeat | `linked-zone-fallback` | 52 | 8 | 3 |

Hemlock's fixture captures the serialized POST at its existing transport stub. Rust matched the observed complete `hardware` and top-level `role` in both the request builder and all three HTTP POSTs received at the fake loopback CP. Both roles were `"cpu"` throughout, with `gpus: []`. The source fixture runs boot separately from its two-tick loop. Rust runs boot and both one-second heartbeats in one agent instance.

From `rust-agent/` with Rust and Cargo 1.94.0, Python 3.10.12 and pinned Hemlock 2.16.0, the private scratch path was `/tmp/witchgrid-temp-registration.q46ibori`. For a repeat run use the fresh absolute test paths printed by Cargo.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-temp-registration.XXXXXXXX)
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /tmp/witchgrid-temp-links.fG11jIKi/cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" CARGO_TARGET_DIR="$scratch/target" \
  PATH="$toolchain:/usr/bin:/bin" LANG=C /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check
cargo clippy --offline -- -D warnings
cargo clippy --offline --test inventory_cpu_temp -- -D warnings
cargo test --offline'

inventory_source() {
  env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
    /usr/bin/setsid --wait /usr/bin/python3 -I tests/run_inventory_source.py \
    /tmp/witchgrid-extremes-source.YjovUY/hemlock/hemlockc "$@"
}
inventory_source --cpu-temp-only "$scratch/target/debug/deps/inventory_cpu_temp-74b9c0d3038d3944"
inventory_source --cpu-temp-registration-only
inventory_source
inventory_source --cpu-temp-registration-only \
  --rust-test-bin "$scratch/target/debug/deps/witchgrid_rust_agent-4e74dbf457ccb61e"
git diff --check
```

Formatting, both Clippy commands, Cargo tests (74 passed, six opt-in ignored), the 12 direct tree comparisons and `git diff --check` passed. The source-only runs passed the linked sequence and the existing hardware, disk and fake GPU expectations. The first combined registration run passed the body check, then the sandbox denied `TcpListener::bind("127.0.0.1:0")` at `src/registration.rs:301` with `EPERM` (OS error 1, Rust test exit 101, runner exit 1). The approved retry outside the sandbox passed, as did the final run with the distinct-reading assertion (exit 0). No shared configuration changed.

**Next gate.** Decide how registration should handle CPU narrowing and typed collection errors before enabling native sampling. This run used only private state and synthetic sensors. Live sysfs, real CP interoperability, the other Rust registration sequences, the packaged runtime suite and merged-tree tests were outside this verification.

Independent publication review on 2026-12-17 reviewed all five changed files and reran `bash reviews/witchgrid-inventory-correction-independent.sh` (fmt, strict offline clippy including the inventory target, offline Cargo tests, locked offline build, broader pinned source expectations and three packaged OracleValidation tests), then the focused source runner `--cpu-temp-registration-only --rust-test-bin` with the freshly built absolute agent test binary under private HOME/TMPDIR and sanitized environment. Both completed with exit 0; workspace logs and rc files: `reviews/witchgrid-linked-publication-check.*` and `reviews/witchgrid-linked-publication-focused.*`. The source shell and Rust independently read 63, 66 and 52 C; complete hardware/role request-body and real loopback comparisons passed. No assertions or pinned hashes were weakened. Starting HEAD 391fb163c trial-merged cleanly against fetched main bf54c6156. Direct CPU differentials, other Rust registration/GPU sequences, all-target lint, the full packaged runtime suite and merged-tree tests were not rerun in this publication review. Runtime sampling remains disabled.

## Agent healthz HTTP dispatch

**2026-12-17 · Gate 3 partial · based on `272b03e70`.** [HealthzRelease](tests/hemlock_parity.py) ran against the packaged v0.9.7 Linux x86-64 agent (SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`) and the [Rust agent](src/main.rs) on private loopback ports. The fixture verifies the copy before execution, uses temporary HOME, data and declarations, and receives registration at a fake CP. The new test gives both agents an empty executable search directory. It sends HTTP/1.1 requests without a Connection header and reads through EOF. The usual helper requests closure and hides any HEAD response bytes.

| Request with a secret configured | Packaged v0.9.7 | Rust before this change |
| --- | --- | --- |
| `GET /healthz` with a valid bearer | 200 OK, `{"status":"ok"}`, closes | Same status and body, stays open |
| GET with `?` alone, `?probe=1` or `?token=<digest>` and respectively absent, wrong or valid bearer | 404 Not Found, `{"error":"not found"}` | 200 OK |
| `HEAD /healthz` | 404 with the 21-byte JSON error on the wire | 200, length 15, no body |
| POST, PUT, DELETE, PATCH, OPTIONS or lowercase `get` on `/healthz` | Same 404 JSON error | Empty 405 with `Allow: GET,HEAD` |

The [health handler](src/main.rs) now returns 200 only for bare `GET /healthz`. Even a trailing `?` produces 404. Both outcomes send `Connection: close`. Tests pin the status line, `application/json`, length 15 or 21, the full set of header names (no `Allow` or `WWW-Authenticate`), response bytes and EOF. The two existing auth tests cover unset and empty secrets and public GET with absent and incorrect credentials. **Two differences remain** and have explicit per-engine assertions. Hyper adds a `Date` header and Axum suppresses the HEAD body while retaining the 404 and length 21. Other routes, shared HTTP handling, inventory and sampling policy are unchanged.

The sandbox denied the initial fake CP socket with `PermissionError: [Errno 1] Operation not permitted` before startup. The approved loopback runs used the same isolated fixtures without changing sandbox configuration. Before the fix, `OracleValidation HealthzRelease` passed the oracle checks and all Hemlock cases, then reported 11 Rust subtest failures (exit 1). Afterward it passed all four tests (1.132 s, exit 0). The final focused run below passed six tests in 4.522 s (exit 0). Formatting, strict offline Clippy, Cargo tests (74 passed, six opt-in ignored), the locked build and `git diff --check` passed. The tested Rust debug binary had SHA-256 `1785ff9f8945da02beeb9e11527791bbc00fa92bfb361726a6dc8a8236fa16ad`.

From `rust-agent/` with Rust and Cargo 1.94.0 and Python 3.10.12, repeat with a fresh private directory and loopback access.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-healthz.XXXXXXXX)
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check
cargo clippy --offline -- -D warnings
cargo test --offline
cargo build --offline --locked'
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation HealthzRelease \
  InboundAuthRelease.test_public_health_and_protected_dispatch \
  InboundAuthRelease.test_unset_and_empty_leave_reads_and_writes_open
git diff --check
```

**Next gate.** Review the HEAD body and `Date` differences before claiming full health wire parity. The full packaged suite and merged-tree tests were outside this run. The previously reported clean trial merge with `bf54c6156` covers the starting commit only.

Independent publication review on 2026-12-17 inspected all four changed files and the prior independent exit-0 log, then reran `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (74 passed, six opt-in ignored), `cargo build --offline --locked`, and the six focused Python tests above under sanitized private HOME/TMPDIR with the checksum-pinned packaged oracle. All passed (Python: 4.986 s); `git diff --check` passed. Commands, output and exit 0 are saved in workspace `reviews/witchgrid-healthz-publication.{log,rc}`. No existing assertions were weakened. Both wire differences remain explicitly unapproved. Full packaged regression, all-target lint and merged-tree execution were not rerun.

## Agent settings HTTP dispatch

Independent review on 2026-12-17 inspected the route, test and documentation diffs and reran `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline`, and `cargo build --offline --locked`, all exit 0. Under private HOME/TMPDIR, checksum-pinned packaged `OracleValidation SettingsDispatchRelease SettingsHandoffRelease InboundAuthRelease HealthzRelease` passed all 13 tests in 25.464 s. Workspace evidence: `reviews/witchgrid-settings-dispatch-independent.{log,rc}`. Existing mismatch assertions were tightened to common 404 expectations, not weakened. Full packaged regression and merged-tree execution remain unrun; HEAD/Date/401 reason-phrase differences remain unapproved.

**2026-12-17 · Gate 3 partial · based on `139fa3ac0`.** Before edits, a raw HTTP/1.1 probe compared Rust with packaged v0.9.7 Linux x86-64 (SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`). Hemlock matched only bare GET and PUT, then checked auth. Even an empty query returned JSON 404 without a challenge. Rust returned 401 or reached the handler, including a query PUT that changed the private SQLite value with auth off or a valid bearer. HEAD reached GET or auth. Other tested method misses gave 405 with `Allow`. Rust also left connections open.

[SettingsDispatchRelease](tests/hemlock_parity.py) checks unset, empty and enabled secrets, bare 200 reads and writes, challenged 401s, empty and populated queries, bearer and body credentials, a malformed query PUT and eight method misses. It checks status lines, headers, bytes, EOF, GET readback and stored `false`. [The route](src/main.rs) now rejects misses before auth and JSON extraction, returns `{"error":"not found"}` without `Allow` or a challenge, and closes each settings connection. The two existing auth cases now require 404 from both agents. Payload handling and persistence are unchanged. On a fresh database Hemlock seeds `true` and Rust defaults to true without a row.

**Unapproved wire differences.** Hemlock sends 21 error bytes on HEAD. Rust keeps the length but suppresses the body, adds Hyper's `Date` and sends `401 Unauthorized` where Hemlock sends `401 OK`. No global transport changes. The full packaged suite was outside this run.

The sandbox denied the initial fake CP socket (`EPERM`) before startup. Approved loopback runs used private temporary state and checksum-verified copies. Before the Rust change, `OracleValidation SettingsDispatchRelease` passed all Hemlock cases and failed three Rust subtests on missing `Connection: close` (exit 1). The same command then passed all four tests in 3.397 s. The focused run below passed 12 tests in 24.307 s, including both handoffs and all six inbound auth tests. Formatting, strict Clippy, offline tests (74 passed, six opt-in ignored), locked build and diff check all exited 0.

The verification commands ran from `rust-agent/` with Rust and Cargo 1.94.0 and Python 3.10.12.

```bash
umask 077
scratch=$(mktemp -d /tmp/witchgrid-settings.XXXXXXXX)
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation SettingsDispatchRelease SettingsHandoffRelease InboundAuthRelease
git diff --check
```

## Agent port_check HTTP dispatch

Independent publication review on 2026-12-17 inspected all four changed files and the packaged reference dispatch, plus before/after bind traces. Reran `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (74 passed, six opt-in ignored), and `cargo build --offline --locked`, all exit 0. In private HOME/TMPDIR, checksum-pinned `OracleValidation PortCheckRelease SettingsDispatchRelease InboundAuthRelease HealthzRelease` passed 16 tests in 26.641 s. Evidence: workspace `reviews/witchgrid-port-dispatch-independent.{log,rc}`. Existing settings assertions were extracted unchanged to the shared helper; port assertions remain intact. Full packaged regression and merged-tree runtime checks remain unrun.

**2026-12-17 · Gate 3 partial · clean starting HEAD `7a27fc750`.** The [v0.9.7 dispatcher](../agent/http_server.hml#L161) compares the method and full request target before calling auth. The [port handler](../agent/agent.hml#L980) registers only `POST /port_check`. [PortCheckRelease.test_exact_post_and_target_before_auth](tests/hemlock_parity.py) compared the checksum-pinned packaged Linux x86-64 agent (SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`) with Rust using private HOME, data, declarations, an empty agent PATH directory and a fake loopback CP. Each agent received 75 HTTP/1.1 requests across unset, empty and enabled secrets.

| Cases per agent | Packaged v0.9.7 and corrected Rust | Rust before the fix |
| --- | --- | --- |
| Nine bare POSTs | The agent's own port returns 200 with `available:false` when auth is off or a bearer or body token succeeds. Malformed JSON after authorization gives 400. Missing credentials or a wrong bearer without a valid fallback give 401 with `WWW-Authenticate: Bearer realm="witchgrid"`, even for malformed JSON. | Same statuses, missing `Connection: close` |
| 18 POSTs with trailing `?`, `?probe=1` or `?token=<digest>` | 404 even with valid credentials, a body token following a wrong bearer, or malformed JSON | Twelve 200s, three 400s and three 401s |
| 48 requests using GET, HEAD, PUT, DELETE, PATCH, OPTIONS, TRACE or lowercase `post`, with and without a bearer | 404 | 405 |

[The Rust route](src/main.rs) reuses the settings guard and JSON fallback. Only the explicit POST branch has auth. The outer guard rejects queries before auth and the `Bytes` extractor. Method misses also bypass the handler. The shared wire assertions check the status line, complete header names, JSON type, length, bytes and EOF without requesting closure. Misses return `{"error":"not found"}` with neither `Allow` nor a challenge. No change to port conversion, the bind probe, settings behavior or global transport.

**Unapproved wire differences remain open.** Hemlock sends the 21-byte 404 body on HEAD. Rust advertises length 21 and suppresses the bytes. Hyper adds `Date` and sends `401 Unauthorized` where Hemlock sends `401 OK`.

The sandbox denied the fake CP socket with `EPERM` before startup. The approved private loopback retry passed the oracle checks and every Hemlock case, then failed 75 Rust subtests (exit 1). A separate `strace` run reproduced those failures. Counting wildcard binds to each occupied agent port in unset, empty and enabled order gave **1, 1, 2** for Hemlock and **6, 6, 4** for the original Rust binary. After the change both produced **1, 1, 2**, exactly the four successful bare POSTs per engine, with no extra binds for misses. The traced run passed four tests in 3.775 s. The final untraced run passed all nine tests in 11.327 s, including the four existing port tests and the settings regression. Formatting, strict offline Clippy, Cargo tests (74 passed, six opt-in ignored), locked build and diff check all exited 0. Rust debug binary SHA-256 changed from `2109695783c2b96fa9563b14d170d48e4fe2c0df085089fe81f4f65c77f781f1` to `6e59df2eb68c1d199f00336d168ae9c4414626d146074825251159ecad2bbf0c`. Full packaged and merged-tree runs were outside this milestone.

Commands ran from `rust-agent/` on Linux `7.2.10-sabre+` with Rust and Cargo 1.94.0, Python 3.10.12 and strace 5.16. The fixture verifies its private copy before execution.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-port-dispatch.XXXXXXXX)
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
```

Before the Rust edit, build the original binary and run the new regression. The final command here is expected to fail on the original binary.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'rustc -V && cargo -V && /usr/bin/python3 -V && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation PortCheckRelease.test_exact_post_and_target_before_auth
```

After the Rust edit, run the checks and focused packaged suite.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
git diff --check
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation PortCheckRelease SettingsDispatchRelease
```

For the separate bind measurements, run this block once per build, setting `phase=before` for the original and `phase=after` for the corrected binary. The first invocation preserves the expected failure exit.

```bash
phase=after
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/strace -f -qq -e trace=bind -o "$scratch/$phase.bind" \
  /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation PortCheckRelease.test_exact_post_and_target_before_auth >"$scratch/$phase.log" 2>&1 || { result=$?; tail -4 "$scratch/$phase.log"; exit "$result"; }
tail -4 "$scratch/$phase.log"
```

Count the probes by port in fixture order, Hemlock first and Rust second.

```bash
for phase in before after; do
  grep -F 'inet_addr("0.0.0.0")' "$scratch/$phase.bind" | cut -d'(' -f3 | cut -d')' -f1 | uniq -c
done
```

## Agent local-services HTTP dispatch

**2026-12-17 · Gate 3 partial · starting HEAD `00e7f490d`.** The [v0.9.7 dispatcher](../agent/http_server.hml#L161) compares the method and full target before auth. The [declaration route](../agent/agent.hml#L875) registers only `GET /local-services`. [LocalServicesDispatchRelease](tests/hemlock_parity.py) sent 78 raw HTTP/1.1 requests per engine against the packaged Linux x86-64 agent (SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`) and Rust. Each run used a checksum-verified private copy, temporary HOME, data and declarations, an empty agent PATH directory and a fake loopback CP. The fixture wrote one valid `fake.json` after boot to exclude registration reads.

| Requests per agent across unset, empty and enabled secrets | Packaged v0.9.7 and corrected Rust | Original Rust |
| --- | --- | --- |
| 12 bare GETs | All four cases return 200 with auth off. With auth enabled, a valid bearer or valid JSON `_auth_token` after a wrong bearer returns 200. Missing or wrong bearer alone returns 401 with `WWW-Authenticate: Bearer realm="witchgrid"`. | Same statuses, missing `Connection: close` |
| 18 GETs with `?`, `?probe=1` or `?token=<digest>` | 404 even with a valid bearer or body token | Fifteen 200s and three 401s |
| Six HEADs with and without a bearer | 404 | Five 200s and one 401 |
| 42 POST, PUT, DELETE, PATCH, OPTIONS, TRACE and lowercase `get` requests with and without a bearer | 404 | 405 |

[The Rust route](src/main.rs) now uses the existing `exact_dispatch` guard around the protected GET and the existing JSON fallback for other methods. Misses bypass auth and listing. The shared wire helper checks the status line, complete header names, JSON type, length, response bytes and EOF without requesting closure. All misses have the `{"error":"not found"}` response with no challenge or `Allow`. **Open wire differences** remain explicit in the tests. Hemlock sends 21 bytes on HEAD while Rust keeps the length and suppresses the bytes. Hyper adds `Date` and sends `401 Unauthorized` where Hemlock sends `401 OK`. The successful fixture listing has the same fields and values, with Hemlock preserving field order and Rust sorting object keys. Declaration handling, listing, other routes and shared transport are unchanged.

The sandbox denied the fake CP socket with `EPERM` before agent startup. The approved loopback retry passed the three oracle checks and all Hemlock cases, then failed 78 Rust subtests (3.396 s, exit 1). The baseline trace reproduced those failures (3.843 s). In unset, empty and enabled order, read-only opens of the private declaration were **4, 4, 2** for Hemlock and **12, 12, 6** for Rust. After the change both agents opened it **4, 4, 2** times, matching only the successful bare GETs. The first corrected trace logged four passes but its shell wrapper returned 1. A direct rerun under `set -e` confirmed the counts and passed all four tests in 3.835 s (exit 0). The untraced focused suite passed all nine tests in 14.727 s (exit 0). Formatting, strict Clippy, offline Cargo tests (74 passed, six opt-in ignored), the locked build and `git diff --check` passed. The Rust debug binary SHA-256 changed from `3264cc2403752e7dac1e18957206f1ed8525540ee343f52afc6fabee2ca02669` to `e29ecbe165a6354d91e0598bd62d82988a3dfbac7f1835118f3b95139679a12c`.

Commands ran from `rust-agent/` on Linux `7.2.10-sabre+` with Rust and Cargo 1.94.0, Python 3.10.12 and strace 5.16. The private scratch directory for this run was `/tmp/witchgrid-local-dispatch.5leo4Kl7`.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-local-dispatch.XXXXXXXX)
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$oracle"
```

With the new test and the original Rust route, the two Python runs below each exit 1. Run them separately with the same scratch directory.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'rustc -V && cargo -V && /usr/bin/python3 -V && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation LocalServicesDispatchRelease >"$scratch/before.log" 2>&1
```

```bash
phase=before
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/strace -f -qq -e trace=openat -o "$scratch/$phase.open" \
  /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation LocalServicesDispatchRelease \
  >"$scratch/$phase-traced.log" 2>&1
```

After the route edit, run the Cargo checks, compare opens in fixture order (Hemlock first, Rust second), then run the focused regressions.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
git diff --check
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/strace -f -qq -e trace=openat -o "$scratch/verified.open" \
  /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation LocalServicesDispatchRelease
for phase in before verified; do
  grep -F '/declarations/fake.json", O_RDONLY' "$scratch/$phase.open" | cut -d'"' -f2 | uniq -c
done
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation LocalServicesDispatchRelease \
  PortCheckRelease.test_exact_post_and_target_before_auth SettingsDispatchRelease HealthzRelease \
  InboundAuthRelease.test_public_health_and_protected_dispatch \
  InboundAuthRelease.test_unset_and_empty_leave_reads_and_writes_open
```

**Independent review.** The supervisor reviewed the four-file diff, exact Hemlock route/dispatch and before/verified declaration-open traces (Hemlock 4/4/2; Rust before 12/12/6, after 4/4/2). Independent `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` and `cargo build --offline --locked` passed. The sanitized packaged command above expanded to `OracleValidation LocalServicesDispatchRelease PortCheckRelease SettingsDispatchRelease InboundAuthRelease HealthzRelease` passed all 17 tests in 30.057 s, exit 0. Durable log and exit status: supervisor workspace `reviews/witchgrid-local-dispatch-independent.{log,rc}`. No full-suite or merged-tree runtime claim.

**Next bounded route.** Compare exact GET and POST dispatch on `/services` before auth and write extraction, using an empty private service table and payloads that cannot launch a worker. The existing inbound auth test records Hemlock 404 versus Rust 401 on unauthenticated `GET /services?token=…`. Leave service creation and listing semantics for separate work. Full packaged regression and merged-tree tests were outside this run.

## Agent services HTTP dispatch

**2026-12-17 · Gate 3 partial · clean starting HEAD `30f8ba194`.** The [v0.9.7 routes](../agent/agent.hml#L838) register GET and POST on `/services`. The [dispatcher](../agent/http_server.hml#L161) matches the method and full request target before calling auth. [ServicesDispatchRelease](tests/hemlock_parity.py) sent 112 raw HTTP/1.1 requests per engine across unset, empty and enabled secrets. Each fixture used temporary HOME, data, empty declarations, an empty agent PATH directory and a fake loopback CP. The fixture verified the private Linux x86-64 v0.9.7 copy against SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb` before execution.

| Requests per engine | Packaged v0.9.7 and corrected Rust | Rust before the change |
| --- | --- | --- |
| 12 bare GETs | Ten 200s with `[]`, two challenged 401s | Same statuses, missing `Connection: close` |
| 13 bare POSTs | Ten 400s for an empty profile, three challenged 401s including malformed JSON with a wrong bearer | Same statuses, missing `Connection: close` |
| 18 GETs with a query | 404 | Fifteen 200s, three 401s |
| 21 POSTs with a query, including malformed JSON with a valid bearer | 404 | Eighteen 400s, three 401s |
| Six HEADs | 404 | Five 200s, one 401 |
| 42 PUT, DELETE, PATCH, OPTIONS, TRACE, lowercase `get` or `post` requests | 404 | 405 |

For each bare method the four credential cases were missing bearer, wrong bearer, valid bearer and a valid JSON `_auth_token` after a wrong bearer. Only the first two were denied with auth enabled. The shared raw helper checks the status line, header names, JSON type, length, challenge on 401, body bytes and EOF without requesting closure. All misses, including a trailing `?`, `?probe=1` and `?token=<digest>`, return `{"error":"not found"}` without `Allow` or a challenge, subject to the HEAD body difference below. The existing `InboundAuthRelease` test now requires 404 and those exact bytes for both the raw secret and its digest in the GET query, retaining its privacy and absent-challenge checks. This supersedes the earlier Rust 401 observation.

[Only the Rust `/services` route](src/main.rs#L203) changed. It now uses the existing `exact_dispatch` guard outside the protected GET and POST branches and `route_miss` for other methods. The test uses `{"profile":{}}` with or without a body token, or incomplete JSON. None can launch a worker. Read-only SQLite checks found zero service rows and zero Rust identities before and after each matrix, with no worker markers.

**Open differences.** The [release create handler](../agent/services.hml#L2184) returns `{"error":"profile+model required (CP must inline profile object since v0.7)"}` for the empty profile. Rust returns `{"error":"unsupported engine; only binary 'local' is implemented"}`. Each 400 body is pinned separately. Hemlock sends the 21-byte JSON error on HEAD and uses `401 OK`. Rust advertises length 21 but suppresses the HEAD body, adds Hyper's `Date` and uses `401 Unauthorized`. These differences remain unapproved. Listing, creation, other routes and global transport are unchanged.

### Verification

From `rust-agent/` on Linux `7.2.10-sabre+`, Rust and Cargo 1.94.0 and Python 3.10.12, the private scratch directory was `/tmp/witchgrid-services-dispatch.2ekzuKa7`. Setup and the original locked build exited 0. The original Rust debug binary had SHA-256 `815d87804d4738877b8eb743cd138ae921afa65e20c327d3b7fc6f40acdd3654`.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-services-dispatch.XXXXXXXX)
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$oracle"
printf '%s\n' "$scratch"
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'rustc -V && cargo -V && /usr/bin/python3 -V && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
```

With the new tests and original Rust route, the sandbox passed all three oracle checks but denied the fake CP socket before agent startup (`EPERM`, six subtest errors, 0.060 s, exit 1). The approved loopback retry used the same command with output redirected to `"$scratch/before.log"`. All Hemlock cases passed and 112 Rust subtests failed as detailed above (3.397 s, exit 1).

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation ServicesDispatchRelease
```

After the route edit, the first `cargo fmt --check` requested a line wrap (exit 1). Formatting, the repeated check, strict offline Clippy, Cargo tests (74 passed, six opt-in ignored), the locked build and `git diff --check` then exited 0. The corrected Rust debug binary had SHA-256 `fb2b7bf84f0a842bf8fed02cd8e81f966fa7519c259d80c4e224296a0da923a1`. The focused packaged run with approved loopback access passed all 11 tests in 20.836 s (exit 0).

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt'
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
git diff --check
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation ServicesDispatchRelease \
  InboundAuthRelease.test_public_health_and_protected_dispatch \
  InboundAuthRelease.test_unset_and_empty_leave_reads_and_writes_open \
  InboundAuthRelease.test_body_fallback_and_write_admission \
  LocalServicesDispatchRelease PortCheckRelease.test_exact_post_and_target_before_auth \
  SettingsDispatchRelease HealthzRelease
```

The full packaged suite and merged-tree runtime tests were outside this run. The prior clean trial merge with `bf54c6156` covers the starting commit only. **Next bounded route.** Compare `POST /services/stop` method and query dispatch before auth using an empty private table and no live service IDs. Stop behavior and the outstanding service list/create differences remain separate work.

## Agent stop HTTP dispatch

**2026-12-17 · Gate 3 partial · clean starting HEAD `1d6e1c5b3`.** The [v0.9.7 route](../agent/agent.hml#L840) registers only `POST /services/stop`. The [dispatcher](../agent/http_server.hml#L161) checks the method and full target before auth. The [Rust route](src/main.rs#L213) now uses the existing `exact_dispatch` guard outside the protected POST and `route_miss` for other methods. The stop handler, supervisor, shared auth and transport are unchanged.

[StopDispatchRelease](tests/hemlock_parity.py) shares the empty-table fixture and raw HTTP/1.1 assertions with `ServicesDispatchRelease`. Each agent ran once per secret mode (unset, empty, enabled) with private temporary HOME and state, empty declarations and PATH directory, and a fake loopback CP. Read-only SQLite checks found zero services and, on Rust, zero local identities before and after every matrix. There were no worker markers. All complete stop payloads used ID `nonexistent`.

| Requests per agent | Packaged v0.9.7 and corrected Rust | Original Rust |
| --- | --- | --- |
| 16 bare POSTs | 12 unknown-ID 404s and four challenged 401s | Same statuses, missing `Connection: close` |
| 21 POSTs with a query | 21 route 404s | 15 responses with 404 and no `Connection: close`, three 401s and three 400s |
| 48 GET, HEAD, PUT, DELETE, PATCH, OPTIONS, TRACE or lowercase `post` requests | 48 route 404s | 48 responses with 405 |

With auth enabled, a valid bearer or a valid body `_auth_token` after a wrong bearer admitted the bare request. Missing credentials, a wrong bearer, a wrong body token and malformed JSON with a wrong bearer returned 401 with `WWW-Authenticate: Bearer realm="witchgrid"`. The last case checks that auth precedes write extraction. A trailing `?`, `?probe=1` and `?token=<digest>` missed the route. A valid bearer with malformed JSON and a trailing `?` also returned 404. This distinguishes a query miss from body parsing even though Hemlock uses the same 404 body for a route miss and an unknown ID. The tests check status lines, complete header names, JSON type, byte length, body and EOF without requesting close. Misses have neither `Allow` nor a challenge.

**Open differences.** The [packaged unknown-ID response](../agent/services.hml#L2268) is `{"error":"not found"}`. [Rust](src/supervisor.rs#L538) returns `{"error":"local service not found"}` for a dispatched unknown ID. The test pins each separately and requires `{"error":"not found"}` on route misses. Hemlock sends those 21 bytes on HEAD and uses `401 OK`. Rust advertises length 21 but suppresses the HEAD body, adds Hyper's `Date` and uses `401 Unauthorized`. These differences remain unapproved.

### Verification

From `rust-agent/` on Linux `7.2.10-sabre+` x86-64, setup and the baseline build exited 0. The scratch directory was `/tmp/witchgrid-stop-dispatch.niYrzK3G`. The packaged Linux x86-64 v0.9.7 SHA-256 was `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`. The fixture verified each private copy before execution. Rust and Cargo were 1.94.0 and Python was 3.10.12. The original debug binary SHA-256 was `746bdc1353532b8b197356985cd103b0e7897ba822b0640ad223e94e37e5b8d2`.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-stop-dispatch.XXXXXXXX)
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$oracle"
printf '%s\n' "$scratch"
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'rustc -V && cargo -V && /usr/bin/python3 -V && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
```

With the new test and original Rust route, the sandbox passed the three oracle checks but denied the fake CP socket before agent startup (`EPERM`, six errors, 0.061 s, exit 1). The separately approved loopback retry passed all Hemlock cases and failed 85 Rust subtests (3.675 s, exit 1). For the 31 responses missing the connection header, the assertion stopped before comparing the body.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation StopDispatchRelease >"$scratch/before.log" 2>&1
```

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation StopDispatchRelease >"$scratch/before-loopback.log" 2>&1
```

After the route change, formatting, strict offline Clippy, Cargo tests (74 passed, six opt-in ignored), the locked build and `git diff --check` exited 0. The updated debug binary SHA-256 was `1f5a1995caba90d24165acd94191d027a8269350cf2f676440ee5bbb9a1fe9ec`. The approved loopback run passed 12 tests in 22.639 s (exit 0), including all 85 stop requests per agent.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
git diff --check
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation StopDispatchRelease ServicesDispatchRelease \
  InboundAuthRelease.test_public_health_and_protected_dispatch \
  InboundAuthRelease.test_unset_and_empty_leave_reads_and_writes_open \
  InboundAuthRelease.test_body_fallback_and_write_admission \
  LocalServicesDispatchRelease PortCheckRelease.test_exact_post_and_target_before_auth \
  SettingsDispatchRelease HealthzRelease
```

**Independent review.** Reviewed all four changed files, the reference dispatcher and stop handler, and the preserved raw-wire assertions. Independently reran `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (74 passed, six opt-in ignored), and `cargo build --offline --locked` with private HOME/data/declarations and explicit stable toolchain. Sanitized packaged `OracleValidation StopDispatchRelease ServicesDispatchRelease InboundAuthRelease LocalServicesDispatchRelease PortCheckRelease SettingsDispatchRelease HealthzRelease` passed all 19 tests in 36.806 s, exit 0. Log and rc: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-stop-dispatch-independent.{log,rc}`. Starting HEAD `1d6e1c5b3` trial-merged cleanly into freshly fetched main `bf54c6156`. The reported pre-fix count was inspected in the retained log but not independently rerun.

No live stops, full packaged suite or merged-tree runtime tests were part of this comparison. **Next bounded route.** Compare method and raw suffix handling on the `GET /services/log/` prefix before auth. Keep log reading and shared transport separate.

## Agent service log HTTP dispatch

**2026-12-17 · Gate 3 partial · clean starting HEAD `debc83a27`.** The [v0.9.7 route](../agent/agent.hml#L842) requires GET and a literal `/services/log/` prefix. The [prefix dispatcher](../agent/http_server.hml#L182) checks both before auth. The [handler](../agent/services.hml#L2349) then takes the remaining request target as the ID. [Rust](src/main.rs#L193) now shares one method router between the bare prefix and the wildcard. Only GET has the auth layer. Explicit HEAD and the other method misses use `route_miss`. A route-local response layer sets `Connection: close` on all outcomes. The exact-route guard would reject queries that belong in the ID. The raw suffix extraction, log lookup and reader, shared auth and transport are unchanged.

[ServiceLogDispatchRelease](tests/hemlock_parity.py#L2226) sent 456 raw HTTP/1.1 requests per agent across unset, empty and enabled secrets. Each fixture used private HOME and state, empty declarations and PATH directory, and a fake loopback CP. Read-only checks before and after each matrix found zero service rows, zero Rust identities where applicable and no worker markers. No service log files or workloads were needed for this comparison.

| Requests per agent | Packaged v0.9.7 and corrected Rust | Original Rust |
| --- | --- | --- |
| 24 GETs with empty suffix | 20 × 400 `{"error":"id required"}`, four challenged 401s | Same statuses, missing `Connection: close` |
| 288 GETs with nonempty suffix | 240 × 404 `{"error":"no such service"}`, 48 challenged 401s | Same statuses, missing `Connection: close` |
| 18 HEADs | 404 route miss | Five 400s, three 401s and ten 404s missing `Connection: close` |
| 126 POST, PUT, DELETE, PATCH, OPTIONS, TRACE or lowercase `get` requests | 404 route miss | 405 |

The GET matrix used 13 suffixes and eight credential cases. With auth enabled, missing credentials, a wrong bearer, a wrong JSON token and malformed JSON after a wrong bearer returned `{"error":"unauthorized"}` with `WWW-Authenticate: Bearer realm="witchgrid"`. A valid bearer worked with an empty or malformed body. A valid JSON `_auth_token` worked alone or after a wrong bearer. Neither the secret nor its SHA-256 digest in `?token=` granted access. Authorized requests with a lone `?`, populated query, trailing `?` after an ID, extra slash, `%2F`, `%00`, `%FF` or mixed literal and encoded segments returned the unknown-service error. Empty tables distinguish these outcomes from an empty ID or route miss but cannot establish the exact SQLite parameter bytes for every nonempty ID. The earlier [stored-row test](PROGRESS.md#get-serviceslogid) remains intact and was outside this run.

Each method miss was tested without credentials and with a valid bearer on the empty suffix, a plain ID and an encoded ID with a query. The shared wire assertions require `{"error":"not found"}` for misses, no `Allow` or challenge, and check the status line, complete header names, media type, length, body and EOF without requesting close. **Unapproved wire differences** remain pinned by engine. Hemlock sends all 21 error bytes on HEAD and uses `401 OK`. Rust retains length 21 but suppresses the HEAD body, adds Hyper's `Date` and uses `401 Unauthorized`.

### Verification

From `rust-agent/` on Linux `7.2.10-sabre+` x86-64 with Rust and Cargo 1.94.0 and Python 3.10.12, setup and the baseline build exited 0. The scratch directory was `/tmp/witchgrid-log-dispatch.AXFE87qo`. The packaged Linux x86-64 v0.9.7 SHA-256 was `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`. The fixture verified each private copy before execution. The original debug binary SHA-256 was `9296d2cdb07139ece931cefbcc6bc4977a28bc82c60f802f6fe85515f9f6f9d9`.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-log-dispatch.XXXXXXXX)
printf '%s\n' "$scratch"
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$oracle"
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'rustc -V && cargo -V && /usr/bin/python3 -V && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
```

With the new test and original Rust binary, the sandbox passed the three oracle checks but denied the fake CP socket before startup (`EPERM`, six errors, 0.067 s, exit 1). The separately approved loopback retry passed all Hemlock cases and failed 456 Rust subtests (3.408 s, exit 1). For the 322 failures at the header comparison, the test stopped before checking body bytes or EOF.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation ServiceLogDispatchRelease >"$scratch/before.log" 2>&1
```

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation ServiceLogDispatchRelease >"$scratch/before-loopback.log" 2>&1
```

After the route edit, formatting, strict offline Clippy, Cargo tests (74 passed, six opt-in ignored), the locked build and `git diff --check` exited 0. The updated debug binary SHA-256 was `43facad1ff819da4bb30b0cbb1d30930e2e6dc5c5778dbb038333583faacbda1`. The focused regression with approved loopback access passed all 13 tests in 28.519 s (exit 0), including all 456 log dispatch cases on each agent.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
git diff --check
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C \
  WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I \
  tests/hemlock_parity.py OracleValidation ServiceLogDispatchRelease StopDispatchRelease ServicesDispatchRelease \
  InboundAuthRelease.test_public_health_and_protected_dispatch \
  InboundAuthRelease.test_unset_and_empty_leave_reads_and_writes_open \
  InboundAuthRelease.test_body_fallback_and_write_admission \
  LocalServicesDispatchRelease PortCheckRelease.test_exact_post_and_target_before_auth \
  SettingsDispatchRelease HealthzRelease
```

Independent review reran `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (74 passed, six opt-in ignored), and `cargo build --offline --locked`; all exited 0. A sanitized private HOME/data/declarations run of `python3 -I tests/hemlock_parity.py OracleValidation ServiceLogDispatchRelease ServiceLogRelease StopDispatchRelease ServicesDispatchRelease InboundAuthRelease LocalServicesDispatchRelease PortCheckRelease SettingsDispatchRelease HealthzRelease` passed all 23 tests in 46.015 s, exit 0. This includes the existing stored-log tests and complete inbound-auth cases, not just empty-table dispatch. Independent output and rc are retained in the reviewer workspace as `reviews/witchgrid-log-dispatch-independent.{log,rc}`. The original-binary failure run above was reported by the code agent, not independently repeated. The starting `debc83a27` trial-merged cleanly into fetched main `bf54c6156`.

The full packaged suite and merged-tree runtime tests were outside this run. **Next small gate.** Characterize unmatched GET targets just outside the log prefix, including `/services/log` and an encoded separator in place of its final slash. Check auth ordering and the fallback response with empty private tables before considering any shared fallback change.

## Agent unmatched target fallback

**2026-12-17 · Gate 3 partial · clean starting HEAD `894b2cd66`.** The [release dispatcher](../agent/http_server.hml#L161) checks exact and prefix routes before auth. Neither `/services/log` nor `/services/log%2F` completes the [literal log prefix](../agent/agent.hml#L842). The [Rust router fallback](src/main.rs#L257) now uses the existing `route_miss` response with `Connection: close`. Matched routes, auth, log lookup and shared transport are unchanged.

[UnmatchedDispatchRelease](tests/hemlock_parity.py#L2266) reuses the empty-table fixture and raw HTTP/1.1 assertions. GET covered `/services/log`, `/services/log%2F`, `/services/log%2Fnonexistent`, retired `/profiles` and `/unknown?probe=1`. HEAD and POST targeted `/unknown`, with malformed JSON on POST. Missing, wrong and valid bearer headers crossed unset, empty and enabled secrets for 63 requests per agent. The fixtures used private temporary HOME, data, empty declarations and an empty PATH directory with a fake loopback CP. Read-only checks before and after each matrix found zero service rows, zero Rust identities where applicable and no worker markers. No workloads were launched by the differential.

**Before the change.** Both agents returned `404 Not Found` for every case. The package sent `application/json`, length 21, `Connection: close`, the bytes `{"error":"not found"}` and EOF, including on HEAD. Rust sent only `Content-Length` and `Date` on the 45 GETs and nine POSTs, and only `Date` on the nine HEADs. All 63 Rust assertions stopped at the header names. A separate raw GET of `/services/log` without credentials under an enabled secret confirmed the package body and EOF. Rust advertised length 0 and the read after the empty body timed out after 0.5 s. Neither client asked for close.

**After the change.** Both agents passed all 63 cases, including the complete header set with no challenge or `Allow`, JSON type, length, expected wire bytes and EOF. The unapproved differences remain explicit. Rust adds Hyper's `Date` and advertises 21 bytes on HEAD while suppressing the body. The previously recorded 401 reason phrase difference on protected routes is unchanged. This closes the bounded dispatch batch only.

### Verification

From `rust-agent/` on Linux `7.2.10-sabre+` x86-64, Rust and Cargo 1.94.0, Python 3.10.12. Scratch was `/tmp/witchgrid-unmatched.J2y1wig5`. The Linux x86-64 v0.9.7 package matched SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`. The fixture checks each private executable copy. The original debug binary SHA-256 was `a0b64b4874e921f6cfbf4448a44ad74ab861f0f1bb42abe2f5ec834020c1756c`.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-unmatched.XXXXXXXX)
printf '%s\n' "$scratch"
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$oracle"
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'rustc -V && cargo -V && /usr/bin/python3 -V && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
```

After adding the test, the sandbox passed three oracle checks but denied the fake CP socket before startup (`EPERM`, six errors in 0.059 s, exit 1). With approved loopback access, the scratch-only `observe.py` used the same empty fixture for the single GET observation above. The pre-fix differential passed all packaged cases and failed 63 Rust subtests in 3.719 s (exit 1). Run each failing check separately.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation UnmatchedDispatchRelease >"$scratch/before.log" 2>&1
```

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/setsid --wait /usr/bin/python3 -I "$scratch/observe.py" >"$scratch/observe.log" 2>&1 && \
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation UnmatchedDispatchRelease >"$scratch/before-loopback.log" 2>&1
```

After the fallback edit, formatting, strict offline Clippy, Cargo tests (74 passed, six opt-in ignored), locked build and `git diff --check` exited 0. The updated debug binary SHA-256 was `5678c8cacb6b461242b356bceac88b4a12a1c2df24f45c9eec3dc3270eb01421`. The focused packaged regression with approved loopback access passed 14 tests in 29.462 s (exit 0).

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked' >"$scratch/cargo.log" 2>&1
sha256sum target/debug/witchgrid-rust-agent
git diff --check
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/hemlock_parity.py \
  OracleValidation UnmatchedDispatchRelease ServiceLogDispatchRelease StopDispatchRelease ServicesDispatchRelease \
  InboundAuthRelease.test_public_health_and_protected_dispatch \
  InboundAuthRelease.test_unset_and_empty_leave_reads_and_writes_open \
  InboundAuthRelease.test_body_fallback_and_write_admission \
  LocalServicesDispatchRelease PortCheckRelease.test_exact_post_and_target_before_auth \
  SettingsDispatchRelease HealthzRelease >"$scratch/after.log" 2>&1
```

Independent review passed `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (74 passed, six opt-in ignored), and `cargo build --offline --locked`. Sanitized private HOME/data/declarations verification of `python3 -I tests/hemlock_parity.py OracleValidation UnmatchedDispatchRelease ServiceLogDispatchRelease ServiceLogRelease StopDispatchRelease ServicesDispatchRelease InboundAuthRelease LocalServicesDispatchRelease PortCheckRelease SettingsDispatchRelease HealthzRelease` passed 24 tests in 47.043 s, exit 0, against checksum-pinned packaged v0.9.7. Logs and rc: reviewer workspace `reviews/witchgrid-fallback-independent.{log,rc}`. Pre-fix observations above remain code-agent evidence, not independently repeated.

The full packaged suite and merged-tree runtime were outside this run. The independently checked clean trial merge with `bf54c6156` applies to the starting commit only. **Next lifecycle slice.** Compare a repeated stop while the first request is draining across a watchdog tick. Use a disposable local service to check durable stopped intent, response timing, group identity and absence of respawn. Keep CP grace forwarding separate.

## Repeated stop during a watchdog tick

**2026-12-17 · Gate 4 partial · clean starting HEAD `facceef8ca6e206d95e6096a8cfcce01509db340`.** The [v0.9.7 lookup](../agent/services.hml#L1359) selects running rows. [The plain stop](../agent/services.hml#L1395) commits `stopped` and `stopped_at` before signaling. The [heartbeat](../agent/agent.hml#L323) calls reconcile and `finish_stops` before posting to the CP. Original Rust held the supervisor mutex throughout the wait, blocking the second request, registration snapshots and reconciliation.

**Before the fix.** A scratch probe sent two direct, reported stops for one ID with 120 s and then zero grace. It waited for the worker’s TERM marker and another 1.25 s before sending the repeat. During a five-second drain the package returned `404 {"error":"not found"}` in about 0.7 ms with the original group present. Rust returned `404 {"error":"local service not found"}` after 3.847 s, after the drain. Its first observed registration after the start of the stop arrived at 5.165 s. The [new regression](tests/hemlock_parity.py#L954) then passed the packaged case and failed unchanged Rust on repeat latency (3.779281 s against a 2 s bound, four tests in 16.786 s, exit 1). The three oracle validation tests passed.

**Change.** [The handler](src/main.rs#L87) keeps a single blocking task responsible for intent, termination and cleanup across disconnects. [The supervisor](src/supervisor.rs#L542) verifies identity, commits intent and records the in-flight ID under the lock. The task owns the original pidfd and child during the unlocked wait. A repeat for that ID gets the package’s 404 without another signal or timestamp write. Listing and placement treat the group as lingering without reopening the PID. Completion clears the in-flight ID and forgets a gone group’s identity or returns the same outstanding group for a later explicit retry. Existing validation, ordinary unknown-ID errors, grace, escalation and post-KILL wait are unchanged.

**Scope of the regression.** Rust launches the fake wrapper and worker with private logs. The packaged case hands that live group to a verified copy of v0.9.7. Both use one-second heartbeats, a fake loopback CP and auto-restart on. The test reads the private SQLite row independently after TERM, during drain and after exit. It compares all durable fields except the two VRAM observations, including an unchanged stop timestamp and zero restarts. It checks both PIDs, PGID, session and start ticks against the original launch markers, the stored boot identity, a non-routable `stopping` listing and no response bytes on the first connection while the repeat has already returned. It requires two more registrations during drain and two after completion, an unchanged TERM marker time, completed drain, no extra launches or rows, no original processes, an empty listing and a refused worker connection. Rust removes its identity on completion. Hemlock leaves the Rust-only identity table untouched. Rust registration and reconciliation use separate timers. The [unit test](src/supervisor_tests.rs#L340) calls reconcile explicitly between intent and termination and again after completion. A Rust heartbeat alone does not prove an individual reconcile ran.

**Safety difference for decision.** Separate scratch probes used an 18 s worker drain with the same two requests and one-second cadence. In both runs the packaged watchdog logged group SIGKILL at a stopped age of 15 s. The original HTTP 200 reported `gone: true, killed: false` at 15.007 s with no completed drain marker. The [watchdog’s independent 15 s threshold](../agent/services.hml#L1536) bypasses the direct request’s 120 s grace. Original Rust drained in 18.121 s but delayed the repeat for 16.803 s. Updated Rust replied to the repeat in about 1 ms, continued registering throughout the wait and completed the drain at 18.055 s without KILL. Both final listings were empty and neither group respawned during observation. Keep Rust’s requested grace pending a decision on watchdog escalation and report accuracy. The threshold probe is observational and is separate from the five-second regression.

### Verification

Ran from `/home/nbeerbower/Projects/Witchgrid/rust-agent` on Linux `7.2.10-sabre+` x86-64, Rust/Cargo 1.94.0 and Python 3.10.12. Private scratch was `/tmp/witchgrid-repeat-stop.rzMZqs97`. The package matched SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`. The fixture also hashes each executable copy before launch. The original debug binary SHA-256 was `917ba351934e9fb3bd52a20c6f0de7a6b0a4489aca0bfa23f2de4ebd1e7dd179`.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-repeat-stop.XXXXXXXX)
printf '%s\n' "$scratch"
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$oracle"
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'rustc -V && cargo -V && /usr/bin/python3 -V && uname -srmo && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
```

The sandbox denied socket creation at the fake CP before either agent started (`before.log`, EPERM, exit 1). The remaining Python commands used approved loopback access. `observe.py` is a temporary probe in the scratch directory that imports the existing fixture and enables child subreaping. The two pre-change probe runs exited 0. Run the failing regression separately.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/setsid --wait /usr/bin/python3 -I "$scratch/observe.py" 5 >"$scratch/before-loopback.log" 2>&1
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/setsid --wait /usr/bin/python3 -I "$scratch/observe.py" 18 >"$scratch/threshold-before.log" 2>&1
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation LongGraceRelease.test_repeat_during_drain_across_watchdog_tick >"$scratch/red.log" 2>&1
```

After the supervisor change, the rebuilt debug binary SHA-256 was `7858747c86c9e71519608f27acdfd00acd548ebfdb0bd4628fab12ffaeadaa19`. The 18 s repeat probe exited 0.

```bash
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check && cargo build --offline --locked' >"$scratch/build.log" 2>&1
sha256sum target/debug/witchgrid-rust-agent
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/hemlock_parity.py OracleValidation LongGraceRelease StopDispatchRelease ReleaseParity >"$scratch/after.log" 2>&1
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" \
  /usr/bin/setsid --wait /usr/bin/python3 -I "$scratch/observe.py" 18 >"$scratch/threshold-after.log" 2>&1
env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" \
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations" \
  CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C \
  /usr/bin/setsid --wait /bin/bash -ec 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked' >"$scratch/cargo.log" 2>&1
sha256sum target/debug/witchgrid-rust-agent
git diff --check
```

Formatting, strict offline Clippy, Cargo tests (75 passed, six opt-in inventory tests ignored, zero failed), the locked build and `git diff --check` exited 0.

Independent reviewer verification repeated `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (75 passed, six ignored) and `cargo build --offline --locked` successfully. With sanitized private HOME/data/declarations, `python3 -I tests/hemlock_parity.py OracleValidation LongGraceRelease StopDispatchRelease ReleaseParity` passed 10 tests in 189.405 s, exit 0, against checksum-pinned packaged v0.9.7. Reviewer logs and rc: `reviews/witchgrid-repeat-stop-independent.{log,rc}` in the Oxana workspace. Pre-fix and 18-second threshold observations above were reviewed from code-agent logs, not independently rerun. The full packaged suite, merged-tree runtime and all-target lint were not run. The starting commit trial-merged cleanly into freshly fetched main `bf54c6156`. Next bounded stage: check a same-port start during an active drain, preserving group identity and port reservation; CP grace forwarding remains separate.

## Same-port start during a watchdog tick

**2026-12-17 · Gate 4 partial · clean starting HEAD `0e50075c344c1e2835b114c7d57a0539ff4b4a92`.** Before editing the repository, a private probe launched a fake wrapper and loopback worker with Rust, then either kept Rust or handed the group to packaged v0.9.7. After TERM, 1.25 s and a new registration, a second profile requested the same port with `POST /services`. The different name isolates port ownership from duplicate-profile rules. The first stop requested 120 s grace for a six-second drain with one-second heartbeats and auto-restart enabled.

| Pre-change observation | Packaged v0.9.7 | Rust |
| --- | --- | --- |
| Competing start during the drain | 502 in 2.002 s. A second wrapper and worker started and exited on `EADDRINUSE`. | 409 in 1.3 ms with `port is still held by a stopping service`. No extra launch. |
| Original stop | 200 in 6.203 s, graceful | 200 in 6.037 s, graceful |
| Same request after cleanup | 201, new group served the original port | 201, new group served the original port |

**Decision.** Keep Rust’s existing reservation. [Hemlock’s local spawn](../agent/services.hml#L982) attempts a launch before [checking child survival](../agent/services.hml#L900). Its bind failure prevented publication in this fixture. [Rust placement](src/supervisor.rs#L404) rejects the start when [the pending stop owns the group](src/supervisor.rs#L285). Reproducing the extra spawn would violate the safety requirement. The 409/502 difference remains open for review. This increment leaves the runtime and [long-drain safety policy](#repeated-stop-during-a-watchdog-tick) unchanged.

**Regression.** The [same-port case](tests/hemlock_parity.py#L957) shares the repeat-stop checks. While the first response is pending, both original processes must retain their PIDs, group, session and start ticks. The stored boot identity, TERM marker, stopped row and stop timestamp must stay unchanged across heartbeats, with zero restarts and one non-routable `stopping` listing. Only the package produces two extra launch markers. The test ties them to the group named in the 502 and verifies both processes are gone. Neither agent publishes another row during the drain.

After the graceful report, two more heartbeats, group cleanup, an empty listing and a refused connection, the identical request must create exactly one new wrapper and worker, serve the original port and stop cleanly. The original stopped row remains unchanged. The [Rust unit test](src/supervisor_tests.rs#L340) runs reconcile explicitly because Rust’s registration and watchdog timers are independent. Its workers never bind. It checks reservation both after reconcile and after group exit before `finish_stop`.

### Verification and replay

Linux `7.2.10-sabre+` x86-64, Rust/Cargo 1.94.0, Python 3.10.12. Private scratch `/tmp/witchgrid-same-port.RME4nKXB` retains `observe.py`, its executable copy of [fake_service.py](tests/fake_service.py), and logs. The sandbox denied the fake CP socket before startup (`before.log`, EPERM). Python runs used approved loopback access with disposable fixtures under `/tmp/witchgrid-parity-*`. The package matched SHA-256 `9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb`. The debug binary had SHA-256 `cfc94fe2ec1a1127f1942865f3d3f7953e33d4e4f225bc66049fb5c2071510cd` before and after the test changes.

The probe (`probe.log`), formatting, strict offline Clippy, Cargo tests (75 passed, six opt-in tests ignored), locked build (`cargo.log`) and focused same-port replay (`same-port.log`, four tests in 36.936 s) exited 0. The standalone replay measured a packaged 502 in 2.001 s and Rust 409 in 1.27 ms. The repository regression uses the repository worker directly and can run without the optional scratch probe.

The combined focused run (`oracle.log`) passed all 11 tests in 225.803 s, exit 0. It covered validation, disconnect, invalid grace, long grace and short escalation, repeat stop, same-port contention and reuse, stop dispatch and both handoffs. The same-port requests returned 502 in 2.002 s on the package and 409 in 1.44 ms on Rust. Both stops completed gracefully. `git diff --check` passed. The full packaged suite and merged-tree runtime were outside this increment.

Independent review (2026-12-17) confirmed the source/test diff and repeated `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (75 passed, six ignored), and `cargo build --offline --locked`; all exited 0. With sanitized private HOME/data/declarations, `python3 -I tests/hemlock_parity.py OracleValidation LongGraceRelease StopDispatchRelease ReleaseParity` passed all 11 tests in 226.055 s, exit 0. The 409-without-spawn versus 502-after-failed-spawn difference reproduced; assertions track the reference-only failed group explicitly rather than relaxing existing no-duplicate checks. Logs/rc: `reviews/witchgrid-port-drain-independent.{log,rc}` in the Oxana workspace. The previous writer had exited; its promised final result file was absent, so review relied on the actual diff, retained logs and independent rerun. Starting HEAD trial-merged cleanly into fetched main `bf54c6156`; merged-tree runtime was not tested. No runtime behavior changed in this increment. The mismatch remains an unapproved deviation, not a closed parity gate. Next bounded slice: CP stop grace forwarding and its isolated fake-agent contract test, separately reviewed from agent behavior.

```bash
set -e
cd /home/nbeerbower/Projects/Witchgrid/rust-agent
umask 077
probe=/tmp/witchgrid-same-port.RME4nKXB
scratch=$(mktemp -d /tmp/witchgrid-same-port.XXXXXXXX)
mkdir -m 700 "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
oracle=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$oracle"
private=(env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations")
rust=("${private[@]}" CARGO_HOME="$scratch/cargo" RUSTUP_HOME="$scratch/rustup" PATH="$toolchain:/usr/bin:/bin" LANG=C /usr/bin/setsid --wait /bin/bash -ec)
python=("${private[@]}" PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE="$oracle" /usr/bin/setsid --wait /usr/bin/python3 -I)
"${rust[@]}" 'rustc -V && cargo -V && /usr/bin/python3 -V && uname -srmo && cargo build --offline --locked'
sha256sum target/debug/witchgrid-rust-agent
"${python[@]}" "$probe/observe.py"
"${rust[@]}" 'cargo fmt --check && cargo clippy --offline -- -D warnings && cargo test --offline && cargo build --offline --locked'
"${python[@]}" tests/hemlock_parity.py OracleValidation LongGraceRelease.test_same_port_during_drain_across_watchdog_tick
"${python[@]}" tests/hemlock_parity.py OracleValidation LongGraceRelease StopDispatchRelease ReleaseParity
git diff --check
```

## CP stop grace forwarding

**2026-12-17 · Hemlock reference correction independently reviewed · starting HEAD `19d581a5a`.** The [CP](../cp/cp.hml#L2917) and [agent](../agent/services.hml#L2260) use `grace_s`. The 120000 and 180000 ms cases therefore send 120 and 180 seconds. There is no `grace_ms` wire field. At tag `v0.9.7` (`bf54c615694463ba42e10b794ae2649388003ecb`), the CP builds only `{id}` before outbound auth. The packaged CP confirmed that it drops both grace and `report`. The working CP adds only an explicit finite, nonnegative numeric `grace_s`. No Rust implementation or parity status changed.

The [regression](../tests/integration/test_cp_stop_grace.py) starts each CP from a private copy with a fresh HOME, CWD and SQLite directory. It verifies the [package checksum](PARITY.md#baselines-and-evidence) before execution and the release version at health check. A recording HTTP agent registers on 127.0.0.1. With the secret unset and enabled the test checks exactly one POST, the full decoded body (including the CP's own `_auth_token` when enabled), and the upstream status and body.

| Stop request | Packaged v0.9.7 | Working Hemlock CP |
| --- | --- | --- |
| `grace_s` of 120, 180, 0, 0.5 or 10, with and without `report: true` | Only ID before auth | ID and the same numeric seconds. Zero remains immediate. |
| Omitted, null, negative, boolean, string, array, object or `1e309` grace | Only ID before auth | Same. The agent selects its default, normally 10 s. These requests still issue a stop. |
| Missing ID or node, unknown node, malformed JSON or bare `NaN`, missing required auth | 400, 404, 500 or 401 respectively, no agent call | Same |
| Agent replies 204, 202 with report, or 404 with error | Pass through status and body | Same |

### Verification and replay

Linux `7.2.10-sabre+` x86-64, Python 3.10.12. Private scratch `/tmp/witchgrid-cp-grace.Lu4K61Xf` holds builds and logs. The cached Linux CP package matched both local v0.9.7 manifests. Its SHA-256 is `3c30cf3e3578749263eae400946a9103e5fed34d2a1f8e9112f595fe681259de`. The pinned Hemlock 2.16.0 [compiler and runtime hashes](tests/run_inventory_source.py#L14) matched. The tagged source build and both branch builds exited 0. The comparison used the packaged release asset, independently of the tagged rebuild.

- The sandbox denied loopback socket creation (`EPERM`, exit 1). Approved retries used the same isolated fixtures. Before the handler edit the package passed its contract and the branch failed all five forwarding cases. Replaying the final test matrix against that retained branch build (`before-cp`, SHA-256 `2b81120985897eeabf3edf4b3dfff6e7b4719236ee1ed57fe45f7ac040535f18`) failed exactly 22 forwarding subcases, including the 202 case in both auth modes (`before-final.log`, exit 1).
- The corrected build (`after-cp`, SHA-256 `dc45a5bb5848111f83c5140e7b35e45a0fa00dcfd0b541779991ebf08d615fb9`) and package passed all four tests in 0.628 s (`after-final.log`, exit 0). The Hemlock 2.16.0 interpreter built in scratch and installed 2.18.0 interpreter each passed all 151 unit tests (`units216.log`, `units.log`, exit 0).
- The separate direct-agent selection passed all five tests in 144.441 s (`agent-loopback.log`, exit 0), including a 61 s drain with 120 s grace, 180 s grace, short escalation and invalid input. It used the pinned v0.9.7 agent and the existing Rust debug binary. `git diff --check` passed.

From the repository root, with the existing local toolchain, packages and debug binary:

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-cp-grace.XXXXXXXX)
mkdir "$scratch"/{home,tmp,data,declarations}
hml=/tmp/witchgrid-extremes-source.YjovUY/hemlock
pkg=/tmp/wg-cp-oracle-dl/witchgrid-cp-linux-x86_64
agent=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
clean=(env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations")
sha256sum "$hml"/{hemlockc,libhemlock_runtime.a} "$pkg" "$agent"
(cd cp && "${clean[@]}" "$hml/hemlockc" cp.hml -o "$scratch/after-cp")
cp -a "$hml" "$scratch/hml216"
"${clean[@]}" make -C "$scratch/hml216" -j4 hemlock
"${clean[@]}" "$scratch/hml216/hemlock" tests/run.hml
"${clean[@]}" /usr/local/bin/hemlock tests/run.hml
"${clean[@]}" WITCHGRID_HEMLOCK_CP_ORACLE="$pkg" WITCHGRID_CP_BIN="$scratch/after-cp" \
  /usr/bin/setsid --wait /usr/bin/python3 -I tests/integration/test_cp_stop_grace.py
"${clean[@]}" WITCHGRID_HEMLOCK_ORACLE="$agent" /usr/bin/setsid --wait /usr/bin/python3 -I \
  rust-agent/tests/hemlock_parity.py OracleValidation LongGraceRelease.test_long_grace_and_short_escalation \
  LongGraceRelease.test_invalid_grace_leaves_group_and_intent_untouched
git diff --check
```

**Limits at that revision.** The recording agent replied immediately. Forwarding alone kept the 60 s RPC setting. The [next integration](#cp-stop-rpc-timeout) measures a long drain through the Hemlock CP and Rust agent. The [packaged agent watchdog](#repeated-stop-during-a-watchdog-tick) can still escalate on a tick after 15 s. The layout stop path, `report` filtering, agent lifecycle and inference code are unchanged.

### Independent CP stop review

2026-12-17: Reviewed all five changed files, including the complete new test. Rebuilt the working CP with the checksum-pinned Hemlock 2.16.0 compiler/runtime. Replayed the commands above with a new private scratch `/tmp/witchgrid-cp-review.LhROki5s`: Hemlock 2.16.0 and 2.18.0 unit suites each passed 151/151; packaged/working CP tests passed 4/4 in 0.632 s; packaged-agent/Rust direct-grace selection passed 5/5 in 144.850 s. Sanitized environment and loopback fixtures only. Durable independent log and rc: `reviews/witchgrid-cp-grace-independent.{log,rc}` in the reviewer workspace (rc 0). No Rust source changed; cargo fmt/clippy/test were not rerun for this Hemlock-only correction. Fresh trial merge of starting HEAD `19d581a5a` against fetched main `bf54c6156` was clean; this does not establish merged-tree runtime parity. Review is complete for the forwarding change in `34909383d` only. This intentionally changes the Hemlock reference. Rust CP remains absent.

## CP stop RPC timeout

**2026-12-17 · Hemlock reference correction · starting HEAD `34909383d`.** The [authenticated loopback test](../tests/integration/test_cp_stop_drain.py) runs a real Rust agent against each private CP. Rust registers itself, the test checks the advertised URL at `/nodes` and starts a [fake wrapper and worker](tests/fake_service.py) directly on Rust. It sends `{node_id, id, grace_s: 120, report: true}` through the CP. The worker needs 61 seconds after TERM. Both CPs omit `report`, so a successful stop returns 204. The test checks the worker's completion marker as well as elapsed time.

| CP with the same Rust debug build | Stop result | Worker at reply |
| --- | --- | --- |
| Checksum-pinned v0.9.7 package | 204 in 10.051 s | TERM observed, no completed drain. The dropped grace leaves Rust's 10 s default. |
| Starting HEAD, 60000 ms configured | 502 in 20.016 s | Still draining |
| Scratch control, 140000 ms for the explicit stop with the same Hemlock HTTP client | 502 in 20.020 s | Still draining |
| Working CP, 140 s curl budget | 204 in 61.100 s | Completed drain, both process identities gone |

The two 502s reported `agent unreachable: HTTP request failed or timed out` after the agent had recorded stopped intent. The pinned 2.16.0 runtime's `runtime/src/builtins_http.c` counts calls to `lws_service` in `hml_lws_http_perform`. The configured value alone did not prevent the earlier failure on this host. The test does not identify which underlying timer fired or measure the eventual worker exit after a 502.

[Explicit-grace stops](../cp/cp.hml#L319) now make one direct curl POST with `--max-time` in seconds. Round grace up, add 15 s for the Hemlock post-KILL wait and 5 s for transport, and bound the result to 60–2,147,483 s before narrowing. The maximum keeps milliseconds within signed 32-bit range. The wire value is unchanged. The JSON token travels on stdin, and the bearer uses the CP's existing private curl config when available. The request bypasses proxy settings and user curl configuration, follows no redirects and makes no automatic retry. Omitted and invalid overrides keep the old client, as do layout stops and unrelated RPCs. Rust code and the packaged agent watchdog are unchanged. Rust CP remains absent.

### Verification and replay

Linux `7.2.10-sabre+` x86-64, Python 3.10.12, curl 7.81.0, Rust/Cargo 1.94.0. Scratch `/tmp/witchgrid-cp-timeout.2GyXm7mM` holds builds and logs. Hemlock 2.16.0 compiler and runtime matched the [source fixture pins](tests/run_inventory_source.py#L14). CP and agent packages matched the [release hashes](PARITY.md#baselines-and-evidence). The compiled CP SHA-256 values were `87206c9499c401d585fcd8dea43ea8cf688b26e571c136c7e03856c8633f1f06` before, `e99bfa0a5d85800ff2a7198b17cf10e27c0b5e64a624a6905daaa46f59324c5b` for the control and `c8235041ef44a6c9385d40a82ecf9d33cbc7fd7e326f3e77ad8d56de87bb5df3` after. The rebuilt Rust agent SHA-256 was `b25b15768045b44b4ef2ec2615243ef5e8f8d0d8946c98b57f56cf4d6be92ba4`.

- The sandbox denied socket creation (`sandbox.log`, EPERM, exit 1). Approved loopback runs used temporary HOME, data, working and declaration directories. The starting CP and scratch control each failed the working-CP drain assertion as expected (`before-final.log`, `control-drain.log`, exit 1).
- The [recording tests](../tests/integration/test_cp_stop_grace.py) passed 6/6 in 1.197 s (`after-grace-final.log`, exit 0). They cover both auth modes, actual curl budgets including fractions, zero and `1e300`, exact payloads, a Unicode error body, rejected requests, and one call on a dropped reply. The Rust integration passed 2/2 in 75.610 s (`after-drain.log`, exit 0). It checks unauthenticated rejection, Rust's 400 for unrepresentable grace before intent, SQLite state during the wait, the unchanged stop timestamp, both process identities and the final empty service list.
- Hemlock 2.16.0 and 2.18.0 each passed 151/151 unit tests. Offline `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` (75 passed, six ignored) and `cargo build --locked` exited 0. The checksum-pinned agent selection `OracleValidation FixtureRegressions LongGraceRelease StopDispatchRelease ReleaseParity` passed 13/13 in 226.357 s (`agent-oracle.log`, exit 0). `git diff --check` passed.

To replay the working comparison from the repository root with the debug binary built, the local pinned toolchain and the package available, use a fresh scratch directory.

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-cp-timeout.XXXXXXXX)
mkdir "$scratch"/{home,tmp,data,declarations}
hml=/tmp/witchgrid-extremes-source.YjovUY/hemlock
pkg=/tmp/wg-cp-oracle-dl/witchgrid-cp-linux-x86_64
clean=(env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" PATH=/usr/bin:/bin LANG=C
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations")
sha256sum "$hml"/{hemlockc,libhemlock_runtime.a} "$pkg" rust-agent/target/debug/witchgrid-rust-agent
(cd cp && "${clean[@]}" "$hml/hemlockc" cp.hml -o "$scratch/after-cp")
python=("${clean[@]}" WITCHGRID_HEMLOCK_CP_ORACLE="$pkg" WITCHGRID_CP_BIN="$scratch/after-cp"
  /usr/bin/setsid --wait /usr/bin/python3 -I -B)
"${python[@]}" tests/integration/test_cp_stop_grace.py
"${python[@]}" tests/integration/test_cp_stop_drain.py
git diff --check
```

**Independent review, 2026-12-17.** Reviewed the full eight-file patch. Rebuilt CP with checksum-pinned Hemlock 2.16.0; both 2.16.0 and 2.18.0 unit suites passed 151/151. Independent `python3 -I -B tests/integration/test_cp_stop_grace.py` passed 6/6; `test_cp_stop_drain.py` passed 2/2 (working CP 204 after 61.104 s with completed drain; package 204 after 10.052 s without completed drain). `rust-agent/tests/hemlock_parity.py OracleValidation FixtureRegressions StopDispatchRelease ReleaseParity` passed 8/8, retaining identity-preserving handoff checks. Private sanitized scratch `/tmp/witchgrid-cp-timeout-review.jVMNzBCs`; durable reviewer log/rc `reviews/witchgrid-cp-timeout-independent.{log,rc}`, rc 0. No Rust source changed; this reviewer did not rerun cargo checks (the code agent's separate cargo evidence above is not independent verification). Starting HEAD trial-merged cleanly against fetched main `bf54c6156`; merged-tree runtime not tested. This completes independent review of the narrow deadline correction, not Rust CP parity.

**Limits.** The fixture covers one local fake service on Linux. Other CP/agent combinations, the packaged agent's [watchdog escalation](#repeated-stop-during-a-watchdog-tick), full fleet behavior and merged-tree runtime remain open.

## Packaged CP outage and restart

Starting HEAD `bfea79b3f`. The [reconnect regression](../tests/integration/test_cp_reconnect.py) uses the checksum-pinned Linux x86-64 v0.9.7 CP and the existing private Rust agent and fake workload fixture. It checks that the CP denies anonymous registration and accepts the agent's authenticated registration. It then stops and reaps the CP, checks that the port refuses connections and waits for two failed Rust heartbeats, one on each side of the settings and declaration edits. The second CP listens on the original port with a fresh private DB. Its registry must contain the same node ID, advertised URL and Rust version, with `auto_restart: false` and the updated public declaration.

Before, during and after the outage, the test checks agent identity and health, the running service ID, PID, start time and port, and the leader and worker process group, session and kernel start ticks. It also checks the direct loopback endpoint response, the persisted service row, the launch markers and the absence of a drain signal. The shared CP launcher now accepts an existing port and returns the child process so the test can stop it before relaunch. No Rust runtime defect was demonstrated and no Rust source changed.

### Fixture diagnosis and local verification

- The cached CP SHA-256 matched `3c30cf3e3578749263eae400946a9103e5fed34d2a1f8e9112f595fe681259de`. The offline locked Rust debug build, Python AST checks for both changed fixtures and `git diff --check` passed.
- The reconnect test and the existing packaged stop-drain case each exited 1. The sandbox denied the initial socket creation for the loopback bind with `EPERM` before CP or agent startup.
- `OracleValidation FixtureRegressions HeartbeatRegistrationRelease` exited 1. All three checksum and path checks and the socket-free HTTP helper check passed. Six fixture or subtest errors were all `EPERM` during fake CP socket creation.

The original `available_port()` binds only `127.0.0.1` and releases the port before declaration, agent startup and initial registration. The agent allocator already excludes the declared workload port. The specific 409 comes from the Rust placement check, which reads `/proc/self/net/tcp` and `tcp6` for any LISTEN entry with the requested local port. A loopback-only bind has narrower address coverage and the early release leaves the port open to other binders during startup. The failed run did not capture the port or listener. The historical cause remains unknown and no runtime defect was established.

The reconnect test now holds a non-listening wildcard reservation across declaration, startup and initial registration. It explicitly enables dual-stack binding and falls back to an IPv4 wildcard when the IPv6 socket family or protocol is unavailable. The reservation closes just before the single POST. The handoff to the workload still has a short unreserved interval. The 201 and continuity assertions are unchanged. A 409 now reports the workload, agent and CP ports and matching listener addresses and inodes observed after the reply. A listener may disappear before the snapshot. The focused reservation regression checks exclusion on both IPv4 loopback addresses and on IPv6 loopback when supported.

- Follow-up checks passed the pinned CP checksum, Python AST parsing, synthetic listener filtering, mocked reservation setup, lifetime and IPv4 fallback, and `git diff --check`.
- The controlled alternate-address experiment exited 1 at socket creation with `EPERM`. One post-change run of `python3 -I -B tests/integration/test_cp_reconnect.py` exited 1 with two socket-creation `EPERM` errors. Neither the reservation regression nor the packaged restart reached its assertions. No further socket tests were attempted in this sandbox. Commands and output: `/tmp/witchgrid-cp-reconnect-finish.J6v3vYgm/{verify.sh,verification.log}`.

### Post-change independent qualification

From the repository root on a Linux x86-64 host that permits loopback sockets, with the cached binaries and Rust toolchain available:

```bash
set -e
umask 077
scratch=$(mktemp -d /tmp/witchgrid-cp-reconnect.XXXXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
mkdir "$scratch"/{home,tmp,data,declarations}
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
clean=(env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" LANG=C
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations")
"${clean[@]}" PATH="$toolchain:/usr/bin:/bin" CARGO_HOME=/home/nbeerbower/.cargo \
  cargo build --offline --locked --manifest-path rust-agent/Cargo.toml
pkg=/tmp/wg-cp-oracle-dl/witchgrid-cp-linux-x86_64
agent=/home/nbeerbower/.egirl/personas/oxana/staging/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64
sha256sum "$pkg"
python=("${clean[@]}" PATH=/usr/bin:/bin WITCHGRID_HEMLOCK_CP_ORACLE="$pkg"
  WITCHGRID_HEMLOCK_ORACLE="$agent" /usr/bin/setsid --wait /usr/bin/python3 -I -B)
"${python[@]}" tests/integration/test_cp_reconnect.py
"${python[@]}" tests/integration/test_cp_stop_drain.py StopDrain.test_packaged_cp_uses_agent_default
"${python[@]}" rust-agent/tests/hemlock_parity.py OracleValidation FixtureRegressions HeartbeatRegistrationRelease
```

**Independent review of the original fixture, 2026-12-17.** The first sanitized run failed before service creation. POST /services returned 409 `port already has a TCP listener` instead of 201. Durable evidence in `reviews/witchgrid-cp-reconnect-independent.{log,rc}` records rc 1. An immediate unchanged replay and five further unchanged runs passed. Each passing run exercised packaged CP recovery, fresh registration and process continuity. The packaged stop-drain regression passed 1/1 and `OracleValidation FixtureRegressions HeartbeatRegistrationRelease` passed 8/8. Durable repeat evidence in `reviews/witchgrid-cp-reconnect-repeat.{log,rc}` records rc 0 with scratch `/tmp/witchgrid-cp-reconnect-check.a8nx2jVS`. The historical conflict remains unexplained. Publication remains held pending independent review and the post-change loopback checks above. No Rust source changed and the reviewer did not run fmt/clippy/test. Starting HEAD trial-merged cleanly against fetched main bf54c6156. Merged-tree runtime remains unverified.

The prior independent CP stop review applies to its own slice. Successful reconnect evidence covers only this isolated fresh-DB package restart. Restart with a retained CP DB, wider fleet behavior, native inventory, Rust CP and merged-tree runtime remain open.

**Post-correction independent review, 2026-12-17.** Reviewed the complete reconnect test and shared CP launcher diff. A controlled private experiment confirmed that binding `127.0.0.1` succeeds while `127.0.0.2` has a listener on the same port, demonstrating the old allocator's address-coverage gap; this does not establish the historical failure's cause. The new wildcard reservation regression and packaged CP restart passed together in five consecutive runs (2/2 each). Packaged stop-drain passed 1/1; agent `OracleValidation FixtureRegressions HeartbeatRegistrationRelease` passed 8/8. Exact sanitized commands and output: `reviews/witchgrid-reconnect-fixture-independent.{sh,log,rc}`, rc 0; scratch `/tmp/witchgrid-reconnect-fixture-review.C0gLSwPz`. No assertion was weakened or failed create retried. The historical 409 remains unexplained, and the short release-to-spawn race remains possible; diagnostics now preserve port/listener evidence. Publication hold lifted for this bounded fixture and reconnect evidence, not a claim to have proved the original cause. No Rust source changed; fmt/clippy/test were not rerun. Fetched main remains bf54c6156 with a clean trial merge; merged runtime remains untested.

## Native Linux CPU/RAM/disk adapter

**2026-12-17 · Gate 3 partial · starting HEAD `95cff99`.** The [standalone adapter](src/inventory/linux.rs) connects the existing online CPU and two `sysinfo` samples, filesystem existence checks, and bounded GNU `df` executor. The caller supplies the canonical path, ordered scan paths, and a trusted absolute `df` executable. Disk command failures remain unavailable samples. RAM and numeric disk errors remain typed. Temperature is null. The sample contains CPU, RAM and disks and leaves node role and GPU discovery to the caller.

The [source differential](tests/run_inventory_source.py) checks the full adapter object against the CPU/RAM/disk fields and null temperature from two fresh, checksum-pinned v0.9.7 source posts. It injects `sysconf` and `sysinfo` equivalents and runs the actual bounded executor with a private fake `df`. Boot covers a canonical disk, missing and failed paths, incomplete output, a scan path with spaces and a duplicate. The first heartbeat changes the CPU count and samples only the canonical path. The fixture checks the exact invocation order and literal argument shape. The existing complete registration and source assertions still apply.

**Activation gate.** The pinned CP upsert replaces both role and hardware JSON on each registration. CPU/RAM/disk sampling alone cannot establish a CPU-only node, and typed collection failures still need a registration policy. Before activation, establish which partial fields the CP can accept without misrepresenting unknown hardware, choose what boot and heartbeat do on a failed sample, and keep the synchronous path checks and per-disk waits off the async HTTP executor. Qualify both registration paths with fake loopback CP delivery. The existing synthetic registration injector remains available.

**Sandbox verification.** On Linux x86-64 `7.2.10-sabre+` with Rust and Cargo 1.94.0, formatting, strict offline Clippy, offline Cargo tests (75 passed, seven opt-in tests ignored), the locked offline build and `git diff --check` exited 0. The checksum-pinned source runner and new socket-free adapter differential exited 0. The combined run also passed all seven existing injected Rust request-body sequences. All seven loopback cases stopped at the fake CP bind with `EPERM` before agent startup, so the combined runner exited 1. Live sampling and packaged registration were outside this verification.

**Independent review, 2026-12-17.** Reviewed all four changed files and reran `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` and `cargo build --offline --locked` with sanitized environment and private HOME/data/declarations. All passed (Cargo suite: 75 passed, seven opt-in tests ignored). The pinned Hemlock source runner passed its disk, CPU/RAM, temperature and GPU reference checks; the new two-snapshot adapter differential passed. All seven existing injected request-body sequences and all seven fake-loopback sequences passed. Exact command/log/exit record: Oxana workspace `reviews/witchgrid-native-cpu-independent.{sh,log,rc}`, exit 0, scratch `/tmp/witchgrid-native-cpu-review.vj24IQIZ`. This verifies the standalone adapter composition with injected CPU/RAM, not live sampling or native registration activation. Main fetched at bf54c6156, trial merge clean; merged runtime remains untested. No deployed services or live GPU probes were used.

### Independent replay

From the repository root with the local Cargo cache, stable Linux toolchain and checksum-pinned Hemlock 2.16.0 build:

```bash
set -euo pipefail
umask 077
scratch=$(mktemp -d /tmp/witchgrid-native-inventory.XXXXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
mkdir "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
hml=/tmp/witchgrid-extremes-source.YjovUY/hemlock
clean=(env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" LANG=C
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations")
rust=("${clean[@]}" PATH="$toolchain:/usr/bin:/bin" CARGO_HOME="$scratch/cargo"
  RUSTUP_HOME="$scratch/rustup" CARGO_TARGET_DIR="$scratch/target" cargo)
(
  cd rust-agent
  "${rust[@]}" fmt --check
  "${rust[@]}" clippy --offline -- -D warnings
  "${rust[@]}" test --offline 2>&1 | tee "$scratch/cargo-test.log"
  "${rust[@]}" build --offline --locked
)
lib_test=$(sed -n 's/.*Running unittests src\/lib.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
test -x "$lib_test"
"${clean[@]}" PATH=/usr/bin:/bin /usr/bin/python3 -I rust-agent/tests/run_inventory_source.py \
  "$hml/hemlockc" --rust-cpu-ram-disk-test-bin "$lib_test"
git diff --check

# Also replay the existing injected registration sequences on a loopback-capable host.
main_test=$(sed -n 's/.*Running unittests src\/main.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
test -x "$main_test"
"${clean[@]}" PATH=/usr/bin:/bin /usr/bin/python3 -I rust-agent/tests/run_inventory_source.py \
  "$hml/hemlockc" --rust-cpu-ram-disk-test-bin "$lib_test" --rust-test-bin "$main_test"
```

## Complete standalone Linux hardware sample

**2026-12-17 · Gate 3 prerequisite · starting HEAD `d426fcf`.** [`sample_hardware`](src/inventory/linux/hardware.rs) collects one owned Linux hardware object on a Tokio blocking worker. The caller supplies the canonical and ordered scan paths, trusted absolute command paths and a trusted sysfs root. The differential injects the CPU count and both RAM reads at the worker boundary and runs the existing disk, NVIDIA, AMD and temperature adapters against private inputs. Normal boot and heartbeat continue to use their prior payloads.

### Pinned contract and collection decisions

- At v0.9.7 (`bf54c615694463ba42e10b794ae2649388003ecb`), `agent/hardware.hml::probe` (646–669) reads total and free RAM separately, probes NVIDIA then AMD, probes canonical then scan disks, and samples CPU count and temperature. The hardware object has `role`, `cpu_cores`, `cpu_temp_c`, `ram_total_mb`, `ram_free_mb`, `gpus` and `disks`. NVIDIA keeps CSV row order and its reported indices. AMD keeps JSON member order, starts at the NVIDIA row count, and omits NVIDIA's `used_mb` field. The completed GPU list determines `gpu` or `cpu`. The Linux sampler covers NVIDIA and AMD. Metal remains outside its scope.
- The source treats GPU exec failures and nonzero exits as unavailable vendors and skips short NVIDIA rows and unparseable AMD JSON. Missing disk paths, exec failures, nonzero exits and incomplete disk rows omit that disk. CPU count falls back to one for a nonpositive syscall result. Missing or implausible temperature readings yield null when no valid reading remains. RAM read and narrowing failures and numeric failures in otherwise usable GPU or disk rows prevent a sample. The collector returns a typed error without a hardware object. A fatal NVIDIA parse stops before the AMD command. Existing parser-format limits and sysfs read and containment safeguards still apply.
- Boot calls `probe` with the initial `extra_dirs` before `register_with_cp` and before it starts the heartbeat or HTTP listener (`agent/agent.hml` 498, 634–658, 1005). Each heartbeat calls `probe` with current `live:scan_dirs` after watchdog work and outside the HTTP catch (323–375). Both payloads copy `hw.role` to the top level. A thrown probe error escapes its call path. The source fixture also observes process exit 1 on failed `sysinfo`. The transport catch provides retries for CP failures. The standalone Rust sampler exposes failures to its caller without choosing a boot or heartbeat policy.
- The pinned CP's `/register` upsert replaces both role and hardware (1498, 1542–1553) and defaults omitted values to `worker` and `{}`. Its sample history consumes GPU, RAM, temperature and disk fields (1617–1655), `/nodes` exposes stored role and hardware (1779–1805), and placement and previews use GPU indices and free capacity or free RAM (2333–2345, 4593–4612). A guessed role or CPU/RAM/disk-only payload would overwrite the previous placement inputs.
- **Pending deviations.** The source has no equivalent two-second or 64 KiB GPU capture cutoff. The complete Rust sampler rejects GPU deadline, output limit, capture I/O and successful non-UTF-8 output errors before assigning a role. The existing bounded `df` adapter still treats cutoff, capture I/O and non-UTF-8 stdout as an unavailable disk. These differences require disposition before activation. The oracle includes a valid oversized AMD response that the source posts and the bounded collector rejects.

### Verification and replay

The checksum-pinned Hemlock 2.16.0 compiler and runtime compiled the unchanged v0.9.7 hardware source and verbatim boot probe, registration and heartbeat slices. The existing source fixture substituted fake POST, private commands and syscall samples without a database. The new differential passed 13 boundary observations. It checked the complete mixed object and both roles with a 63 °C linked sysfs reading and ordered disks, AMD renumbering after NVIDIA's nonzero exit, and typed errors for failed free RAM, malformed NVIDIA and AMD readings, and malformed disk numbers. At each tested fatal heartbeat, the source emitted its first POST and stopped before the failing POST. It also verified the oversized AMD deviation. Rust's injected syscall callback confirmed collection ran away from the async executor.

On Linux x86-64 `7.2.10-sabre+` with Rust and Cargo 1.94.0, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (75 passed, eight opt-in tests ignored) and `git diff --check` passed. The socket-free source runner exited 0, including the CPU/RAM/disk, NVIDIA, AMD, mixed-GPU and complete collector differentials. Logs and local verification script are in `/tmp/witchgrid-complete-inventory.jAUctk8I`.

The combined replay passed all seven existing injected request-body sequences. All seven loopback sequences failed before agent startup at fake CP bind with `EPERM` (`Operation not permitted`). The combined runner exited 1. There was no packaged CP or live hardware verification.

Replay from the repo root on a Linux x86-64 host with the local Cargo registry and pinned Hemlock build. Use the same command on a loopback-capable host for independent review.

```bash
set -euo pipefail
umask 077
scratch=$(mktemp -d /tmp/witchgrid-complete-inventory.XXXXXXXX)
mkdir "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
hml=/tmp/witchgrid-extremes-source.YjovUY/hemlock
clean=(env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" LANG=C
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations")
rust=("${clean[@]}" PATH="$toolchain:/usr/bin:/bin" CARGO_HOME="$scratch/cargo"
  RUSTUP_HOME="$scratch/rustup" CARGO_TARGET_DIR="$scratch/target" cargo)
(
  cd rust-agent
  "${rust[@]}" fmt --check
  "${rust[@]}" clippy --offline -- -D warnings
  "${rust[@]}" test --offline 2>&1 | tee "$scratch/cargo-test.log"
)
lib_test=$(sed -n 's/.*Running unittests src\/lib.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
inventory_test=$(sed -n 's/.*Running tests\/inventory.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
main_test=$(sed -n 's/.*Running unittests src\/main.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
oracle=("${clean[@]}" PATH=/usr/bin:/bin /usr/bin/python3 -I -B rust-agent/tests/run_inventory_source.py
  "$hml/hemlockc" --rust-cpu-ram-disk-test-bin "$lib_test" --rust-hardware-test-bin "$lib_test")
"${oracle[@]}" --rust-nvidia-test-bin "$inventory_test" --rust-amd-test-bin "$inventory_test" \
  --rust-mixed-test-bin "$inventory_test"
"${oracle[@]}" --rust-test-bin "$main_test"
```

**Next activation gate.** Resolve trusted command and sysfs paths and the boot and live scan-directory inputs. Decide the behavior for fatal samples and the bounded-command deviations. Then qualify delivery of complete samples at boot and across changing heartbeats with a fake CP and the checksum-pinned packaged CP, including the registry and placement inputs after a failed sample.

### Independent complete-sampler review

Oxana independently reviewed the nine changed files and ran the sanitized `reviews/witchgrid-native-compose-independent.sh` (workspace-relative); log and rc share that prefix, rc 0. `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (75 passed, eight opt-in ignored) and `cargo build --offline --locked` passed. The pinned source runner passed all 13 complete-hardware boundary observations, CPU/RAM/disk and NVIDIA/AMD/mixed adapter differentials, and seven existing request-body plus seven loopback registration sequences. This supersedes sandbox EPERM for those loopback checks only. Scratch: `/tmp/witchgrid-native-compose-review.T1OrbfZQ`. The new complete sampler itself remains standalone; no packaged-CP or native boot/heartbeat activation was tested. Fetched main `bf54c6156` trial-merged the starting HEAD cleanly; merged runtime remains untested.

## Linux hardware registration provider

**2026-12-17 · Gate 3 partial · starting HEAD `312784cdc`.** [Registration](src/registration.rs) now awaits an optional provider for each available base payload. A successful attempt moves the complete hardware object into the request and copies the same sample’s role to the top level. `send_once` returns the provider’s typed error before encoding or dispatching a request. Request construction and CP transport failures keep their existing handling.

Normal `Registration::from_env` passes no provider. The existing boot and heartbeat drivers accept only `Registration<Infallible>`. Only the successful test fixture asserts that collection must succeed. A caller with a fallible provider can make a single attempt and inspect the result. Nina’s decision on fatal collection at boot and on heartbeat remains open. No native activation, configuration switch, retry, shutdown or fallback policy was added.

The existing injector now uses [`sample_hardware_with`](src/inventory/linux/hardware.rs), the blocking worker shared with `sample_hardware`. It injects the online CPU count and two separate RAM reads. Private disk and GPU commands, ordered scan paths and synthetic sysfs trees supply the other inputs. The fixture turns the earlier raw NVIDIA and sensor outputs into executable and sysfs fixtures before starting the agent. The mixed GPU commands and linked sysfs trees come directly from the [unchanged source runner](tests/run_inventory_source.py). Captured Hemlock payloads supply the expectations. The injector no longer assembles a second hardware object or chooses a role.

### Verification and replay

- On Linux x86-64 `7.2.10-sabre+` with Rust and Cargo 1.94.0, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (77 passed, eight opt-in tests ignored), `cargo build --offline --locked` and `git diff --check` passed. An additional `cargo clippy --offline --all-targets -- -D warnings` exited 101 on the pre-existing `items_after_test_module` lint in unchanged `src/process.rs` at lines 554 and 573.
- The checksum-pinned Hemlock 2.16.0 compiler and runtime rebuilt the v0.9.7 source oracle at `bf54c615694463ba42e10b794ae2649388003ecb`. The source, CPU/RAM/disk, NVIDIA, AMD, mixed GPU, 13 complete hardware observations and separate 12-tree temperature differential passed.
- The first sandbox run passed seven request-body comparisons and exited 1 when all seven loopback binds failed with `EPERM`. The approved loopback-capable replay exited 0. All seven sequences matched at both boundaries, covering seven boot and eleven heartbeat payloads at each. The fake CP received the full hardware object and both role fields through `run_agent`. Cases include a CPU boot followed by GPU heartbeats, reordered NVIDIA devices, changed AMD offsets, changing CPU and scan paths, and linked sensor readings of 63, 66 and 52 °C.
- Before serving each sequence, the fixture submitted a separate failed attempt against the bound fake CP. Injected `EIO` on the second RAM read reached the caller as `HardwareError::Memory` with `MemoryField::Free` and the original OS error. Nonblocking accept returned `WouldBlock`, so the failed attempt queued no connection. A socket-free regression also checks that the error prevents request construction. These checks make no decision about subsequent attempts.
- A separate private loopback recorder checked the ordinary debug binary with an empty command directory, disposable state and synthetic credentials. Both authenticated boot and the first heartbeat had the exact existing envelope with no hardware or role. Local evidence is under `/tmp/witchgrid-registration-provider.i0TyO5EA` in `cargo-test.log`, `registration-final.log`, `temperature-oracle.log`, `normal-registration.rb` and `normal-final.log`.

Replay from `rust-agent/` with a private Cargo cache and loopback sockets available.

```bash
set -euo pipefail
umask 077
scratch=$(mktemp -d /tmp/witchgrid-registration-provider.XXXXXXXX)
mkdir "$scratch"/{home,tmp,data,declarations,cargo,rustup}
cp -a /home/nbeerbower/.cargo/registry "$scratch/cargo/"
toolchain=/home/nbeerbower/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin
hml=/tmp/witchgrid-extremes-source.YjovUY/hemlock
clean=(env -i HOME="$scratch/home" TMPDIR="$scratch/tmp" LANG=C
  WITCHGRID_DATA_DIR="$scratch/data" WITCHGRID_LOCAL_SERVICES="$scratch/declarations")
rust=("${clean[@]}" PATH="$toolchain:/usr/bin:/bin" CARGO_HOME="$scratch/cargo"
  RUSTUP_HOME="$scratch/rustup" CARGO_TARGET_DIR="$scratch/target" cargo)
"${rust[@]}" fmt --check
"${rust[@]}" clippy --offline -- -D warnings
"${rust[@]}" test --offline 2>&1 | tee "$scratch/cargo-test.log"
"${rust[@]}" build --offline --locked
lib_test=$(sed -n 's/.*Running unittests src\/lib.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
main_test=$(sed -n 's/.*Running unittests src\/main.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
inventory_test=$(sed -n 's/.*Running tests\/inventory.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
temp_test=$(sed -n 's/.*Running tests\/inventory_cpu_temp.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
oracle=("${clean[@]}" PATH=/usr/bin:/bin /usr/bin/python3 -I -B tests/run_inventory_source.py "$hml/hemlockc")
"${oracle[@]}" --rust-hardware-test-bin "$lib_test" --rust-cpu-ram-disk-test-bin "$lib_test" \
  --rust-nvidia-test-bin "$inventory_test" --rust-amd-test-bin "$inventory_test" \
  --rust-mixed-test-bin "$inventory_test" --rust-test-bin "$main_test"
"${oracle[@]}" --cpu-temp-only "$temp_test"
git diff --check
```

**Remaining gates.** Resolve the boot and heartbeat collection policy with Nina, trusted native paths and live scan inputs, and the bounded-command differences before activation. Packaged CP registry and placement behavior, live hardware and merged-tree runtime remain unverified for this milestone.

## Packaged CP hardware registration

**2026-12-17 · Gate 3 partial · starting HEAD `272e89f9e`.** The Linux [test injector](src/registration.rs) supplied successful complete samples to `Registration::from_env_with_hardware` through the existing `run_agent` boot and heartbeat paths. The [source runner](tests/run_inventory_source.py) now accepts `--packaged-cp` after the usual request-body and fake-CP checks. The [packaged test](../tests/integration/check_cp_inventory.py) reuses the same seven source sequences, fake commands, synthetic sysfs trees and injected CPU and RAM reads. It acknowledges each observation before the next probe can run, so a slow reader cannot miss an intermediate update. Heartbeat timing is outside this check.

Each sequence used a new [CP fixture](../tests/integration/test_cp_stop_grace.py) with a private database, HOME, synthetic secret and loopback sockets. The launcher checked the copied Linux x86-64 CP against SHA-256 `3c30cf3e3578749263eae400946a9103e5fed34d2a1f8e9112f595fe681259de` and required `/healthz` version `0.9.7`. An anonymous registration had to return 401 and leave the registry empty.

Seven boot registrations and eleven heartbeats matched the pinned Hemlock source observations. After each update the test required one node, compared the top-level role and complete parsed `hardware_json` in read-only SQLite, and checked the public `GET /nodes` hardware, both roles, Rust version and advertised URL. The raw AMD entries omit `used_mb`. The CP adds it to the public view as `total_mb - free_mb`. Coverage includes reordered NVIDIA rows, mixed NVIDIA/AMD renumbering, changing CPU counts and disk paths, and linked sensor readings of 63, 66 and 52 °C.

One temporary `local` declaration requested 17,408 MB. The same CP profile and node produced these `POST /api/placement_preview` results without a service start.

| Observation | Registered role | Free VRAM in reported order | Preview |
| --- | --- | --- | --- |
| Boot | `cpu` | No GPUs | No single GPU fits |
| First heartbeat | `gpu` | GPU 7 with 18,432 MB, GPU 2 with 512 MB | Selected GPU 7 |
| Second heartbeat | `gpu` | GPU 2 with 1,024 MB, GPU 7 with 16,384 MB | No single GPU fits |

### Verification and replay

The [sandbox run](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-provider-cp-sandbox.log) exited 1 on seven fake CP socket denials (`EPERM`) before the packaged tests. The [loopback-capable replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-provider-cp.log) [exited 0](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-provider-cp.rc) on Linux x86-64 with Rust/Cargo 1.94.0 and Python 3.10.12. The [replay script](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-provider-cp-independent.sh) uses the cached Cargo registry, temporary target and private test directories.

```bash
/usr/bin/setsid --wait /bin/bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-provider-cp-independent.sh
```

- `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (77 passed, nine opt-in tests ignored), `cargo build --offline --locked` and `git diff --check` passed.
- The pinned v0.9.7 source runner passed the CPU/RAM/disk, NVIDIA, AMD and mixed comparisons, 13 complete hardware observations, seven request-body sequences and seven fake loopback sequences. The separate 12-tree temperature run passed.
- All seven packaged CP sequences passed in 12.140 seconds. Both existing packaged CP recording-agent stop cases passed with and without auth. This was the implementation run. Separate independent review remains pending.

**Independent review.** Oxana reviewed the five-file increment and replayed `bash reviews/witchgrid-provider-cp-independent.sh` from her workspace. `reviews/witchgrid-provider-cp-independent.{log,rc}` records exit 0, scratch `/tmp/witchgrid-provider-cp-review.AsxQfdOL`: fmt, strict offline Clippy, all 77 regular Rust tests, locked build, pinned source and fake-loopback comparisons, 12 temperature trees, seven packaged CP sequences (12.164 s) and both stop regressions passed. No repo or replay-scratch processes remained. Starting HEAD trial merge against fetched main `bf54c6156` was clean; merged runtime remains untested. The preview-only executable is never intentionally started; its relative sentinel is not an independent proof of no launch, so this evidence qualifies preview responses, not workload placement.

**Scope.** Normal startup still supplies no hardware provider. Collection failure and retry policy, post-failure registry state, native paths and activation, live hardware, workload placement and merged-tree runtime remain open. No production Rust, Hemlock or legacy Python behavior changed.

## Standalone Linux hardware inputs

**2026-12-17 · Gate 3 partial · starting HEAD `f41cbed24`.** The read-only [`HardwareConfig` adapter](src/inventory/linux/config.rs) returns owned `HardwareInputs` for the existing complete Linux sampler. It takes a caller-trusted absolute Linux root without `..` components. It derives `usr/bin/{df,nvidia-smi,rocm-smi}` and `sys` beneath that root, including paths to missing commands. Hemlock searches `PATH` for the three command names. The fixed layout is a Rust assumption that still needs deployment qualification. The caller owns trust in the tree and links. The adapter does no discovery, directory creation, probing or database writes.

| Step | v0.9.7 source and Rust behavior |
| --- | --- |
| Boot | `agent/agent.hml` lines 459–461 and 498. `from_env` snapshots `WITCHGRID_MODEL_DIR` or the home-based default. `boot_inputs` uses colon-split `WITCHGRID_MODEL_DIRS_EXTRA` with spaces, tabs, CR and LF trimmed, empty entries dropped and duplicates preserved. |
| Initial publication | Lines 616–630. `initial_scan_dirs` reads `scan_dirs_extra` from the supplied SQLite connection, falling back to the boot extras for a missing, empty or malformed setting. It ignores stale live state. Only the test fixture publishes this value. |
| Later samples | Lines 305–317 and 341. Each `heartbeat_inputs` call reads `live:scan_dirs` anew. A missing, empty or malformed setting yields an empty list. The canonical path stays fixed. |

Rust requires UTF-8 model configuration and JSON arrays of strings. It surfaces SQL errors and valid JSON of an unsupported shape to the caller. Hemlock's generic JSON reader accepts other shapes. Those inputs and diagnostic text remain outside the parity claim.

The [focused runner](tests/run_inventory_source.py) checked the Hemlock 2.16.0 compiler and runtime and both source blobs at `bf54c615694463ba42e10b794ae2649388003ecb` by SHA-256. The [fixture](tests/inventory_inputs_source.hml) compiles verbatim environment, settings, override, publication and probe call slices from `agent/agent.hml` and the SQLite schema and accessors from `agent/services.hml`. It uses in-memory SQLite, stubs catalog scanning and records the arguments at `probe`. Six boot inputs and 54 subsequent inputs matched, including an explicit empty override, literal whitespace, relative paths, an embedded colon, repeated paths and a fresh edit before each clear or fallback. A separate Rust test changed the live row between three successful `sample_hardware_with` calls using private commands, synthetic sysfs and injected CPU/RAM. It checked the canonical disk followed by one, three and zero scan disks in order.

On Linux x86-64 with Rust/Cargo 1.94.0 and Python 3.10.12, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo test --offline` (80 passed, ten opt-in ignored), the focused source comparison and `git diff --check` passed. The focused run exercised the new ignored test. To repeat it from `rust-agent/` using the private Cargo and Python environment in the [provider replay](#linux-hardware-registration-provider), run the following after the logged Cargo test.

```bash
lib_test=$(sed -n 's/.*Running unittests src\/lib.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
test -x "$lib_test"
python=("${clean[@]}" PATH=/usr/bin:/bin /usr/bin/python3 -I -B -u)
"${python[@]}" tests/run_inventory_source.py "$hml/hemlockc" --inputs-only "$lib_test" 2>&1 | tee "$scratch/inputs.log"
```

Normal boot and heartbeat still supply no hardware provider. The catalog writer, native activation, collection failure and retry policy, bounded-command differences, post-failure registry behavior and full replacement remain open. This run made no loopback, packaged CP, live hardware or merged-tree claim.

## Standalone NVIDIA compute-app parser

**2026-12-17 · Gate 3 partial · starting HEAD `7acc1b6d4`.** The [parser](src/inventory/compute_apps.rs) accepts a supplied `NvidiaOutput` and a slice of optional UUID/index pairs. An empty slice covers a null or empty GPU list. A GPU with no UUID keeps its slot, so a nonempty list with no usable keys still parses rows. Unavailable commands, nonzero exits and empty output yield an empty array.

The [20 shared cases](tests/fixtures/inventory_compute_apps_cases.json) exercise `agent/hardware.hml::str_is_digits` and `probe_compute_apps` at v0.9.7 lines 424–433 and 465–495. Rows split on LF and literal commas. The first three fields use Hemlock’s space, tab, CR and LF trim. The probe skips short rows. Both numeric fields must contain only ASCII digits and be nonempty before either is converted. An empty third field counts, extra fields are ignored and a final newline is optional. The last matching UUID supplies the index, including for an empty key. Unknown keys give `-1`. Order, repeated rows, repeated PIDs and zero values survive.

A leading zero selects octal. After both digit checks, a GPU key named `has` hides the source lookup method and causes an exception even for an unrelated UUID. Otherwise PID conversion precedes memory conversion. Invalid octal digits and out-of-range i32 values fail the entire batch. Rust returns a typed error with a one-based line and, for numeric failures, the field. The fixture checks the exact Hemlock exception separately. Rust does not reproduce diagnostic strings.

The [focused runner](tests/run_inventory_source.py) compiles a [small caller](tests/inventory_compute_apps_source.hml) beside the unmodified `agent/hardware.hml` from commit `bf54c615694463ba42e10b794ae2649388003ecb`. It verifies SHA-256 for the source (`0dc021a8c74e4880b54f5410fe066ca7100aa0807567a8738191c5af28092b7e`), Hemlock 2.16.0 `hemlockc` (`68123ac01687d14e2bae20123c1d3f4f24269b1b7c59ff446a6d5d055deef884`) and `libhemlock_runtime.a` (`b7797f9e60c88891aface160c3a492007b1f7fda9aa990e55c586ee3e305d929`). Runtime PATH contains only the fake `nvidia-smi` or is an empty directory. The runner checks exact arguments and invocation counts, empty stderr and complete JSON observations before sending them to the [Rust comparison](tests/inventory.rs). Thirteen arrays with 25 rows in total and seven exceptions matched the fixtures.

On Linux x86-64 with Rust/Cargo 1.94.0 and Python 3.10.12, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo clippy --offline --test inventory -- -D warnings`, `cargo test --offline` (81 passed, 11 opt-in ignored), the new opt-in differential and `git diff --check` exited 0. To repeat the focused comparison from `rust-agent/`, use the private environment and logged Cargo test in the [provider replay](#linux-hardware-registration-provider).

```bash
inventory_test=$(sed -n 's/.*Running tests\/inventory.rs (\(.*\))$/\1/p' "$scratch/cargo-test.log")
test -x "$inventory_test"
"${clean[@]}" PATH=/usr/bin:/bin /usr/bin/python3 -I -B -u tests/run_inventory_source.py \
  "$hml/hemlockc" --compute-apps-only "$inventory_test"
```

Evidence covers supplied UTF-8 text without embedded NUL, string UUIDs and i32 indices. Arbitrary dynamic GPU objects, byte capture and packaged or live behavior remain unverified. No compute-app collection, process attribution, unmanaged inventory, kill route or registration change was added. Native activation and collection failure policy remain open, as do engine, storage, platform, CP, CLI and release qualification. No full oracle or merged-tree replay was run for this slice.

## Standalone Linux NVIDIA compute-app command adapter

**2026-12-17 · Gate 3 partial · starting HEAD `d18cf11cb`.** [`run_nvidia_compute_apps`](src/inventory/linux/nvidia.rs) takes a trusted absolute executable path and the [parser’s supplied GPU mapping](src/inventory/compute_apps.rs). An empty slice represents null or empty GPUs and skips execution. A nonempty slice still runs the query when all UUIDs are missing. The only arguments are `--query-compute-apps=pid,used_memory,gpu_uuid` and `--format=csv,noheader,nounits`. The adapter never searches PATH or discovers GPUs. It uses the existing [bounded capture](src/inventory/linux/gpu_command.rs) and passes the result to the existing parser. A spawn failure or unsuccessful exit yields no rows. `ComputeAppsError` distinguishes capture failures from the parser’s typed batch errors.

The [focused oracle](tests/run_inventory_source.py) used the source, compiler and runtime SHA-256 pins in the [parser record](#standalone-nvidia-compute-app-parser). It compiled the unmodified v0.9.7 `agent/hardware.hml` with Hemlock 2.16.0 and invoked `probe_compute_apps` with a private fake `nvidia-smi` or an empty PATH directory. The [Rust comparison](tests/inventory.rs) still checks every source observation and parser result. It now also runs the adapter with a private executable or missing absolute path and requires the same rows or typed parse error. Both sides checked the exact query and call count.

| Input | Cases | Observed result |
| --- | ---: | --- |
| Successful command, including empty stdout | 16 | Nine arrays with 25 rows in total and seven parse exceptions |
| Exit 9 after valid and invalid rows | 1 | Empty array |
| Missing executable | 1 | Empty array |
| Null or empty GPU list | 2 | No invocation, empty array |

**Rust-only safeguards.** The [command tests](tests/inventory/nvidia_command.rs) checked relative-path rejection, C locale, null stdin and stderr, exactly 65,536 stdout bytes accepted, one extra byte rejected, an active writer stopped before the deadline, invalid UTF-8 after a valid row and a two-second timeout after a valid row and closed stdout. They verified that each recorded direct child was gone on return. These limits and cleanup checks make no claim about Hemlock behavior. The generic capture I/O error was not fault-injected.

On Linux x86-64 with Rust/Cargo 1.94.0 and Python 3.10.12, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo clippy --offline --test inventory -- -D warnings`, `cargo test --offline` (86 passed, 11 opt-in ignored), the focused comparison (20 cases, one ignored Rust test run explicitly) and `git diff --check` exited 0. Repeat the [parser replay](#standalone-nvidia-compute-app-parser) with the newly built inventory test executable and the same `--compute-apps-only` option.

Only the private test harness calls the adapter. The parser’s UTF-8, UUID and index limits still apply. No live collection, attribution, unmanaged inventory, kill route, registration activation or policy change. Independent review and replay passed the same fmt, strict Clippy (including the inventory harness), full Rust tests and fresh 20-case pinned-source comparison (rc0; `reviews/witchgrid-compute-adapter-independent.log` in the maintainer workspace). The full and packaged oracles, merged runtime and hardware qualification remain open for this increment.

## Standalone NVIDIA unmanaged process parser

**2026-12-17 · Gate 3 partial · starting HEAD `90ffb30b7`.** [`parse_unmanaged_procs`](src/inventory/unmanaged.rs) takes supplied GPU UUID/index entries, known i32 PIDs, optional NVIDIA output and a fixed per-PID snapshot of ports, decoded command line and optional owner query result. Empty GPU lists and missing, unsuccessful or empty queries yield no rows. The parser skips short rows and converts the PID before filtering. A known PID bypasses VRAM conversion, UUID lookup and metadata processing. Remaining rows retain order and duplicates. The last matching UUID supplies the index, with `-1` for unknown keys.

The first digit-only `--port N` or `--port=N` value adds a port only when positive and absent. Missing owner data defaults to an empty name and UID `-1`. A failed UID conversion keeps the assigned name. Uncaught PID, VRAM, lookup and command-port failures discard the batch. Rust reports the one-based line, field and error kind. The [14 shared cases](tests/fixtures/inventory_unmanaged_cases.json) check complete rows and exact source exceptions separately from Rust diagnostics.

**Extracted/injected source evidence.** The [runner](tests/run_unmanaged_source.py) reuses the [compute-app oracle’s SHA-256 pins](#standalone-nvidia-compute-app-parser) for v0.9.7 `agent/hardware.hml`, Hemlock 2.16.0 and its runtime. It extracts `str_is_digits`, `port_from_cmdline` and `probe_unmanaged_procs` (lines 424–433, 440–458 and 497–579). The [caller](tests/inventory_unmanaged_source.hml) supplies in-memory replacements for `exec_argv`, `listening_ports_by_pid` and `read_cmdline` with an empty runtime PATH. Seven arrays (12 rows) and seven exceptions matched. Hemlock’s whole-array serializer reported a circular reference when repeated PIDs shared a ports array. The caller serializes each row after the probe returns. This checks row values and order only. Full-probe execution and registration serialization remain open.

On Linux x86-64 with Rust/Cargo 1.94.0 and Python 3.10.12, `cargo fmt --check`, `cargo clippy --offline -- -D warnings`, `cargo clippy --offline --test inventory -- -D warnings`, `cargo test --offline` (87 passed, 12 opt-in ignored), the focused differential and `git diff --check` exited 0. To replay from `rust-agent/`, use the private environment and inventory test executable from the [compute-app parser replay](#standalone-nvidia-compute-app-parser).

```bash
"${clean[@]}" PATH=/usr/bin:/bin /usr/bin/python3 -I -B -u tests/run_unmanaged_source.py \
  "$hml/hemlockc" "$inventory_test"
```

Evidence is limited to the supplied UTF-8 text, typed identities and static metadata. No native collection, attribution, kill route, registration or policy change. Independent maintainer replay passed fmt, strict Clippy (including the inventory test target), the full offline Rust suite and all 14 fresh extracted/injected oracle cases (rc0; `reviews/witchgrid-unmanaged-parser-independent.log` in the maintainer workspace). The replay used a fresh private HOME and target directory. Full and packaged oracle replay, merged runtime and native collection remain unverified.

## Standalone Linux NVIDIA unmanaged query adapter

**2026-12-18 · Gate 3 partial · starting HEAD `83c430fe5`.** [`run_nvidia_unmanaged_procs`](src/inventory/linux/nvidia.rs) accepts a trusted absolute executable, one optional UUID/index pair per GPU, known PIDs and a fixed per-PID metadata map. It skips an empty GPU slice before executable validation. Any nonempty slice, including one with no UUIDs, triggers one query with `--query-compute-apps=pid,process_name,used_memory,gpu_uuid` and `--format=csv,noheader,nounits`. Only the test harness calls the adapter.

The [shared command runner](src/inventory/linux/gpu_command.rs) returns capture errors directly. The returned `UnmanagedCommandOutput` owns stdout so process names can borrow from it. Its `parse()` method uses the [unchanged parser](src/inventory/unmanaged.rs) and returns rows or a typed batch error without further I/O. Missing commands, nonzero exits and empty stdout yield no rows.

The [Linux command tests](tests/inventory/nvidia_command.rs) record the argument count and values for each invocation of a private fake executable. They check the C locale, null stdin and stderr, and that the recorded direct child is gone on return. They also cover relative-path rejection, accepting 65,536 stdout bytes, rejecting one extra byte, stopping an active writer before the deadline, invalid UTF-8 after a valid row and the two-second timeout after a valid row and closed stdout. These are Rust safeguards. Generic capture I/O failure was not fault-injected.

The [inventory comparison](tests/inventory.rs) now requires the command result to equal the pure parser result for all [14 cases](tests/fixtures/inventory_unmanaged_cases.json). The [extracted/injected oracle](tests/run_unmanaged_source.py) used the [same source, compiler and runtime pins](#standalone-nvidia-compute-app-parser). Three nonempty batches contained 12 rows. Four empty batches covered empty GPUs, a missing executable, exit 9 and empty output. Seven source exceptions matched the existing expectations and the corresponding Rust errors agreed on line, field and kind. The Hemlock caller injects query and PID data. Only the Rust side starts fake commands.

**Serialization remains open.** Hemlock reported a circular reference for whole-array serialization when repeated PIDs shared a ports array. The [caller](tests/inventory_unmanaged_source.hml) encodes each row individually after the batch returns. This comparison covers values and order. It does not qualify whole-array or registration serialization, and no deviation was approved.

On Linux x86-64 with Rust/Cargo 1.94.0, Python 3.10.12 and Hemlock 2.16.0, the following checks passed using a private HOME, temporary fixtures, an offline registry copy and a fresh target. Cargo passed 92 tests and ignored 12 opt-in tests. The source runner then ran and passed `unmanaged_samples_match_pinned_source` separately. The [replay script](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-unmanaged-adapter-result.sh) defines the arrays and paths below and verifies input hashes.

```bash
"${rust[@]}" fmt --check
"${rust[@]}" clippy --offline --locked -- -D warnings
"${rust[@]}" clippy --offline --locked --test inventory -- -D warnings
/usr/bin/setsid --wait "${rust[@]}" test --offline --locked 2>&1 | tee "$output/cargo-test.log"
inventory_test=$(sed -n 's/.*Running tests\/inventory.rs (\(.*\))$/\1/p' "$output/cargo-test.log")
"${python[@]}" tests/run_unmanaged_source.py "$hml/hemlockc" "$inventory_test"
git diff --check "$base"
```

Evidence remains limited to the corpus, UTF-8 text without embedded NUL, typed identities and static metadata. No live GPU or PID metadata collection, attribution, kill route, registration activation or policy change. PATH selection, failure policy, full-probe and packaged behavior, merged runtime and deployment qualification remain open. Independent maintainer replay passed fmt, strict Clippy (including the inventory test target), 92 Cargo tests (12 opt-in ignored) and all 14 fresh extracted/injected oracle cases (rc0; `reviews/witchgrid-unmanaged-adapter-independent.log` in the maintainer workspace). Fresh private HOME, fixtures and target: `/tmp/witchgrid-unmanaged-adapter.E1ezKw6I`. Reviewed all six changed files; original parser, capture runner, corpus and source oracle were unchanged.

## Standalone listening port parser

**2026-12-18 · Gate 3 partial · starting HEAD `7b05cbbd9`.** [`parse_listening_ports_by_pid`](src/inventory/ports.rs) takes an optional `SsOutput` containing only exit code and stdout. An unavailable command, nonzero exit or empty stdout returns an empty map. The unmanaged parser and command adapter still take caller-supplied metadata.

The source searches for the substring `LISTEN` anywhere on each LF-delimited line. It splits on literal spaces, trims each part and drops empty parts. Tabs inside a part stay there. It takes the suffix after the last colon of the fourth token and skips empty or non-ASCII-digit suffixes. It converts that suffix to i32 **before** looking for PIDs. A leading zero selects octal. Invalid octal and overflow discard the batch, even on a line without a visible PID. Rust returns the error kind and one-based line. There is no TCP port range check.

Every `pid=` substring on the original line counts, including one inside `ppid=`. The immediately following ASCII digit run is the key. Empty runs are ignored, `007` and `7` stay distinct and long keys need no integer conversion. Equal port values appear once per key in first-seen order.

The [focused runner](tests/run_inventory_source.py) verified the [existing v0.9.7 source and Hemlock 2.16.0 pins](#standalone-nvidia-compute-app-parser) and the SHA-256 of [lines 335–397](../agent/hardware.hml#L335-L397) including the final LF (`756854d89c9cf991acf6f36ff3896c2c8b3c59cabd2d0aced9c746aec4204153`). It compiled those bytes verbatim in a [caller](tests/inventory_ports_source.hml) with an in-memory `exec_argv` and empty runtime PATH. Each of the [12 cases](tests/fixtures/inventory_ports_cases.json) recorded one request for `["ss", "-Hltnp"]`. Ten complete maps and two exact exceptions matched the corpus. The [Rust differential](tests/inventory.rs) checked the fresh maps and the corresponding typed errors. Coverage includes IPv4, IPv6, wildcard addresses, shared sockets, duplicates, redaction, malformed lines and failed or absent commands.

On Linux x86-64 with Rust/Cargo 1.94.0 and Python 3.10.12, formatting, both strict Clippy commands below, Cargo tests (93 passed, 13 opt-in ignored), the separately selected ports differential and `git diff --check` passed. The [offline replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ports-parser-result.sh) uses a fresh private HOME, data, crate copy, target, cached registry copy and fixtures.

```bash
cargo fmt --check
cargo clippy --offline --locked -- -D warnings
cargo clippy --offline --locked --test inventory -- -D warnings
cargo test --offline --locked
/usr/bin/python3 -I -B -u tests/run_inventory_source.py "$hml/hemlockc" --ports-only "$inventory_test"
```

A separate `cargo clippy --offline --locked --all-targets -- -D warnings` check exited 101 on `clippy::items_after_test_module` in unchanged `src/process.rs:554`. The same check failed identically on a private archive of the starting commit.

Independent maintainer replay (`reviews/witchgrid-ports-parser-independent.log`, rc0; scratch `/tmp/witchgrid-ports-parser.8oCVr2ny`) passed fmt, both strict Clippy commands, 93 Cargo tests (13 opt-in ignored) and the fresh 12-case extracted-source oracle. Reviewed parser, corpus, oracle harness and additive test changes.

Evidence covers supplied UTF-8 text without embedded NUL. No live `ss`, procfs metadata, attribution, kill route, registration or policy change. Command capture, full-probe and packaged behavior remain unverified. **Next bounded gate** is a standalone Linux command adapter tested only with private fake executables, including exact argv, capture bounds and failure handling.

## Standalone Linux listening port command adapter

**2026-12-18 · Gate 3 partial · starting HEAD `046dd3121`.** [`run_listening_ports`](src/inventory/linux/ports.rs) accepts a trusted absolute executable path and runs one command with the sole argument `-Hltnp`. It shares the existing [bounded capture helper](src/inventory/linux/gpu_command.rs) and delegates to the unchanged [listening port parser](src/inventory/ports.rs). Missing executables, unsuccessful exits and empty successful stdout yield an empty map when capture completes. `ListeningPortsError` preserves capture failures and the parser's typed line and error kind separately.

The [inventory comparison](tests/inventory.rs) retains the original assertions and also checks the adapter result against the pure parser for all 12 shared cases. Each available fake executable logs exactly one argument and invocation. The [new command tests](tests/inventory/ports_command.rs) check the C locale, null stdin and stderr, relative-path rejection, acceptance of exactly 65,536 stdout bytes, rejection of an extra byte, an active writer stopped before the deadline, invalid UTF-8 after a valid row and the two-second deadline after a valid row and closed stdout. Each started command records its own PID and the tests check that the direct child is gone on return. These capture bounds and cleanup checks are Rust safeguards. Generic capture I/O errors were not fault-injected.

The source oracle uses the same extracted function, source and compiler/runtime hashes, in-memory command stub and empty runtime PATH documented in the [parser record](#standalone-listening-port-parser). Ten complete maps and two exact Hemlock exceptions matched; the Rust comparison additionally exercised the fake command adapter. Only the test harness calls the new adapter. The shared capture helper, parser, corpus and Hemlock runner are unchanged.

The isolated replay exited 0 on Linux x86-64 with Rust/Cargo 1.94.0, Python 3.10.12 and Hemlock 2.16.0. `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings`, `cargo test --offline --locked` (98 passed, 13 opt-in ignored), the separately selected `--ports-only` differential and `git diff --check` passed. The script pins all 64 Cargo/source/test inputs and checks their integrity before and after the replay. The requested reviews directory was read-only in this session. [Replay script](/tmp/witchgrid-ports-adapter-artifacts/witchgrid-ports-adapter-result.sh), [replay log](/tmp/witchgrid-ports-adapter.6nPScDPj/output/replay.log), [report](/tmp/witchgrid-ports-adapter-artifacts/witchgrid-ports-adapter-result.md). The existing all-target Clippy finding in `src/process.rs:554` remains out of scope. Independent maintainer review and replay passed: `reviews/witchgrid-ports-adapter-independent.log` (rc0), scratch `/tmp/witchgrid-ports-adapter.wwqbR5HQ`; fmt, both strict Clippy commands, 98 Cargo tests (13 opt-in ignored), and the 12-case pinned source oracle. Reviewed the adapter, fake fixtures and retained parser assertions; replay script/report copied into the maintainer reviews directory.

Evidence is limited to the supplied fixtures and UTF-8 parser inputs without embedded NUL. Live `ss`, process metadata, attribution, kill routes, native registration activation and collection failure policy remain open. Full-probe, packaged and deployed behavior remain unverified. **Next bounded gate** is a standalone parser of supplied NUL-separated command-line bytes with an extracted/injected `read_cmdline` oracle and private byte fixtures.

## Standalone command-line byte parser

**2026-12-18 · Gate 3 partial · starting HEAD `58075a9a4`.** [`parse_cmdline`](src/inventory/cmdline.rs) accepts optional supplied bytes and returns raw bytes. An unavailable read yields an empty result. Only NUL-terminated segments contribute. Leading empty segments add no spaces, and later empty segments add a space when the accumulated Hemlock string length is positive. The source counts non-continuation bytes for that length even in malformed UTF-8. The final trim removes only ASCII space, tab, LF and CR from the ends. Interior whitespace and malformed UTF-8 bytes survive. The Rust return type preserves these bytes without replacement or rejection.

The [focused oracle](tests/run_cmdline_source.py) verifies the pinned v0.9.7 hardware source and the Hemlock 2.16.0 compiler/runtime hashes used by the inventory oracle. It extracts `read_cmdline` lines 402–422 (SHA-256 `6834edcc02e0c22949007240ae2593cce1527056b606bbc6a4b485cf23281434`) and redirects only the file path expression to `cmdline.bin` in each private fixture directory. The original open, binary read, close, conversion, exception handling and trim execute in compiled Hemlock. The [caller](tests/inventory_cmdline_source.hml) serializes the returned string's bytes as a numeric array. The [15 cases](tests/fixtures/inventory_cmdline_cases.json) cover missing-file and directory read errors, empty input, NUL placement, unterminated tails, trimming, valid UTF-8 and malformed bytes including continuation-only segments. All source results and the selected Rust differential matched exactly. The two existing failure modes observed in Hemlock return empty bytes. Null buffers, allocation failures and close failures were not fault-injected.

Evidence covers the supplied byte fixtures and the raw string result. Conversion of malformed output into the existing unmanaged parser's UTF-8 metadata or registration JSON remains open. No live process metadata collection, GPU or listening-port collection, attribution, kill route, registration activation or policy change. **Next bounded gate** is a standalone command-line file reader over a caller-supplied private fixture path, with open/read failure handling and explicit disposition of read limits before native procfs collection.

The isolated replay exited 0 on Linux x86-64 with Rust/Cargo 1.94.0, Python 3.10.12 and Hemlock 2.16.0. `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings`, and `cargo test --offline --locked` (101 passed, 14 opt-in ignored) passed. The separate pinned source comparison ran the ignored cmdline differential against fresh Hemlock output. Input integrity, original Hemlock source integrity and `git diff --check` passed. [Replay script](/tmp/witchgrid-cmdline-parser-artifacts/result.sh), [report](/tmp/witchgrid-cmdline-parser-artifacts/result.md), [log](/tmp/witchgrid-cmdline-parser.EeRadN6U/output/replay.log). Independent maintainer review and replay passed: `reviews/witchgrid-cmdline-parser-independent.log` (rc0), scratch `/tmp/witchgrid-cmdline-parser.MuaYVa1f`; fmt, both strict Clippy commands, 101 Cargo tests (14 opt-in ignored), and the 15-case pinned source oracle. Reviewed the parser, fixture corpus, extraction boundary and retained assertions. Replay script/report copied to maintainer reviews. This is standalone byte parity, not live collection or registration parity.

## Standalone Linux command-line file reader

**2026-12-18 · Gate 3 partial · starting HEAD `ad8fbc3c6`.** [`read_cmdline`](src/inventory/linux/cmdline.rs) reads a caller-supplied absolute path in a trusted, static private fixture tree. Missing or failed metadata/open/read operations yield empty bytes. A directory is allowed through to the Linux read operation, whose failure also yields empty bytes. A read failure after some bytes have arrived discards the entire input. Successful reads use the existing `parse_cmdline` unchanged and return raw bytes, preserving malformed UTF-8.

The prototype reads at most 65,537 bytes to accept exactly 65,536 and detect overflow without truncation. `CmdlineReadError` distinguishes relative paths, unsupported file types (including final symlinks) and excess input. File type is checked before open and on the opened descriptor. The open uses `O_NOFOLLOW | O_NONBLOCK`. The fixture trust assumption includes parent paths and the absence of concurrent mutation. These bounds and path restrictions await disposition before native collection. The reader has no wall-clock read deadline or adversarial path containment guarantee.

The existing [oracle runner](tests/run_cmdline_source.py) continues to extract the checksum-pinned v0.9.7 `hardware.hml` lines 402–422 and substitutes only the `/proc/<pid>/cmdline` path expression with `cmdline.bin`. It retains the existing 15-case parser differential. The expanded reader test uses those same files and observes the same compiled Hemlock 2.16.0 function, including two generated raw-input boundary fixtures of 65,536 and 65,537 bytes. Actual Hemlock returned `[97, 255]` for both boundary fixtures. Rust accepts the exact limit and returns `InputLimit` for the extra byte. The normal Rust suite also checks the full shared corpus, relative path, final symlink and FIFO refusal, and an injected read error after a complete NUL-terminated argument.

The final isolated replay exited 0 on Linux x86-64 with Rust/Cargo 1.94.0, Python 3.10.12 and Hemlock 2.16.0. Fmt, both requested strict offline locked Clippy checks, the full Cargo suite (104 passed, 15 opt-in ignored), both actual source differentials (15 parser cases and 17 reader file cases with the intentional overflow refusal), input and original source integrity, and `git diff --check` passed. The first replay stopped when the sandbox denied a private Unix socket in the path safeguard test. The final test uses a private FIFO created with the installed coreutils. [Replay script](/tmp/witchgrid-cmdline-reader-artifacts/result.sh), [report](/tmp/witchgrid-cmdline-reader-artifacts/result.md), [log](/tmp/witchgrid-cmdline-reader.oP4iuylp/output/replay.log). Independent maintainer review and replay passed with rc0: `reviews/witchgrid-cmdline-reader-independent.log`, scratch `/tmp/witchgrid-cmdline-reader.Rgi0vNRw`. Fmt, both strict Clippy commands, 104 Cargo tests (15 opt-in ignored), and both pinned source differentials passed. Reviewed the byte-preserving reader, file-type/limit safeguards, retained parser assertions and expanded oracle boundary. Replay script/report copied to maintainer reviews.

**Next bounded gate** is the standalone conversion from reader bytes into `ProcessMetadata.cmdline` (`String`), using a pinned source oracle for valid and malformed command-line strings at `port_from_cmdline` and the individual unmanaged row JSON boundary. Determine how to represent or reject bytes that Rust cannot decode before any caller wiring. Live procfs acquisition, process attribution, full-probe and registration serialization, kill routes, packaged and deployed behavior, native activation and the safeguard policy remain open. Permission-denied opens, null buffers, allocation and close failures in Hemlock, concurrent path changes and real-file read failures after partial data remain unverified.

## Standalone command-line text boundary

**2026-12-18 · Gate 3 partial · starting HEAD `e233c1747`.** [`decode_cmdline`](src/inventory/cmdline.rs) consumes the byte parser or reader result and returns a `String` suitable for `ProcessMetadata.cmdline`. Valid UTF-8 survives byte-for-byte, including empty text, interior whitespace and a literal U+FFFD. Invalid UTF-8 returns `CmdlineTextError::UnsupportedUtf8(FromUtf8Error)`, which retains the original bytes. The conversion has no trimming or lossy decoding. The byte parser and reader retain their existing behavior and the conversion has no production caller.

The [focused oracle](tests/run_cmdline_text_source.py) verifies the pinned v0.9.7 hardware source, Hemlock 2.16.0 compiler/runtime and the headers and standard-library modules used by the fixture. It extracts unmodified lines 424–458 (`str_is_digits` and `port_from_cmdline`, SHA-256 `a379c889525ed7b9e544e1c9c7c7b8c4a532b63624d9e0387e9d15135b09b624`) and lines 497–579 (`probe_unmanaged_procs`, SHA-256 `ee4288092c1550c8ea6ddb1c20ef87c47787e238da054838251758bd1295c66b`). The [fixture](tests/inventory_cmdline_text_source.hml) constructs a Hemlock string with `__string_from_bytes` using supplied post-parser bytes from a private file. It injects the command line, one fixed NVIDIA row, owner and empty listening-port map, calls the actual port helper directly, and observes the bytes of the individual row returned by the actual probe and serialized by Hemlock. Numeric arrays transport both the string and row bytes so malformed UTF-8 survives the observation.

The [ten cases](tests/fixtures/inventory_cmdline_text_cases.json) contain six valid strings (including empty, multibyte, escapes, literal replacement character and both port spellings) and four malformed strings (invalid lead, truncated sequence, continuation-only and malformed port value). All six valid cases yield the original bytes and the same effective port in Rust with no injected listening ports. The individual Rust row serialization is compared byte-for-byte with Hemlock. Hemlock still found ports 9004 and 9005 in two malformed cases and returned -1 for the other two. All four source rows preserve the malformed bytes and fail strict UTF-8 decoding. Rust explicitly rejects those four inputs and retains their bytes in the typed error.

Evidence is limited to the supplied post-parser bytes and the individual row boundary. Error handling at collection time awaits disposition. The reader's path and size safeguards also await disposition. Native procfs collection, attribution, kill, full-probe and registration serialization, packaged and deployed behavior remain open. **Next bounded gate** is a fixture-only per-PID metadata adapter over a caller-supplied private command-line file and injected listening ports/owner result. It can exercise reader-to-decoder-to-`ProcessMetadata` composition while propagating reader and unsupported-text errors explicitly, before any live process metadata collection or inventory caller wiring.

The isolated replay exited 0 on Linux x86-64 with Rust/Cargo 1.94.0, Python 3.10.12 and Hemlock 2.16.0. Fmt, both requested strict offline locked Clippy commands and the full Cargo suite (105 passed, 16 opt-in ignored) passed. The separate pinned source runs passed the unchanged 15-case command-line parser, 17-case reader (including the deliberate overflow refusal), 14-case unmanaged parser and all ten new text cases. Input checksum integrity, preservation of previous assertions and non-Rust source integrity, and `git diff --check` passed. [Replay script](/tmp/witchgrid-cmdline-text-artifacts/result.sh), [report](/tmp/witchgrid-cmdline-text-artifacts/result.md), [log](/tmp/witchgrid-cmdline-text.JpQTbxSO/output/replay.log). Independent maintainer review and replay passed rc0: `reviews/witchgrid-cmdline-text-independent.log`, scratch `/tmp/witchgrid-cmdline-text.I4wfSsgd`. Fmt, both strict Clippy checks, 105 Cargo tests (16 opt-in ignored), and all four source differentials passed. Reviewed exact UTF-8 conversion, retained error bytes, oracle extraction and unchanged previous assertions. Replay script/report copied to maintainer reviews.

## Fixture-only per-PID metadata adapter

**2026-12-18 · Gate 3 partial · starting HEAD `b8e540c41`.** [`read_process_metadata`](src/inventory/linux/metadata.rs) takes the caller's absolute command-line file path within a trusted static private fixture tree, the PID's listening-port vector and optional owner query result. It composes the existing `read_cmdline` and `decode_cmdline` into `ProcessMetadata`. The adapter preserves the injected ports (including order and duplicates) and owner result, including unsuccessful status and raw owner text. Missing files and open/read failures retain the reader's empty-command-line behavior. `ProcessMetadataError::CmdlineRead` wraps the existing reader safeguard errors, and `CmdlineText` wraps the unsupported-UTF-8 error with its original post-parser bytes. The caller supplies the PID association.

The [focused oracle](tests/run_process_metadata_source.py) verifies the pinned v0.9.7 hardware source and Hemlock 2.16.0 compiler, runtime, headers and standard-library modules. It extracts the exact checksummed slices used by the previous oracles: lines 402–422 (`read_cmdline`), 424–458 (`str_is_digits` and `port_from_cmdline`) and 497–579 (`probe_unmanaged_procs`). Only the reader's path expression is redirected to `cmdline.bin`. The [Hemlock caller](tests/inventory_process_metadata_source.hml) injects a single NVIDIA row for PID 42, its listening ports and owner result. It observes the cmdline and individual row JSON bytes as numeric arrays. The Rust differential reads those same private files through the new adapter and calls the existing unmanaged parser.

The [13 file cases](tests/fixtures/inventory_process_metadata_cases.json) yielded nine byte-identical individual rows, three unsupported UTF-8 rows and one deliberate overflow refusal. The matching cases cover missing, directory and empty files, NUL separators and trim, both port spellings, ordered and duplicate supplied ports, append and suppression of an already present port, zero port, Unicode and JSON escaping including literal U+FFFD, ignored unterminated bytes (including malformed bytes), absent/failed/malformed owner results and the 65,536-byte exact limit. Hemlock serializes invalid lead, truncated sequence and continuation-only bytes as invalid UTF-8 row JSON. Rust retains each parsed byte sequence in its typed text error. Hemlock returns a representable row for the 65,537-byte file; the Rust reader's existing safeguard returns `InputLimit`, propagated explicitly by the adapter. The ordinary Rust suite also checks propagation of the relative-path and final-symlink errors.

Evidence covers static fixture paths, injected owner and port results, and one individual unmanaged row per case. The existing reader trust assumptions, path and size safeguards, and unsupported-text disposition during collection remain open. Native PID metadata acquisition, collection failure and PATH policy, attribution, kill routes, production wiring, registration activation, full-probe and packaged/deployed behavior remain open. The existing source and inference implementations are preserved.

The code-agent isolated replay exited 0 on Linux x86-64 with Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and Hemlock 2.16.0. Fmt, strict offline locked Clippy for the normal and inventory test targets, and the full Cargo suite (107 passed, 17 opt-in ignored) passed. The separately selected source runs passed all previous 15 command-line parser, 17 reader, 14 unmanaged and ten text cases, plus the 13 new metadata file cases. The replay pins the 79 Cargo/source/test inputs and verifies their integrity before and after, checks preservation of the existing tracked source and test assertions, and checks the non-Rust tree and `git diff --check`. [Replay script](/tmp/witchgrid-metadata-artifacts/result.sh), [report](/tmp/witchgrid-metadata-artifacts/result.md), [log](/tmp/witchgrid-metadata.wlAvrS9q/output/replay.log). Independent maintainer review and replay passed rc0: `reviews/witchgrid-metadata-independent.log`, scratch `/tmp/witchgrid-metadata.uZ8AQSbK`. Verified fmt, both strict Clippy checks, 107 Cargo tests (17 opt-in ignored), and all five pinned source differentials. Reviewed composition/error propagation, exact individual-row comparisons, source extraction and preservation of previous assertions. Replay script/report copied to maintainer reviews. Next bounded gate: fixture-only batch composition of supplied unmanaged query output with per-PID metadata, preserving repeated rows and known-PID filtering; explicitly return acquisition/text errors without inventing a production collection disposition. No native acquisition or production wiring.

## Fixture-only unmanaged batch composition

**2026-12-18 · Gate 3 partial · starting HEAD `512b13976`.** [`read_unmanaged_batch`](src/inventory/linux/unmanaged_batch.rs) accepts supplied GPU slots, known PIDs, a supplied query result (including capture errors), and a caller-provided PID lookup for private command-line paths, listening-port vectors and owner results. It validates the query with the existing unmanaged parser and an empty metadata map, then uses [`read_process_metadata`](src/inventory/linux/metadata.rs) once per selected PID in first-row order. Known PIDs, short rows, empty GPU lists and unavailable/unsuccessful queries require no fixture metadata lookup. Absent metadata keeps the parser's empty defaults. The returned snapshot owns the metadata, and its `parse()` calls the existing parser with that snapshot to compose the full ordered array, including repeated rows. It preserves query capture and parse errors, identifies a metadata acquisition or text error by PID and preserves the underlying typed error and malformed bytes. Metadata-dependent port errors remain typed parser errors. The two-stage fixture API validates the entire query before acquiring metadata and acquires the snapshot before metadata-dependent parsing. Mixed query/metadata failure ordering relative to Hemlock's interleaved evaluation is outside the differential evidence.

The [batch oracle](tests/run_unmanaged_batch_source.py) extracts the same checksummed v0.9.7 `hardware.hml` slices (402–422, 424–458 and 497–579). It substitutes only the reader file path with `"cmdline-" + pid`, stubs the query, listening-port map and owner results, and uses private PID-specific files. The [caller](tests/inventory_unmanaged_batch_source.hml) attempts actual `stringify(rows)` before observing each individual row independently. Numeric byte arrays transport both serialization results, including malformed UTF-8. The [shared cases](tests/fixtures/inventory_unmanaged_batch_cases.json) cover distinct PIDs with interleaved known rows, base-auto PID conversion, missing metadata, failed owner output, unknown and duplicate GPU UUIDs, Unicode and escaping, duplicate and ordered ports, missing and directory cmdline files, repeated identical rows, empty/unavailable queries, malformed text, over-limit reads and query/port conversion failures.

The shared-ports cases explicitly distinguish a missing source port entry (each repeated row gets a fresh array) from a supplied port entry (repeated rows share the array in Hemlock). The Rust parser retains independent vectors and can serialize its whole array. The source may return `JSON stringify error: serialize() detected circular reference` for the shared array, including a supplied empty array and a port already present. The oracle compares individual rows in order in those cases and records the whole-array error separately. The serialization difference remains unresolved for future production collection.

The [Rust tests](tests/inventory/unmanaged_batch.rs) check lookup order and uniqueness, known-PID filtering even with malformed private cmdline data, full-array and individual-row bytes, exact error PID and retained text bytes, relative-path and final-symlink refusals, and all supplied capture error variants. The existing parser, reader, metadata adapter, prior fixtures/assertions, source Hemlock and inference implementations are preserved. Native acquisition, collection failure/PATH policy, attribution, kill routes, production wiring, registration activation, full-probe and packaged/deployed behavior remain open.

The isolated code-agent replay exited 0 on Linux x86-64 with Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and Hemlock 2.16.0. Fmt, strict offline locked Clippy for the normal and inventory test targets, and the full Cargo suite (109 passed, 18 opt-in ignored) passed. All six relevant source comparisons passed, including 15 byte-parser cases, 17 reader cases, 14 unmanaged parser cases, ten cmdline text cases, 13 metadata cases and 14 batch cases. The new batch comparison yielded seven byte-identical whole arrays (eight rows in the two nonempty arrays), three shared-port circular-reference cases (seven byte-identical individual rows), one invalid-UTF-8 array with typed Rust refusal, one representable source array with an intentional Rust overflow refusal, and two exact source probe exceptions with corresponding typed Rust parse errors. The complete replay checks all 84 Cargo/source/test input hashes before and after, preservation of original assertions and the non-Rust tree, and `git diff --check`. [Replay script](/tmp/witchgrid-batch-artifacts/result.sh), [report](/tmp/witchgrid-batch-artifacts/result.md), [log](/tmp/witchgrid-batch.AvF5XQdY/output/replay.log). Independent maintainer review and replay passed rc0 (`reviews/witchgrid-batch-independent.log` and `.rc`): fmt, strict Clippy for normal and inventory targets, Cargo 109 passed/18 opt-in ignored, and all six pinned source comparisons. Reviewed the two-stage composition, error propagation, full-array versus individual-row assertions and unchanged previous tests. No production wiring or approval of the documented deviations is implied.

## Standalone Linux owner-query adapter

**2026-12-18 · Gate 3 partial · starting HEAD `29213e265`.** [`run_owner_query`](src/inventory/linux/owner.rs) takes a caller-supplied absolute executable and signed i32 PID. It invokes the fixed argument vector `-c`, `%U %u`, `/proc/<pid>` via the existing bounded command capture. The PID is formatted in decimal, including zero and negative inputs. Production PID selection policy remains open. Missing commands and unsuccessful exits yield no `OwnerOutput`. Successful output retains the original text and zero status, including an empty result, for the existing unmanaged parser. The parser retains the source's literal-space splitting and assignment of owner name before UID conversion. Capture errors propagate to the caller with the existing error variants.

The [owner oracle](tests/run_owner_source.py) verifies the pinned release hardware source, exact unmodified 424–458 and 497–579 slices, the Hemlock 2.16.0 compiler/runtime, runtime headers and imported JSON, environment and process modules. It executes the actual extracted probe and helpers with injected NVIDIA, listening-port and cmdline inputs. Only the owner command uses the real Hemlock process runtime. Its PATH contains a private fake stat or an empty directory. The fake records its literal argument vector, never reads the supplied proc path, and returns fixture output. The Rust tests use the same shared script bodies with an absolute executable in private fixtures, compare the actual owner name bytes and UID via the existing unmanaged parser, and check direct-child cleanup. The source observation transports name bytes as numeric arrays to preserve malformed UTF-8.

The [20-case corpus](tests/fixtures/inventory_owner_cases.json) includes ordinary, root and Unicode owner names, signed PID boundaries, decimal/hex/octal/float UID conversion, literal-space splitting, empty and whitespace-only stdout, short results, malformed and overflowing UIDs, nonzero exit and a missing executable. The extracted source observations also cover exactly 65,536 bytes and three deliberate Rust safeguards. Hemlock obtains owner `bob` and UID 42 after 65,537 bytes or a finite three-second command, and preserves malformed name bytes `[98, 255, 98]` with UID 42. Rust returns respectively `StdoutLimit`, `Deadline` and `InvalidUtf8`. Relative executable rejection is tested separately. Disposition of these errors during collection remains open, along with the earlier command-line, batch and PATH differences.

The isolated replay exited 0 on Linux x86-64 with Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and Hemlock 2.16.0. Fmt, strict offline locked Clippy for the normal and inventory test targets, and full Cargo tests (111 passed, 19 opt-in ignored) passed. The new source differential passed all 20 cases, with 17 matching owner name/UID pairs and three explicitly classified refusals. The unchanged six prior comparisons passed (15 byte-parser cases, 17 reader cases, 14 unmanaged parser cases, ten text cases, 13 metadata cases and 14 batch cases). The replay checks 89 Cargo/source/test input hashes, previous tracked assertions, non-Rust source integrity and `git diff --check`. [Replay script](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-owner-result.sh), [report](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-owner-result.md), [log](/tmp/witchgrid-owner.Jo8SnUKK/output/replay.log). Independent maintainer review remains pending.

Independent maintainer replay passed rc0 (`reviews/witchgrid-owner-independent.log` and `.rc`): `cargo fmt --check`, strict offline locked Clippy for normal and inventory targets, Cargo 111 passed/19 opt-in ignored, all six previous pinned source comparisons, and the 20-case owner comparison (17 matching results, three explicit refusals). Reviewed the adapter, argv and cleanup assertions, pinned extraction and preserved prior tests. The code-agent launcher exited 1 solely because its final-message output path had been replaced by its report; its claimed replay is superseded by the successful independent run. No approval of bounded-output, deadline, text or collection policies is implied.

**Next bounded gate.** Compose the injected Linux listening-port and unmanaged-query commands, the private per-PID command-line reader and the owner-query command into fixture-only inventory acquisition. Exercise selected PID lookup and error propagation with supplied fake executables and private paths. Native procfs acquisition, actual stat discovery, attribution, kill routes, production wiring and registration activation remain future work.

## Fixture-only unmanaged inventory acquisition

**2026-12-18 · Gate 3 partial · starting HEAD `b7a51b6a81fbc402c6ab1c6d450c2be52f93feb4`.** [`acquire_unmanaged_inventory`](src/inventory/linux/acquisition.rs) accepts three caller-supplied trusted absolute fake executable paths, a supplied GPU mapping and known-PID set, and a callback supplying private cmdline paths only for selected PIDs. It reuses the bounded unmanaged NVIDIA capture, the listening-port command adapter, the private file/text metadata adapter, the owner query adapter and the shared batch parser/snapshot. The NVIDIA capture is owned by the returned batch, while the previous supplied-output batch API continues to borrow its input. Empty GPU lists suppress all commands. Missing or nonzero NVIDIA commands and empty successful output suppress the listening-port and metadata stages. Successful nonempty output runs `ss -Hltnp` once before query validation. Converted decimal PID strings select their listening-port arrays without normalizing the original ss PID keys.

The batch validates all query rows before any selected-PID callback, reads cmdline then queries owner once for each distinct selected PID in first-row order, and parses metadata-dependent command ports only when the complete snapshot is parsed. Known and short rows never request paths or owners. Missing/unreadable private cmdline files and missing/failed owner commands retain existing empty defaults. Listening-port capture/parse failures, NVIDIA capture/query parse failures, PID-tagged cmdline read/text failures and PID-tagged owner capture failures are explicit typed errors. Command-port failures retain their existing line and field. The pinned probe evaluates each row in turn, including its command-port conversion before its owner command, and repeats metadata acquisition for repeated rows. A later query failure can therefore precede an earlier metadata-port failure in Rust, and a command-port error can follow owner acquisition that the source would skip. Whole-array source serialization still fails for repeated rows sharing a source listening-port array. Rust preserves independently serializable vectors; individual row serialization is compared separately. These ordering, snapshot and serialization differences and the earlier bounded capture/text/path safeguards remain open for explicit disposition.

The [new source runner](tests/run_acquisition_source.py) checks the pinned v0.9.7 hardware source and the exact slices 335–397, 402–422, 424–458 and 497–579, plus the Hemlock 2.16.0 compiler, runtime, headers and imported modules. Only the cmdline path expression is redirected into a private case directory. The three source commands run through the actual process runtime with PATH restricted to private fake commands. The [shared fake](tests/fixtures/inventory_acquisition_command.sh) records argv and only reads private output/status fixtures, treating the stat path argument as a PID key. The [16-case corpus](tests/fixtures/inventory_acquisition_cases.json) and [Rust tests](tests/inventory/acquisition.rs) check query/ss ordering and suppression, known-PID filtering, decimal versus padded port PID keys, duplicate PID snapshots and ports, missing and unsuccessful commands, missing files, malformed text, limits, mixed query/command-port failures, and typed relative executable, path and capture errors. The source fixture attempts actual whole-array serialization before individual rows. Previous assertions and the release/inference implementations are preserved.

**Next bounded gate.** After independent review and replay of this increment, characterize a selected-PID cmdline path resolver under a caller-supplied trusted synthetic procfs root using only private files and injected commands. Exercise the selected-PID path mapping and disappearance/read-failure behavior before any live procfs acquisition or executable discovery. Obtain explicit disposition of the acquisition failure ordering, repeated-PID snapshot, shared-port serialization and capture/text/path safeguards before introducing native collection or production callers. No activation or other parity gate is implied.

The isolated code-agent replay exited 0 on Linux x86-64 with Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and checksum-pinned Hemlock 2.16.0. Fmt, strict offline locked Clippy for normal and inventory targets, and full Cargo (113 passed, 20 opt-in ignored, zero failures) passed. All seven preceding source comparisons passed (15 byte-parser, 17 reader, 14 unmanaged, ten cmdline text, 13 metadata, 14 batch and 20 owner cases), as did the additional 12-case listening-port regression. The new 16-case acquisition comparison passed with eight matching whole arrays, two shared-port circular-reference cases with matching individual rows, two deliberate malformed-text/overflow refusals, and four source probe exceptions with typed Rust errors, including the mixed failure ordering. The replay checks 95 Cargo/source/test input hashes before and after, keeps original test assertions and release/inference files intact, and passed `git diff --check`. The persona reviews directory was read-only in this sandbox, so the replay [script](/tmp/witchgrid-acquisition-artifacts/witchgrid-acquisition-replay.sh) and [report](/tmp/witchgrid-acquisition-artifacts/witchgrid-acquisition-report.md) are retained in private scratch. The [replay log](/tmp/witchgrid-acquisition.DpqF7rkG/output/replay.log) and [exit status](/tmp/witchgrid-acquisition.DpqF7rkG/output/replay.rc) record the run. Independent maintainer review and replay passed (rc0) with the same commands and case counts; evidence is retained at `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-acquisition-independent.log` and `.rc`, scratch `/tmp/witchgrid-acquisition.cze6Tq7B`. Reviewed adapter ownership, selected-PID callbacks, error propagation, fake-command argv and pinned-source comparisons; existing assertions were preserved. The previous owner independent replay was rc0. The locally available main and v0.9.7 refs resolve to `bf54c615694463ba42e10b794ae2649388003ecb`; the previously reported trial merge was clean and merged-tree runtime remains untested.

## Selected-PID cmdline paths under a synthetic procfs root

**2026-12-18 · Gate 3 partial · starting HEAD `1cc178d4894d76348d22c637792823adbe8a6d05`.** [`acquire_unmanaged_inventory_from_proc_root`](src/inventory/linux/acquisition.rs) takes a caller-supplied trusted absolute synthetic procfs root and the same three explicit fake executables, GPU slots and known PIDs as the callback adapter. Both entry points share acquisition. Only after query validation and filtering does the new resolver join the converted signed decimal PID and `cmdline` to the root. It performs no enumeration, preflight existence check or executable discovery. The caller trusts the root and intermediate components, including links. The existing reader checks the final entry. This fixture makes no containment or process-identity guarantee for a mutable or untrusted tree.

The [source runner](tests/run_acquisition_source.py) retains the original 16-case callback comparison. Its `--proc-root` mode reruns those cases plus [two new cases](tests/fixtures/inventory_proc_root_cases.json) with only the `/proc/` prefix of the pinned v0.9.7 reader redirected to a private tree. The Hemlock 2.16.0 build, full hardware source, four extracted slices and imported runtime files are checksum-verified. Both sides use private fake NVIDIA, ss and stat commands. The owner argv still contains the literal `/proc/<pid>` as a fixture key. The fake never opens it.

The signed case covers both i32 limits, negative hexadecimal, negative zero, signed octal, repeated equivalent PID spellings and the exact 65,536-byte limit. Malformed files for a known PID and a short row must be skipped. In the disappearance case, the [fake stat](tests/fixtures/inventory_acquisition_command.sh) for PID 11 renames PID 12’s private directory before the next read. Both harnesses verify the moved bytes. PID 12 retains its supplied port and owner with an empty cmdline. The same case covers a missing file, absent PID directory and directory in place of a file. The [Rust tests](tests/inventory/acquisition.rs) check PID-tagged relative-path, final-symlink and FIFO refusals, including suppression when no PID is selected. The existing malformed-text, overflow, command trace, query and command-port assertions remain in force.

**Explicitly unapproved.** Rust validates the full query before acquisition and defers command-port parsing until after owner acquisition. Hemlock interleaves these operations per row. Rust reuses one snapshot per distinct PID while Hemlock repeats reads and owner commands. Rust serializes independent port vectors while Hemlock can reject a whole array with shared ports as circular. The capture, deadline, path, size and UTF-8 safeguards and collection failure policy also await disposition. This slice leaves native procfs collection, executable discovery, attribution, production callers and registration activation untouched.

**Verification.** The [isolated replay](/tmp/witchgrid-procroot-artifacts/witchgrid-procroot-replay.sh) exited 0 on Linux x86-64 with Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and Hemlock 2.16.0. `cargo fmt --check`, strict offline locked Clippy for normal and inventory targets, and full offline locked Cargo tests passed (115 passed, 0 failed, 21 opt-in ignored). The separate pinned comparisons passed for the 15 byte-parser, 17 reader, 14 unmanaged, 12 listening-port, ten text, 13 metadata, 14 batch, 20 owner and 16 callback acquisition cases. The [18-case synthetic-root comparison](/tmp/witchgrid-procroot-artifacts/proc-root.log) produced ten byte-identical whole arrays, two shared-port circular-reference errors with matching individual rows, two explicit Rust refusals and four source probe exceptions with typed Rust errors. Both added fixtures matched all eleven individual rows and both arrays. The replay checked 96 input hashes before and after, previous assertions, the tracked non-Rust tree and `git diff --check`. [Report](/tmp/witchgrid-procroot-artifacts/witchgrid-procroot-report.md) · [Log](/tmp/witchgrid-procroot-artifacts/replay.log) · [Exit status](/tmp/witchgrid-procroot-artifacts/replay.rc)

**Next review.** Independent maintainer review and replay of this synthetic-root increment are pending. Gate 3 remains partial. No native acquisition or production caller is authorized by this evidence.

Independent maintainer review and replay passed rc0: reviews/witchgrid-procroot-independent.log and .rc, scratch /tmp/witchgrid-procroot.N2FWUQPj. Verified cargo fmt --check, strict offline locked Clippy for normal and inventory targets, full Cargo 115 passed/21 opt-in ignored, all preceding source comparisons and the 18-case synthetic-root comparison. Reviewed resolver path construction, shared acquisition preservation, selected-PID refusal tests, disappearance fixture and pinned-source extraction. No native collection or policy approval implied.

## Standalone service PID membership

**2026-12-18 · Gate 3 partial · starting HEAD `07635d6e5e18d4f6346e5d6c85da03fa5912c548`.** The preceding independent proc-root replay was committed locally at this HEAD (not yet published when this slice started) with rc0 (115 passed, 21 opt-in ignored; 18 synthetic-root source cases). The new [`service_pid_set`](src/inventory/service_pids.rs) accepts a supplied i32 PID and a borrowed string-keyed process table containing i32 parent and process-group fields. It seeds the canonical decimal string of the supplied PID even when no row exists, plus every literal key whose `pgrp` equals the supplied PID. It follows all parent edges from these seeds, including descendants in different sessions or groups. A visited membership set terminates self-links and cycles and deduplicates overlapping traversals. Parent keys use decimal conversion and remain distinct from padded or otherwise noncanonical table keys. The source `proc_table` supplies only `ppid` and `pgrp`; stopped and zombie state metadata has no effect on membership in the injected comparison. The helper is solely for inventory attribution and provides no authority to signal. Existing process identity and signal safety code is unchanged.

The [Rust fixtures](tests/fixtures/inventory_service_pids_cases.json) cover ordinary group membership and descendants (including stopped/zombie metadata), detached descendants, unrelated groups, a missing root, reachable and unreachable cycles, overlapping seed/descendant paths, an empty table and literal keys. The [source runner](tests/run_service_pids_source.py) compiles the unmodified 22-line `service_pid_set` extracted from pinned v0.9.7 `agent/services.hml` (1175–1196) using the checksum-pinned Hemlock 2.16.0 compiler, runtime, headers and imported modules. Its caller supplies only the PID and table through private fixture inputs, and the observation checks every returned value is true and compares unordered key membership. It passes the fresh actual source memberships to the opt-in Rust differential. No production callers, process collection, measurement, DB operations or registration changes are introduced.

**Verification.** The [isolated replay](/tmp/witchgrid-attribution-artifacts/witchgrid-attribution-replay.sh) completed rc0 on Linux x86-64 with Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and checksum-pinned Hemlock 2.16.0. Fmt, strict offline locked Clippy (normal and inventory targets), and full Cargo passed (116 passed, zero failed, 22 opt-in ignored). The [six actual source membership cases](/tmp/witchgrid-attribution-artifacts/service-pids.log) matched Rust, as did the prior 20 compute-app, 15 cmdline byte, 17 reader, 14 unmanaged, 12 port, ten text, 13 metadata, 14 batch, 20 owner, 16 callback acquisition and 18 synthetic-root cases with their original divergence assertions. The first replay exited 1 at the prior compute-app compilation because the copied reference lacked `os.hml`; the corrected replay includes checksum-pinned local `os.hml` and `math.hml`. The failed run is retained in the artifacts. The corrected replay checked all 101 source/test/Cargo input hashes before and after, preserved every prior tracked assertion, verified the non-Rust tree and passed `git diff --check`. Independent review of this increment remains pending. [Report](/tmp/witchgrid-attribution-artifacts/witchgrid-attribution-report.md) · [Log](/tmp/witchgrid-attribution-artifacts/replay.log) · [Exit status](/tmp/witchgrid-attribution-artifacts/replay.rc)

**Next bounded gate.** After review and replay, integrate this set with supplied compute-app rows in a pure attribution helper, using the pinned source decisions for app membership and claims. Keep acquisition, DB measurements, signaling, production callers and registration activation outside that gate. Existing acquisition failure ordering, per-PID snapshot, shared-port serialization, capture, deadline, text, size and path deviations and collection failure handling remain explicitly unapproved.

Independent maintainer review and replay passed rc0 on 2026-12-18: `bash reviews/witchgrid-attribution-replay.sh`, retained workspace `reviews/witchgrid-attribution-independent.log` and `.rc`, scratch `/tmp/witchgrid-attribution.qidC8CiI`. Checked the Rust membership implementation against the unmodified pinned function, all six fixture tables, source extraction/checksums and replay isolation. Ran `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, strict inventory-target Clippy and `cargo test --offline --locked --no-fail-fast`: 116 passed, 22 opt-in ignored. The actual source membership differential and preceding compute-app/acquisition regressions passed separately; no prior assertions weakened. Latest fetched main `bf54c6156` trial merge is clean; merged runtime not tested. This is pure membership only, not native collection, signaling authority or replacement readiness.

## Standalone compute-app claims

**2026-12-18 · Gate 3 partial · starting HEAD `225d46f5820fc49e867314921207002db3c38cd2`.** The [pure attribution helper](src/inventory/app_claims.rs) takes supplied ordered service rows and their literal string-keyed PID memberships, ordered `ComputeApp` rows and the supplied agent PID. The caller provides the rows selected by v0.9.7 `services.hml::measure_services` SQL (1208–1213: running/stopped, null or non-member share role, descending start time), and the stopped-row lingering result. The helper applies the stopped/lingering and PID guards at 1217–1219 and the claim predicate at 1225–1228. It yields each eligible service's ordinal and claimed app ordinals, including empty claims, plus the original unclaimed app rows in encounter order (1255–1260). Claim identity is the app array index, so even identical rows are distinct. A nonnegative GPU index is sufficient for claiming. Unknown/negative GPU indices remain in `other`. Membership uses decimal PID strings, and overlapping memberships go to the first eligible service.

The [oracle runner](tests/run_app_claims_source.py) checks the immutable whole-source SHA-256 and both slices (1214–1231 and 1254–1260), then compiles them with the checksum-pinned Hemlock 2.16.0 compiler, runtime, headers and imported modules. The [injected caller](tests/inventory_app_claims_source.hml) supplies query rows, agent PID, lingering result and membership objects, observes the indices immediately after source claim assignment, and emits the source `other` rows. The original per-GPU addition executes in the oracle, but its totals and failure behavior are outside the Rust claim boundary. All comparison inputs have representable source additions. The seven [fixtures](tests/fixtures/inventory_app_claims_cases.json) cover reversed order, overlapping sets, duplicate app rows and service PIDs, negative GPU indices, unrelated PIDs, lingering and ineligible rows, literal keys and empty inputs. DB updates, profile/member projection, per-GPU sums and totals, GPU residual arithmetic, native acquisition, signaling and production registration remain outside this slice.

**Verification.** The corrected [isolated replay](/tmp/witchgrid-appclaims-artifacts/witchgrid-appclaims-replay.sh) exited 0 on Linux x86-64 with Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and Hemlock 2.16.0. `cargo fmt --check`, both strict offline locked Clippy targets and full offline locked Cargo tests passed (117 passed, 0 failed, 23 opt-in ignored). The [actual source claim comparison](/tmp/witchgrid-appclaims.bGkDYh8L/output/app-claims.log) passed all seven cases, and all 12 previous source comparisons passed (175 cases, with their existing divergence assertions). The replay verified 106 immutable inputs before and after, preserved prior tracked assertions and the non-Rust tree, and passed `git diff --check`. The initial run caught an oracle harness correction in the final checksum check and exited 1. The fresh corrected replay passed all checks. The reviews directory was read-only, so the replay and logs are in private temporary directories. [Log](/tmp/witchgrid-appclaims-artifacts/replay.log) · [Exit status](/tmp/witchgrid-appclaims-artifacts/replay.rc) · [Initial replay](/tmp/witchgrid-appclaims-artifacts/initial-replay.log)

**Next bounded gate.** Pure per-service per-GPU accumulation from the supplied claims (`services.hml` 1226–1227), with pinned-source numeric and overflow characterization before resource totals or any IO integration. Earlier collection and serialization differences remain unapproved.

Independent maintainer review and replay passed rc0 on 2026-12-18: `bash reviews/witchgrid-appclaims-replay.sh`, retained workspace `reviews/witchgrid-appclaims-independent.log` and `.rc`, scratch `/tmp/witchgrid-appclaims.jY2G5agV`. Reviewed the pure Rust claim predicate/eligibility/ordering, seven fixtures, pinned source extraction and injected observations, and replay isolation. Independently ran fmt, strict offline locked Clippy (normal and inventory targets), full Cargo tests (117 passed, 23 opt-in ignored), actual pinned Hemlock claim comparison (seven cases), and all preceding membership/compute-app/acquisition regressions. Prior source/test assertions remain unchanged. Latest fetched main `bf54c6156` trial merge is clean; merged runtime not tested. No native activation or replacement-readiness claim.

## Standalone per-service GPU accumulation

**2026-12-18 · Gate 3 partial · starting HEAD `9678f0d1f43a9eae61617cf07e4031cd4a6aac25`.** The [pure helper](src/inventory/gpu_accum.rs) consumes the ordered `ServiceClaims` and original `ComputeApp` slice. Each service retains its ordinal and an initially empty per-GPU map. Every claimed row contributes independently, including identical rows with distinct indices. Decimal keys are derived from nonnegative i32 GPU indices, zero-valued entries are retained, and signed i32 memory is supported within the supplied typed boundary. Negative memory is exercised as a supplied value, independent of whether the compute-app parser can produce it. Unclaimed rows are never read. Valid claims are assumed to preserve the unique indices and encounter order guaranteed by the existing claims helper. A missing app or negative claimed GPU index produces a typed invalid-reference error. The map contract covers values and key membership, with object member ordering and JSON byte order outside this slice.

**Pinned numeric observations.** The [source runner](tests/run_gpu_accum_source.py) extracts only `services.hml` 1226–1227 from v0.9.7 commit `bf54c615694463ba42e10b794ae2649388003ecb` (whole source SHA-256 `0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249`, slice SHA-256 `7e820f79448f519ff7a88c731f9ee88d47a8dfee297a110386f1843340efd0a1`). It injects the lines unchanged into a private supplied-claims [caller](tests/inventory_gpu_accum_source.hml). The exact Hemlock 2.16.0 compiler, runtime archive, headers and JSON/environment modules are checksum-verified against the existing reference build. The injected inputs explicitly use i32 GPU indices and i32 memory, as required at this boundary. The [nine cases](tests/fixtures/inventory_gpu_accum_cases.json) record six successful map observations (including empty maps, multiple GPUs/services, repeated rows, zero, signed cancellation and both i32 limits) and three source exceptions. Successful observed values have type i32. Positive overflow and negative underflow both throw `Integer overflow: i32 addition` at the first failing addition, even when a later row could bring the mathematical sum back into range. The source exception includes the injected line number. Rust uses checked addition, reports the failing service/app/GPU indices and returns no partial result. The three overflow observations also check failure order across GPUs and service rows. Typed invalid-reference refusals have separate Rust fixtures. Dynamic numeric types outside the supplied i32 boundary remain uncharacterized.

**Scope.** The helper provides per-service maps only. Later total computation must establish the actual source key iteration order and its numeric behavior, including intermediate overflow, before using these maps for totals. DB update order and partial effects, profile/member projection, GPU residual arithmetic, native acquisition, production callers, signaling and registration activation remain outside this milestone. Earlier collection and serialization differences remain unapproved. No replacement-readiness claim.

**Next bounded gate.** Standalone per-service `vram_total` from the pinned source (1131–1136), including the key iteration and overflow behavior relevant to that calculation. Leave residual arithmetic, measurement and IO integration for later slices.

**Verification.** The [isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuaccum-replay.sh) completed rc0 at 2026-12-18 09:18:14 EST on Linux x86-64, Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and the checksum-pinned Hemlock 2.16.0 build. The replay ran `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings` and `cargo test --offline --locked --no-fail-fast` (119 passed, 0 failed, 24 opt-in ignored). The [actual GPU accumulation differential](/tmp/witchgrid-gpuaccum.5OvA2SGN/output/gpu-accum.log) passed all nine cases, and all 13 previous source comparisons passed (182 cases, including the seven app-claims cases and prior explicit divergence assertions). The replay verified all 111 Cargo/source/test input hashes before and after, preserved every earlier tracked source and test assertion except the additive module declarations, verified the tracked non-Rust tree and passed `git diff --check`. The manifest excludes PARITY and PROGRESS so this recorded verification does not invalidate the uncommitted replay inputs. No sandbox failure occurred. [Log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuaccum-independent.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuaccum-independent.rc) · [Cargo log](/tmp/witchgrid-gpuaccum.5OvA2SGN/output/cargo-test.log). Independent maintainer review is pending; HEAD remains the starting revision.

Independent maintainer review and replay subsequently passed rc0 on 2026-12-18 at 14:21:57 UTC: `bash reviews/witchgrid-gpuaccum-replay.sh`, separate `reviews/witchgrid-gpuaccum-maintainer.log` and `.rc`, scratch `/tmp/witchgrid-gpuaccum.HuIpyTqE`. Reviewed the helper, all nine fixtures, injected caller, extraction/checksum runner and replay script diff. Independently ran fmt, strict Clippy (normal and inventory), full Cargo tests (119 passed, 24 opt-in ignored), the nine actual pinned-source GPU accumulation cases and preceding differential regressions with unchanged assertions. Input checksums passed before/after. Latest fetched main `bf54c6156` trial merge was clean; merged runtime remains untested. No native acquisition, IO integration or deployment.

## Standalone per-service VRAM total

**2026-12-18 · Gate 3 partial · starting HEAD `6201f44cd471a8809c4301194b1059a4ff3390d4`.** [`vram_total`](src/inventory/vram_total.rs) computes the total of one supplied map of i32 VRAM values. Null and empty maps total zero. It takes the map plus its explicit source key order, checks that the keys form a complete permutation of the map, then applies checked i32 addition in that order. Overflow returns `VramTotalError::Overflow { key_index }` with the first failing zero-based position and no partial total. Missing, extra or duplicate keys return `InvalidKeyOrder`, a Rust boundary check. The caller remains responsible for the correctness of the supplied order.

**Pinned iteration and numeric observations.** Before implementing the Rust helper, the exact v0.9.7 `services.hml` 1131–1136 was extracted from commit `bf54c615694463ba42e10b794ae2649388003ecb` (whole source SHA-256 `0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249`, slice SHA-256 `457527cc414ee4c00a9c176ba10f1f0831eb5d209ff1dcd9ffab5877050a0232`) and compiled with the existing pinned Hemlock 2.16.0 reference build. The locally retained Hemlock tag `v2.16.0` resolves to `c139c6c186002dbcd40616a5e24e729c6679e30c`. In its `runtime/src/builtins_object.c` (SHA-256 `123dad72894d5faed576c1a9bea1da004440dbc72400856385101eff06b8d25d`), lines 169–175 replace values at their existing field index, lines 203–210 append new fields and rebuild the lookup table, and lines 328–350 enumerate the field array in index order. The pinned `runtime/include/hemlock_value.h` (SHA-256 `8e494074750582a7fc40aef0b56686e75881a79c11be6f76f53c743c79abdbff`) lines 398–406 check i32 addition overflow.

The [source caller](tests/inventory_vram_total_source.hml) inserts decimal GPU keys in supplied assignment order, explicitly casts values to i32, records actual `per.keys()`, and calls the six source lines unchanged. The [pre-implementation source log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-vramtotal-source-precheck.log) records eight observations (rc0). Keys `10, 2, 0` retained their first insertion positions after updating key `10`. Six distinct keys retained their order across object storage growth and a zero update. Null and empty maps returned i32 zero. With keys `2, 10, 0` and values `MAX, 1, -1` the source throws `Integer overflow: i32 addition` at the addition line, even though the mathematical final total is representable. Reordering the same values to keys `2, 0, 10` returns i32 MAX. The corresponding MIN, -1, 1 pair likewise distinguishes overflow from a successful i32 MIN. All six successful observations have type i32.

The [eight shared cases](tests/fixtures/inventory_vram_total_cases.json) encode those observations. The [source runner](tests/run_vram_total_source.py) verifies the source slice, compiler, runtime, required headers and imported JSON/environment modules, compiles the injected caller in private scratch, compares fresh observations and supplies them to the Rust inventory differential. The test derives the key order from first assignments and independently checks it against source keys before comparing totals and typed errors. The source exception identifies the addition line; the failing Rust ordinal is asserted from the fixture inputs. The prior accumulation helper's BTreeMap preserves membership and values only, so it cannot supply this order by itself. The first encounter of each distinct GPU in a service's ordered claims can supply that order for the accumulation path, but caller composition remains deferred.

**Scope.** Supplied decimal GPU keys, i32 values and precise source order only. Other Hemlock dynamic numeric conversions and persisted JSON parsing/ordering remain unqualified. Measurement, DB effects and their ordering, profile/member projection, residual GPU arithmetic, native acquisition, registration activation and signaling remain open. Earlier deviations in collection, error ordering, snapshot behavior, shared-array serialization and safeguards still await disposition.

**Next bounded gate.** Pure supplied per-GPU service and residual usage arithmetic from `services.hml` 1262–1269, establishing source numeric behavior and intermediate failures at that boundary before integration. Source order retention for per-service totals remains a precondition of later composition. No production wiring or replacement readiness is implied.

**Verification.** Executed `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-vramtotal-replay.sh` in the workspace sandbox, using a private temporary HOME, data and declarations, and the checksum-pinned offline registry. The [replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-vramtotal-replay.sh) completed at 2026-12-18 14:56:41 UTC, rc0. Linux x86-64, Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and pinned Hemlock 2.16.0. `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings` and `cargo test --offline --locked --no-fail-fast` all passed (121 passed, 0 failed, 25 opt-in ignored). The [fresh pinned-source VRAM total differential](/tmp/witchgrid-vramtotal.bzogs8uQ/output/vram-total.log) passed all eight cases; all 14 prior source comparisons passed (191 cases including all nine GPU accumulation cases and the existing explicit divergence assertions). The replay verified the 116 Cargo/source/test input hashes before and after, preserved all previous tracked code and test assertions except the two additive module declarations, checked all tracked non-Rust files and passed `git diff --check`. PARITY and PROGRESS are excluded from the pinned input manifest, which is rechecked after this documentation update. No sandbox failure occurred. [Full command transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-vramtotal-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-vramtotal-replay.rc) · [Cargo log](/tmp/witchgrid-vramtotal.bzogs8uQ/output/cargo-test.log). Independent maintainer review remains pending. HEAD stays at the starting revision.

Independent maintainer review subsequently passed on 2026-12-18 at 14:59:19 UTC. Reviewed the helper, eight fixtures, unmodified extracted source and injected caller, differential runner and replay-script changes. Independently ran `bash reviews/witchgrid-vramtotal-replay.sh`: rc0, separate `reviews/witchgrid-vramtotal-maintainer.log`/`.rc`, scratch `/tmp/witchgrid-vramtotal.8mCeodKr`. Formatting, strict Clippy normal/inventory, full Cargo tests (121 passed, 25 opt-in ignored), eight actual-source total cases and all preceding differential regressions passed with existing assertions intact. Input hashes verified before/after. Latest fetched main `bf54c6156` trial merge clean; merged runtime untested. Exact source key order remains caller-supplied; no production integration or deployment.

## Standalone per-GPU service and residual memory

**2026-12-18 · Gate 3 partial · starting HEAD `ee9bffc88a718b4795dfc8111ea314a974814de6`.** The [pure helper](src/inventory/gpu_residual.rs) accepts a supplied ordered GPU slice or null and an ordered slice of optional per-service i32 maps. The hardware field boundary is grounded in v0.9.7 `hardware.hml` 73–77 (NVIDIA index, total, free and used are i32), 127–129 and 159–162 (AMD i32 total/free and absent used), and 209–217 (Metal i32 total/free and absent used). For each GPU row, including repeated indices, the helper looks up the decimal index in each service map in encounter order. Missing keys and null maps contribute zero. It sums with checked i32 addition, uses the supplied used value when present (including zero), otherwise checks `total_mb - free_mb`. It checks `used_mb - services_mb` before clamping negative results to zero. It returns only the index and three arithmetic fields. Errors identify the zero-based GPU row and failing operation, with the service ordinal for sum overflow. The Result exposes no partial rows.

**Pinned numeric observations.** The [source caller](tests/inventory_gpu_residual_source.hml) supplies i32 inputs and injects the eight unmodified `services.hml` lines 1262–1269 from v0.9.7 commit `bf54c615694463ba42e10b794ae2649388003ecb` (whole source SHA-256 `0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249`, slice SHA-256 `0a24f3fffa91109704e954c7c582076c53cfb462e0c54e503ec99c7ceca92754`). The pre-implementation source observations were obtained with the existing checksum-pinned Hemlock 2.16.0 compiler, runtime, headers and imported JSON/environment modules in private scratch ([precheck log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-residual-source-precheck.log), [rc](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-residual-source-precheck.rc)). Nine cases succeeded, with all observed arithmetic fields i32, and seven threw source exceptions. Explicit used values bypassed even an overflowing fallback. Both signed service sum limits can overflow before a later cancellation; reordering the same values succeeds. The source throws `Integer overflow: i32 addition` at 1264 and `Integer overflow: i32 subtraction` at either 1265 or 1266 for the corresponding failures. Both subtraction directions are exercised, including negative residual underflow before the clamp. GPU encounter order determines the first failing row, and within a GPU the service sum precedes fallback evaluation. Source error observations include the injected line and completed GPU row count. The service ordinal in the Rust error is independently asserted from the ordered fixture values.

The [16 shared cases](tests/fixtures/inventory_gpu_residual_cases.json) include null and empty GPU arrays, missing and null used values, explicit zero, missing keys/null/empty service maps, unrelated keys, repeated GPU indices, signed inputs, cancellation, clamp, exact limits and competing failures. The [source runner](tests/run_gpu_residual_source.py) checks the immutable source and build hashes, compiles the injected caller in private scratch, compares the full fresh Hemlock observations against the recorded fixture and supplies them to the Rust inventory differential. The Rust comparison covers GPU index/order and the three arithmetic fields and typed errors; the source's passthrough name/total/free fields are retained in the oracle observations.

**Scope.** Supplied i32 hardware and map values only. Dynamic Hemlock numeric conversions outside that boundary remain unqualified. Per-service total computation still requires retention of the first GPU encounter order as specified in the previous slice. Measurement assembly, DB effects and their ordering, profile/member and full GPU projection, native acquisition, signaling and registration activation remain open. Prior deviations in acquisition failure ordering, per-PID snapshots, shared-array serialization, safeguards and production collection failure handling remain explicitly unapproved.

**Next bounded gate.** Retain first-insertion GPU key order at the supplied per-service accumulation/total composition boundary and verify order-sensitive totals using the prior actual-source fixtures. Defer measurement assembly, persistence, projection and native activation.

**Verification.** Executed `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-residual-replay.sh` with private temporary HOME, data, declarations and checksum-pinned offline registry. The [replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-residual-replay.sh) completed rc0 at 2026-12-18 15:34:12 UTC (scratch `/tmp/witchgrid-residual.pK6aFhhZ`, Linux x86-64, Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and pinned Hemlock 2.16.0). `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings` and `cargo test --offline --locked --no-fail-fast` passed (122 passed, 0 failed, 26 opt-in ignored). The [fresh pinned-source GPU residual differential](/tmp/witchgrid-residual.pK6aFhhZ/output/gpu-residual.log) passed all 16 cases. All 15 preceding source comparisons passed (199 cases, including eight VRAM total and nine GPU accumulation cases, with their original divergence assertions). The replay verified all 121 Cargo/source/test input hashes before and after, preserved prior tracked source and assertions except the two module declarations, verified the tracked non-Rust tree and passed `git diff --check`. No sandbox failure occurred. The replay manifest excludes PARITY and PROGRESS and the [post-documentation check](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-residual-final-check.log) verifies the final input set and hashes. [Full command transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-residual-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-residual-replay.rc) · [Cargo log](/tmp/witchgrid-residual.pK6aFhhZ/output/cargo-test.log). Independent maintainer review subsequently passed at 2026-12-18 15:37:52 UTC: reviewed helper, fixtures, checksum-pinned source injection, differential and replay changes; independently ran `bash reviews/witchgrid-residual-replay.sh` (rc0, separate `reviews/witchgrid-residual-maintainer.log`/`.rc`). Formatting, strict Clippy normal/inventory, full Cargo tests (122 passed, 26 opt-in ignored), 16 actual-source residual cases and prior regressions passed; input manifest verified before/after. Latest fetched main `bf54c6156` trial merge clean; merged runtime untested. No native activation or production integration.

## Standalone per-service GPU key order composition

**2026-12-18 · Gate 3 partial · starting HEAD `60ac5bf248517ddf73b3d2fe97e0afd2609b4ab7`.** The [accumulation helper](src/inventory/gpu_accum.rs) now retains each service's decimal GPU keys in first-insertion order while using the existing ordered-claim checked addition. A vacant key is recorded even if its first usage is zero. Subsequent updates, including cancellation to zero, keep its position. Each service has an independent key order. `ServiceGpuUsage::key_order` exposes the retained order, and `ServiceGpuUsage::total` passes the map and that order to the existing checked `vram_total` helper. The legacy map serialization remains the same because the key order is skipped by Serde. The pure `accumulate_gpu_usage_with_totals` composition accumulates and totals each supplied service before advancing to the next. It returns the service usage and i32 total together or the first typed accumulation or total error, including the service index and failing app/GPU or key ordinal. No partial results are returned.

**Source differential design.** The [source runner](tests/run_gpu_order_source.py) verifies the pinned v0.9.7 commit `bf54c615694463ba42e10b794ae2649388003ecb`, the existing services.hml hash, the exact accumulation (1226–1227) and total (1131–1136) fragment hashes, and the same Hemlock 2.16.0 compiler, runtime, headers and JSON/environment module hashes. The [injected caller](tests/inventory_gpu_order_source.hml) uses both fragments unmodified, with supplied i32 compute-app rows and claims, recording the actual `per.keys()`, map and total/type or exception phase and service index. The [21 shared cases](tests/fixtures/inventory_gpu_order_cases.json) reuse the nine accumulation inputs and adapt the six nonempty total inputs to additive rows. Additional cases cover zero-first insertion, successful totals that would overflow or underflow in sorted key order, independent service key orders and competing failures within and across services. The Rust tests compare map values, key order, total and typed errors and separately check invalid claim references. The exact failing total key ordinal is asserted from the ordered inputs, since the source exception identifies the addition line.

**Scope.** Supplied claims and i32 arithmetic only. Persisted map JSON order, dynamic numeric types outside the supplied boundary, measurement assembly, persistence/partial DB effects, profile/member and GPU projection, native acquisition, activation and signaling remain open. Earlier acquisition failure ordering, snapshot behavior, shared-array serialization, safeguards and collection-failure deviations remain unapproved.

**Next bounded gate.** Compose the supplied per-service usage/total results with the existing per-GPU residual arithmetic at a pure input boundary, checking arithmetic and first-error order before any measurement projection or persistence.

**Verification.** The actual checksum-pinned source differential passed all 21 cases (12 successful case results, five total exceptions and four accumulation exceptions), including the order-sensitive MAX and MIN pairs and the earlier-total-before-later-accumulation case. The [source precheck transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuorder-source-precheck.log) and its [rc](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuorder-source-precheck.rc) record the fresh source and Rust results. The [isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuorder-replay.sh) completed rc0 at 2026-12-18 16:13:18 UTC (scratch `/tmp/witchgrid-gpuorder.i3YwzmJi`, Linux x86-64, Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and pinned Hemlock 2.16.0). It ran `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings` and `cargo test --offline --locked --no-fail-fast` (124 passed, 0 failed, 27 opt-in ignored). All 16 preceding source comparisons passed (215 cases, including residual, total and accumulation and the unchanged explicit divergence assertions). The replay verified all 125 Cargo/source/test input hashes before and after, allowed only the pinned accumulation implementation change and the additive test module declaration in tracked code, verified the tracked non-Rust tree and passed `git diff --check`. No sandbox failure was observed in these checks. [Full replay transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuorder-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuorder-replay.rc) · [Final input check](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuorder-final-check.log). Independent maintainer review passed at 2026-12-18 16:16:42 UTC. Reviewed the helper, fixtures, exact source injection and caller order, differential runner and replay changes. Independently ran `bash reviews/witchgrid-gpuorder-replay.sh` (rc0, separate `reviews/witchgrid-gpuorder-maintainer.log`/`.rc`, scratch `/tmp/witchgrid-gpuorder.fjZlZjJ9`). Formatting, strict Clippy normal/inventory, full Cargo tests (124 passed, 27 opt-in ignored), 21 actual-source GPU-order cases and preceding differential regressions passed; input hashes verified before/after. Prior test assertions preserved. Latest fetched main `bf54c6156` trial merge clean; merged runtime untested. No production integration or deployment.

## Standalone service usage and GPU residual composition

**2026-12-18 · Gate 3 partial · starting HEAD `2fca40bc9319229cf30c657287269c99a265c88a`.** The pure [composition helper](src/inventory/gpu_compose.rs) takes the supplied result of `accumulate_gpu_usage_with_totals` and an optional ordered GPU slice. It propagates a typed upstream service error before entering residual arithmetic. On success, it passes the per-service map references in encounter order to the existing `gpu_residual` helper, preserving service indices, maps, first-insertion key order and checked totals in the composition result. GPU rows retain their supplied order, including repeated indices. Residual failures retain the existing GPU row and operation (including the service row for sum overflow). The result contains both complete sets of arithmetic results or the first typed error.

**Source differential design.** The [injected caller](tests/inventory_gpu_compose_source.hml) supplies i32 compute-app values, ordered claims and i32 hardware rows. The [runner](tests/run_gpu_compose_source.py) verifies the exact v0.9.7 commit and services.hml SHA-256, extracts and checks the unchanged accumulation (1226–1227), total (1131–1136) and residual (1262–1269) fragments, and compiles them with the existing checksum-pinned Hemlock 2.16.0 compiler, runtime, headers and JSON/environment modules in private scratch. The fixture completes each service's accumulation and total before advancing and evaluates residuals only after all services finish. Source observations include ordered service maps, keys, totals and types, GPU arithmetic fields and types, or the exception phase and completed counts. The [23 shared cases](tests/fixtures/inventory_gpu_compose_cases.json) cover null and empty GPU lists, empty services, signed maps, explicit and fallback used memory, zero/clamp, missing keys, duplicate GPU indices, source-order totals, service-order intermediate sum failures, cancellation, both residual subtraction directions, GPU-row precedence and competing service/total/GPU failures. Rust checks the differentiated error variants and failing ordinals against the fixture inputs, since the source exception reports the operation line and completed counts rather than the failing key or service-sum ordinal.

**Scope.** Supplied successful service usage/total results or their typed error, and supplied i32 hardware rows. The caller must retain the source encounter order and supply results from the existing accumulation/total boundary. Actual measurement row selection, unclaimed-app assembly, DB effects and their ordering, profile/member and full GPU projection, persisted JSON order, dynamic numeric conversions, native collection and registration activation, and signaling remain open. Earlier acquisition failure ordering, snapshot behavior, shared-array serialization, safeguards and production collection-failure deviations remain unapproved.

**Next bounded gate.** Pure fixture-only measurement projection from supplied service metadata, attribution and arithmetic results, verifying the source field contract before integrating persistence or native collection. Independent maintainer review of this arithmetic slice remains required before publication.

**Verification.** The [isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpucompose-replay.sh) completed rc0 at 2026-12-18 16:52:02 UTC (scratch `/tmp/witchgrid-gpucompose.9KwPFhV3`). `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings` and `cargo test --offline --locked --no-fail-fast` passed (125 passed, 0 failed, 28 opt-in ignored). The [fresh pinned-source composition differential](/tmp/witchgrid-gpucompose.9KwPFhV3/output/gpu-compose.log) passed all 23 cases (11 successful, three accumulation exceptions, three total exceptions and six residual exceptions). All 17 preceding source comparisons passed (236 cases, including the 21 GPU-order cases and all explicit divergence assertions). The source precheck independently returned rc0 with the same 23 fresh observations. The replay checked all 130 Cargo/source/test input paths and hashes before and after, verified that the only edits to prior tracked Rust source/tests were the additive module declarations, verified the tracked non-Rust tree and passed `git diff --check`. All commands used private temporary HOME, data and declarations and the retained checksum-pinned reference and offline registry. No sandbox failure was observed in these checks. [Replay transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpucompose-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpucompose-replay.rc) · [Source precheck](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpucompose-source-precheck.log) · [Final manifest check](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpucompose-final-check.log). Independent maintainer review passed at 2026-12-18 16:56:05 UTC. Reviewed the pure composition helper, all 23 fixtures, exact source extraction and injected caller ordering, differential runner and replay changes. Independently ran `bash reviews/witchgrid-gpucompose-replay.sh` (rc0; separate `reviews/witchgrid-gpucompose-maintainer.log`/`.rc`, scratch `/tmp/witchgrid-gpucompose.FEfut1pF`). Formatting, strict Clippy normal/inventory, full Cargo tests (125 passed, 28 opt-in ignored), 23 actual pinned-source composition cases and preceding differential regressions passed, with input manifests verified before/after and prior assertions preserved. Latest fetched main `bf54c6156` trial merge clean; merged-tree runtime remains untested. No production integration or deployment.

## Standalone ordinary measurement-row projection

**2026-12-18 · Gate 3 partial · starting HEAD `abd770fd2712c5fd8aeb44878eb40294d124988f`.** The [pure projection helper](src/inventory/row_projection.rs) accepts metadata for one already-selected ordinary running or lingering-stopped service and its supplied successful `(ServiceGpuUsage, i32)` result. The caller supplies the corresponding metadata, signed i32 port and PID, string id/profile/state, optional UTF-8 GPU JSON and nullable i64 uptime, and the successful profile fingerprint string (including empty). The ten fields follow the v0.9.7 `agent/services.hml` 1234–1241 entry: `id`, `profile`, `port`, `pid`, `state` (stopped becomes stopping), `gpus` (parse or default), `vram_mb`, `vram_total_mb`, `uptime_s`, `profile_fp`. The supplied result and fingerprint are copied into the entry. GPU JSON uses Serde parsing and defaults null or rejected text to an empty array. Non-null decoded values pass through, including arrays with repeated indices and non-array JSON. No existing public/store path calls this helper.

**Source differential design.** The [source caller](tests/inventory_row_projection_source.hml) executes the unmodified entry (1234–1241, SHA-256 `d3fc0c0f9f8d3926f3d027730449c1ea99b41a2efcbf18f91175109b32944712`) and `parse_or_null` (1910–1914, SHA-256 `d5143444bb438e7eb1240f911686a1fa74fcb40bb3173722399479e1d8e3b79f`) from v0.9.7 commit `bf54c615694463ba42e10b794ae2649388003ecb` (whole services.hml SHA-256 `0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249`). The caller injects the row object and per-GPU map (values converted to i32) from each fixture. Its `vram_total(per): i32` and `row_profile_fp(profile_json): string` stubs return the supplied successful values at the source call sites. The source's actual `row_profile_fp` (1138–1142, which parses the profile and invokes fingerprinting) is outside this slice. The [runner](tests/run_row_projection_source.py) checks source and build hashes, compiles with the pinned Hemlock 2.16.0 compiler/runtime, headers and JSON/environment modules, and compares every decoded output field to the fixture and fresh Rust inventory differential. The Rust test builds the supplied successful pair through the prior accumulation/total helper and asserts its map/total before projecting.

**Scope.** The [16 fixture cases](tests/fixtures/inventory_row_projection_cases.json) exercise running and stopped, supplied fingerprints including empty and Unicode, empty/multi-GPU and signed/zero usage maps, nullable/missing/zero/negative/wide uptime, missing/SQL-null/empty/malformed GPU JSON, JSON null, integer arrays, booleans, zero, strings including empty, and objects. Qualification is for these supplied representable values and common JSON values of the demonstrated kinds (i32 integer values, ordinary Unicode strings, booleans, null, arrays and unique-key objects); general malformed-input acceptance, parser-specific limits and syntax, dynamic numeric/string types, and raw object serialization order remain open. Prior eligibility/DB selection, shared role/member queries and augmentation, persistence including partial DB effects and failure order, whole measurement assembly, native collection/activation and signaling remain outside the helper. Previously recorded unapproved deviations remain open.

**Independent maintainer review.** Passed 2026-12-18 17:36:36 UTC. Reviewed the helper, 16 fixtures, exact source fragments and dependency injection, differential runner and replay changes; independently ran `bash reviews/witchgrid-rowprojection-replay.sh` (rc0; separate `reviews/witchgrid-rowprojection-maintainer.log`/`.rc`). Formatting, strict Clippy normal/inventory, full Cargo tests (126 passed, 29 opt-in ignored), all 16 new source cases and prior differential regressions passed. Input manifests verified before/after; prior assertions preserved. Latest fetched main `bf54c6156` trial merge clean; merged runtime still untested. No native activation or deployment.

**Next bounded gate.** Pure fixture-only shared-server member-field extension of the projected measurement entry using supplied ordered member profile names and successful profile fingerprints. Compare the field construction from `services.hml` 1244–1252 with injected already-selected member rows/results. Defer the member SQL query, filtering/order selection, DB writes, native collection and measurement integration.

**Verification.** The [final isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rowprojection-replay.sh) completed rc0 at 2026-12-18 17:33:24 UTC (scratch `/tmp/witchgrid-rowprojection.p4dhQYqY`, Linux x86-64, Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and checksum-pinned Hemlock 2.16.0). `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings` and `cargo test --offline --locked --no-fail-fast` passed (126 passed, 0 failed, 29 opt-in ignored). The [fresh pinned-source row projection differential](/tmp/witchgrid-rowprojection.p4dhQYqY/output/row-projection.log) passed all 16 cases. All 18 prior source comparisons passed (259 cases, including GPU composition/order and all existing explicit divergence assertions). The manifest covered 135 Cargo/source/test paths with SHA-256 `6476bf9734a43ee24251883b967d31806297e1764b76cf47db3a13a23dce28f8`, checked before and after. Only the two additive module declarations changed prior tracked Rust code/tests, all original assertions were preserved, and tracked non-Rust files and `git diff --check` passed. The initial 15-case replay also passed; the final replay includes an additional empty decoded string case and varied numeric passthrough metadata. Commands used private temporary HOME, data, declarations, and the pinned reference and offline registry. [Full transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rowprojection-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rowprojection-replay.rc) · [Result and commands](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rowprojection-result.md). Independent maintainer review and replay subsequently passed as recorded above. Reviewed row projection is committed at `50509e3de0b6eae2910dffd5a6493de620b02515`.

## Fixture-only shared-server member extension

**2026-12-18 · Gate 3 partial · starting HEAD `50509e3de0b6eae2910dffd5a6493de620b02515`.** The [pure additive helper](src/inventory/members.rs) takes a supplied ordinary ten-field projected entry as a JSON object, an optional string share role and ordered `MeasurementMember` values containing string profile names and successful fingerprint strings. Only exact `server` adds `members`. An empty selection yields `members: []`; other roles leave the field absent. Each selected member contributes `{profile, fp}` in supplied order, including repeated profile names and identical member pairs. All ten pre-existing decoded fields are preserved. The helper assumes the entry initially has no `members` field and the caller supplies already-selected rows and resolved fingerprints. There are no production callers.

**Pinned source differential.** The [runner](tests/run_members_source.py) verifies the v0.9.7 source at commit `bf54c615694463ba42e10b794ae2649388003ecb` (whole `agent/services.hml` SHA-256 `0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249`) and unchanged lines 1244–1252 (SHA-256 `fd2b5fbe3f62f82421b69b433fab04cd3e633167acc3000c2d2cc068d7b9a091`). It compiles the fragment in the [private caller](tests/inventory_members_source.hml) using the checksum-pinned Hemlock 2.16.0 compiler, runtime, headers and imported JSON/environment modules. Both sides start with supplied running or lingering-stopped entries from the prior row projection corpus. The query stub supplies ordered member profile/profile_json rows and records the single share-key argument; the fingerprint stub verifies each opaque input in encounter order and returns the corresponding supplied successful result. Source observations compare the complete decoded entry and exact query-key and fingerprint-input traces against the [nine cases](tests/fixtures/inventory_members_cases.json). The Rust differential compares the complete entry with the fresh source result. Cases include missing/null/empty/non-server roles, a case mismatch, a member-role guard-only input, an empty server selection, one member, and a deliberately supplied order with repeated names, distinct and repeated fingerprints, empty strings and ordinary Unicode. The member-role case tests the isolated guard; SQL eligibility is outside this slice. The server cases test the supplied sequence independent of SQL sorting. Missing and null role both map to `None` at the Rust boundary.

**Scope.** Qualification covers supplied representable role/profile/fingerprint strings and the projected entry values exercised here. Member SQL selection/filtering and sorting, row validity, dynamic types, real fingerprint calculation and failure behavior, raw serialization order, DB writes and effects, measurement assembly, native IO and signaling remain open. Earlier unapproved deviations remain open. This is a fixture-only field extension.

**Next bounded gate.** After independent review and replay, implement pure fixture-only GPU measurement row projection from supplied hardware row metadata (`index`, nullable `name`, `total_mb`, `free_mb`) and successful `used_mb`, `services_mb`, `other_mb` arithmetic results, using the exact pinned entry construction at `services.hml` 1268–1269. Defer whole measurement assembly, DB effects, query selection, native acquisition and production callers.

**Verification.** The [isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-members-replay.sh) completed rc0 at 2026-12-18 18:11:21 UTC (scratch `/tmp/witchgrid-members.OCP2I3bj`, Linux x86-64, Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and checksum-pinned Hemlock 2.16.0). `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings` and `cargo test --offline --locked --no-fail-fast` passed (127 passed, 0 failed, 30 opt-in ignored). The [actual source/Rust differential](/tmp/witchgrid-members.OCP2I3bj/output/members.log) passed all nine cases. All 19 prior source comparisons passed (275 cases, including the 16 row projection cases and previously recorded divergence assertions). The manifest covered 140 Cargo/source/test paths with SHA-256 `cd804ccb2984582df34f31c444c947eafa5ededdba7b8e6017eb994538f5cd3b`, verified before and after. The replay checked that only the two additive module declarations changed prior tracked Rust code/test inputs, verified the tracked non-Rust tree, and passed `git diff --check`. The separate source-only precheck also passed rc0. Private temporary HOME, data, declarations, offline registry and pinned build artifacts were used. [Replay transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-members-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-members-replay.rc) · [Result and commands](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-members-result.md). Independent maintainer review of the helper, complete corpus, source injection and replay script passed. Maintainer replay completed rc0 at 2026-12-18 18:40:11 UTC in `/tmp/witchgrid-members.wbugp0hK`, with the same fmt, both strict Clippy targets, 127 passing Cargo tests (30 opt-in ignored), nine member source cases and all prior source regressions passing. The pinned input manifest and prior assertions were preserved. Evidence: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-members-maintainer.log` and `.rc`. This remains a fixture-only extension; no native collection, SQL selection or production activation was qualified.

## Fixture-only GPU measurement-row projection

**2026-12-18 · Gate 3 partial · starting HEAD `0f14d05334f009096f42fc750f34ba11985b5112`.** The [pure projection helper](src/inventory/gpu_projection.rs) takes supplied hardware metadata (i32 index, nullable UTF-8 name, i32 total/free MB) and the corresponding successful `GpuResidual` from the existing arithmetic boundary. It copies the seven fields at `agent/services.hml` 1268–1269: index, name, total_mb, used_mb, free_mb, services_mb and other_mb. The caller supplies the matching residual for each hardware row in encounter order. The helper accepts supplied values and performs no arithmetic or pairing by key. Missing and null name both become a present JSON null field. Unrelated hardware fields are absent from the result.

**Pinned source differential.** The [runner](tests/run_gpu_projection_source.py) checks the v0.9.7 source at commit `bf54c615694463ba42e10b794ae2649388003ecb` (whole services.hml SHA-256 `0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249`) and extracts unchanged lines 1268–1269 (SHA-256 `6dd4ee53c6ab091a550884eac827780b88bf0325e544a84b1dffcb0135989205`). The [fixture caller](tests/inventory_gpu_projection_source.hml) binds each supplied hardware row and its successful used/services/other values, casts the numeric boundary to i32 and executes the exact fragment in supplied row order. The compiler, runtime, headers and imported JSON/environment modules are checksum-pinned Hemlock 2.16.0 artifacts. The [four shared cases](tests/fixtures/inventory_gpu_projection_cases.json) cover an empty sequence, a named Unicode GPU, missing/null/empty names, extra hardware fields, zero and signed supplied results, and an out-of-index-order sequence with repeated GPU indices and distinct row metadata. All seven decoded fields, absence of extraneous fields, and array order are asserted against fixture expectations and fresh source observations by the Rust differential.

**Scope.** Supplied representable i32 values, ordinary Unicode or nullable names and correctly paired successful results are the input boundary. Dynamic types, raw serialization order, row/result association across separate sequences, whole measurement assembly, selection, DB effects, native acquisition and production activation remain open. Prior arithmetic, error boundaries and unapproved deviations are retained.

**Next bounded gate.** After independent review and replay, pure fixture-only successful measurement-object assembly at the exact return expression in `services.hml` 1271, taking supplied measured_at, ordered projected service entries (including member extensions), ordered projected GPU rows and ordered unclaimed app rows. Compare the complete decoded four-field object using those supplied successful outputs. Defer selection, arithmetic/failure integration, DB effects, timestamp acquisition, native collection and production callers.

**Verification.** The [isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuprojection-replay.sh) completed rc0 at 2026-12-18 19:14:44 UTC (scratch `/tmp/witchgrid-gpuprojection.VMM0ymps`, Linux x86-64, Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and checksum-pinned Hemlock 2.16.0). Formatting, normal and inventory-target strict Clippy, and `cargo test --offline --locked --no-fail-fast` passed (128 passed, 0 failed, 31 opt-in ignored). All four [new source/Rust cases](/tmp/witchgrid-gpuprojection.VMM0ymps/output/gpu-projection.log) and 20 prior source comparisons (284 prior cases, including existing explicit divergence assertions) passed. The manifest covered 145 Cargo/source/test paths (SHA-256 `c67f8c5b233ed5fafa73c04cb39dc61aede6d65d0c3ac451f95d96c989d82987`), verified before and after. The replay checked the two additive module declarations as the only changes to prior tracked Rust source/test inputs, checked the unchanged tracked non-Rust tree and passed `git diff --check`. All runs used private temporary HOME, data and declarations, the retained checksum-pinned reference and offline registry. [Replay transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuprojection-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuprojection-replay.rc) · [Result and commands](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuprojection-result.md). Independent maintainer review of the helper, complete corpus, exact source injection and replay changes passed. Maintainer replay completed rc0 at 2026-12-18 19:17:39 UTC: `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings`, and `cargo test --offline --locked --no-fail-fast` passed (128 passed, 31 opt-in ignored). Four fresh GPU projection source cases and all 20 prior comparisons passed; input manifest and prior assertions preserved. Evidence: `/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-gpuprojection-maintainer.log` and `.rc`. Latest fetched main `bf54c6156` trial merge clean at starting HEAD; merged runtime untested. No production activation or deployment.

## Fixture-only successful measurement-object assembly

**2026-12-18 · Gate 3 partial · starting HEAD `af9db030204f2a878695d627f2bfbd939a83796c`.** The [pure helper](src/inventory/measurement.rs) assembles the four fields `measured_at`, `gpus`, `services` and `other` from supplied timestamp text and ordered JSON rows already projected or unclaimed. It preserves the timestamp verbatim, complete rows, array order, duplicates, and member extensions (including absent and empty members). The five [shared fixtures](tests/fixtures/inventory_measurement_cases.json) cover an empty measurement, all arrays populated with distinguishable out-of-order and repeated rows, and each array populated independently. Timestamps include arbitrary Unicode text, an empty string and a newline.

**Pinned source differential.** The [runner](tests/run_measurement_source.py) checks the whole v0.9.7 `agent/services.hml` from `bf54c615694463ba42e10b794ae2649388003ecb` (SHA-256 `0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249`) and extracts unchanged line 1271 (SHA-256 `018d5cca077df214ae57ceb2ae7c4641406c0cdd569e0130e1755600acd344a3`). The [fixture caller](tests/inventory_measurement_source.hml) binds `now`, `svc_out`, `gout` and `other` directly from inputs and executes that return. Compiler, runtime, required headers and JSON/environment imports are pinned Hemlock 2.16.0 artifacts. The Rust test compares the complete decoded object with both fixture expectations and fresh source observations.

**Scope.** Supplied successful, JSON-representable projected rows and UTF-8 timestamp strings only. Raw serialization order, selection, arithmetic/failure integration, DB effects, timestamp acquisition, native collection and production callers remain open. Prior deviations remain unapproved.

**Next bounded gate.** After independent review, compose the successful measurement assembly with supplied already-selected rows and the existing pure projection/member helpers in fixture encounter order. Establish a pinned source differential for that composition before considering arithmetic/failure, selection or DB ordering and native integration.

**Verification.** The [isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-measurement-replay.sh) completed rc0 at 2026-12-18 19:51:42 UTC (scratch `/tmp/witchgrid-measurement.NpgsCD9m`, Linux x86-64, Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12, pinned Hemlock 2.16.0). `cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`, `cargo clippy --offline --locked --test inventory -- -D warnings`, and `cargo test --offline --locked --no-fail-fast` passed (129 passed, 0 failed, 32 opt-in ignored). All five [new actual-source comparisons](/tmp/witchgrid-measurement.NpgsCD9m/output/measurement.log) and all 21 prior comparison groups (288 prior cases, including existing divergence assertions) passed. The 150-path input manifest SHA-256 `6aee2245800dc62bdccb08f8aad19f6dd2e1645680d3e9a2a1274bab24273efe` was checked before and after. Prior tracked Rust source/tests differ only by two additive module declarations; tracked non-Rust source and dependency manifests were preserved. Private scratch HOME, data, declarations, offline registry and retained checksum-pinned artifacts were used. [Replay transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-measurement-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-measurement-replay.rc) · [Result](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-measurement-result.md). Independent maintainer review passed at 2026-12-18 19:55:01 UTC: reviewed all five new files, additive module declarations and replay changes; separately ran `bash reviews/witchgrid-measurement-replay.sh` (maintainer rc0, scratch `/tmp/witchgrid-measurement.whGNLkfm`). Formatting, both strict Clippy commands, Cargo tests (129 passed, 32 opt-in ignored), five new actual-source cases and all prior source comparisons passed. Manifest and prior-assertion checks passed before/after. Evidence: `reviews/witchgrid-measurement-maintainer.log` and `.rc`. Latest fetched main `bf54c6156` trial merge clean at starting HEAD; merged runtime still untested. No native integration or deployment.

## Fixture-only successful projection composition

**2026-12-18 · Gate 3 partial · starting HEAD `308a3bd6b6f8d69bbcc9d1d75f9d18f6742946d8`.** The [pure composition helper](src/inventory/projection_compose.rs) pairs each supplied selected service row with its successful usage/total, role and ordered member fingerprints, and each supplied hardware row with its successful GPU residual. It calls ordinary measurement-row projection, extends each resulting object with members when appropriate, projects the GPU rows, and calls the existing whole measurement assembly with supplied timestamp and ordered unclaimed apps. Pairing is explicit in each input row; no lookup, selection or arithmetic occurs in the helper.

**Pinned source differential.** The [runner](tests/run_projection_compose_source.py) verifies the v0.9.7 services.hml SHA-256 and inserts the checksum-pinned, unchanged parse-or-null (1910–1914), service projection through member extension and append (1234–1253), GPU projection (1268–1269) and return (1271) into one [fixture caller](tests/inventory_projection_compose_source.hml). It injects successful totals and profile fingerprints and ordered member query results at the actual call sites. The source also checks the query argument and the ordered fingerprint calls per service. The five [shared cases](tests/fixtures/inventory_projection_compose_cases.json) include ordinary running, shared running and lingering stopped services in the same measurement, two out-of-index-order GPUs, three ordered members with distinct fingerprints, repeated unclaimed PIDs, null uptime and malformed GPU JSON. Other cases cover an empty server membership alongside an ordinary service, empty GPU and app selections, GPUs with no services, null GPU selection with only unclaimed apps, and all arrays empty. Each compares the complete decoded four-field measurement with static expectations and the fresh source observations. Rust prepares its typed successful usage pairs via the existing accumulation helper in the test setup and verifies their maps and totals before invoking the projection boundary.

**Scope.** Successful, representable supplied results only. The row/result pairs and member/app order are caller preconditions. Selection, arithmetic and failure integration, DB effects including operation order, timestamp acquisition, raw JSON serialization order, dynamic numeric/parser gaps, native collection and production callers remain open. Prior deviations remain unapproved. Gate 3 remains partial.

**Next bounded gate.** After independent review, connect the existing supplied-claim accumulation/total and GPU residual arithmetic to the projection composition at a pure fixture boundary. Compare realistic successful complete objects with pinned source and retain the existing typed arithmetic-error precedence where applicable. Keep already-selected services, claims, fingerprints, timestamp and unclaimed apps supplied; defer SQL selection, persistence and its interleaving, and native activation.

**Verification.** The [isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-projection-compose-replay.sh) completed rc0 at 2026-12-18 20:29:55 UTC (scratch `/tmp/witchgrid-projection-compose.qCTZAprx`, Linux x86-64, Rust/Cargo 1.94.0, Clippy 0.1.94, Python 3.10.12 and pinned Hemlock 2.16.0). Formatting, both strict Clippy targets and `cargo test --offline --locked --no-fail-fast` passed (130 passed, 0 failed, 33 opt-in ignored). The five new [actual-source whole-object cases](/tmp/witchgrid-projection-compose.qCTZAprx/output/projection-compose.log) and all 22 preceding comparison groups (293 prior cases, including the existing deliberate divergence assertions) passed. The [pre-edit manifest](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-projection-compose-before.sha256) verified the 150 prior input hashes (SHA-256 `6aee2245800dc62bdccb08f8aad19f6dd2e1645680d3e9a2a1274bab24273efe`), allowing exactly two additive module declarations. The 155-path replay manifest (SHA-256 `3496c9a432c704de1c21216d6ca56c0f0545714502891bd199f40b012df7b960`) was verified before and after in the scratch copy and working tree. The tracked non-Rust tree and prior test assertions were preserved. No sandbox denial or test failure was observed in the replay. [Transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-projection-compose-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-projection-compose-replay.rc) · [Result and commands](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-projection-compose-result.md). Independent maintainer review passed at 2026-12-18 20:33:52 UTC: reviewed the five new files, additive module declarations and replay; separately ran `bash reviews/witchgrid-projection-compose-replay.sh` (maintainer rc0, scratch `/tmp/witchgrid-projection-compose.ZQ0u6CHK`). `cargo fmt --check`, both strict Clippy targets, Cargo tests (130 passed, 33 opt-in ignored), five new actual-source cases and all 22 prior comparison groups passed. Before/after manifests and prior-assertion preservation checks passed. Evidence: `reviews/witchgrid-projection-compose-maintainer.log` and `.rc`. Latest fetched main `bf54c6156` trial merge clean at starting HEAD; merged-tree runtime qualification and production integration remain pending.

## Fixture-only measured inventory composition

2026-12-18, Gate 3 partial. Independently reviewed the new pure helper, Rust tests, pinned source caller/runner and fixture corpus. The helper pairs selected service metadata and supplied claims, reuses accumulation/totals and GPU residual arithmetic, then composes the successful measurement object. Original typed arithmetic errors propagate with no partial object. No production callers or dependency changes.

Independent command from the Oxana workspace:

```bash
bash reviews/witchgrid-measured-compose-replay.sh > reviews/witchgrid-measured-compose-maintainer.log 2>&1
```

Exit 0, completed 2026-12-18 21:13:47 UTC; scratch /tmp/witchgrid-measured-compose.RcNPXIor. Ran cargo fmt --check; cargo clippy --offline --locked -- -D warnings; cargo clippy --offline --locked --test inventory -- -D warnings; cargo test --offline --locked --no-fail-fast. 132 passed, 34 opt-in ignored. The runner separately executed the new opt-in actual-source comparison: 21 cases passed against checksum-pinned Hemlock 2.16.0/v0.9.7 fragments, as did all 22 inherited source comparison groups. Cases cover whole mixed ordinary/shared/lingering objects, ordering and empty boundaries, service accumulation/total and GPU residual failures and precedence. Internal total-key and residual-service ordinals are fixture assertions, not directly observed source ordinals; invalid references are Rust-only boundary checks.

Manifest 3d0d628e55e9ec156a16968b6ce7c3c1a7359a69816db903516d62311ef44839 covers 160 source/test/build inputs. Replay verified all 155 preceding inputs unchanged except two additive module declarations, and rechecked the complete manifest before/after. Private HOME/data/declarations, compiler copy, offline registry and fake fixtures only. The initial agent Clippy error was corrected before the independently passing replay. Agent launcher3147970 finished rc0 and was absent before independent verification.

Latest fetched main bf54c6156 trial merge at baseline0bc8dfc3d was clean; merged runtime untested. Source interleaves projection with arithmetic; Rust computes pure arithmetic first. Successful supplied fingerprints/member queries and representable metadata are preconditions. SQL selection, DB effects/interleaving, timestamp/fingerprint acquisition, native IO, general dynamic-type/JSON compatibility, platform/live qualification and production activation remain open.

Next bounded stage: compose attribute_compute_apps with measured inventory using supplied query rows, PID membership, lingering flags and agent PID. Derive claims, selected row pairing by original index and ordered unclaimed apps from one app slice. Compare whole objects with pinned eligibility/claim/other loops and existing arithmetic/projection fragments. Keep actual membership acquisition, SQL/DB effects, native IO and production callers deferred.

Replay/result/agent and maintainer logs/rc live under Oxana reviews/witchgrid-measured-compose-*. Replay pins the starting HEAD and pre-documentation tree; adapt baseline/docs validation transparently before rerunning after publication. No replacement PR, merge or deployment.

## Fixture-only attributed inventory composition

**2026-12-18 · Gate 3 partial · reviewed commit `d0a290325640b70aac3716bf949abff8ff65c4ce`.** The [attributed composition helper](src/inventory/attributed_compose.rs) derives claims and ordered unclaimed apps from a single supplied app slice and pairs eligible query rows with claims by original row index. It feeds the existing measured composition, retaining typed arithmetic errors and precedence. PID sets, lingering results, ordered query rows, successful fingerprints/member queries and timestamp are supplied.

Independent maintainer review and `bash reviews/witchgrid-attributed-compose-replay.sh` completed rc0 at 2026-12-18 21:52:40 UTC (scratch `/tmp/witchgrid-attributed-compose.qcdVtqWK`). Formatting, strict offline locked Clippy (normal and inventory target), and `cargo test --offline --locked --no-fail-fast` passed (133 passed, 35 opt-in ignored). The separate [actual-source differential](tests/run_attributed_compose_source.py) passed 18 cases against pinned v0.9.7 claim, other, arithmetic and projection fragments, along with 23 inherited runner invocations. Manifest `c8728b164a1d5a74ac1576f4bdc0fb27828881df48ba93d402f83ecee0918098` verified 165 inputs before/after, preserving 160 prior inputs except two additive module declarations. Private HOME/data/declarations, offline registry and pinned compiler copy were used. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-attributed-compose-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-attributed-compose-maintainer.rc) · [Result](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-attributed-compose-result.md).

Internal total-key and residual-service ordinals remain Rust fixture assertions. SQL selection/effects/interleaving, native collection, dynamic-type compatibility, platform/live qualification and production callers remain open. Next bounded stage: derive each eligible row's PID set from a supplied typed process table using the existing membership helper, comparing complete measurement objects while preserving row order, filtering, overlap and arithmetic precedence.

## Fixture-only supplied process membership composition

**2026-12-18 · Gate 3 partial · reviewed commit `2d09dfc0966d6b90489010e99d21891906510c85`.** The [membership composition helper](src/inventory/membership_compose.rs) derives PID sets from a supplied typed process table for eligible rows, retains original query indices and forwards into attributed inventory composition. The source interleaves membership and arithmetic. Rust computes eligible memberships first, so qualification is limited to successful supplied typed tables.

The Oxana cursor records independent maintainer review of the helper, tests, pinned source caller/runner, replay and fixture corpus. The separate `bash reviews/witchgrid-membership-compose-replay.sh` completed rc0 at 2026-12-18 22:32:08 UTC (scratch `/tmp/witchgrid-membership-compose.gPKeIpZS`). Formatting, strict offline locked Clippy (normal and inventory target) and `cargo test --offline --locked --no-fail-fast` passed (134 passed, 36 opt-in ignored). The separate [actual-source differential](tests/run_membership_compose_source.py) passed 14 new cases, and inherited runner checks passed. Manifest `49f5e2f8df5508a83bd4553e4d0640ad49b5cd788f8326881a501d2d300b1165` verified 170 inputs before/after, preserving 165 inherited inputs except two additive module declarations. The replay checked additive documentation hashes and used private HOME/data/declarations, pinned compiler copy, offline registry and fakes. The initial new source-only total-error line expectation was corrected from 44 to 43 before independent replay. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-membership-compose-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-membership-compose-maintainer.rc) · [Cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md).

Lingering results, query rows, successful fingerprints/member queries and timestamp remain supplied. Internal total-key and residual-service ordinals remain Rust fixture assertions. SQL effects/interleaving, native acquisition, platform/live qualification and production callers remain open. Latest fetched main `bf54c6156` trial merge was clean at the preceding baseline; merged runtime remains untested. Next bounded stage is the pure supplied-input stopped-row lingering decision, including dependency short-circuit order.

## Fixture-only stopped-row lingering decision

**2026-12-18 · Gate 3 partial · starting HEAD `2d09dfc0966d6b90489010e99d21891906510c85`.** The [standalone decision](src/inventory/lingering.rs) consumes nullable typed share role, converted i32 age, signed i32 PID and nullable profile JSON text. Its supplied dependency interface evaluates the agent PID, binary lookup, group liveness, process liveness and service health in source order, stopping at each early return or short circuit. The [source runner](tests/run_lingering_source.py) extracts the exact v0.9.7 function at services.hml 287–296 and the escalation window declaration at 1518, with checksum pins. The [fixture caller](tests/inventory_lingering_source.hml) supplies successful dependency results and records ordered calls and arguments. The [18 shared cases](tests/fixtures/inventory_lingering_cases.json) assert both return and call traces, including member/age/PID exclusions, null or omitted fields, threshold equality, signed ages, local group liveness, nonlocal process/health outcomes and literal role/binary matching.

The boundary assumes successfully converted i32 `since_s` values and representable typed row fields. Dynamic conversions, malformed row types, dependency failures, profile parsing, SQL selection/effects, native PID and liveness acquisition, and production callers remain unqualified. No integration into membership or inventory composition is included. See the [isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-lingering-replay.sh) and [run result](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-lingering-result.md) for this slice's execution status. Independent maintainer review is pending.

Next bounded gate, following independent replay, is to compose the supplied stopped-row decision with eligible membership composition while preserving selection and dependency order.

Independent maintainer replay of published `8b1556ace` evidence (run against its starting HEAD `2d09dfc`) completed rc0 at 2026-12-18T23:12:47Z in `/tmp/witchgrid-lingering.Lmp21yGN`. Formatting, strict offline locked Clippy (normal and inventory test target), 135 Cargo tests passed (37 opt-in ignored), all 18 new actual-source cases and 25 inherited runner invocations passed. The 175-path before/after input manifest was `65f9a90187d1c7ebf278b71a3c308b8305de8303fbc5c01beb69de2a66bff705`. The [maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-lingering-maintainer.log), [rc](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-lingering-maintainer.rc) and [cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md) record the independent outcome, superseding the pending status above.

## Fixture-only lingering and membership composition

**2026-12-18 · Gate 3 partial · starting HEAD `8b1556aceb2e757e26722831a16f6bd96c31d932`.** The [composition helper](src/inventory/lingering_compose.rs) applies the source running/stopped and non-member predicate to typed candidates supplied in query order, derives lingering flags only for stopped query rows through the existing standalone decision, then invokes the existing membership composition. Rows skipped by the lingering or PID guards retain their query positions; app claims and the ordered unclaimed app array use the same original app slice. The query's sorting and actual SQL execution remain supplied/outside this boundary.

The [source runner](tests/run_lingering_compose_source.py) verifies the release services.hml hash and inserts the pinned row-query call (1208–1213), stopped-row function (287–296), window (1518), membership, claim, arithmetic, projection and return fragments into a [fixture caller](tests/inventory_lingering_compose_source.hml). Its supplied query implements the typed selection predicate and records decision dependency names and arguments in candidate encounter order. The six [shared cases](tests/fixtures/inventory_lingering_compose_cases.json) compare complete measurements and dependency traces, including mixed ordinary/shared/stopped rows, excluded roles and states, signed PID/age limits, local and nonlocal short circuits, a health result flip changing claim ownership and unclaimed apps, an accumulation overflow preserving the original query ordinal, and empty/excluded selections. The error case has no later stopped decisions; the phase and original row/app indices are observed with the actual arithmetic expression.

The scope is successful typed row/dependency/table inputs, supplied fingerprints/member rows and provided GPU/apps. Lingering checks precede membership and arithmetic in Rust. Only the decision calls and successful measurement results (plus the isolated arithmetic case) are compared; general interleaving, dependency failure, SQL effects, native process and health acquisition, conversion and profile parsing, platform/live qualification and production integration remain open. [Isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-lingering-compose-replay.sh) and [result](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-lingering-compose-result.md) record the author's execution. Independent maintainer review remains pending. Next bounded gate is supplied successful binary lookup/profile parsing for the stopped-row dependency, with pinned source and no process acquisition.


Independent maintainer replay of published `4945cbbd58c25fb1199ef5e27d4c2582efafb966` evidence (run against its starting HEAD `8b1556ace`) completed rc0 at 2026-12-18T23:52:48Z in `/tmp/witchgrid-lingering-compose.KJOjFoQP`. Formatting, strict offline locked Clippy (normal and inventory test target), 136 Cargo tests passed (38 opt-in ignored), all six new actual-source cases and 26 inherited runner invocations passed. The 180-path manifest `063c7614bb2e97d10c16fe188e556a26404626089a4f0fe5829e157d4aa15232` was verified before/after. All 175 inherited input paths were preserved except the two additive module declarations; documentation hashes passed. Private HOME/data/declarations, pinned compiler, offline registry and fakes were used. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-lingering-compose-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-lingering-compose-maintainer.rc) · [Cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md). This supersedes the pending status above. General effects/interleaving and production integration remain open.

## Fixture-only supplied profile-text binary lookup

**2026-12-18 · Gate 3 partial · starting HEAD `4945cbbd58c25fb1199ef5e27d4c2582efafb966`.** The [standalone helper](src/inventory/row_binary.rs) takes optional supplied profile JSON text and looks up the top-level `binary`. Missing or null text, malformed JSON, absent or null fields default to `llama-server`. Strings pass through literally, including empty strings. The [source runner](tests/run_row_binary_source.py) injects unmodified v0.9.7 services.hml 1099–1103 (slice SHA-256 `0f7f0f5508729541fb211bbb37674007099e05419badcd0ac5eed77eb5294b10`, full source SHA-256 `0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249`) into a [caller](tests/inventory_row_binary_source.hml) using the pinned Hemlock 2.16.0 JSON parser. The [21 supplied cases](tests/fixtures/inventory_row_binary_cases.json) assert the source return value and dynamic type, including 17 typed string/default matches and four explicit Rust refusals. The source returns non-null numeric, boolean, array and object binary fields unchanged despite its string annotation. The Rust helper reports `NonStringBinary` for these fields. That typed boundary is an unapproved limitation for general replacement.

Rust uses Serde JSON. Qualification covers the tested common JSON values and malformed samples; general parser acceptance, duplicate keys, numeric conversions and dynamic-type behavior remain open. Non-text database values, SQL and native acquisition, downstream effects, production callers and integration into lingering composition remain outside this slice. See the [isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-row-binary-replay.sh) and [result](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-row-binary-result.md) for execution evidence. Independent maintainer execution and review are pending. Next bounded step after review is to supply this lookup to the fixture-only lingering decision for the qualified string/default boundary, retaining its existing short-circuit assertions and explicitly handling unsupported values.

Independent maintainer replay of published `f2154a313411567c08c8d442fe81eb066ffb310d` evidence (run against starting HEAD `4945cbbd5`) completed rc0 at 2026-12-19T00:31:46Z in `/tmp/witchgrid-row-binary.4UrbXcRk`. Formatting, both strict offline locked Clippy targets, 137 Cargo tests (39 opt-in ignored), 21 actual-source cases (17 string/default matches and four explicit Rust refusals), and 27 inherited runner invocations passed. The 185-path input manifest `14a577800bb2af9479678f0ec663e4f536b61570a9aa3caea90c88ba3ced39d4` verified before/after, preserving 180 inherited inputs except the two additive module declarations. Documentation hashes passed. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-row-binary-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-row-binary-maintainer.rc) · [Cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md). This supersedes the pending status above. Dynamic nonstrings and general parser compatibility remain unapproved limitations.

## Fixture-only binary lookup and lingering decision

**2026-12-18 · Gate 3 partial · starting HEAD `f2154a313411567c08c8d442fe81eb066ffb310d`.** The [fallible decision](src/inventory/binary_lingering.rs) calls the existing typed `row_binary` only after the member, converted-age and PID guards. It returns `NonStringBinary` immediately if lookup refuses a value, with no subsequent group/process/health calls. For a successful lookup the literal `local` branch evaluates group liveness; other strings evaluate process liveness and then health only when the process is alive. The original infallible supplied-binary decision and inventory composition are preserved. The small fallible decision repeats the original guards so the change is additive.

The [source runner](tests/run_binary_lingering_source.py) verifies the pinned v0.9.7 services source and extracts 1099–1103, 287–296 and 1518. The [fixture caller](tests/inventory_binary_lingering_source.hml) wraps the lookup for tracing (only the extracted lookup's declaration name is changed) and binds supplied successful dependency results, retaining the exact decision and lookup body. The [31 cases](tests/fixtures/inventory_binary_lingering_cases.json) cover the inherited common profile-text examples, local/group and nonlocal/process/health outcomes, missing and malformed/default inputs, literal strings, and unsupported numeric, boolean, array and object binary values. Five cases exercise explicit refusal with the trace ending at the lookup; five guard cases contain unsupported values that are never looked up. Source return values/types and full traces are checked, with the Rust refusal trace compared to the source prefix ending at lookup. The source health call coerces numeric and boolean binaries to strings, and raises conversion errors for array/object binaries before entering the supplied health function; the fixture catches and records those errors and partial traces.

The typed boundary still assumes successfully converted i32 ages/PIDs and optional UTF-8 profile text. Serde JSON qualification is limited to the tested corpus. Dynamic nonstring returns remain an unapproved limitation, including when Hemlock would proceed to a liveness or health call. Native process/health acquisition, SQL effects/interleaving, general parser acceptance and production integration remain open. [Isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-binary-lingering-replay.sh) · [Execution result](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-binary-lingering-result.md). Independent maintainer review and execution remain pending.

Next bounded gate after independent review is fixture-only integration of the fallible decision into supplied eligible membership composition, preserving query indices, dependency order and refusal precedence. Defer native acquisition, SQL and production activation.

Independent maintainer replay of the binary-lingering slice subsequently published at `a88195a596a681ef3aa0f00a95b5fed224d17b90` completed rc0 at 2026-12-19T01:12:47Z. Formatting, both strict offline locked Clippy targets, 138 Cargo tests (40 opt-in ignored), 31 actual-source cases (26 decision/trace matches and five explicit Rust refusals), and 28 inherited runner invocations passed. The 190-path input manifest `85b5bebc85bff549c5b9d72dfb6015b77d937c7152cb6d53861a0b2fc83a10fb` verified before/after. [Cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-binary-lingering-cursor.md) · [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-binary-lingering-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-binary-lingering-maintainer.rc). This supersedes the pending status above. Dynamic nonstrings and general parser compatibility remain unapproved limitations.

## Fixture-only binary lingering and membership composition

**2026-12-18 · Gate 3 partial · starting HEAD `a88195a596a681ef3aa0f00a95b5fed224d17b90`.** The [additive helper](src/inventory/binary_compose.rs) applies the existing typed running/stopped non-member query predicate, evaluates the fallible stopped-row binary decision lazily in query order, and supplies the resulting rows to the existing eligible process membership and attributed inventory composition. It retains the original filtered query index for every row, including rows later skipped by the age, PID and lingering guards. A reached unsupported binary returns `BinaryCompositionError::Binary` with that query index and `NonStringBinary`; the decision pass ends immediately and the result carries no partial measurement. Arithmetic errors remain wrapped with their existing indices.

The [source runner](tests/run_binary_compose_source.py) verifies the pinned v0.9.7 services source, its window, stopped-row decision, binary lookup, row query, membership, claim loop, service/member projection, other-app loop, GPU residual and measurement-return fragments. The [caller](tests/inventory_binary_compose_source.hml) renames only the lookup declaration to observe its returned value/type, and instruments original query ordinals and arithmetic-error positions. The SQL query predicate is supplied in the fixture and the DB update is omitted as in the inherited composition oracle. The [11 cases](tests/fixtures/inventory_binary_compose_cases.json) compare five entire successful measurement objects and ordered decision dependency traces, one isolated accumulation overflow with original query index, and five explicit Rust refusals against the source trace prefix through the reached lookup. The numeric and boolean source cases continue through coerced health calls, while array/object cases fail conversion before entering health. Several cases contain deliberately unsupported profiles skipped by query selection, running state, age or PID guards. The later unsupported lookup in numeric/boolean cases demonstrates first-refusal precedence.

All input rows, process tables, successful liveness/health results, timestamps, GPU/app rows and fingerprint/member-query results are supplied. Rust performs all lingering decisions before membership/arithmetic, while the source interleaves them per row. General interleaved failure precedence, SQL/DB effects, dynamic binary types, general parser behavior, native acquisition and production activation remain open. The next bounded gate after independent review is to characterize the effect and failure ordering of decision/membership/arithmetic with supplied dependencies, before considering SQL or native integration.

[Isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-binary-compose-replay.sh) · [Execution result and limitations](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-binary-compose-result.md). Independent maintainer verification remains pending.

Independent maintainer replay of published `bb399b899a247dc76538b46ee7fa40a680265e04` evidence (run against its starting HEAD `a88195a59`) completed rc0 at 2026-12-19T01:52:57Z in `/tmp/witchgrid-binary-compose.wU79ViMs`. Formatting, strict offline locked Clippy (normal and inventory test target), 139 Cargo tests (41 opt-in ignored), 11 actual-source cases (five complete measurement matches, one isolated arithmetic error, five explicit Rust refusals) and all 29 inherited runner invocations passed. The 195-path manifest `8cd5201cfc228e911378c60900fd60972b74e69ccd566b32ca3bf2fe23f0b4f4` was verified before/after, with 190 inherited inputs preserved except two additive declarations and documentation hashes passing. Private HOME/data/declarations, pinned compiler, offline cache and fakes only. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-binary-compose-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-binary-compose-maintainer.rc) · [Cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md). This supersedes the pending status above. General interleaved failure/effect precedence remains open.

## Fixture-only decision, membership and arithmetic failure order

**2026-12-18 · Gate 3 partial · starting HEAD `bb399b899a247dc76538b46ee7fa40a680265e04`.** Characterization only. The [six cases](tests/fixtures/inventory_failure_order_cases.json) reuse the inherited composition's typed dependencies and query filtering. The [source runner](tests/run_failure_order_source.py) uses the inherited checksummed v0.9.7 fragments and caller, adding membership-result and pre-addition observations to the ordered decision-call trace. The [Rust tests](tests/inventory/failure_order.rs) invoke the existing composition helper, assert the source observation independently, and assert the current Rust typed result and decision-call sequence. All query indices refer to the filtered original query, including skipped rows; app indices refer to the supplied original app array.

| Case | Pinned source outcome | Current Rust outcome asserted |
| --- | --- | --- |
| Overflow before later unsupported array lookup | Accumulation overflow at query 2, app 1, GPU 0; no query 3 lookup | `Binary` refusal at query 3 |
| Unsupported array before later overflow | Array-to-string conversion error at query 2, following process liveness; no later arithmetic | `Binary` refusal at query 2 before liveness |
| Overflow with guarded later unsupported array | Accumulation overflow at query 2, app 1, GPU 0 | Same arithmetic indices; no later lookup |
| Successful arithmetic before unsupported array | Query 2 completes, then array conversion error at query 3 | `Binary` refusal at query 3 during decision pass |
| Overflow before later supported lookup | Accumulation overflow at query 2, app 1, GPU 0; no query 3 lookup | Same arithmetic indices, but query 3 decision dependencies already called |
| Successful arithmetic and supported lookup | Complete measurement with query 2's VRAM total 101 and query 3's zero total | Complete measurement matches; decisions still precede arithmetic |

The overflow requires membership expansion: app 0 belongs to PID 83, app 1 to descendant PID 84 (different group), and both claim GPU 0. The source trace observes membership {83,84}, then the two original app indices and i32 addition failure at generated instrumentation line 177. Two filtered-out candidates and two skipped eligible rows precede query 2. The source does not reach query 3 in either overflow case; Rust's up-front decision pass reaches query 3 before membership or accumulation. These are known ordering differences. Array conversion and Rust's typed refusal are also distinct failure categories. The source trace includes membership/addition observations; Rust tests observe only its public dependency calls and typed outcome, without instrumenting or replacing production code.

**Smallest next implementation correction.** At the existing pure supplied-input composition boundary, iterate filtered rows in original query order. For each eligible row, finish the fallible lingering decision, derive its PID set, claim still-unclaimed apps by original app index and perform checked per-service accumulation and total before entering the next row's decision. Carry the shared claimed-app state across rows, reuse existing arithmetic and projection logic, retain query/app indices, propagate the first reached error with no partial measurement and only perform final other-app/GPU assembly after successful rows. Qualify against these six cases and the inherited corpus. Dynamic nonstring semantics, SQL/DB effects, native acquisition and production integration remain open.

[Isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-failure-order-replay.sh) · [Author result and limitations](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-failure-order-result.md). Independent maintainer verification remains pending.

Independent maintainer replay of the characterization published at `3d275e30cbe32488c5fd3ade172aab26b1039c3a` completed rc0 at 2026-12-19T02:33:04Z in `/tmp/witchgrid-failure-order.4FBn5r4S`. Formatting, normal and inventory-target strict offline locked Clippy, and 140 Cargo tests (42 opt-in ignored) passed. All six fresh actual-source cases (two ordering differences, two reached-refusal controls, one guarded overflow and one whole successful measurement) and all 30 inherited runner invocations passed. The 198-path manifest `bf5a1ff972f869342c494c2202551a71c1508431a5aa723b25048868ae90b9c3` verified before/after, preserving 195 inherited paths except the additive test declaration; documentation hashes passed. Private HOME/data/declarations, pinned compiler, offline cache and fakes only; no sandbox failures. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-failure-order-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-failure-order-maintainer.rc) · [Cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md). This supersedes the pending characterization verification above. The observed row-order discrepancy remains the next bounded implementation correction.

## Fixture-only ordered decision, membership and arithmetic composition

**2026-12-18 · Gate 3 partial · starting HEAD `3d275e30cbe32488c5fd3ade172aab26b1039c3a`.** The additive [ordered composition](src/inventory/binary_compose.rs) evaluates the existing typed query predicate and fallible lingering decision, skips ineligible rows, derives membership, claims original app indices using one shared claim vector, and checks accumulation and the per-service total before the next row's decision. The first reached error returns only its original typed error. Original filtered query indices include skipped rows. Other-app collection, GPU residual arithmetic and successful projection follow successful row arithmetic. Existing decisions, claiming, accumulation/total and measured projection are reused through small shared helpers. The original batched path and its characterization remain available for regression testing.

The same six [pinned source cases](tests/fixtures/inventory_failure_order_cases.json) and unchanged source observations qualify the corrected path through [additive assertions](tests/inventory/ordered_compose.rs). The three overflow cases require query 2/app 1/GPU 0 accumulation failure and no query 3 decision callbacks, including later supported and unsupported lookups. The two reached unsupported arrays require typed refusal at the source lookup prefix, before source liveness/conversion; they remain distinct failure categories. The successful case compares the entire measurement. The 11 inherited binary composition cases exercise the corrected path against fresh source observations and the existing assertions, including overlapping membership/shared claims, original indices, five full successful measurements and explicit dynamic-type refusals. Two additional Rust-only controls require a per-service total overflow before a later unsupported lookup, and final GPU residual arithmetic only after successful rows.

**Verification and handoff.** [Isolated replay](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ordered-compose-replay.sh) · [Transcript](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ordered-compose-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ordered-compose-replay.rc) · [Result and limitations](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ordered-compose-result.md). Independent maintainer verification of the correction remains pending. The next bounded gate after review is to identify the next concrete integration blocker at the supplied measurement boundary, including source persistence and fingerprint/member-query effect order, before considering isolated SQL or native integration. Dynamic binary types, general parser behavior, SQL/native acquisition and effects, platform/live qualification and production activation remain open.

Independent maintainer replay of the ordered correction published at `769b37da852d2fc7ef29ad43b62cc77974ff73e6` (starting HEAD `3d275e30`) completed rc0 at 2026-12-19T03:12:48Z in `/tmp/witchgrid-ordered-compose.rBzF57EZ`. Formatting, both strict offline locked Clippy targets, 144 Cargo tests (44 opt-in ignored), six failure-order cases, 11 inherited binary-composition cases and all 31 existing runner invocations passed. The 199-path manifest `4bcf4cfde91e1023edc7a18f257a74ea00a8b2cc90c668e08d5d32ca8f7a270a` verified before/after, and documentation hashes passed. Two Rust-only controls cover service-total overflow precedence and delayed final GPU residual arithmetic. This supersedes the pending verification above. Dynamic nonstring behavior and SQL/native effects remain open. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ordered-compose-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ordered-compose-maintainer.rc).

## Supplied measurement effect-order inventory

**2026-12-18 · Gate 3 partial · starting HEAD `769b37da852d2fc7ef29ad43b62cc77974ff73e6`.** [Inventory and gate](MEASUREMENT_EFFECTS.md). The first missing effect inside an eligible row is the v0.9.7 VRAM JSON/timestamp UPDATE (1232–1233) after accumulation and before projection/total/fingerprinting. The [source runner](tests/run_measurement_effects_source.py) evaluates the exact pinned full measurement loop with fake dependencies. Three cases assert the complete successful measurement/call order, failed-write prefix and a successful fake write followed by i32 total overflow. The smallest implementation gate is a fallible fixture-only write callback before the total, retaining source key order for persistence and original error indices. Lazy fingerprint/member-query effects, SQL/native acquisition, dynamic/parser limitations, platform/live qualification and production/product integration remain open. Independent maintainer review and replay of this characterization are pending.

Independent maintainer replay of the characterization at `3ed852112b0540f550a2247e0305f545991feada` completed rc0 at 2026-12-19T03:47:27Z in `/tmp/witchgrid-effect-inventory.wuVu3wEH` via `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-effect-inventory-replay.sh`. All three actual-source cases passed; the 199-input manifest `4bcf4cfde91e1023edc7a18f257a74ea00a8b2cc90c668e08d5d32ca8f7a270a` verified. There were no Rust changes or Cargo tests for that characterization milestone. This supersedes its pending verification status.

## Fixture-only fallible measurement write callback

Gate 3 partial · starting HEAD `3ed852112b0540f550a2247e0305f545991feada`. The additive `compose_ordered_inventory_with_write` boundary in [binary composition](src/inventory/binary_compose.rs) takes a supplied fallible callback with the original filtered query index, compact first-claim-order GPU JSON, measurement timestamp and row ID. Successful accumulation precedes the callback, including `{}` for an empty map; the checked total follows successful completion. Accumulation and total errors retain their existing query/app/key indices. A write refusal preserves the original query index and callback error and stops subsequent work. Completed fake writes remain observable on later failures. The existing pure ordered entry uses a no-op callback and the batched entry remains available. Fingerprints and member results remain supplied, and lazy per-row fingerprint, server member query and member fingerprint effects are the next gap. SQL selection, actual durability, native acquisition, dynamic/parser compatibility, platform/live qualification and production integration remain open.

The [write callback tests](tests/inventory/write_callback.rs) and [additive source runner](tests/run_write_callback_source.py) compare the three prior source effects and a same-GPU overflow before a write, retaining all inherited assertions. Replay artifacts are in `target/witchgrid-write-callback/` (replay.sh, replay.log, replay.rc, result.md). Independent maintainer verification of this implementation is pending.

Independent maintainer replay of the measurement write callback at `8b54fd4c1f1a51bcc619a5e4d25a907a133c8ff0` completed rc0 at 2026-12-19T04:26:07Z in `/tmp/witchgrid-write-callback.AZGqrz0Q` via `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-write-callback-replay.sh`. Formatting, strict offline locked Clippy (default and inventory), 146 Cargo tests (45 ignored), four actual-source write cases and the original filtered query-index precedence control, and 31 inherited runners passed. The 202-input manifest `4a76e246764aa1aeea0d1a045de222114346d5fa0e461490a335816f97757e4e` verified; 197 of 200 inherited inputs were byte identical, with three reviewed edits and two additions. This supersedes the pending write callback verification above.

## Fixture-only fallible per-row fingerprint callback

Gate 3 partial · starting HEAD `8b54fd4c1f1a51bcc619a5e4d25a907a133c8ff0`. The additive `compose_ordered_inventory_with_fingerprint` boundary in [binary composition](src/inventory/binary_compose.rs) calls a supplied fallible row fingerprint after successful per-GPU accumulation, write callback and checked service total, before the next selected row decision. It receives the original filtered query index, row metadata and stored profile JSON, and returns the fingerprint used for projection. A failure reports that index and the supplied error, stops subsequent work and leaves completed fake writes observable. The original pure and write entry points remain available with their supplied successful fingerprints.

The [six fixture cases](tests/inventory/fingerprint_callback.rs) and [actual-source runner](tests/run_fingerprint_callback_source.py) exercise complete success, first and later fingerprint failures, write failure, total overflow after a write, and accumulation overflow before a write. A filtered-out member and a selected PID-guarded row exercise the original query indices. The source runner extracts unchanged checksum-pinned v0.9.7 `measure_services`, `row_profile_fp`, `parse_or_null`, and other inherited helper bodies, injecting only fake dependencies and sentinel profile fingerprints. The server member query and member fingerprints are asserted separately in the source trace and remain pre-supplied in Rust. General parsed-value/type compatibility, actual fingerprint computation, lazy server member query/member fingerprint effects, SQL selection and persistence/readback, native acquisition and production integration remain open.

Replay artifacts are in `target/witchgrid-fingerprint-callback/` (replay.sh, replay.log, replay.rc, result.md). Independent maintainer verification of this milestone remains pending.

Independent maintainer replay of the fingerprint callback published at `0c7bac4930d80ec1943b81af69dc337fa9eeebbc` (starting HEAD `8b54fd4c1`) completed rc0 at 2026-12-19T05:35:52Z in `/tmp/witchgrid-fingerprint-callback.6m6GZhy3` via `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-callback-replay.sh`. Formatting, strict offline locked Clippy (normal and inventory), 147 Cargo tests (46 ignored), six actual-source fingerprint cases, four write cases and 31 earlier runner invocations passed (33 direct invocations). The 204-input manifest `0ea8295dc2dcf7d60a78e7407249efc8def91325bc112e474a6d98cd87d1c4e2` verified before/after; 199 of 202 inherited inputs were unchanged, with three reviewed edits and two additions. Documentation hashes and append-only prefixes verified. Private HOME/data/declarations/compiler/offline registry/target and fakes were used. The trial merge against main `bf54c6156` was clean; merged runtime untested. This supersedes the pending fingerprint verification above. [Maintainer cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md) · [Replay log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-callback-maintainer-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-callback-maintainer.rc).

## Fixture-only lazy server member effects

Gate 3 partial · starting HEAD `0c7bac4930d80ec1943b81af69dc337fa9eeebbc`. The additive `compose_ordered_inventory_with_members` boundary in [binary composition](src/inventory/binary_compose.rs) invokes a supplied fallible query only for an eligible exact-server row, after accumulation, fake write, total and row fingerprint. The callback receives the original filtered query index and supplied nullable share key. Each returned member is fingerprinted in its supplied result order, retaining the query and member indices on refusal. Successful returned profiles and fingerprints replace the pre-supplied member values. A refusal ends the loop immediately; earlier completed fake writes remain observable. The pure, write and row-fingerprint entry points remain available.

The [nine new fixture cases](tests/inventory/member_effects.rs) exercise full success (including null, JSON null and malformed member profile text), empty results with a null key, nonserver roles, filtered and guarded rows, query and first/later member-fingerprint refusal, and preceding accumulation/write/total/row-fingerprint failures. The [additive source runner](tests/run_member_effects_source.py) uses the inherited pinned extraction of unchanged v0.9.7 functions with fake query and sentinel fingerprint dependencies, comparing entire successful measurements and ordered failure/effect prefixes. The member callback represents the whole `row_profile_fp` operation, including the supplied parse outcome; the source sentinel is reached only for successful nonnull parsed values in this corpus. General parser/dynamic fingerprint equivalence, actual SQL member filtering/order and DB persistence/readback/concurrency, native acquisition and production integration remain open. Fake writes do not establish durability.

Replay artifacts are under `target/witchgrid-member-effects/` (replay.sh, replay.log, replay.rc, result.md). Independent maintainer review and execution remain pending. After review, the smallest next integration stage is isolated SQL row/member selection and write/readback qualification against private fixture databases, with downstream failures and concurrency still separately qualified. Gate 3 remains partial.

Author replay completed rc0 at 2026-12-19T06:15:57Z via `bash rust-agent/target/witchgrid-member-effects/replay.sh` in `/tmp/witchgrid-member-effects.pdNuSFJo`. Formatting, both strict offline locked Clippy targets, 148 Cargo tests (47 ignored), all 33 inherited direct runner invocations and nine new actual-source cases passed (two full successful measurements and seven refusal prefixes). The success corpus retains duplicate member profile values in supplied query order; the later refusal stops before the trailing member. The 206-input pre/post manifest `0a51537c63baa0dcb2eaf2a3a515651cbb95c6510a75dcb95f2b49a7a20cd7fb` matched byte-for-byte, with 202 of the 204 baseline inputs preserved and two reviewed edits plus two additions. All three historical document prefixes, replay-time documentation hashes and tracked non-Rust source inputs verified. Private HOME/data/declarations/compiler/offline registry/target and fakes only. No sandbox denial occurred. [Replay](target/witchgrid-member-effects/replay.log) · [Exit status](target/witchgrid-member-effects/replay.rc) · [Result](target/witchgrid-member-effects/result.md). Independent maintainer review remains pending. The smallest next integration stage is private fixture SQL member selection, share-key binding and result-order qualification with supplied fingerprints; actual persistence/readback and concurrency remain subsequent gates.

Independent maintainer replay of the fixture-only lazy server member effects at
`fbf7f869a161bff3505d44591873bbee10517163` completed rc 0 on
2026-12-19T06:41:04Z (cursor: witchgrid-rust-replacement-cursor.md).
Private HOME/data/declarations/compiler/offline registry/target replay passed
format, both locked offline Clippy checks, 148 tests (47 ignored), and all
34 direct actual-source runner invocations, including nine member-effects cases.
cargo_rc=0, totals_rc=0, validation_failures=0. The 206-path input manifest
SHA-256 `0a51537c63baa0dcb2eaf2a3a515651cbb95c6510a75dcb95f2b49a7a20cd7fb`
matched before/after. Of 204 inherited inputs, 202 were preserved, two reviewed
edits and two additions were checked; all three documentation prefixes and
tracked non-Rust source integrity were verified. The independent review checked
lazy query ordering, filtered indices, nullable key, empty results, null/malformed
profiles, duplicate members, earlier failures and completed fake-write prefixes.
Evidence is in the maintainer replay/summary logs and rc file under the cursor's
reviews directory. This supersedes the historical author-pending status of that
slice. Actual member SQL, fingerprint equivalence and persistence remained open
at that review; Gate 3 remains partial.

## Private-fixture SQL member selection

Gate 3 partial · starting HEAD `fbf7f869a161bff3505d44591873bbee10517163`.
The fixture/helper boundary `select_member_rows` in
[binary composition](src/inventory/binary_compose.rs) uses the existing
`rusqlite 0.37.0` dependency and the exact v0.9.7 SQL in
`agent/services.hml:1244–1252`. It binds a nullable share key, selects exact
running member roles, preserves ascending profile result order and returns
nullable profile JSON unchanged. Source schema declarations in lines 81–156
specify TEXT affinity, nonnull profile/state, nullable key/role/profile JSON
and default BINARY collation. Equal profiles have no specified relative order.

The [fixture cases](tests/fixtures/inventory_member_sql_cases.json),
[Rust checks](tests/inventory/member_sql.rs) and
[actual-source runner](tests/run_member_sql_source.py) exercise selection and
composition with supplied sentinel fingerprints. The test schema models only
the five relevant columns; Rust uses an in-memory connection, and Python
creates a private file which the compiled unchanged measurement loop queries
through actual Hemlock SQLite in read-only mode. The clock, main row query,
process dependencies and measurement writes remain supplied effects. The
Hemlock v2.16.0 SQLite module (commit
`c139c6c186002dbcd40616a5e24e729c6679e30c`, SHA-256
`9754803c414a73df381461d10d65b1eac739fc5a4c4300ce00804de102cdb36f`)
matches the installed module byte-for-byte. A private compiled capability
probe returned SQLite 3.37.2, nullable profile text for a quoted key and no
rows for a NULL binding. The module's `bind_value` binds strings with
`sqlite3_bind_text` and nulls with `sqlite3_bind_null`; `get_column_value`
returns SQL NULL and TEXT via the SQLite column API. The replay pins the
module, compiler, runtime and extracted source.

The corpus covers quoted and nonmatching keys, SQL NULL and empty keys,
case/prefix distinctions, excluded status/role values, malformed, empty,
JSON-null and SQL-null profile text, exact whitespace, binary profile order,
and duplicate names and rows. Equal-profile comparisons first check ascending
ordering and then compare the rows within ties as multisets. The Rust callback
observes its own exact result order. General parser/fingerprint equivalence,
arbitrary SQLite storage classes or embedded-NUL text, SQL main selection,
actual writes/readback and migrations/concurrency remain unqualified. There
is no production DB or HTTP wiring; native acquisition and other replacement
gates remain open. Independent maintainer review is pending.

Replay artifacts: `target/witchgrid-member-sql/` (replay.sh, replay.log,
replay.rc, result.md).

Author replay completed rc 0 at 2026-12-19T07:18:39Z in
`/tmp/witchgrid-member-sql.KWnCbhSI`. Formatting, default and inventory
strict offline locked Clippy, all 149 Cargo tests (48 ignored), all 34 inherited
direct source-runner invocations and eight new actual Hemlock SQL oracle cases
passed (35 direct invocations). Hemlock, Rust and Python report SQLite 3.37.2.
The source file fixture was opened read-only and its database hash matched
before/after. `cargo_rc=0 totals_rc=0 validation_failures=0`; no sandbox denial
was observed. The 209-input pre/post manifest SHA-256
`d585ec8476bd5528feaf1ec0d771793fc498b92486a0948b6da06085333574bf`
matched exactly. The 206-input starting manifest from the independent replay
was verified, with 204 byte-identical files, two additive edits and three
additions. Three historical document prefixes and replay-time hashes,
tracked non-Rust source integrity and Git diff whitespace checks passed.
[Replay](target/witchgrid-member-sql/replay.log) ·
[Exit status](target/witchgrid-member-sql/replay.rc) ·
[Result](target/witchgrid-member-sql/result.md).

Prior independent member-effects evidence is recorded in
`/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-member-effects-maintainer-{summary.log,replay.log,rc}`
(the exit file is `witchgrid-member-effects-maintainer.rc`). The cursor records
the clean trial merge of the earlier committed baseline against fetched main
`bf54c6156`; merged runtime remains untested. This SQL milestone still awaits
independent maintainer review. The smallest subsequent gate after that review
is private-fixture main measurement SQL row selection and returned-row
qualification, keeping writes and fingerprints supplied. Gate 3 remains partial.

### Independent SQL member-selection review

Maintainer review and isolated replay completed rc 0 at 2026-12-19T07:52:53Z,
superseding the author-pending status above and in PARITY/MEASUREMENT_EFFECTS.
Reviewed all eight changed/new files, the exact source query and schema,
Hemlock SQLite binding/column behavior, tie-order comparisons and the replay
diff. No inherited assertion or source pin was removed. The helper remains
unwired to production; fingerprints, main selection and writes are supplied.

Command: `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-member-sql-replay.sh`.
Private HOME/data/declarations/compiler/offline registry/target replay passed
`cargo fmt --check`, both `cargo clippy --offline --locked -- -D warnings`
and `cargo clippy --offline --locked --test inventory -- -D warnings`, and
`cargo test --offline --locked --no-fail-fast` (149 passed, 48 ignored).
All 35 direct source-runner invocations passed, including eight new pinned
Hemlock SQLite cases. The source fixture DB remained byte-identical.
`cargo_rc=0 totals_rc=0 validation_failures=0`. The 209-input pre/post manifest
`d585ec8476bd5528feaf1ec0d771793fc498b92486a0948b6da06085333574bf`
matched; 204 inherited inputs were unchanged, two edits and three additions
reviewed. Historical documentation prefixes and non-Rust source were intact.
Logs and exit status: `reviews/witchgrid-member-sql-maintainer-{summary.log,replay.log}`
and `reviews/witchgrid-member-sql-maintainer.rc` in the maintainer workspace.
The documentation-only addition here follows that immutable-input replay.
Trial merge of starting HEAD into fetched main `bf54c6156` was clean;
merged runtime remains untested. Gate 3 and full replacement remain partial.

## Private-fixture main measurement SQL selection

Gate 3 partial · starting HEAD `1997ffe451ecc0e3cc6b2e57eb08d2acf5c7bffc`.
The additive `inventory::main_sql::select_main_rows` helper uses the v0.9.7
`services.hml:1208–1213` SELECT with an empty binding list and SQLite's own
clock. The private fixture retains the selected schema affinities and
nullability from `services.hml:81–156`; the primary-key TEXT ID can be NULL in
an ordinary SQLite rowid table. The twelve returned fields preserve raw
nullable text and i64 INTEGER values, including nullable elapsed seconds.
No secondary tie ordering is imposed. The actual pinned Hemlock SQLite query
observes independently bracketed clock values, and Rust evaluates its own
query on the same private file with a read-only handle.

The new oracle checks running/stopped selection, exact member exclusion,
other/null roles, descending started_at groups, duplicate rows, malformed
and nullable JSON text, NULL/malformed stopped/start time effects, coalesce,
UTC offset and fractional seconds, stored `now`, future and ancient dates.
Elapsed times are validated against known base epochs and each execution's
actual SQLite clock bracket; the two elapsed values in one row must infer
the same instant when both bases are static. Equal-time groups compare as
multisets. A separate dynamic REAL PID fixture characterizes Hemlock's
dynamic return and the typed Rust refusal. Full dynamic storage classes,
embedded-NUL text, other SQLite time formats/boundaries and conversion to
downstream narrower typed fields remain unqualified. Fingerprint, write,
process, and all later effects remain supplied; no production wiring or
actual persistence, migration, concurrency, native acquisition or product
integration qualification. Independent review pending.

Replay artifacts: `target/witchgrid-main-sql/` (replay.sh, replay.log,
replay.rc, result.md).

Author replay completed rc 0 at 2026-12-19T08:30:33Z using private HOME,
data, declarations, compiler, offline registry and target in
`/tmp/witchgrid-main-sql.li8HBpDD`. `cargo fmt --check`,
`cargo clippy --offline --locked -- -D warnings`,
`cargo clippy --offline --locked --test inventory -- -D warnings` and
`cargo test --offline --locked --no-fail-fast` passed (150 passed, 49 ignored).
All 35 inherited direct source-runner invocations and 127 inherited grep
assertions were retained verbatim. All 36 direct source invocations passed,
including the main SQL oracle (16 selected rows, six exclusions, empty
result and one deliberate REAL-PID refusal). The source, Rust and fixture
creator reported SQLite 3.37.2. The three file databases were byte-identical
before and after both read-only queries. The qualified `started_at` column
is NOT NULL, and invalid start text can yield NULL elapsed values.

A separate focused replay delayed the Rust test executable by two seconds
without changing either query. The actual source clock bracket was
`1797669014..=1797669014` and Rust's was `1797669016..=1797669016`. The
qualified row comparison and file hashes still passed, demonstrating that
separately executed queries need not share a second. See
`target/witchgrid-main-sql/main-sql-cross-second.log`.

Starting 209-input manifest SHA-256
`d585ec8476bd5528feaf1ec0d771793fc498b92486a0948b6da06085333574bf`
matched the Oxana reference. 207 inputs are byte-identical, two module
registrations are exact additions and four files are new. The replay-time
213-input pre/post manifest SHA-256
`ff88b3be9e737e776dfd6f5f9bb440699c6f3b97bb4fbcc31150d44e5f17c35f`
matched. Historical document prefixes, replay-time document hashes, non-Rust
tracked source integrity and Git whitespace checks passed.
`cargo_rc=0 totals_rc=0 validation_failures=0`. No sandbox denial was observed.
[Replay](target/witchgrid-main-sql/replay.log) ·
[Exit status](target/witchgrid-main-sql/replay.rc) ·
[Result](target/witchgrid-main-sql/result.md).

Independent maintainer review and replay of this milestone are the immediate
next gate. After that, private-fixture VRAM write/readback qualification is
the next bounded technical gap (including persistence before later failure).
Gate 3 remains partial.

### Independent main SQL review — 2026-12-19

Supersedes the pending-review status above and in PARITY.md/MEASUREMENT_EFFECTS.md.
Reviewed all nine changed/new files, the pinned SELECT and selected schema,
Hemlock SQLite column conversion, per-execution clock brackets, tie multisets,
and inherited replay checks. No implementation correction was required.
Independent `bash reviews/witchgrid-main-sql-replay.sh` (maintainer workspace)
completed at 09:05:45 UTC with rc 0: `cargo fmt --check`, both strict offline
locked Clippy commands (default and `--test inventory`), and full
`cargo test --offline --locked --no-fail-fast` passed: 150 passed, 49 ignored.
All 36 actual-source invocations passed, including main SQL selection;
all 35 inherited invocations and 127 grep assertions were retained.
The 213-input pre/post manifest matched; historical document prefixes,
non-Rust source integrity and all three private read-only DB hashes passed.
`cargo_rc=0 totals_rc=0 validation_failures=0`. Full evidence is preserved in
`reviews/witchgrid-main-sql-maintainer-artifacts/`, with wrapper log/rc at
`reviews/witchgrid-main-sql-maintainer.{log,rc}`. The author's separate delayed
cross-second run was inspected, not independently repeated; this replay
independently validates each query against its own clock bracket.
Trial merge of starting HEAD into fetched main `bf54c6156` was clean;
merged runtime was not tested. This remains fixture-only SQL qualification,
not production integration or full dynamic-type equivalence. Next bounded
slice: private-fixture VRAM write/readback, including persistence before a
later failure. Gate 3 and full replacement remain incomplete.


## Private-fixture VRAM storage

Gate 3 partial · starting HEAD `4c0b979321620d86b02cb5272cd8a69cf18f239b`.
The additive `inventory::vram_storage` helper executes the unchanged
`services.hml:1232–1233` UPDATE, binding compact encounter-order JSON, SQLite
datetime text and service ID in that order. The existing ordered composition
callback is preserved. The source oracle executes the pinned complete
`measure_services` with actual Hemlock SQLite imports and supplied process,
GPU and fingerprint effects. Reopened private files exercise the exact
`services.hml:1330–1332` persisted VRAM expressions, including a per-row
checked-total failure, using separate oracle and Rust databases. The gate
covers successful multiple writes (including `{}`), excluded and skipped
rows, earlier/current writes before a later total overflow, a trigger-aborted
UPDATE, and accumulation overflow before an attempted write.

The typed boundary is non-null unique NUL-free TEXT IDs, signed i32 app
inputs, distinct start times, SQL TEXT/NULL VRAM columns, SQL NULL or JSON
null and unique canonical nonnegative decimal i32 GPU keys with i32 values.
Readback preserves JSON encounter order for checked totals. Other dynamic
SQLite classes, malformed or arbitrary JSON, duplicate keys, embedded NUL,
coercions, full `list_services` selection/projection/failure propagation,
transaction modes, concurrency, crash/power-loss durability and migrations
remain unqualified. Only ordinary autocommit file close/reopen is tested.
No production wiring or native acquisition is added. Independent review
pending. Replay evidence under `target/witchgrid-vram-storage/`.

Author replay completed 2026-12-19T09:43:51Z with rc 0 in private scratch
`/tmp/witchgrid-vram-storage.SFp6NUB1`. Formatting, both strict offline
locked Clippy commands, full Cargo regression (151 passed, 50 ignored)
and all 37 pinned source invocations passed, retaining the 36 inherited
invocations and 130 inherited grep assertions. SQLite 3.37.2 reported by
all three implementations. The four storage cases matched after reopening
separate files: three successful updates, including `{}`; earlier and
current updates persisted on total overflow (readback also overflowed);
only the earlier update persisted on SQL trigger ABORT and accumulation
overflow. All excluded/skipped rows and non-VRAM columns matched their
initial snapshots. Starting manifest (213 inputs) matched the independent
reference `ff88b3be9e737e776dfd6f5f9bb440699c6f3b97bb4fbcc31150d44e5f17c35f`.
Replay pre/post 217-input manifest matched
`d220de1cf33b65ff04f9f3d6d7381c09e870f86fb0f6095a99651ae52030ac0b`.
Historical document prefixes, replay-time document hashes, tracked non-Rust
source integrity and Git whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. No sandbox denial observed. [Replay](target/witchgrid-vram-storage/replay.log) ·
[Exit status](target/witchgrid-vram-storage/replay.rc) ·
[Result](target/witchgrid-vram-storage/result.md).
Independent maintainer review and replay of this storage qualification are
the immediate next gate. Gate 3 remains partial.

### Independent VRAM storage verification

Maintainer review completed 2026-12-19: reviewed all nine changed/new files
and the replay script against its predecessor; no source/assertion weakening.
`bash reviews/witchgrid-vram-storage-replay.sh` completed at
2026-12-19T10:18:15Z with rc 0, scratch
`/tmp/witchgrid-vram-storage.c3CujDzg`. Passed `cargo fmt --check`,
`cargo clippy --offline --locked -- -D warnings`,
`cargo clippy --offline --locked --test inventory -- -D warnings`, and
`cargo test --offline --locked --no-fail-fast` (151 passed, 50 ignored).
All 37 direct pinned-source invocations and 133 grep assertions passed,
including the four separate-file storage cases and unchanged non-VRAM
snapshots. Cargo-ignored source tests were exercised explicitly by runners;
this is not a claim that all ignored tests ran. No packaged HTTP suite was
rerun for this fixture-only increment. Pre/post 217-input manifests matched
`d220de1cf33b65ff04f9f3d6d7381c09e870f86fb0f6095a99651ae52030ac0b`;
213 starting inputs verified, 211 unchanged and two additive registrations.
Historical document prefixes, replay-time document hashes and non-Rust
source integrity checks passed. This paragraph was appended after replay.

Durable independent evidence: maintainer workspace
`reviews/witchgrid-vram-storage-maintainer-artifacts/`, plus
`reviews/witchgrid-vram-storage-maintainer.{log,rc,pid}`. An initial shell
launch was killed by its tool timeout before validation completed; its log
is retained as `witchgrid-vram-storage-maintainer-interrupted.log`, not
counted as a pass. The fresh detached replay above completed successfully.
Author artifacts remain separately preserved. Both writers are finished.
Fetched main remains `bf54c6156`; starting committed HEAD trial-merged
cleanly, but merged-tree runtime tests remain pending. No live state touched.
Next bounded gate: private-fixture listing selection and persisted VRAM
projection integration against actual `list_services`, without HTTP/native
wiring or expanding unsupported dynamic JSON behavior. Gate 3 and full
replacement remain incomplete; no replacement PR, merge or deployment.

## Private-fixture listing storage

Gate 3 partial · starting HEAD `26d5ad25f955466f58233c2e9bd60a035b628712`.
The additive `inventory::listing_storage` helper selects the eighteen fields
from the pinned v0.9.7 `services.hml:1274–1349` listing using actual SQLite.
The supplied effects run in source order: agent PID after selection,
stopped-row lingering decision before projection, process liveness only for
non-stopping rows, row fingerprint before the qualified persisted VRAM
projection, and supplied null shared_view after the completed entry. The
listing returns an error on a checked-total overflow without returning a
partial list. The new oracle runs the complete unchanged pinned listing
with actual SQLite and supplied effects against separate private reopened
files. The typed boundary is documented in the helper: unique non-null
NUL-free text IDs, ordinary NUL-free TEXT/NULL columns, i32 PID/port/version,
distinct starts and nullable INTEGER elapsed seconds, SQL NULL/empty text/
JSON null/nonnegative i32 GPU arrays, simple profile objects with
absent/null/string binary, and the inherited typed VRAM map boundary.
Arbitrary dynamic SQLite storage/JSON, general parser acceptance, tied starts,
non-null shared views, fingerprint computation, native liveness/lingering,
HTTP and production integration remain unqualified. Independent review
pending. Replay artifacts under `target/witchgrid-listing-storage/`.

Author replay completed 2026-12-19T10:58:34Z with rc 0 in private scratch
`/tmp/witchgrid-listing-storage.19MkCdvN`. Formatting, both strict offline
locked Clippy commands, full Cargo regression (152 passed, 51 ignored),
all 38 pinned actual-source invocations and 136 grep assertions passed,
retaining all 37 inherited invocations and 133 inherited assertions.
The three listing cases matched on separate reopened files (SQLite 3.37.2):
five successful projections in order (one stopped row skipped, three
excluded states), later-row checked-total overflow before cancellation
with no returned list or subsequent effects, and empty selection.
SQL NULL, JSON null, empty and nonempty maps, stopping state/stopped_at,
and supplied effect order matched. Listing read-only file hashes and
all non-VRAM/skipped/excluded snapshots passed. Starting 217-input
manifest matched the independent reference
`d220de1cf33b65ff04f9f3d6d7381c09e870f86fb0f6095a99651ae52030ac0b`.
Replay 221-input pre/post manifests matched
`dd532fb014b0544e644c7f1749fef2c68db6fd38a9994820f66937f628f9ccb7`.
Historical doc prefixes, replay-time doc hashes, non-Rust tracked source
integrity and Git whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. No sandbox denial observed. Initial replay rc 1
had only a module-registration rustfmt ordering failure; preserved in
`target/witchgrid-listing-storage/attempt1/`, then corrected and rerun.
[Replay](target/witchgrid-listing-storage/replay.log) ·
[Exit status](target/witchgrid-listing-storage/replay.rc) ·
[Result](target/witchgrid-listing-storage/result.md).
Independent maintainer review and replay of this listing integration are
the immediate next gate. Gate 3 remains partial.

### Independent listing-storage review — 2026-12-19

Reviewed all four new files, additive module registrations and documentation,
and compared the replay with the prior storage replay. No inherited source or
test assertion was weakened. Independent `bash
/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-listing-storage-replay.sh`
completed at 11:25:21 UTC, exit 0: `cargo fmt --check`,
`cargo clippy --offline --locked -- -D warnings`,
`cargo clippy --offline --locked --test inventory -- -D warnings`, and
`cargo test --offline --locked --no-fail-fast` (152 passed, 51 ignored), plus
all 38 pinned source invocations and 136 replay assertions. The ignored
listing differential test ran explicitly against unchanged v0.9.7 source.
The 221-input pre/post manifests match
`dd532fb014b0544e644c7f1749fef2c68db6fd38a9994820f66937f628f9ccb7`.
Author and independent artifacts are separately preserved under the maintainer
workspace `reviews/witchgrid-listing-storage-{author,maintainer}-artifacts/`;
independent log/rc are `reviews/witchgrid-listing-storage-maintainer.{log,rc}`.
Current-main comparison against `bf54c6156` was merge-clean; merged-tree tests
were not run. No native/HTTP, hardware, live state or full-product claim.

Next bounded gate: qualify supplied non-null shared-view projection and
member alive override at the actual listing caller, preserving null behavior,
stopped-row behavior, failure ordering and all existing regressions. Actual
shared-view SQL/adapter discovery remains a later gate. Gate 3 and replacement
remain incomplete; no replacement PR, merge or deployment.

## Private-fixture supplied listing shared views

Gate 3 partial. Starting HEAD `38f6e2f2aeaceaa5cc11eaee98386713188b0e2c`.
Extend the existing listing helper with supplied typed null/server/member views.
The pinned actual `services.hml:1274–1349` caller projects the full supplied
view, overriding member alive with agent PID equality and a true supplied
server_alive, even if the supplied lingering decision marked a row stopping.
Skipped stopped rows have no projection or later effects. Server views retain
ordinary liveness, and null views omit the shared field. The supplied callback
runs after fingerprint and successful VRAM total projection. Actual
shared_view SQL/discovery, fingerprint computation and native/HTTP integration
remain outside this fixture-only slice. Independent review pending.
Replay evidence under `target/witchgrid-listing-shared/`.

Author replay finished 2026-12-19T12:02:45Z, rc 0, from private scratch
`/tmp/witchgrid-listing-shared.5rr8wI5h`. `cargo fmt --check`, both strict
locked offline Clippy commands, and `cargo test --offline --locked
--no-fail-fast` (153 passed, 52 ignored) passed. All 39 actual-source
invocations and 139 replay assertions passed, including the inherited 38/136.
The new explicitly executed ignored test matches 13 ordered projections in
both agent-process-alive cases and a later VRAM-total overflow without a
returned list, without its shared callback or any trailing row effects.
Full callback traces, view values, null omission, stopped/failed handling,
and separate reopened read-only SQLite file hashes and row snapshots match.
The 221-input starting manifest matched
`dd532fb014b0544e644c7f1749fef2c68db6fd38a9994820f66937f628f9ccb7`;
225-input replay pre/post manifests matched
`da1a7e9db08300c42ca9378059e62783ed35064c3c8e288deba4909e0c7f89db`.
Historical document prefixes, replay-time document hashes, tracked non-Rust
integrity and Git whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. No sandbox denial observed. The initial replay
precheck failed on historical input enumeration and was corrected; log/rc
preserved under `target/witchgrid-listing-shared/attempt1/`.
[Replay](target/witchgrid-listing-shared/replay.log) ·
[Exit status](target/witchgrid-listing-shared/replay.rc) ·
[Result](target/witchgrid-listing-shared/result.md).
Independent review and replay pending. Gate 3 remains partial. The next
integration gate is private-fixture actual shared_view SQL/discovery using
supplied adapter and liveness effects.

### Independent supplied-shared listing review — 2026-12-19

Reviewed all nine changed/new files and the replay delta. No inherited source
runner or grep assertion was removed (38/136 retained; now 39/139).
Historical 217-input comparison now uses pinned commit trees, followed by a
separate current 221-input baseline check; this does not waive current-file
integrity. The unchanged pinned list_services caller supports the member
alive override even for lingering stopped rows; that source behavior is
preserved, not endorsed as a new routing policy. Typed supplied views are a
restricted fixture boundary, not actual shared_view discovery parity.

Independent `bash reviews/witchgrid-listing-shared-replay.sh` (persona workspace)
finished 2026-12-19T12:37:04Z, rc 0. Private scratch
`/tmp/witchgrid-listing-shared.PwFA5MpZ`; separate maintainer artifacts in
`reviews/witchgrid-listing-shared-maintainer-artifacts/`. Ran
`cargo fmt --check`, `cargo clippy --offline --locked -- -D warnings`,
`cargo clippy --offline --locked --test inventory -- -D warnings`, and
`cargo test --offline --locked --no-fail-fast`: 153 passed, 52 ignored.
All 39 actual-source runners and 139 assertions passed, including explicit
execution of the new ignored differential test. No failed checks;
`cargo_rc=0 totals_rc=0 validation_failures=0`. The 225-input manifest hash
is `da1a7e9db08300c42ca9378059e62783ed35064c3c8e288deba4909e0c7f89db`.
Fresh git_pr_state: clean trial merge against main bf54c6156; merged-tree
execution remains unqualified. No live state, deployment or replacement PR.
Next bounded gate: private-fixture actual shared_view SQL selection with
supplied adapter/liveness effects. Gate 3 and full replacement remain partial.

## Private-fixture shared member discovery

Gate 3 partial · starting HEAD `2b2aa98b51a1c72e43f71ee357ce95daed342f9b`.
The additive [member helper](src/inventory/shared_member.rs) implements the
null guard and v0.9.7 `shared_view` member branch (2118, 2154–2169), using its
exact nullable-key SQL selection of the newest eligible running/failed
server. Supplied typed parse, adapter-path, alias and liveness effects follow
source order. Adapter acquisition/path failure is swallowed with earlier
paths retained, liveness runs only for a selected running server, and alias
and liveness refusals escape through the new helper's error type. The existing
listing callback contract is intact. Exact server role is outside the helper.
The [oracle](tests/run_shared_member_source.py) extracts the entire unchanged
2117–2170 function and executes the null/member branches with actual read-only
Hemlock SQLite. Fourteen fixtures cover nullable/quoted/mismatched keys,
newest failed versus older running, excluded states/roles, ordered and partial
adapter paths, alias/liveness/SQL refusals and both liveness outcomes. Distinct
TEXT starts, typed nullable profile metadata and supplied effects bound this
qualification. Tied timestamps, dynamic fields and native discovery remain
unqualified. [Replay](target/witchgrid-shared-member-discovery/replay.log) ·
[Exit status](target/witchgrid-shared-member-discovery/replay.rc) ·
[Result](target/witchgrid-shared-member-discovery/result.md). Independent
review and replay pending. The next bounded stage after review is separate
private-fixture server-role aggregation.

Author replay completed 2026-12-19T13:15:07Z, rc 0, private scratch
`/tmp/witchgrid-shared-member-discovery.EjWk9MMX`. Formatting, both strict
locked offline Clippy targets and Cargo tests passed (154 passed, 53 ignored).
All 40 actual-source invocations and 142 assertions passed, including all
39 inherited invocations/139 assertions and explicit execution of the new
14-case oracle. Exact SQL and bound arguments, callback traces, views and
refusal prefixes matched; separate reopened read-only SQLite hashes and row/
schema snapshots matched. The verified 225-input starting manifest is
`da1a7e9db08300c42ca9378059e62783ed35064c3c8e288deba4909e0c7f89db`.
The 230-input replay pre/post manifests match
`eeceb400344d94749ea5b635453c758510cca1b0509f6d9eb0ddedb27bb41367`.
Historical document prefixes, replay-time document hashes and tracked non-Rust
integrity passed. This evidence is appended after the replay-time document
snapshot. `cargo_rc=0 totals_rc=0 validation_failures=0`. Independent review
pending. Gate 3 remains partial.

## Independent shared-member maintainer replay (2026-12-19)

Reviewed all ten changed/new files and replay delta. Independently ran
`bash reviews/witchgrid-shared-member-discovery-replay.sh` from the maintainer
workspace: rc0 at 13:50:30 UTC, scratch
`/tmp/witchgrid-shared-member-discovery.G0q8bzAU`. `cargo fmt --check`,
`cargo clippy --offline --locked -- -D warnings`, strict inventory-test Clippy,
and `cargo test --offline --locked --no-fail-fast` passed: 154 passed,
53 opt-in ignored. All 40 pinned actual-source invocations/142 assertions
passed, including explicit execution of the 14-case shared-member oracle.
Inputs pre/post SHA256:
`eeceb400344d94749ea5b635453c758510cca1b0509f6d9eb0ddedb27bb41367`
(230 files); inherited 225 inputs preserved except additive registrations.
Document prefixes/hashes and tracked non-Rust integrity verified.
`cargo_rc=0 totals_rc=0 validation_failures=0`. The first launch was killed
by a tool timeout before tests; no pass claimed, aborted log retained.
Author and independent artifacts are retained separately in maintainer reviews.
Fresh git_pr_state: committed baseline merges cleanly into origin/main
bf54c6156; merged-tree execution remains unqualified. No live changes.
Gate3 remains partial: typed fixture member/null helper only, no native
integration or server aggregation. Next bounded gate: private-fixture
shared_view server-role aggregation with supplied effects.

## Private-fixture shared server aggregation

Gate 3 partial · starting HEAD `96cf57cb8146775693371187cdab88fd7c433a46`.
The additive [server helper](src/inventory/shared_server.rs) implements
v0.9.7 `shared_view` server-role aggregation (2119–2152). It executes the
two exact member SELECTs with nullable key binding, preserving distinct
start-ordered member names and the second query's SQLite result order for
supplied member effects. Both queries materialize before the member parse
loop. Slot failure or checked i32 addition overflow skips the context
effect and preserves the earlier total; context refusal retains the new
slot total. Later members continue, and context is the maximum starting
at zero. Supplied parse refusal and SQL errors escape. Typed absent/null
metadata and adapters use source defaults. Synthetic negative and extreme
integer returns and null parse outcomes exercise aggregation of supplied
effects; native parse/slot/context implementations remain unqualified.
Qualification covers the private read-only SQLite schema, TEXT/NULL keys
and profile data, non-null TEXT member names, i32 ports/metadata/effects
and distinct TEXT starts. Equal starts, arbitrary dynamic values, alternate
unordered SQLite query plans, concurrent mutation, native discovery and
listing/HTTP integration remain outside the measured boundary.

Author replay completed 2026-12-19T14:30:25Z, rc 0, private scratch
`/tmp/witchgrid-shared-server.PmO9m6M5`. Formatting, both strict locked
offline Clippy targets and Cargo tests passed (155 passed, 54 ignored).
All 41 pinned actual-source invocations and 145 assertions passed; all 40
inherited invocations/142 assertions and source pins retained. The full
unchanged `shared_view` 2117–2170 oracle matched 12 cases, including exact
query/binding/effect traces, null/empty/quoted/mismatched keys, excluded
roles/states, ordered projections, partial accumulation, overflow and
underflow continuation, both SQL failure stages and supplied parse refusal.
Separate reopened read-only SQLite hashes and schema/row snapshots matched.
The 230-input starting manifest matched
`eeceb400344d94749ea5b635453c758510cca1b0509f6d9eb0ddedb27bb41367`;
235-input replay pre/post manifests matched
`3ad7e21c500aa59f3491eba235d477424e218bbaf476f777d66763fcc62dafd4`.
Historical document prefixes, replay-time doc hashes, tracked non-Rust
integrity and Git whitespace checks passed.
`cargo_rc=0 totals_rc=0 validation_failures=0`. The first replay rc 1
was isolated to the supplied Hemlock effect wrapper and its dependent
assertions; saved under `target/witchgrid-shared-server/attempt1/`. The
corrected wrapper uses optional field access, i32 returns and trace value
snapshots to avoid repeated object references. No sandbox denial observed.
[Replay](target/witchgrid-shared-server/replay.log) ·
[Exit status](target/witchgrid-shared-server/replay.rc) ·
[Result](target/witchgrid-shared-server/result.md).
Independent maintainer diff review and replay are pending. Gate 3 remains
partial; this is the immediate next bounded gate.

## Independent shared-server publication (2026-12-19)

Per the replacement cursor, independently reviewed/published HEAD
`145778530d36becf31cd13613ff5ac3ac9285edf`. Maintainer replay rc 0,
2026-12-19T14:55:31Z, confirmed formatting, strict default/inventory locked
offline Clippy and full locked offline Cargo tests (155 passed, 54 ignored),
41 actual-source invocations/145 assertions and all 12 shared-server cases.
Separate read-only SQLite hashes and row/schema snapshots stayed unchanged.
The 235-input pre/post manifests matched
`3ad7e21c500aa59f3491eba235d477424e218bbaf476f777d66763fcc62dafd4`.
Historical document prefixes/hashes and tracked non-Rust integrity passed.
Evidence: `reviews/witchgrid-shared-server-maintainer-review.md` and
`reviews/witchgrid-shared-server-maintainer-artifacts/` (replay.log, replay.rc,
inputs.sha256, inputs-after.sha256, shared-server.log). Cursor records a
clean trial merge with fetched origin/main `bf54c6156`; merged runtime
remains unverified. Gate 3 partial; native integration remains unqualified.

## Private-fixture member capacity interpretation

Starting HEAD `145778530d36becf31cd13613ff5ac3ac9285edf`. Pure helpers
in [member_capacity.rs](src/inventory/member_capacity.rs) accept a typed
nullable intent object with optional signed i32 context and parallel_slots.
Missing/null profile or intent and missing/null individual fields collapse
at this typed boundary. Context access and identity i32 conversion precede
slot validation, then checked addition and subtraction/division. The pinned
source probe confirmed intermediate i32 addition overflow (even MAX + 1)
and truncation toward zero for negative context; no positivity requirement
for context. Unsupported dynamic types/coercions and acquisition/SQL/HTTP/
spawn integration remain unqualified. Independent review pending; Gate 3
partial.

Author replay finished 2026-12-19T15:32:37Z, rc 0, private scratch
`/tmp/witchgrid-member-capacity.oQpds1z4`. `cargo fmt --check`, both strict
locked offline Clippy targets and full locked offline Cargo tests passed
(156 passed, 55 ignored). All 42 actual-source invocations/148 assertions
passed, including the unchanged 41 inherited invocations/145 assertions and
the 34-case member capacity differential oracle for both helper results and
errors. Full source SHA256
`8eb27bbc4425a73d45fd49ea4bf092baea3e80acce5bbffd20cab54c0ef48921`;
unchanged 195–211 fragment SHA256
`038e4f91c32d9ce98352adf68f1b4d5a31b347847288a4efca73a819c86da13b`.
The exact generated-source overflow location and operation text were
verified before normalizing the location for Rust's typed error. Valid
positive slots guarantee subtraction/division cannot overflow after a
successful checked addition. The starting 235-input manifest verified;
239-input replay pre/post manifests matched
`aa1e27bbf301baf03495c4777c90c10826c0082f3120e1b6012f469dd323d14d`.
Historical document prefixes, replay-time document hashes, tracked non-Rust
integrity and whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. This evidence is appended after the replay-time
snapshot. [Replay script](target/witchgrid-member-capacity/replay.sh) ·
[Replay log](target/witchgrid-member-capacity/replay.log) ·
[Exit status](target/witchgrid-member-capacity/replay.rc) ·
[Result](target/witchgrid-member-capacity/result.md).
Independent maintainer diff review and private replay are the immediate next
stage. Gate 3 remains partial; general coercion, native effect integration,
product/platform qualification and merged runtime remain open.

## Independent member capacity publication (2026-12-19)

Per the replacement cursor, HEAD `9244bd2d764bdb973184226007872972121382be`
was published and independently replayed (rc 0): formatting, strict locked
offline default/inventory Clippy, full Cargo tests and 42 actual-source
invocations/148 assertions passed. The 239-input pre/post manifest matched
`aa1e27bbf301baf03495c4777c90c10826c0082f3120e1b6012f469dd323d14d`.
Evidence: `reviews/witchgrid-member-capacity-maintainer-replay.sh` and
`reviews/witchgrid-member-capacity-maintainer-artifacts/`. Cursor records
a clean trial merge with fetched main `bf54c6156`; merged runtime remains
unverified.

## Private-fixture shared server capacity composition

Starting HEAD `9244bd2d764bdb973184226007872972121382be`. The additive
typed-intent entry point shares the existing ordered SQL/aggregation core
and calls the qualified pure capacity helpers. Profile access remains a
lazy supplied parse effect; the prior supplied capacity interface is intact.
The accumulated slot assignment is checked and precedes context evaluation;
context refusal retains assigned slots. Independent review pending.

Author replay finished 2026-12-19T16:13:46Z, rc 0, private scratch
`/tmp/witchgrid-capacity-compose.uOu5gFPZ`. Formatting, strict locked
offline default/inventory Clippy and full locked offline Cargo tests passed
(157 passed, 56 ignored). All 43 actual-source invocations/151 assertions
passed, retaining 42/148 inherited. The 14 combined cases matched source
views, parse traces, SQL order/bindings and refusal prefixes, including
missing/null intent, invalid slots, signed context, retained slots after
context refusal, checked total overflow before context and later continuation.
Separate reopened read-only SQLite hashes and row/schema snapshots matched.
The 239-input starting manifest verified; 243-input pre/post manifests
matched `51ca802b6f2746acb6e6e4ffe21aa4461d15ad1820eb2828a0ad78162766b65c`.
Historical document prefixes, replay-time document hashes, tracked non-Rust
integrity and whitespace checks passed.
`cargo_rc=0 totals_rc=0 validation_failures=0`.
[Replay](target/witchgrid-capacity-compose/replay.sh) ·
[Log](target/witchgrid-capacity-compose/replay.log) ·
[Exit status](target/witchgrid-capacity-compose/replay.rc) ·
[Result](target/witchgrid-capacity-compose/result.md).
Author evidence appended after the replay-time document snapshot; independent
review and private replay are the immediate next stage. Gate 3 remains partial.

## Independent shared server capacity publication (2026-12-19)

Per the replacement cursor, HEAD `d0c550beb9e3f0b74fce2f35d09b3c117aea3ec4`
was published and independently replayed rc 0 (157 passed, 56 ignored;
43 actual-source invocations/151 assertions). Formatting, strict locked
offline default/inventory Clippy, storage immutability and integrity passed.
The 243-input pre/post manifests matched
`51ca802b6f2746acb6e6e4ffe21aa4461d15ad1820eb2828a0ad78162766b65c`.
Evidence: `reviews/witchgrid-capacity-compose-maintainer-replay.sh` and
`reviews/witchgrid-capacity-compose-maintainer-artifacts/`. The cursor
records a clean trial merge with fetched main; merged runtime is unverified.

## Private-fixture typed server listing composition

Starting HEAD `d0c550beb9e3f0b74fce2f35d09b3c117aea3ec4`. Shared listing
projection now has an additive typed-server entry point retaining supplied
member/null callbacks, the original listing entry point and its error type.
Server parse and aggregation errors retain row identity. The combined
oracle exercises unchanged pinned list_services, shared_view and member
capacity bodies. Author validation and independent review pending.

Final author replay rc 0. Six pinned source cases matched complete listing
output, supplied member effects, initial/member/later server parse refusal,
VRAM overflow precedence and empty selection. Reopened read-only DB hashes
and row/schema snapshots matched. All 44 invocations/154 assertions
(43/151 inherited), 158 Cargo tests/57 ignored, formatting and strict
locked offline default/inventory Clippy passed. The 243-input starting
manifest verified; final 246-input pre/post manifests matched
`e87cbbfe8f19a4dc6a6bcf92a8ce7a04237f537138407ede94418b067d365c85`.
Historical prefixes, replay-time doc hashes, non-Rust integrity and
whitespace checks passed. `cargo_rc=0 totals_rc=0 validation_failures=0`.
[Replay](target/witchgrid-list-compose/replay.sh) ·
[Log](target/witchgrid-list-compose/replay.log) ·
[Exit status](target/witchgrid-list-compose/replay.rc) ·
[Result](target/witchgrid-list-compose/result.md).
Author evidence appended after the replay-time snapshot; independent
maintainer diff review and private replay are the immediate next stage.
Gate 3 remains partial.

## Independent typed server listing publication (2026-12-19)

Per the replacement cursor, HEAD `f587bb2037ce56e513d3a42e8ebc59bc3c442f86`
was independently replayed rc 0 and published. Formatting, strict locked
offline default/inventory Clippy, full Cargo tests (158 passed, 57 ignored)
and all 44 actual-source invocations/154 assertions passed. Storage and
integrity checks passed. The 246-input pre/post manifests matched
`e87cbbfe8f19a4dc6a6bcf92a8ce7a04237f537138407ede94418b067d365c85`.
Evidence: `reviews/witchgrid-list-compose-maintainer-replay.sh` and
`reviews/witchgrid-list-compose-maintainer-artifacts/`. Cursor records
a clean trial merge with fetched main; merged runtime remains unverified.

## Private-fixture typed server and member listing composition

Starting HEAD `f587bb2037ce56e513d3a42e8ebc59bc3c442f86`.
The additive `list_services_with_discovery` entry point reuses the typed
server and member implementations at the existing lazy shared projection.
Both prior listing interfaces remain available. The new error type retains
row identity and independent supplied server parse and member effect error
types. Null roles and skipped/invalid rows avoid discovery; caught adapter
refusals and member liveness/alias ordering follow the qualified helpers.
Author validation and independent review pending. Gate 3 partial.

Author replay finished 2026-12-19T17:40:51Z, rc 0, private scratch
`/tmp/witchgrid-list-member.dE15QBuZ`. Formatting, strict locked offline
default/inventory Clippy and full locked offline Cargo tests passed
(159 passed, 58 ignored). All 45 actual-source invocations/157 assertions
passed, retaining all 44/154 inherited. Eight combined cases matched
complete listings, supplied effects and error prefixes, including partial
adapter iteration and acquisition refusal, failed/latest and missing
servers, nullable metadata, alias/liveness refusal, member VRAM overflow
precedence, server parse refusal and empty selection. Separate reopened
read-only SQLite bytes and row/schema snapshots matched. The starting
246-input manifest verified
`e87cbbfe8f19a4dc6a6bcf92a8ce7a04237f537138407ede94418b067d365c85`;
249-input replay pre/post manifests matched
`5ee931c2a9f69841ecfdbcdf628563f76cd02e4848534cf900366a45d64fb555`.
Historical document prefixes, replay-time document hashes, tracked non-Rust
integrity and whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. Initial replay rc 1 was a registration name typo in
the newly added manifest verifier, corrected before the complete replay;
evidence retained under `target/witchgrid-list-member/attempt1/`.
No sandbox denial observed.
[Replay](target/witchgrid-list-member/replay.sh) ·
[Log](target/witchgrid-list-member/replay.log) ·
[Exit status](target/witchgrid-list-member/replay.rc) ·
[Result](target/witchgrid-list-member/result.md).
Author evidence appended after replay-time snapshot. Independent maintainer
diff review and private replay are the immediate next stage. Gate 3 partial.

## Independent typed server and member listing publication (2026-12-19)

Per the replacement cursor, HEAD `8b52cfddadcf5fdf74de1565b5a5d5a3750611e2`
was independently replayed rc 0 at 2026-12-19T17:45:33Z and published.
Formatting, strict locked offline default/inventory Clippy, full Cargo
suite (159 passed, 58 ignored), and 45 actual-source invocations/157
assertions passed. Storage and integrity checks passed. The 249-input
pre/post manifests matched
`5ee931c2a9f69841ecfdbcdf628563f76cd02e4848534cf900366a45d64fb555`.
Evidence: `reviews/witchgrid-list-member-maintainer-replay.sh` and
`reviews/witchgrid-list-member-maintainer-artifacts/`. The cursor records a
clean trial merge with main `bf54c6156`; merged runtime remains unverified.

## Private-fixture fallible stopped-row listing composition

Starting HEAD `8b52cfddadcf5fdf74de1565b5a5d5a3750611e2`.
The additive `list_services_with_binary_lingering` entry point shares the
existing listing core and typed server/member discovery helper. It invokes
`stopped_row_binary_lingering` only for selected stopped rows. The original
`NonStringBinary` and row ID survive the refusal; existing listing and
shared-discovery results/errors retain their types inside the new wrapper.
Checked nullable i32 age conversion is confined to non-member stopped rows.
No native probing, HTTP, general coercion or fingerprint changes.

The new actual-source oracle runs unchanged checksum-pinned list_services,
lingering, shared_view and capacity bodies. It observes the actual binary
lookup type and also runs the unrefused dynamic source to show the exact
prefix where Rust refuses. Two complete-result matches and three typed
refusal-prefix cases cover member/age/PID guards, local group and nonlocal
process/health paths, no partial list, first and later lookups before GPU,
fingerprint, VRAM and shared effects. Rust-only controls exercise invalid
GPU precedence and age conversion refusal. The read-only source and Rust
DB images have separate byte hashes and schema/row snapshots.

Author replay rc 0 at 2026-12-19T18:53:43Z. Formatting, strict locked
offline default/inventory Clippy and full locked offline Cargo suite
(160 passed, 59 ignored) passed. All 46 actual-source invocations/160
assertions passed, retaining 45/157 inherited. The 249-input starting
manifest verified; 253-input pre/post manifests matched
`58ae7dd7c3b47c645101748f4a13d3b8abfd4423fe62debacf5276ee8095a688`.
Historical document prefixes, replay-time doc hashes, tracked non-Rust
integrity and whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. Initial replay rc 1 was confined to strict Clippy
unused imports; retained under `target/witchgrid-list-lingering/attempt1/`.
The final replay runs the full Cargo suite and separate source fixtures
concurrently after compiling the inventory test. No sandbox denial observed.
[Replay](target/witchgrid-list-lingering/replay.sh) ·
[Log](target/witchgrid-list-lingering/replay.log) ·
[Exit status](target/witchgrid-list-lingering/replay.rc) ·
[Result](target/witchgrid-list-lingering/result.md).
Author evidence appended after replay-time snapshot. Independent maintainer
diff review and private replay are the immediate next stage. Gate 3 partial.

### Independent stopped-row listing review (2026-12-19)

Maintainer inspected the implementation, fixtures, source instrumentation and
replay changes, then independently ran
`bash reviews/witchgrid-list-lingering-maintainer-replay.sh` from the Oxana
workspace with private HOME/data/declarations and output. Replay exited 0 at
2026-12-19T19:21:52Z: `cargo fmt --check`, default and inventory-target
`cargo clippy --offline --locked -- -D warnings`, and
`cargo test --offline --locked --no-fail-fast` passed (160 passed, 59 ignored).
All 46 pinned-source runner invocations and 160 log assertions passed, with
all inherited invocations/assertions retained. The 253-input pre/post manifests
matched `58ae7dd7c3b47c645101748f4a13d3b8abfd4423fe62debacf5276ee8095a688`.
Read-only SQLite snapshots/hashes, document prefixes and non-Rust integrity
checks passed. Evidence resides in workspace
`reviews/witchgrid-list-lingering-maintainer-artifacts/` (replay.log/replay.rc,
input manifests and individual oracle logs). This note follows the checked
snapshot; source/test inputs are unchanged. Latest fetched main remains
`bf54c6156`; committed starting HEAD trial-merged cleanly, but merged runtime
is untested. This qualifies only the documented supplied-effect fixture
boundary, including explicit refusal prefixes, not full dynamic/native parity.
Gate 3 and full-product replacement remain incomplete.

## Independent stopped-row listing publication (2026-12-19)

The replacement cursor records published HEAD
`da52f9d31e1ae0a0d762621237f11fda50d79fa5` following independent replay
rc 0 at 2026-12-19T19:21:52Z. Formatting, strict locked offline default
and inventory Clippy, full Cargo suite (160 passed, 59 ignored), all 46
actual-source invocations/160 assertions, and storage/integrity checks
passed. The 253-input pre/post manifests matched
`58ae7dd7c3b47c645101748f4a13d3b8abfd4423fe62debacf5276ee8095a688`.
Evidence: `reviews/witchgrid-list-lingering-maintainer-replay.sh` and
`reviews/witchgrid-list-lingering-maintainer-artifacts/`. The cursor
records latest main `bf54c6156`; merged runtime remains unverified.

## Private-fixture fallible row fingerprint listing composition

Starting HEAD `da52f9d31e1ae0a0d762621237f11fda50d79fa5`.
The additive `list_services_with_fingerprint` entry point supplies a fallible
row fingerprint callback in the common listing core, alongside the qualified
stopped-row binary lingering helper and typed server/member discovery.
The callback sees selected row metadata and nullable stored profile text
after stopped-row, GPU, binary and liveness decisions and before VRAM/shared
effects. `ListingFingerprintError` retains the original callback error and
row ID; prior listing errors retain their types within the wrapper. The old
entry points retain their original infallible effect. No partial list is
returned on failure. No fingerprint algorithm or native integration changes.

The new actual-source oracle uses unchanged pinned v0.9.7 listing, lingering,
shared view and capacity bodies with supplied effects. Six cases include two
complete listing matches and four callback refusal prefixes (first stopping
row, server, member and null profile). Unrefused controls on the same private
read-only databases reach VRAM overflow or complete shared projection. The
source asserts lookup, GPU, liveness and VRAM observations and shared SQL
prefixes. Rust-only GPU/binary precedence controls passed. Independent
source/Rust database byte hashes and schema/row snapshots matched.

Author replay rc 0 at 2026-12-19T20:01:02Z. Formatting, strict locked offline
default/inventory Clippy and full locked offline Cargo suite (161 passed,
60 ignored) passed. All 47 actual-source invocations and 163 grep assertions
passed, retaining all 46/160 inherited. The 253-input starting manifest
verified against `58ae7dd7c3b47c645101748f4a13d3b8abfd4423fe62debacf5276ee8095a688`;
256-input replay pre/post manifests matched
`e05afa55e7b4fc745824b6b5730762c1d1ac9c3ac27cefe4eb99d27760a8ac85`.
Historical documentation prefixes, replay-time document hashes, tracked
non-Rust integrity and whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. No sandbox denials observed. Initial replay rc 1
was confined to the new Rust-only precedence test's expected trace, which
omitted intervening stopped-row decisions. The corrected test asserts the
full prefix. Initial evidence retained under
`target/witchgrid-list-fingerprint/attempt1/`.
[Replay](target/witchgrid-list-fingerprint/replay.sh) ·
[Log](target/witchgrid-list-fingerprint/replay.log) ·
[Exit status](target/witchgrid-list-fingerprint/replay.rc) ·
[Result](target/witchgrid-list-fingerprint/result.md).
Author evidence appended after replay-time snapshot. Independent maintainer
diff review and private replay are the immediate next stage. Gate 3 partial.

## Model catalog, capabilities, scan dirs and delete

Differential against the v0.9.7 oracle (2026-12-19), from `rust-agent/` after `cargo build`:
`env -i HOME=$(mktemp -d) PATH=/usr/bin:/bin LANG=C WITCHGRID_HEMLOCK_ORACLE=…/witchgrid-v0.9.7/witchgrid-agent-linux-x86_64 /usr/bin/python3 -I tests/hemlock_parity.py CatalogRelease ScanDirsRelease ModelDeleteRelease CapabilitiesRelease CatalogRegistrationRelease InboundAuthRelease BootRegistrationRelease HeartbeatRegistrationRelease`
→ 21/21 OK (Catalog 1, ScanDirs 2, ModelDelete 3, Capabilities 1 with 3 subtests, CatalogRegistration 1, InboundAuth 6, BootRegistration 4, HeartbeatRegistration 3).
The first run failed Capabilities (3/3 subtests): Rust sorted `local` members by key; fixed by serializing declarations' public views in v0.9.7 order.
`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` clean; `cargo test` 185 passed, 0 failed (60 ignored).
Intentional differences (asserted per engine): delete through a symlinked dir escaping the scan roots → Rust 403, v0.9.7 deletes the outside file;
removal failure → Rust 500 `delete failed: …` and keeps serving, v0.9.7 process exits.
Non-local engines (llama/sd/whisper/piper) are advertised in `/capabilities` but Rust cannot launch them yet. Pull/transfers/blob remain absent.

## Model pull, transfers and peer blob

Ported `agent/transfers.hml` + the `/models/{alias}/blob` route ([src/transfers.rs](src/transfers.rs)): `model_transfers` schema (same SQL), POST `/models/pull`, GET `/models/transfers`, blob streaming (64 KiB chunks, ≤2 queued), `?token=` credential, `/models/` exact-then-prefix dispatch (delete moved there).
Differential (2026-12-19, v0.9.7 oracle, `setsid --wait env -i … tests/hemlock_parity.py PullValidationRelease ModelsPrefixDispatchRelease PeerPullRelease PeerDiesRelease HfPullRelease TransferHandoffRelease`) → 8/8 OK; regression `CatalogRelease ScanDirsRelease ModelDeleteRelease OracleValidation ReleaseParity InboundAuthRelease UnmatchedDispatchRelease BootRegistrationRelease HeartbeatRegistrationRelease` → 25/25 OK; `CapabilitiesRelease CatalogRegistrationRelease` → 2/2 OK.
Oracle findings: `i32()` parses a leading 0 as octal (`010.0.0.1` → 400, `127.0.0.01` → 202); non-object roots/members → 500; truncated peer streams publish as complete; two same-alias pulls can kill v0.9.7 (`Failed to rename … .partial`). Rust keeps the first, errors+cleans the second, serializes the third.
`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` clean; `cargo test` 199 passed, 0 failed (60 ignored); 14 new unit tests (validation tables, scrub, containment, row state machine, partial cleanup, 1 GiB sparse blob with bounded read-ahead, fake `hf`).


## llama-server and sd-server launch

Ported `intent.hml` ([src/intent.rs](src/intent.rs)) and non-shared `spawn_service` + `binary_path_for`/`capabilities_for` ([src/engine.rs](src/engine.rs)); `POST /services` launches llama/sd through the existing supervisor (list, logs, stop, watchdog respawn with re-planned argv, transactional row incl. `tensor_split_json`). Adoption evidence extended to engine rows (PATH-resolved argv[0] + exe, CUDA/LD env, agent cwd, own session, listener). Env is per child.
Refusals: whisper/piper → v0.9.7's empty-caps 400; `share_group` → 409 `share: …not supported by the Rust agent`. `{"profile":{}}` now returns v0.9.7's exact `profile+model required` 400 (ServicesDispatchRelease expectation unified with the oracle).
Tests: 11 new unit tests (intent tables, both FA dialects, short/long, mmproj f16/q8/any/none/explicit/case, tensor-split gate, env per placement, binary fallback, refusals). New differential classes with a compiled fake ELF engine (`tests/fake_engine.c`): `EngineLaunchRelease EngineCapabilityVariantsRelease EngineRestartRelease EngineHandoffRelease` → 5/5 OK; regression `LocalServicesDispatchRelease ServicesDispatchRelease StopDispatchRelease CapabilitiesRelease BootRegistrationRelease HeartbeatRegistrationRelease OracleValidation ReleaseParity` → 16/16 OK; `LegacyOperationalKeyRelease LegacyRecoveryRelease LongGraceRelease StartupReadinessRelease FingerprintRelease FingerprintKeyRelease JsonBoundaryRelease` → 24/24 OK.
Oracle divergences asserted: v0.9.7 `unsetenv`s inherited `CUDA_VISIBLE_DEVICES` after a pinned spawn (later unpinned children lose it; Rust keeps it); v0.9.7 deletes the superseded row after respawn (Rust keeps `dead`); share refusal text; spawn-failure text for a missing sd binary (400 both).
`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` clean; `cargo test` 210 passed, 0 failed (60 ignored).
Review follow-up (Oxana): engine children no longer inherit `WITCHGRID_SHARED_SECRET` (v0.9.7 leaks it; unit-asserted) and `engine.rs::plan` returns an error instead of `expect` on an unmapped engine. Supervisor rerun: fmt/clippy clean, `cargo test` 211 passed/0 failed; sanitized oracle `Engine{Launch,CapabilityVariants,Restart,Handoff}Release LocalServicesDispatch/ServicesDispatch/StopDispatch/Capabilities/BootRegistration/HeartbeatRegistration/InboundAuth/PullValidation/PeerPull Release OracleValidation ReleaseParity` → 30 tests OK, 182 s.

## Engine install and activate

Ported engine_common + `llama_cpp`/`sd_cpp`/`whisper_cpp`/`piper_cpp` `make_handlers` ([src/engine_install.rs](src/engine_install.rs), [src/installs.rs](src/installs.rs)): four `*_installs` tables (same DDL), install/installed/activate/flavor routes, off-request jobs, activate → capability + `live:caps`/`live:runtime` rescan. Tools run by bare name via PATH with v0.9.7 argv.
Unit: 18 new (layout, probe order, resolve fallback, listing, flip errors/links, DDL, rows + 1 h window, tail truncation, injected backend probes, URL/asset/cmake/flavor tables, job argv + failure points, body/tag validation).
Differential (2026-12-19, v0.9.7 oracle, fake tools on private PATH): `LlamaInstallRelease SdInstallRelease AudioInstallRelease InstallHandoffRelease` → 5/5 OK; regression `EngineLaunchRelease EngineCapabilityVariantsRelease EngineRestartRelease EngineHandoffRelease CapabilitiesRelease BootRegistrationRelease OracleValidation ReleaseParity` → 15/15 OK; `UnmatchedDispatchRelease InboundAuthRelease` → 7/7 OK.
Oracle findings: prebuilt target dirs are 0755 (Rust first created 0775; fixed); `recent_jobs` ties keep insertion order, so the test asserts newest-first then compares by id; non-string tags are coerced and `../x` escapes the root (Rust 400, asserted).
`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` clean; `cargo test` 229 passed, 0 failed (60 ignored).

Review follow-up (Oxana): `SystemTools` exec-failure text now comes from `std::io::Error` (strerror_r) instead of `unsafe` `strerror` on worker threads; same text (unit-asserted). Supervisor rerun: fmt/clippy clean, `cargo test` 229 passed/0 failed; sanitized oracle 14 classes (4 install + 10 regression incl. Unmatched/InboundAuth) → 27 OK, 164 s; hemlock_parity.py diff +472/-0.

## Shared LoRA

- Commits 59da733 (feat: `lora_share.rs`, `supervisor_shared.rs`, `lora_proxy.rs`, supervisor/store/engine wiring) and 41d0040 (fake LORA engine mode, 4 differential classes).
- `cargo fmt --check` OK, `cargo clippy --all-targets -- -D warnings` OK, `cargo test` 262 passed / 0 failed / 60 ignored (baseline 229).
- Oracle (pinned packaged v0.9.7, `setsid --wait env -i … python3 -I tests/hemlock_parity.py`): the 4 SharedLora* classes plus 14 regression classes, 30 tests OK in 226 s; `InstallHandoffRelease`, 2 tests OK in 6 s.
- Covered: join, reuse, restart and loading, conflicts, pinned keys, adapter scales, alias, SSE, isolation (403), leave, last leave, halt, watchdog, proxy rebind, handoff both ways.
- `EngineLaunchRelease` share assertion now checks v0.9.7's exact `share: sharing profile needs intent.parallel_slots`, which replaces the old Rust refusal.
- Open: fail-open pin on unparseable bodies (same as v0.9.7), superseded-row pruning, VRAM, GPU qualification. (Pin and pruning closed in "Boot, reap and reconcile".)

## Boot, reap and reconcile

- Commits e849e00 (feat: `orphans.rs`, `supervisor_boot.rs`, prune/reap/park in the supervisor and store), 26d4624 (LoRA proxy fails closed), fafa6a6 (3 differential classes).
- `cargo fmt --check` OK, `cargo clippy --all-targets -- -D warnings` OK, `cargo test` 273 passed / 0 failed / 60 ignored (baseline 262).
- Oracle, my run (pinned packaged v0.9.7, `setsid --wait env -i … python3 -I tests/hemlock_parity.py`): BootOrphan, HistoryPrune, ReconcilePolicy, LegacyRecovery, LegacyOperationalKey, EngineRestart, SharedLoraProxy, SharedLoraLifecycle, InstallHandoff: 25 tests OK in 526 s.
- Covered: llama and sd orphans adopted, ineligible orphans ignored, reap and prune with auto-restart off, respawn rows after a kill, shared-server superseded rows, stopped intent across restart, five-crash park, 120 s reset (injected clock).
- Changed assertions: EngineRestartRelease now expects v0.9.7's `[]` (the old Rust `["dead"]` gap is closed); SharedLoraProxyRelease asserts the fail-closed 400 for `luna-array-body`.
- The agent showed the new tests fail on the pre-change source (4/4). Open: macOS `ps` fallback, SHARE_LOCK deferral, log text.

## Live inventory and registration payload

- Commits b5cc891 (feat: `live.rs`, `supervisor_inventory.rs`, `inventory/linux/native.rs`, degraded sampler/acquisition, persisted VRAM in rows, `/vram`, `/unmanaged/kill`, live sysfs links) and 2d56ba5 (5 differential classes).
- `cargo fmt --check` OK, `cargo clippy --all-targets -- -D warnings` OK, `cargo test` 288 passed / 0 failed / 60 ignored (baseline 273).
- Oracle (pinned packaged v0.9.7, `setsid --wait env -i … python3 -I tests/hemlock_parity.py`): InventoryRegistration, InventoryServicesVram, UnmanagedKill, InventoryCollectorFailure (4 subcases), InventoryCollectorCrash: 5 tests OK; regression Boot/HeartbeatRegistration, CatalogRegistration, SettingsDispatch/Handoff, BootOrphan, ReconcilePolicy, EngineLaunch, SharedLoraLifecycle, Unmatched/ServicesDispatch: 21 tests OK in 237 s.
- Covered: boot + two heartbeats, `/vram`, listing VRAM for llama/sd/local/shared server+member, kill statuses/auth/signals, four survivable collector failures, the release's crash on malformed nvidia-smi.
- Changed assertions: the boot/heartbeat envelope checks expect the inventory keys from Rust too (previously Hemlock-only).
- Open: macOS/Metal, real GPU and live AMD qualification, RAM-read failure only unit-tested (no oracle hook).

## Startup, database and HTTP envelope

- Feat: `src/config.rs` (v0.9.7 env names/defaults, relative paths resolved once against the CWD, `hostname` detection), `store.rs::migrate` (release CREATE/ALTER chain, WAL, synchronous NORMAL, 5 s busy timeout, `node_id` setting), `401 OK`, unknown-ID stop `{"error":"not found"}`, uncaught 500 `{"error":"internal"}`.
- `cargo fmt --check` OK, `cargo clippy --all-targets -- -D warnings` OK, `cargo test` 299 passed / 0 failed / 60 ignored (baseline 288).
- Oracle (pinned v0.9.7, `setsid --wait env -i … python3 -I tests/hemlock_parity.py`): HttpEnvelopeRelease 6/6; StartupConfigRelease, AgentDatabaseRelease plus the 7 dispatch classes sharing `check_wire` 19/19.
- Fixtures: `tests/fixtures/agent_schema_history.json`, boot-order SQL of v0.1.0, v0.5.0, v0.7.0, v0.8.0, v0.9.4, v0.9.7 (extracted with `git show`) and the previous Rust prototype (synthetic).
- Changed assertions: `check_wire` expects `401 OK` and StopDispatchRelease `{"error":"not found"}` from both runtimes (widened from Hemlock-only). `preflight.rs` sets the now-required URLs. The registration loopback-only URL unit test was replaced: LAN CP URLs are now accepted, so it checks the configured target, and `config.rs` covers what is rejected.
- Decided differences: see PARITY "Startup, database and HTTP envelope". Open: interrupted migration, WAL recovery, malformed DB files, TLS CP URLs, the 415 without a JSON content type, and the full suite run in one pass.


## Local service lifecycle

- Harness (F a02f25d): test ports from 10000–18000 below the ephemeral range, never 8766/18xxx/20000+. InboundAuthRelease, PortCheckRelease, FixtureRegressions 13/13.
- Declarations (A fcb2453, `src/declaration.rs`, `src/hjson.rs`): the packaged JSON reader, refusal texts/order, readdir order. LocalDeclarationRelease 2/2, LocalServicesDispatchRelease OK.
- Create/list (B 94601ac, `src/wire.rs`): pin ignored at create, unique-name refusal dropped, v0.9.7 key order. ServiceCreateListRelease 1/1; ReleaseParity, ServicesDispatchRelease, StartupReadinessRelease, LegacyOperationalKeyRelease 7/7.
- Launch (C 5630fe8, `tests/fake_dump.py`): LocalLaunchEnvRelease 1/1, no decided differences.
- Settings/logs (D d5224ef): SettingsLogsRelease, ServiceLogRelease, SettingsDispatchRelease, SettingsHandoffRelease, InboundAuthRelease 14/14.
- Stop (E 75a665b, 25fe6b7): v0.9.7 payload coercion, report key order, 404 for non-running rows, tick-only escalation of verified stopped groups. StopIntentRelease 1/1 (116 s); unit test fails without the boot guard.
- Regression (bdcfa21): LongGraceRelease + StopDispatchRelease 6/6 after replacing retired Rust-only 422s with v0.9.7's 500 (1e309 is now admission's 422); SharedLoraJoin/Proxy/Lifecycle/Handoff 5/5. One unreproduced LongGrace listing flake (2/2 green alone).
- Final: `cargo fmt --check` OK, `cargo clippy --all-targets -- -D warnings` OK, `cargo test` 305 passed / 0 failed / 60 ignored (baseline 299).
- Open: uninterruptible-sleep stop untested; decided differences are in the PARITY rows; full oracle suite not run.

## Takeover, canonical bytes and engine inventory

- Takeover (A 52999bb): `TakeoverRelease` 7/7 (103 s): mixed local/llama/sd swaps v0.9.7↔Rust and Rust→Rust, graceful and kill -9 with WAL, declaration edit, live second owner, backup restored over a live replacement. Rust refuses to start while another process holds the DB open. Boot-ID change unit-tested.
- Canonical bytes (B 6e61cb6): seeded 320-profile corpus `tests/fingerprint_generated.json` with recorded v0.9.7 results; 304 accepted equal; object/array `__version` now gets v0.9.7's 400 bind error before launch. `FingerprintGeneratedRelease` takes ~24 min (not rerun after the fix; the Rust unit replay passes).
- Stop (C): `StopStuckGroupRelease` 1/1 (45 s), real zombie-in-group fixture; 202 report, states and tick escalation equal.
- Checks: `cargo fmt --check` OK, `cargo clippy --all-targets -- -D warnings` OK, `cargo test` 308 passed / 0 failed / 60 ignored (baseline 305).
- Open: Part D (engine inventory missing `binary`, Whisper/Piper rows); wrapper-exec takeover not separately exercised; full oracle suite not run.

## Inspect CLI and engine inventory close-out

- Inspect: `src/bin/witchgrid-inspect.rs` + `src/catalog/inspect.rs` (release-faithful two-pass GGUF read, pure sizing estimators, Hemlock `%.15g`/`i64`/`f64(string)` semantics). Oracle: pinned v0.9.7 `witchgrid-inspect` (SHA-256 `386f5fec…3ea63`), Hemlock 2.16.0 runtime source read for formatting, conversions and error buffers.
- `tests/inspect_parity.py`: 17/17 OK (~90 s); 434 byte fixtures + CLI/path cases equal in stdout, stderr and exit. `tests/inspect_recorded.json` (431 cases) replayed by `recorded_v097_outputs_replay`.
- Decided (asserted both sides): FIFO refused (release blocks); keys/string values over 256 KiB, or over 4 MiB per file, refused (release builds strings in quadratic time, over 20 s at 1 MiB).
- Engine inventory: a profile object without `binary` now gets v0.9.7's exact 400 field error (`EngineLaunchRelease` `no-binary`, `no-binary-intent`, `null-binary`); whisper/piper empty-capabilities 400 confirmed for both runtimes. `EngineLaunchRelease`, `EngineCapabilityVariantsRelease`, `SharedLoraJoinRelease` 3/3 OK.
- Checks: `cargo fmt --check` OK, `cargo clippy --all-targets -- -D warnings` OK, `cargo test` 321 passed / 0 failed / 60 ignored (baseline 308).
- Open: the release accepts short trailing f32/f64/scalar-array/string bodies at EOF; the catalog's `gguf.rs` treats them as truncation (not changed). `estimate_vram_*` CP paths not ported.

## Agent contract close-out (Linux, 2026-12-20)

- B (478d02e): lora proxy tests hold their listener (`lora_proxy::serve`) and use a bound-not-listening socket for the refused upstream; no bind-drop ports. J: Engine inventory row → Ported (release-equal whisper/piper refusal); stale catalog launch text fixed (35a9427).
- H/A/C/D/E/F/G (cf6e131): scalar `__version` stored/echoed/listed as v0.9.7 (`VersionScalarRelease`, 13 cases); catalog GGUF lists short trailing discarded values (`CatalogRelease` +6 fixtures); full row set after respawn compared (`EngineRestartRelease`, `SharedLoraLifecycleRelease`); `[adopt]`/`[watchdog] restarted|failed to restart|ignored SIGTERM` text aligned and log lines compared (`BootOrphanRelease`, `ReconcilePolicyRelease`); `InstallInterruptRelease` (kill mid-build, next heartbeat runtime); `AgentDatabaseRobustnessRelease` (garbage, empty, missing table, half migration, kill -9 WAL). D: no end-state difference, unit test added.
- I (c65f9c7): Rust-only fault injection: uncommitted spawn left alone, publish failure kills the group, racing creates → one 201 + one 409.
- Decided: none new. v0.9.7 equalities pinned: stuck `building` job + retry 409 after a killed install; garbage DB exits 1 for both without rewriting.
- Checks: `cargo fmt --check` OK, clippy OK, `cargo test` 326 passed / 0 failed / 60 ignored twice (baseline 321). Closes the previous section's open GGUF trailing-value item.

## Install, upgrade and rollback (Linux x86-64) — 2026-12-20
- Added scripts/{package,check-reproducible,check-glibc-floor,install-agent,verify-units}.sh, packaging/ systemd system+user units (KillMode=process), DEPENDENCIES.md, deny.toml, CI job `rust-agent` (MSRV 1.94).
- Verified by Oxana: fmt/clippy -D warnings OK; cargo test --locked 326 passed/0 failed; tests/install_agent_test.py 13 OK; hemlock_parity.py UpgradeRollbackRelease 2 OK (v0.9.7 oracle sha 9dfa5605…, setsid).
- Code agent reported (not rerun by me): reproducible tarball sha 4e7b56a1… twice; glibc max 2.34 ≤ 2.35; cargo deny licenses/bans/sources OK; TakeoverRelease+InstallHandoffRelease 9 OK.
- Open: CI cargo test needs kernel ≥6.9 (GH ubuntu-22.04 runners are 6.8); macOS; real systemd stop/reboot; DB backup/restore via Rust agent.

## macOS arm64 agent (2026-12-20)
- Flake: fake executables were written in-process, so a sibling test's fork held a write fd at exec (ETXTBSY, 57/60). `src/test_exe.rs` writes them via `/bin/sh` out of process (3168fd4); lib/inventory_df/main binaries 30/30 each.
- macOS: `src/macos.rs` pure parsers; `src/process/macos.rs` (proc_pidinfo identity re-verified before `kill(-pgid)`, `ps`/`lsof`/`netstat` at absolute paths); sysctl/mach RAM; Metal via `system_profiler` only without vendor GPUs (92db3bc, df2466f, 68dc812).
- Oracle (fc2bd3c): `tests/run_macos_source.py` splices pinned v0.9.7 functions (Hemlock 2.16.0) into a fake-`exec` harness; 210 cases equal (services 87, sd 38, hardware 33, llama 17, whisper 17, piper 14, common 4).
- Decided: `macos`/`arm64` → `macos-arm64` flavor (v0.9.7 null); leader verified before group signal (v0.9.7 bare); `ps -ax` snapshot not `pgrep`; `hw.memsize` failure → RAM 0, not exit; Linux never runs `system_profiler`; `ps` (1 s start time) not used for signalling identity.
- Packaging (1681663): launchd plist `AbandonProcessGroup=true` + plistlib test; CI `rust-agent-macos` (macos-14: fmt, clippy, test).
- Checks: fmt OK; clippy -D warnings OK on Linux and aarch64-apple-darwin (+ check); `cargo test` 337 passed / 0 failed / 61 ignored; deny OK; reproducible (e985909d…) and glibc 2.34 ≤ 2.35 OK.
- Open: any macOS runtime run (no host; the CI job's `cargo test` is unproven), macOS signalling TOCTOU (no pidfd), macOS tarball, `install-agent.sh` on macOS.

## Rust CP: profiles, spawn, placement and proxies (2026-12-20)
- 77b9631 (feat): `rust-cp/` profile CRUD/versioning and aliases (`profiles.rs`, release JSON reader/writer `hjson.rs`), `POST /services` spawn with path/catalog/local/shared-join placement, pins and devices (`placement.rs`, `gguf.rs`, `lora_share.rs`, `rpc.rs`), placement preview, node `llama_cpp`/`auto-restart` and kill/log/scan-dirs/model-delete proxies (`proxies.rs`).
- 1173bed (test): `tests/cp_parity.py` gained `Profiles`, `Spawn`, `Preview`, `Proxies` against the pinned v0.9.7 CP (SHA-256 `3c30cf3e…259de`), comparing status, body, SQLite rows and each fake agent's request log.
- f87341a (docs): `rust-cp/PARITY.md` rows, 13 observed differences, reproduced release defects, `GET /nodes` ordering flake fix.
- Checks: `cp_parity.py` 30 tests OK with 1 expected failure (401/502 reason phrase), run three times.
- Open: `/v1/llama/*` proxy and auto-spawn, layout, catalog/HF, bench, MCP, dashboard; real-agent interoperability.

## Rust CP: /v1/llama proxy, auto-spawn and readiness (2026-12-20)
- 3d39cb5 (feat): `rust-cp/src/llama.rs` routes `/v1/llama/{profile}/{suffix}` (inference tier). It covers alias resolution, the raw-query split, the release's exact upstream head, NUL-cut bodies, buffered passthrough as JSON, SSE pumping, `auto_spawn` (catalog, default model, shared join, pinned, local) through the existing `placement.rs`, and `wait_for_service_ready`. Adds `http-body` (already locked).
- Measured on the pinned v0.9.7 binary, not the source: 502 when response headers take over 20 s (the source says 600 s); a stalled buffered body after the headers is waited for; streams end after 60 s idle; no total stream cap (690 s seen).
- 2bdc81a (test): 8 integration tests; `cp_parity.py LlamaProxy` (7 scenarios) compares status, headers, bodies, exact upstream bytes, SSE event order and flushing, probe counts and agent request logs. LlamaProxy 7/7 OK (165 s). Oxana reran it herself: full `cp_parity.py` twice, 37 tests OK (1 expected failure) each, 217 s. rust-cp fmt, clippy -D warnings, cargo test 31+17 ×2 green.
- Differences: chunked vs close-delimited stream framing (15); the upstream is closed on client disconnect where the release drains it (16), asserted on both sides.
- Reproduced defects: concurrent cold starts double-spawn; upstream content type dropped; truncated bodies look complete; body `_auth_token` reaches the workload.
- Open: bench readiness (120 s), real llama-server/agent interop, backpressure, HEAD/odd statuses.

## Rust CP: declarative layout and profile_vram (2026-12-20)
- 6908043 (feat): `rust-cp/src/layout.rs` (pure planner port of `cp/layout.hml`), `layout_api.rs` (GET /api/layout, plan, background apply with rollback, runs, `layout_runs`), `profile_vram.rs` + `fingerprint.rs` (measured sizes, `est_mb` refresh on register). No new crates.
- 6fbebf2 (test): `cp_parity.py` `Layout` (5 scenarios) and `ProfileVram` against the pinned v0.9.7 CP; 3 integration tests; 13 planner unit cases.
- Oxana's checks: full `cp_parity.py` ×2 = 44 tests OK (1 expected failure), rc=0 (/tmp/oxana-cp-layout-{1,2}.log, 391 s/393 s). rust-cp fmt rc=0, clippy --all-targets -D warnings clean, cargo test 56+21 green. Apply/rollback/busy-guard code read: no unwrap/expect outside tests.
- Reproduced defects: cross-node move oscillation to the 60-step cap; 500 on non-numeric `wait_s` after the run starts; runs left `running` by a CP restart block applies for 2 h.
- Open: `/ui/layout`, MCP layout tools, real-agent/GPU runs.

## Rust CP: settings, catalog, transfers and HuggingFace (2026-12-20)
- c4b284a (feat): `rust-cp/src/settings.rs` (`cp_settings` seed, GET/PUT `/api/settings`, `/api/config`), `models.rs` (`/api/capabilities`, `/api/catalog`, `/models/distribute`, `/api/transfers`), `hf.rs` (curl from `PATH` with the release argv, search/files/card/discover, `pull_hf`), `hrt.rs` (Hemlock for-in, type names, character string ops). No new crates.
- Measured on the pinned v0.9.7 CP: `exec_argv` output is stdout only; `url_encode` keeps `A-Za-z0-9-_.~`; string ops count characters; `trim` strips only space/tab/CR/LF; `to_lower` is ASCII-only; HF tokens are never sent.
- Safety deviation (difference 19): the release's curl-output scan is quadratic (128 KiB 6.8 s, 1 MiB > 300 s) and unbounded; Rust is linear and capped at 64 MiB, asserted on both sides.
- c90c740 (test): `cp_parity.py` `Settings`, `Catalog`, `Distribute`, `HfDiscovery` (2), `PullHf` with a fake `curl` first on `PATH`; `Database` now also compares `cp_settings`/`hf_card_cache` DDL. 9/9 OK. 5 integration tests.
- Settings read at runtime in v0.9.7: only `hf_trusted_authors` (discover, wired) and `db_backup_*` (backup loop, not ported, so unwired).
- Open: `/ui/*` catalog/transfers/missing fragments, MCP `list_catalog`, backup loop, real HF/agent pulls.

## Rust CP: observability, bench and DB backup (2026-12-20)
- a9ae9dc (feat): `rust-cp/src/metrics.rs` (`/metrics`), `events.rs` (`/api/state`, `/events` SSE), `bench.rs` (bench routes + `bench_task`), `backup.rs` (`db_backup_loop`), `bench_runs` DDL + startup reaper in `db.rs`. No new crates.
- 8b28017 (fix): bench text cells served up to the first NUL, as the release reads SQLite text through a C string.
- b061d4b (test): `cp_parity.py` `Metrics`, `State`, `Events`, `Bench` (3), `Backup` against the pinned v0.9.7 CP, all OK; `Database` now includes `bench_runs`. 7 integration tests (`Tuning` shortens SSE/bench/backup timers).
- Checks: fmt rc=0, clippy --all-targets -D warnings clean, cargo test ×2 85+33 green.
- Safety deviations: metric labels escaped (rust-cp difference 22); failing bench completions stop the spawned service (25). Reproduced: bench rows stuck `queued`/`spawning`, backup loop dies on an unparsable setting, foreign `witchgrid.db.bak.*` entries prune fresh backups.
- Open: `/ui/bench` and dashboard, MCP, real-agent/real-workload benches.

## Rust CP: MCP (2026-12-20)
- 5351aaa (feat): `rust-cp/src/mcp.rs` serves `POST /mcp` (buffered JSON-RPC: initialize, ping, notifications → 202, tools/list, tools/call) and `GET /mcp` (405, `Allow: POST`), control tier. The 12 tools call the same Rust handlers as their HTTP routes; envelopes use the Hemlock value model; the tool catalog is the release's `tools/list` bytes (`src/mcp_tools.json`). No new crates.
- Measured on the pinned v0.9.7 CP: batches, arrays and other non-objects → 500 `internal`; `null` → `-32600`; `"id": 1e400` → 500; `protocolVersion` echoed whatever its type; thrown tools surface the runtime's text (`hval::type_name` now says `i32`/`i64`/`f64`).
- b54f346 (test): `cp_parity.py Mcp` (70 framing bodies byte-compared, auth under 3 configurations, offline client replay of all 12 tools on the layout fleet with `layout_runs`/`profiles` rows and agent logs): 3/3 OK. 5 unit, 2 integration tests.
- Checks: fmt rc=0, clippy --all-targets -D warnings clean, cargo test ×2 90+35 green; `Profiles`, `Spawn`, `Layout` golden plans re-run OK after the type-name change.
- Open: a real MCP client run; thrown-tool texts for unexercised failures (rust-cp difference 28).

## Rust CP: dashboard pages, assets and /ui fragments (2026-12-20)
- 2b30c8a (feat): `rust-cp/src/dashboard.rs` serves the 8 pages and 3 assets (release bytes = `dashboard/*`, `assets/logo.svg`; `include_bytes!`, SHA-256 pinned; public tier) and ports the `cp/dashboard.hml` renderers; `ui.rs` serves the 10 `/ui/*` fragments (read tier) through the existing services/profiles/models/llama code. Every release route now has a handler (no 501). No new crates.
- 5936c3d (test): `cp_parity.py` `DashboardPages` (1) and `UiFragments` (6) against the pinned v0.9.7 CP: exact HTML (ports, lab root, timestamps, `<n>s ago` normalized), auth under 3 configurations, touched rows, agent logs. 3 integration tests.
- Safety deviations (rust-cp differences 29–31), asserted on both sides at 17 sites: strings in numeric slots escaped, `onclick` JavaScript strings JavaScript-escaped, only `http(s)` catalog links.
- Reproduced: `/ui/profiles` 500 for any intent-only profile (no legacy `context`); one incomplete GPU/disk/service/transfer entry 500s the whole `/ui/nodes`, `/ui/services` or `/ui/transfers`.
- Checks: fmt rc=0, clippy --all-targets -D warnings clean, cargo test ×2 101+38 green; `cp_parity.py DashboardPages UiFragments Mcp` 9/9 OK (26.7 s). Stage 1 hashes above updated after the rebase onto 595d091.
- Open: a real-browser run (dashboard JS, HTMX, Alpine, SSE refresh never executed), the packaged CP without source files, real-agent runs.

## Rust CP: persistence and rollback (2026-12-20)
- d070ed6 (test): `cp_parity.py` `Handoff` (3), `LegacySchema` (9), `WalRecovery` (2), `BackupRestore` (2), `CpSwap` (2) compare "A→B" with "A→A" on byte copies of one DB: reads, fake-agent traffic, full `sqlite_master`/columns/rows dump, preserved tables byte for byte. No `rust-cp/src` change was needed.
- Directions: v0.9.7→Rust, Rust→v0.9.7, v0.9.7→Rust (with writes)→v0.9.7; legacy DDL from every tag whose `init_db` differs (`tests/legacy_schemas.json`, checked against the tags).
- Pending work at shutdown: bench `running` >10 min reaped, younger `running` and `spawning` kept, a mid-run layout apply stays `running` and blocks applies (409) for 2 h, identically in both engines.
- Harness: `Lab.start(port=…)`; `LoopbackCurl` passes 127.0.0.1 to the real curl because the release's agent fan-out shells out to curl.
- Mutation check: dropping one `nodes` migration or moving the reaper threshold in `src/db.rs` fails `LegacySchema.test_v0_1_0` / `Handoff` (reverted).
- Checks: fmt rc=0, clippy -D warnings clean, cargo test ×2 101+38 green; parity `Handoff LegacySchema WalRecovery BackupRestore CpSwap Database Routing` 22/22 OK twice (228.8 s, 229.3 s).
- No release defect or new difference found; limits in rust-cp/PARITY.md "Not done". Open: CP packaging and install/rollback runbook (stage 2).

## Rust CP: release packaging (2026-12-20)
- `rust-cp/scripts/{package.sh,check-reproducible.sh,check-glibc-floor.sh,verify-units.sh,gen-dependencies.py}`, `deny.toml`, `DEPENDENCIES.md`, `packaging/{witchgrid-cp.service,witchgrid-rust-cp.sh}`, mirroring rust-agent; scripts honor `CARGO_TARGET_DIR`.
- Tarball: `bin/witchgrid-rust-cp`, the release unit with only `ExecStart` changed (checked by `verify-units.sh`), the launcher, README, DEPENDENCIES.md, inner `SHA256SUMS`.
- Finding: the binary `include_bytes!`es `../dashboard/*` and `../assets/logo.svg`, so the copied-tree build copies those beside `rust-cp/`; `package.sh` also remaps the repo root.
- Results: two `package.sh` runs and the copied-tree build give identical SHA256SUMS; newest `GLIBC_2.34`; NEEDED libsqlite3/libgcc_s/libc/ld-linux; `gen-dependencies.py --check` and `cargo deny` clean (64 packages, none flagged).
- CI: `rust-cp (linux-x86_64)` (fmt, clippy, test, shellcheck, units, deps/licenses, package, glibc, reproducibility, artifact) and `rust-cp (macos-arm64)` (fmt, build, clippy, test); existing jobs byte-identical; YAML parsed, Actions not run, shellcheck not installed locally.
- Runbook: `rust-cp/README.md` "Install, upgrade and rollback" (unit swap, same DB and port, rollback to v0.9.7), evidence `CpSwap`/`Handoff`; systemctl not run.

## Rust CP: close-out (interop gaps, sd readiness, agent transport, browser), 2026-12-21
- 62bf7db (test): `fleet_interop.py` `AuthBoot`. With no secret anywhere, and with a wrong agent secret, all six cells equal the v0.9.7 cell (401 on every register, node never listed). `V092PeerCp`/`V092PeerAgent` replay v0.9.2 shapes from release commit `8122282` (no artifact); the differences are in rust-cp/PARITY.md "v0.9.2 peers".
- b880eaf (test): sd readiness. The Rust CP already probed `/sdapi/v1/options`. `fake_engine.c` (`-DSD=1`) now answers it. Evidence: `cp_parity.py SdReadiness`, plus `fleet_interop.py` `3.ready-image` and the `8b` pinned image auto-spawn in all cells.
- 3f0d550 (fix): the Rust CP never writes `curl_auth.cfg` and removes a stale copy (safety deviation 7). https agents: an untrusted cert behaves identically on both CPs; trusted, v0.9.7 GETs succeed. The Rust client is blocked on a TLS crate (difference 3).
- 6a7a823 (test): `dashboard_browser.py` (headless Chrome, CDP pipe, loopback only). The no-library DOM is equal on 8 pages; the HTMX/Alpine run needs `WITCHGRID_DASHBOARD_VENDOR_DIR` (libraries not on disk, not downloaded).
- Open: an https agent client (rustls/tokio-rustls/ring not in `Cargo.lock`), the vendored-library browser run, real v0.9.2 binaries, macOS.


## Dependency advisories: serde_json, rusqlite/SQLite (2026-12-21)
- `cargo deny check advisories` failed in both crates: RUSTSEC-2026-0459 (libsqlite3-sys 0.35 via rusqlite 0.37), RUSTSEC-2026-0649/0650/0659 (serde_json 1.0.154).
- serde_json 1.0.154 → 1.0.157; rusqlite 0.37.0 → 0.44.0 (libsqlite3-sys 0.35.0 → 0.41.0), `default-features = false, features = ["bundled", "fallible_uint"]` in both crates. No ignores added.
- Why bundled: libsqlite3-sys ≥ 0.39 (the fixed line) references `sqlite3_error_offset` (3.38) and `sqlite3_set_clientdata` (3.44); linking the system SQLite 3.37.2 (Ubuntu 22.04, the supported floor) fails. The bundled copy is SQLite 3.55.0, which also fixes the CVE in the binary itself. `deny.toml` now bans only SQLCipher/Windows bundles; `check-glibc-floor.sh` no longer allows `libsqlite3.so.0` in NEEDED. `fallible_uint` keeps rusqlite 0.37's checked `u64` conversions.
- API change: `Statement::column_names()` returns an iterator (dropped `.into_iter()`, 3 sites).
- Commands: `cargo deny check` (both: advisories, bans, licenses, sources ok); `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` (agent 145+103+72+8+6+4, CP 106+38 green); `scripts/gen-dependencies.py` + `--check` (both regenerated); `scripts/check-reproducible.sh` (identical binaries; CP SHA256SUMS identical) and `check-glibc-floor.sh` (newest GLIBC_2.34, NEEDED libgcc_s/libm/libc/ld-linux).
- Oracle: `/tmp/oxana-run.sh rust-cp/tests/cp_parity.py Database WalRecovery BackupRestore LegacySchema Handoff CpSwap` → Ran 21, OK. `/tmp/oxana-run.sh rust-agent/tests/hemlock_parity.py TakeoverRelease AgentDatabaseRelease AgentDatabaseRobustnessRelease LegacyRecoveryRelease LegacyOperationalKeyRelease HistoryPruneRelease TransferHandoffRelease` → Ran 27, FAILED (failures=2): two `LegacyRecoveryRelease` `nul_pin` Rust sub-cases missed the 14 s boot health deadline while two release builds ran concurrently; `LegacyRecoveryRelease` alone, twice, on a quiet machine → Ran 8, OK (263.7 s, 262.6 s).

## Agent: https peer pulls (2026-12-21)
- Characterized v0.9.7 (`HttpsPeerPullRelease`, loopback TLS fake peer, throwaway openssl certs): every https pull fails mid-handshake (peer sees EOF; untrusted, CA via `SSL_CERT_FILE`/`CURL_CA_BUNDLE`/both, self-signed CA:FALSE and CA:TRUE, host mismatch, 404, secret, TLS 1.2 too): no request, no token sent, no file, row `Streaming HTTP connection failed or timed out`.
- `src/tls.rs` (rustls 0.23.46 ring + tokio-rustls 0.26.6, same versions and trust rule as rust-cp); `transfers::download_with` takes the TLS config + connect budget (TCP + handshake). A bundle that cannot be loaded fails before connecting; a body cut without `close_notify` is never published. Decided deviations in PARITY.md Pull row.
- `PullValidationRelease`: the https-to-closed-port row now equals the release's text exactly (was the "not supported" difference).
- Unit tests: `https_peer_streams_verifies_and_never_publishes_truncation`, `https_peer_refuses_untrusted_mismatched_and_ca_leaf_certificates`, `https_peer_fails_closed_and_bounds_the_handshake`, `tls::tests::*` (3).
- Checks: `cargo fmt --check` rc=0; `cargo clippy --all-targets -- -D warnings` clean; `cargo test` 151+103+72+8+6+4 ok; `cargo deny check` advisories/bans/licenses/sources ok; `gen-dependencies.py --check` rc=0.
- Oracle, one class at a time via `/tmp/oxana-run.sh rust-agent/tests/hemlock_parity.py <class>`: HttpsPeerPullRelease 1/1, PullValidationRelease 1/1, PeerPullRelease 2/2, PeerDiesRelease 1/1, HfPullRelease 2/2, TransferHandoffRelease 1/1, ModelsPrefixDispatchRelease 1/1, all OK, no skips.

## Rust CP: real MCP client (2026-12-21)
- `rust-cp/tests/mcp_sdk_client.py` drives POST /mcp with the official SDK (`streamable_http_client` + `ClientSession`, httpx event hooks log the wire); `cp_parity.py` `McpSdkClient` runs it as a subprocess with `$WITCHGRID_MCP_CLIENT_PYTHON -I` and skips when unset. `layout_fleet` gained an optional `headers` argument for secret-mode setup.
- SDK: `mcp==1.27.2` (PyPI wheel `mcp-1.27.2-py3-none-any.whl`, sha256 `d6ff5160c6ca65d93013626efb3fc249de683c30b2d8570755ceddd490344de5`, the index hash in uv's cache). PyPI downloads were denied in this session, so the venv was built offline from the local uv cache: `uv venv --offline --python <uv cpython 3.12.12> venv && uv pip install --offline --no-config mcp==1.27.2` (29 packages, e.g. httpx 0.29.0, httpx-sse 0.4.3, pydantic 2.14.4, anyio 4.16.0). Not committed.
- Characterized: the SDK works with the release's buffered JSON as is. It negotiates `2025-11-25` (echoed), sends `Accept: application/json, text/event-stream`, gets 202 for `notifications/initialized`, no `Mcp-Session-Id`, so no GET stream and no DELETE: 23 POSTs per session. Unknown tool → `McpError -32602`; bad arguments → `isError` tool results; no/wrong bearer under a secret → 401 on the first POST, `httpx.HTTPStatusError`.
- Result: `/tmp/oxana-run-mcp.sh rust-cp/tests/cp_parity.py McpSdkClient` (oxana-run.sh + `WITCHGRID_MCP_CLIENT_PYTHON`) → Ran 1, OK; `... Mcp` → Ran 3, OK. Both CPs equal (results, wire log, agent request logs); no Rust change.

## CI: SQLite comments after the bundled switch (2026-12-21)
- `.github/workflows/build.yml`: the two macOS "rusqlite links the system libsqlite3" comments and the two Linux "Install build deps" comments now say rusqlite's `bundled` feature compiles SQLite 3.55.0 (since 14df087). `libsqlite3-dev pkg-config` dropped from both Linux apt installs; `shellcheck` kept. Nothing else changed.
- Checked first: both Cargo.toml use `bundled`; libsqlite3-sys 0.41.0 `build.rs` only uses pkg-config with `LIBSQLITE3_SYS_USE_PKG_CONFIG` or `loadable_extension` (neither set anywhere); the current build-script output links `static=sqlite3`; no script, test or C fixture in rust-agent/ or rust-cp/ uses system SQLite headers, the `sqlite3` CLI or pkg-config (the Python suites use the stdlib `sqlite3` module).
- Validation: system PyYAML 5.4.1 `yaml.safe_load` parses the file; a parsed-tree diff against the previous revision shows only the two `apt-get install` lines changed. actionlint not installed; Actions not run.

## Rust CP: vendored htmx/Alpine browser run (2026-12-21)
- Vendor dir `/tmp/wg-vendor-dir-tbP4` (read-only, downloaded and verified by Oxana; nothing fetched here, not committed). sha256 rechecked locally.
- `htmx.org@2.0.4/dist/htmx.min.js` sha256 `e209dda5c8235479f3166defc7750e1dbcd5a5c1808b7792fc2e6733768fb447`, identical to `package/dist/htmx.min.js` in `htmx.org-2.0.4.tgz` (tarball `sha512-HLxMCdfXDOJirs3vBZl/ZLoY+c7PfM4Ahr2Ad4YXh6d22T5ltbTXFFkpx9Tgb2vvmWFMbIc3LqN2ToNkZJvyYQ==` = registry `dist.integrity`). `https://unpkg.com/htmx.org@2.0.4` redirects to `/dist/htmx.min.js`, same bytes.
- `alpinejs@3.14.3/dist/cdn.min.js` sha256 `689f513978d11d69f4d33794f7296c9a586a2e55de79bb447cddbc3f474f9f07`, identical to `package/dist/cdn.min.js` in `alpinejs-3.14.3.tgz` (tarball `sha512-cL8JBEDAm4UeVjTN5QnFl8QgMGUwxFn1GvQvu3RtfAHUrAPRahGihrsWpKnEK9L0QMqsAPk/R8MylMWKHaK33A==` = registry `dist.integrity`).
- Command: `/tmp/oxana-run-vendor.sh rust-cp/tests/dashboard_browser.py` (oxana-run.sh + `WITCHGRID_DASHBOARD_VENDOR_DIR`) → Ran 2 tests in 249.559s, OK; rerun after the docstring edit → Ran 2 tests in 246.850s, OK; no skips, no differing step either time.
- A summary pass that reused `browse()` from a scratch script found equal records on both CPs: no JS exceptions, no leftover `x-cloak`, 3 s/5 s polls repeated, CDN requests limited to htmx, Alpine and Pico. Pages that poll every 30 s (`/`, `/profiles`, `/deploy`, `/settings`) show only their `load` swap within the 11 s settle window.
- No Rust change; no new observed difference.

## Rust CP: dashboard interactions, polls, SSE, Pico (2026-12-21, d988821)
- `rust-cp/tests/dashboard_browser.py` (+1.5k lines, test only, no `rust-cp/src` change): 76 page handlers + 13 fragment handlers driven through the UI in 35 scenarios against stateful fake agents; per action both CPs equal on CP writes (ordered)/reads, agent+workload requests, dialogs, downloads, CP state and DOM. The inventory is asserted against a regex scan of `dashboard/*`; one exclusion (`/ui/catalog` distribute, no page loads it), reason asserted.
- 34 s stays on `/`, `/profiles`, `/deploy`, `/settings` (30 s polls), 5 `/events` pushes per page with exact toast texts, and real Pico 2.1.1 (computed `--pico-*` properties) are all equal on both CPs. Vendor dir `/tmp/wg-vendor-dir2-MThJ` (Pico sha256 `fbc9a63f…ba3db`).
- Reproduced release defects (rust-cp/PARITY.md): `htmx.trigger(panel,'load')` is a no-op under htmx 2.0.4; `/profiles?prefill_alias=` → 404.
- Evidence: `/tmp/oxana-run-vendor2.sh rust-cp/tests/dashboard_browser.py -v`, a full run before the SSE expectation fix gave 6/7 OK (the SSE test expected "Service down" for `state=failed`; the release says "Service failed (crash-loop)"); after the fix the SSE test alone gave Ran 1 OK. rust-cp: fmt rc0, clippy --all-targets -D warnings rc0, cargo test 106+38 ok.

## CI green: pre-6.9 kernel fallback, unit-verify noise, macos-15 (2026-12-21)
- `src/process/linux.rs`: preflight picks `GroupSignal::PidfdGroup` (≥ 6.9) or, when only the group flag gets `EINVAL`, `KillPgidVerified` (logged once at startup): `kill(-pgid)` only after re-verifying the pinned leader + pidfd, or (leader reaped, number unheld) a live same-UID member started ≥ the recorded leader; else gone, no signal. Residual window in README Requirements. Other preflight failures unchanged.
- `WITCHGRID_RUST_FORCE_PGID_FALLBACK=1` (test/debug builds only) forces the fallback. New: 4 fallback unit tests (verified stop, foreign leader, older-member refusal, leader-exited drain) and a seccomp test emulating the 6.8 `EINVAL`; CI runs the bin tests in both modes.
- Local (7.2.10): fmt, clippy `--all-targets -D warnings`, `cargo test --locked` 349 passed / 0 failed both normally and with the override (39 supervisor tests each). macOS cross-clippy not run (no SDK).
- `scripts/verify-units.sh` (agent + CP): lines naming only other host units are printed as `ignored (host unit)`; our unit's problems still fail (Bogus=/Type=nonsense → exit 1). CI macOS jobs `macos-14` → `macos-15`.

## Real llama-server workload, CPU-only (2026-12-21)
- `rust-cp/tests/real_workload.py` (reuses `fleet_interop.py` via new `Node.stage`/`Cell.node_class`/`cell(cells=…)` hooks) + `rust-cp/tests/gen_tiny_llama.py` (offline fixed-seed llama GGUF via the installed `gguf` package). Test/docs only; no `src` change.
- Real `/usr/local/bin/llama-server` 8635 `e15efe007` (sha256 `bbc727d0…f1d77`), copied into each agent's `~/.witchgrid/llama-server/b8635/build/bin` + `current`. Whole suite in `unshare --user --map-root-user --net` (release argv binds 0.0.0.0), 4 CPUs, `LLAMA_ARG_THREADS=4`, `CUDA_VISIBLE_DEVICES=""`; asserts CUDA-none in every log and no workload pid in real `nvidia-smi` compute apps.
- CP ∈ {v0.9.7, Rust} × agent ∈ {v0.9.7, Rust}: every step equal to all-v0.9.7 (catalog, real `--help` caps, child argv/env/cwd from /proc, ready/resolve, buffered+SSE+direct inference with identical greedy text, listing, log tail, graceful stop, auto-spawn, agent swap adopting the same pid).
- Asserted differences: Rust agent drops `WITCHGRID_SHARED_SECRET` from the child env; Rust CP SSE chunked vs close-delimited (rust-cp difference 16). Mixed two-agent cell, GPU paths and other engines not run (rust-cp/PARITY.md "Real llama-server workload").

## Historical gate-3 slices (moved from PARITY.md)

Moved verbatim from `PARITY.md` on 2026-12-21. These fixture-only slices are superseded by the production wiring recorded in the PARITY.md Register and heartbeat and Hardware rows; their "pending" notes are historical.

## Measured composition increment (2026-12-18)

Fixture-only supplied-claim arithmetic now feeds complete successful measurement projection; 21 pinned-source cases and inherited regressions independently passed. Gate 3 remains partial: claims, selected rows, successful fingerprints, timestamp and unclaimed apps are supplied. No production callers or SQL/DB interleaving qualified. See [independent evidence](PROGRESS.md#fixture-only-measured-inventory-composition).

## Attributed composition increment (2026-12-18)

Fixture-only attribution now feeds measured inventory from one app slice, with original query indices and ordered unclaimed rows. Independent replay of commit `d0a2903` passed 18 pinned-source cases, 23 inherited runner invocations, formatting, strict Clippy and 133 Cargo tests (35 opt-in ignored). The 165-input manifest was verified before/after. Gate 3 remains partial with supplied PID sets, lingering results, query rows, successful fingerprints/member queries and timestamp. Native collection, SQL effects and production integration remain open. See [independent evidence](PROGRESS.md#fixture-only-attributed-inventory-composition).

### Supplied process membership evidence

Gate 3 remains partial. Independent maintainer replay of the membership composition at `2d09dfc` completed rc0 on 2026-12-18 22:32:08 UTC. Formatting, both strict Clippy targets, 134 Cargo tests (36 opt-in ignored), 14 new pinned actual-source cases and inherited runner checks passed. Manifest `49f5e2f8df5508a83bd4553e4d0640ad49b5cd788f8326881a501d2d300b1165` verified 170 source/test/build inputs before/after. The helper derives eligible PID sets from a successful supplied typed table before arithmetic. Source membership/arithmetic interleaving, lingering decisions, SQL effects, native acquisition and production integration remain open. [Independent evidence](PROGRESS.md#fixture-only-supplied-process-membership-composition).

### Stopped-row lingering decision

Gate 3 partial. A standalone [supplied-input decision and ordered dependency trace](PROGRESS.md#fixture-only-stopped-row-lingering-decision) covers the v0.9.7 stopped-row rule with typed fields and successful dependencies. Independent maintainer replay is pending. Dynamic conversion and dependency errors, row selection, process/health acquisition and inventory integration remain open.

Independent maintainer replay subsequently completed rc0 at 2026-12-18T23:12:47Z (published `8b1556ace`), with 135 Cargo tests passed, 37 ignored, 18 new actual-source cases and 25 inherited runner invocations passed. The 175-path manifest `65f9a90187d1c7ebf278b71a3c308b8305de8303fbc5c01beb69de2a66bff705` verified before/after. [Independent evidence](PROGRESS.md#fixture-only-stopped-row-lingering-decision).

### Lingering and membership composition

Gate 3 partial. The [fixture-only composition](PROGRESS.md#fixture-only-lingering-and-membership-composition) applies the typed running/stopped non-member predicate, derives stopped-row lingering flags in query order, retains the original query indices and composes existing membership and attribution. It compares complete successful measurements and the ordered lingering dependency trace against pinned v0.9.7 source, with an isolated arithmetic overflow index case. Supplied typed rows, dependency results and process tables bound qualification; SQL selection/acquisition/effects, native process and health acquisition, profile parsing, general effect interleaving and production integration remain open. Independent maintainer replay pending.


Independent maintainer replay subsequently completed rc0 at 2026-12-18T23:52:48Z (published `4945cbbd58c25fb1199ef5e27d4c2582efafb966`), with 136 Cargo tests passed, 38 ignored, six actual-source cases and 26 inherited runner invocations passed. The 180-path manifest `063c7614bb2e97d10c16fe188e556a26404626089a4f0fe5829e157d4aa15232` verified before/after. [Independent evidence](PROGRESS.md#fixture-only-lingering-and-membership-composition).

### Supplied profile-text binary lookup

Gate 3 partial. The [fixture-only lookup](PROGRESS.md#fixture-only-supplied-profile-text-binary-lookup) covers the v0.9.7 `row_binary` source (1099–1103) for optional supplied text, common string/default cases and tested malformed inputs. Source dynamic non-string returns are explicitly refused by the typed Rust helper, with fixture assertions for both outcomes. General parser acceptance, dynamic types, SQL/native acquisition, downstream integration and production callers remain open. Independent maintainer replay pending.

Independent maintainer replay subsequently completed rc0 at 2026-12-19T00:31:46Z (published `f2154a313411567c08c8d442fe81eb066ffb310d`), with 137 Cargo tests passed, 39 opt-in ignored, 21 actual-source cases (17 string/default matches, four explicit Rust refusals) and 27 inherited runner invocations passed. The 185-path manifest `14a577800bb2af9479678f0ec663e4f536b61570a9aa3caea90c88ba3ced39d4` verified before/after. This supersedes the pending status above. Dynamic nonstring behavior remains an unapproved limitation. [Independent evidence](PROGRESS.md#fixture-only-supplied-profile-text-binary-lookup).

### Profile-text binary lookup and lingering decision

Gate 3 partial. The [fixture-only fallible decision](PROGRESS.md#fixture-only-binary-lookup-and-lingering-decision) supplies the existing typed profile-text lookup to the stopped-row rule, preserving the source guard and dependency order. Reached unsupported binary values produce explicit Rust refusal; skipped lookups do not refuse. The pinned source comparison covers successful supplied liveness/health results, ordered call traces and dynamic source values with explicit Rust refusal prefixes. See PROGRESS and the execution result for replay status. Independent maintainer review and execution remain pending. General parsing, dynamic types, SQL/native acquisition and wider inventory integration remain open.

Independent maintainer replay subsequently completed rc0 at 2026-12-19T01:12:47Z (published `a88195a596a681ef3aa0f00a95b5fed224d17b90`), with 138 Cargo tests passed, 40 opt-in ignored, 31 actual-source cases (26 decision/trace matches, five explicit Rust refusals) and 28 inherited runner invocations passed. The 190-path manifest `85b5bebc85bff549c5b9d72dfb6015b77d937c7152cb6d53861a0b2fc83a10fb` verified before/after. [Independent evidence](PROGRESS.md#fixture-only-binary-lookup-and-lingering-decision).

### Fallible binary lingering and membership composition

Gate 3 partial. The [fixture-only composition](PROGRESS.md#fixture-only-binary-lingering-and-membership-composition) combines lazy fallible profile lookup and stopped-row decisions with supplied eligible membership, preserving the original filtered query index and returning only a refusal when lookup reaches an unsupported binary. The new pinned-source comparison covers complete successful measurements, decision traces, isolated arithmetic error indices and explicit refusal prefixes. Dynamic types, general interleaved failure/effect equivalence, SQL, native acquisition and production integration remain open. See PROGRESS and the execution result for replay status. Independent maintainer verification remains pending.

Independent maintainer replay for published `bb399b899a247dc76538b46ee7fa40a680265e04` completed rc0 at 2026-12-19T01:52:57Z. Formatting, both strict Clippy targets, 139 Cargo tests (41 opt-in ignored), 11 actual-source cases (five full measurement matches, one isolated arithmetic error, five explicit Rust refusals) and all 29 inherited runner invocations passed. The 195-path manifest `8cd5201cfc228e911378c60900fd60972b74e69ccd566b32ca3bf2fe23f0b4f4` was verified before/after, preserving 190 inherited inputs except two additive declarations. [Independent evidence](PROGRESS.md#fixture-only-binary-lingering-and-membership-composition). This supersedes the pending status above. General interleaved failure/effect equivalence remains open.

### Decision, membership and arithmetic failure ordering (characterization)

Gate 3 partial. The [six bounded cases](PROGRESS.md#fixture-only-decision-membership-and-arithmetic-failure-order) characterize a concrete integration blocker. Pinned v0.9.7 source expands PID membership and fails i32 addition at query 2, original app 1/GPU 0, before it reaches query 3's unsupported binary lookup. Current Rust instead refuses at query 3 because all decisions precede arithmetic. A supported later lookup also executes early in Rust even when the returned arithmetic indices agree. Reversed order, guarded lookup, non-overflow and complete successful measurement controls bound these observations. The next pure composition change must perform row decision, membership, claiming, checked accumulation and total before the next row's decision, retaining shared claim state and original indices. General failure/effect equivalence, dynamic types, SQL/native effects and production integration remain open. Independent maintainer replay pending.

Independent maintainer replay of the characterization published at `3d275e30cbe32488c5fd3ade172aab26b1039c3a` completed rc0 at 2026-12-19T02:33:04Z in `/tmp/witchgrid-failure-order.4FBn5r4S`. Formatting, normal and inventory-target strict offline locked Clippy, and 140 Cargo tests (42 opt-in ignored) passed. All six fresh actual-source cases (two ordering differences, two reached-refusal controls, one guarded overflow and one whole successful measurement) and all 30 inherited runner invocations passed. The 198-path manifest `bf5a1ff972f869342c494c2202551a71c1508431a5aa723b25048868ae90b9c3` verified before/after, preserving 195 inherited paths except the additive test declaration; documentation hashes passed. Private HOME/data/declarations, pinned compiler, offline cache and fakes only; no sandbox failures. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-failure-order-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-failure-order-maintainer.rc) · [Cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md). This supersedes the pending characterization verification above. The observed row-order discrepancy remains the next bounded implementation correction.

### Ordered supplied-input composition correction

Gate 3 partial. The [additive corrected composition](PROGRESS.md#fixture-only-ordered-decision-membership-and-arithmetic-composition) completes each selected row's fallible decision, supplied membership, shared original-index claiming, checked accumulation and service total before the next decision. The six existing actual-source cases and all 11 inherited binary composition cases qualify the corrected path through additional assertions; the original characterization and inherited assertions are retained. Earlier accumulation or total overflow must prevent later lookup; reached unsupported binary values remain typed refusals. Final other-app/GPU assembly follows successful row arithmetic. See the linked replay result for execution status. Independent maintainer verification pending. General dynamic types, SQL/DB effect ordering, native acquisition and production integration remain open.

Independent maintainer replay of the ordered correction published at `769b37da852d2fc7ef29ad43b62cc77974ff73e6` (starting HEAD `3d275e30`) completed rc0 at 2026-12-19T03:12:48Z in `/tmp/witchgrid-ordered-compose.rBzF57EZ`. Formatting, both strict offline locked Clippy targets, 144 Cargo tests (44 opt-in ignored), six failure-order cases, 11 inherited binary-composition cases and all 31 existing runner invocations passed. The 199-path manifest `4bcf4cfde91e1023edc7a18f257a74ea00a8b2cc90c668e08d5d32ca8f7a270a` verified before/after, and documentation hashes passed. Two Rust-only controls cover service-total overflow precedence and delayed final GPU residual arithmetic. This supersedes the pending verification above. Dynamic nonstring behavior and SQL/native effects remain open. [Maintainer log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ordered-compose-maintainer.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-ordered-compose-maintainer.rc).

### Supplied measurement persistence and effect inventory

Gate 3 partial. The [source-grounded inventory](MEASUREMENT_EFFECTS.md) identifies the first missing fallible effect at VRAM JSON/timestamp persistence between successful per-GPU accumulation and checked service total. Three actual-source fake-dependency cases assert the write payload and order, successful full measurement, failed write and successful write preceding total overflow. Fingerprinting and the shared-server member query remain supplied successful values in Rust. Next gate is the bounded fixture-only write callback; independent characterization replay pending. No new implementation or production/storage qualification.

Independent maintainer replay of the characterization at `3ed852112b0540f550a2247e0305f545991feada` completed rc0 at 2026-12-19T03:47:27Z in `/tmp/witchgrid-effect-inventory.wuVu3wEH` via `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-effect-inventory-replay.sh`. All three actual-source cases passed; the 199-input manifest `4bcf4cfde91e1023edc7a18f257a74ea00a8b2cc90c668e08d5d32ca8f7a270a` verified. There were no Rust changes or Cargo tests for that characterization milestone. This supersedes its pending verification status.

## Fixture-only fallible measurement write callback

Gate 3 partial · starting HEAD `3ed852112b0540f550a2247e0305f545991feada`. The additive `compose_ordered_inventory_with_write` boundary in [binary composition](src/inventory/binary_compose.rs) takes a supplied fallible callback with the original filtered query index, compact first-claim-order GPU JSON, measurement timestamp and row ID. Successful accumulation precedes the callback, including `{}` for an empty map; the checked total follows successful completion. Accumulation and total errors retain their existing query/app/key indices. A write refusal preserves the original query index and callback error and stops subsequent work. Completed fake writes remain observable on later failures. The existing pure ordered entry uses a no-op callback and the batched entry remains available. Fingerprints and member results remain supplied, and lazy per-row fingerprint, server member query and member fingerprint effects are the next gap. SQL selection, actual durability, native acquisition, dynamic/parser compatibility, platform/live qualification and production integration remain open.

The [write callback tests](tests/inventory/write_callback.rs) and [additive source runner](tests/run_write_callback_source.py) compare the three prior source effects and a same-GPU overflow before a write, retaining all inherited assertions. Replay artifacts are in `target/witchgrid-write-callback/` (replay.sh, replay.log, replay.rc, result.md). Independent maintainer verification of this implementation is pending.

Independent maintainer replay of the measurement write callback at `8b54fd4c1f1a51bcc619a5e4d25a907a133c8ff0` completed rc0 at 2026-12-19T04:26:07Z in `/tmp/witchgrid-write-callback.AZGqrz0Q` via `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-write-callback-replay.sh`. Formatting, strict offline locked Clippy (default and inventory), 146 Cargo tests (45 ignored), four actual-source write cases and the original filtered query-index precedence control, and 31 inherited runners passed. The 202-input manifest `4a76e246764aa1aeea0d1a045de222114346d5fa0e461490a335816f97757e4e` verified; 197 of 200 inherited inputs were byte identical, with three reviewed edits and two additions. This supersedes the pending write callback verification above.

## Fixture-only fallible per-row fingerprint callback

Gate 3 partial · starting HEAD `8b54fd4c1f1a51bcc619a5e4d25a907a133c8ff0`. The additive `compose_ordered_inventory_with_fingerprint` boundary in [binary composition](src/inventory/binary_compose.rs) calls a supplied fallible row fingerprint after successful per-GPU accumulation, write callback and checked service total, before the next selected row decision. It receives the original filtered query index, row metadata and stored profile JSON, and returns the fingerprint used for projection. A failure reports that index and the supplied error, stops subsequent work and leaves completed fake writes observable. The original pure and write entry points remain available with their supplied successful fingerprints.

The [six fixture cases](tests/inventory/fingerprint_callback.rs) and [actual-source runner](tests/run_fingerprint_callback_source.py) exercise complete success, first and later fingerprint failures, write failure, total overflow after a write, and accumulation overflow before a write. A filtered-out member and a selected PID-guarded row exercise the original query indices. The source runner extracts unchanged checksum-pinned v0.9.7 `measure_services`, `row_profile_fp`, `parse_or_null`, and other inherited helper bodies, injecting only fake dependencies and sentinel profile fingerprints. The server member query and member fingerprints are asserted separately in the source trace and remain pre-supplied in Rust. General parsed-value/type compatibility, actual fingerprint computation, lazy server member query/member fingerprint effects, SQL selection and persistence/readback, native acquisition and production integration remain open.

Replay artifacts are in `target/witchgrid-fingerprint-callback/` (replay.sh, replay.log, replay.rc, result.md). Independent maintainer verification of this milestone remains pending.

Independent maintainer replay of the fingerprint callback published at `0c7bac4930d80ec1943b81af69dc337fa9eeebbc` (starting HEAD `8b54fd4c1`) completed rc0 at 2026-12-19T05:35:52Z in `/tmp/witchgrid-fingerprint-callback.6m6GZhy3` via `bash /home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-callback-replay.sh`. Formatting, strict offline locked Clippy (normal and inventory), 147 Cargo tests (46 ignored), six actual-source fingerprint cases, four write cases and 31 earlier runner invocations passed (33 direct invocations). The 204-input manifest `0ea8295dc2dcf7d60a78e7407249efc8def91325bc112e474a6d98cd87d1c4e2` verified before/after; 199 of 202 inherited inputs were unchanged, with three reviewed edits and two additions. Documentation hashes and append-only prefixes verified. Private HOME/data/declarations/compiler/offline registry/target and fakes were used. The trial merge against main `bf54c6156` was clean; merged runtime untested. This supersedes the pending fingerprint verification above. [Maintainer cursor](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-rust-replacement-cursor.md) · [Replay log](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-callback-maintainer-replay.log) · [Exit status](/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-fingerprint-callback-maintainer.rc).

## Fixture-only lazy server member effects

Gate 3 partial · starting HEAD `0c7bac4930d80ec1943b81af69dc337fa9eeebbc`. The additive `compose_ordered_inventory_with_members` boundary in [binary composition](src/inventory/binary_compose.rs) invokes a supplied fallible query only for an eligible exact-server row, after accumulation, fake write, total and row fingerprint. The callback receives the original filtered query index and supplied nullable share key. Each returned member is fingerprinted in its supplied result order, retaining the query and member indices on refusal. Successful returned profiles and fingerprints replace the pre-supplied member values. A refusal ends the loop immediately; earlier completed fake writes remain observable. The pure, write and row-fingerprint entry points remain available.

The [nine new fixture cases](tests/inventory/member_effects.rs) exercise full success (including null, JSON null and malformed member profile text), empty results with a null key, nonserver roles, filtered and guarded rows, query and first/later member-fingerprint refusal, and preceding accumulation/write/total/row-fingerprint failures. The [additive source runner](tests/run_member_effects_source.py) uses the inherited pinned extraction of unchanged v0.9.7 functions with fake query and sentinel fingerprint dependencies, comparing entire successful measurements and ordered failure/effect prefixes. The member callback represents the whole `row_profile_fp` operation, including the supplied parse outcome; the source sentinel is reached only for successful nonnull parsed values in this corpus. General parser/dynamic fingerprint equivalence, actual SQL member filtering/order and DB persistence/readback/concurrency, native acquisition and production integration remain open. Fake writes do not establish durability.

Replay artifacts are under `target/witchgrid-member-effects/` (replay.sh, replay.log, replay.rc, result.md). Independent maintainer review and execution remain pending. After review, the smallest next integration stage is isolated SQL row/member selection and write/readback qualification against private fixture databases, with downstream failures and concurrency still separately qualified. Gate 3 remains partial.

Author replay completed rc0 at 2026-12-19T06:15:57Z via `bash rust-agent/target/witchgrid-member-effects/replay.sh` in `/tmp/witchgrid-member-effects.pdNuSFJo`. Formatting, both strict offline locked Clippy targets, 148 Cargo tests (47 ignored), all 33 inherited direct runner invocations and nine new actual-source cases passed (two full successful measurements and seven refusal prefixes). The success corpus retains duplicate member profile values in supplied query order; the later refusal stops before the trailing member. The 206-input pre/post manifest `0a51537c63baa0dcb2eaf2a3a515651cbb95c6510a75dcb95f2b49a7a20cd7fb` matched byte-for-byte, with 202 of the 204 baseline inputs preserved and two reviewed edits plus two additions. All three historical document prefixes, replay-time documentation hashes and tracked non-Rust source inputs verified. Private HOME/data/declarations/compiler/offline registry/target and fakes only. No sandbox denial occurred. [Replay](target/witchgrid-member-effects/replay.log) · [Exit status](target/witchgrid-member-effects/replay.rc) · [Result](target/witchgrid-member-effects/result.md). Independent maintainer review remains pending. The smallest next integration stage is private fixture SQL member selection, share-key binding and result-order qualification with supplied fingerprints; actual persistence/readback and concurrency remain subsequent gates.

Independent maintainer replay of the fixture-only lazy server member effects at
`fbf7f869a161bff3505d44591873bbee10517163` completed rc 0 on
2026-12-19T06:41:04Z (cursor: witchgrid-rust-replacement-cursor.md).
Private HOME/data/declarations/compiler/offline registry/target replay passed
format, both locked offline Clippy checks, 148 tests (47 ignored), and all
34 direct actual-source runner invocations, including nine member-effects cases.
cargo_rc=0, totals_rc=0, validation_failures=0. The 206-path input manifest
SHA-256 `0a51537c63baa0dcb2eaf2a3a515651cbb95c6510a75dcb95f2b49a7a20cd7fb`
matched before/after. Of 204 inherited inputs, 202 were preserved, two reviewed
edits and two additions were checked; all three documentation prefixes and
tracked non-Rust source integrity were verified. The independent review checked
lazy query ordering, filtered indices, nullable key, empty results, null/malformed
profiles, duplicate members, earlier failures and completed fake-write prefixes.
Evidence is in the maintainer replay/summary logs and rc file under the cursor's
reviews directory. This supersedes the historical author-pending status of that
slice. Actual member SQL, fingerprint equivalence and persistence remained open
at that review; Gate 3 remains partial.

## Private-fixture SQL member selection

Gate 3 partial · starting HEAD `fbf7f869a161bff3505d44591873bbee10517163`.
The fixture/helper boundary `select_member_rows` in
[binary composition](src/inventory/binary_compose.rs) uses the existing
`rusqlite 0.37.0` dependency and the exact v0.9.7 SQL in
`agent/services.hml:1244–1252`. It binds a nullable share key, selects exact
running member roles, preserves ascending profile result order and returns
nullable profile JSON unchanged. Source schema declarations in lines 81–156
specify TEXT affinity, nonnull profile/state, nullable key/role/profile JSON
and default BINARY collation. Equal profiles have no specified relative order.

The [fixture cases](tests/fixtures/inventory_member_sql_cases.json),
[Rust checks](tests/inventory/member_sql.rs) and
[actual-source runner](tests/run_member_sql_source.py) exercise selection and
composition with supplied sentinel fingerprints. The test schema models only
the five relevant columns; Rust uses an in-memory connection, and Python
creates a private file which the compiled unchanged measurement loop queries
through actual Hemlock SQLite in read-only mode. The clock, main row query,
process dependencies and measurement writes remain supplied effects. The
Hemlock v2.16.0 SQLite module (commit
`c139c6c186002dbcd40616a5e24e729c6679e30c`, SHA-256
`9754803c414a73df381461d10d65b1eac739fc5a4c4300ce00804de102cdb36f`)
matches the installed module byte-for-byte. A private compiled capability
probe returned SQLite 3.37.2, nullable profile text for a quoted key and no
rows for a NULL binding. The module's `bind_value` binds strings with
`sqlite3_bind_text` and nulls with `sqlite3_bind_null`; `get_column_value`
returns SQL NULL and TEXT via the SQLite column API. The replay pins the
module, compiler, runtime and extracted source.

The corpus covers quoted and nonmatching keys, SQL NULL and empty keys,
case/prefix distinctions, excluded status/role values, malformed, empty,
JSON-null and SQL-null profile text, exact whitespace, binary profile order,
and duplicate names and rows. Equal-profile comparisons first check ascending
ordering and then compare the rows within ties as multisets. The Rust callback
observes its own exact result order. General parser/fingerprint equivalence,
arbitrary SQLite storage classes or embedded-NUL text, SQL main selection,
actual writes/readback and migrations/concurrency remain unqualified. There
is no production DB or HTTP wiring; native acquisition and other replacement
gates remain open. Independent maintainer review is pending.

Replay artifacts: `target/witchgrid-member-sql/` (replay.sh, replay.log,
replay.rc, result.md).

Author replay completed rc 0 at 2026-12-19T07:18:39Z in
`/tmp/witchgrid-member-sql.KWnCbhSI`. Formatting, default and inventory
strict offline locked Clippy, all 149 Cargo tests (48 ignored), all 34 inherited
direct source-runner invocations and eight new actual Hemlock SQL oracle cases
passed (35 direct invocations). Hemlock, Rust and Python report SQLite 3.37.2.
The source file fixture was opened read-only and its database hash matched
before/after. `cargo_rc=0 totals_rc=0 validation_failures=0`; no sandbox denial
was observed. The 209-input pre/post manifest SHA-256
`d585ec8476bd5528feaf1ec0d771793fc498b92486a0948b6da06085333574bf`
matched exactly. The 206-input starting manifest from the independent replay
was verified, with 204 byte-identical files, two additive edits and three
additions. Three historical document prefixes and replay-time hashes,
tracked non-Rust source integrity and Git diff whitespace checks passed.
[Replay](target/witchgrid-member-sql/replay.log) ·
[Exit status](target/witchgrid-member-sql/replay.rc) ·
[Result](target/witchgrid-member-sql/result.md).

Prior independent member-effects evidence is recorded in
`/home/nbeerbower/.egirl/personas/oxana/reviews/witchgrid-member-effects-maintainer-{summary.log,replay.log,rc}`
(the exit file is `witchgrid-member-effects-maintainer.rc`). The cursor records
the clean trial merge of the earlier committed baseline against fetched main
`bf54c6156`; merged runtime remains untested. This SQL milestone still awaits
independent maintainer review. The smallest subsequent gate after that review
is private-fixture main measurement SQL row selection and returned-row
qualification, keeping writes and fingerprints supplied. Gate 3 remains partial.

## Private-fixture main measurement SQL selection

Gate 3 partial · starting HEAD `1997ffe451ecc0e3cc6b2e57eb08d2acf5c7bffc`.
The additive `inventory::main_sql::select_main_rows` helper uses the v0.9.7
`services.hml:1208–1213` SELECT with an empty binding list and SQLite's own
clock. The private fixture retains the selected schema affinities and
nullability from `services.hml:81–156`; the primary-key TEXT ID can be NULL in
an ordinary SQLite rowid table. The twelve returned fields preserve raw
nullable text and i64 INTEGER values, including nullable elapsed seconds.
No secondary tie ordering is imposed. The actual pinned Hemlock SQLite query
observes independently bracketed clock values, and Rust evaluates its own
query on the same private file with a read-only handle.

The new oracle checks running/stopped selection, exact member exclusion,
other/null roles, descending started_at groups, duplicate rows, malformed
and nullable JSON text, NULL/malformed stopped/start time effects, coalesce,
UTC offset and fractional seconds, stored `now`, future and ancient dates.
Elapsed times are validated against known base epochs and each execution's
actual SQLite clock bracket; the two elapsed values in one row must infer
the same instant when both bases are static. Equal-time groups compare as
multisets. A separate dynamic REAL PID fixture characterizes Hemlock's
dynamic return and the typed Rust refusal. Full dynamic storage classes,
embedded-NUL text, other SQLite time formats/boundaries and conversion to
downstream narrower typed fields remain unqualified. Fingerprint, write,
process, and all later effects remain supplied; no production wiring or
actual persistence, migration, concurrency, native acquisition or product
integration qualification. Independent review pending.

Replay artifacts: `target/witchgrid-main-sql/` (replay.sh, replay.log,
replay.rc, result.md).

Author replay completed rc 0 at 2026-12-19T08:30:33Z using private HOME,
data, declarations, compiler, offline registry and target in
`/tmp/witchgrid-main-sql.li8HBpDD`. `cargo fmt --check`,
`cargo clippy --offline --locked -- -D warnings`,
`cargo clippy --offline --locked --test inventory -- -D warnings` and
`cargo test --offline --locked --no-fail-fast` passed (150 passed, 49 ignored).
All 35 inherited direct source-runner invocations and 127 inherited grep
assertions were retained verbatim. All 36 direct source invocations passed,
including the main SQL oracle (16 selected rows, six exclusions, empty
result and one deliberate REAL-PID refusal). The source, Rust and fixture
creator reported SQLite 3.37.2. The three file databases were byte-identical
before and after both read-only queries. The qualified `started_at` column
is NOT NULL, and invalid start text can yield NULL elapsed values.

A separate focused replay delayed the Rust test executable by two seconds
without changing either query. The actual source clock bracket was
`1797669014..=1797669014` and Rust's was `1797669016..=1797669016`. The
qualified row comparison and file hashes still passed, demonstrating that
separately executed queries need not share a second. See
`target/witchgrid-main-sql/main-sql-cross-second.log`.

Starting 209-input manifest SHA-256
`d585ec8476bd5528feaf1ec0d771793fc498b92486a0948b6da06085333574bf`
matched the Oxana reference. 207 inputs are byte-identical, two module
registrations are exact additions and four files are new. The replay-time
213-input pre/post manifest SHA-256
`ff88b3be9e737e776dfd6f5f9bb440699c6f3b97bb4fbcc31150d44e5f17c35f`
matched. Historical document prefixes, replay-time document hashes, non-Rust
tracked source integrity and Git whitespace checks passed.
`cargo_rc=0 totals_rc=0 validation_failures=0`. No sandbox denial was observed.
[Replay](target/witchgrid-main-sql/replay.log) ·
[Exit status](target/witchgrid-main-sql/replay.rc) ·
[Result](target/witchgrid-main-sql/result.md).

Independent maintainer review and replay of this milestone are the immediate
next gate. After that, private-fixture VRAM write/readback qualification is
the next bounded technical gap (including persistence before later failure).
Gate 3 remains partial.

## Private-fixture VRAM storage

Gate 3 partial · starting HEAD `4c0b979321620d86b02cb5272cd8a69cf18f239b`.
The additive `inventory::vram_storage` helper executes the unchanged
`services.hml:1232–1233` UPDATE, binding compact encounter-order JSON, SQLite
datetime text and service ID in that order. The existing ordered composition
callback is preserved. The source oracle executes the pinned complete
`measure_services` with actual Hemlock SQLite imports and supplied process,
GPU and fingerprint effects. Reopened private files exercise the exact
`services.hml:1330–1332` persisted VRAM expressions, including a per-row
checked-total failure, using separate oracle and Rust databases. The gate
covers successful multiple writes (including `{}`), excluded and skipped
rows, earlier/current writes before a later total overflow, a trigger-aborted
UPDATE, and accumulation overflow before an attempted write.

The typed boundary is non-null unique NUL-free TEXT IDs, signed i32 app
inputs, distinct start times, SQL TEXT/NULL VRAM columns, SQL NULL or JSON
null and unique canonical nonnegative decimal i32 GPU keys with i32 values.
Readback preserves JSON encounter order for checked totals. Other dynamic
SQLite classes, malformed or arbitrary JSON, duplicate keys, embedded NUL,
coercions, full `list_services` selection/projection/failure propagation,
transaction modes, concurrency, crash/power-loss durability and migrations
remain unqualified. Only ordinary autocommit file close/reopen is tested.
No production wiring or native acquisition is added. Independent review
pending. Replay evidence under `target/witchgrid-vram-storage/`.

Author replay completed 2026-12-19T09:43:51Z with rc 0 in private scratch
`/tmp/witchgrid-vram-storage.SFp6NUB1`. Formatting, both strict offline
locked Clippy commands, full Cargo regression (151 passed, 50 ignored)
and all 37 pinned source invocations passed, retaining the 36 inherited
invocations and 130 inherited grep assertions. SQLite 3.37.2 reported by
all three implementations. The four storage cases matched after reopening
separate files: three successful updates, including `{}`; earlier and
current updates persisted on total overflow (readback also overflowed);
only the earlier update persisted on SQL trigger ABORT and accumulation
overflow. All excluded/skipped rows and non-VRAM columns matched their
initial snapshots. Starting manifest (213 inputs) matched the independent
reference `ff88b3be9e737e776dfd6f5f9bb440699c6f3b97bb4fbcc31150d44e5f17c35f`.
Replay pre/post 217-input manifest matched
`d220de1cf33b65ff04f9f3d6d7381c09e870f86fb0f6095a99651ae52030ac0b`.
Historical document prefixes, replay-time document hashes, tracked non-Rust
source integrity and Git whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. No sandbox denial observed. [Replay](target/witchgrid-vram-storage/replay.log) ·
[Exit status](target/witchgrid-vram-storage/replay.rc) ·
[Result](target/witchgrid-vram-storage/result.md).
Independent maintainer review and replay of this storage qualification are
the immediate next gate. Gate 3 remains partial.

## Private-fixture listing storage

Gate 3 partial · starting HEAD `26d5ad25f955466f58233c2e9bd60a035b628712`.
The additive `inventory::listing_storage` helper selects the eighteen fields
from the pinned v0.9.7 `services.hml:1274–1349` listing using actual SQLite.
The supplied effects run in source order: agent PID after selection,
stopped-row lingering decision before projection, process liveness only for
non-stopping rows, row fingerprint before the qualified persisted VRAM
projection, and supplied null shared_view after the completed entry. The
listing returns an error on a checked-total overflow without returning a
partial list. The new oracle runs the complete unchanged pinned listing
with actual SQLite and supplied effects against separate private reopened
files. The typed boundary is documented in the helper: unique non-null
NUL-free text IDs, ordinary NUL-free TEXT/NULL columns, i32 PID/port/version,
distinct starts and nullable INTEGER elapsed seconds, SQL NULL/empty text/
JSON null/nonnegative i32 GPU arrays, simple profile objects with
absent/null/string binary, and the inherited typed VRAM map boundary.
Arbitrary dynamic SQLite storage/JSON, general parser acceptance, tied starts,
non-null shared views, fingerprint computation, native liveness/lingering,
HTTP and production integration remain unqualified. Independent review
pending. Replay artifacts under `target/witchgrid-listing-storage/`.

Author replay completed 2026-12-19T10:58:34Z with rc 0 in private scratch
`/tmp/witchgrid-listing-storage.19MkCdvN`. Formatting, both strict offline
locked Clippy commands, full Cargo regression (152 passed, 51 ignored),
all 38 pinned actual-source invocations and 136 grep assertions passed,
retaining all 37 inherited invocations and 133 inherited assertions.
The three listing cases matched on separate reopened files (SQLite 3.37.2):
five successful projections in order (one stopped row skipped, three
excluded states), later-row checked-total overflow before cancellation
with no returned list or subsequent effects, and empty selection.
SQL NULL, JSON null, empty and nonempty maps, stopping state/stopped_at,
and supplied effect order matched. Listing read-only file hashes and
all non-VRAM/skipped/excluded snapshots passed. Starting 217-input
manifest matched the independent reference
`d220de1cf33b65ff04f9f3d6d7381c09e870f86fb0f6095a99651ae52030ac0b`.
Replay 221-input pre/post manifests matched
`dd532fb014b0544e644c7f1749fef2c68db6fd38a9994820f66937f628f9ccb7`.
Historical doc prefixes, replay-time doc hashes, non-Rust tracked source
integrity and Git whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. No sandbox denial observed. Initial replay rc 1
had only a module-registration rustfmt ordering failure; preserved in
`target/witchgrid-listing-storage/attempt1/`, then corrected and rerun.
[Replay](target/witchgrid-listing-storage/replay.log) ·
[Exit status](target/witchgrid-listing-storage/replay.rc) ·
[Result](target/witchgrid-listing-storage/result.md).
Independent maintainer review and replay of this listing integration are
the immediate next gate. Gate 3 remains partial.

## Private-fixture supplied listing shared views

Gate 3 partial. Starting HEAD `38f6e2f2aeaceaa5cc11eaee98386713188b0e2c`.
Extend the existing listing helper with supplied typed null/server/member views.
The pinned actual `services.hml:1274–1349` caller projects the full supplied
view, overriding member alive with agent PID equality and a true supplied
server_alive, even if the supplied lingering decision marked a row stopping.
Skipped stopped rows have no projection or later effects. Server views retain
ordinary liveness, and null views omit the shared field. The supplied callback
runs after fingerprint and successful VRAM total projection. Actual
shared_view SQL/discovery, fingerprint computation and native/HTTP integration
remain outside this fixture-only slice. Independent review pending.
Replay evidence under `target/witchgrid-listing-shared/`.

Author replay finished 2026-12-19T12:02:45Z, rc 0, from private scratch
`/tmp/witchgrid-listing-shared.5rr8wI5h`. `cargo fmt --check`, both strict
locked offline Clippy commands, and `cargo test --offline --locked
--no-fail-fast` (153 passed, 52 ignored) passed. All 39 actual-source
invocations and 139 replay assertions passed, including the inherited 38/136.
The new explicitly executed ignored test matches 13 ordered projections in
both agent-process-alive cases and a later VRAM-total overflow without a
returned list, without its shared callback or any trailing row effects.
Full callback traces, view values, null omission, stopped/failed handling,
and separate reopened read-only SQLite file hashes and row snapshots match.
The 221-input starting manifest matched
`dd532fb014b0544e644c7f1749fef2c68db6fd38a9994820f66937f628f9ccb7`;
225-input replay pre/post manifests matched
`da1a7e9db08300c42ca9378059e62783ed35064c3c8e288deba4909e0c7f89db`.
Historical document prefixes, replay-time document hashes, tracked non-Rust
integrity and Git whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. No sandbox denial observed. The initial replay
precheck failed on historical input enumeration and was corrected; log/rc
preserved under `target/witchgrid-listing-shared/attempt1/`.
[Replay](target/witchgrid-listing-shared/replay.log) ·
[Exit status](target/witchgrid-listing-shared/replay.rc) ·
[Result](target/witchgrid-listing-shared/result.md).
Independent review and replay pending. Gate 3 remains partial. The next
integration gate is private-fixture actual shared_view SQL/discovery using
supplied adapter and liveness effects.

## Private-fixture shared member discovery

Gate 3 partial · starting HEAD `2b2aa98b51a1c72e43f71ee357ce95daed342f9b`.
The additive [member helper](src/inventory/shared_member.rs) implements the
null guard and v0.9.7 `shared_view` member branch (2118, 2154–2169), using its
exact nullable-key SQL selection of the newest eligible running/failed
server. Supplied typed parse, adapter-path, alias and liveness effects follow
source order. Adapter acquisition/path failure is swallowed with earlier
paths retained, liveness runs only for a selected running server, and alias
and liveness refusals escape through the new helper's error type. The existing
listing callback contract is intact. Exact server role is outside the helper.
The [oracle](tests/run_shared_member_source.py) extracts the entire unchanged
2117–2170 function and executes the null/member branches with actual read-only
Hemlock SQLite. Fourteen fixtures cover nullable/quoted/mismatched keys,
newest failed versus older running, excluded states/roles, ordered and partial
adapter paths, alias/liveness/SQL refusals and both liveness outcomes. Distinct
TEXT starts, typed nullable profile metadata and supplied effects bound this
qualification. Tied timestamps, dynamic fields and native discovery remain
unqualified. [Replay](target/witchgrid-shared-member-discovery/replay.log) ·
[Exit status](target/witchgrid-shared-member-discovery/replay.rc) ·
[Result](target/witchgrid-shared-member-discovery/result.md). Independent
review and replay pending. The next bounded stage after review is separate
private-fixture server-role aggregation.

Author replay completed 2026-12-19T13:15:07Z, rc 0, private scratch
`/tmp/witchgrid-shared-member-discovery.EjWk9MMX`. Formatting, both strict
locked offline Clippy targets and Cargo tests passed (154 passed, 53 ignored).
All 40 actual-source invocations and 142 assertions passed, including all
39 inherited invocations/139 assertions and explicit execution of the new
14-case oracle. Exact SQL and bound arguments, callback traces, views and
refusal prefixes matched; separate reopened read-only SQLite hashes and row/
schema snapshots matched. The verified 225-input starting manifest is
`da1a7e9db08300c42ca9378059e62783ed35064c3c8e288deba4909e0c7f89db`.
The 230-input replay pre/post manifests match
`eeceb400344d94749ea5b635453c758510cca1b0509f6d9eb0ddedb27bb41367`.
Historical document prefixes, replay-time document hashes and tracked non-Rust
integrity passed. This evidence is appended after the replay-time document
snapshot. `cargo_rc=0 totals_rc=0 validation_failures=0`. Independent review
pending. Gate 3 remains partial.

## Private-fixture shared server aggregation

Gate 3 partial · starting HEAD `96cf57cb8146775693371187cdab88fd7c433a46`.
The additive [server helper](src/inventory/shared_server.rs) implements
v0.9.7 `shared_view` server-role aggregation (2119–2152). It executes the
two exact member SELECTs with nullable key binding, preserving distinct
start-ordered member names and the second query's SQLite result order for
supplied member effects. Both queries materialize before the member parse
loop. Slot failure or checked i32 addition overflow skips the context
effect and preserves the earlier total; context refusal retains the new
slot total. Later members continue, and context is the maximum starting
at zero. Supplied parse refusal and SQL errors escape. Typed absent/null
metadata and adapters use source defaults. Synthetic negative and extreme
integer returns and null parse outcomes exercise aggregation of supplied
effects; native parse/slot/context implementations remain unqualified.
Qualification covers the private read-only SQLite schema, TEXT/NULL keys
and profile data, non-null TEXT member names, i32 ports/metadata/effects
and distinct TEXT starts. Equal starts, arbitrary dynamic values, alternate
unordered SQLite query plans, concurrent mutation, native discovery and
listing/HTTP integration remain outside the measured boundary.

Author replay completed 2026-12-19T14:30:25Z, rc 0, private scratch
`/tmp/witchgrid-shared-server.PmO9m6M5`. Formatting, both strict locked
offline Clippy targets and Cargo tests passed (155 passed, 54 ignored).
All 41 pinned actual-source invocations and 145 assertions passed; all 40
inherited invocations/142 assertions and source pins retained. The full
unchanged `shared_view` 2117–2170 oracle matched 12 cases, including exact
query/binding/effect traces, null/empty/quoted/mismatched keys, excluded
roles/states, ordered projections, partial accumulation, overflow and
underflow continuation, both SQL failure stages and supplied parse refusal.
Separate reopened read-only SQLite hashes and schema/row snapshots matched.
The 230-input starting manifest matched
`eeceb400344d94749ea5b635453c758510cca1b0509f6d9eb0ddedb27bb41367`;
235-input replay pre/post manifests matched
`3ad7e21c500aa59f3491eba235d477424e218bbaf476f777d66763fcc62dafd4`.
Historical document prefixes, replay-time doc hashes, tracked non-Rust
integrity and Git whitespace checks passed.
`cargo_rc=0 totals_rc=0 validation_failures=0`. The first replay rc 1
was isolated to the supplied Hemlock effect wrapper and its dependent
assertions; saved under `target/witchgrid-shared-server/attempt1/`. The
corrected wrapper uses optional field access, i32 returns and trace value
snapshots to avoid repeated object references. No sandbox denial observed.
[Replay](target/witchgrid-shared-server/replay.log) ·
[Exit status](target/witchgrid-shared-server/replay.rc) ·
[Result](target/witchgrid-shared-server/result.md).
Independent maintainer diff review and replay are pending. Gate 3 remains
partial; this is the immediate next bounded gate.

## Private-fixture member capacity interpretation

Gate 3 partial. v0.9.7 `agent/lora_share.hml:195–211`, `member_slots` and
`member_ctx_per_slot`, have pure typed Rust implementations for nullable or
absent intent and missing/null or signed-i32 fields. Slots must be >= 1;
context may be signed, including zero. Context is required before slot
validation. Checked i32 addition occurs before subtraction and truncating
integer division. No general dynamic conversion, native aggregation wiring,
SQL, discovery, HTTP or spawn integration is qualified. Independent review
pending.

Author replay rc 0: 34 pinned source cases matched both helper results and
errors, 42 actual-source invocations/148 assertions passed (41/145 inherited),
156 Cargo tests passed/55 ignored, fmt and both strict offline locked Clippy
runs passed. Starting 235-input manifest and matching 239-input replay pre/post
manifests verified. [Result](target/witchgrid-member-capacity/result.md).
Independent review pending.

## Private-fixture shared server capacity composition

Gate 3 partial. The typed-intent entry point in
[shared_server.rs](src/inventory/shared_server.rs) composes the pure
`member_slots` and `member_ctx_per_slot` helpers with the previously
qualified server-role SQL selection and checked accumulation. The supplied
parse effect and existing supplied-capacity interface remain available.
Qualification is bounded to the existing read-only typed SQLite fixture,
nullable i32 intent fields and typed metadata. General dynamic conversion,
native discovery, HTTP and spawn integration remain open.
[Combined oracle](tests/run_capacity_compose_source.py) executes the
unchanged pinned capacity and shared_view fragments together. Independent
review pending.

Author replay rc 0, 14 combined cases passed against both unchanged
v0.9.7 source fragments. Read-only storage, nullable fields, lazy parse
order and checked capacity arithmetic matched within the typed boundary.
All 43 source invocations/151 assertions passed (42/148 inherited).
[Result](target/witchgrid-capacity-compose/result.md).
Author evidence pending independent review.

## Independent shared server capacity publication (2026-12-19)

The replacement cursor records independent replay rc 0 and publication of
`d0c550beb9e3f0b74fce2f35d09b3c117aea3ec4`. All 43 source invocations/151
assertions, 157 Cargo tests (56 ignored), strict offline Clippy and formatting,
storage and integrity checks passed. The 243-input manifests matched
`51ca802b6f2746acb6e6e4ffe21aa4461d15ad1820eb2828a0ad78162766b65c`.

## Private-fixture typed server listing composition

The additive listing entry point uses the qualified typed server aggregation
at the existing shared projection position, after VRAM validation. Member
and null-role rows retain the supplied view callback. The existing listing
entry point remains available. Parse and aggregation query errors terminate
the listing with row identity. Gate 3 remains partial, within the existing
typed private-fixture boundaries. Author validation and independent review
pending.

Author replay rc 0: six combined pinned source cases matched complete
listing output, lazy effects, error prefixes and storage immutability.
All 44 source invocations/154 assertions passed (43/151 inherited);
158 Cargo tests passed/57 ignored, formatting and strict offline locked
Clippy passed. [Result](target/witchgrid-list-compose/result.md).
Independent review pending.

## Independent typed server listing publication (2026-12-19)

The replacement cursor records independent replay rc 0 and publication of
`f587bb2037ce56e513d3a42e8ebc59bc3c442f86`. All 44 actual-source
invocations/154 assertions, 158 Cargo tests (57 ignored), formatting,
strict locked offline default/inventory Clippy and storage/integrity
checks passed. The 246-input pre/post manifests matched
`e87cbbfe8f19a4dc6a6bcf92a8ce7a04237f537138407ede94418b067d365c85`.
Merged runtime remains unverified.

## Private-fixture typed server and member listing composition

The additive combined listing entry point dispatches to qualified typed
server aggregation and member discovery at the existing lazy shared-view
projection after VRAM validation. Null-role rows bypass discovery.
Member SQL, liveness and alias errors retain row identity and the original
supplied error type. Server parse and member effects remain supplied,
including caught adapter acquisition/path refusals. Existing listing
interfaces and the qualified typed input bounds apply. Gate 3 partial.
Author validation and independent review pending.

Author replay rc 0, eight combined cases against the unchanged pinned
list_services/shared_view/capacity bodies. Complete listing, group/alias/
adapter projection, null-role and stopped-row laziness, latest failed
server, absent server, liveness and alias refusal, member VRAM precedence,
server parse refusal and empty selection matched. Separate reopened
read-only database hashes and schema/row snapshots matched.
45 source invocations/157 assertions passed (44/154 inherited);
159 Cargo tests passed/58 ignored; formatting and both strict locked
offline Clippy targets passed. [Result](target/witchgrid-list-member/result.md).
Independent review pending.

## Independent typed server and member listing publication (2026-12-19)

The replacement cursor records independent replay rc 0 and publication of
`8b52cfddadcf5fdf74de1565b5a5d5a3750611e2`. All 45 actual-source
invocations/157 assertions, 159 Cargo tests (58 ignored), formatting,
strict locked offline default/inventory Clippy, storage and integrity checks
passed. The 249-input pre/post manifests matched
`5ee931c2a9f69841ecfdbcdf628563f76cd02e4848534cf900366a45d64fb555`.
Merged runtime remains unverified.

## Private-fixture fallible stopped-row listing composition

Gate 3 partial. The additive `list_services_with_binary_lingering` entry
point invokes the qualified stopped-row binary decision at lazy listing
selection, before GPU pins, projection binary, liveness, fingerprint,
VRAM and shared discovery. All prior listing interfaces remain available.
The typed refusal retains row identity and the original `NonStringBinary`;
non-member stopped-row ages must fit i32 or be null, with a checked
conversion refusal outside this boundary. Member guards precede age
conversion. Liveness, health, fingerprints and profile parsing remain
supplied. General dynamic values and native integration remain open.

Author replay rc 0 at 2026-12-19T18:53:43Z. Formatting, strict locked
offline default/inventory Clippy and full locked offline Cargo suite
(160 passed, 59 ignored) passed. All 46 actual-source invocations/160
assertions passed, retaining 45/157 inherited. The 249-input starting
manifest verified; 253-input pre/post manifests matched
`58ae7dd7c3b47c645101748f4a13d3b8abfd4423fe62debacf5276ee8095a688`.
Historical document prefixes, replay-time doc hashes, tracked non-Rust
integrity and whitespace checks passed. `cargo_rc=0 totals_rc=0
validation_failures=0`. Initial replay rc 1 was confined to strict Clippy
unused imports; retained under `target/witchgrid-list-lingering/attempt1/`.
The final replay runs the full Cargo suite and separate source fixtures
concurrently after compiling the inventory test. No sandbox denial observed.
[Replay](target/witchgrid-list-lingering/replay.sh) ·
[Log](target/witchgrid-list-lingering/replay.log) ·
[Exit status](target/witchgrid-list-lingering/replay.rc) ·
[Result](target/witchgrid-list-lingering/result.md).
Author evidence appended after replay-time snapshot. Independent maintainer
diff review and private replay are the immediate next stage. Gate 3 partial.

## Independent stopped-row listing publication (2026-12-19)

The replacement cursor records independent replay rc 0 and publication of
`da52f9d31e1ae0a0d762621237f11fda50d79fa5`. All 46 actual-source
invocations/160 assertions, 160 Cargo tests (59 ignored), formatting,
strict locked offline default/inventory Clippy, storage and integrity checks
passed. The 253-input pre/post manifests matched
`58ae7dd7c3b47c645101748f4a13d3b8abfd4423fe62debacf5276ee8095a688`.
Evidence is in `reviews/witchgrid-list-lingering-maintainer-artifacts/`.
Merged runtime remains unverified. Gate 3 partial.

## Private-fixture fallible row fingerprint listing composition

Gate 3 partial. `list_services_with_fingerprint` adds a supplied fallible
callback at the common listing projection point after stopped-row selection,
GPU pins, projection binary and liveness, before VRAM and typed shared
server/member discovery. Callback refusal retains the original typed error
and row ID, terminates the call and returns no partial listing. Prior public
interfaces retain their infallible callback. All existing fixture bounds
apply. The fingerprint algorithm and native integration remain outside this
slice.

Author replay rc 0 at 2026-12-19T20:01:02Z. Six new pinned-source cases
(2 full-result matches, 4 supplied callback refusal prefixes) and unrefused
source controls demonstrate the effect order, VRAM overflow and shared
projection. Rust-only GPU and projection binary precedence controls passed.
Separate read-only SQLite byte hashes and row/schema snapshots matched.
47 source invocations/163 grep assertions (46/160 inherited), 161 Cargo
tests passed/60 ignored, formatting and strict locked offline default and
inventory Clippy passed. [Result](target/witchgrid-list-fingerprint/result.md).
Independent maintainer review and isolated replay passed at 2026-12-19T20:36:39Z: fmt, strict locked offline default/inventory Clippy, 161 Cargo tests (60 ignored), all 47 source invocations/163 assertions, read-only storage and integrity checks. Evidence: `reviews/witchgrid-list-fingerprint-maintainer-replay.sh` and `reviews/witchgrid-list-fingerprint-maintainer-artifacts/`. Native and merged runtime integration remain unverified.

## Review r31 fixes: member-port paths and framing, CP body/auth order, chunk size, agent_url userinfo (2026-12-21)

- M1: the shared-LoRA member proxy answers 400 for any path that cpp-httplib 0.62.0's `decode_path_component` would change (`lora_share::routed_path` ports it), so `/lora%2Dadapters` and `/v1/chat/completion%73` no longer bypass the 403 or the adapter pin (C11).
- M2: the member-port reader drops consumed bytes, caps a request at head + 64 MiB body + 8 MiB framing, caps chunk extensions + trailers at 64 KiB, and closes a request not read within 300 s.
- M3 (rust-cp): route and `Authorization` are decided before the body; unmatched routes read ≤ 64 KiB (404), protected routes without a passing bearer ≤ 4 MiB for `_auth_token` (401).
- L-chunk (rust-cp): `decode_chunked` refuses sizes above the 64 MiB cap instead of wrapping `size + 2`. L-userinfo (rust-cp difference 34): register refuses `agent_url` userinfo and LAN-checks the connected host.
- Tested: new unit tests for every case, each checked to fail on 9005af3. fmt, clippy `-D warnings`, `gen-dependencies.py --check` pass in both crates; `cargo test` agent 362 passed / 0 failed (61 ignored), CP 150 passed / 0 failed. Oracle runs: see the commit's report.

## Run 31: CI green and independent review (2026-12-21)

- CI [50894018695](https://github.com/Schneewolf-Labs/Witchgrid/actions/runs/50894018695) at 9005af3: every job green (build, rust-agent, rust-cp on linux-x86_64 and macos-arm64; release skipped). origin/main bf54c61 is an ancestor, so this is the merged-tree run (A1, A2).
- Oracle job (A3): `hemlock_parity` shards 1-4 45+34+43+42 = 164/164 OK; `cp_parity` 105 OK (1 skip `McpSdkClient`, needs the SDK venv: A23; 1 expected failure); `inspect_parity` 17/17; `fleet_interop` 14/14; `dashboard_browser` 12/12 non-skipped (A14, A15).
- Local sequential r30 at 8cf3539: `hemlock_parity` 164 OK; fmt, clippy, deps, `cargo test` clean in both crates.
- [Independent review r31](reviews/independent-review-r31.md): 0 critical, 0 high, 3 medium, 6 low, 8 info. Fixed M1 dd2a793, M2 e9784ee, M3 84ac089, #5 16afc2c, #8 6a85840; lows #4, #6, #7, #9 stay open (A22).
- At a7a3638: fmt, clippy `-D warnings`, `gen-dependencies.py --check` clean in both crates; `cargo test` agent 362 / CP 150 passed, 0 failed. Targeted oracles: `hemlock_parity` SharedLora{Join,Proxy,Lifecycle,Handoff}Release 5/5, `cp_parity` Auth Registry 8/8. CI 50901000771 on a7a3638 was still running at commit time.

## Run 33: r31 lows, McpSdkClient in CI, docs review (2026-12-21)

- A22 (r31 lows): #4 header-read timeout 30 s + 1024-connection cap (70b3fb1) with a bounded lingering close, ≤ 4 MiB / 2 s (ba7abf2, cc4fa72; fixes the macOS RST failure in CI 50901372062); #6 incremental CP response parser with a differential test against the old one (189621e); #7 member-port 400 for CR/LF/NUL in a head line or a non-token header name (708e8bf, C11); #9 HF card image authority (cfa79bf, C46). Info #12-#14, #17 fixed; #10, #11, #15, #16 accepted (review Disposition).
- A23: `cp_parity` `McpSdkClient` runs in the CI oracle job against a hash-pinned `mcp` 1.27.2 venv (3f4de9c).
- A21: docs review of the a962e1f truth pass. D1, D9, D11 re-fixed; about 25 stale "open"/"not covered" passages corrected against the tests they cite; C45/C46 added for rust-cp differences 34/35; rust-agent/README.md config text matched to `config.rs`. Links, `PROGRESS.md#` anchors, C-IDs, cited test names and difference numbers checked by script.
- Local at cc4fa72: fmt, clippy `--all-targets -D warnings`, `cargo deny`, `cargo test --locked`, build rc=0 in both crates (agent 74+172+103+6+8+6 passed, 0 failed; CP 120+38 passed, 0 failed).
- CI: 50915360568 (d6162d2) red: cp_parity cancelled at its 40-min job limit; hemlock_parity:4 HistoryPruneRelease timed out on the v0.9.7 oracle side (6/6 local reruns at cc4fa72 rc=0; called a runner-load flake).

## Run 36: CI timeout, green CI on A22/A23 (2026-12-21)

- bdd1094: oracle `cp_parity` timeout 40 -> 60 min (CI config only, no assertion changed).
- CI 50923197384 at bdd1094: every job green. hemlock_parity 42+45+43+34 = 164/164; cp_parity 107 run, 0 skips (McpSdkClient ran), 1 expected failure (C24), 41m37s; inspect 17/17; fleet_interop 14/14; dashboard_browser 12/12; rust-agent/rust-cp linux and macOS arm64 green.

## 2026-12-22: Nina's deviation decisions recorded

- DEVIATIONS.md approval column filled from Nina's decisions (via Juno): every row approved except C21 (already approved 2026-12-15), C23 (split out), C29 (pending Juno) and C39 (deferred, publishing is Nina's call after hardware tests). C25/C28 need a pin test before the PR leaves draft.
- Issues filed: #19-#70, one per reproduced v0.9.7 defect in rust-cp/PARITY.md (C37); #71 llama `extra_flags` deny-list (C10); #72 Rust CP reports its own version (C30).
- C23 split to PR #18 (`oxana/cp-stop-grace`, with `tests/integration/test_cp_stop_grace.py`), reverted here in 56ab3be.
