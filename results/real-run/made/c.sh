#!/bin/bash
# c.sh: virtax as it is refuses a machine that is bigger than its server. One line in the cluster file and virtax's own
# installer later, the same command makes it. Every command is shown as it is run. goc.sh takes the line out before.
cd ~/lab/two/real; . ./env.sh; export PATH=$PWD/bin:$PATH; R=~/lab/demo/runc
P=$'\e[1;32m'"$(whoami)@$(hostname)"$'\e[0m:\e[1;34m~/lab/two/real\e[0m$ '
run() { printf '%s%s\n' "$P" "$1"; eval "$1"; }
disk=$(vx disk list | awk '$2=="llama" {print $1; exit}')
make="vx machine create $disk --name big --cpus 2 --memory 34304M --command sleep --wait -- 600"
sleep 2
run 'grep MemTotal /proc/meminfo'; sleep 4
run "$make"; sleep 6
run "sed -i '/^name = \"server-2\"/a lend = { to = \"server-1\", memory = \"5888MiB\" }' cluster.toml"; sleep 4
run './virtax-install up cluster.toml'; sleep 2
# virtax's control goes by what a worker last told it of its memory in use, and hears of a change only when it is large: wait
# until it has today's figure, and if it does not come, use and free 2.6 GiB once, which makes the worker tell it
for i in $(seq 15); do [ "$(vx node get server-1 | awk '/Memory in use/ {print ($5 == "GiB" ? $4 * 1024 : $4) < 1536}')" = 1 ] && break; sleep 1; done
if [ "$i" = 15 ]; then echo held > $R/held; sudo timeout 14 python3 hold.py 2600 > /dev/null 2>&1
  for i in $(seq 40); do [ "$(vx node get server-1 | awk '/Memory in use/ {print ($5 == "GiB" ? $4 * 1024 : $4) < 1536}')" = 1 ] && break; sleep 1; done; fi
vx node get server-1 > $R/node-before-create.txt 2>&1
run "$make"; sleep 4
id=$(vx machine list | awk '$2=="big" && / running / {print $1; exit}'); echo "$id" > $R/id
[ -n "$id" ] && run "vx machine exec $id -- grep MemTotal /proc/meminfo"
sleep 5
