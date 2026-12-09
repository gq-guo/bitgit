#!/usr/bin/env python3
"""Summarize a GIT_TRACE2_EVENT file written while one bitgit command ran.

trace2sum.py FILE [WALL_MS]
Prints each git process bitgit started directly (top-level sid) with its
duration, then: process count, summed git time, the union of their
intervals (time when at least one git ran), and - given WALL_MS - the
remainder, which is bitgit's own time plus process start-up gaps.
Nested git processes (e.g. upload-pack under fetch) are folded into
their top-level parent.
"""
import json, sys
from datetime import datetime

def ts(s): return datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()

procs = {}
for line in open(sys.argv[1]):
    try: e = json.loads(line)
    except ValueError: continue
    sid = e.get("sid", ""); top = sid.split("/")[0]
    p = procs.setdefault(top, {"argv": None, "t0": None, "t1": None, "children": 0})
    if e["event"] == "start" and "/" not in sid:
        p["argv"] = e["argv"]; p["t0"] = ts(e["time"])
    elif e["event"] == "start":
        p["children"] += 1
    if e["event"] in ("exit", "atexit") and "/" not in sid:
        p["t1"] = ts(e["time"])
rows = sorted((p for p in procs.values() if p["t0"] and p["t1"]), key=lambda p: p["t0"])
if not rows: sys.exit("no git processes")
start = rows[0]["t0"]
def name(argv):
    a = [x for x in argv[1:] if x not in ("-c", "core.fsmonitor=false")]
    while a and a[0] == "-C": a = a[2:]
    return " ".join(a)[:90]
for p in rows:
    print(f"{(p['t0']-start)*1000:8.1f} +{(p['t1']-p['t0'])*1000:7.1f} ms  {name(p['argv'])}"
          + (f"  [+{p['children']} nested]" if p["children"] else ""))
total = sum(p["t1"] - p["t0"] for p in rows) * 1000
iv = sorted((p["t0"], p["t1"]) for p in rows); union = 0; cur = None
for a, b in iv:
    if cur and a <= cur[1]: cur[1] = max(cur[1], b)
    else:
        if cur: union += cur[1] - cur[0]
        cur = [a, b]
union = (union + cur[1] - cur[0]) * 1000
print(f"git processes: {len(rows)}, summed {total:.0f} ms, busy (union) {union:.0f} ms", end="")
if len(sys.argv) > 2:
    print(f", wall {float(sys.argv[2]):.0f} ms, outside git {float(sys.argv[2]) - union:.0f} ms")
else: print()
