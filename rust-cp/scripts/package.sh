#!/usr/bin/env bash
# Build the Linux x86-64 release package of the Rust CP reproducibly.
#
#   scripts/package.sh [OUT_DIR]          (default OUT_DIR: target/package)
#
# Env: CARGO_TARGET_DIR (default target/release-package), SOURCE_DATE_EPOCH
# (default: committer time of HEAD). Produces in OUT_DIR:
#   witchgrid-rust-cp-<version>-linux-x86_64.tar.gz
#   SHA256SUMS
# The tarball holds bin/witchgrid-rust-cp, systemd/witchgrid-cp.service (the
# release unit with ExecStart changed), witchgrid-rust-cp.sh (its launcher),
# README.md, DEPENDENCIES.md and an inner SHA256SUMS for the binary.
#
# Reproducibility: the same commit + toolchain gives byte-identical output,
# whatever the checkout (rust-cp/ beside dashboard/ and assets/), CARGO_HOME or target directory is. Absolute build
# paths are remapped out of the binary (--remap-path-prefix), and the tar
# stream has sorted names, fixed mtime, root:root numeric owners, normalized
# modes and no gzip name/timestamp.
set -euo pipefail
export LC_ALL=C TZ=UTC
umask 022

crate=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
# The binary embeds the release dashboard (../dashboard, ../assets), so the
# repository root is part of the build input too.
repo=$(dirname -- "$crate")
cd "$crate"
out=$(realpath -m -- "${1:-$crate/target/package}")
target_dir=$(realpath -m -- "${CARGO_TARGET_DIR:-$crate/target/release-package}")
cargo_home=$(realpath -m -- "${CARGO_HOME:-$HOME/.cargo}")
rustup_home=$(realpath -m -- "${RUSTUP_HOME:-$HOME/.rustup}")

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n1)
[[ -n $version ]] || { echo "package.sh: no version in Cargo.toml" >&2; exit 1; }
if [[ -z ${SOURCE_DATE_EPOCH:-} ]]; then
    SOURCE_DATE_EPOCH=$(git -C "$crate" log -1 --format=%ct)
fi
export SOURCE_DATE_EPOCH

# rustc applies the LAST matching --remap-path-prefix, so the more specific
# prefixes (the target dir may sit inside the crate) go later. CARGO_ENCODED_RUSTFLAGS (0x1f-separated) keeps
# paths with spaces intact and replaces any ambient RUSTFLAGS.
flags=(
    "--remap-path-prefix=$cargo_home=/cargo"
    "--remap-path-prefix=$rustup_home=/rustup"
    "--remap-path-prefix=$repo=/build"
    "--remap-path-prefix=$crate=/build/rust-cp"
    "--remap-path-prefix=$target_dir=/build/target"
)
CARGO_ENCODED_RUSTFLAGS=$(IFS=$'\x1f'; printf '%s' "${flags[*]}")
export CARGO_ENCODED_RUSTFLAGS
unset RUSTFLAGS

cargo build --release --locked --target-dir "$target_dir" --bin witchgrid-rust-cp

name=witchgrid-rust-cp-$version-linux-x86_64
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
root=$stage/$name
mkdir -p "$root/bin" "$root/systemd"
install -m 0755 "$target_dir/release/witchgrid-rust-cp" "$root/bin/"
install -m 0755 packaging/witchgrid-rust-cp.sh "$root/witchgrid-rust-cp.sh"
install -m 0644 packaging/witchgrid-cp.service "$root/systemd/"
install -m 0644 README.md DEPENDENCIES.md "$root/"
(cd "$root" && sha256sum bin/witchgrid-rust-cp >SHA256SUMS && chmod 0644 SHA256SUMS)
find "$root" -type d -exec chmod 0755 {} +

mkdir -p "$out"
tarball=$out/$name.tar.gz
tar --sort=name --format=gnu --mtime="@$SOURCE_DATE_EPOCH" \
    --owner=0 --group=0 --numeric-owner --mode=go-w \
    -C "$stage" -cf - "$name" | gzip -n -9 >"$tarball.tmp"
mv -f -- "$tarball.tmp" "$tarball"
(cd "$out" && sha256sum "$name.tar.gz" >SHA256SUMS)
echo "package.sh: SOURCE_DATE_EPOCH=$SOURCE_DATE_EPOCH" >&2
cat "$root/SHA256SUMS" >&2
cat "$out/SHA256SUMS"
