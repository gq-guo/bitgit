//! Done-time safety checks: uncommitted, unpushed, stash.
//!
//! A task clone is an independent repository: deleting it loses everything
//! that is not on the real remote. Every check here errs towards "unsafe".
//! Branch names play no part: every local branch is judged by its commits.
//!
//! - [`check`]: uncommitted files, commits not on the real remote (all
//!   branches, tags the Store does not have, other local refs, detached
//!   HEAD, commits a checkout left only in the HEAD reflog), stashes,
//!   in-progress operations, extra worktrees. Commits are first compared
//!   with the `origin` remote-tracking refs (no network); only when a
//!   branch still has commits missing there is the real remote asked with
//!   one `git ls-remote` per URL, see [`on_remote`].
//! - [`push`]: push a branch to the same name on `origin` (its pushurl).
//! - [`Report::loss_summary`]: human-readable list of what deleting loses.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    /// Remotes that could not be asked whether they have a branch of
    /// `unpushed`; those commits stay unpushed.
    pub unreachable: Vec<Unreachable>,
    /// Which of the branches asked about exist on `origin`'s pushurl, and
    /// at which sha; `None` when it was not asked or did not answer.
    pub on_origin: Option<BTreeMap<String, String>>,
    /// Checked-out submodules that would lose work (each checked like a
    /// clone, commits judged by its remote-tracking refs only). Never pushed.
    pub submodules: Vec<Report>,
}

/// A remote `git ls-remote` could not ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unreachable {
    /// Redacted.
    pub url: String,
    /// git's stderr (redacted): the ssh or auth message to act on.
    pub error: String,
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
    /// Origin did not answer (network, auth): check it, then retry.
    CheckRemote,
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
    #[error("git {0} (what is in it is unknown)")]
    Unreadable(String),
    #[error("not a git repository of its own: {}", .0.display())]
    NotOwnRepo(PathBuf),
}

type Result<T> = std::result::Result<T, SafetyError>;

/// How long one `git ls-remote` may take: it answers in seconds, and one
/// stuck on a dead (shared ssh) connection would hold the task lock.
pub const ASK_TIMEOUT: Duration = Duration::from_secs(60);

/// How the work tree's contents are compared with the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hashing {
    /// Up to this many `git status` at once, each on part of the tree.
    pub jobs: usize,
    /// With fewer index entries than this, one `git status` does it all.
    pub min_files: usize,
}

impl Hashing {
    pub const SERIAL: Hashing = Hashing {
        jobs: 1,
        min_files: usize::MAX,
    };

    /// `jobs` at once on clones with at least 4,000 index entries.
    pub fn parallel(jobs: usize) -> Hashing {
        Hashing {
            jobs,
            min_files: 4000,
        }
    }
}

/// Runs all checks on the task clone at `clone`. No network access unless
/// a branch has commits missing from every `origin` remote-tracking ref.
pub fn check(clone: &Path) -> Result<Report> {
    check_with(clone, Hashing::SERIAL)
}

/// [`check`], comparing file contents as `hashing` says. The verdict and
/// every list are the same whichever way they are compared.
pub fn check_with(clone: &Path, hashing: Hashing) -> Result<Report> {
    // Without a .git of its own, git would judge (and push) an enclosing repository.
    let out = git(
        clone,
        ["rev-parse", "--absolute-git-dir", "--show-toplevel"],
    )?;
    let (git_dir, top) = out.split_once('\n').unwrap_or((&out, ""));
    let same = |a: &Path, b: &Path| matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b);
    if top.is_empty() || !same(Path::new(top), clone) {
        return Err(SafetyError::NotOwnRepo(clone.to_owned()));
    }
    let git_dir = PathBuf::from(git_dir);
    // `<tag> <mode> <sha> <stage>\t<path>`, tag as `ls-files -v`.
    let ls = git(clone, ["ls-files", "-v", "-s", "-z"])?;
    let entries = index_entries(&ls);
    let (unpushed, remote) = unpushed(clone)?;
    let mut report = Report {
        path: clone.to_owned(),
        safe: false,
        uncommitted: uncommitted(clone, &git_dir, &entries, hashing)?,
        unpushed,
        stashes: stashes(clone)?,
        in_progress: in_progress(&git_dir),
        worktrees: worktrees(clone)?,
        unreachable: remote.unreachable,
        on_origin: remote.on_origin,
        submodules: submodules(clone, &entries, hashing)?,
    };
    report.safe = report.uncommitted.is_empty()
        && report.unpushed.is_empty()
        && report.stashes.is_empty()
        && report.in_progress.is_empty()
        && report.worktrees.is_empty()
        && report.submodules.is_empty();
    Ok(report)
}

/// [`check_with`] of every submodule checked out in `clone` (a gitlink of
/// the index whose path has a `.git`); the unsafe ones.
fn submodules(clone: &Path, entries: &[(u8, &str, &str)], hashing: Hashing) -> Result<Vec<Report>> {
    let paths: BTreeSet<&str> = entries
        .iter()
        .filter(|(_, meta, path)| {
            meta.starts_with("160000 ") && clone.join(path).join(".git").exists()
        })
        .map(|&(_, _, path)| path)
        .collect();
    let mut out = Vec::new();
    for path in paths {
        let r = check_with(&clone.join(path), hashing)?;
        if !r.safe {
            out.push(r);
        }
    }
    Ok(out)
}

/// Pushes `refs/heads/<branch>` to the same branch on `origin`'s pushurl
/// (never forced) and lets git update `refs/remotes/origin/<branch>`.
/// Killed after `limit`: then an error, like any failed push.
pub fn push(clone: &Path, branch: &str, limit: Duration) -> Result<()> {
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    match Git::new(clone)
        .env("GIT_TERMINAL_PROMPT", "0")
        .own_ssh()
        .timeout(limit)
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
                    None => Some((
                        "origin could not be asked whether it has it",
                        Fix::CheckRemote,
                    )),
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
            && self.submodules.is_empty()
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
                if r.ref_name.starts_with("HEAD@{") {
                    // HEAD@{n} shifts as HEAD moves: name the commit instead.
                    let tip = r
                        .commits
                        .first()
                        .map_or("", |c| &c.sha[..c.sha.len().min(12)]);
                    let _ = writeln!(
                        s,
                        "    left behind by a checkout (keep with: git branch <name> {tip}):"
                    );
                } else {
                    let _ = writeln!(s, "    {}:", short_ref(&r.ref_name));
                }
                for c in &r.commits {
                    let _ = writeln!(s, "      {} {}", &c.sha[..c.sha.len().min(12)], c.subject);
                }
            }
        }
        for u in self
            .unreachable
            .iter()
            .filter(|_| !self.unpushed.is_empty())
        {
            let _ = writeln!(s, "  could not ask {} whether it has them", u.url);
            for l in u.error.lines().filter(|l| !l.trim().is_empty()) {
                let _ = writeln!(s, "    {}", l.trim_end());
            }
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
        for sub in &self.submodules {
            let rel = sub.path.strip_prefix(&self.path).unwrap_or(&sub.path);
            let _ = writeln!(
                s,
                "  submodule {} has work only here (never pushed by bitgit):",
                rel.display()
            );
            for l in sub.loss_summary().lines().skip(1) {
                let _ = writeln!(s, "  {l}");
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

fn uncommitted(
    clone: &Path,
    git_dir: &Path,
    entries: &[(u8, &str, &str)],
    hashing: Hashing,
) -> Result<Vec<FileChange>> {
    // Never trust index stat data here: task clones run with
    // core.checkStat=minimal, and even strict stat checks miss a same-size
    // rewrite that keeps the mtime (cp -p, rsync -t) within the second of the
    // last index refresh; fsmonitor may skip lstat altogether. So status runs
    // on a throwaway copy of the index dated 1s after the epoch: every entry
    // is then "racily clean" and git compares file contents. Slower on large
    // trees (it hashes every file), but this check must never miss work.
    let scratch = tempfile::tempdir()?;
    let parts = match entries.len() >= hashing.min_files {
        true => parts(clone, git_dir, entries, hashing.jobs)?,
        false => None,
    };
    let mut files = match parts {
        None => status(clone, git_dir, &scratch.path().join("index"), &[])?,
        Some(parts) => status_in_parts(clone, git_dir, scratch.path(), &parts)?,
    };
    // `git status` skips entries flagged assume-unchanged / skip-worktree,
    // so edits to them are invisible above. Flag them without proving a diff.
    for &(tag, _, path) in entries {
        let status = if tag.is_ascii_lowercase() {
            "assume-unchanged"
        } else if tag == b'S' && !missing(&clone.join(path)) {
            "skip-worktree" // present on disk (or cannot tell) despite being skipped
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

/// `git status` of `pathspec` (all when empty) against a copy of the index
/// at `index` dated near the epoch, parsed.
fn status(
    clone: &Path,
    git_dir: &Path,
    index: &Path,
    pathspec: &[String],
) -> Result<Vec<FileChange>> {
    let real_index = git_dir.join("index");
    let mut status = Git::new(clone);
    if real_index.exists() {
        std::fs::copy(&real_index, index)?;
        std::fs::File::options()
            .write(true)
            .open(index)?
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))?;
        status = status.env("GIT_INDEX_FILE", index);
    }
    // -z: paths are raw (no quoting); a rename/copy is followed by its source.
    // C locale: the warning below is matched in English.
    let out = status
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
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
            // `ignore = dirty|all` in .gitmodules or config would hide a dirty submodule.
            "--ignore-submodules=none",
        ])
        .args(pathspec.iter().map(|p| format!(":(literal){p}")))
        .run()?;
    // git skips a directory it cannot open with only a warning and exit 0:
    // nothing in it would be reported.
    let stderr = String::from_utf8_lossy(&out.stderr);
    if let Some(w) = stderr
        .lines()
        .find_map(|l| l.strip_prefix("warning: could not open directory"))
    {
        return Err(SafetyError::Unreadable(format!(
            "could not open directory{w}"
        )));
    }
    let out = String::from_utf8_lossy(&out.stdout);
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
    Ok(files)
}

/// Only "not found" is missing; a path that cannot be looked at may exist.
fn missing(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Splits the work tree for [`status_in_parts`]: the top-level names of
/// every index entry and of everything on disk (but `.git`), dealt into up
/// to `jobs` parts balanced by index entries. `None` (one `git status`)
/// whenever splitting could change what `git status` reports or how:
/// changes in the index (a rename is only seen whole), intent-to-add
/// entries, no commit yet, submodules, sparse checkouts, unmerged entries,
/// names that are not UTF-8, or fewer than two names or jobs.
fn parts(
    clone: &Path,
    git_dir: &Path,
    entries: &[(u8, &str, &str)],
    jobs: usize,
) -> Result<Option<Vec<Vec<String>>>> {
    if jobs < 2 || git_dir.join("info/sparse-checkout").exists() {
        return Ok(None);
    }
    let mut weight: BTreeMap<String, usize> = BTreeMap::new();
    for &(tag, meta, path) in entries {
        let mut f = meta.split(' '); // mode sha stage
        let (mode, stage) = (f.next(), f.nth(1));
        if tag == b'S' || mode == Some("160000") || stage != Some("0") || path.contains('\u{fffd}')
        {
            return Ok(None);
        }
        let top = path.split('/').next().unwrap_or(path);
        *weight.entry(top.to_owned()).or_default() += 1;
    }
    for e in std::fs::read_dir(clone)? {
        let name = e?.file_name();
        let Some(name) = name.to_str() else {
            return Ok(None);
        };
        if name != ".git" {
            weight.entry(name.to_owned()).or_insert(1);
        }
    }
    let jobs = jobs.min(weight.len());
    if jobs < 2 {
        return Ok(None);
    }
    let staged = Git::new(clone)
        .args([
            "diff-index",
            "--cached",
            "--quiet",
            "--ita-visible-in-index",
        ])
        .args(["HEAD", "--"])
        .succeeds();
    if !matches!(staged, Ok(true)) {
        return Ok(None);
    }
    // Heaviest name first into the lightest part.
    let mut names: Vec<(&String, &usize)> = weight.iter().collect();
    names.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let mut parts: Vec<(usize, Vec<String>)> = vec![(0, Vec::new()); jobs];
    for (name, w) in names {
        let lightest = parts.iter_mut().min_by_key(|p| p.0).expect("jobs >= 2");
        lightest.0 += w;
        lightest.1.push(name.clone());
    }
    let parts: Vec<Vec<String>> = parts.into_iter().map(|p| p.1).collect();
    // Together the parts are exactly every name, each once.
    let mut all: Vec<&String> = parts.iter().flatten().collect();
    all.sort();
    if !all.iter().copied().eq(weight.keys()) {
        debug_assert!(false, "parts do not cover the work tree");
        return Ok(None);
    }
    Ok(Some(parts))
}

/// [`status`] of each part at once, merged in the order one `git status`
/// prints: tracked changes by path, then untracked files by path.
fn status_in_parts(
    clone: &Path,
    git_dir: &Path,
    scratch: &Path,
    parts: &[Vec<String>],
) -> Result<Vec<FileChange>> {
    let results: Vec<Result<Vec<FileChange>>> = std::thread::scope(|s| {
        let handles: Vec<_> = parts
            .iter()
            .enumerate()
            .map(|(i, part)| {
                let index = scratch.join(format!("index-{i}"));
                s.spawn(move || status(clone, git_dir, &index, part))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("status worker panicked"))
            .collect()
    });
    let mut all = Vec::new();
    for r in results {
        all.extend(r?);
    }
    all.sort_by(|a, b| (a.status == "??", &a.path).cmp(&(b.status == "??", &b.path)));
    all.dedup();
    Ok(all)
}

/// `(tag, "<mode> <sha> <stage>", path)` of each `ls-files -v -s -z` entry.
fn index_entries(ls: &str) -> Vec<(u8, &str, &str)> {
    ls.split('\0')
        .filter(|f| f.len() > 2)
        .filter_map(|e| {
            let (meta, path) = e.split_once('\t')?;
            Some((e.as_bytes()[0], &meta[2..], path))
        })
        .collect()
}

/// The parts [`check_with`] would hash at once (`None`: one `git status`).
/// For tests.
pub fn content_parts(clone: &Path, jobs: usize) -> Result<Option<Vec<Vec<String>>>> {
    let git_dir = PathBuf::from(git(clone, ["rev-parse", "--absolute-git-dir"])?);
    let ls = git(clone, ["ls-files", "-v", "-s", "-z"])?;
    let entries = index_entries(&ls);
    parts(clone, &git_dir, &entries, jobs)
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
        remote = on_remote(clone, &branches, ASK_TIMEOUT)?;
        if !remote.known.is_empty() {
            by_ref = log_unpushed(clone, &walk, &remote.known)?;
        }
    }
    let mut unpushed: Vec<UnpushedRef> = by_ref
        .into_iter()
        .map(|(ref_name, commits)| UnpushedRef { ref_name, commits })
        .collect();
    unpushed.extend(left_behind(clone)?);
    Ok((unpushed, remote))
}

/// Commits a checkout left behind: when HEAD moved away from a detached
/// HEAD, or from a branch that no longer exists, the commit it was on is
/// then held only by the HEAD reflog (e.g. commits made on a detached HEAD,
/// then `git switch` back to the branch). Reported as `HEAD@{n}` when no
/// ref reaches them; commits a branch, tag, remote-tracking ref or stash
/// still holds are judged through that ref instead. Amends and rebases of
/// an existing branch are not checkouts and are not reported.
fn left_behind(clone: &Path) -> Result<Vec<UnpushedRef>> {
    // No HEAD reflog (core.logAllRefUpdates=false): nothing to look at.
    let Ok(log) = Git::new(clone)
        .args(["reflog", "show", "--format=%H%x1f%gs", "HEAD", "--"])
        .read()
    else {
        return Ok(Vec::new());
    };
    let entries: Vec<(&str, &str)> = log.lines().filter_map(|l| l.split_once('\x1f')).collect();
    let mut left: Vec<(String, String)> = Vec::new(); // (sha, HEAD@{n})
    for (i, (_, subject)) in entries.iter().enumerate() {
        let Some(from) = subject
            .strip_prefix("checkout: moving from ")
            .and_then(|rest| rest.split_once(" to "))
            .map(|(from, _)| from)
        else {
            continue;
        };
        // HEAD@{i+1} is where HEAD was before this checkout.
        let Some((before, _)) = entries.get(i + 1) else {
            continue;
        };
        if left.iter().any(|(sha, _)| sha == before)
            || resolve(clone, &format!("refs/heads/{from}"))?.is_some()
        {
            continue;
        }
        left.push(((*before).to_owned(), format!("HEAD@{{{}}}", i + 1)));
    }
    if left.is_empty() {
        return Ok(Vec::new());
    }
    let out = Git::new(clone)
        // Full shas from the reflog: none parses as an option.
        .args(["log", "--source", "--format=%H%x1f%S%x1f%s"])
        .args(left.iter().map(|(sha, _)| sha))
        .args(["--not", "--all"])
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
        let name = left
            .iter()
            .find(|(s, _)| s == source)
            .map_or_else(|| source.to_owned(), |(_, n)| n.clone());
        by_ref.entry(name).or_default().push(Commit {
            sha: sha.to_owned(),
            subject: subject.to_owned(),
        });
    }
    Ok(by_ref
        .into_iter()
        .map(|(ref_name, commits)| UnpushedRef { ref_name, commits })
        .collect())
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
    /// Remotes that did not answer.
    unreachable: Vec<Unreachable>,
    /// Branches (of those asked) that origin's pushurl has, with their sha.
    on_origin: Option<BTreeMap<String, String>>,
}

fn on_remote(clone: &Path, branches: &[&str], limit: Duration) -> Result<RemoteView> {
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
        let out = match Git::new(clone)
            .env("GIT_TERMINAL_PROMPT", "0")
            .own_ssh()
            .timeout(limit)
            .args(["ls-remote", "--", url])
            .args(wanted)
            .read()
        {
            Ok(out) => out,
            Err(e) => {
                let error = match e.stderr().trim() {
                    "" => e.to_string(),
                    s => s.to_owned(),
                };
                view.unreachable.push(Unreachable {
                    url: redact(url),
                    error: redact(&error),
                });
                continue;
            }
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
            submodules: vec![],
        };
        assert_eq!(r.loss_summary(), "/c:\n  nothing would be lost\n");
    }

    #[test]
    fn remote_that_hangs_is_unreachable_after_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let c = dir.path();
        for args in [
            &["init", "--quiet"][..],
            &["config", "protocol.ext.allow", "always"],
            &["remote", "add", "origin", "/nonexistent"],
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                "ext::sh -c sleep% 30",
            ],
        ] {
            Git::new(c).args(args).run().unwrap();
        }
        let start = std::time::Instant::now();
        let view = on_remote(c, &["b"], Duration::from_millis(300)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(view.unreachable.len(), 1);
        assert!(
            view.unreachable[0].error.contains("killed after"),
            "{:?}",
            view.unreachable
        );
        assert_eq!(view.on_origin, None, "unanswered: nothing may be pushed");
    }
}
