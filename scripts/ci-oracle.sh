#!/usr/bin/env bash
# Run one v0.9.7 oracle differential suite (locally or in CI).
#
# Usage:
#   scripts/ci-oracle.sh <suite> [unittest args...]
#
# Suites:
#   hemlock_parity      rust-agent/tests/hemlock_parity.py (all classes, or the
#                       classes/tests given as args)
#   hemlock_parity:N    shard N (1-4) of hemlock_parity.py, by class (see SHARDS)
#   inspect_parity      rust-agent/tests/inspect_parity.py
#   cp_parity           rust-cp/tests/cp_parity.py
#   fleet_interop       rust-cp/tests/fleet_interop.py
#   cp_stop_drain       tests/integration/test_cp_stop_drain.py (the v0.9.7
#                       CP stopping a draining service on a real Rust agent)
#   cp_reconnect        tests/integration/test_cp_reconnect.py (the v0.9.7
#                       CP restarted under a live Rust agent and workload)
#   dashboard_browser   rust-cp/tests/dashboard_browser.py (needs
#                       /usr/bin/google-chrome and /usr/bin/firefox; any
#                       skipped test fails the run)
#   shards-check        only check that every TestCase class of
#                       hemlock_parity.py is in exactly one shard
#
# The v0.9.7 Linux x86-64 release assets come from WITCHGRID_ORACLE_DIR (an
# existing directory holding witchgrid-{agent,cp,inspect}-linux-x86_64) or,
# when unset, `gh release download` (needs GH_TOKEN or a gh login). They are
# copied into a private temp dir and checked against the SHA-256 pins below
# before anything is built or run; any mismatch exits 1.
# dashboard_browser also downloads htmx 2.0.4, alpinejs 3.14.3 and Pico 2.1.1
# (or copies them from WITCHGRID_DASHBOARD_VENDOR_SRC, same layout as
# WITCHGRID_DASHBOARD_VENDOR_DIR) and checks them against pins likewise.
#
# The needed debug binaries are built with `cargo build --locked`; the suite
# then runs as `setsid --wait env -i HOME=<temp> PATH=/usr/bin:/bin LANG=C
# /usr/bin/python3 -I <suite>` with the WITCHGRID_HEMLOCK_*_ORACLE paths set.
# Optional pass-through: WITCHGRID_MCP_CLIENT_PYTHON (cp_parity McpSdkClient),
# WITCHGRID_RUST_FORCE_PGID_FALLBACK, and WITCHGRID_RUST_AGENT_BIN /
# WITCHGRID_RUST_CP_BIN (absolute paths: run the suite against those Rust
# binaries, e.g. a `cargo build --release --locked` one, instead of debug).
# WITCHGRID_RUST_CP_PACKAGE=build (run rust-cp/scripts/package.sh) or an
# absolute tarball path: cp_parity, fleet_interop and dashboard_browser run
# bin/witchgrid-rust-cp from the unpacked release package (SHA256SUMS
# checked) as WITCHGRID_RUST_CP_BIN. The output is also written to
# ${WITCHGRID_ORACLE_LOG_DIR:-<temp>}/oracle-<suite>.log.
set -euo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
RELEASE=v0.9.7
RELEASE_REPO=Schneewolf-Labs/Witchgrid

# Release assets: name and SHA-256 (identical to the release's SHA256SUMS and
# the GitHub asset digests).
ORACLE_PINS="\
9dfa5605407435f3734aa9a4f634225ed0ee732cf8aa12edd849e23679a0aafb  witchgrid-agent-linux-x86_64
3c30cf3e3578749263eae400946a9103e5fed34d2a1f8e9112f595fe681259de  witchgrid-cp-linux-x86_64
386f5fec06f4f2df7af69887c5a2d3d245bccbf90aa309befd156e8b9fc3ea63  witchgrid-inspect-linux-x86_64"

# Dashboard CDN libraries: sha256, path under the vendor dir, download URL.
# Pins as recorded in rust-agent/PROGRESS.md ("vendored htmx/Alpine browser
# run", cross-checked against the npm registry tarballs). The pages request
# Pico's @2 alias; the file must be the 2.1.1 release it resolves to.
VENDOR_PINS="\
e209dda5c8235479f3166defc7750e1dbcd5a5c1808b7792fc2e6733768fb447 htmx.org@2.0.4/dist/htmx.min.js https://unpkg.com/htmx.org@2.0.4/dist/htmx.min.js
689f513978d11d69f4d33794f7296c9a586a2e55de79bb447cddbc3f474f9f07 alpinejs@3.14.3/dist/cdn.min.js https://unpkg.com/alpinejs@3.14.3/dist/cdn.min.js
fbc9a63fc9fc9f72d12fd7fc9806e11fa9f77ae4f9cad146b27003a1119ba3db @picocss/pico@2/css/pico.min.css https://cdn.jsdelivr.net/npm/@picocss/pico@2.1.1/css/pico.min.css"

# hemlock_parity.py shards, in file order, balanced by test count. Every
# TestCase class with at least one test must be in exactly one shard
# (enforced by `shards-check`, which every hemlock_parity run also does; it
# also requires .github/workflows/build.yml to run every shard once).
SHARDS=(
  "OracleValidation FixtureRegressions FingerprintCorpus FingerprintRelease
   FingerprintProjectionRelease FingerprintKeyRelease FingerprintNumericRelease
   FingerprintNumericExtremesRelease FingerprintStringValuesRelease JsonBoundaryRelease
   FingerprintGeneratedRelease VersionScalarRelease StopStuckGroupRelease LongGraceRelease
   StartupReadinessRelease ReleaseParity LegacyOperationalKeyRelease LegacyRecoveryRelease"
  "InboundAuthRelease HealthzRelease LocalServicesDispatchRelease LocalDeclarationRelease
   ServicesDispatchRelease StopDispatchRelease PortCheckRelease ServiceLogDispatchRelease
   UnmatchedDispatchRelease ServiceLogRelease SettingsLogsRelease SettingsDispatchRelease
   SettingsHandoffRelease BootRegistrationRelease HeartbeatRegistrationRelease"
  "CatalogRelease ScanDirsRelease ModelDeleteRelease CapabilitiesRelease
   CatalogRegistrationRelease PullValidationRelease ModelsPrefixDispatchRelease
   PeerPullRelease PeerDiesRelease HttpsPeerPullRelease HfPullRelease TransferHandoffRelease
   LocalLaunchEnvRelease ServiceCreateListRelease StopIntentRelease EngineLaunchRelease
   EngineCapabilityVariantsRelease EngineRestartRelease EngineHandoffRelease TakeoverRelease
   SharedLoraJoinRelease SharedLoraProxyRelease SharedLoraLifecycleRelease
   SharedLoraHandoffRelease LlamaInstallRelease SdInstallRelease"
  "AudioInstallRelease InstallHandoffRelease InstallInterruptRelease BootOrphanRelease
   HistoryPruneRelease ReconcilePolicyRelease InventoryRegistrationRelease
   InventoryServicesVramRelease UnmanagedKillRelease InventoryCollectorFailureRelease
   InventoryCollectorCrashRelease InventoryMemoryFailureRelease StartupConfigRelease AgentDatabaseRelease
   AgentDatabaseRobustnessRelease HttpEnvelopeRelease UpgradeRollbackRelease"
)

usage() {
  sed -n '2,/^set -euo/{/^set -euo/d;s/^# \{0,1\}//;p}' "${BASH_SOURCE[0]}" >&2
  exit 2
}

# Every unittest.TestCase subclass in hemlock_parity.py that has a test
# (its own or inherited) must appear in exactly one shard, every shard name
# must be such a class, and the build.yml oracle matrix must list each shard
# exactly once.
shards_check() {
  /usr/bin/python3 -I - "$REPO/rust-agent/tests/hemlock_parity.py" "$REPO/.github/workflows/build.yml" \
    "${SHARDS[@]}" <<'PY'
import ast, collections, re, sys

source, workflow, shards = sys.argv[1], sys.argv[2], [s.split() for s in sys.argv[3:]]
classes = {}
for node in ast.parse(open(source, encoding="utf-8").read()).body:
    if isinstance(node, ast.ClassDef):
        bases = [b.attr if isinstance(b, ast.Attribute) else getattr(b, "id", None) for b in node.bases]
        tests = {f.name for f in node.body
                 if isinstance(f, (ast.FunctionDef, ast.AsyncFunctionDef)) and f.name.startswith("test")}
        classes[node.name] = (bases, tests)

def is_case(name, seen=()):
    if name == "TestCase":
        return True
    return name in classes and name not in seen and any(is_case(b, seen + (name,)) for b in classes[name][0])

def tests(name):
    bases, own = classes.get(name, ((), set()))
    return own.union(*(tests(b) for b in bases)) if bases else own

wanted = {name for name in classes if is_case(name) and tests(name)}
counts = collections.Counter(name for shard in shards for name in shard)
errors = [f"{name}: in no shard" for name in sorted(wanted - set(counts))]
errors += [f"{name}: in {n} shards" for name, n in sorted(counts.items()) if n > 1]
errors += [f"{name}: not a TestCase class with tests" for name in sorted(set(counts) - wanted)]
# The CI matrix must run every shard exactly once.
listed = re.findall(r"suite: '?hemlock_parity:(\d+)'?", open(workflow, encoding="utf-8").read())
if sorted(map(int, listed)) != list(range(1, len(shards) + 1)):
    errors.append(f"{workflow}: oracle matrix lists hemlock_parity shards {listed}, want 1-{len(shards)} once each")
for error in errors:
    print(f"shards-check: {error}", file=sys.stderr)
if errors:
    sys.exit(1)
print(f"shards-check: {len(wanted)} classes, {sum(len(tests(n)) for n in wanted)} tests, "
      f"each in exactly one of {len(shards)} shards "
      f"({', '.join(str(sum(len(tests(n)) for n in s)) for s in shards)} tests)")
PY
}

[ $# -ge 1 ] || usage
suite=$1
shift
shard=
case "$suite" in
  shards-check) shards_check; exit 0 ;;
  hemlock_parity:*)
    shard=${suite#hemlock_parity:}
    if ! [[ $shard =~ ^[0-9]+$ ]] || [ "$shard" -lt 1 ] || [ "$shard" -gt "${#SHARDS[@]}" ]; then
      echo "ci-oracle: no shard $shard (1-${#SHARDS[@]})" >&2
      exit 2
    fi
    script=rust-agent/tests/hemlock_parity.py ;;
  hemlock_parity) script=rust-agent/tests/hemlock_parity.py ;;
  inspect_parity) script=rust-agent/tests/inspect_parity.py ;;
  cp_parity) script=rust-cp/tests/cp_parity.py ;;
  fleet_interop) script=rust-cp/tests/fleet_interop.py ;;
  cp_stop_drain) script=tests/integration/test_cp_stop_drain.py ;;
  cp_reconnect) script=tests/integration/test_cp_reconnect.py ;;
  dashboard_browser) script=rust-cp/tests/dashboard_browser.py ;;
  *) usage ;;
esac

work=$(mktemp -d "${TMPDIR:-/tmp}/wg-ci-oracle.XXXXXX")
trap 'chmod -R u+w -- "$work" 2>/dev/null || true; rm -rf -- "$work"' EXIT
log_dir=${WITCHGRID_ORACLE_LOG_DIR:-$work}
mkdir -p -- "$log_dir"
log="$log_dir/oracle-${suite/:/-}.log"

# ── 1. release assets, verified before anything else runs ──────────────
oracle="$work/oracle"
mkdir -m 700 -- "$oracle"
assets=$(awk '{print $2}' <<<"$ORACLE_PINS")
if [ -n "${WITCHGRID_ORACLE_DIR:-}" ]; then
  echo "ci-oracle: release assets from WITCHGRID_ORACLE_DIR=$WITCHGRID_ORACLE_DIR"
  for asset in $assets; do
    cp -- "$WITCHGRID_ORACLE_DIR/$asset" "$oracle/$asset"
  done
else
  echo "ci-oracle: downloading $RELEASE assets from $RELEASE_REPO"
  patterns=()
  for asset in $assets; do patterns+=(-p "$asset"); done
  gh release download "$RELEASE" -R "$RELEASE_REPO" -D "$oracle" "${patterns[@]}"
fi
if ! (cd "$oracle" && sha256sum --strict -c - <<<"$ORACLE_PINS"); then
  echo "::error::ci-oracle: $RELEASE release assets do not match the pinned SHA-256; nothing was run" >&2
  exit 1
fi
chmod 0500 -- "$oracle"/*

vendor_env=()
if [ "$suite" = dashboard_browser ]; then
  vendor="$work/vendor"
  while read -r sum path url; do
    mkdir -p -- "$(dirname -- "$vendor/$path")"
    if [ -n "${WITCHGRID_DASHBOARD_VENDOR_SRC:-}" ]; then
      cp -- "$WITCHGRID_DASHBOARD_VENDOR_SRC/$path" "$vendor/$path"
    else
      curl -fsSL --proto '=https' --tlsv1.2 --retry 3 -o "$vendor/$path" -- "$url"
    fi
    if ! (cd "$vendor" && sha256sum --strict -c - <<<"$sum  $path"); then
      echo "::error::ci-oracle: $path ($url) does not match its pinned SHA-256; nothing was run" >&2
      exit 1
    fi
  done <<<"$VENDOR_PINS"
  chmod -R a-w -- "$vendor"
  vendor_env=(WITCHGRID_DASHBOARD_VENDOR_DIR="$vendor")
fi

case "$suite" in hemlock_parity*) shards_check ;; esac

# ── 2. debug builds ─────────────────────────────────────────────────────
case "$suite" in
  hemlock_parity*|inspect_parity|cp_stop_drain|cp_reconnect) crates=(rust-agent) ;;
  cp_parity|dashboard_browser) crates=(rust-cp) ;;
  fleet_interop) crates=(rust-agent rust-cp) ;;
esac
for crate in "${crates[@]}"; do
  echo "ci-oracle: cargo build --locked ($crate)"
  (cd "$REPO/$crate" && cargo build --locked)
done
release_env=()
if [ "$suite" = dashboard_browser ]; then
  for browser in /usr/bin/google-chrome /usr/bin/firefox; do
    if [ ! -x "$browser" ]; then
      echo "::error::ci-oracle: dashboard_browser needs $browser" >&2
      exit 1
    fi
  done
  # PackagedBinary copies this release binary alone into a temp dir.
  echo "ci-oracle: cargo build --release --locked (rust-cp)"
  (cd "$REPO/rust-cp" && cargo build --release --locked)
  release_env=(WITCHGRID_RUST_CP_RELEASE_BIN="$REPO/rust-cp/target/release/witchgrid-rust-cp")
fi
if [ -n "${WITCHGRID_RUST_CP_PACKAGE:-}" ]; then
  # The packaged release CP: the tarball rust-cp/scripts/package.sh builds
  # (=build) or an existing one (absolute path), unpacked privately, its
  # inner SHA256SUMS checked, and bin/witchgrid-rust-cp run as the Rust CP.
  case "$suite" in cp_parity|fleet_interop|dashboard_browser) ;; *)
    echo "::error::ci-oracle: WITCHGRID_RUST_CP_PACKAGE applies to cp_parity, fleet_interop and dashboard_browser" >&2
    exit 2 ;;
  esac
  if [ -n "${WITCHGRID_RUST_CP_BIN:-}" ]; then
    echo "::error::ci-oracle: set WITCHGRID_RUST_CP_PACKAGE or WITCHGRID_RUST_CP_BIN, not both" >&2
    exit 2
  fi
  if [ "$WITCHGRID_RUST_CP_PACKAGE" = build ]; then
    echo "ci-oracle: rust-cp/scripts/package.sh (release profile)"
    "$REPO/rust-cp/scripts/package.sh" "$work/package" >/dev/null
    tarballs=("$work"/package/witchgrid-rust-cp-*-linux-x86_64.tar.gz)
    [ "${#tarballs[@]}" -eq 1 ] && [ -f "${tarballs[0]}" ] || {
      echo "::error::ci-oracle: package.sh produced no single tarball" >&2; exit 1; }
    (cd "$work/package" && sha256sum --quiet -c SHA256SUMS) || {
      echo "::error::ci-oracle: package SHA256SUMS mismatch" >&2; exit 1; }
    tarball=${tarballs[0]}
  elif [[ $WITCHGRID_RUST_CP_PACKAGE == /* ]] && [ -f "$WITCHGRID_RUST_CP_PACKAGE" ]; then
    tarball=$WITCHGRID_RUST_CP_PACKAGE
  else
    echo "::error::ci-oracle: WITCHGRID_RUST_CP_PACKAGE must be 'build' or an absolute path to the tarball" >&2
    exit 2
  fi
  unpacked="$work/packaged"
  mkdir -m 700 -- "$unpacked"
  tar -xzf "$tarball" -C "$unpacked"
  pkg_roots=("$unpacked"/witchgrid-rust-cp-*-linux-x86_64)
  pkg_root=${pkg_roots[0]}
  [ "${#pkg_roots[@]}" -eq 1 ] && [ -x "$pkg_root/bin/witchgrid-rust-cp" ] || {
    echo "::error::ci-oracle: $tarball has no witchgrid-rust-cp-*/bin/witchgrid-rust-cp" >&2; exit 1; }
  (cd "$pkg_root" && sha256sum --quiet -c SHA256SUMS) || {
    echo "::error::ci-oracle: inner SHA256SUMS of $tarball does not match its binary" >&2; exit 1; }
  echo "ci-oracle: packaged Rust CP $(basename -- "$tarball") (sha256 $(sha256sum -- "$tarball" | cut -c1-16)...)"
  WITCHGRID_RUST_CP_BIN="$pkg_root/bin/witchgrid-rust-cp"
fi

# ── 3. environment report ───────────────────────────────────────────────
echo "ci-oracle: kernel $(uname -r)"
pass_env=()
for name in WITCHGRID_MCP_CLIENT_PYTHON WITCHGRID_RUST_FORCE_PGID_FALLBACK WITCHGRID_RUST_AGENT_BIN WITCHGRID_RUST_CP_BIN; do
  if [ -n "${!name:-}" ]; then pass_env+=("$name=${!name}"); fi
done
for name in WITCHGRID_RUST_AGENT_BIN WITCHGRID_RUST_CP_BIN; do
  if [ -n "${!name:-}" ]; then
    if [[ ${!name} != /* ]] || [ ! -x "${!name}" ]; then
      echo "::error::ci-oracle: $name=${!name} is not an absolute path to an executable" >&2
      exit 2
    fi
    echo "ci-oracle: $name=${!name} (sha256 $(sha256sum -- "${!name}" | cut -c1-16)...)"
  fi
done
if [ "${crates[0]}" = rust-agent ]; then
  # Ask the agent itself: start it inert (loopback, port 0, CP on the
  # discard port, empty PATH so no host tools) until it logs the mode.
  probe="$work/mode-probe"
  mkdir -p -- "$probe/home" "$probe/data" "$probe/decl" "$probe/models" "$probe/bin"
  setsid env -i HOME="$probe/home" PATH="$probe/bin" LANG=C "${pass_env[@]}" \
    WITCHGRID_CP_URL=http://127.0.0.1:9 WITCHGRID_AGENT_URL=http://127.0.0.1:9 \
    WITCHGRID_AGENT_HOST=127.0.0.1 WITCHGRID_AGENT_PORT=0 WITCHGRID_NODE_ID=ci-oracle-probe \
    WITCHGRID_DATA_DIR="$probe/data" WITCHGRID_LOCAL_SERVICES="$probe/decl" \
    WITCHGRID_MODEL_DIR="$probe/models" \
    "${WITCHGRID_RUST_AGENT_BIN:-$REPO/rust-agent/target/debug/witchgrid-rust-agent}" >"$probe/log" 2>&1 </dev/null &
  probe_pid=$!
  for _ in $(seq 100); do
    grep -q 'process-group signalling:' "$probe/log" && break
    kill -0 "$probe_pid" 2>/dev/null || break
    sleep 0.1
  done
  kill "$probe_pid" 2>/dev/null || true
  wait "$probe_pid" 2>/dev/null || true
  if ! mode=$(grep -m1 -o 'process-group signalling: .*' "$probe/log"); then
    echo "::error::ci-oracle: the Rust agent did not report its group-signal mode" >&2
    cat -- "$probe/log" >&2
    exit 1
  fi
  echo "ci-oracle: Rust agent $mode"
else
  echo "ci-oracle: group-signal mode: n/a ($suite runs no Rust agent)"
fi

# ── 4. the suite ────────────────────────────────────────────────────────
args=("$@")
if [ -n "$shard" ]; then
  read -r -a classes <<<"$(tr -s '[:space:]' ' ' <<<"${SHARDS[$((shard - 1))]}")"
  args=("${classes[@]}" "$@")
  echo "ci-oracle: shard $shard/${#SHARDS[@]}: ${classes[*]}"
fi
home="$work/home"
mkdir -m 700 -- "$home"
echo "ci-oracle: running $script ${args[*]}"
set +e
setsid --wait env -i HOME="$home" PATH=/usr/bin:/bin LANG=C "${pass_env[@]}" "${vendor_env[@]}" "${release_env[@]}" \
  WITCHGRID_HEMLOCK_ORACLE="$oracle/witchgrid-agent-linux-x86_64" \
  WITCHGRID_HEMLOCK_CP_ORACLE="$oracle/witchgrid-cp-linux-x86_64" \
  WITCHGRID_HEMLOCK_INSPECT_ORACLE="$oracle/witchgrid-inspect-linux-x86_64" \
  /usr/bin/python3 -I "$REPO/$script" "${args[@]}" </dev/null 2>&1 | tee -- "$log"
status=${PIPESTATUS[0]}
set -e

summary=$(grep -E '^(Ran [0-9]+ tests? in|OK|FAILED)' -- "$log" | tail -n 2 | tr '\n' ' ')
ran=$(grep -oE '^Ran [0-9]+' -- "$log" | tail -n 1 | grep -oE '[0-9]+' || echo 0)
skipped=$(grep -oE '^(OK|FAILED) \(.*skipped=[0-9]+' -- "$log" | tail -n 1 | grep -oE '[0-9]+$' || echo 0)
echo "ci-oracle: $suite: exit $status; $summary; non-skipped $((ran - skipped)) of $ran"
if [ "$status" -eq 0 ] && [ "$suite" = dashboard_browser ] && [ "$skipped" -ne 0 ]; then
  echo "::error::ci-oracle: dashboard_browser skipped $skipped test(s) (Chrome, vendored libraries or the release binary missing?)" >&2
  status=1
fi
exit "$status"
