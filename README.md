# bitgit

English | [简体中文](README.zh-CN.md)

bitgit gives every development task its own set of git clones. Use it instead of one `git worktree` per task, or a full clone per task.

- Compared with worktrees: each task is a truly independent clone. Stashes, branches, config and hooks never leak between tasks, and a second task can still `git checkout main`.
- Compared with full clones: each repo has a single object store on the machine. Task clones are copy-on-write copies (APFS clonefile / Linux reflink) that take about 2 seconds and about 2MB to create; `git fetch` goes through a local cache and only downloads what is new.

Every repo in a task directory is a normal clone, so `git` and `gh` work as usual.

## Install

Pick any of the four. macOS and Linux only. Prebuilt packages (used by Homebrew too) exist for:

| Platform | Target |
| --- | --- |
| macOS 11 or newer, Apple silicon | `aarch64-apple-darwin` |
| macOS 10.12 or newer, Intel | `x86_64-apple-darwin` |
| Linux arm64, glibc 2.35 or newer (e.g. Ubuntu 22.04, Debian 12) | `aarch64-unknown-linux-gnu` |
| Linux x86_64, glibc 2.35 or newer | `x86_64-unknown-linux-gnu` |

Homebrew (the tap is [`gq-guo/homebrew-tap`](https://github.com/gq-guo/homebrew-tap)) installs the prebuilt binary; it does not need Rust:

```bash
brew install gq-guo/tap/bitgit
```

If Homebrew says `Refusing to load formula ... from untrusted tap`, run `brew trust gq-guo/tap` and install again.

Prebuilt package from [Releases](https://github.com/gq-guo/bitgit/releases), checked against `SHA256SUMS`:

```bash
tag=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/gq-guo/bitgit/releases/latest); tag=${tag##*/}
target=aarch64-apple-darwin                          # yours, from the table above
curl -fsSLO "https://github.com/gq-guo/bitgit/releases/download/$tag/bitgit-$tag-$target.tar.gz"
curl -fsSLO "https://github.com/gq-guo/bitgit/releases/download/$tag/SHA256SUMS"
shasum -a 256 -c --ignore-missing SHA256SUMS         # or: sha256sum -c --ignore-missing SHA256SUMS
tar -xzf "bitgit-$tag-$target.tar.gz"
mkdir -p ~/.local/bin && install -m 755 "bitgit-$tag-$target/bitgit" ~/.local/bin/   # any directory on PATH
```

The package also holds `LICENSE`, both READMEs and `skills/`. A package downloaded with a browser on macOS is quarantined; run `xattr -d com.apple.quarantine bitgit` before the first start.

cargo (Rust 1.89 or newer), using `tag` from the first line above:

```bash
cargo install --locked --git https://github.com/gq-guo/bitgit --tag "$tag"
```

From source:

```bash
git clone https://github.com/gq-guo/bitgit && cd bitgit
cargo install --locked --path .
```

`bitgit --version` shows the installed version and the commit it was built from, e.g. `bitgit 0.0.1 (abc1234 2026-01-01)`; `-dirty` is added when the checkout had uncommitted changes.

For Claude Code: link `skills/bitgit` to `~/.claude/skills/bitgit`, and agents will use bitgit to create tasks in any project that has a `.bitgit.toml`. A Homebrew install keeps it in `$(brew --prefix)/share/bitgit/skills/bitgit`:

```bash
mkdir -p ~/.claude/skills
ln -sfn "$(brew --prefix)/share/bitgit/skills/bitgit" ~/.claude/skills/bitgit   # Homebrew
ln -sfn "$PWD/skills/bitgit" ~/.claude/skills/bitgit                          # run inside the source checkout
```

Requirements (`bitgit doctor` checks each one):

- git 2.36 or newer.
- `BITGIT_HOME` (default `~/.bitgit`) and the project directory on the same volume.
- A filesystem with copy-on-write: APFS on macOS, or a Linux filesystem with reflink (tested on btrfs). Without it (e.g. ext4) bitgit still works, but every task gets its own copy of the working tree files and `doctor` reports `warn`.
- `done --pr` needs `gh`, logged in.

Run this once after installing:

```console
$ bitgit doctor
ok    git: git version 2.56.0
ok    filesystem: copy-on-write supported [~/.bitgit/templates]
ok    filesystem: hard links work [~/.bitgit]
ok    volume: 1 registered project(s) on the volume of BITGIT_HOME
ok    uploadpack: 4 template(s) and task clone(s) point to an existing bitgit
ok    template-config: 2 template(s) configured
ok    residue: no leftovers
ok    gh: gh found [/opt/homebrew/bin/gh]
ok    update: 0.0.1 is the latest release (checked 2h ago)
```

## Quick start

Say the project directory `~/work/acme` already holds two clones, `api` and `web`.

1. Write the manifest (scans only the clones one level down; no network):

   ```console
   $ cd ~/work/acme
   $ bitgit init
   wrote ~/work/acme/.bitgit.toml
     api  https://github.com/acme/api.git
     web  https://github.com/acme/web.git
   ```

2. Create a task. The first line is the task directory, then one line per repo: name, branch, starting sha, path.

   ```console
   $ bitgit run PROJ-70
   ~/work/acme/.agents/PROJ-70
     api  agent/PROJ-70  1111111aaaaa  ~/work/acme/.agents/PROJ-70/api
     web  agent/PROJ-70  2222222bbbbb  ~/work/acme/.agents/PROJ-70/web
   ```

   Running it again is safe: for an existing task it prints `bitgit: resuming task PROJ-70` and the same directory.

3. Go in, change code and commit, as usual:

   ```console
   $ cd .agents/PROJ-70/api
   $ git commit -am "fix: retry limit"
   ```

4. Push, open pull requests, and delete the task directory:

   ```console
   $ bitgit done PROJ-70 --pr
   pull requests:
     api  created  https://github.com/acme/api/pull/1
     web  skipped  (no commits ahead of base)
   deleted ~/work/acme/.agents/PROJ-70
   manifest archived to ~/.bitgit/archive/acme-0123abcd-PROJ-70-20260101T120000.json
   ```

   Use `--push` to push without opening pull requests; if you already pushed yourself, just run `bitgit done PROJ-70`.

   While `done` talks to the network (asking the remote, pushing, looking up or opening pull requests) it prints progress on stderr; stdout does not change. In a terminal this is one line that updates in place with a spinner and the seconds waited. Elsewhere (agents, pipes, CI) each step prints a start line and an end line in plain text, for example:

   ```text
   bitgit: checking api: git@github.com:acme/api.git
   bitgit: checking api: git@github.com:acme/api.git: done in 2.0s
   bitgit: pushing api: feat/PROJ-72-retry
   bitgit: pushing api: feat/PROJ-72-retry: done in 3.0s
   bitgit: looking up open pull requests for api: feat/PROJ-72-retry
   bitgit: looking up open pull requests for api: feat/PROJ-72-retry: done in 1.0s
   ```

## Common tasks

Start with some of the repos and add more later:

```bash
bitgit run PROJ-71 --repo api
bitgit run PROJ-71 --repo web      # adds web to the existing task, with the same branch name
```

Choose the branch name (the default is `agent/<task>`):

```bash
bitgit run PROJ-72 -b feat/PROJ-72-retry --repo api
```

Start from another base (the default is `ref` in `.bitgit.toml`, or the remote's default branch when it is not set):

```bash
bitgit run PROJ-74 --ref testing
```

When repos name their base branch differently, give the repo an alias in `.bitgit.toml`: `--ref testing` then uses `staging` in that repo, and so does the base of the pull request from `done --pr`:

```toml
[[repo]]
name = "web"
url = "https://github.com/acme/web.git"
refs = { testing = "staging" }
```

Add commits to a pull request that is already open: use a new task name, give the PR's branch with `-b`, and do not add `--ref`. Only when you see `continuing origin/...` has the task picked up the branch:

```console
$ bitgit run PROJ-72-r2 -b feat/PROJ-72-retry --repo api
bitgit: api: continuing origin/feat/PROJ-72-retry (3333333ccccc)
~/work/acme/.agents/PROJ-72-r2
  api  feat/PROJ-72-retry  3333333ccccc  ~/work/acme/.agents/PROJ-72-r2/api
$ # ... change, commit ...
$ bitgit done PROJ-72-r2 --pr
pull requests:
  api  existing  https://github.com/acme/api/pull/7
deleted ~/work/acme/.agents/PROJ-72-r2
manifest archived to ~/.bitgit/archive/acme-0123abcd-PROJ-72-r2-20260101T123000.json
```

The same works when the pull request's base is not the default branch (say it was opened with `--ref testing`): `done --pr` looks up open pull requests by branch, whatever their base, and reports `existing` instead of opening another one. If the branch has several open pull requests, each gets a line, and all of them get the new commits:

```text
pull requests:
  api  existing  https://github.com/acme/api/pull/3
  api  existing  https://github.com/acme/api/pull/4
```

If the branch was pushed by hand somewhere else in the last 30 seconds, add `--fresh` to pick it up.

Give up on a task (first lists the commits and files that would be lost, then deletes):

```bash
bitgit done PROJ-77 --discard
```

## Safety rules of `done`

`done` looks only at content, never at branch names. Any of the following stops it, deletes nothing and exits with 1:

- Uncommitted or untracked files.
- Commits that are not on the remote (on any branch, tag or detached HEAD).
- A non-empty stash.
- A rebase, merge, cherry-pick or similar in progress.
- An extra linked worktree.

A multi-repo task is all or nothing: if one repo does not pass, every repo is kept. When `done` stops, the second line (`hint:`) is the command to run next, for example:

```console
$ bitgit done PROJ-70
bitgit: task PROJ-70: api would lose work; nothing deleted
hint: bitgit done PROJ-70 --push (or --pr to open a pull request)
~/work/acme/.agents/PROJ-70/api:
  unpushed commits (1):
    agent/PROJ-70:
      4444444ddddd fix: retry limit
```

`--push` pushes each branch with unpushed commits to the branch of the same name on `origin`. It never pushes:

- The remote's default branch.
- The task's base (`--ref`, or `ref` in `.bitgit.toml`).
- Branches that a `refs` alias points to.
- Branches that already exist on the remote but were not pushed from this clone (someone else's branch). The exception is a branch picked up with `run -b`, which is pushed as long as it is a fast-forward.
- Anything that is not a fast-forward.

If even one branch cannot be pushed, or there is something a push cannot fix (uncommitted files, a stash), nothing is pushed. bitgit never force-pushes.

## `.bitgit.toml`

```toml
[project]
name = "acme"                              # project name

[[repo]]
name = "api"                               # directory name inside the task directory
url = "git@github.com:acme/api.git"        # remote URL, used for pushing and pull requests
ref = "main"                               # optional: default base; also "sha:<sha>" or "tag:v2.3"; omitted = remote default branch
refs = { testing = "staging" }         # optional: run --ref testing uses staging in this repo
sparse = ["src/server"]                  # optional: sparse-checkout (cone mode, directories only)
setup = "pnpm install --frozen-lockfile"   # optional: runs once in the template; task clones get the result

[[repo]]
name = "web"
url = "git@github.com:acme/web.git"

[task]
branch_prefix = "agent"                    # optional: default branch name <branch_prefix>/<task>, default agent

[pr]
title_prefix = { testing = "[WIP] " }       # optional: title prefix for new pull requests from done --pr
```

`[pr] title_prefix` puts a fixed prefix on the title of new pull requests into a given base; without it, titles are unchanged. A key matches the task's `--ref` name, or the base branch of this pull request (the default branch when no `--ref` was given). The value goes in front of the title that `gh pr create --fill` works out, and is not added twice. The body still comes from `--fill`, and titles of existing pull requests are not changed.

`setup` suits only output that does not depend on its path (such as `node_modules`). Keep directories with absolute paths, like `.venv`, out of it, and install those inside the task clone.

## Maintenance commands

- `bitgit status [<task>]`: lists tasks, Stores and templates.
- `bitgit status --metrics`: adds disk use, task start times, fetch counts and other statistics.
- `bitgit sync`: refreshes every Store and template of the project; good for warming up from cron / launchd.
- `bitgit gc`: incremental repacks, template rebuilds, and cleanup of directories left behind by interrupted commands.
- `bitgit doctor [--fix]`: checks the environment; `--fix` repairs paths and template settings that broke when the bitgit binary moved.
- `bitgit upgrade [--check]`: looks up the latest version and upgrades (see "Updates").

`run`, `status`, `gc` and `doctor` accept `--json`; `done` accepts it only with `--pr`.

## Known limitations

- `gh pr checkout <n>` cannot fetch pull requests from forks (the local cache does not fetch `refs/pull/*`); pull requests from branches of the same repo work. Fetch a fork's pull request like this (with an upstream set, so `git pull` and `done` work):

  ```bash
  url=$(git remote get-url --push origin)
  git fetch "$url" refs/pull/<n>/head:pr-<n>
  git config branch.pr-<n>.remote "$url"
  git config branch.pr-<n>.merge refs/pull/<n>/head
  git switch pr-<n>
  ```

- Task clones come without dependency environments (`.venv`, `node_modules` and so on) unless `setup` provides them; install them the repo's own way when needed.
- When `BITGIT_HOME` and the project are on different volumes, `run` stops with an error; follow the hint, `export BITGIT_HOME=<volume of the project>/.bitgit`. Projects on external disks, container mounts, NFS or tmpfs run into this.
- `git remote get-url origin` returns the local cache path; the GitHub URL is in `git remote get-url --push origin`. Do not add remotes named `upstream` or `github`: they make `gh pr create --fill` and `done --pr` fail.
- `git fetch` can lag by up to 30 seconds (how long the cache stays fresh). To get a commit someone just pushed right away, run `bitgit sync`, then `git fetch`. `run --fresh` only applies to new tasks or newly added repos; it does not refresh a task that already exists.
- `--pr` supports github.com only, not GitHub Enterprise. It sets no draft, reviewers or labels, and the title and body come from the commits via `gh pr create --fill` (`[pr] title_prefix` only adds a title prefix). When the body needs specific content (a sign-off line, a template), add it after `done --pr` with `gh pr edit <url> --body ...`; the URL is in the output of `done --pr`. macOS and Linux only.

## Updates

At most once a day, bitgit checks the `v*` tags of the public repository with `git ls-remote --tags`, in the background (a detached child process that does not slow the command down). It sends nothing else, and if the check fails it quietly waits for the next day. When it knows of a newer version, `run` and `done` print one more line on stderr at the end (at most once a day per version; stdout and `--json` do not change):

```text
bitgit: 0.0.2 is available (you have 0.0.1); run: bitgit upgrade
```

The `update` line of `bitgit doctor` always shows the current state.

```console
$ bitgit upgrade --check          # check now, report only
current  0.0.1 (abc1234 2026-01-01)
latest   0.0.2
install  Homebrew (/opt/homebrew/Cellar/bitgit/0.0.1/bin/bitgit)
upgrade  brew upgrade bitgit
$ bitgit upgrade                  # upgrade the way it was installed: brew upgrade or cargo install
```

`upgrade` prints the command before running it. For an install from a source checkout with no new commits, it only tells you to `git pull` first. A prebuilt package installed by hand is not upgraded: `upgrade` reports the new version, and you download its package the same way. After upgrading it runs `bitgit doctor --fix` once, so that the bitgit path recorded in existing task clones keeps working.

To turn off the check and the notice (`bitgit upgrade` still works by hand):

```bash
export BITGIT_NO_UPDATE_CHECK=1
```

or in `~/.bitgit/config.toml`:

```toml
[update]
check = false
```

## Architecture

![bitgit architecture](docs/architecture.svg)

- Each repo has one bare Store on the machine (under `~/.bitgit/stores/`). It is the only thing that fetches from GitHub, and it fetches only branches and tags; fetches take a lock, so one process writes at a time.
- Each repo has a hot template: a clone of the Store made with hard links and already checked out, where `setup` can install dependencies once.
- `bitgit run` copies the template into a task clone with copy-on-write (APFS clonefile / Linux reflink), so only files changed afterwards take new space. Without copy-on-write it falls back to `clone --local`, and objects are still hard links.
- A task clone's `origin` fetches from the local Store and has `remote.origin.uploadpack = bitgit upload-pack`: `git fetch` / `git pull` in the clone first lets the Store fetch what is new from GitHub once its 30-second freshness has run out, then reads from the Store. Many tasks fetching at once cause one network request.
- `git push` uses the push URL and goes straight to GitHub, not through the Store; `gh` also recognizes the repo by the push URL.
- `bitgit done` first checks each repo for anything that would be lost, then pushes and opens pull requests as asked and records the pushed branches in the Store. Last, it renames the task directory and leaves the deletion to a background process, so the command returns at once.
- `bitgit gc` repacks incrementally, rebuilds templates and cleans up leftovers; `bitgit doctor` checks the environment and repairs broken paths; a background check looks for a new version at most once a day.

## License

[MIT](LICENSE)
