//! Done-time safety checks: uncommitted, unpushed, stash.
//!
//! A task clone is an independent repository: deleting it loses everything
//! that is not on the real remote. Every check here errs towards "unsafe".
//! Branch names play no part: every local branch is judged by its commits.
//!
//! - [`check`]: uncommitted files, commits not on the real remote (all
//!   branches, tags the Store does not have, other local refs, detached
//!   HEAD), stashes, in-progress operations, extra worktrees. Commits are
//!   first compared with the `origin` remote-tracking refs (no network);
//!   only when a branch still has commits missing there is the real remote
//!   asked with one `git ls-remote` per URL, see [`on_remote`].
//! - [`push`]: push a branch to the same name on `origin` (its pushurl).
//! - [`Report::loss_summary`]: human-readable list of what deleting loses.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::diag::redact;
use crate::gitx::{Git, GitError};

/// Result of the checks on one task clone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub path: PathBuf,
    /// True only if every list below is empty (`unreachable` aside).
    pub safe: bool,
    /// Tracked changes (staged or not) and untracked, non-ignored files.
    pub uncommitted: Vec<FileChange>,
    /// Commits not on the real remote, grouped by the local ref they were
    /// found through (`refs/heads/x`, `HEAD`, ...).
    pub unpushed: Vec<UnpushedRef>,
    pub stashes: Vec<Stash>,
    pub in_progress: Vec<Operation>,
    /// Linked worktrees (other than the clone itself); their uncommitted
    /// changes are not inspected and would be orphaned.
    pub worktrees: Vec<PathBuf>,
    /// Remotes (redacted URLs) that could not be asked whether they have
    /// a branch of `unpushed`; those commits stay unpushed.
    pub unreachable: Vec<String>,
    /// Which of the branches asked about exist on `origin`'s pushurl, and
    /// at which sha; `None` when it was not asked or did not answer.
    pub on_origin: Option<BTreeMap<String, String>>,
}

/// A branch `done --push` will not push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub branch: String,
    pub why: &'static str,
    pub fix: Fix,
}

/// What to do instead of `done --push` for a [`Refused`] branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fix {
    /// Move its commits to a new branch, which `--push` can push.
    Rename,
    /// Origin has commits on it the clone lacks: bring them in first.
    Pull,
    /// A fast-forward of the origin branch it tracks: push it by hand.
    PushByHand,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileChange {
    /// Path relative to the clone root.
    pub path: String,
    /// Porcelain `XY` code (`??` untracked, ` M`, `M `, ...), or `assume-unchanged`
    /// / `skip-worktree` for index entries `git status` does not look at.
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnpushedRef {
    /// Full ref name as walked (`refs/heads/agent/x`, `refs/tags/v1`, `HEAD`).
    pub ref_name: String,
    pub commits: Vec<Commit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Commit {
    pub sha: String,
    pub subject: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stash {
    /// `stash@{0}`.
    pub name: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Operation {
    Rebase,
    /// `git am` (rebase-apply without a rebase).
    Am,
    Merge,
    CherryPick,
    Revert,
    Bisect,
}

#[derive(Debug, thiserror::Error)]
pub enum SafetyError {
    #[error("{0}")]
    Git(#[from] GitError),
    #[error("cannot reach {url}: {stderr}")]
    Unreachable { url: String, stderr: String },
    #[error("push of {branch} to {url} failed: {stderr}")]
    Push {
        branch: String,
        url: String,
        stderr: String,
    },
    #[error("unexpected `git {cmd}` output: {line:?}")]
    Parse { cmd: &'static str, line: String },
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

type Result<T> = std::result::Result<T, SafetyError>;

/// Runs all checks on the task clone at `clone`. No network access unless
/// a branch has commits missing from every `origin` remote-tracking ref.
pub fn check(clone: &Path) -> Result<Report> {
    let git_dir = PathBuf::from(git(clone, ["rev-parse", "--absolute-git-dir"])?);
    let (unpushed, remote) = unpushed(clone)?;
    let mut report = Report {
        path: clone.to_owned(),
        safe: false,
        uncommitted: uncommitted(clone, &git_dir)?,
        unpushed,
        stashes: stashes(clone)?,
        in_progress: in_progress(&git_dir),
        worktrees: worktrees(clone)?,
        unreachable: remote.unreachable,
        on_origin: remote.on_origin,
    };
    report.safe = report.uncommitted.is_empty()
        && report.unpushed.is_empty()
        && report.stashes.is_empty()
        && report.in_progress.is_empty()
        && report.worktrees.is_empty();
    Ok(report)
}

/// Pushes `refs/heads/<branch>` to the same branch on `origin`'s pushurl
/// (never forced) and lets git update `refs/remotes/origin/<branch>`.
pub fn push(clone: &Path, branch: &str) -> Result<()> {
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    match Git::new(clone)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["push", "--porcelain", "origin", &refspec])
        .run()
    {
        Ok(_) => Ok(()),
        Err(e) => {
            let url = git(clone, ["remote", "get-url", "--push", "origin"]).unwrap_or_default();
            // --porcelain puts the per-ref rejection reason on stdout.
            let detail = match &e {
                GitError::Failed { stdout, stderr, .. } => {
                    format!("{}\n{}", stderr.trim(), stdout.trim())
                }
                GitError::Spawn { .. } => e.to_string(),
            };
            Err(SafetyError::Push {
                branch: branch.to_owned(),
                url: redact(&url),
                stderr: redact(detail.trim()),
            })
        }
    }
}

impl Report {
    /// Local branches holding unpushed commits: what `done --push` pushes.
    pub fn pushable(&self) -> Vec<&str> {
        self.unpushed
            .iter()
            .filter_map(|r| r.ref_name.strip_prefix("refs/heads/"))
            .collect()
    }

    /// Splits [`Report::pushable`] into branches `done --push` may push and
    /// those it must not. Never pushed: a `protected` branch (the repo's
    /// default branch, the task's base, a refs alias target); a branch
    /// origin already has, unless this clone pushed it before (its tracking
    /// ref's reflog shows a push) or it is `continued` (the task started
    /// from origin's branch) and the push is a fast-forward; any branch
    /// when origin could not be asked. When in doubt, do not push.
    pub fn push_plan(
        &self,
        protected: &BTreeSet<String>,
        continued: Option<&str>,
    ) -> (Vec<String>, Vec<Refused>) {
        const THEIRS: &str = "origin already has it and this clone never pushed it";
        let mut ok = Vec::new();
        let mut refused = Vec::new();
        for b in self.pushable() {
            let no = if protected.contains(b) {
                Some(("it is this repo's default or base branch", Fix::Rename))
            } else {
                match self.on_origin.as_ref().map(|on| on.get(b)) {
                    None => Some(("origin could not be asked whether it has it", Fix::Rename)),
                    Some(None) => None,
                    Some(Some(_)) if pushed_from_here(&self.path, b) => None,
                    Some(Some(sha)) => {
                        match (continued == Some(b), fast_forward(&self.path, sha, b)) {
                            (true, true) => None,
                            (true, false) => Some((
                                "origin has commits on it this clone does not have",
                                Fix::Pull,
                            )),
                            (false, true) if tracks_origin(&self.path, b) => {
                                Some((THEIRS, Fix::PushByHand))
                            }
                            (false, _) => Some((THEIRS, Fix::Rename)),
                        }
                    }
                }
            };
            match no {
                Some((why, fix)) => refused.push(Refused {
                    branch: b.to_owned(),
                    why,
                    fix,
                }),
                None => ok.push(b.to_owned()),
            }
        }
        (ok, refused)
    }

    /// Unsafe only because of branches a push would fix (no files, stash,
    /// operation, worktree, tag or detached commit).
    pub fn push_would_fix(&self) -> bool {
        !self.unpushed.is_empty()
            && self.pushable().len() == self.unpushed.len()
            && self.uncommitted.is_empty()
            && self.stashes.is_empty()
            && self.in_progress.is_empty()
            && self.worktrees.is_empty()
    }

    /// What deleting this clone would lose, for `done --discard` to print
    /// before deleting. One section per kind; empty kinds are omitted.
    pub fn loss_summary(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "{}:", self.path.display());
        if !self.unpushed.is_empty() {
            let n: usize = self.unpushed.iter().map(|r| r.commits.len()).sum();
            let _ = writeln!(s, "  unpushed commits ({n}):");
            for r in &self.unpushed {
                let _ = writeln!(s, "    {}:", short_ref(&r.ref_name));
                for c in &r.commits {
                    let _ = writeln!(s, "      {} {}", &c.sha[..c.sha.len().min(12)], c.subject);
                }
            }
        }
        for url in self
            .unreachable
            .iter()
            .filter(|_| !self.unpushed.is_empty())
        {
            let _ = writeln!(s, "  could not ask {url} whether it has them");
        }
        if !self.uncommitted.is_empty() {
            let _ = writeln!(s, "  uncommitted files ({}):", self.uncommitted.len());
            for f in &self.uncommitted {
                let _ = writeln!(s, "    {} {}", f.status, f.path);
            }
        }
        if !self.stashes.is_empty() {
            let _ = writeln!(s, "  stashes ({}):", self.stashes.len());
            for st in &self.stashes {
                let _ = writeln!(s, "    {}: {}", st.name, st.message);
            }
        }
        if !self.in_progress.is_empty() {
            let ops: Vec<_> = self.in_progress.iter().map(|o| o.name()).collect();
            let _ = writeln!(s, "  unfinished: {}", ops.join(", "));
        }
        if !self.worktrees.is_empty() {
            let _ = writeln!(s, "  linked worktrees (contents not inspected):");
            for w in &self.worktrees {
                let _ = writeln!(s, "    {}", w.display());
            }
        }
        if s.lines().count() == 1 {
            s.push_str("  nothing would be lost\n");
        }
        s
    }
}

impl Operation {
    pub fn name(self) -> &'static str {
        match self {
            Operation::Rebase => "rebase",
            Operation::Am => "am",
            Operation::Merge => "merge",
            Operation::CherryPick => "cherry-pick",
            Operation::Revert => "revert",
            Operation::Bisect => "bisect",
        }
    }
}

fn git<const N: usize>(dir: &Path, args: [&str; N]) -> Result<String> {
    Ok(Git::new(dir).args(args).read()?)
}

fn resolve(clone: &Path, refname: &str) -> Result<Option<String>> {
    let out = Git::new(clone)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{refname}^{{commit}}"))
        .run();
    match out {
        Ok(o) => Ok(Some(String::from_utf8_lossy(&o.stdout).trim().to_owned())),
        Err(GitError::Failed { code: Some(1), .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn uncommitted(clone: &Path, git_dir: &Path) -> Result<Vec<FileChange>> {
    // Never trust index stat data here: task clones run with
    // core.checkStat=minimal, and even strict stat checks miss a same-size
    // rewrite that keeps the mtime (cp -p, rsync -t) within the second of the
    // last index refresh; fsmonitor may skip lstat altogether. So status runs
    // on a throwaway copy of the index dated 1s after the epoch: every entry
    // is then "racily clean" and git compares file contents. Slower on large
    // trees (it hashes every file), but this check must never miss work.
    let scratch = tempfile::tempdir()?;
    let index = scratch.path().join("index");
    let real_index = git_dir.join("index");
    let mut status = Git::new(clone);
    if real_index.exists() {
        std::fs::copy(&real_index, &index)?;
        std::fs::File::options()
            .write(true)
            .open(&index)?
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))?;
        status = status.env("GIT_INDEX_FILE", &index);
    }
    // -z: paths are raw (no quoting); a rename/copy is followed by its source.
    let out = status
        .args([
            "-c",
            "core.checkStat=default",
            "-c",
            "core.trustctime=true",
            "-c",
            "core.untrackedCache=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
        ])
        .read()?;
    let mut files = Vec::new();
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            return Err(SafetyError::Parse {
                cmd: "status",
                line: entry.to_owned(),
            });
        }
        let (code, path) = (&entry[..2], &entry[3..]);
        if code.contains(['R', 'C']) {
            fields.next(); // rename/copy source
        }
        files.push(FileChange {
            path: path.to_owned(),
            status: code.to_owned(),
        });
    }
    // `git status` skips entries flagged assume-unchanged / skip-worktree,
    // so edits to them are invisible above. Flag them without proving a diff.
    let ls = git(clone, ["ls-files", "-v", "-z"])?;
    for entry in ls.split('\0').filter(|f| f.len() > 2) {
        let (tag, path) = (entry.as_bytes()[0], &entry[2..]);
        let status = if tag.is_ascii_lowercase() {
            "assume-unchanged"
        } else if tag == b'S' && clone.join(path).symlink_metadata().is_ok() {
            "skip-worktree" // present on disk despite being skipped
        } else {
            continue;
        };
        files.push(FileChange {
            path: path.to_owned(),
            status: status.to_owned(),
        });
    }
    Ok(files)
}

fn unpushed(clone: &Path) -> Result<(Vec<UnpushedRef>, RemoteView)> {
    // Every local ref except remote-tracking ones and the stash (reported
    // separately). Tags the Store also has at the same sha came from
    // upstream; any other tag may be the agent's.
    let refs = git(clone, ["for-each-ref", "--format=%(refname) %(objectname)"])?;
    let upstream_tags = store_tags(clone);
    let mut walk: Vec<String> = refs
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(name, sha)| {
            !name.starts_with("refs/remotes/")
                && *name != "refs/stash"
                && upstream_tags.get(*name).map(String::as_str) != Some(*sha)
        })
        .map(|(name, _)| name.to_owned())
        .collect();
    let detached = !Git::new(clone)
        .args(["symbolic-ref", "-q", "HEAD"])
        .succeeds()?;
    if detached {
        walk.push("HEAD".to_owned());
    }
    if walk.is_empty() {
        return Ok((Vec::new(), RemoteView::default()));
    }
    let mut by_ref = log_unpushed(clone, &walk, &[])?;
    let branches: Vec<&str> = by_ref
        .keys()
        .filter_map(|r| r.strip_prefix("refs/heads/"))
        .collect();
    let mut remote = RemoteView::default();
    if !branches.is_empty() {
        remote = on_remote(clone, &branches)?;
        if !remote.known.is_empty() {
            by_ref = log_unpushed(clone, &walk, &remote.known)?;
        }
    }
    let unpushed = by_ref
        .into_iter()
        .map(|(ref_name, commits)| UnpushedRef { ref_name, commits })
        .collect();
    Ok((unpushed, remote))
}

/// Commits reachable from `walk` but not from any `origin` remote-tracking
/// ref nor from `also_on_remote`, grouped by the ref they were reached from.
fn log_unpushed(
    clone: &Path,
    walk: &[String],
    also_on_remote: &[String],
) -> Result<BTreeMap<String, Vec<Commit>>> {
    let out = Git::new(clone)
        // Every entry of `walk` is `refs/...` or `HEAD` and every entry of
        // `also_on_remote` a full sha, so none parses as an option.
        .args(["log", "--source", "--format=%H%x1f%S%x1f%s"])
        .args(walk)
        .args(["--not", "--remotes=origin"])
        .args(also_on_remote)
        .read()?;
    let mut by_ref: BTreeMap<String, Vec<Commit>> = BTreeMap::new();
    for line in out.lines() {
        let mut parts = line.splitn(3, '\x1f');
        let (Some(sha), Some(source), Some(subject)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(SafetyError::Parse {
                cmd: "log",
                line: line.to_owned(),
            });
        };
        by_ref.entry(source.to_owned()).or_default().push(Commit {
            sha: sha.to_owned(),
            subject: subject.to_owned(),
        });
    }
    Ok(by_ref)
}

/// What the real remote has for `branches`, which look unpushed locally
/// (e.g. pushed, then `git fetch --prune` through a Store that had not seen
/// the push yet). For each branch it asks for the same name on `origin`'s
/// pushurl and for its configured upstream (`gh pr checkout` sets
/// `refs/pull/<n>/head`, or another remote for forks): one `git ls-remote`
/// per URL. Returns the shas found that exist locally (the commits they
/// reach are on the remote) and the redacted URLs that could not be asked.
/// The Store (origin's fetch URL) and local upstreams are never asked.
#[derive(Default)]
struct RemoteView {
    /// Remote shas that exist locally.
    known: Vec<String>,
    /// Redacted URLs that did not answer.
    unreachable: Vec<String>,
    /// Branches (of those asked) that origin's pushurl has, with their sha.
    on_origin: Option<BTreeMap<String, String>>,
}

fn on_remote(clone: &Path, branches: &[&str]) -> Result<RemoteView> {
    let get = |args: &[&str]| Git::new(clone).args(args).read().ok();
    let store = get(&["remote", "get-url", "origin"]);
    let push_url = get(&["remote", "get-url", "--push", "origin"]);
    let mut asks: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for b in branches {
        let mut ask = |url: Option<String>, refname: String| {
            if let Some(url) = url.filter(|u| Some(u) != store.as_ref()) {
                asks.entry(url).or_default().insert(refname);
            }
        };
        ask(push_url.clone(), format!("refs/heads/{b}"));
        let remote = get(&["config", "--get", &format!("branch.{b}.remote")]);
        let merge = get(&["config", "--get", &format!("branch.{b}.merge")]);
        let (Some(remote), Some(merge)) = (remote, merge) else {
            continue;
        };
        match remote.as_str() {
            "." => {} // a local branch: nothing remote about it
            "origin" => ask(push_url.clone(), merge),
            // A remote name, or a URL (gh sets one for forks).
            _ => ask(
                Some(get(&["remote", "get-url", &remote]).unwrap_or(remote)),
                merge,
            ),
        }
    }
    let mut view = RemoteView::default();
    let name = clone.file_name().unwrap_or_default().to_string_lossy();
    for (url, wanted) in &asks {
        let step = crate::progress::step("checking", format!("{name}: {url}"));
        let Ok(out) = Git::new(clone)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["ls-remote", "--", url])
            .args(wanted)
            .read()
        else {
            view.unreachable.push(redact(url));
            continue;
        };
        step.done(true);
        let is_origin = Some(url) == push_url.as_ref();
        if is_origin {
            view.on_origin = Some(BTreeMap::new());
        }
        // ls-remote patterns match ref name tails: keep exact names only.
        for (sha, name) in out
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .filter(|(_, name)| wanted.contains(*name))
        {
            if let (true, Some(b)) = (is_origin, name.strip_prefix("refs/heads/")) {
                view.on_origin
                    .get_or_insert_default()
                    .insert(b.to_owned(), sha.to_owned());
            }
            // A commit fetched here: everything it reaches is on the remote.
            // One that is not (the remote moved on) proves nothing.
            if resolve(clone, sha)?.is_some() && !view.known.iter().any(|k| k == sha) {
                view.known.push(sha.to_owned());
            }
        }
    }
    Ok(view)
}

/// `refs/remotes/origin/<branch>` was last set by a `git push` from this
/// clone (its reflog says `update by push`), not only by a fetch.
fn pushed_from_here(clone: &Path, branch: &str) -> bool {
    Git::new(clone)
        .args(["reflog", "show", "--format=%gs"])
        .arg(format!("refs/remotes/origin/{branch}"))
        .arg("--")
        .read()
        .is_ok_and(|log| log.lines().any(|l| l == "update by push"))
}

/// Pushing `branch` over `remote_sha` is a fast-forward: that commit is
/// here and the branch contains it.
fn fast_forward(clone: &Path, remote_sha: &str, branch: &str) -> bool {
    Git::new(clone)
        .args(["merge-base", "--is-ancestor", remote_sha])
        .arg(format!("refs/heads/{branch}"))
        .succeeds()
        .unwrap_or(false)
}

/// `branch`'s upstream is `origin/<branch>`.
fn tracks_origin(clone: &Path, branch: &str) -> bool {
    let get = |k: &str| {
        Git::new(clone)
            .args(["config", "--get", &format!("branch.{branch}.{k}")])
            .read()
            .ok()
    };
    get("remote").as_deref() == Some("origin")
        && get("merge") == Some(format!("refs/heads/{branch}"))
}

/// Tags of the Store (origin's fetch URL, a local path). Empty when it is
/// not a readable local repository, which only makes the check stricter.
fn store_tags(clone: &Path) -> BTreeMap<String, String> {
    let Ok(url) = git(clone, ["remote", "get-url", "origin"]) else {
        return BTreeMap::new();
    };
    let store = clone.join(url); // absolute url replaces the base
    if !store.is_dir() {
        return BTreeMap::new();
    }
    Git::new(&store)
        .args([
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/tags",
        ])
        .read()
        .map(|out| {
            out.lines()
                .filter_map(|l| l.split_once(' '))
                .map(|(n, s)| (n.to_owned(), s.to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

fn stashes(clone: &Path) -> Result<Vec<Stash>> {
    let out = git(clone, ["stash", "list", "--format=%gd%x1f%gs"])?;
    out.lines()
        .map(|l| {
            l.split_once('\x1f')
                .map(|(name, message)| Stash {
                    name: name.to_owned(),
                    message: message.to_owned(),
                })
                .ok_or_else(|| SafetyError::Parse {
                    cmd: "stash list",
                    line: l.to_owned(),
                })
        })
        .collect()
}

fn in_progress(git_dir: &Path) -> Vec<Operation> {
    let has = |p: &str| git_dir.join(p).exists();
    let mut ops = Vec::new();
    if has("rebase-merge") || (has("rebase-apply") && !has("rebase-apply/applying")) {
        ops.push(Operation::Rebase);
    }
    if has("rebase-apply/applying") {
        ops.push(Operation::Am);
    }
    if has("MERGE_HEAD") {
        ops.push(Operation::Merge);
    }
    if has("CHERRY_PICK_HEAD") {
        ops.push(Operation::CherryPick);
    }
    if has("REVERT_HEAD") {
        ops.push(Operation::Revert);
    }
    if has("BISECT_LOG") {
        ops.push(Operation::Bisect);
    }
    ops
}

fn worktrees(clone: &Path) -> Result<Vec<PathBuf>> {
    // The main worktree (the clone itself) is always listed first.
    let out = git(clone, ["worktree", "list", "--porcelain", "-z"])?;
    Ok(out
        .split('\0')
        .filter_map(|f| f.strip_prefix("worktree "))
        .skip(1)
        .map(PathBuf::from)
        .collect())
}

fn short_ref(name: &str) -> &str {
    if name == "HEAD" {
        return "HEAD (detached)";
    }
    name.strip_prefix("refs/heads/").unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_summary_of_clean_report() {
        let r = Report {
            path: "/c".into(),
            safe: true,
            uncommitted: vec![],
            unpushed: vec![],
            stashes: vec![],
            in_progress: vec![],
            worktrees: vec![],
            unreachable: vec![],
            on_origin: None,
        };
        assert_eq!(r.loss_summary(), "/c:\n  nothing would be lost\n");
    }
}
