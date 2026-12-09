# Benchmarks and stress tests

Offline, reusable scripts for measuring bitgit and trying to break it. Every
remote is a local bare repository; nothing here touches the network,
`~/.bitgit` or your global git config. macOS (APFS) is the main target; the
scripts are bash + python3 and need no extra tools.

All scripts take two environment variables:

- `W`: a scratch directory, on the same volume as the projects (it holds
  `BITGIT_HOME`, the fixtures and the results). Large: the 100k-file fixture
  checks out to about 400 MB per copy before copy-on-write sharing.
- `BG`: absolute path of the bitgit binary under test (it must be named
  `bitgit`).

```bash
export W=/tmp/bitgit-bench BG=$PWD/target/release/bitgit
scripts/bench/bench.sh run          # one section; no argument runs them all
```

| Script | What it does |
|---|---|
| `env.sh` | Sourced by the others: isolated `BITGIT_HOME`, `GIT_CONFIG_GLOBAL`, update check off, a fake `gh` (`FAKE_GH_DELAY` seconds per `pr` call) |
| `mkfixtures.sh` | Builds the fixtures once: remotes `small` (50 files), `medium` (5,000 files, 3,000 commits), `large` (100,000 files); projects with 1, 5 and 20 repos; `proj-pr`/`proj-pr5` whose `https://github.com/bench/*` URLs are rewritten to local remotes so `done --pr` runs offline |
| `mkrepo.py` | The synthetic repository generator (a `git fast-import` stream) |
| `bench.sh` | The benchmark matrix: `run` (new task with the Store fresh/stale, resume, `--repo`, 5 and 20 repos), git inside a task clone, `done` (untouched, blocked, `--push`, `--pr`), `status` with 0/10/100 tasks, `sync`/`doctor`/`gc`, concurrent `run`s, and the full-clone / `git worktree` baselines. Appends to `$W/results.tsv` |
| `compare.sh` | Before/after for several builds: `S=/scratch scripts/bench/compare.sh base=/a/bitgit new=/b/bitgit`; builds are interleaved per case |
| `timeit.py` | Runs a command N times (with untimed `--prep`/`--post`), prints p50/p95/min/max/mean in ms |
| `trace.sh`, `trace2sum.py` | One command broken down by the git processes it started (`GIT_TRACE2_EVENT`): count, duration of each, time outside git |
| `faults.sh`, `killgit.sh`, `checkinv.py` | Fault injection: a `git` wrapper on `PATH` SIGKILLs (or SIGTERMs) bitgit at a chosen git step; afterwards the invariants are checked (no held locks, no residue after `gc`, no orphan task directories, `git fsck`, the work still exists) and the command is rerun |
| `remote-fault.sh fail\|hang [N] [run args]` | N concurrent `run`s while the remote fails after 1 s or never answers (fake `GIT_SSH`): wall time, exit codes, failed fetch events |
| `stress.sh` | 50 concurrent `run`s, then a mixed soak (`run`/commit/`done --push`, `git fetch` loops, upstream pushes, `gc`, `sync`, with `freshness.ttl = 1s`), then two `done`s of one task at once |

Numbers depend heavily on the machine: process start-up (each `git` costs
10-25 ms here) and on-access virus scanners show up directly. Compare builds
with `compare.sh` on the same machine rather than against numbers from
elsewhere.
