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
use std::process::{Command, Stdio};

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
    #[arg(long)]
    pub push: bool,
    /// Push, then open a pull request for each repo's current branch with `gh pr create`
    #[arg(long, conflicts_with = "discard")]
    pub pr: bool,
    /// Delete even if work would be lost (lists what is lost first)
    #[arg(long)]
    pub discard: bool,
    /// With --pr: print the result (including pull requests) as JSON on stdout
    #[arg(long, requires = "pr")]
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
}

/// What `--pr` does for one repo, decided before anything is pushed.
struct PrPlan {
    name: String,
    clone: PathBuf,
    branch: String,
    /// `owner/name` on github.com; `None` = no commits ahead of base: skip.
    repo: Option<String>,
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
    repos: Vec<PrOutput>,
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
        m.repos
            .iter()
            .map(|e| plan(e, &paths, &project, task.id(), m.git_ref.as_deref()))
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
            .with_detail(detail));
        }
        print!("discarding:\n{detail}");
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
        print_result(&args, task.id(), &prs, None)?;
        return Err(Error::new(
            format!(
                "task {}: could not open a pull request for {}; branches are pushed, nothing deleted",
                task.id(),
                names.join(", ")
            ),
            format!("fix the cause, then rerun bitgit done {} --pr", task.id()),
        )
        .with_detail(detail));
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

fn print_result(
    args: &Args,
    task: &TaskId,
    prs: &[PrOutput],
    deleted: Option<(&Path, std::result::Result<PathBuf, String>)>,
) -> Result<()> {
    if args.json {
        let out = Output {
            task: task.to_string(),
            deleted: deleted.is_some(),
            archived: deleted.as_ref().and_then(|(_, a)| a.clone().ok()),
            archive_error: deleted.as_ref().and_then(|(_, a)| a.clone().err()),
            repos: prs
                .iter()
                .map(|p| PrOutput {
                    name: p.name.clone(),
                    pr_url: p.pr_url.clone(),
                    pr_state: p.pr_state,
                    pr_urls: p.pr_urls.clone(),
                    error: p.error.clone(),
                })
                .collect(),
        };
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
            let url = p.pr_url.as_deref().unwrap_or(match p.pr_state {
                PrState::Skipped => "(no commits ahead of base)",
                _ => "-",
            });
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
/// `base_sha` (or HEAD is detached), otherwise its push URL must be on GitHub.
/// `task_ref` is the task's `--ref` name.
fn plan(
    e: &RepoEntry,
    paths: &Paths,
    project: &ProjectManifest,
    task: &TaskId,
    task_ref: Option<&str>,
) -> Result<PrPlan> {
    let current = Git::new(&e.path)
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .read()
        .ok();
    // No pull request from a base branch onto itself (its unpushed commits
    // stop done anyway: --push never pushes it).
    let current = match current {
        Some(b) if e.path.join(".git").is_dir() && protected(e, paths, project)?.contains(&b) => {
            None
        }
        other => other,
    };
    let mut p = PrPlan {
        name: e.name.clone(),
        clone: e.path.clone(),
        branch: current.clone().unwrap_or_default(),
        repo: None,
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
    let ahead = match (&e.base_sha, &current) {
        (Some(base), Some(branch)) => Git::new(&e.path)
            .args(["rev-list", "--count"])
            .arg(format!("{base}..refs/heads/{branch}"))
            .read()
            .ok()
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0),
        _ => 0, // never cloned, or detached
    };
    if ahead == 0 {
        return Ok(p);
    }
    let push_url = Git::new(&e.path)
        .args(["config", "--get", "remote.origin.pushurl"])
        .read()
        .unwrap_or_default();
    match github_repo(&push_url) {
        Some(repo) => p.repo = Some(repo),
        None => {
            return Err(Error::new(
                format!(
                    "repo {}: push URL {:?} is not a github.com repository; done --pr cannot open a pull request; nothing pushed or deleted",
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
        .args([
            "-c",
            "log.ShowSignature=false",
            "log",
            "--format=>%s",
            "--cherry",
        ])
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

/// `owner/name` of a github.com URL (any form [`RepoId`] accepts).
// shortcut: github.com only; GitHub Enterprise hosts would need `--repo HOST/OWNER/NAME` and a way to tell them apart.
fn github_repo(url: &str) -> Option<String> {
    match RepoId::host_and_path(url).ok()? {
        (host, path) if host == "github.com" && path.len() == 2 => Some(path.join("/")),
        _ => None,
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
    };
    let Some(repo) = &p.repo else {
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
            Ok(_) => {} // none open: create it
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

/// Runs `gh` in `dir`; stdout on success, stderr (or why it did not start)
/// on failure.
fn gh(dir: &Path, args: &[&str]) -> std::result::Result<String, String> {
    let out = Command::new("gh")
        .args(args)
        .current_dir(dir)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run gh: {e}"))?;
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
    };
    // Only "not found" is "never created"; a clone that cannot be looked at
    // may hold work, so it is unsafe like any other check that fails.
    match taskclone::present(&e.path) {
        Ok(false) => return v, // never created (pending): nothing to lose
        Ok(true) => {}
        Err(err) => {
            v.safe = false;
            v.detail = format!("{}:\n  cannot verify: {}\n", e.path.display(), err.reason);
            return v;
        }
    }
    let mut pushed = Vec::new();
    let res = evaluate(e, push, &mut pushed, jobs);
    if !pushed.is_empty() {
        sync_store(e, paths, &pushed);
    }
    let res = res.and_then(|r| Ok((protected(e, paths, project)?, r)));
    let (protected, r) = match res {
        Ok(x) => x,
        Err(err) => {
            v.safe = false;
            v.detail = format!("{}:\n  cannot verify: {}\n", e.path.display(), err.reason);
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
    for safety::Refused {
        branch: b,
        why,
        fix,
    } in &refused
    {
        let (what, cmd, then) = match fix {
            Fix::Rename => (
                "move its commits",
                format!(
                    "git -C {clone} branch -m {b} {}",
                    format!("{task}-{b}").replace('/', "-")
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
        };
        let _ = writeln!(v.detail, "  --push will not push {b}: {why}; {what}: {cmd}");
        v.fix.get_or_insert(format!("{cmd}, then {then}"));
    }
    v
}

/// Pushes `push` (each to the same name on `origin`; those that made it
/// into `pushed`), then checks.
fn evaluate(
    e: &RepoEntry,
    push: &[String],
    pushed: &mut Vec<String>,
    jobs: usize,
) -> Result<Report> {
    let clone = &e.path;
    for b in push {
        let step = progress::step("pushing", format!("{}: {b}", e.name));
        safety::push(clone, b).hint(format!(
            "git -C {} push origin {b}",
            common::shell_quote(&clone.display().to_string())
        ))?;
        step.done(true);
        pushed.push(b.clone());
    }
    Ok(safety::check_with(clone, Hashing::parallel(jobs))?)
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
    let fetch_timeout = crate::config::Config::load(paths)
        .map(|c| c.refresh_timeout)
        .unwrap_or(crate::config::DEFAULT_REFRESH_TIMEOUT);
    let opts = RefreshOpts {
        ttl: std::time::Duration::ZERO,
        force: true,
        lock_timeout: DEFAULT_LOCK_TIMEOUT,
        fetch_timeout,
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
    fn github_repo_accepts_github_urls_only() {
        for url in [
            "https://github.com/acme/api.git",
            "https://x:tok@GitHub.com/acme/api",
            "git@github.com:acme/api.git",
            "ssh://git@github.com/acme/api.git/",
        ] {
            assert_eq!(github_repo(url).as_deref(), Some("acme/api"), "{url}");
        }
        assert_eq!(
            github_repo("https://github.com/my-org/my-api.git").as_deref(),
            Some("my-org/my-api")
        );
        for url in [
            "",
            "/srv/git/api.git",
            "https://gitlab.com/acme/api.git",
            "https://github.com/acme",
            "https://github.com/acme/api/extra",
            "https://notgithub.com/acme/api",
        ] {
            assert_eq!(github_repo(url), None, "{url}");
        }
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
    }
}
