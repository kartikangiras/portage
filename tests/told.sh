#!/bin/bash
# told.sh LENT-MIB: tells virtax's worker of memory that another server lends to this one.
#
# The released worker (0.1.24) reads in /proc/meminfo how much memory its server has, and has no setting yet for what it
# may borrow. This lays a copy over /proc/meminfo in which the lent memory is counted too, and keeps it up to date.
# It needs root, and ends with the server's next start.
lent=$(($1 * 1024))
own=/run/told
mkdir -p $own/proc
mountpoint -q $own/proc || mount -t proc proc $own/proc

real() {
    awk -v lent="$lent" '/^(MemTotal|MemFree|MemAvailable):/ {$2 += lent; printf "%-15s %8d kB\n", $1, $2; next} {print}' \
        $own/proc/meminfo
}

real > $own/meminfo
mountpoint -q /proc/meminfo || mount --bind $own/meminfo /proc/meminfo
while sleep 1; do
    now=$(real)
    printf '%s\n' "$now" > $own/meminfo
done
