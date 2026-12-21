#!/usr/bin/env bash
# campaign.sh: the phase-3 runs, one after another. Each line: NAME NEMESIS SECS SEED CLIENTS LEASE CLEANUP_EVERY DRIFT
cd "$(dirname "$0")"
while read -r name nem secs seed clients lease ce drift; do
  [ -z "$name" ] && continue
  [ -s /home/yawd/.cache/jepsen3/runs/$name/summary.txt ] && continue
  echo "=== $name $(date +%T)"
  env LEASE=$lease ${ce:+$( [ "$ce" != - ] && echo CLEANUP_EVERY=$ce)} ${drift:+$( [ "$drift" != - ] && echo DRIFT=$drift)} ./run.sh $name $nem $secs $seed $clients > /home/yawd/.cache/jepsen3/$name.out 2>&1
  grep -E 'violations|RESULT' /home/yawd/.cache/jepsen3/runs/$name/summary.txt
done <<'RUNS'
kill-s1 kill 900 41 5 4 3 -
takeover-s1 takeover 600 11 5 4 - -
slowowner-s1 slowowner 600 21 5 4 - -
partition-l4-s1 partition 900 31 5 4 - -
drift-s1 drift 500 51 5 4 - 0.15
kill-s2 kill 900 42 6 4 2 -
takeover-s2 takeover 600 12 6 4 - -
slowowner-s2 slowowner 600 22 6 4 - -
partition-l10-s2 partition 900 32 6 10 - -
drift-s2 drift 500 52 6 4 - 0.08
RUNS
echo "=== campaign done $(date +%T)"
