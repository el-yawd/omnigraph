#!/usr/bin/env bash
# campaign4.sh: what remained after the host rebooted at about 21:50 (partition-l10-s2 died
# mid-run and reruns under a fresh root as partition-l10-s2b).
cd "$(dirname "$0")"
L=/home/yawd/.cache/jepsen3
./repro-delete-fenced.sh 25 7 delete > $L/repro-delete.out 2>&1; echo "repro delete done $(date +%T)"
./repro-delete-fenced.sh 25 8 merge > $L/repro-merge.out 2>&1; echo "repro merge done $(date +%T)"
LEASE=10 ./run.sh partition-l10-s2b partition 900 32 6 > $L/partition-l10-s2b.out 2>&1; grep -E 'violations|RESULT' $L/runs/partition-l10-s2b/summary.txt
LEASE=4 DRIFT=0.08 ./run.sh drift-s2 drift 500 52 6 > $L/drift-s2.out 2>&1; grep -E 'violations|RESULT' $L/runs/drift-s2/summary.txt
./conflicts.sh conflicts-none none 120 61 > $L/conflicts-none.out 2>&1; cat $L/runs/conflicts-none/summary.txt
./conflicts.sh conflicts-kill kill 600 62 > $L/conflicts-kill.out 2>&1; cat $L/runs/conflicts-kill/summary.txt
echo "=== campaign4 done $(date +%T)"
