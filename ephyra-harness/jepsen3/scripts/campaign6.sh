#!/usr/bin/env bash
cd "$(dirname "$0")"
until grep -q 'campaign5 done' /home/yawd/.cache/jepsen3/campaign5.log; do sleep 10; done
./repro-delete-displaced.sh 12 5 > /home/yawd/.cache/jepsen3/repro-displaced.out 2>&1
echo "=== campaign6 done $(date +%T)"
