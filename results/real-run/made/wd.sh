#!/bin/bash
# wd.sh: 55 minutes after a recording began nothing of it may be left: what still runs is ended, and no machine stays.
cd ~/lab/demo; . ~/lab/two/real/env.sh; sleep 3300
if pgrep -f "go2.sh qwen" > /dev/null; then pkill -f "go2.sh qwen"; pkill -f "rec.py run/"; sudo pkill -f "tail -n \+1 -f /run/virtax/vmm"; sudo pkill -f hold.py; rm -f ~/lab/in/no-thrift; echo "ended by wd.sh $(date -u +%T)" >> run/did.txt; fi
for m in $(vx machine list | awk '/mch_/ {print $1}'); do vx machine stop $m > /dev/null 2>&1; sleep 25; vx machine remove $m >> run/end.txt 2>&1; done
