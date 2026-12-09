#!/usr/bin/env python3
"""Time a shell command N times; print one TSV line with percentiles (ms).

timeit.py [-n N] [--prep CMD] [--post CMD] [--out FILE] LABEL CMD
CMD / --prep / --post run with `bash -c`; {i} is replaced by the run number.
--prep runs before each timed run and --post after it, both untimed.
A failing timed command aborts with its stderr (a benchmark of an error is
not a benchmark). Percentiles are nearest-rank.
"""
import argparse, subprocess, sys, time, math

ap = argparse.ArgumentParser()
ap.add_argument("-n", type=int, default=10)
ap.add_argument("--allow-fail", action="store_true", help="time the command even if it exits non-zero")
ap.add_argument("--prep"); ap.add_argument("--post"); ap.add_argument("--out")
ap.add_argument("label"); ap.add_argument("cmd")
a = ap.parse_args()

def sh(c, i, check=True):
    r = subprocess.run(["bash", "-c", c.replace("{i}", str(i))],
                       stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    if check and r.returncode:
        sys.exit(f"{a.label}: `{c}` (run {i}) failed {r.returncode}:\n{r.stderr.decode()[-2000:]}")

def pct(xs, p):
    xs = sorted(xs); return xs[max(0, math.ceil(len(xs) * p / 100) - 1)]

ms = []
for i in range(a.n):
    if a.prep: sh(a.prep, i)
    t = time.perf_counter(); sh(a.cmd, i, check=not a.allow_fail); ms.append((time.perf_counter() - t) * 1000)
    if a.post: sh(a.post, i)
line = "\t".join([a.label, str(a.n)] + [f"{v:.0f}" for v in
        (pct(ms, 50), pct(ms, 95), min(ms), max(ms), sum(ms) / len(ms))])
print(line, flush=True)
if a.out:
    with open(a.out, "a") as f: f.write(line + "\n")
