#!/usr/bin/env python3
"""Write a git fast-import stream for a synthetic repo to stdout.

mkrepo.py FILES COMMITS [FILE_BYTES]
First commit adds FILES text files spread over sqrt(FILES) directories;
each later commit rewrites 1-3 files. Deterministic (fixed seed).
"""
import random, sys, math

files, commits = int(sys.argv[1]), int(sys.argv[2])
size = int(sys.argv[3]) if len(sys.argv) > 3 else 2000
rnd = random.Random(42)
dirs = max(1, int(math.sqrt(files)))
out = sys.stdout.buffer
t0 = 1700000000

def path(i):
    return f"d{i % dirs:04d}/f{i:07d}.txt"

def body(i, rev):
    line = f"file {i} rev {rev} " + "x" * 60 + "\n"
    return (line * max(1, size // len(line))).encode()

def blob(data):
    out.write(b"data %d\n" % len(data)); out.write(data); out.write(b"\n")

for c in range(commits):
    msg = f"commit {c}".encode()
    out.write(b"commit refs/heads/main\n")
    out.write(b"committer bench <bench@example.invalid> %d +0000\n" % (t0 + c * 60))
    blob(msg)
    touched = range(files) if c == 0 else [rnd.randrange(files) for _ in range(rnd.randint(1, 3))]
    for i in touched:
        out.write(b"M 100644 inline %s\n" % path(i).encode())
        blob(body(i, c))
# a couple of extra branches and a tag, like a real repo
for b in ("release/1.0", "staging"):
    out.write(b"reset refs/heads/%s\nfrom refs/heads/main\n\n" % b.encode())
out.write(b"reset refs/tags/v1.0\nfrom refs/heads/main\n\n")
