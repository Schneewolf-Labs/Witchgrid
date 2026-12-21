#!/usr/bin/env bash
# Fail if a binary needs glibc newer than the supported floor or links a
# shared library outside the allowed runtime set.
#
#   scripts/check-glibc-floor.sh BINARY...      (FLOOR env, default 2.35 = Ubuntu 22.04)
#
# Reads the dynamic symbol version references (objdump -T) and DT_NEEDED
# entries (readelf -d). Allowed NEEDED: glibc's libc/libm/libdl/libpthread/
# librt/ld-linux and libgcc_s (unwinding). SQLite is bundled into the binary
# (rusqlite `bundled`), so libsqlite3.so.0 is no longer allowed.
set -euo pipefail
export LC_ALL=C
floor=${FLOOR:-2.35}
allowed='^(libc\.so\.6|libm\.so\.6|libdl\.so\.2|libpthread\.so\.0|librt\.so\.1|ld-linux-x86-64\.so\.2|libgcc_s\.so\.1)$'
(($#)) || { echo "usage: $0 BINARY..." >&2; exit 2; }
status=0
for bin in "$@"; do
    [[ -f $bin ]] || { echo "$bin: not a file" >&2; status=1; continue; }
    versions=$(objdump -T -- "$bin" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sed 's/^GLIBC_//' | sort -uV)
    newest=$(tail -n1 <<<"$versions")
    needed=$(readelf -d -- "$bin" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p')
    echo "$bin"
    echo "  newest GLIBC_ symbol version: ${newest:-none} (floor $floor)"
    echo "  NEEDED: $(tr '\n' ' ' <<<"$needed")"
    if [[ -n $newest && $(printf '%s\n%s\n' "$floor" "$newest" | sort -V | tail -n1) != "$floor" ]]; then
        echo "  FAIL: requires GLIBC_$newest > $floor; symbols:" >&2
        objdump -T -- "$bin" | grep -E "GLIBC_$newest\b" | sed 's/^/    /' >&2
        status=1
    fi
    while read -r lib; do
        [[ -z $lib || $lib =~ $allowed ]] && continue
        echo "  FAIL: unexpected shared library dependency $lib" >&2
        status=1
    done <<<"$needed"
done
exit "$status"
