#!/usr/bin/env python3
"""tally.py RUNDIR: transactions by outcome, server and error class (from side.ndjson)."""
import collections, json, re, sys

run = sys.argv[1]
c = collections.Counter()
for line in open(f"{run}/side.ndjson"):
    e = json.loads(line)
    err = e.get("err", "")
    # error class: the status/code/effects prefix, or the transport kind
    m = re.match(r"(read: )?(\d{3} \S+ effects=\S+|connect|transport|body \d+|\d{3} (without|unparsable))", err)
    key = m.group(0) if m else err[:60]
    c[(e["type"], e["url"].rsplit(":", 1)[-1], key)] += 1
for (ty, port, key), n in sorted(c.items()):
    print(f"{n:7d}  {ty:5s} :{port}  {key}")
