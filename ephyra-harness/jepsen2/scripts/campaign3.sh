#!/usr/bin/env bash
# campaign3.sh: a stronger clock-drift run, after campaign2.sh finishes.
cd "$(dirname "$0")"
until grep -q 'campaign2 done' /home/yawd/.cache/jepsen2/campaign2.log; do sleep 10; done
while read -r name secs seed clients drift; do
  [ -z "$name" ] && continue
  echo "=== $name $(date +%T)"
  DRIFT=$drift LEASE=4 MODEL2=serializable ./run.sh $name drift $secs $seed $clients > /home/yawd/.cache/jepsen2/$name.out 2>&1
  grep -E 'events|elle' /home/yawd/.cache/jepsen2/$name.out
done <<'RUNS'
drift-s3 600 53 4 0.08
RUNS
echo "=== campaign3 done $(date +%T)"
