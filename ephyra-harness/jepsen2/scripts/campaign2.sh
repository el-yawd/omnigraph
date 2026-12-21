#!/usr/bin/env bash
# campaign2.sh: the clock-drift runs, after campaign.sh finishes.
cd "$(dirname "$0")"
until grep -q 'campaign done' /home/yawd/.cache/jepsen2/campaign.log; do sleep 10; done
while read -r name secs seed clients drift; do
  [ -z "$name" ] && continue
  echo "=== $name $(date +%T)"
  DRIFT=$drift LEASE=4 MODEL2=serializable ./run.sh $name drift $secs $seed $clients > /home/yawd/.cache/jepsen2/$name.out 2>&1
  grep -E 'events|elle' /home/yawd/.cache/jepsen2/$name.out
done <<'RUNS'
drift-s1 600 51 4 0.15
drift-s2 600 52 6 0.15
RUNS
echo "=== campaign2 done $(date +%T)"
