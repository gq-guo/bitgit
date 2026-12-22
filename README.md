# <img src="docs/icon.svg" width="40" height="40" alt="" align="absmiddle"> bitgit

English | [简体中文](README.zh-CN.md) | **[Documentation](https://gq-guo.github.io/bitgit/)**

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

`bitgit --version` shows the installed version and the commit it was built from, e.g. `bitgit 0.0.8 (abc1234 2026-01-01)`; `-dirty` is added when the checkout had uncommitted changes.

For AI agents: bitgit ships a skill, `skills/bitgit` (a `SKILL.md` in the Agent Skills format), and the binary carries a copy. `bitgit skill install` writes it into the skills directories your agents read, and agents will use bitgit to create tasks in any project that has a `.bitgit.toml`:

| Skills directory | Read by |
|---|---|
| `~/.claude/skills/` | Claude Code |
| `~/.agents/skills/` | Codex, GitHub Copilot CLI, Cursor / Grok Build, OpenCode |
| `~/.gemini/config/skills/` | Google Antigravity |

```bash
bitgit skill install                           # into each directory of the table that exists
bitgit skill install --dir ~/.copilot/skills   # or into the one you name (created if missing)
```

`bitgit doctor` reports a copy that differs from the installed bitgit, and `bitgit upgrade` refreshes the copies in these three directories (after upgrading, rerun `skill install --dir` for any other). Alternatively, link the skill, which then follows its source; `skill install` leaves a link alone: `ln -sfn "$(brew --prefix)/share/bitgit/skills/bitgit" ~/.claude/skills/bitgit` (in a package or source checkout, `"$PWD/skills/bitgit"`).

[Use with AI agents](https://gq-guo.github.io/bitgit/#agents) lists each agent's own directory and covers agents that have no skills.

Requirements:

- git 2.36 or newer.
- `BITGIT_HOME` (default `~/.bitgit`) and the project directory on the same volume.
- A filesystem with copy-on-write: APFS on macOS, or a Linux filesystem with reflink (tested on btrfs). Without it (e.g. ext4) bitgit still works, but every task gets its own copy of the working tree files, `setup` commands are not run, and `doctor` reports `warn`.
- `done --pr` needs `gh`, logged in.
- For ssh remotes, bitgit's own fetches and pushes run ssh with `BatchMode=yes` and share one connection for 60 s: a key with a passphrase must be in ssh-agent. `BITGIT_SSH_MUX=0` turns both off; your own `core.sshCommand`, `GIT_SSH` or `GIT_SSH_COMMAND` is left alone.

`bitgit doctor` checks git, the filesystem and volume of `BITGIT_HOME`, and that `gh` is on PATH and logged in (`gh auth status`). Before `bitgit init` or the first `bitgit run` creates `BITGIT_HOME`, it probes copy-on-write and hard links in the directory that will hold it; the same-volume check waits until a project is registered. It never checks that your key is in ssh-agent (`ssh-add -l`). Run it after installing, and again after `bitgit init`:

```console
$ bitgit doctor
ok    bitgit: bitgit 0.0.8 (abc1234 2026-01-01) [/Users/x/src/bitgit]
ok    git: git version 2.56.0
ok    filesystem: copy-on-write supported [/Users/x/.bitgit/templates]
ok    filesystem: hard links work [/Users/x/.bitgit]
ok    volume: 1 registered project(s) on the volume of BITGIT_HOME
ok    uploadpack: 5 template(s) and task clone(s) point to an existing bitgit
ok    template-config: 3 template(s) configured
ok    residue: no leftovers
ok    gh: gh found, logged in [/usr/local/bin/gh]
ok    update: 0.0.8 is the latest release (checked less than an hour ago)
```

## Quick start

Say the project directory `~/work/shop` already holds two clones, `api` and `web`.

1. Write the manifest (scans only the clones one level down; no network):

   ```console
   $ cd ~/work/shop
   $ bitgit init
   wrote /Users/x/work/shop/.bitgit.toml
     api  https://github.com/acme/api.git
     web  https://github.com/acme/web.git
   ```

2. Create a task. The first line is the task directory, then one line per repo: name, branch, starting commit, path.

   ```console
   $ bitgit run PROJ-70
   /Users/x/work/shop/.agents/PROJ-70
     api  agent/PROJ-70  7a93866e09cb  /Users/x/work/shop/.agents/PROJ-70/api
     web  agent/PROJ-70  011bf34ad23b  /Users/x/work/shop/.agents/PROJ-70/web
   ```

   Running it again is safe: for an existing task it prints `bitgit: resuming task PROJ-70` and the same directory.

3. Go in, change code and commit, as usual:

   ```console
   $ cd .agents/PROJ-70/api
   $ git commit -qam "fix: retry limit"
   ```

4. Push, open pull requests, and delete the task directory:

   ```console
   $ cd ~/work/shop
   $ bitgit done PROJ-70 --pr
   pull requests:
     api  created  https://github.com/acme/api/pull/1
     web  skipped  (no commits ahead of base)
   deleted /Users/x/work/shop/.agents/PROJ-70
   manifest archived to /Users/x/.bitgit/archive/shop-c54024b3-PROJ-70-20260101T102238.json
   ```

   Use `--push` to push without opening pull requests; if you already pushed yourself, just run `bitgit done PROJ-70`.

   If anything would be lost, `done` deletes nothing; the `hint:` line says what to run next (files git ignores are not checked: they go with the task):

   ```console
   $ bitgit done PROJ-70
   bitgit: task PROJ-70: api would lose work; nothing deleted
   hint: bitgit done PROJ-70 --push (or --pr to open a pull request)
   /Users/x/work/shop/.agents/PROJ-70/api:
     unpushed commits (1):
       agent/PROJ-70:
         5fe7e0cb49d5 fix: retry limit
   ```

## Learn more

The [documentation](https://gq-guo.github.io/bitgit/) covers everything else:

- [Everyday tasks](https://gq-guo.github.io/bitgit/#tasks): only some repos, your own branch name, another base (`--ref` and `refs` aliases), adding commits to an open pull request, giving up on a task, several tasks at once.
- [What `done` checks](https://gq-guo.github.io/bitgit/#done): what stops it, every message and its fix, what `--push` never pushes.
- [Configuration](https://gq-guo.github.io/bitgit/#config): every `.bitgit.toml` field, `[pr] title_prefix`, `setup`, `sparse`, global settings.
- [Maintenance](https://gq-guo.github.io/bitgit/#maintenance): `status`, `sync`, `gc`, `doctor`, `upgrade`, turning off the update check, common errors.
- [Use with AI agents](https://gq-guo.github.io/bitgit/#agents): the bundled skill, how to install it, what agents do with it.
- [How it works](https://gq-guo.github.io/bitgit/#how) ([diagram](docs/architecture.svg)) and [known limitations](https://gq-guo.github.io/bitgit/#limits).

## License

[MIT](LICENSE)
