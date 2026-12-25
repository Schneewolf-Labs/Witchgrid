# Supplied measurement effect order

2026-12-18 · Gate 3 partial · characterization at `769b37da852d2fc7ef29ad43b62cc77974ff73e6`.

Reference is v0.9.7 commit `bf54c615694463ba42e10b794ae2649388003ecb`, `agent/services.hml` (SHA-256 `0fa85c74bdacdcabb5861f55c17d3b31f498673ad8344ad75156781050de4249`). The complete `measure_services` function (1205–1272) has SHA-256 `7adc244be29ce05aeba35138f7e826b0c2cfec551d1e966dd5823d0a2feb7635`. The [source trace runner](tests/run_measurement_effects_source.py) pins each additional extracted fragment and the fingerprint/agent source files. It concatenates the complete measurement function and unchanged helpers into a caller with fake dependencies, with app inputs explicitly converted to i32 as in the inherited inventory fixtures. There are no edits to the extracted bodies.

## Ordered inventory

| v0.9.7 source (services.hml) | Existing Rust supplied-input boundary and missing behavior |
| --- | --- |
| 563–566, 1206–1216: timestamp query `select datetime('now') as ts`, process table, running/stopped non-member query ordered by `started_at desc`, then agent PID. | Timestamp, candidate rows in query order, process table and agent PID supplied to [ordered composition](src/inventory/binary_compose.rs). SQL selection, timestamp and native collection failures remain outside this boundary. |
| 1217–1231: stopped-row decision, PID guards, membership, original-index app claims and checked per-GPU additions in encounter order. | Existing ordered composition qualifies these operations for supplied typed inputs and successful liveness dependencies. Earlier accumulation errors prevent subsequent rows. |
| **1232–1233: stringify the accumulated map and execute `update services set vram_json = ?, vram_measured_at = ? where id = ?` with `[stringify(per), now, row.id]`.** | **First missing effect boundary inside an eligible row.** [Accumulation](src/inventory/gpu_accum.rs) retains first-claim key order but stores values in a BTreeMap. The helper combines accumulation and checked total; it never serializes persistence text or performs a fallible write. Empty maps also require a write. |
| 1234–1241: construct entry, map stopped to stopping, parse GPU JSON (null/rejected → []), compute i32 total, then row fingerprint. | Total is currently computed before any possible write. [Row projection](src/inventory/row_projection.rs) occurs after all row arithmetic and GPU residuals; its fingerprint is a supplied successful string. |
| 1138–1142, 1910–1914: row fingerprint parses stored text, returns empty for null/rejected parse, otherwise calls `profile_fingerprint`. | [Profile fingerprint](src/profile.rs) exists for other callers and has prior canonical serialization evidence. This composition lacks lazy per-row invocation and error handling. Pinned `agent/fingerprint.hml` SHA-256 `89c8bbda37a05047e185f505670966c9315c93768c20c0320d74c0d0c1f58ef6`, lines 21–42, 66–77 define the canonical shaping-field serialization. General parsed-value/type and failure compatibility remain open. |
| 1244–1252: only exact server role queries `select profile, profile_json from services where share_key = ? and share_role = 'member' and state = 'running' order by profile asc` with `[row.share_key]`, then fingerprints each returned member in query order (including empty result). | [Member projection](src/inventory/members.rs) receives selected, ordered successful fingerprints. There is no lazy query, share-key argument or query/member-fingerprint failure surface. Query semantics, ties, concurrent changes and DB error propagation still need qualification. |
| 1253–1272: append completed entry, proceed to next row; after all rows, collect unclaimed apps and compute GPU residuals, then return measurement. | [Finish helper](src/inventory/measured_compose.rs) assembles projections after GPU arithmetic. Source write/fingerprint/query work has already occurred even if a later row or GPU residual fails. No partial service array is returned by the source function on a thrown error. |

The source has no local transaction/rollback around the measurement loop. Its caller `agent/agent.hml:374–381` catches measurement failure and returns empty service/GPU/other arrays. That response does not establish reversal of preceding writes. `list_services` (1282–1285, 1327–1332) reads the persisted VRAM map and timestamp and recomputes the total. Rust's [store](src/store.rs) has corresponding schema columns, while `Row::public` currently supplies empty VRAM, zero total and null measured timestamp. Actual DB commit behavior, transaction context and reads after failure require a separate isolated storage gate.

## Minimal actual-source observations

The runner calls the full source loop with a fake query returning supplied rows, fake process table/PID/liveness, a recording fake UPDATE and sentinel fingerprint results. Actual `iso_now`, `parse_or_null`, `row_profile_fp`, lingering, membership, accumulation and total helpers execute. Exact SQL and argument arrays, raw write strings, successful fake-write IDs, returned objects and failure prefixes are asserted. The main query supplies preselected rows and the member query supplies preordered rows. This establishes call order with supplied results.

| Case | Observed effect and outcome |
| --- | --- |
| Success | Ordinary write `{"0":3}` → ordinary fingerprint → shared-server write `{"1":7,"0":5}` → server fingerprint → member query `["shared"]` → alpha fingerprint (beta malformed, empty fingerprint) → next stopped row's PID/group check → empty-map write `{}` → fingerprint. Complete measurement matches. All writes use one timestamp. |
| Failed server write | Trace ends at attempted server write, with only the ordinary fake write completed. No server fingerprint/member query, later decision or returned measurement. |
| Total overflow after server write | Two individually valid GPU values (2147483647 and 5) produce the server write `{"1":2147483647,"0":5}`, then source i32 total addition throws. The ordinary and server fake writes completed. No server fingerprint/member query, later decision or returned measurement. |

The two failure traces distinguish an attempted write from a successful write followed by an arithmetic failure. The fake's completed-write list is an observation of call completion; it establishes no database durability guarantee. Fingerprint strings are sentinel dependency results.

## Smallest next implementation gate

Add a fixture-only fallible measurement-write callback at the existing ordered supplied-input boundary, after successful per-GPU accumulation and before the checked service total. Reuse the accumulated map and retained first-claim order to emit the qualified compact JSON text (including `{}`), supplied timestamp and row ID. Split accumulation from total for this path; preserve original filtered query indices and app indices. On accumulation failure, do not attempt that row's write. On callback failure, report the original query index and write failure, with no subsequent total, next-row decision or measurement. On total failure after a successful callback, retain the existing total error and the already-observed fake-write completion prefix. Do not batch writes or introduce rollback into this fake boundary. Qualify with the three observed cases, a pre-write accumulation failure and the inherited ordering corpus, preserving existing pure entry points and assertions. Keep fingerprints and selected members supplied for this gate; their lazy per-row fallible operations are the subsequent integration gap.

After independent review, qualify per-row fingerprint invocation and server-only member query/fingerprints before the next service decision, then isolate SQL selection, persistence and readback, including downstream error and concurrency behavior. No production activation belongs to this characterization.

Gate 3 remains partial. General dynamic nonstring values/parser and serialization compatibility, native acquisition, engine/LoRA and install/update lifecycle parity, SQL/migrations/recovery and readback, platform and live/hardware qualification, CP/CLI/product integration, merged-main runtime, and rollback/readiness remain open per [PARITY](PARITY.md) and the replacement plan. The new trace requires independent maintainer replay and review.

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

The pure member capacity helpers qualify a typed input boundary independently
of the shared-server supplied effects. No effect wiring is included. Missing
context precedes missing/invalid slots; checked addition precedes division.
The unchanged pinned lora_share.hml source oracle checks both helper returns
and refusals. Dynamic JSON conversion, SQL/discovery, HTTP and spawn remain
unqualified. Gate 3 partial; independent review pending.

Author replay rc 0 on 34 capacity cases; both helper results and refusals
matched the unchanged pinned source. All 41 inherited source invocations and
145 assertions passed alongside the new oracle. Independent review pending.
