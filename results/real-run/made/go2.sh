#!/bin/bash
# go2.sh NAME: as go.sh, but the questions are asked twice, only the sixth answer is shown token by token, and the lending
# program is killed CUT tokens into that one.
# go.sh NAME: two terminals are recorded (run/a.cast, run/b.cast) while a model runs in one machine on vxlab and good-fire, and
# good-fire's lending program is killed CUT tokens into the third answer. run/did.txt says what was done when.
cd ~/lab/demo; . ~/lab/two/real/env.sh; R=run name=${1:-qwen}; rm -rf $R; mkdir -p $R
export MEM=${MEM:-34304M} SCRIPT=${SCRIPT:-model.sh} CUT=${CUT:-30}
export URL=${URL:-https://huggingface.co/ggml-org/Qwen3-30B-A3B-Thinking-2507-Q8_0-GGUF/resolve/main/qwen3-30b-a3b-thinking-2507-q8_0.gguf}
say() { echo "$(date -u +%T.%N | cut -c1-12) $*" | tee -a $R/did.txt; }
for m in $(vx machine list | awk '/ stopped /{print $1}'); do vx machine remove $m > /dev/null 2>&1; done
if [ "$MEM" = 34304M ]; then # what model-run.sh does before a machine that needs all the room there is
  touch ~/lab/in/no-thrift; trap 'rm -f ~/lab/in/no-thrift; sudo pkill -f hold.py' EXIT
  sync; echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
  for i in 1 2 3; do timeout 8 sudo sh -c 'echo 200M > "/sys/fs/cgroup/system.slice/system-vxlab\\x2dvm.slice/vxlab-vm@ctl-two.service/memory.reclaim"' 2> /dev/null; done
  (cd ~/lab/two/real; sudo timeout 14 python3 hold.py 2600 > /dev/null 2>&1)
  for i in $(seq 40); do [ "$(vx node get server-1 | awk '/Memory in use/ {print ($5 == "GiB" ? $4 * 1024 : $4) < 1536}')" = 1 ] && break; sleep 1; done
fi
{ date -u; vx node list; vx node get server-1; free -m; boxd machine exec good-fire -- 'free -m; pgrep -fa "[v]irtax-vmm"'; } > $R/before.txt 2>&1
say "a begins"; python3 rec.py $R/a.cast 100 24 ./a2.sh $name & a=$!
until [ -e $R/created ] || ! kill -0 $a 2> /dev/null; do sleep 0.2; done
[ -s $R/id ] || { say "it does not run"; exit 1; }
id=$(cat $R/id)
(vx machine logs --follow $id > $R/log.txt 2>&1 &)
say "b begins"; python3 rec.py $R/b.cast 100 24 ./b2.sh $name & b=$!
for i in $(seq 1800); do [ "$(grep -c 'a second' $R/log.txt)" -ge 3 ] && break; sleep 1; done
touch $R/again; say "cue: again"
for i in $(seq 9000); do [ "$(grep -c 'a second' $R/log.txt)" -ge 5 ] && break; sleep 0.2; done
pkill -INT -P "$(cat $R/bpid)" -f "vx machine logs"; say "cue: stream"
until [ -e $R/stream ] && [ "$(cut -d' ' -f1 $R/progress 2> /dev/null)" = 1 ] && [ "$(cut -d' ' -f2 $R/progress)" -ge $CUT ]; do
  sleep 0.1; kill -0 $b 2> /dev/null || { say "b ended early"; break; }; done
touch $R/cut; say "cue: cut"
for i in $(seq 900); do [ "$(grep -c 'a second' $R/log.txt)" -ge 6 ] && break; sleep 2; done
say "six answers"; sleep 4
timeout 60 vx machine exec $id -- cat /tmp/tokens > $R/tokens.txt 2>&1
sudo cp "$(cat $R/logpath)" $R/vmm.log; sudo chown $USER $R/vmm.log
touch $R/close; say "cue: close"
for i in $(seq 600); do grep -q "done:" $R/log.txt && break; sleep 1; done
say "done is said"
for i in $(seq 30); do kill -0 $a 2> /dev/null || break; sleep 1; done; sleep 2
pkill -f "rec.py $R/" ; sudo pkill -f "tail -n \+1 -f /run/virtax/vmm"
vx machine stop $id > /dev/null 2>&1; for i in $(seq 40); do vx machine list | grep "$id" | grep -vq "→" && break; sleep 1; done
vx machine remove $id >> $R/end.txt 2>&1; { date -u; vx node list; vx machine list; } >> $R/end.txt 2>&1; say "over"
