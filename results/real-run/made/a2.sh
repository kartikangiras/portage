#!/bin/bash
# a2.sh NAME: as a.sh, and after three answers the questions are asked once more.
# a.sh NAME: the terminal in which the servers are asked, the machine is made and the other server's lending program is killed.
# go.sh says when, with files in run/. Every command is shown as it is run.
cd ~/lab/demo; . ~/lab/two/real/env.sh; R=run name=$1
P=$'\e[1;32m'"$(whoami)@$(hostname)"$'\e[0m:\e[1;34m~/lab/demo\e[0m$ '
run() { printf '%s%s\n' "$P" "$1"; eval "$1"; }
sleep 2
run 'vx node list'; sleep 4
run 'free -g | sed -n 1,2p'; sleep 4
run "boxd machine exec good-fire -- free -g | sed -n 2p"; sleep 4
disk=$(vx disk list | awk '$2=="llama" {print $1; exit}'); net=$(vx network list | awk '$2=="lab" {print $1; exit}')
run "vx machine create $disk --name $name --cpus 2 --memory $MEM --net eth0=$net --command bash --wait -- -c \"\$(cat $SCRIPT)\" model $URL 200 | head -n 9"
id=$(vx machine list | awk -v n="$name" '$2==n && / running / {print $1; exit}'); echo "$id" > $R/id; touch $R/created
sleep 4
log=$(sudo sh -c "grep -l 'the machine is started' /run/virtax/vmm/*.log | xargs ls -t | head -1"); echo "$log" > $R/logpath
run "sudo tail -n +1 -f $log | grep --line-buffered -E 'lends to the machine|is gone|lay on the disk' | cut -c12-200 &"
until [ -e $R/again ]; do sleep 0.2; done
run "vx machine exec $id -- touch /tmp/ask"
until [ -e $R/cut ]; do sleep 0.2; done
run "boxd machine exec good-fire -- 'sudo pkill -KILL -x virtax-vmm'"
date +%s.%N > $R/cut.at
until [ -e $R/close ]; do sleep 0.5; done
run "vx machine exec $id -- touch /tmp/close"
sleep 1
run "sed -n -u '/a second/p; /done:/{p;q}' <(vx machine logs --follow $id 2> /dev/null)"
sleep 3
sudo pkill -f "tail -n \+1 -f $log"
