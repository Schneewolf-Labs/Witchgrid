#!/usr/bin/env bash
# B5 (rust-agent/PARITY.md): real Hugging Face pull, Rust agent vs v0.9.7.
# Opt-in, network required, never in CI:
#
#   WITCHGRID_LIVE_HF=1 WITCHGRID_ORACLE_DIR=/tmp/wg-c91-oracle \
#     bash tests/hardware/run_hf_pull_live.sh
#
# Builds the release Rust agent (or uses WITCHGRID_RUST_AGENT_BIN), copies the
# v0.9.7 agent from $WITCHGRID_ORACLE_DIR and checks its pinned SHA-256, then
# runs tests/hardware/hf_pull_live.py: each agent in its own mktemp -d with a
# fresh HOME/data/model dir on a loopback port, pulls one small public GGUF
# (default ggml-org/tiny-llamas stories15M-q4_0.gguf, 19 MB) through
# POST /models/pull with the real `hf` CLI and no token, and checks sha256 +
# size against the HF API, the /models listing, and Rust == v0.9.7.
#
# Safety: refuses to run if a temp dir would be (or overlap) the real home
# (the passwd home or the invoking $HOME);
# WITCHGRID_LIVE_HF_TMP (default ${TMPDIR:-/tmp}) is the parent for mktemp.
# Kills both agents' process groups on any exit. Never touches ~/.witchgrid
# (the Python side also fails the run if it changed).
set -euo pipefail

if [ "${WITCHGRID_LIVE_HF:-}" != "1" ]; then
	echo "[b5] SKIP: set WITCHGRID_LIVE_HF=1 to run the live Hugging Face pull test"
	exit 0
fi

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ORACLE_DIR="${WITCHGRID_ORACLE_DIR:-/tmp/wg-c91-oracle}"
ORACLE_SRC="$ORACLE_DIR/witchgrid-agent-linux-x86_64"
# Protected: the passwd home AND the invoking $HOME (both, resolved).
REAL_HOME="$(realpath -m "$(getent passwd "$(id -u)" | cut -d: -f6)")"
INVOKING_HOME="$(realpath -m "${HOME:-$REAL_HOME}")"
PARENT="$(realpath -m "${WITCHGRID_LIVE_HF_TMP:-${TMPDIR:-/tmp}}")"

overlaps_home() {  # $1 absolute resolved path; true if it is, contains or is inside a protected home
	local h p="${1%/}"  # "/" -> "", so it is seen as containing every home
	for h in "$REAL_HOME" "$INVOKING_HOME"; do
		case "$p/" in "$h/"*) return 0 ;; esac
		case "$h/" in "$p/"*) return 0 ;; esac
	done
	return 1
}

if overlaps_home "$PARENT"; then
	echo "[b5] REFUSE: temp parent $PARENT is (or overlaps) the real home ($REAL_HOME / \$HOME=$INVOKING_HOME)" >&2
	exit 2
fi
[ -f "$ORACLE_SRC" ] || { echo "[b5] FAIL: no v0.9.7 agent at $ORACLE_SRC (set WITCHGRID_ORACLE_DIR)" >&2; exit 1; }
HF_BIN="$(command -v hf || true)"
[ -n "$HF_BIN" ] || { echo "[b5] FAIL: the real \`hf\` CLI (huggingface_hub) is not on PATH" >&2; exit 1; }
HF_BIN="$(realpath "$HF_BIN")"
# A `pip --user` hf finds huggingface_hub through the user site under HOME;
# the agents run with a temp HOME, so hand them that path explicitly.
HF_PY="$(head -1 "$HF_BIN" | sed -n 's/^#!//p' | awk '{print $1}')"
HF_PYTHONPATH="$("${HF_PY:-python3}" -c 'import huggingface_hub, os; print(os.path.dirname(os.path.dirname(huggingface_hub.__file__)))')"

RUN="$(mktemp -d "$PARENT/witchgrid-b5-hf.XXXXXX")"
RUN="$(realpath "$RUN")"
PIDS="$RUN/agent-pids"
: >"$PIDS"
PY_PID=""
cleanup() {
	local rc=$?
	[ -n "$PY_PID" ] && kill "$PY_PID" 2>/dev/null || true
	while read -r pid; do
		[ -n "$pid" ] || continue
		kill -TERM -- "-$pid" 2>/dev/null || true
		sleep 0.5
		kill -KILL -- "-$pid" 2>/dev/null || true
	done <"$PIDS"
	if [ "$rc" -eq 0 ] && [ -z "${WITCHGRID_LIVE_HF_KEEP:-}" ]; then
		rm -rf "$RUN"
	else
		echo "[b5] run dir kept: $RUN"
	fi
	exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

if overlaps_home "$RUN"; then
	echo "[b5] REFUSE: run dir $RUN overlaps the real home ($REAL_HOME / \$HOME=$INVOKING_HOME)" >&2
	exit 2
fi

if [ -n "${WITCHGRID_RUST_AGENT_BIN:-}" ]; then
	RUST_BIN="$WITCHGRID_RUST_AGENT_BIN"
else
	(cd "$ROOT/rust-agent" && cargo build --release --locked --quiet)
	RUST_BIN="$ROOT/rust-agent/target/release/witchgrid-rust-agent"
fi
# Private copy, so the hash checked is the binary executed.
cp "$ORACLE_SRC" "$RUN/witchgrid-agent-v0.9.7"
chmod 700 "$RUN/witchgrid-agent-v0.9.7"

# (Never exec an agent binary here: it has no --version and would boot with the real HOME.)
echo "[b5] rust agent: $RUST_BIN (sha256 $(sha256sum "$RUST_BIN" | cut -c1-16)…, $(cd "$ROOT" && git rev-parse --short HEAD))"
echo "[b5] v0.9.7 agent: $ORACLE_SRC; hf: $HF_BIN ($(PYTHONPATH="$HF_PYTHONPATH" "$HF_BIN" version 2>/dev/null | tail -1))"
echo "[b5] run dir: $RUN (real home: $REAL_HOME)"

WITCHGRID_LIVE_HF_PROTECTED_HOME="$INVOKING_HOME" WITCHGRID_LIVE_HF_HF_BIN="$HF_BIN" WITCHGRID_LIVE_HF_PYTHONPATH="$HF_PYTHONPATH" \
	python3 -I "$ROOT/tests/hardware/hf_pull_live.py" \
	"$(realpath "$RUST_BIN")" "$RUN/witchgrid-agent-v0.9.7" "$RUN" "$PIDS" &
PY_PID=$!
wait "$PY_PID"
