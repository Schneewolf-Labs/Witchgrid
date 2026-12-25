#!/usr/bin/env bash
# Static check of the packaged CP unit, without loading anything into a
# running systemd instance:
#   1. ExecStart points at the packaged launcher (/home/nbeerbower/witchgrid-cp.sh);
#   2. `systemd-analyze verify` accepts it (ExecStart pointed at a scratch
#      executable, which verify requires to exist), when available.
#      Diagnostics about other units on the host are printed but ignored.
set -euo pipefail
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
unit=$here/packaging/witchgrid-cp.service
status=0
grep -qx 'ExecStart=/home/nbeerbower/witchgrid-cp.sh' "$unit" \
    || { echo "witchgrid-cp.service: unexpected ExecStart" >&2; status=1; }
if ! command -v systemd-analyze >/dev/null; then
    echo "systemd-analyze not available; skipping unit verification" >&2
    exit "$status"
fi
# Run `systemd-analyze MODE verify COPY` and let only diagnostics about our
# unit decide the result. A line naming our unit (NAME) or the scratch dir
# (the copy and its ExecStart), or naming no unit at all, counts as ours;
# a line naming only some other unit is host noise (e.g. a CI runner's
# unreadable /run/systemd/system/netplan-ovs-cleanup.service, which also
# makes verify exit 1) and is printed as ignored. Fails on a problem line
# of ours, or on a nonzero exit that no host-unit line accounts for.
verify_unit() {
    local mode=$1 copy=$2 name=$3 out rc=0 line ours=0 bad=0
    out=$(systemd-analyze "$mode" verify "$copy" 2>&1) || rc=$?
    while IFS= read -r line; do
        [[ -n $line ]] || continue
        if [[ $line == *"$scratch"* || $line == *"$name"* ]] \
            || ! grep -qE '[[:alnum:]_.@:-]+\.(service|socket|target|mount|automount|swap|timer|path|slice|scope|device)\b' <<<"$line"; then
            ours=1
            printf '%s\n' "$line"
            if grep -qiE 'unknown|invalid|failed to parse|ignoring|fatal|bad unit file' <<<"$line"; then
                bad=1
            fi
        else
            printf 'ignored (host unit): %s\n' "$line"
        fi
    done <<<"$out"
    if ((bad)) || ((rc != 0 && (ours || ${#out} == 0))); then
        echo "systemd-analyze $mode verify $name: failed (exit $rc)" >&2
        return 1
    fi
}
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
cp /bin/true "$scratch/witchgrid-cp.sh"
copy=$scratch/witchgrid-cp.service
sed "s|^ExecStart=.*|ExecStart=$scratch/witchgrid-cp.sh|" "$unit" >"$copy"
echo "== systemd-analyze --system verify witchgrid-cp.service"
# Missing User/WorkingDirectory are runtime matters, not unit syntax.
verify_unit --system "$copy" witchgrid-cp.service || status=1
exit "$status"
