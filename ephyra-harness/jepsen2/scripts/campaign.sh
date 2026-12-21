#!/usr/bin/env bash
# campaign.sh: the phase-2 runs, one after another. Each line: NAME NEMESIS SECS SEED CLIENTS LEASE
cd "$(dirname "$0")"
while read -r name nem secs seed clients lease; do
  [ -z "$name" ] && continue
  [ -f /home/yawd/.cache/jepsen2/runs/$name/summary.txt ] && grep -q 'elle' /home/yawd/.cache/jepsen2/runs/$name/summary.txt && continue
  echo "=== $name $(date +%T)"
  LEASE=$lease MODEL2=serializable ./run.sh $name $nem $secs $seed $clients > /home/yawd/.cache/jepsen2/$name.out 2>&1
  grep -E 'events|elle' /home/yawd/.cache/jepsen2/$name.out
done <<'RUNS'
takeover-s2 takeover 600 12 4 4
slowowner-s1 slowowner 900 21 4 4
slowowner-s2 slowowner 900 22 6 4
partition-l4-s1 partition 900 31 4 4
partition-l10-s2 partition 900 32 4 10
partition-l10-s3 partition 900 33 6 10
kill-s1 kill 600 41 4 4
kill-s2 kill 600 42 6 4
RUNS
echo "=== campaign done $(date +%T)"
