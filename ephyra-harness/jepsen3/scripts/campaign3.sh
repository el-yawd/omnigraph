#!/usr/bin/env bash
# campaign3.sh: the delete-fenced reproducers, after campaign2.sh finishes.
cd "$(dirname "$0")"
until grep -q 'campaign2 done' /home/yawd/.cache/jepsen3/campaign2.log; do sleep 10; done
./repro-delete-fenced.sh 25 7 delete > /home/yawd/.cache/jepsen3/repro-delete.out 2>&1
./repro-delete-fenced.sh 25 8 merge > /home/yawd/.cache/jepsen3/repro-merge.out 2>&1
echo "=== campaign3 done $(date +%T)"
