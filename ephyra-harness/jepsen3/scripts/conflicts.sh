#!/usr/bin/env bash
# conflicts.sh NAME NEMESIS(none|kill) SECS SEED: the keyed-upsert conflict rounds (merge:2,
# merge:5) against server a, optionally SIGKILLed and restarted every 3-12 s.
set -u
source "$(dirname "$0")/env.sh"
NAME=$1 NEM=$2 SECS=$3 SEED=$4
export LEASE=${LEASE:-4}
RUN=$DATA/runs/$NAME ROOT=s3://jepsen/j3-$NAME
rm -rf "$RUN"; mkdir -p "$RUN"; RANDOM=$SEED
infra_up
apply_cluster "$ROOT" >"$RUN/apply.json" 2>"$RUN/apply.err" || { echo "apply failed"; exit 1; }
start_server a "$ROOT" "$RUN"; PIDA=$SPID; wait_ready a 60 || exit 1
log "server a ready"
$CLIENT conflicts --url http://127.0.0.1:18081 --secs $SECS --out "$RUN/conflicts.ndjson" 2>"$RUN/clients.err" &
CPID=$!
END=$(( $(date +%s) + SECS ))
while [ "$(date +%s)" -lt "$END" ]; do
  if [ "$NEM" = kill ]; then
    sleep $(( 3 + RANDOM % 10 ))
    log "SIGKILL a"; kill -KILL $PIDA; wait $PIDA 2>/dev/null
    start_server a "$ROOT" "$RUN"; PIDA=$SPID; wait_ready a $(( LEASE * 4 + 60 )) && log "a ready"
  else sleep 2; fi
done
wait $CPID
kill -TERM $PIDA; sleep 2; kill -KILL $PIDA 2>/dev/null
python3 - "$RUN/conflicts.ndjson" <<'PY' | tee "$RUN/summary.txt"
import json,sys,collections
c=collections.Counter(); bad=[]
for l in open(sys.argv[1]):
    e=json.loads(l); c[e["verdict"].split(" ")[0]]+=1
    if e["verdict"].startswith("VIOLATION"): bad.append(e)
    for s in e["steps"]:
        if s["step"]=="merge c2" and s["type"]=="fail": c["c2 refusal: "+s["v"]["err"][:60]]+=1
print(dict(c)); print("violations",len(bad))
for b in bad[:3]: print(json.dumps(b)[:1500])
PY
