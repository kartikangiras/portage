#!/bin/bash
# pool.sh ADDRESS DISK SUBSYSTEM NGUID: offers a disk, or a file, of this server as the pool that the workers share.
#
# Linux's own NVMe target serves it over TCP at ADDRESS:4420, to whoever reaches that address, until the server restarts.
# SUBSYSTEM and NGUID are the names that the cluster file gives it. A pool for two workers needs 128 GiB at the least;
# a file made with "truncate -s 200G" takes only the room that is written. Run it as root; it may be run again.
set -euo pipefail
[ $# = 4 ] || { sed -n '2,6s/^# \?//p' "$0" >&2; exit 2; }
at=$1 disk=$(realpath "$2") nqn=$3 nguid=$4 all=/sys/kernel/config/nvmet
modprobe nvmet
modprobe nvmet-tcp
subsystem=$all/subsystems/$nqn
mkdir -p "$subsystem"
echo 1 > "$subsystem/attr_allow_any_host"
one=$subsystem/namespaces/1
mkdir -p "$one"
if [ "$(cat "$one/enable")" != 1 ]; then
    printf %s "$disk" > "$one/device_path"
    echo "$nguid" > "$one/device_nguid"
    echo 1 > "$one/enable"
fi
port=$all/ports/1
if [ ! -d "$port" ]; then
    mkdir "$port"
    echo ipv4 > "$port/addr_adrfam"
    echo tcp > "$port/addr_trtype"
    echo "$at" > "$port/addr_traddr"
    echo 4420 > "$port/addr_trsvcid"
fi
[ -e "$port/subsystems/$nqn" ] || ln -s "$subsystem" "$port/subsystems/$nqn"
echo "$disk is served as $nqn at $at:4420"
