#!/bin/bash
# b2.sh NAME: the terminal that shows what the machine says. What cluster/model.sh tells is followed until go2.sh ends that
# after the fifth answer (as Ctrl-C would); the sixth answer is shown token by token as it comes.
cd ~/lab/demo; . ~/lab/two/real/env.sh; R=run name=$1 id=$(cat $R/id); echo $$ > $R/bpid
P=$'\e[1;32m'"$(whoami)@$(hostname)"$'\e[0m:\e[1;34m~/lab/demo\e[0m$ '
run() { printf '%s%s\n' "$P" "$1"; eval "$1"; }
sleep 1
run "vx machine logs --follow $id"
touch $R/stream
run "vx machine exec $id -- tail -n 1 -f /tmp/tokens | ./words"
