#!/bin/sh
set -eu
unit=$1
cpu=$2
memory=$3
tasks=$4
state_file=$5
shift 5

# Executed by systemd-run inside the new scope, before gVisor can start.
IFS=: read -r hierarchy controllers cgroup < /proc/self/cgroup
test "$hierarchy" = 0 && test -z "$controllers"
case "$cgroup" in
    /*/"$unit") ;;
    *) exit 70 ;;
esac
controls=/sys/fs/cgroup$cgroup
read -r quota period < "$controls/cpu.max"
read -r ram < "$controls/memory.max"
read -r swap < "$controls/memory.swap.max"
read -r pids < "$controls/pids.max"
test "$quota" = "$cpu" && test "$period" = 100000
test "$ram" = "$memory" && test "$swap" = 0 && test "$pids" = "$tasks"
printf '%s\n' "$cgroup" > "$state_file"
exec "$@"
