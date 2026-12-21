#!/usr/bin/env bash
# campaign5.sh: rerun the delete reproducer, whose first attempt after the reboot never got a
# server ready (its lease fenced before the first heartbeat while RustFS warmed up).
cd "$(dirname "$0")"
until grep -q 'campaign4 done' /home/yawd/.cache/jepsen3/campaign4.log; do sleep 10; done
PAUSE_MAX=3000 ./repro-delete-fenced.sh 25 7 delete > /home/yawd/.cache/jepsen3/repro-delete.out 2>&1
PAUSE_MAX=9000 ./repro-delete-fenced.sh 25 9 merge > /home/yawd/.cache/jepsen3/repro-merge2.out 2>&1
echo "=== campaign5 done $(date +%T)"
