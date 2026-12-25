#!/bin/bash
# Launcher for the Witchgrid control plane: install as ~/witchgrid-cp.sh next
# to ~/witchgrid-cp.
set -a
# shellcheck disable=SC1091
[ -f "$HOME/.witchgrid/cp.env" ] && source "$HOME/.witchgrid/cp.env"
set +a
cd "$HOME/witchgrid" || exit 1  # relative DB + backups land here (or set WITCHGRID_DATA_DIR)
exec "$HOME/witchgrid-cp"
