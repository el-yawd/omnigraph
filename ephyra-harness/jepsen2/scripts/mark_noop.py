#!/usr/bin/env python3
"""mark_noop.py RUNDIR: add "noop": true to completions of read-failed transactions in a history
recorded before the client marked them, by pairing each process's completions with its
side.ndjson entries in order. Writes events.marked.ndjson."""
import collections, json, sys

run = sys.argv[1]
side = collections.defaultdict(collections.deque)
for l in open(f"{run}/side.ndjson"):
    e = json.loads(l)
    side[e["p"]].append(e)
with open(f"{run}/events.marked.ndjson", "w") as out:
    for l in open(f"{run}/events.ndjson"):
        e = json.loads(l)
        if e["type"] != "invoke":
            p = e["process"]
            if p >= 1_000_000:
                e["noop"] = e["type"] == "fail"
            else:
                s = side[p].popleft()
                assert s["type"] == e["type"], (s, e)
                if e["type"] == "fail" and s["err"].startswith("read:"):
                    e["noop"] = True
        out.write(json.dumps(e) + "\n")
