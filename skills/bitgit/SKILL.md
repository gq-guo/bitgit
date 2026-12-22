---
name: bitgit
description: Use bitgit instead of git worktree or a fresh clone to start, continue and finish development tasks in a project that has a .bitgit.toml. Trigger when, inside such a project, you are about to start a coding task, create a worktree or a new branch, open a pull request or add commits to an existing one, or clean up after a finished task, and whenever the user says "use bitgit", "bitgit run" or "bitgit done".
---

# bitgit

bitgit gives each task its own full git clone under `<project>/.agents/<task>/<repo>`, built in about two seconds. Every clone is a normal repo: `git` and `gh` work as usual.

## 1. Does it apply?

Look for `.bitgit.toml` from the current directory upwards:

```bash
d=$PWD; while [ "$d" != / ] && [ ! -f "$d/.bitgit.toml" ]; do d=$(dirname "$d"); done; [ -f "$d/.bitgit.toml" ] && echo "$d"
```

- Found: that directory is the project root. Use bitgit for every task in it.
- Not found: do not use bitgit. Do not run `bitgit init` unless the user agrees; it writes a file into their project.
- Found, but `bitgit` is not on PATH: tell the user. Do not fall back to `git worktree add` silently.

When it applies:

- Never `git worktree add`.
- Never edit, commit or switch branches in the user's own clones at the project root (`<project>/api`, ...). Work only inside task clones.

## 2. Start a task

```bash
cd <project root>
bitgit run <task> [--repo <name>]... [-b <branch>] [--ref <base>] --json
```

The JSON on stdout:

- `cwd`: the task directory.
- `resumed`: `true` if the task already existed (its uncommitted work is still there).
- `repos[]`: `name`; `path` (the clone; work here); `branch` (the branch `run` created); `current_branch`; `base_sha`; `continues` (only when an existing remote branch was picked up, see section 4).
- On failure (non-zero exit) stdout is still one object, with `error` (`reason`, `hint`, `detail`): act on `error.hint` instead of parsing stderr. `repos` then lists only the clones that were built; `failed[]` names the others, each with its own `reason` and `hint`. `bitgit done <task> --json` (with or without `--pr`; a refusal adds `verdicts[]`: `name`, `safe`, `detail`, `pushed`) and `bitgit sync --json` follow the same rule.

Use the absolute `path` values. If your shell does not keep `cd` between commands, use `git -C <path> ...`.

Choosing the arguments:

- Task name: the ticket id if there is one (`PROJ-70`), otherwise a short kebab-case slug. Allowed: letters, digits, `-`, `_`, `.`. Running `run` again with the same name resumes that task; use a new name for new work. A misspelled name silently starts a new, empty task, so to resume, take the name from `bitgit status` (below), not from memory.
- `--repo`: list only the repos the task touches. Add one later with `bitgit run <task> --repo <name>`; it keeps the task's branch and base.
- `-b`: when the user or the repo's convention wants a specific branch name (`feat/PROJ-70-retry-limit`). The default is `agent/<task>`. It cannot be the default branch or the base branch; `run` refuses those.
- `--ref`: only when the task must start from a branch other than the usual base (for example "based on testing"). If `run` fails with `no branch <x> for --ref <x>` and suggests `refs = { ... }`, ask the user; do not edit `.bitgit.toml` yourself.

To find an existing task (for example after losing context), run `bitgit status` from the project root. It lists the tasks of every project bitgit has run in on this machine: each task with its directory, and under it each repo with its state, branch and base commit. `bitgit status <task>` shows only that task, and fails if there is no such task. A task whose manifest cannot be read is listed as `unreadable`: its clones are still on disk; run `bitgit doctor`.

To resume, run `bitgit run <task>` without `--repo`: it reopens every repo the task has. With `--repo web` it reopens (or adds) only `web`, and its output lists only `web`, not the task's other repos.

Dependencies are not in the clone (`.venv`, `node_modules`, build output). When needed, install them inside each clone the way that repo does (`uv sync --frozen`, `pnpm install --frozen-lockfile`, ...).

## 3. While working

- Use git as usual: commit, branch, rebase, stash.
- `git fetch` / `git pull` go through bitgit's local cache and can be up to 30 seconds behind. To get a commit someone just pushed: `bitgit sync`, then `git fetch`.
- A bitgit warning containing `using existing data` means bitgit did not get the remote's latest state, so the clone may be behind. If the task needs the latest remote state, run `bitgit sync`, then `git fetch` in the clone. If that still fails, tell the user; do not work around it.
- `git remote get-url origin` is a local path; the GitHub URL is `git remote get-url --push origin`. Do not add `upstream` or `github` remotes: they break `gh pr create --fill` and `bitgit done --pr`.

## 4. Add commits to an existing PR

Start a new task on the PR's branch, without `--ref`:

```bash
bitgit run <new task> -b <PR branch> --repo <repo>
```

stderr must show `<repo>: continuing origin/<PR branch> (<sha>)`, and the JSON repo has `continues`. Only then does the clone hold the PR's commits.

If that line is missing, the cache has not seen the branch yet: run `bitgit done <new task>` (nothing to lose, it just deletes), then rerun the same `run` with `--fresh`.

Finish with `bitgit done <new task> --pr`; it fast-forwards the branch and reports the branch's open PR as `existing`, whatever its base. It does not open a second one. If the branch has several open PRs, each gets its own `existing` line (`pr_urls` in `--json`).

Adding commits to a branch whose PR was merged or closed opens a new PR (a `bitgit: warning:` line names the old one; `previous_pr_state` in `--json`); start a new branch instead when that is not wanted.

## 5. Finish

Run from the project root (the task directory is deleted):

```bash
bitgit done <task> --pr     # push, and open a PR for each repo with commits
bitgit done <task> --push   # push only, when the user does not want a PR
bitgit done <task>          # already pushed yourself: just check and delete
```

The PR is opened for each clone's current branch, so be on the task branch (not detached, not `main`) when you run it. On success it prints one line per repo under `pull requests:` (`created` / `existing` / `skipped`), then `deleted <dir>`.

The PR body comes only from the commit messages; bitgit sets no custom body, reviewers, labels or draft. If the user or the project's rules want something in the PR (a sign-off line, a template), add it after `done --pr` with `gh pr edit <url> --body ...`, using the URL `done --pr` printed.

`done` does not check files git ignores: a local env file, a local database or ignored notes inside a clone are deleted with the task without a word. Before `done`, move anything worth keeping out of the task directory, or commit it.

If `done` refuses, nothing was deleted, but with `--push` or `--pr` some branches may already be pushed: the detail lists them under `already pushed by this run`. Line 1 says why, the `hint:` line is the next command, and the detail lists what would be lost. Act on the hint:

| Hint or detail says | Do |
|---|---|
| `bitgit done <task> --push (or --pr ...)` | Only unpushed commits. Rerun with `--pr` or `--push`. |
| `uncommitted files` or `stashes`, hint mentions `--discard` | If it is task work: commit it (pop the stash first), then `done --push`. If it looks like junk (build output): ask the user. Never `--discard` on your own. |
| `left behind by a checkout (keep with: git branch <name> <sha>)` | Commits only the reflog holds (made on a detached HEAD, or on a deleted branch). If it is task work: run that `git branch` in the clone, then `done --push`. Otherwise ask the user. |
| `--push will not push main` (default or base branch), hint `git -C ... branch -m main <task>-main` | Run that rename, then `bitgit done <task> --push`. |
| `origin has commits on it this clone does not have`, hint `pull --rebase` | Run the hinted `git -C <clone> pull --rebase origin <b>`, resolve conflicts, rerun `done`. If the pull brings nothing, run `bitgit sync` and pull again. |
| hint `git -C ... push origin <b>, then bitgit done <task>` | The branch already exists on origin and was not pushed from this clone. Confirm it is the branch the user means, then run that push. Do not rename it (that opens a second PR). |
| `files not made by bitgit` (files next to the clones in the task directory) | If you wrote them for the task: move them into a clone and commit, or out of `.agents/`, then rerun `done`. If you did not write them: ask the user. Never `--discard` on your own. |
| `cannot verify: push of <b> to <url> failed` | git rejected the push (the detail has git's reason), usually because someone pushed to the branch meanwhile. Pull with rebase (`git -C <clone> pull --rebase origin <b>`; if it brings nothing, `bitgit sync` first), then rerun `done`. Never `--discard`. |
| `submodule <path> has work only here` | Work inside a submodule: `done` never pushes submodules. Commit and push it from inside the submodule (with the user's agreement: it is another repository), then rerun `done`. |
| `could not ask <url> whether it has them`, hint `git -C ... push --dry-run origin <b>` | Network or auth problem; git's message is under the URL. Run the hinted dry run until it succeeds, then rerun `done`. Do not rename the branch. |
| a PR line says `failed` | Branches are pushed and the task is kept. Fix the `gh` error (for example `gh auth status`), then rerun `bitgit done <task> --pr`. |

## 6. Rules

- `--discard` only when the user explicitly says to throw the work away.
- Never `git push --force` (or `--force-with-lease`) from a task clone.
- Never `rm -rf` a task directory to get around `done`. Fix what it reports.
- Never edit `.bitgit.toml` unless the user asks.
- `done --push`, `done --pr` and `git push` publish to GitHub. Follow the user's rules about confirming before pushing or opening a PR.
- If bitgit prints `bitgit: <version> is available ...; run: bitgit upgrade`, do not run `bitgit upgrade` yourself; mention it to the user once.

## 7. When something is wrong

Run `bitgit doctor` first and follow its `FAIL` / `warn` lines (`bitgit doctor --fix` repairs paths after the binary moved). Every bitgit error prints the reason on line 1 and the command to try on the `hint:` line.

If an error says `bitgit runs ssh with BatchMode=yes`, ssh needed a key passphrase or a host key answer that bitgit does not let it ask for. Tell the user: they add the key with `ssh-add` or connect once with `ssh -T git@<host>`, or set `BITGIT_SSH_MUX=0`. Do not set `BITGIT_SSH_MUX=0` yourself to get past it: ssh would then wait for a prompt nobody answers.
