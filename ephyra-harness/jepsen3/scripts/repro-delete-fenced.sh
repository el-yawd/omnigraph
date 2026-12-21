#!/usr/bin/env bash
# repro-delete-fenced.sh ITER SEED [MODE]: a branch delete interrupted by its server fencing
# itself between the tombstone on the branch's chain and the retired row on main.
#   MODE delete (default): DELETE /branches/rN.  MODE merge: merge rN into main with delete_branch.
# Each iteration: fresh branch rN with one element; 150 ms latency on A's S3 path (widens the
# window); send the request; after a random 0-PAUSE_MAX ms SIGSTOP A for 5 s (past its 4 s lease);
# SIGCONT (A fences itself at once, fence=Lapsed, answers, exits 2); restart A (it takes over its
# own lock); list rN. PAUSE_MAX (ms, default 1500) bounds the pause point. Prints the answer's code/effects and rN's state.
# The bug: an answer with effects "none" while rN is left retirement-pending (`branch_deleted`).
set -u; source "$(dirname "$0")/env.sh"
ITER=${1:-20}; RANDOM=${2:-1}; MODE=${3:-delete}; export LEASE=4
NAME=repro-delete-$MODE RUN=$DATA/runs/$NAME ROOT=s3://jepsen/j3-$NAME-$(date +%s)
rm -rf $RUN; mkdir -p $RUN; infra_up
apply_cluster "$ROOT" >$RUN/apply.json 2>$RUN/apply.err || exit 1
start_server a "$ROOT" "$RUN"; PA=$SPID; wait_ready a 60 || exit 1
H=(-s -m 90 -H 'Omnigraph-Http-Api: 0.15' -H 'authorization: Bearer jep-token' -H 'content-type: application/json')
U=http://127.0.0.1:18081/graphs/g
Q='query ins1($k0: I64, $b: String) { insert Elem { k: $k0, b: $b } }'
for i in $(seq 1 $ITER); do
  b=r$i
  curl "${H[@]}" $U/branches -d "{\"name\":\"$b\",\"from\":\"main\"}" >/dev/null
  curl "${H[@]}" $U/mutate -d "$(python3 -c 'import json,sys;print(json.dumps({"query":sys.argv[1],"name":"ins1","branch":sys.argv[2],"params":{"k0":int(sys.argv[3]),"b":sys.argv[2]}}))' "$Q" $b $i)" >/dev/null
  toxic_add a '{"name":"lat","type":"latency","stream":"upstream","attributes":{"latency":150}}'
  if [ "$MODE" = merge ]; then
    curl "${H[@]}" $U/branches/merge -d "{\"source\":\"$b\",\"target\":\"main\",\"delete_branch\":true}" > $RUN/ans-$i.json &
  else
    curl "${H[@]}" -XDELETE $U/branches/$b > $RUN/ans-$i.json &
  fi
  CURL=$!
  d=$(( (RANDOM * 32768 + RANDOM) % ${PAUSE_MAX:-1500} )); sleep $(python3 -c "print($d/1000)")
  kill -STOP $PA; sleep 5; kill -CONT $PA; wait $CURL
  toxics_clear a; wait $PA 2>/dev/null
  start_server a "$ROOT" "$RUN"; PA=$SPID; wait_ready a 60 >/dev/null
  st=$(curl "${H[@]}" "$U/branches?detailed=true" | python3 -c "
import json,sys; d=json.load(sys.stdin); x=[e for e in d.get('details',[]) if e['name']=='$b']
print('absent' if not x else ('retiring' if x[0].get('retirement_pending') else ('not_ready' if x[0].get('head') is None else 'ready')))")
  ans=$(python3 -c "
import json
try: d=json.load(open('$RUN/ans-$i.json'))
except Exception: print('no answer'); raise SystemExit
e=d.get('branch_delete_error_details') or d
if 'outcome' in d: print('merge', d['outcome'], 'branch_deleted=%s'%d.get('branch_deleted'), end=' ')
print(e.get('code','ok'), (e.get('disposition') or {}).get('effects','-'), (e.get('error') or '')[:160])")
  echo "iter $i pause@${d}ms | answer: $ans | $b: $st" | tee -a $RUN/results.txt
done
kill -KILL $PA 2>/dev/null
grep -c 'none.*| r[0-9]*: retiring' $RUN/results.txt | sed 's/^/effects-none-but-retiring: /'
