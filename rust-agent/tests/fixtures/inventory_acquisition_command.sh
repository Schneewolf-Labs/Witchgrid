#!/bin/sh
# Private fixture executable. The stat argument is only a key, never opened.
dir="${0%/*}"
name="${0##*/}"
printf '%s\n' "$name" "$@" >> "$dir/commands"
key="$name"
if [ "$name" = stat ]; then
    key="owner-${3##*/}"
    # Simulate the next PID disappearing after query selection, before its read.
    if [ -f "$dir/vanish-after-$key" ]; then
        read -r pid < "$dir/vanish-after-$key" || exit 1
        /bin/mv "$dir/private proc/$pid" "$dir/vanished" || exit 1
    fi
fi
[ -f "$dir/$key.stdout" ] || exit 1
/bin/cat "$dir/$key.stdout"
read -r status < "$dir/$key.status"
exit "$status"
