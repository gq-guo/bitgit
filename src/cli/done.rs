//! `bitgit done`: safety-check every repo of a task, optionally push and
//! open pull requests, then delete the task directory and archive its
//! manifest.
//!
//! All or nothing: if any repo would lose work, or any pull request cannot
//! be opened, nothing is deleted.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::common;
use crate::config::{GitRef, ProjectManifest, RepoSpec};
use crate::diag::{self, redact};
use crate::error::{Error, HintExt, Result};
use crate::gitx::Git;
use crate::manifest::{self, RepoEntry, Task, TaskId, TaskState};
use crate::metrics::{self, Kind};
use crate::paths::Paths;
use crate::progress;
use crate::repoid::RepoId;
use crate::safety::{self, Fix, Hashing, Report};
use crate::store::{DEFAULT_LOCK_TIMEOUT, RefreshOpts, Store};
use crate::taskclone;

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    pub task: common::TaskArg,
    /// Push every branch holding unpushed commits (same name on origin), then re-check
    // With --discard a push that cannot fix everything (or is rejected) would end in deleting what it could have pushed.
    #[arg(long, conflicts_with = "discard")]
    pub push: bool,
    /// Push, then open a pull request for each repo's current branch with `gh pr create`
    #[arg(long, conflicts_with = "discard")]
    pub pr: bool,
    /// Delete even if work would be lost (lists what is lost first)
    #[arg(long)]
    pub discard: bool,
    /// Print the result as JSON on stdout (with --pr, the pull requests)
    #[arg(long)]
    pub json: bool,
}

/// One repo's verdict.
struct Verdict {
    name: String,
    id: RepoId,
    safe: bool,
    /// What would be lost / why it is unsafe (empty when safe).
    detail: String,
    /// Unsafe only because of branches `--push` would push.
    push_fixes: bool,
    /// Branches `--push` pushes (only acted on when every repo is safe or
    /// `push_fixes`).
    to_push: Vec<String>,
    /// For a refused branch: the commands that save its commits instead.
    fix: Option<String>,
    /// Branches this run pushed, whatever the verdict.
    pushed: Vec<String>,
}

/// What `--pr` does for one repo, decided before anything is pushed.
struct PrPlan {
    name: String,
    clone: PathBuf,
    /// The current branch; empty when HEAD is detached.
    branch: String,
    /// gh's `--repo`: `owner/name` on github.com, `host/owner/name` on a
    /// GitHub Enterprise host; `None` = skip, for the reason in `skip`.
    repo: Option<String>,
    skip: Option<String>,
    /// `--base`: the `.bitgit.toml` ref when it is a branch.
    base: Option<String>,
    /// `--title`: set only when `[pr] title_prefix` applies.
    title: Option<String>,
    /// The task continued an existing branch: its open PR may target any
    /// base, so look for one before creating.
    continues: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum PrState {
    Created,
    Existing,
    Skipped,
    Failed,
}

#[derive(Debug, Serialize)]
struct PrOutput {
    name: String,
    pr_url: Option<String>,
    pr_state: PrState,
    /// Every open PR of the branch, when there are several (`pr_url` is the
    /// first).
    #[serde(skip_serializing_if = "one_or_none")]
    pr_urls: Vec<String>,
    /// `gh`'s stderr (redacted) when it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Why no pull request was opened, when skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<String>,
    /// `merged` or `closed`: a continued branch's last pull request, when
    /// none was open and a new one was opened.
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_pr_state: Option<String>,
}

/// The `--json` output.
#[derive(Debug, Serialize)]
struct Output {
    task: String,
    deleted: bool,
    archived: Option<PathBuf>,
    /// Why the manifest was not archived although the task was deleted.
    #[serde(skip_serializing_if = "Option::is_none")]
    archive_error: Option<String>,
    /// The pull requests of `--pr`; empty without it.
    repos: Vec<PrOutput>,
    /// Every repo's safety check, when done refuses or a pull request fails.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    verdicts: Vec<VerdictOutput>,
}

#[derive(Debug, Serialize)]
struct VerdictOutput {
    name: String,
    safe: bool,
    /// What would be lost (empty when safe).
    detail: String,
    /// The commands that save a refused branch's commits.
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
    /// Branches this run pushed.
    pushed: Vec<String>,
}

/// The `--json` object of a run that deleted nothing.
fn refused(task: &TaskId, prs: &[PrOutput], verdicts: &[Verdict]) -> Output {
    let mut out = output(task, prs, None);
    out.verdicts = verdicts
        .iter()
        .map(|v| VerdictOutput {
            name: v.name.clone(),
            safe: v.safe,
            detail: v.detail.clone(),
            fix: v.fix.clone(),
            pushed: v.pushed.clone(),
        })
        .collect();
    out
}

pub fn run(args: Args) -> Result<()> {
    let (paths, _) = common::home()?;
    let (root, project) = common::project(None)?;
    let id =
        TaskId::parse(args.task.get()).hint("task ids are letters, digits, '-', '_' and '.'")?;
    let task = Task::new(&paths, &root, id);
    let _lock = common::lock_task(&task)?;
    let Some(m) = task.load()? else {
        return Err(Error::new(
            format!("no task {} in {}", task.id(), root.display()),
            "bitgit status",
        ));
    };

    // --pr: everything that can be known locally fails before any push.
    let plans = if args.pr {
        check_gh(task.id())?;
        let hosts = GhHosts::default();
        // A few git calls per repo: side by side; the first error in repo order wins.
        common::parallel(&m.repos, |e| {
            plan(e, &paths, &project, task.id(), m.git_ref.as_deref(), &hosts)
        })
        .into_iter()
        .collect::<Result<Vec<_>>>()?
    } else {
        Vec::new()
    };

    let push = args.push || args.pr;
    // Each repo's check hashes its whole work tree: run them side by side.
    // Nothing is pushed until every repo is known to be fixable by pushing
    // only branches that may be pushed.
    // Whatever bitgit did not put in the task directory goes with it.
    let foreign = foreign_entries(&task.dir(), &m)?;
    let foreign_detail = (!foreign.is_empty()).then(|| {
        let mut d = format!(
            "{}:\n  not made by bitgit ({}):\n",
            task.dir().display(),
            foreign.len()
        );
        for f in &foreign {
            let _ = writeln!(d, "    {f}");
        }
        d
    });
    let ctx = (&paths, &project, task.id());
    let mut verdicts = judge_all(&m.repos, ctx, &[]);
    // A skipped PR while the commits sit on another branch: pushing them and
    // deleting the task would leave them with no pull request.
    for (p, v) in plans.iter().zip(&verdicts) {
        let (Some(why), Some(b)) = (&p.skip, v.to_push.iter().find(|b| **b != p.branch)) else {
            continue;
        };
        return Err(Error::new(
            format!(
                "task {}: repo {}: {b} has commits but its pull request would be skipped ({why}); nothing pushed or deleted",
                task.id(),
                p.name
            ),
            format!(
                "git -C {} switch {}, then bitgit done {} --pr",
                common::shell_quote(&p.clone.display().to_string()),
                sh_branch(b),
                task.id()
            ),
        )
        .with_partial(refused(task.id(), &[], &verdicts)));
    }
    let fixable = verdicts.iter().all(|v| v.safe || v.push_fixes);
    // No push when done will stop anyway.
    if push && fixable && foreign.is_empty() && verdicts.iter().any(|v| !v.to_push.is_empty()) {
        let pushes: Vec<Vec<String>> = verdicts.iter().map(|v| v.to_push.clone()).collect();
        verdicts = judge_all(&m.repos, ctx, &pushes);
    }
    let unsafe_: Vec<&Verdict> = verdicts.iter().filter(|v| !v.safe).collect();
    if !unsafe_.is_empty() || foreign_detail.is_some() {
        let mut detail: String = unsafe_.iter().map(|v| v.detail.as_str()).collect();
        detail.push_str(foreign_detail.as_deref().unwrap_or_default());
        // Repos are pushed side by side: one refusing does not undo another's push.
        let pushed: Vec<&Verdict> = verdicts.iter().filter(|v| !v.pushed.is_empty()).collect();
        if !pushed.is_empty() {
            detail.push_str("already pushed by this run:\n");
            for v in pushed {
                let _ = writeln!(detail, "  {}: {}", v.name, v.pushed.join(", "));
            }
        }
        if !args.discard {
            for v in &unsafe_ {
                metrics::record(
                    &paths,
                    &v.id,
                    Kind::DoneBlocked {
                        task: task.id().to_string(),
                    },
                );
            }
            let mut names: Vec<&str> = unsafe_.iter().map(|v| v.name.as_str()).collect();
            if !foreign.is_empty() {
                names.push(FOREIGN);
            }
            // The task directory first: nothing is pushed while it holds them.
            // --discard only when they are all it would drop: a repo's work
            // would go with them.
            let hint = if !foreign.is_empty() {
                let rerun = match (args.pr, args.push) {
                    (true, _) => format!("bitgit done {} --pr", task.id()),
                    (_, true) => format!("bitgit done {} --push", task.id()),
                    _ => format!("bitgit done {}", task.id()),
                };
                let moved = format!(
                    "move them out of {}, then rerun {rerun}",
                    common::shell_quote(&task.dir().display().to_string())
                );
                if unsafe_.is_empty() {
                    format!(
                        "{moved}; to delete them with the task, bitgit done {} --discard",
                        task.id()
                    )
                } else {
                    moved
                }
            } else if unsafe_.iter().all(|v| v.push_fixes) {
                format!(
                    "bitgit done {} --push (or --pr to open a pull request)",
                    task.id()
                )
            } else if let Some(fix) = unsafe_.iter().find_map(|v| v.fix.as_ref()) {
                fix.clone()
            } else {
                format!(
                    "to keep it, commit it on a branch, then bitgit done {} --push; to drop it, bitgit done {} --discard",
                    task.id(),
                    task.id()
                )
            };
            return Err(Error::new(
                format!(
                    "task {}: {} would lose work; nothing deleted",
                    task.id(),
                    names.join(", ")
                ),
                hint,
            )
            .with_detail(detail)
            .with_partial(refused(task.id(), &[], &verdicts)));
        }
        // stdout is for the JSON object alone.
        match args.json {
            true => eprint!("discarding:\n{detail}"),
            false => print!("discarding:\n{detail}"),
        }
    }

    // One gh round trip (~3 s) per repo, all at once; results in plan order.
    let prs: Vec<PrOutput> = common::parallel(&plans, open_pr);
    let failed: Vec<&PrOutput> = prs
        .iter()
        .filter(|p| p.pr_state == PrState::Failed)
        .collect();
    if !failed.is_empty() {
        let names: Vec<&str> = failed.iter().map(|p| p.name.as_str()).collect();
        let detail: String = failed
            .iter()
            .map(|p| {
                let err = p.error.as_deref().unwrap_or_default().trim_end();
                format!("{}:\n  {}\n", p.name, err.replace('\n', "\n  "))
            })
            .collect();
        if !args.json {
            print_result(&args, task.id(), &prs, None)?;
        }
        return Err(Error::new(
            format!(
                "task {}: could not open a pull request for {}; branches are pushed, nothing deleted",
                task.id(),
                names.join(", ")
            ),
            format!("fix the cause, then rerun bitgit done {} --pr", task.id()),
        )
        .with_detail(detail)
        .with_partial(refused(task.id(), &prs, &verdicts)));
    }
    // The gh calls took seconds: work saved meanwhile must not go unreported.
    if prs
        .iter()
        .any(|p| matches!(p.pr_state, PrState::Created | PrState::Existing))
    {
        let again = judge_all(&m.repos, ctx, &[]);
        let changed: Vec<&Verdict> = again.iter().filter(|v| !v.safe).collect();
        if !changed.is_empty() {
            let names: Vec<&str> = changed.iter().map(|v| v.name.as_str()).collect();
            let mut detail: String = changed.iter().map(|v| v.detail.as_str()).collect();
            detail.push_str("pull requests stay open:\n");
            for p in &prs {
                for url in p.pr_url.iter().chain(p.pr_urls.iter().skip(1)) {
                    let _ = writeln!(detail, "  {}: {url}", p.name);
                }
            }
            return Err(Error::new(
                format!(
                    "task {}: {} changed while the pull requests were opened; nothing deleted",
                    task.id(),
                    names.join(", ")
                ),
                format!("bitgit done {} --pr", task.id()),
            )
            .with_detail(detail)
            .with_partial(refused(task.id(), &prs, &again)));
        }
    }

    // A full disk must not stop the delete that frees it. The state only
    // shows in a manifest that a killed done leaves behind, and gc archives
    // a trash's manifest whatever its state.
    if let Err(e) = task.update(|m| {
        m.state = TaskState::Done;
        Ok(())
    }) && !crate::error::is_disk_full(&e)
    {
        return Err(e.into());
    }
    // For the archive, should there be no room for it until the task is gone.
    let saved = std::fs::read(task.manifest_path());
    let dir = task.dir();
    // Rename first: killed after this, gc finds the manifest in the trash
    // and archives it; killed before, the task is still whole.
    let trash = match taskclone::to_trash(&dir, &paths.locks_dir()) {
        // A full APFS refuses even the rename and the trash's lock file;
        // deleting still works. Free space with the clones, the manifest
        // kept (killed now, rerunning done finishes the job), then retry.
        Err(e) if e.disk_full => {
            let repos = m.repos.iter().map(|r| (r.name.as_str(), r.path.as_path()));
            for clone in own_clones(&dir, repos) {
                taskclone::remove_tree(&clone)?;
            }
            match taskclone::to_trash(&dir, &paths.locks_dir()) {
                // Still no room: the rest goes here and now, the manifest last.
                Err(e) if e.disk_full => {
                    delete_in_place(&dir)?;
                    let archived = archive_saved(&task, saved);
                    return print_result(&args, task.id(), &prs, Some((&dir, archived)));
                }
                r => r,
            }
        }
        r => r,
    }?
    .ok_or_else(|| Error::new(format!("{} is gone", dir.display()), "bitgit status"))?;
    let archived = match task.archive_from(&trash.dir.join(manifest::FILE_NAME)) {
        Ok(a) => {
            trash.delete()?;
            Ok(a)
        }
        Err(e) if crate::error::is_disk_full(&e) => {
            trash.delete_now()?;
            archive_saved(&task, saved)
        }
        Err(e) => {
            trash.restore(&dir);
            return Err(e.into());
        }
    };
    print_result(&args, task.id(), &prs, Some((&dir, archived)))
}

/// The task's clones as directories of the task directory `dir`, by the
/// names [`foreign_entries`] counts as bitgit's own: a repo's name or the
/// last part of its manifest path. Never outside `dir`, even when the
/// manifest's paths point elsewhere (a project moved or copied).
fn own_clones<'a>(
    dir: &Path,
    repos: impl IntoIterator<Item = (&'a str, &'a Path)>,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for (name, path) in repos {
        for n in [Some(std::ffi::OsStr::new(name)), path.file_name()]
            .into_iter()
            .flatten()
        {
            let one_part = matches!(
                Path::new(n).components().collect::<Vec<_>>()[..],
                [std::path::Component::Normal(_)]
            );
            let p = dir.join(n);
            if one_part && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// Deletes the task directory where it is, its manifest last: killed
/// before that, the task is still there for done to finish.
fn delete_in_place(dir: &Path) -> Result<()> {
    use anyhow::Context;
    let manifest = dir.join(manifest::FILE_NAME);
    let cannot = |p: &Path| format!("cannot delete {}", p.display());
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))?;
    for e in entries {
        let p = e
            .with_context(|| format!("cannot read {}", dir.display()))?
            .path();
        if p == manifest {
            continue;
        }
        match p.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            true => taskclone::remove_tree(&p)?,
            false => std::fs::remove_file(&p).with_context(|| cannot(&p))?,
        }
    }
    std::fs::remove_file(&manifest).with_context(|| cannot(&manifest))?;
    std::fs::remove_dir(dir).with_context(|| cannot(dir))?;
    Ok(())
}

/// Archives the manifest read before the task directory was deleted, or
/// says why it could not.
fn archive_saved(task: &Task, saved: io::Result<Vec<u8>>) -> std::result::Result<PathBuf, String> {
    saved
        .map_err(anyhow::Error::from)
        .and_then(|b| Ok(task.archive_bytes(&b)?))
        .map_err(|e| format!("{e:#}"))
}

/// How `done` names the task directory's own content in its refusal.
const FOREIGN: &str = "files not made by bitgit";

/// Entries of the task directory `dir` that bitgit did not make, sorted,
/// directories with a trailing `/`. bitgit's own: the manifest, each repo's
/// clone and its `<repo>.tmp` staging directory, `.trash-*` directories and
/// the manifest's `.bitgit-tmp-*` temp files; also macOS Finder's
/// `.DS_Store`, which goes with the task.
fn foreign_entries(dir: &Path, m: &manifest::TaskManifest) -> Result<Vec<String>> {
    let read = |e: io::Error| {
        Error::new(
            format!("cannot read {}: {e}", dir.display()),
            crate::error::DEFAULT_HINT,
        )
    };
    let is_repo = |n: &str| {
        m.repos
            .iter()
            .any(|r| r.name == n || r.path.file_name().is_some_and(|f| f == n))
    };
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).map_err(read)? {
        let e = e.map_err(read)?;
        let name = e.file_name().to_string_lossy().into_owned();
        let kind = e.file_type().map_err(read)?;
        let is_dir = kind.is_dir();
        let own = name == manifest::FILE_NAME
            || (kind.is_file() && name == manifest::FINDER_FILE)
            || is_repo(&name)
            || (is_dir && name.strip_suffix(".tmp").is_some_and(is_repo))
            || (is_dir && name.starts_with(".trash-"))
            || (!is_dir && name.starts_with(manifest::TEMP_PREFIX));
        if !own {
            out.push(if is_dir { format!("{name}/") } else { name });
        }
    }
    out.sort();
    Ok(out)
}

fn output(
    task: &TaskId,
    prs: &[PrOutput],
    archived: Option<&std::result::Result<PathBuf, String>>,
) -> Output {
    Output {
        task: task.to_string(),
        deleted: archived.is_some(),
        archived: archived.and_then(|a| a.clone().ok()),
        archive_error: archived.and_then(|a| a.clone().err()),
        repos: prs
            .iter()
            .map(|p| PrOutput {
                name: p.name.clone(),
                pr_url: p.pr_url.clone(),
                pr_state: p.pr_state,
                pr_urls: p.pr_urls.clone(),
                error: p.error.clone(),
                skip_reason: p.skip_reason.clone(),
                previous_pr_state: p.previous_pr_state.clone(),
            })
            .collect(),
        verdicts: Vec::new(),
    }
}

fn print_result(
    args: &Args,
    task: &TaskId,
    prs: &[PrOutput],
    deleted: Option<(&Path, std::result::Result<PathBuf, String>)>,
) -> Result<()> {
    if args.json {
        let out = output(task, prs, deleted.as_ref().map(|(_, a)| a));
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    if args.pr {
        println!("pull requests:");
        for p in prs {
            let state = match p.pr_state {
                PrState::Created => "created",
                PrState::Existing => "existing",
                PrState::Skipped => "skipped",
                PrState::Failed => "failed",
            };
            let skipped = p.skip_reason.as_ref().map(|r| format!("({r})"));
            let url = p.pr_url.as_deref().or(skipped.as_deref()).unwrap_or("-");
            println!("  {}  {state}  {url}", p.name);
            for url in p.pr_urls.iter().skip(1) {
                println!("  {}  {state}  {url}", p.name);
            }
        }
    }
    if let Some((dir, archived)) = deleted {
        println!("deleted {}", dir.display());
        match archived {
            Ok(a) => println!("manifest archived to {}", a.display()),
            Err(e) => println!("manifest not archived: {e}"),
        }
    }
    Ok(())
}

/// Fails unless `gh` can be started.
fn check_gh(task: &TaskId) -> Result<()> {
    let res = Command::new("gh")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let why = match res {
        Ok(s) if s.success() => return Ok(()),
        Ok(s) => format!("gh --version failed ({s})"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => "gh is not on PATH".to_owned(),
        Err(e) => format!("cannot run gh: {e}"),
    };
    Err(Error::new(
        format!("{why}; done --pr needs the GitHub CLI; nothing pushed or deleted"),
        format!("install gh and run gh auth login, or bitgit done {task} --push"),
    ))
}

/// Decides what `--pr` does for `e`: the pull request is for the clone's
/// current branch; skip it when that branch has no commits ahead of
/// `base_sha` (or HEAD is detached), otherwise its push URL must be on
/// github.com or on a host gh is logged in to. `task_ref` is the task's
/// `--ref` name.
fn plan(
    e: &RepoEntry,
    paths: &Paths,
    project: &ProjectManifest,
    task: &TaskId,
    task_ref: Option<&str>,
    hosts: &GhHosts,
) -> Result<PrPlan> {
    let current = Git::new(&e.path)
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .read()
        .ok();
    let mut p = PrPlan {
        name: e.name.clone(),
        clone: e.path.clone(),
        branch: current.clone().unwrap_or_default(),
        repo: None,
        skip: None,
        // The ref the task was based on (manifests before base_ref: the
        // .bitgit.toml ref); default branch, sha: or tag: — gh's default.
        base: match e.base_ref.as_deref().map(GitRef::parse) {
            Some(Ok(GitRef::Branch(b))) => Some(b),
            Some(_) => None,
            None => match project.repo(&e.name).and_then(|s| s.git_ref.as_ref()) {
                Some(GitRef::Branch(b)) => Some(b.clone()),
                _ => None,
            },
        },
        title: None,
        continues: e.continues.is_some(),
    };
    const NOT_AHEAD: &str = "no commits ahead of base";
    let skip = match (&e.base_sha, &current) {
        (None, _) => Some(NOT_AHEAD.to_owned()), // never cloned
        (_, None) => Some("detached HEAD".to_owned()),
        // No pull request from a base branch onto itself (its unpushed
        // commits stop done anyway: --push never pushes it).
        (_, Some(b))
            if e.path.join(".git").is_dir() && protected(e, paths, project)?.contains(b) =>
        {
            Some(format!("current branch is the protected {b}"))
        }
        (Some(base), Some(branch)) => {
            let n = Git::new(&e.path)
                .args(["rev-list", "--count"])
                .arg(format!("{base}..refs/heads/{branch}"))
                .read()
                .map_err(|err| err.to_string())
                .and_then(|n| n.parse::<u64>().map_err(|err| format!("{n:?}: {err}")))
                .map_err(|err| {
                    Error::new(
                        format!(
                            "repo {}: cannot count the commits of {branch} ahead of base: {err}; nothing pushed or deleted",
                            e.name
                        ),
                        crate::error::DEFAULT_HINT,
                    )
                })?;
            (n == 0).then(|| NOT_AHEAD.to_owned())
        }
    };
    if skip.is_some() {
        p.skip = skip;
        return Ok(p);
    }
    let push_url = Git::new(&e.path)
        .args(["config", "--get", "remote.origin.pushurl"])
        .read()
        .unwrap_or_default();
    match github_repo(&push_url) {
        Some((host, repo)) if host == "github.com" => p.repo = Some(repo),
        Some((host, repo)) if hosts.logged_in(&host, &e.path) => {
            p.repo = Some(format!("{host}/{repo}"));
        }
        Some((host, _)) => {
            return Err(Error::new(
                format!(
                    "repo {}: push URL {:?} is on {host}, which gh is not logged in to; done --pr cannot open a pull request; nothing pushed or deleted",
                    e.name,
                    redact(&push_url)
                ),
                format!(
                    "gh auth login --hostname {host}, then bitgit done {task} --pr (or bitgit done {task} --push and open the pull request by hand)"
                ),
            ));
        }
        None => {
            return Err(Error::new(
                format!(
                    "repo {}: push URL {:?} is not a GitHub repository; done --pr cannot open a pull request; nothing pushed or deleted",
                    e.name,
                    redact(&push_url)
                ),
                format!("bitgit done {task} --push, then open the pull request by hand"),
            ));
        }
    }
    let prefixes = &project.pr.title_prefix;
    if !prefixes.is_empty() {
        // gh's base when no --base is given: the default branch.
        let base = match &p.base {
            Some(b) => b.clone(),
            None => default_branch(e, paths)?,
        };
        let prefix = task_ref
            .and_then(|r| prefixes.get(r))
            .or_else(|| prefixes.get(&base));
        if let Some(prefix) = prefix {
            p.title = fill_title(&e.path, &base, &p.branch).map(|t| match t.starts_with(prefix) {
                true => t,
                false => format!("{prefix}{t}"),
            });
        }
    }
    Ok(p)
}

/// The title `gh pr create --fill` would give (gh's `initDefaultTitleBody`):
/// the subject of the only commit of `git log --cherry origin/<base>...<head>`,
/// else `head` with `-` and `_` as spaces. `None` without such commits (gh
/// fails then too).
fn fill_title(clone: &Path, base: &str, head: &str) -> Option<String> {
    let log = Git::new(clone)
        .args(["log", "--format=>%s", "--cherry"])
        .arg(format!("origin/{base}...{head}"))
        .read()
        .ok()?;
    let subjects: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix('>')).collect();
    match subjects[..] {
        [] => None,
        [one] => Some(one.to_owned()),
        _ => Some(head.replace(['-', '_'], " ")),
    }
}

/// `(host, "owner/name")` of a URL that can be a GitHub repository (any
/// form [`RepoId`] accepts): one host name, two plain path segments.
fn github_repo(url: &str) -> Option<(String, String)> {
    let plain = |s: &str| {
        !s.is_empty()
            && !s.starts_with(['-', '.'])
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    };
    match RepoId::host_and_path(url).ok()? {
        (host, path)
            if host != "file"
                && host.contains('.')
                && plain(&host)
                && path.len() == 2
                && path.iter().all(|s| plain(s)) =>
        {
            Some((host, path.join("/")))
        }
        _ => None,
    }
}

/// Whether gh is logged in to each GitHub Enterprise host, asked once per
/// host per run.
#[derive(Default)]
struct GhHosts(std::sync::Mutex<std::collections::BTreeMap<String, bool>>);

impl GhHosts {
    fn logged_in(&self, host: &str, dir: &Path) -> bool {
        // Held while gh answers: two repos on one host ask once.
        let mut known = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *known
            .entry(host.to_owned())
            .or_insert_with(|| gh(dir, &["auth", "status", "--hostname", host]).is_ok())
    }
}

/// `gh pr create`; if that fails because a PR is already open for the
/// branch, the open PR's URL is the result. A continued branch is looked
/// up first: its PR may be into another base than this task's, and gh
/// refuses a second PR only for the same base.
fn open_pr(p: &PrPlan) -> PrOutput {
    let mut out = PrOutput {
        name: p.name.clone(),
        pr_url: None,
        pr_state: PrState::Skipped,
        pr_urls: Vec::new(),
        error: None,
        skip_reason: None,
        previous_pr_state: None,
    };
    let Some(repo) = &p.repo else {
        out.skip_reason = p.skip.clone();
        return out;
    };
    let list = [
        "pr", "list", "--repo", repo, "--head", &p.branch, "--state", "open", "--json", "url",
    ];
    if p.continues {
        let step = progress::step(
            "looking up open pull requests for",
            format!("{}: {}", p.name, p.branch),
        );
        let found = gh(&p.clone, &list).and_then(|s| {
            pr_urls(&s).ok_or_else(|| format!("gh pr list printed no JSON: {}", s.trim()))
        });
        step.done(found.is_ok());
        match found {
            Ok(urls) if !urls.is_empty() => {
                out.pr_url = urls.first().cloned();
                out.pr_urls = urls;
                out.pr_state = PrState::Existing;
                return out;
            }
            // None open: create it, saying so if the last one is merged or closed.
            Ok(_) => {
                let all = [
                    "pr",
                    "list",
                    "--repo",
                    repo,
                    "--head",
                    &p.branch,
                    "--state",
                    "all",
                    "--json",
                    "url,state",
                ];
                if let Some((state, url)) = gh(&p.clone, &all).ok().and_then(|s| last_pr(&s)) {
                    diag::warn(format!(
                        "{}: {}'s pull request {url} is {state}; opening a new one",
                        p.name, p.branch
                    ));
                    out.previous_pr_state = Some(state);
                }
            }
            Err(e) => {
                out.pr_state = PrState::Failed;
                out.error = Some(redact(&e));
                return out;
            }
        }
    }
    // Explicit --repo/--head: the clone's fetch URL is a local Store path,
    // so gh must not infer the repository from the remotes.
    let mut args = vec!["pr", "create", "--repo", repo, "--head", &p.branch];
    if let Some(base) = &p.base {
        args.extend(["--base", base.as_str()]);
    }
    // --title wins over --fill's; the body is still --fill's.
    if let Some(title) = &p.title {
        args.extend(["--title", title.as_str()]);
    }
    args.push("--fill");
    let step = progress::step(
        "opening a pull request for",
        format!("{}: {}", p.name, p.branch),
    );
    let created = gh(&p.clone, &args);
    match created {
        Ok(stdout) if last_line(&stdout).is_some() => {
            out.pr_url = last_line(&stdout);
            out.pr_state = PrState::Created;
        }
        res => {
            let urls = gh(&p.clone, &list).ok().and_then(|s| pr_urls(&s));
            match urls.filter(|u| !u.is_empty()) {
                Some(urls) => {
                    out.pr_url = urls.first().cloned();
                    out.pr_urls = urls;
                    out.pr_state = PrState::Existing;
                }
                None => {
                    out.pr_state = PrState::Failed;
                    out.error = Some(redact(&match res {
                        Ok(_) => "gh pr create printed no URL".to_owned(),
                        Err(e) => e,
                    }));
                }
            }
        }
    }
    step.done(out.pr_state != PrState::Failed);
    out
}

/// How long one `gh` call may take: each is one or two API round trips.
const GH_TIMEOUT: Duration = Duration::from_secs(120);

/// Runs `gh` in `dir`; stdout on success, stderr (or why it did not start
/// or finish) on failure.
fn gh(dir: &Path, args: &[&str]) -> std::result::Result<String, String> {
    let out = output_within(gh_command(dir, args), GH_TIMEOUT)
        .map_err(|e| format!("cannot run gh: {e}"))?
        .ok_or_else(|| {
            format!(
                "gh {} did not finish within {}s and was stopped; retry",
                args[..2].join(" "),
                GH_TIMEOUT.as_secs()
            )
        })?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(if stderr.is_empty() {
            format!("gh {} failed ({})", args[..2].join(" "), out.status)
        } else {
            stderr
        })
    }
}

/// `cmd`'s output, or `None` when it ran longer than `limit` and was killed.
fn output_within(mut cmd: Command, limit: Duration) -> io::Result<Option<process::Output>> {
    use std::io::Read;
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(process::Output {
                status,
                stdout: stdout.join().unwrap_or_default(),
                stderr: stderr.join().unwrap_or_default(),
            }));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn gh_command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("gh");
    // gh runs git itself: an inherited GIT_DIR would point it elsewhere.
    crate::gitx::clear_repo_env(&mut cmd);
    cmd.args(args)
        .current_dir(dir)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    cmd
}

/// `branch` as a shell word for a hint: as is when that is safe (every
/// usual name, so hints read as before), else single-quoted.
fn sh_branch(branch: &str) -> String {
    let plain = !branch.is_empty()
        && branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c));
    match plain {
        true => branch.to_owned(),
        false => common::shell_quote(branch),
    }
}

fn last_line(s: &str) -> Option<String> {
    s.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(str::to_owned)
}

/// Every `url` of `gh pr list --json url` output; `None` if it is not a
/// JSON array.
fn pr_urls(json: &str) -> Option<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    Some(
        v.as_array()?
            .iter()
            .filter_map(|pr| pr.get("url")?.as_str().map(str::to_owned))
            .collect(),
    )
}

/// `(state, url)` of the first (latest) pull request of `gh pr list --json
/// url,state` output, lowercased, when it is not open.
fn last_pr(json: &str) -> Option<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let pr = v.as_array()?.first()?;
    let state = pr.get("state")?.as_str()?.to_ascii_lowercase();
    let url = pr.get("url")?.as_str()?.to_owned();
    (state == "merged" || state == "closed").then_some((state, url))
}

fn one_or_none(urls: &[String]) -> bool {
    urls.len() < 2
}

/// Branches `done --push` never pushes in `e`'s clone: the repo's default
/// branch (the Store's HEAD, else the clone's `origin/HEAD`), the task's
/// base (`base_ref`, or `.bitgit.toml` `ref`) and every `refs` alias target.
fn protected(e: &RepoEntry, paths: &Paths, project: &ProjectManifest) -> Result<BTreeSet<String>> {
    let default = default_branch(e, paths)?;
    let base = e.base_ref.as_deref().and_then(|r| GitRef::parse(r).ok());
    Ok(protected_branches(default, base, project.repo(&e.name)))
}

/// The repo's default branch: the Store's HEAD, else the clone's `origin/HEAD`.
fn default_branch(e: &RepoEntry, paths: &Paths) -> Result<String> {
    super::run::default_branch(Store::new(paths, &e.id).path()).or_else(|err| {
        Git::new(&e.path)
            .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
            .read()
            .ok()
            .and_then(|r| r.strip_prefix("origin/").map(str::to_owned))
            .ok_or(err)
    })
}

/// The default branch, the base `base`, and `spec`'s `ref` and `refs`
/// alias targets: branches bitgit never pushes (`run -b` refuses them too).
pub(crate) fn protected_branches(
    default: String,
    base: Option<GitRef>,
    spec: Option<&RepoSpec>,
) -> BTreeSet<String> {
    let refs = base
        .into_iter()
        .chain(spec.and_then(|s| s.git_ref.clone()))
        .chain(spec.into_iter().flat_map(|s| s.refs.values().cloned()));
    let mut set = BTreeSet::from([default]);
    for r in refs {
        if let GitRef::Branch(b) = r {
            set.insert(b);
        }
    }
    set
}

/// [`judge`] for every repo, in parallel; `pushes[i]` (if any) are pushed
/// in repo `i` first.
fn judge_all(
    repos: &[RepoEntry],
    ctx: (&Paths, &ProjectManifest, &TaskId),
    pushes: &[Vec<String>],
) -> Vec<Verdict> {
    // The pool's threads are shared out: one repo may hash its work tree
    // with all of them, eight repos with one each.
    let jobs = (common::max_parallel() / repos.len().max(1)).max(1);
    let indexed: Vec<(usize, &RepoEntry)> = repos.iter().enumerate().collect();
    common::parallel(&indexed, |&(i, e)| {
        let push = pushes.get(i).map_or(&[][..], Vec::as_slice);
        judge(e, ctx, push, jobs)
    })
}

/// Checks one repo after pushing `push`. Any error makes it unsafe.
fn judge(
    e: &RepoEntry,
    (paths, project, task): (&Paths, &ProjectManifest, &TaskId),
    push: &[String],
    jobs: usize,
) -> Verdict {
    let mut v = Verdict {
        name: e.name.clone(),
        id: e.id.clone(),
        safe: true,
        detail: String::new(),
        push_fixes: false,
        to_push: Vec::new(),
        fix: None,
        pushed: Vec::new(),
    };
    // Only "not found" is "never created"; a clone that cannot be looked at
    // may hold work, so it is unsafe like any other check that fails.
    match taskclone::present(&e.path) {
        Ok(false) => return v, // never created (pending): nothing to lose
        Ok(true) => {}
        Err(err) => {
            v.safe = false;
            v.detail = format!("{}:\n  cannot verify: {}\n", e.path.display(), err.reason);
            v.fix = Some(err.hint);
            return v;
        }
    }
    let mut pushed = Vec::new();
    let res = evaluate(e, task, push, push_timeout(paths), &mut pushed, jobs);
    if !pushed.is_empty() {
        sync_store(e, paths, &pushed);
    }
    v.pushed = pushed;
    let res = res.and_then(|r| Ok((protected(e, paths, project)?, r)));
    let (protected, r) = match res {
        Ok(x) => x,
        Err(err) => {
            v.safe = false;
            v.detail = format!("{}:\n  cannot verify: {}\n", e.path.display(), err.reason);
            v.fix = Some(err.hint);
            return v;
        }
    };
    if r.safe {
        return v;
    }
    let continued = e.continues.as_ref().map(|_| e.branch.as_str());
    let (ok, refused) = r.push_plan(&protected, continued);
    v.safe = false;
    v.detail = r.loss_summary();
    v.push_fixes = r.push_would_fix() && refused.is_empty();
    v.to_push = ok;
    let clone = common::shell_quote(&e.path.display().to_string());
    for safety::Refused { branch, why, fix } in &refused {
        let b = sh_branch(branch);
        let (what, cmd, then) = match fix {
            Fix::Rename => (
                "move its commits",
                format!(
                    "git -C {clone} branch -m {b} {}",
                    sh_branch(&format!("{task}-{branch}").replace('/', "-"))
                ),
                format!("bitgit done {task} --push"),
            ),
            Fix::Pull => (
                "bring them in",
                format!("git -C {clone} pull --rebase origin {b}"),
                format!("bitgit done {task} --push"),
            ),
            Fix::PushByHand => (
                "if it is yours to push",
                format!("git -C {clone} push origin {b}"),
                format!("bitgit done {task}"),
            ),
            // A dry run asks origin's push URL (fetch is the Store) and shows why it fails.
            Fix::CheckRemote => (
                "check the remote",
                format!("git -C {clone} push --dry-run origin {b}"),
                format!("bitgit done {task} --push"),
            ),
        };
        let _ = writeln!(
            v.detail,
            "  --push will not push {branch}: {why}; {what}: {cmd}"
        );
        v.fix.get_or_insert(format!("{cmd}, then {then}"));
    }
    if let Some(sub) = r.submodules.first() {
        v.fix.get_or_insert(format!(
            "commit and push the work inside {} yourself (git -C {} status), then bitgit done {task} --push",
            sub.path.display(),
            common::shell_quote(&sub.path.display().to_string())
        ));
    }
    v
}

/// Pushes `push` (each to the same name on `origin`; those that made it
/// into `pushed`), then checks.
fn evaluate(
    e: &RepoEntry,
    task: &TaskId,
    push: &[String],
    limit: Duration,
    pushed: &mut Vec<String>,
    jobs: usize,
) -> Result<Report> {
    let clone = &e.path;
    for b in push {
        let step = progress::step("pushing", format!("{}: {b}", e.name));
        safety::push(clone, b, limit).hint(format!(
            "git -C {} push origin {}, then bitgit done {task} --push",
            common::shell_quote(&clone.display().to_string()),
            sh_branch(b)
        ))?;
        step.done(true);
        pushed.push(b.clone());
    }
    safety::check_with(clone, Hashing::parallel(jobs)).map_err(|err| match err {
        safety::SafetyError::NotOwnRepo(_) => Error::new(
            err.to_string(),
            format!(
                "inspect {}, move anything worth keeping out of it, then bitgit done {task} --discard",
                common::shell_quote(&clone.display().to_string())
            ),
        ),
        err => err.into(),
    })
}

/// `[freshness] refresh_timeout`: a push may take as long as a Store's fetch.
fn push_timeout(paths: &Paths) -> Duration {
    crate::config::Config::load(paths)
        .map(|c| c.refresh_timeout)
        .unwrap_or(crate::config::DEFAULT_REFRESH_TIMEOUT)
}

/// Lets the Store see `pushed` now, not after its TTL: a `run -b <that
/// branch>` right after continues it. Taken from the task clone (no
/// network); if that fails, a forced refresh from origin.
fn sync_store(e: &RepoEntry, paths: &Paths, pushed: &[String]) {
    let store = Store::new(paths, &e.id);
    if store.take_pushed(&e.path, pushed).is_ok() {
        return;
    }
    let step = progress::step("fetching origin for", &e.name);
    let opts = RefreshOpts {
        ttl: Duration::ZERO,
        force: true,
        lock_timeout: DEFAULT_LOCK_TIMEOUT,
        fetch_timeout: push_timeout(paths),
    };
    let res = store.refresh(&opts);
    step.done(res.is_ok());
    if let Err(err) = res {
        diag::warn(format!("pushed, but {}", err.reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gh_drops_inherited_repo_env() {
        let cmd = gh_command(Path::new("/c"), &["pr", "list"]);
        let envs: Vec<_> = cmd.get_envs().collect();
        for k in crate::gitx::REPO_ENV {
            assert!(envs.contains(&(std::ffi::OsStr::new(k), None)), "{k} kept");
        }
    }

    #[test]
    fn output_within_stops_what_runs_too_long() {
        let start = Instant::now();
        let mut sleep = Command::new("sleep");
        sleep.arg("30");
        assert!(
            output_within(sleep, Duration::from_millis(200))
                .unwrap()
                .is_none()
        );
        assert!(start.elapsed() < Duration::from_secs(10));
        let mut echo = Command::new("sh");
        echo.args(["-c", "echo out; echo err >&2"]);
        let out = output_within(echo, Duration::from_secs(30))
            .unwrap()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(
            (&out.stdout[..], &out.stderr[..]),
            (&b"out\n"[..], &b"err\n"[..])
        );
    }

    #[test]
    fn clones_deleted_in_place_stay_in_the_task_directory() {
        let dir = Path::new("/p/C/.agents/T");
        // Paths of a project that was copied from A, and odd names.
        let repos = [
            ("app", Path::new("/p/A/.agents/T/app")),
            ("api", Path::new("/p/A/.agents/T/api-renamed")),
            ("..", Path::new("/p/A/.agents/T/..")),
            ("a/b", Path::new("/")),
        ];
        assert_eq!(
            own_clones(dir, repos),
            [dir.join("app"), dir.join("api"), dir.join("api-renamed")]
        );
    }

    #[test]
    fn github_repo_takes_one_host_and_owner_name() {
        let repo = |url| github_repo(url).map(|(h, r)| format!("{h} {r}"));
        for url in [
            "https://github.com/acme/api.git",
            "https://x:tok@GitHub.com/acme/api",
            "git@github.com:acme/api.git",
            "ssh://git@github.com/acme/api.git/",
        ] {
            assert_eq!(repo(url).as_deref(), Some("github.com acme/api"), "{url}");
        }
        assert_eq!(
            repo("https://github.com/my-org/my-api.git").as_deref(),
            Some("github.com my-org/my-api")
        );
        // Other hosts: whether gh knows them is asked later.
        for url in [
            "https://ghe.example.com/acme/api.git",
            "git@ghe.example.com:acme/api.git",
            "ssh://git@GHE.example.com/acme/api",
        ] {
            assert_eq!(
                repo(url).as_deref(),
                Some("ghe.example.com acme/api"),
                "{url}"
            );
        }
        for url in [
            "",
            "/srv/git/api.git",
            "/acme/api",
            "file:///acme/api",
            "https://github.com/acme",
            "https://github.com/acme/api/extra",
            "https://ghe.example.com:8443/acme/api",
            "https://localhost/acme/api",
            "https://github.com/-acme/api",
            "https://github.com/acme/a%20b",
        ] {
            assert_eq!(repo(url), None, "{url}");
        }
    }

    #[test]
    fn branches_in_hints_are_quoted_only_when_needed() {
        assert_eq!(sh_branch("agent/T-1.x_y"), "agent/T-1.x_y");
        assert_eq!(sh_branch("x$(id)"), "'x$(id)'");
        assert_eq!(sh_branch("a b;c'd"), r"'a b;c'\''d'");
        assert_eq!(sh_branch(""), "''");
    }

    #[test]
    fn gh_output_parsing() {
        assert_eq!(
            last_line("Creating pull request\nhttps://github.com/a/b/pull/3\n\n").as_deref(),
            Some("https://github.com/a/b/pull/3")
        );
        assert_eq!(last_line(" \n"), None);
        assert_eq!(
            pr_urls(r#"[{"url":"https://github.com/a/b/pull/7"},{"url":"u2"}]"#),
            Some(vec![
                "https://github.com/a/b/pull/7".to_owned(),
                "u2".to_owned()
            ])
        );
        assert_eq!(pr_urls("[]"), Some(vec![]));
        assert_eq!(pr_urls("not json"), None);
        assert_eq!(pr_urls("{}"), None);
        assert_eq!(
            last_pr(r#"[{"url":"u5","state":"MERGED"},{"url":"u1","state":"CLOSED"}]"#),
            Some(("merged".to_owned(), "u5".to_owned()))
        );
        assert_eq!(last_pr(r#"[{"url":"u","state":"OPEN"}]"#), None);
        assert_eq!(last_pr("[]"), None);
    }
}
