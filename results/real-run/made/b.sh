#!/bin/bash
# b.sh NAME: the terminal that shows what the machine says: first what cluster/model.sh tells, then each token as it comes.
cd ~/lab/demo; . ~/lab/two/real/env.sh; R=run name=$1 id=$(cat $R/id)
P=$'\e[1;32m'"$(whoami)@$(hostname)"$'\e[0m:\e[1;34m~/lab/demo\e[0m$ '
run() { printf '%s%s\n' "$P" "$1"; eval "$1"; }
sleep 1
run "sed -u '/the model is ready/q' <(vx machine logs --follow $id)"
sleep 1
run "vx machine exec $id -- tail -n +1 -f /tmp/tokens | ./words"
