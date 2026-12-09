#!/usr/bin/env python3
"""Invariant checks after a fault: checkinv.py BITGIT_HOME PROJECT [TASK]

Prints one line per problem (nothing = all good):
  lock-held  a lock file nobody should hold (waits 5 s for background deleters)
  residue    .tmp / .trash-* directories left in BITGIT_HOME or .agents
  fsck       `git fsck` errors in a Store or template
  orphan     a task directory without a manifest, or a manifest whose ready
             repo is not a git clone
Exit status 1 if anything was printed.
"""
import fcntl, glob, json, os, subprocess, sys, time

home, proj = sys.argv[1], sys.argv[2]
bad = []

def held(p):
    try:
        fd = os.open(p, os.O_RDONLY)
    except FileNotFoundError:
        return False
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB); return False
    except BlockingIOError:
        return True
    finally:
        os.close(fd)

deadline = time.time() + 5
while True:
    locks = [p for p in glob.glob(f"{home}/locks/*.lock") if held(p)]
    if not locks or time.time() > deadline: break
    time.sleep(0.2)
bad += [f"lock-held {os.path.basename(p)}" for p in locks]
for d in (home, f"{home}/stores", f"{home}/templates", f"{proj}/.agents"):
    for e in glob.glob(f"{d}/.trash-*") + glob.glob(f"{d}/*.tmp"):
        bad.append(f"residue {e}")
for t in glob.glob(f"{proj}/.agents/*/"):
    for e in glob.glob(f"{t}.trash-*") + glob.glob(f"{t}*.tmp"):
        bad.append(f"residue {e}")
    m = os.path.join(t, "bitgit-task.json")
    if not os.path.exists(m):
        bad.append(f"orphan task dir without manifest: {t}"); continue
    try:
        man = json.load(open(m))
    except ValueError as e:
        bad.append(f"orphan unreadable manifest {m}: {e}"); continue
    for r in man.get("repos", []):
        if r.get("state") == "ready" and not os.path.isdir(os.path.join(r["path"], ".git")):
            bad.append(f"orphan ready repo without clone: {r['path']}")
for g in glob.glob(f"{home}/stores/*.git") + glob.glob(f"{home}/templates/*/"):
    r = subprocess.run(["git", "-C", g, "fsck", "--no-progress", "--connectivity-only"],
                       capture_output=True, text=True)
    if r.returncode:
        bad.append(f"fsck {g}: {r.stderr.strip()[:200]}")
for b in bad: print(b)
sys.exit(1 if bad else 0)
