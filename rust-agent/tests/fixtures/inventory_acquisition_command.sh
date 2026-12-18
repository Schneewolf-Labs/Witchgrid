#!/bin/sh
# Private fixture executable. The stat argument is only a key, never opened.
dir="${0%/*}"
name="${0##*/}"
printf '%s\n' "$name" "$@" >> "$dir/commands"
key="$name"
if [ "$name" = stat ]; then
    key="owner-${3##*/}"
fi
[ -f "$dir/$key.stdout" ] || exit 1
/bin/cat "$dir/$key.stdout"
read -r status < "$dir/$key.status"
exit "$status"
