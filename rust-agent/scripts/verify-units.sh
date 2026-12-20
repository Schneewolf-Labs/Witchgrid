#!/usr/bin/env bash
# Static check of the packaged systemd units with `systemd-analyze verify`.
# Copies each unit into a scratch dir with ExecStart pointed at a scratch
# executable (verify requires it to exist) and never loads anything into a
# running systemd instance.
set -euo pipefail
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
if ! command -v systemd-analyze >/dev/null; then
    echo "systemd-analyze not available; skipping unit verification" >&2
    exit 0
fi
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
cp /bin/true "$scratch/witchgrid-agent"
status=0
for unit in "$here"/packaging/*.service; do
    name=$(basename -- "$unit")
    mode=--system
    case $name in *.user.service) mode=--user ;; esac
    copy=$scratch/${name/.user.service/.service}
    sed "s|^ExecStart=.*|ExecStart=$scratch/witchgrid-agent|" "$unit" >"$copy"
    grep -qx 'KillMode=process' "$copy" || { echo "$name: KillMode=process missing" >&2; status=1; }
    echo "== systemd-analyze $mode verify $name"
    # Missing EnvironmentFile/User are runtime matters, not unit syntax.
    if ! out=$(systemd-analyze "$mode" verify "$copy" 2>&1); then
        status=1
    fi
    [[ -z $out ]] || printf '%s\n' "$out"
    if grep -qiE 'unknown|invalid|failed to parse|ignoring' <<<"$out"; then
        status=1
    fi
done
exit "$status"
