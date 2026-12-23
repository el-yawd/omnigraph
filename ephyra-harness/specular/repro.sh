#!/usr/bin/env bash
# repro.sh: run each reproduction test in its own process, side by side, after build.sh.
# All are EXPECTED to fail while the bugs exist, except the control, which must pass.
# s1 and s2 are the minimal tests the issues cite; held_hint has the other triggers.
cd "$(dirname "$0")/repro" || exit 2
mkdir -p ../output/tmp
for f in s1 s2 held_hint; do
  B=$(ls -t /home/yawd/Projects/omnigraph/target/debug/deps/$f-* | grep -v '\.d$' | head -1)
  for t in $("$B" --list 2>/dev/null | sed -n 's/: test$//p'); do
    (TMPDIR=$PWD/../output/tmp timeout 60 "$B" --exact "$t" --nocapture > "../output/repro-$t.log" 2>&1
     echo "exit $?" >> "../output/repro-$t.log"; echo "$t: $(tail -1 "../output/repro-$t.log")") &
  done
done; wait
