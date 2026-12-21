#!/usr/bin/env python3
"""table.py RUN...: one NOTES.md row per run from check.txt and nemesis.log."""
import ast, os, re, sys
D = os.path.expanduser("~/.cache/jepsen3/runs")
KINDS = ["insert", "read", "create", "delete", "merge", "merge+delete", "list", "optimize", "cleanup", "snap"]
for name in sys.argv[1:]:
    c = open(f"{D}/{name}/check.txt").read()
    n = open(f"{D}/{name}/nemesis.log").read()
    ops = c.splitlines()[0]
    cells = []
    for k in KINDS:
        m = re.search(r"(?:: |; )" + re.escape(k) + r" (\{[^}]*\})", ops)
        d = ast.literal_eval(m.group(1)) if m else {}
        cells.append("/".join(str(d.get(t, 0)) for t in ("ok", "fail", "info")))
    faults = {"kills": n.count("SIGKILL"), "pauses": n.count("SIGSTOP"), "stalls": n.count("stall owner"),
              "toxics": len(re.findall(r" (partition|latency|timeout-down|reset_peer|limit_data)", n)),
              "takeovers": n.count("took over"),
              "cleanups": n.count("cleanup rc=0")}
    f = ", ".join(f"{v} {k}" for k, v in faults.items() if v and k != "takeovers") + (f", {faults['takeovers']} live takeovers" if "drift" in name else "")
    viol = [l.split(":")[0].replace("check ", "") for l in c.splitlines() if l.startswith("check ") and "violations" in l]
    res = "valid" if "RESULT valid" in c else "INVALID: " + ", ".join(viol)
    print(f"| `{name}` | " + " | ".join(cells) + f" | {f} | {res} |")
