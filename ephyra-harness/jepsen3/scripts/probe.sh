#!/usr/bin/env bash
# probe.sh: apply a scratch cluster, start server a, exercise each route once.
set -u; source "$(dirname "$0")/env.sh"
RUN=$DATA/runs/probe ROOT=s3://jepsen/j3-probe-$(date +%s)
rm -rf $RUN; mkdir -p $RUN; infra_up
apply_cluster "$ROOT" >$RUN/apply.json 2>$RUN/apply.err || { cat $RUN/apply.err; exit 1; }
start_server a "$ROOT" "$RUN"; echo $SPID > $RUN/pid; wait_ready a 60 && echo ready; echo "$ROOT" > $RUN/root
