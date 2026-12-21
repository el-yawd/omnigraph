# Sourced by every script. Data under ~/.cache/jepsen3 (not tmpfs); RustFS and toxiproxy are the phase-2 containers.
export J3=/home/yawd/Projects/omnigraph/ephyra-harness/jepsen3
export DATA=/home/yawd/.cache/jepsen3
export BIN=/home/yawd/Projects/omnigraph/target/debug
export CLIENT=$J3/target/release/omnigraph-jepsen3
export AWS_ACCESS_KEY_ID=jepsen AWS_SECRET_ACCESS_KEY=jepsen-secret AWS_REGION=us-east-1
export AWS_ALLOW_HTTP=true AWS_S3_FORCE_PATH_STYLE=true
export RUST_MIN_STACK=268435456
# libfaketime built from source; FAKE_RATE (unset: real clock) scales a server's clocks.
export FAKETIME_LIB=/home/yawd/.cache/jepsen2/src/libfaketime/src/libfaketimeMT.so.1
TOXI=http://127.0.0.1:18474
# Server X in {a,b}: HTTP port and the toxiproxy port in front of RustFS (19100).
port_of() { [ "$1" = a ] && echo 18081 || echo 18082; }
s3port_of() { [ "$1" = a ] && echo 19201 || echo 19202; }

infra_up() {
  docker start jep2-rustfs jep2-toxi >/dev/null 2>&1 || true
  for x in a b; do
    curl -s -XDELETE $TOXI/proxies/s3$x >/dev/null
    curl -s -XPOST $TOXI/proxies -d "{\"name\":\"s3$x\",\"listen\":\"127.0.0.1:$(s3port_of $x)\",\"upstream\":\"127.0.0.1:19100\"}" >/dev/null
  done
}

# apply ROOT: a fresh cluster at ROOT, written directly to RustFS (no proxy).
apply_cluster() {
  AWS_ENDPOINT_URL=http://127.0.0.1:19100 AWS_ENDPOINT_URL_S3=http://127.0.0.1:19100 \
    $BIN/omnigraph cluster apply --target "$1" --config $J3/cluster --as act-jep --json
}

# start_server X ROOT RUNDIR: start server X (clock scaled by FAKE_RATE when set) in the background through its proxy; its pid in SPID.
start_server() {
  local x=$1 root=$2 dir=$3 s3=http://127.0.0.1:$(s3port_of $1)
  AWS_ENDPOINT_URL=$s3 AWS_ENDPOINT_URL_S3=$s3 \
  OMNIGRAPH_SERVER_BEARER_TOKENS_JSON='{"act-jep":"jep-token"}' \
  OMNIGRAPH_CLUSTER_LEASE_SECONDS=${LEASE:-4} OMNIGRAPH_OPERATION_ROUTES=true \
    ${FAKE_RATE:+env LD_PRELOAD=$FAKETIME_LIB FAKETIME="+0 x$FAKE_RATE"} \
    $BIN/omnigraph-server --cluster "$root" --bind 127.0.0.1:$(port_of $x) \
    >>"$dir/server-$x.log" 2>&1 &
  SPID=$!
}

# wait_ready X SECS: 0 when /readyz answers 200 within SECS.
wait_ready() {
  local i
  for i in $(seq 1 $(( $2 * 2 ))); do
    [ "$(curl -s -o /dev/null -w '%{http_code}' 127.0.0.1:$(port_of $1)/readyz)" = 200 ] && return 0
    sleep 0.5
  done
  return 1
}

toxic_add() { curl -s -XPOST $TOXI/proxies/s3$1/toxics -d "$2" >/dev/null; }
toxics_clear() { for t in $(curl -s $TOXI/proxies/s3$1/toxics | python3 -c 'import sys,json;[print(t["name"]) for t in json.load(sys.stdin)]'); do curl -s -XDELETE $TOXI/proxies/s3$1/toxics/$t >/dev/null; done; }
proxy_enable() { curl -s -XPOST $TOXI/proxies/s3$1 -d "{\"enabled\":$2}" >/dev/null; }
log() { echo "$(date +%T.%3N) $*" | tee -a "$RUN/nemesis.log"; }

# Direct S3 for CLI commands on the root (no proxy).
direct() { AWS_ENDPOINT_URL=http://127.0.0.1:19100 AWS_ENDPOINT_URL_S3=http://127.0.0.1:19100 "$@"; }
lock_id() { direct $BIN/omnigraph --target "$1" cluster status --json 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin).get("lock_id") or "")'; }
unlock() { local l; l=$(lock_id "$1"); [ -n "$l" ] && direct $BIN/omnigraph --target "$1" cluster force-unlock "$l" >/dev/null 2>&1; echo "$l"; }
# hist_line JSON: one O_APPEND line in the run's history (short lines are written whole).
NEMID=20000000
hist_line() { printf '%s\n' "$1" >> "$RUN/events.ndjson"; }
# cleanup_direct ROOT: a direct cleanup recorded in the history, while no server runs.
cleanup_direct() {
  NEMID=$((NEMID + 1))
  hist_line "{\"id\":$NEMID,\"p\":2000000,\"type\":\"invoke\",\"f\":\"cleanup\",\"keep\":${KEEP:-3}}"
  local out rc
  out=$(direct timeout 300 $BIN/omnigraph cleanup --target "$1" --graph g --keep ${KEEP:-3} --confirm --yes --claim --as act-jep --json 2>>"$RUN/cleanup.err"); rc=$?
  echo "$out" >> "$RUN/cleanup.json"
  local ty=ok; [ $rc -ne 0 ] && ty=info
  local sum; sum=$(echo "$out" | python3 -c 'import json,sys
try:
  d=json.load(sys.stdin); print(sum(x.get("old_versions_removed",0) for x in d.get("datasets",[])))
except Exception: print(-1)')
  hist_line "{\"id\":$NEMID,\"p\":2000000,\"type\":\"$ty\",\"f\":\"cleanup\",\"keep\":${KEEP:-3},\"rc\":$rc,\"removed\":$sum}"
  log "cleanup rc=$rc removed_versions=$sum"
}
