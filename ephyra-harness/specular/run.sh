#!/usr/bin/env bash
# run.sh MODULE CONFIG [SECONDS]: one TLC check with a small heap and its state files on disk, not in /tmp.
cd "$(dirname "$0")/model" || exit 2
S=../../../.claude/skills/specular-lite/scripts
rm -f ../output/$2.log ../output/$2.log.*
timeout "${3:-100}" python3 $S/tlc.py check "$1.tla" --config "$2.cfg" --log "../output/$2.log" \
  --workers "${WORKERS:-2}" --heap "${HEAP:-900m}" -- -metadir "../output/states-$2" >/dev/null
echo "== $2 exit $? $(grep -aE 'is violated|No error|distinct states found|depth of|^Error: [^TI]' "../output/$2.log" | tail -4 | tr '\n' ' ')"
rm -rf "../output/states-$2"
