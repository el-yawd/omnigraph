#!/usr/bin/env bash
# repro-delete-displaced.sh ITER SEED: a branch delete by an owner that another server displaces
# while the delete runs. A runs with its clocks at 0.08 of real rate (libfaketime), so B takes
# the cluster over while A still serves with storage open (phase 2's drift); A's S3 path has
# LAT ms of latency so the delete is slow. Each iteration: fresh branch rN with one element on
# drifted A; DELETE /branches/rN to A; start B at once; wait for B ready and the answer; list rN
# through B; stop both. The bug: `writer_fenced` (or any error) with effects "none" while rN is
# left retirement-pending: the tombstone on rN's chain asserts no epoch and landed, the retired
# row on main asserts the epoch B now holds and was refused.
set -u; source "$(dirname "$0")/env.sh"
ITER=${1:-12}; RANDOM=${2:-1}; LAT=${LAT:-400}; export LEASE=4
NAME=repro-delete-displaced RUN=$DATA/runs/$NAME ROOT=s3://jepsen/j3-$NAME-$(date +%s)
rm -rf $RUN; mkdir -p $RUN; infra_up
apply_cluster "$ROOT" >$RUN/apply.json 2>$RUN/apply.err || exit 1
H=(-s -m 120 -H 'Omnigraph-Http-Api: 0.15' -H 'authorization: Bearer jep-token' -H 'content-type: application/json')
Q='query ins1($k0: I64, $b: String) { insert Elem { k: $k0, b: $b } }'
UA=http://127.0.0.1:18081/graphs/g UB=http://127.0.0.1:18082/graphs/g
for i in $(seq 1 $ITER); do
  b=r$i
  FAKE_RATE=0.08 start_server a "$ROOT" "$RUN"; PA=$SPID
  wait_ready a 120 >/dev/null || { echo "iter $i: a not ready"; kill -KILL $PA; continue; }
  curl "${H[@]}" $UA/branches -d "{\"name\":\"$b\",\"from\":\"main\"}" >/dev/null
  curl "${H[@]}" $UA/mutate -d "$(python3 -c 'import json,sys;print(json.dumps({"query":sys.argv[1],"name":"ins1","branch":sys.argv[2],"params":{"k0":int(sys.argv[3]),"b":sys.argv[2]}}))' "$Q" $b $i)" >/dev/null
  toxic_add a "{\"name\":\"lat\",\"type\":\"latency\",\"stream\":\"upstream\",\"attributes\":{\"latency\":$LAT}}"
  sleep 0.$(( RANDOM % 10 ))
  curl "${H[@]}" -XDELETE $UA/branches/$b > $RUN/ans-$i.json & CURL=$!
  start_server b "$ROOT" "$RUN"; PB=$SPID
  if wait_ready b 60 >/dev/null; then took=took_over; else took=b_refused; fi
  wait $CURL; toxics_clear a
  st=$(curl "${H[@]}" "$( [ $took = took_over ] && echo $UB || echo $UA )/branches?detailed=true" | python3 -c "
import json,sys
try: d=json.load(sys.stdin)
except Exception: print('unlisted'); raise SystemExit
x=[e for e in d.get('details',[]) if e['name']=='$b']
print('absent' if not x else ('retiring' if x[0].get('retirement_pending') else ('not_ready' if x[0].get('head') is None else 'ready')))")
  ans=$(python3 -c "
import json
try: d=json.load(open('$RUN/ans-$i.json'))
except Exception: print('no answer'); raise SystemExit
print(d.get('code','ok'), (d.get('disposition') or {}).get('effects','-'), (d.get('error') or '')[:150])")
  echo "iter $i $took | answer: $ans | $b: $st" | tee -a $RUN/results.txt
  kill -TERM $PB 2>/dev/null; kill -KILL $PA 2>/dev/null; sleep 3; kill -KILL $PB 2>/dev/null
  wait $PA $PB 2>/dev/null
  l=$(lock_id "$ROOT"); [ -n "$l" ] && direct $BIN/omnigraph --target "$ROOT" cluster force-unlock "$l" >/dev/null 2>&1
done
grep -c 'none.*| r[0-9]*: retiring' $RUN/results.txt | sed 's/^/effects-none-but-retiring: /'
