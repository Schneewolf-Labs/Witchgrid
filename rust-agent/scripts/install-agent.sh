#!/usr/bin/env bash
# Install, upgrade or roll back the Witchgrid agent binary (Linux).
#
#   install-agent.sh [--prefix DIR | --dest FILE] [--agent SRC] [--inspect SRC | --no-inspect]
#                    [--restart-unit UNIT [--user]]
#   install-agent.sh --rollback [--prefix DIR | --dest FILE] [--no-inspect]
#                    [--restart-unit UNIT [--user]]
#
# Every replacement is atomic: the new bytes are written to a temporary file in
# the target directory, flushed, and renamed over the target. Before that, the
# current binary is saved as FILE.prev (the rollback source) and as
# FILE.bak.<UTC time> (history, never deleted by this script). A crash at any
# point leaves the target either fully old or fully new; a stale temporary
# (.NAME.tmp.*) is removed by the next run.
#
# --rollback renames FILE.prev back over FILE (the replaced binary is kept as
# FILE.bak.<UTC time>) and consumes FILE.prev, so a second --rollback fails.
#
# The script never starts, stops or restarts anything unless --restart-unit is
# given, and never reads or writes ~/.witchgrid (state, models, env files).
# Running services survive an agent-only restart when the service manager
# signals only the agent (systemd KillMode=process; see ../packaging/).
set -euo pipefail
umask 022

PROG=${0##*/}
HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

usage() {
    cat >&2 <<EOF
usage: $PROG [--prefix DIR | --dest FILE] [--agent SRC] [--inspect SRC | --no-inspect]
             [--restart-unit UNIT [--user]]
       $PROG --rollback [--prefix DIR | --dest FILE] [--no-inspect] [--restart-unit UNIT [--user]]

  --prefix DIR        install into DIR/bin (default: \$HOME/.local; required when root)
  --dest FILE         agent target file (overrides --prefix; inspect goes next to it)
  --agent SRC         agent binary (default: bin/witchgrid-rust-agent next to this script)
  --inspect SRC       inspect CLI (default: bin/witchgrid-inspect next to this script, if present)
  --no-inspect        leave witchgrid-inspect alone
  --rollback          restore FILE.prev over FILE
  --restart-unit UNIT run 'systemctl [--user] restart UNIT' afterwards (never done otherwise)
  --user              use the user systemd instance for --restart-unit
EOF
    exit 2
}

die() {
    echo "$PROG: $*" >&2
    exit 1
}

prefix='' dest='' agent_src='' inspect_src='' no_inspect=0 rollback=0 unit='' user_unit=0
while (($#)); do
    case $1 in
    --prefix) (($# >= 2)) || usage; prefix=$2; shift 2 ;;
    --dest) (($# >= 2)) || usage; dest=$2; shift 2 ;;
    --agent) (($# >= 2)) || usage; agent_src=$2; shift 2 ;;
    --inspect) (($# >= 2)) || usage; inspect_src=$2; shift 2 ;;
    --no-inspect) no_inspect=1; shift ;;
    --rollback) rollback=1; shift ;;
    --restart-unit) (($# >= 2)) || usage; unit=$2; shift 2 ;;
    --user) user_unit=1; shift ;;
    -h | --help) usage ;;
    *) echo "$PROG: unknown argument: $1" >&2; usage ;;
    esac
done

[[ -n $prefix && -n $dest ]] && die "give --prefix or --dest, not both"
[[ -n $inspect_src && $no_inspect == 1 ]] && die "give --inspect or --no-inspect, not both"
((rollback)) && [[ -n $agent_src || -n $inspect_src ]] && die "--rollback takes no --agent/--inspect"
((user_unit)) && [[ -z $unit ]] && die "--user only applies to --restart-unit"
if [[ -n $unit && ! $unit =~ ^[A-Za-z0-9@._:-]+$ ]]; then
    die "refusing unit name: $unit"
fi

# An unexpected target is refused rather than guessed: root must name it.
if [[ -z $prefix && -z $dest ]]; then
    if [[ $(id -u) == 0 ]]; then
        die "running as root: pass --prefix or --dest explicitly"
    fi
    [[ -n ${HOME:-} && $HOME == /* ]] || die "HOME is unset or relative: pass --prefix or --dest"
    prefix=$HOME/.local
fi
if [[ -n $dest ]]; then
    [[ $dest == /* && $dest != */ ]] || die "--dest must be an absolute file path: $dest"
    bindir=$(dirname -- "$dest")
    agent_dest=$dest
else
    [[ $prefix == /* ]] || die "--prefix must be absolute: $prefix"
    bindir=${prefix%/}/bin
    agent_dest=$bindir/witchgrid-agent
fi
inspect_dest=$bindir/witchgrid-inspect

# Never operate inside the agent's state directory.
guard_state_dir() {
    local resolved home_state
    resolved=$(realpath -m -- "$1")
    if [[ -n ${HOME:-} ]]; then
        home_state=$(realpath -m -- "$HOME/.witchgrid")
        case $resolved/ in "$home_state"/*) die "refusing target inside $home_state: $1" ;; esac
    fi
}
guard_state_dir "$bindir"

# The target must be absent or a regular file (never a symlink or directory).
check_target() {
    local target=$1
    if [[ -L $target ]]; then die "refusing symlinked target: $target"; fi
    if [[ -e $target && ! -f $target ]]; then die "refusing non-regular target: $target"; fi
    return 0
}

# Only an x86-64 ELF executable may be installed (catches scripts, archives
# and other-arch builds handed over by mistake).
check_elf() {
    local src=$1 header
    [[ -f $src && -r $src ]] || die "source is not a readable file: $src"
    header=$(od -An -tx1 -N20 -- "$src" | tr -d ' \n')
    # magic 7f454c46, class 02 (64-bit), data 01 (LE), e_machine 3e00 at byte 18.
    [[ ${header:0:12} == 7f454c460201 && ${header:36:4} == 3e00 ]] ||
        die "source is not an x86-64 ELF binary: $src"
}

# Flush a file or directory to disk where coreutils allows it (best effort).
flush() {
    sync -- "$@" 2>/dev/null || true
}

timestamp() {
    date -u +%Y%m%dT%H%M%SZ
}

# A free FILE.bak.<time>[.N] name.
backup_name() {
    local base name n=1
    base=$1.bak.$(timestamp)
    name=$base
    while [[ -e $name || -L $name ]]; do
        name=$base.$n
        n=$((n + 1))
    done
    printf '%s\n' "$name"
}

# Test-only crash points: the named step SIGKILLs this script, so tests can
# prove an interrupted run leaves the target intact.
fault() {
    if [[ ${WITCHGRID_INSTALL_FAULT:-} == "$1" ]]; then
        kill -KILL $$
    fi
}

TEMPS=()
cleanup() {
    local temp
    for temp in "${TEMPS[@]}"; do
        rm -f -- "$temp"
    done
}
trap cleanup EXIT

# Copy SRC to a flushed temporary file in the target's directory; the name is
# left in STAGED (not printed: a subshell would hide it from the EXIT trap).
STAGED=''
stage_copy() {
    local src=$1 target=$2 mode=$3
    STAGED=$(mktemp -- "$(dirname -- "$target")/.$(basename -- "$target").tmp.XXXXXXXX")
    TEMPS+=("$STAGED")
    cat -- "$src" >"$STAGED"
    chmod "$mode" -- "$STAGED"
    flush "$STAGED"
}

# Remove temporaries left by an interrupted earlier run.
sweep_stale() {
    local target=$1 stale
    for stale in "$(dirname -- "$target")/.$(basename -- "$target").tmp."*; do
        if [[ -f $stale && ! -L $stale ]]; then
            echo "$PROG: removing stale temporary $stale" >&2
            rm -f -- "$stale"
        fi
    done
}

sha() {
    sha256sum -- "$1" | cut -d' ' -f1
}

# Save TARGET as TARGET.prev and TARGET.bak.<time> (both atomic renames).
save_previous() {
    local target=$1 bak
    stage_copy "$target" "$target" 0755
    mv -f -- "$STAGED" "$target.prev"
    fault after-prev
    bak=$(backup_name "$target")
    stage_copy "$target" "$target" 0755
    mv -f -- "$STAGED" "$bak"
    echo "$PROG: kept $target as $target.prev and $bak" >&2
}

install_one() {
    local src=$1 target=$2 temp
    check_target "$target"
    sweep_stale "$target"
    stage_copy "$src" "$target" 0755
    temp=$STAGED
    fault after-temp-write
    if [[ -f $target ]]; then
        save_previous "$target"
    fi
    fault before-rename
    mv -f -- "$temp" "$target"
    flush "$(dirname -- "$target")"
    echo "$PROG: installed $target ($(sha "$target"))" >&2
}

rollback_one() {
    local target=$1 bak
    check_target "$target"
    sweep_stale "$target"
    if [[ -L $target.prev || ! -f $target.prev ]]; then
        die "no backup to roll back to: $target.prev"
    fi
    check_elf "$target.prev"
    if [[ -f $target ]]; then
        bak=$(backup_name "$target")
        stage_copy "$target" "$target" 0755
        mv -f -- "$STAGED" "$bak"
        echo "$PROG: kept replaced $target as $bak" >&2
    fi
    fault before-rename
    mv -f -- "$target.prev" "$target"
    flush "$(dirname -- "$target")"
    echo "$PROG: rolled back $target ($(sha "$target"))" >&2
}

restart() {
    [[ -n $unit ]] || return 0
    if ((user_unit)); then
        systemctl --user restart -- "$unit"
    else
        systemctl restart -- "$unit"
    fi
    echo "$PROG: restarted $unit" >&2
}

if ((rollback)); then
    [[ -d $bindir ]] || die "no install directory: $bindir"
    rollback_one "$agent_dest"
    if ((!no_inspect)) && [[ -f $inspect_dest.prev && ! -L $inspect_dest.prev ]]; then
        rollback_one "$inspect_dest"
    fi
    restart
    exit 0
fi

[[ -n $agent_src ]] || agent_src=$HERE/bin/witchgrid-rust-agent
if ((!no_inspect)) && [[ -z $inspect_src && -f $HERE/bin/witchgrid-inspect ]]; then
    inspect_src=$HERE/bin/witchgrid-inspect
fi
check_elf "$agent_src"
[[ -z $inspect_src ]] || check_elf "$inspect_src"
[[ $(realpath -- "$agent_src") != $(realpath -m -- "$agent_dest") ]] ||
    die "source and target are the same file: $agent_src"
check_target "$agent_dest"
[[ -z $inspect_src ]] || check_target "$inspect_dest"

mkdir -p -- "$bindir"
install_one "$agent_src" "$agent_dest"
[[ -z $inspect_src ]] || install_one "$inspect_src" "$inspect_dest"
restart
