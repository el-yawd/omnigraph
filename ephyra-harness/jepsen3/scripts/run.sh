#!/usr/bin/env bash
# run.sh NAME NEMESIS SECS SEED [CLIENTS]
#   NEMESIS: none | takeover | slowowner | drift | partition | kill
# A fresh cluster at s3://jepsen/j3-NAME, servers through toxiproxy, the branch workload, a
# quiescent final phase and the model check, in ~/.cache/jepsen3/runs/NAME.
# LEASE (s, default 4); CLEANUP_EVERY=N runs a direct cleanup (KEEP, default 3) on every Nth kill
# while the server is down (kill nemesis only); JEP_PLANT_DELETED=1 plants a recording bug.
set -u
source "$(dirname "$0")/env.sh"
NAME=$1 NEM=$2 SECS=$3 SEED=$4 NCLIENTS=${5:-5}
export LEASE=${LEASE:-4}
RUN=$DATA/runs/$NAME ROOT=s3://jepsen/j3-$NAME
rm -rf "$RUN"; mkdir -p "$RUN"
RANDOM=$SEED
infra_up
apply_cluster "$ROOT" >"$RUN/apply.json" 2>"$RUN/apply.err" || { echo "apply failed"; cat "$RUN/apply.err"; exit 1; }
declare -A PID
{ [ "$NEM" = drift ] && FAKE_RATE=${DRIFT:-0.15} start_server a "$ROOT" "$RUN" || start_server a "$ROOT" "$RUN"; }; PID[a]=$SPID
wait_ready a 60 || { echo "server a not ready"; tail "$RUN/server-a.log"; exit 1; }
log "server a ready pid ${PID[a]} lease $LEASE"
alive() { [ -n "${PID[$1]:-}" ] && kill -0 "${PID[$1]}" 2>/dev/null; }
reap() { alive $1 || { [ -n "${PID[$1]:-}" ] && { wait "${PID[$1]}" 2>/dev/null; log "server $1 pid ${PID[$1]} exited rc=$?"; }; PID[$1]=""; }; }

URLS=http://127.0.0.1:18081
case $NEM in takeover|slowowner|drift) URLS=http://127.0.0.1:18081,http://127.0.0.1:18082 ;; esac
TIMEOUT_MS=${TIMEOUT_MS:-45000}
$CLIENT clients --urls $URLS --clients $NCLIENTS --secs $SECS --seed $SEED --optimize \
  --timeout-ms $TIMEOUT_MS --hist "$RUN/events.ndjson" --side "$RUN/side.ndjson" 2>"$RUN/clients.err" &
CPID=$!
END=$(( $(date +%s) + SECS ))
owner=a other=b
while [ "$(date +%s)" -lt "$END" ]; do
  case $NEM in
  none) sleep 2 ;;
  takeover)
    sleep $(( 2 + RANDOM % 5 ))
    log "SIGSTOP $owner (pid ${PID[$owner]})"; kill -STOP ${PID[$owner]}
    reap $other
    start_server $other "$ROOT" "$RUN"; PID[$other]=$SPID; log "start $other pid ${PID[$other]}"
    if wait_ready $other $(( LEASE * 4 + 30 )); then log "$other ready"; else log "$other NOT ready"; fi
    sleep $(( 2 + RANDOM % 6 ))
    log "SIGCONT $owner"; kill -CONT ${PID[$owner]}
    sleep $(( LEASE + 2 ))
    reap $owner; alive $owner && log "WARNING $owner still alive after resume"
    t=$owner; owner=$other; other=$t ;;
  slowowner)
    # The owner's S3 requests stall in toxiproxy (already sent, not yet delivered) while the
    # other server takes over; clearing the toxic then lands them after the successor's writes.
    sleep $(( 2 + RANDOM % 5 ))
    l=$(( LEASE * 1000 * 3 + 8000 ))
    log "stall owner $owner S3 ${l}ms"
    toxic_add $owner "{\"name\":\"stallup\",\"type\":\"latency\",\"stream\":\"upstream\",\"attributes\":{\"latency\":$l}}"
    reap $other
    start_server $other "$ROOT" "$RUN"; PID[$other]=$SPID; log "start $other pid ${PID[$other]}"
    if wait_ready $other $(( LEASE * 4 + 30 )); then log "$other ready"; else log "$other NOT ready"; fi
    sleep $(( 2 + RANDOM % 4 ))
    log "release stall on $owner"; toxics_clear $owner
    sleep $(( LEASE + 3 ))
    reap $owner; alive $owner && { log "WARNING $owner still alive after stall; SIGKILL"; kill -KILL ${PID[$owner]}; reap $owner; }
    t=$owner; owner=$other; other=$t ;;
  drift)
    # Server a runs with its clocks at DRIFT (default 0.15) of real rate, so its beats come
    # further apart than b's lease and a half: b takes over while a still serves, unfenced,
    # until a's next beat finds the claim. Then b stops cleanly (releasing admission) and a
    # starts again, drifted.
    sleep $(( 3 + RANDOM % 6 ))
    reap b
    start_server b "$ROOT" "$RUN"; PID[b]=$SPID; log "start b pid ${PID[b]} beside drifted a"
    if ! wait_ready b $(( LEASE * 4 + 30 )); then
      # b kept seeing a's beats (liveness only): stop it and keep a.
      log "b NOT ready; SIGTERM b, keep a"; kill -TERM ${PID[b]}
      for i in $(seq 1 60); do alive b || break; sleep 0.5; done; alive b && kill -KILL ${PID[b]}; reap b
      continue
    fi
    log "b ready (took over drifted a)"
    for i in $(seq 1 60); do alive a || break; sleep 1; done
    reap a; alive a && { log "WARNING drifted a still alive 60s after b's takeover; SIGKILL"; kill -KILL ${PID[a]}; reap a; }
    sleep $(( 2 + RANDOM % 5 ))
    log "SIGTERM b"; kill -TERM ${PID[b]}
    for i in $(seq 1 60); do alive b || break; sleep 0.5; done; alive b && kill -KILL ${PID[b]}; reap b
    FAKE_RATE=${DRIFT:-0.15} start_server a "$ROOT" "$RUN"; PID[a]=$SPID; log "start drifted a pid ${PID[a]}"
    if wait_ready a $(( LEASE * 20 + 60 )); then log "a ready"; else log "a NOT ready"; fi ;;
  partition)
    sleep $(( 1 + RANDOM % 4 ))
    alive a || { reap a; start_server a "$ROOT" "$RUN"; PID[a]=$SPID; log "restart a pid ${PID[a]}"; wait_ready a $(( LEASE * 4 + 60 )) && log "a ready"; continue; }
    d=$(( 1 + RANDOM % 6 ))
    case $(( RANDOM % 5 )) in
      0) log "partition ${d}s"; proxy_enable a false; sleep $d; proxy_enable a true ;;
      1) l=$(( 200 + RANDOM % 2500 )); log "latency ${l}ms ${d}s"; toxic_add a "{\"type\":\"latency\",\"stream\":\"downstream\",\"attributes\":{\"latency\":$l,\"jitter\":$(( l / 2 ))}}"; toxic_add a "{\"name\":\"lup\",\"type\":\"latency\",\"stream\":\"upstream\",\"attributes\":{\"latency\":$(( l / 3 )),\"jitter\":100}}"; sleep $d; toxics_clear a ;;
      2) log "timeout-down ${d}s"; toxic_add a '{"type":"timeout","stream":"downstream","toxicity":0.5,"attributes":{"timeout":3000}}'; sleep $d; toxics_clear a ;;
      3) log "reset_peer ${d}s"; toxic_add a '{"type":"reset_peer","stream":"downstream","toxicity":0.4,"attributes":{"timeout":50}}'; sleep $d; toxics_clear a ;;
      4) log "limit_data(answers cut) ${d}s"; toxic_add a '{"type":"limit_data","stream":"downstream","toxicity":0.3,"attributes":{"bytes":200}}'; sleep $d; toxics_clear a ;;
    esac ;;
  kill)
    sleep $(( 3 + RANDOM % 10 ))
    if alive a; then log "SIGKILL a pid ${PID[a]}"; kill -KILL ${PID[a]}; fi
    reap a; NKILL=$(( ${NKILL:-0} + 1 ))
    if [ -n "${CLEANUP_EVERY:-}" ] && [ $(( NKILL % CLEANUP_EVERY )) -eq 0 ]; then
      # A SIGKILLed owner has settled: release its lock, clean up directly, release again.
      log "unlock $(unlock "$ROOT") for cleanup"; cleanup_direct "$ROOT"; log "unlock $(unlock "$ROOT") after cleanup"
    fi
    start_server a "$ROOT" "$RUN"; PID[a]=$SPID; log "restart a pid ${PID[a]}"
    wait_ready a $(( LEASE * 4 + 60 )) && log "a ready" || log "a NOT ready" ;;
  esac
done
wait $CPID
log "clients done"
toxics_clear a; toxics_clear b; proxy_enable a true; proxy_enable b true
reap a; reap b
for x in a b; do if alive $x && kill -0 ${PID[$x]} && [ "$(ps -o stat= ${PID[$x]})" != T ]; then FIN=$x; fi; done
if [ -z "${FIN:-}" ]; then start_server a "$ROOT" "$RUN"; PID[a]=$SPID; wait_ready a $(( LEASE * 4 + 60 )); FIN=a; fi
NOPS=$(wc -l < "$RUN/events.ndjson")
$CLIENT final --url http://127.0.0.1:$(port_of $FIN) --hist "$RUN/events.ndjson" --side "$RUN/side.ndjson" --first-op 10000000 > "$RUN/final.txt" 2>&1
tail -n 20 "$RUN/final.txt" | grep -v '^$' | head -20 >> "$RUN/nemesis.log"
for x in a b; do alive $x && kill -CONT ${PID[$x]} 2>/dev/null; alive $x && kill -TERM ${PID[$x]}; done
sleep 3; for x in a b; do alive $x && kill -KILL ${PID[$x]}; done
$CLIENT check --hist "$RUN/events.ndjson" --out "$RUN/check.txt" > /dev/null
cat "$RUN/check.txt" | tee "$RUN/summary.txt"
