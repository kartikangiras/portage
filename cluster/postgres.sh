#!/bin/bash
# postgres.sh SCALE MINUTES [SECONDS]: PostgreSQL with all of its data in memory, at work, and checked by its own means.
#
# It runs inside a machine that was made from the image postgres:17. pgbench's transactions move money between accounts,
# tellers and branches. After every SECONDS of them (180) an audit reads every account in one query: what all accounts
# hold must be what all tellers and all branches hold and what the history of the transactions adds up to. Every page
# has a checksum too, which PostgreSQL compares each time it reads the page. SCALE 100 is 1.6 GB.
set -euo pipefail
scale=$1 minutes=$2 round=${3:-180} data=/mnt/data
as() { gosu postgres "$@"; }
sql() { as psql -h /tmp -d postgres -X -A -t -F ' ' -v ON_ERROR_STOP=1 -c "$1"; }
say() { printf '%6d s  %s\n' "$SECONDS" "$*"; }

mount -t tmpfs -o size=99%,mode=755 none /mnt
install -d -o postgres -m 700 "$data"
as initdb -D "$data" --data-checksums --no-sync -A trust > /dev/null
cat >> "$data/postgresql.conf" <<C
unix_socket_directories = '/tmp'
listen_addresses = ''
shared_buffers = 128MB
max_wal_size = 128MB
min_wal_size = 32MB
wal_level = minimal
max_wal_senders = 0
fsync = off
synchronous_commit = off
full_page_writes = off
jit = off
max_parallel_workers_per_gather = 1
C
as pg_ctl -D "$data" -w -l "$data/log" start > /dev/null
say "$(sql 'select version()' | cut -d' ' -f1,2), $(nproc) processors, $(free -m | awk '/^Mem/ {print $2}') MiB of memory"

# The accounts go in behind their index and row by row, so that neither a sort nor a list needs memory beside them.
as pgbench -h /tmp -i -q -I dtpgv -F 90 -s "$scale" postgres 2>&1 | tr '\r' '\n' | grep -E '^done in' | cut -c1-150
size() { sql "select pg_database_size('postgres') >> 20"; }
say "loaded $((scale * 100000)) accounts, $(size) MiB in memory"

wrong=0 audits=0 done=0
audit() {
    local began=$SECONDS books
    books=$(sql "select a.held, t.held, b.held, h.held, a.many, h.many
        from (select sum(abalance), count(*) from pgbench_accounts) a(held, many),
            (select sum(tbalance) from pgbench_tellers) t(held), (select sum(bbalance) from pgbench_branches) b(held),
            (select coalesce(sum(delta), 0), count(*) from pgbench_history) h(held, many)")
    # shellcheck disable=SC2086
    set -- $books
    audits=$((audits + 1))
    if [ $# = 6 ] && [ "$1" = "$2" ] && [ "$1" = "$3" ] && [ "$1" = "$4" ] && [ "$5" = $((scale * 100000)) ] && [ "$6" = "$done" ]; then
        say "audit $audits: the books balance at $1 after $6 transactions; $5 accounts read in $((SECONDS - began)) s"
    else
        wrong=$((wrong + 1))
        say "audit $audits: WRONG: $books, $done transactions were done"
    fi
}
audit
end=$((SECONDS + minutes * 60))
while [ "$SECONDS" -lt "$end" ]; do
    out=$(as pgbench -h /tmp -n -M prepared -c 2 -j 1 -T "$round" postgres 2>&1)
    new=$(sed -n 's/^number of transactions actually processed: \([0-9]*\).*/\1/p' <<< "$out")
    done=$((done + new))
    say "$new transactions in $round s, $(sed -n 's/^tps = \([0-9]*\).*/\1/p' <<< "$out") a second, $(sed -n 's/^latency average = //p' <<< "$out") each; failed: $(sed -n 's/^number of failed transactions: \([0-9]*\).*/\1/p' <<< "$out")"
    audit
done
sql "create extension amcheck; select bt_index_check('pgbench_accounts_pkey', true)" > /dev/null && say "the index names each account once and in order"
say "$(size) MiB in memory; $(sql 'select checksum_failures from pg_stat_database where datname = current_database()') pages with a wrong checksum"
as pg_ctl -D "$data" -w -m fast stop > /dev/null
say "$(as pg_checksums --check -D "$data" | grep -E 'Blocks scanned|Bad checksums' | tr -s ' ' | xargs | sed 's/ Bad/, bad/')"
say "done: $done transactions, $audits audits, $wrong of them wrong"
