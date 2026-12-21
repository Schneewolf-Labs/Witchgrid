#!/bin/bash
# Launcher for the Rust CP, the docs/operations.md launcher with the binary
# path changed: install as ~/witchgrid-rust-cp.sh next to ~/witchgrid-rust-cp.
set -a
# shellcheck disable=SC1091
[ -f "$HOME/.witchgrid/cp.env" ] && source "$HOME/.witchgrid/cp.env"
set +a
cd "$HOME/witchgrid" || exit 1  # relative DB + backups land here (or set WITCHGRID_DATA_DIR)
exec "$HOME/witchgrid-rust-cp"
