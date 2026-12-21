#!/usr/bin/env bash
# Build the release package twice and require byte-identical output.
#
#   scripts/check-reproducible.sh [KEEP_DIR]
#
# Build A runs from this checkout, build B from a copy at another path of the
# crate plus the repository files it embeds (dashboard/, assets/), laid out
# as in the repository; each gets its own fresh target directory (all under mktemp). Both use
# the same SOURCE_DATE_EPOCH (HEAD's committer time) and toolchain
# (the one rustup resolves for this checkout; see below). Exits 1
# unless the two SHA256SUMS files (the tarball hash) are identical. With
# KEEP_DIR, both output directories are copied there for inspection.
set -euo pipefail
crate=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git -C "$crate" log -1 --format=%ct)}
export SOURCE_DATE_EPOCH
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
repo=$(dirname -- "$crate")
mkdir -p "$scratch/src-copy/rust-cp" "$scratch/out-a" "$scratch/out-b"
tar -C "$crate" --exclude=./target -cf - . | tar -C "$scratch/src-copy/rust-cp" -xf -
tar -C "$repo" -cf - dashboard assets | tar -C "$scratch/src-copy" -xf -

# Same compiler for both builds. rustup picks the toolchain per directory, and
# the copy sits outside any `rustup override` set on the checkout (CI sets one
# to the MSRV), so build B would otherwise get rustup's default toolchain --
# a different rustc, hence different binaries. Pin the checkout's toolchain
# for both builds and refuse to compare builds of two compilers.
if [[ -z ${RUSTUP_TOOLCHAIN:-} ]] && command -v rustup >/dev/null; then
    RUSTUP_TOOLCHAIN=$(cd -- "$crate" && rustup show active-toolchain | cut -d' ' -f1)
    export RUSTUP_TOOLCHAIN
fi
rustc_a=$(cd -- "$crate" && rustc -vV)
rustc_b=$(cd -- "$scratch/src-copy/rust-cp" && rustc -vV)
if [[ $rustc_a != "$rustc_b" ]]; then
    echo "check-reproducible.sh: the two trees resolve different compilers:" >&2
    printf '%s\n--- vs ---\n%s\n' "$rustc_a" "$rustc_b" >&2
    exit 1
fi
echo "toolchain: ${RUSTUP_TOOLCHAIN:-(no rustup)}, $(head -n1 <<<"$rustc_a")"

CARGO_TARGET_DIR=$scratch/target-a "$crate/scripts/package.sh" "$scratch/out-a" >/dev/null
CARGO_TARGET_DIR=$scratch/target-b "$scratch/src-copy/rust-cp/scripts/package.sh" "$scratch/out-b" >/dev/null

echo "build A ($crate):"
cat "$scratch/out-a/SHA256SUMS"
echo "build B ($scratch/src-copy/rust-cp):"
cat "$scratch/out-b/SHA256SUMS"
if [[ -n ${1:-} ]]; then
    mkdir -p -- "$1"
    cp -r -- "$scratch/out-a" "$scratch/out-b" "$1/"
fi
if cmp -s "$scratch/out-a/SHA256SUMS" "$scratch/out-b/SHA256SUMS"; then
    echo "reproducible: identical SHA256SUMS"
else
    echo "NOT reproducible; inner binary hashes:" >&2
    for side in a b; do
        tar -xzOf "$scratch"/out-$side/*.tar.gz --wildcards '*/SHA256SUMS' | sed "s/^/  $side: /" >&2
    done
    exit 1
fi
