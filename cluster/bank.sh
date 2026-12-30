#!/bin/bash
# bank.sh FIRST ACCOUNTS [SECONDS [SWAP]]: a bank whose books outgrow their server, in one PostgreSQL that is started once.
#
# It runs inside a machine that was made from the image postgres:17, and keeps all of its data in memory. The bank opens with
# FIRST accounts. From then on two clients move money between accounts, tellers and branches, each over one connection that
# stays open until the end. After SECONDS (180) new accounts are opened beside that, a million at a time, up to ACCOUNTS: as
# long as the machine has memory for them, and when it has none left they wait until it was given more. In between an audit
# reads all of the books in one query: what all accounts hold must be what all tellers and all branches hold, and what the
# history of the transactions adds up to.
#
# With SWAP, the machine's Linux has that many MiB of its disk to put into what it has no room for in memory: this is what one
# would do without a second server.
#
# From outside, `touch /tmp/uneven` has the clients use the newest accounts far more often than the others, `touch /tmp/audit`
# asks for an audit now, and `touch /tmp/close` ends it.
set -euo pipefail
first=$1 most=$2 alone=${3:-180} swap=${4:-0} data=/mnt/data more=1000000
as() { gosu postgres "$@"; }
sql() { as psql -h /tmp -d postgres -X -A -t -F ' ' -v ON_ERROR_STOP=1 -c "$1"; }
say() { printf '%6d s  %s\n' "$SECONDS" "$*"; }
mib() { awk -v what="$1:" '$1 == what {print int($2 / 1024)}' /proc/meminfo; }
size() { sql "select pg_database_size('postgres') >> 20"; }

if [ "$swap" != 0 ]; then
    fallocate -l "${swap}M" /swap
    chmod 600 /swap
    mkswap /swap > /dev/null
    swapon /swap
fi
# As large as it may ever get: what is left of the machine's memory is looked at before more is put in.
mount -t tmpfs -o size=1T,mode=755 none /mnt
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
say "$(sql 'select version()' | cut -d' ' -f1,2), $(nproc) processors, $(mib MemTotal) MiB of memory"

# PostgreSQL would vacuum all accounts again whenever a fifth of them are new, in the middle of whatever goes on.
sql "create table accounts (aid int not null, held bigint not null, filler char(84))
        with (fillfactor = 90, autovacuum_vacuum_insert_threshold = -1);
    create table tellers (tid int primary key, held bigint not null) with (fillfactor = 10);
    create table branches (bid int primary key, held bigint not null) with (fillfactor = 10);
    create table history (tid int, bid int, aid int, delta bigint, at timestamptz default now());
    create table bank (accounts int, uneven bool);
    insert into bank values ($first, false); insert into tellers select n, 0 from generate_series(1, 1000) n;
    insert into branches select n, 0 from generate_series(1, 100) n;
    alter table accounts add primary key (aid);
    insert into accounts select n, 0, '' from generate_series(1, $first) n;" > /dev/null
sql "vacuum analyze" > /dev/null
say "the bank opens with $first accounts, $(size) MiB in memory"

cat > /tmp/money.sql <<'S'
select accounts, uneven from bank \gset
\if :uneven
\set aid :accounts + 1 - random_zipfian(1, :accounts, 1.05)
\else
\set aid random(1, :accounts)
\endif
\set tid random(1, 1000)
\set bid random(1, 100)
\set delta random(-5000, 5000)
begin;
update accounts set held = held + :delta where aid = :aid;
select held from accounts where aid = :aid;
update tellers set held = held + :delta where tid = :tid;
update branches set held = held + :delta where bid = :bid;
insert into history (tid, bid, aid, delta) values (:tid, :bid, :aid, :delta);
commit;
S
gosu postgres pgbench -h /tmp -n -M prepared -c 2 -j 1 -P 1 -T 1000000 -f /tmp/money.sql postgres > /tmp/clients 2>&1 & clients=$!

opens() { # more accounts, for as long as there are fewer than there are to be
    local has=$first waits=
    sleep "$alone"
    say "new accounts are opened, up to $most"
    while [ "$has" -lt "$most" ] && [ ! -e /tmp/close ]; do
        # What this machine's Linux needs beside its files, and what the next million takes.
        if [ $(($(mib MemAvailable) + $(mib SwapFree))) -lt 900 ]; then
            [ -n "$waits" ] || say "$has accounts, $(size) MiB: no memory is left for more, so new accounts wait"
            waits=yes
            sleep 1
            continue
        fi
        [ -z "$waits" ] || say "the machine has $(mib MemTotal) MiB of memory now: new accounts are opened again"
        waits=
        sql "insert into accounts select n, 0, '' from generate_series($has + 1, $has + $more) n;
            update bank set accounts = accounts + $more" > /dev/null
        has=$((has + more))
        [ $((has % 10000000)) != 0 ] || say "$has accounts, $(size) MiB"
    done
    say "all $has accounts are open, $(size) MiB in memory"
}
opens & opening=$!

audits=0 wrong=0
audit() {
    local began=$SECONDS books
    books=$(sql "select a.held, t.held, b.held, h.held, a.many, (select accounts from bank), h.many
        from (select sum(held), count(*) from accounts) a(held, many), (select sum(held) from tellers) t(held),
            (select sum(held) from branches) b(held), (select coalesce(sum(delta), 0), count(*) from history) h(held, many)")
    # shellcheck disable=SC2086
    set -- $books
    audits=$((audits + 1))
    if [ $# = 7 ] && [ "$1" = "$2" ] && [ "$1" = "$3" ] && [ "$1" = "$4" ] && [ "$5" = "$6" ]; then
        say "audit $audits: the books balance at $1 after $7 transactions; $5 accounts read in $((SECONDS - began)) s"
    else
        wrong=$((wrong + 1))
        say "audit $audits: WRONG: $books"
    fi
}
audit
while [ ! -e /tmp/close ]; do
    kill -0 "$clients" 2> /dev/null || { say "WRONG: the clients stopped: $(tail -3 /tmp/clients)"; break; }
    if [ -e /tmp/uneven ]; then
        rm /tmp/uneven
        sql "update bank set uneven = not uneven" > /dev/null
        say "from now on the clients use $([ "$(sql 'select uneven from bank')" = t ] && echo "the newest accounts most" || echo "all accounts alike")"
    fi
    if [ -e /tmp/audit ]; then
        rm /tmp/audit
        audit
    fi
    sleep 1
done

wait "$opening"
kill "$clients" 2> /dev/null || true
wait "$clients" 2> /dev/null || true
failed=$(tail -1 /tmp/clients | sed -n 's/.*, \([0-9]*\) failed.*/\1/p')
audit
sql "create extension amcheck; select bt_index_check('accounts_pkey', true)" > /dev/null && say "the index names each account once and in order"
say "$(size) MiB in memory; $(sql 'select checksum_failures from pg_stat_database where datname = current_database()') pages with a wrong checksum"
done=$(sql 'select count(*) from history')
as pg_ctl -D "$data" -w -m fast stop > /dev/null
say "$(as pg_checksums --check -D "$data" | grep -E 'Blocks scanned|Bad checksums' | tr -s ' ' | xargs | sed 's/ Bad/, bad/')"
say "done: $done transactions of two clients that never lost their connection, ${failed:-?} failed, $audits audits, $wrong of them wrong"
