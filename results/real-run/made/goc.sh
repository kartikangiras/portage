#!/bin/bash
# goc.sh: takes the lending line out of the cluster file and has virtax's installer make it so, then records c.sh (runc/c.cast),
# which puts it back. The cluster is as before afterwards; the empty machine that c.sh made is removed.
cd ~/lab/two/real; . ./env.sh; export PATH=$PWD/bin:$PATH; D=~/lab/demo R=~/lab/demo/runc here=10.48.108.64; rm -rf $R; mkdir -p $R
say() { echo "$(date -u +%T.%N | cut -c1-12) $*" | tee -a $R/did.txt; }
[ "$(vx machine list | grep -c mch_)" = 0 ] || { say "a machine is there: not now"; exit 1; }
cp cluster.toml $R/cluster.before; sed -i '/^lend = /d' cluster.toml
pkill -f "http.server 8099"; sleep 1; python3 -m http.server 8099 --bind $here > http.log 2>&1 & web=$!; sleep 2
./up.sh; say "without the line: $(tail -1 up.log)"; cp up.log $R/up-without.log
{ vx node list; vx node get server-1; } > $R/without.txt 2>&1
touch ~/lab/in/no-thrift; trap 'rm -f ~/lab/in/no-thrift; sudo pkill -f hold.py; kill $web 2> /dev/null' EXIT
sync; echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
for i in 1 2 3; do timeout 8 sudo sh -c 'echo 200M > "/sys/fs/cgroup/system.slice/system-vxlab\\x2dvm.slice/vxlab-vm@ctl-two.service/memory.reclaim"' 2> /dev/null; done
sudo timeout 14 python3 hold.py 2600 > /dev/null 2>&1
for i in $(seq 40); do [ "$(vx node get server-1 | awk '/Memory in use/ {print ($5 == "GiB" ? $4 * 1024 : $4) < 1536}')" = 1 ] && break; sleep 1; done
vx node get server-1 > $R/node-before.txt 2>&1
say "c begins"; python3 $D/rec.py $R/c.cast 100 24 $D/c.sh; say "c ended"
id=$(cat $R/id 2> /dev/null)
if [ -n "$id" ]; then vx machine stop $id > /dev/null 2>&1; for i in $(seq 40); do vx machine list | grep "$id" | grep -vq "→" && break; sleep 1; done; vx machine remove $id >> $R/end.txt 2>&1; fi
grep -q '^lend = ' cluster.toml || { say "the line is not back: put back and made so"; cp $R/cluster.before cluster.toml; ./up.sh; }
{ date -u; vx node list; vx node get server-1 | grep -i memory; vx machine list; grep -n lend cluster.toml; } >> $R/end.txt 2>&1; say "over"
