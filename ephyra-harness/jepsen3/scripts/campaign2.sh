#!/usr/bin/env bash
# campaign2.sh: the conflict rounds, after campaign.sh finishes.
cd "$(dirname "$0")"
until grep -q 'campaign done' /home/yawd/.cache/jepsen3/campaign.log; do sleep 10; done
./conflicts.sh conflicts-none none 120 61 > /home/yawd/.cache/jepsen3/conflicts-none.out 2>&1
./conflicts.sh conflicts-kill kill 600 62 > /home/yawd/.cache/jepsen3/conflicts-kill.out 2>&1
echo "=== campaign2 done $(date +%T)"
