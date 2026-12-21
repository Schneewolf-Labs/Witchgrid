#!/usr/bin/env bash
# Static checks of the packaged CP unit, without loading anything into a
# running systemd instance:
#   1. it differs from the release unit (../scripts/witchgrid-cp.service)
#      only by its leading comment block and ExecStart;
#   2. `systemd-analyze verify` accepts it (ExecStart pointed at a scratch
#      executable, which verify requires to exist), when available.
set -euo pipefail
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
unit=$here/packaging/witchgrid-cp.service
release=$here/../scripts/witchgrid-cp.service
status=0
# Without ExecStart, and (for the packaged unit) without its leading comment block.
strip() { sed -e '/^ExecStart=/d' "$1" | awk -v skip="$2" '!skip || started || !/^#/ { started = 1; print }'; }
if [[ -f $release ]]; then
    if ! diff <(strip "$release" 0) <(strip "$unit" 1); then
        echo "witchgrid-cp.service: differs from the release unit beyond ExecStart" >&2
        status=1
    fi
    grep -qx 'ExecStart=/home/nbeerbower/witchgrid-rust-cp.sh' "$unit" \
        || { echo "witchgrid-cp.service: unexpected ExecStart" >&2; status=1; }
else
    echo "release unit $release not found; skipping the comparison" >&2
fi
if ! command -v systemd-analyze >/dev/null; then
    echo "systemd-analyze not available; skipping unit verification" >&2
    exit "$status"
fi
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
cp /bin/true "$scratch/witchgrid-rust-cp.sh"
copy=$scratch/witchgrid-cp.service
sed "s|^ExecStart=.*|ExecStart=$scratch/witchgrid-rust-cp.sh|" "$unit" >"$copy"
echo "== systemd-analyze --system verify witchgrid-cp.service"
# Missing User/WorkingDirectory are runtime matters, not unit syntax.
if ! out=$(systemd-analyze --system verify "$copy" 2>&1); then
    status=1
fi
[[ -z $out ]] || printf '%s\n' "$out"
if grep -qiE 'unknown|invalid|failed to parse|ignoring' <<<"$out"; then
    status=1
fi
exit "$status"
