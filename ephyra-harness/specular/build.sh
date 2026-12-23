#!/usr/bin/env bash
# build.sh JOBS: compile the reproduction tests under a memory cap, reusing the repository's target/.
cd "$(dirname "$0")/repro" || exit 2
export CARGO_TARGET_DIR=/home/yawd/Projects/omnigraph/target
nice -n 5 systemd-run --user --scope -q -p MemoryMax=6G -p MemorySwapMax=1G \
  cargo test --offline "-j${1:-3}" --test held_hint --test s1 --test s2 --no-run > ../output/repro-build.log 2>&1
echo "exit $?" >> ../output/repro-build.log; tail -6 ../output/repro-build.log
