//! `bitgit run`: assemble a task workspace. Idempotent: repos
//! already `ready` in the task manifest are reused, the rest are (re)built.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::Context;
use serde::Serialize;

use super::common;
use crate::config::{Config, GitRef, RepoSpec, check_ref_name, projects};
use crate::diag;
use crate::error::{Error, HintExt, Result};
use crate::fsprobe;
use crate::gitx::Git;
use crate::manifest::{self, RepoEntry, RepoState, Task, TaskId, TaskManifest};
use crate::metrics::{self, Kind, RunPath};
use crate::paths::Paths;
use crate::repoid::RepoId;
use crate::store::{self, DEFAULT_LOCK_TIMEOUT, Origin, RefreshOpts, Store};
use crate::taskclone::{self, CloneMode};
use crate::template::Template;

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    pub task: common::TaskArg,
    /// Only these repos (repeatable). Without it a new task gets every repo
    /// of .bitgit.toml and an existing task resumes the repos it has
    #[arg(long = "repo", value_name = "NAME")]
    pub repos: Vec<String>,
    /// Branch for every repo; where origin already has it, the clone
    /// continues it [default: <branch_prefix>/<task>]
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Base every repo on this branch instead of its .bitgit.toml ref;
    /// a repo's `refs` table can map the name to its own branch
    #[arg(long = "ref", value_name = "NAME")]
    pub git_ref: Option<String>,
    /// Ignore the freshness TTL and fetch now; fail if the fetch fails. Only for repos this run sets up: resuming a ready repo fetches nothing (use bitgit sync)
    #[arg(long)]
    pub fresh: bool,
    /// Print the result as JSON on stdout
    #[arg(long)]
    pub json: bool,
}

/// The `--json` output.
#[derive(Debug, Serialize)]
struct Output {
    task: String,
    cwd: PathBuf,
    resumed: bool,
    repos: Vec<RepoOutput>,
    /// Repos that could not be built, each with its own error (only on failure).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    failed: Vec<common::FailedRepo>,
}

#[derive(Debug, Serialize)]
struct RepoOutput {
    name: String,
    path: PathBuf,
    branch: String,
    /// The branch checked out now (`null` if detached).
    current_branch: Option<String>,
    base_sha: String,
    /// Sha of `origin/<branch>` the clone started from when it continues a
    /// branch origin already had.
    #[serde(skip_serializing_if = "Option::is_none")]
    continues: Option<String>,
}

/// Everything a per-repo worker needs, shared read-only across threads.
struct Ctx<'a> {
    paths: &'a Paths,
    config: &'a Config,
    task: &'a Task,
    root: &'a Path,
    /// Local clones to seed new Stores from; scanned only when one is created.
    seeds: OnceLock<BTreeMap<RepoId, PathBuf>>,
    upload_pack: &'a str,
    fresh: bool,
    cow: bool,
}

pub fn run(args: Args) -> Result<()> {
    // 1. Project, manifest, task id, names, same volume: all before touching disk.
    common::require_git()?;
    let (paths, config) = common::home()?;
    let (root, project) = common::project(None)?;
    let id =
        TaskId::parse(args.task.get()).hint("task ids are letters, digits, '-', '_' and '.'")?;
    if let Some(b) = &args.branch {
        check_branch(b)?;
    }
    if let Some(r) = &args.git_ref {
        check_ref_name(r).map_err(|why| {
            Error::new(
                format!("--ref {r:?}: {why}"),
                "pass a branch name, e.g. --ref testing",
            )
        })?;
    }
    fsprobe::check_same_volume(paths.home(), &root)?;

    paths.ensure_dirs()?;
    let task = Task::new(&paths, &root, id);
    let _lock = common::lock_task(&task)?;
    check_not_foreign(&task)?;
    projects::register(&paths, &root)?;

    // 2. An existing task keeps its branch and --ref, and without --repo
    //    resumes only the repos it already has.
    let existing = task.load()?.filter(|m| !m.repos.is_empty());
    let resumed = existing.is_some();
    let specs: Vec<RepoSpec> = match (&existing, args.repos.is_empty()) {
        (Some(m), true) => {
            // A repo renamed or removed in .bitgit.toml: its clone and work stay on disk.
            for e in m.repos.iter().filter(|e| project.repo(&e.name).is_none()) {
                diag::warn(format!(
                    "repo {} of task {} is no longer in .bitgit.toml; skipped, its clone stays at {}",
                    e.name,
                    task.id(),
                    e.path.display()
                ));
            }
            let specs: Vec<RepoSpec> = m
                .repos
                .iter()
                .filter_map(|e| project.repo(&e.name).cloned())
                .collect();
            if specs.is_empty() {
                return Err(Error::new(
                    format!(
                        "task {}: none of its repos is in .bitgit.toml any more",
                        task.id()
                    ),
                    format!(
                        "put the repo back in .bitgit.toml, or bitgit done {}",
                        task.id()
                    ),
                ));
            }
            specs
        }
        _ => select(&project.repos, &args.repos)?,
    };
    let mut m = existing.unwrap_or_else(|| TaskManifest::new(task.id().clone(), &root));
    let branch = match (&args.branch, m.repos.first()) {
        (Some(b), Some(e)) if *b != e.branch => {
            return Err(Error::new(
                format!("task {} already uses branch {}", task.id(), e.branch),
                format!("bitgit run {} without -b", task.id()),
            ));
        }
        (Some(b), _) => b.clone(),
        (None, Some(e)) => e.branch.clone(),
        (None, None) => project.branch_for(task.id()),
    };
    if resumed && args.git_ref.is_some() && args.git_ref != m.git_ref {
        return Err(Error::new(
            format!(
                "task {} is based on {}",
                task.id(),
                m.git_ref
                    .as_deref()
                    .map_or("the .bitgit.toml refs".to_owned(), |r| {
                        format!("--ref {r}")
                    })
            ),
            format!("bitgit run {} without --ref", task.id()),
        ));
    }
    if !resumed {
        m.git_ref = args.git_ref.clone();
    }
    let mut wanted = BTreeMap::new();
    for spec in &specs {
        let r = match &m.git_ref {
            Some(name) => Some(spec.ref_for(name).map_err(|why| {
                Error::new(
                    format!("repo {}: {why}", spec.name),
                    "fix its refs table in .bitgit.toml",
                )
            })?),
            None => spec.git_ref.clone(),
        };
        wanted.insert(spec.name.clone(), r);
        reconcile(&mut m, spec, &config, &task, &branch)?;
    }
    check_dirs_apart(&m)?;

    let ctx = Ctx {
        paths: &paths,
        config: &config,
        task: &task,
        root: &root,
        seeds: OnceLock::new(),
        upload_pack: &common::upload_pack_command()?,
        fresh: args.fresh,
        cow: fsprobe::cow_supported(&paths, &paths.templates_dir(), false)?,
    };

    // 3. Every Store fresh and every base resolved, in parallel, before
    //    anything of the task is written: an unknown ref creates nothing.
    let todo: Vec<&RepoSpec> = specs
        .iter()
        .filter(|s| {
            m.repo(&s.name)
                .is_some_and(|e| e.state == RepoState::Pending)
        })
        .collect();
    let bases = common::parallel(&todo, |spec| {
        let e = m.repo(&spec.name).expect("reconciled above");
        resolve_base(
            &ctx,
            spec,
            e,
            wanted[&spec.name].as_ref(),
            m.git_ref.as_deref(),
        )
    });
    let mut failures = Vec::new();
    for (spec, res) in todo.iter().zip(bases) {
        match res {
            Ok((base, continues)) => {
                let e = m.repo_mut(&spec.name).expect("reconciled above");
                e.base_sha = Some(base);
                e.continues = continues;
                e.base_ref = wanted[&spec.name].as_ref().map(|r| r.to_string());
            }
            Err(e) => failures.push((spec.name.clone(), e)),
        }
    }
    if !failures.is_empty() {
        // Nothing was built: a failed base stops the run before any clone.
        let out = Output {
            task: task.id().to_string(),
            cwd: task.dir(),
            resumed,
            repos: Vec::new(),
            failed: common::failed_repos(&failures),
        };
        return Err(run_failed(task.id(), specs.len(), failures).with_partial(out));
    }
    task.save(&m)?;
    if resumed {
        diag::info(format!("resuming task {}", task.id()));
    }

    // 4. Every clone in parallel, then one manifest write for all that are
    //    ready (a crash before it: reconcile finds clone + base_sha = ready).
    let results = common::parallel(&specs, |spec| {
        let entry = m.repo(&spec.name).cloned().expect("reconciled above");
        assemble(&ctx, spec, entry)
    });
    let built: Vec<&RepoEntry> = results
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .filter(|e| todo.iter().any(|t| t.name == e.name))
        .collect();
    if !built.is_empty() {
        task.update(|m| {
            for b in &built {
                if let Some(e) = m.repo_mut(&b.name) {
                    e.mode = b.mode;
                    e.state = b.state;
                }
            }
            Ok(())
        })?;
    }
    let mut repos = Vec::new();
    let mut failures = Vec::new();
    for (spec, res) in specs.iter().zip(results) {
        match res {
            Ok(e) => {
                if let (Some(sha), true) = (&e.continues, todo.iter().any(|t| t.name == e.name)) {
                    diag::info(format!(
                        "{}: continuing origin/{} ({})",
                        e.name,
                        e.branch,
                        &sha[..sha.len().min(12)]
                    ));
                }
                repos.push(RepoOutput {
                    current_branch: common::current_branch(&e.path),
                    name: e.name,
                    path: e.path,
                    branch: e.branch,
                    base_sha: e.base_sha.unwrap_or_default(),
                    continues: e.continues,
                })
            }
            Err(e) => failures.push((spec.name.clone(), e)),
        }
    }

    // 5. Result.
    let out = Output {
        task: task.id().to_string(),
        cwd: task.dir(),
        resumed,
        repos,
        failed: common::failed_repos(&failures),
    };
    if !failures.is_empty() {
        return Err(run_failed(task.id(), specs.len(), failures).with_partial(out));
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("{}", out.cwd.display());
        for r in &out.repos {
            // Where the clone's branch started: the pushed branch it continues, else base.
            let sha = r.continues.as_deref().unwrap_or(&r.base_sha);
            let label = match &r.current_branch {
                Some(b) => b.clone(),
                None => common::branch_label(&r.path, &r.branch),
            };
            println!(
                "  {}  {}  {}  {}",
                r.name,
                label,
                &sha[..sha.len().min(12)],
                r.path.display()
            );
        }
    }
    Ok(())
}

/// `-b`: a branch name git accepts (and no leading `-`).
fn check_branch(b: &str) -> Result<()> {
    let ok = check_ref_name(b).is_ok() && store::valid_ref(&format!("refs/heads/{b}"), false)?;
    if ok {
        Ok(())
    } else {
        Err(Error::new(
            format!("-b {b:?} is not a valid branch name"),
            "pick a name git accepts, e.g. -b feat/PROJ-70-fix",
        ))
    }
}

/// A task directory without a manifest is taken over only when it holds
/// nothing, or only the manifest's temp file (a first `run` killed while
/// saving it) and Finder's `.DS_Store`. Anything else is not bitgit's, such as the `.agents/skills/`
/// other agents keep: `done` would delete it with the task.
fn check_not_foreign(task: &Task) -> Result<()> {
    if taskclone::present(&task.manifest_path())? {
        return Ok(());
    }
    let dir = task.dir();
    let entries = match std::fs::read_dir(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        r => r.with_context(|| format!("cannot read {}", dir.display()))?,
    };
    let mut names = Vec::new();
    for e in entries {
        let e = e.with_context(|| format!("cannot read {}", dir.display()))?;
        let name = e.file_name().to_string_lossy().into_owned();
        let is_file = e.file_type().is_ok_and(|t| t.is_file());
        if !(is_file && (name.starts_with(manifest::TEMP_PREFIX) || name == manifest::FINDER_FILE))
        {
            names.push(name);
        }
    }
    if names.is_empty() {
        return Ok(());
    }
    names.sort();
    let mut shown = names.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    if names.len() > 5 {
        shown.push_str(&format!(" and {} more", names.len() - 5));
    }
    Err(Error::new(
        format!(
            "{} is not a bitgit task (it has no {}) and already holds: {shown}",
            dir.display(),
            manifest::FILE_NAME
        ),
        format!("pick another task name, e.g. bitgit run {}-2", task.id()),
    ))
}

/// Refuses to build a repo whose directory, or `<name>.tmp` staging
/// directory, is another repo's in the task: names equal but for case are
/// one directory on case-insensitive volumes (the default on macOS), and
/// building `x` first clears `x.tmp`, the clone of a repo named so.
// shortcut: compares lowercase only, not Unicode normalization (APFS also
// folds that); upgrade if non-ASCII repo names show up.
fn check_dirs_apart(m: &TaskManifest) -> Result<()> {
    for e in m.repos.iter().filter(|e| e.state == RepoState::Pending) {
        let mine = e.name.to_lowercase();
        for o in m.repos.iter().filter(|o| o.name != e.name) {
            let other = o.name.to_lowercase();
            let why = if other == mine {
                "names that differ only in case are one directory on macOS".to_owned()
            } else if other == format!("{mine}.tmp") {
                format!("{} is where {} is built", o.name, e.name)
            } else if mine == format!("{other}.tmp") {
                format!("{} is where {} is built", e.name, o.name)
            } else {
                continue;
            };
            return Err(Error::new(
                format!(
                    "repos {:?} and {:?} cannot both be in task {}: {why}",
                    e.name, o.name, m.task
                ),
                "rename one of them in .bitgit.toml",
            ));
        }
    }
    Ok(())
}

/// The repos named by `--repo` (each once, in first-mention order: two
/// threads must never build one clone), or all of them.
fn select(all: &[RepoSpec], names: &[String]) -> Result<Vec<RepoSpec>> {
    if names.is_empty() {
        return Ok(all.to_vec());
    }
    let mut seen = std::collections::BTreeSet::new();
    names
        .iter()
        .filter(|n| seen.insert(n.as_str()))
        .map(|n| {
            all.iter().find(|r| &r.name == n).cloned().ok_or_else(|| {
                let known: Vec<&str> = all.iter().map(|r| r.name.as_str()).collect();
                Error::new(
                    format!(
                        "no repo named {n:?} in .bitgit.toml (repos: {})",
                        known.join(", ")
                    ),
                    "bitgit run <task> without --repo",
                )
            })
        })
        .collect()
}

/// Brings the manifest entry of `spec` in line with the disk: a
/// `ready` entry whose clone is gone becomes `pending`; a `pending` one
/// takes the current `.bitgit.toml` values (so fixing the file and rerunning
/// works); a clone that exists but was never marked ready is adopted.
fn reconcile(
    m: &mut TaskManifest,
    spec: &RepoSpec,
    config: &Config,
    task: &Task,
    branch: &str,
) -> Result<()> {
    let id = spec
        .repo_id(config)
        .hint("fix the repo url in .bitgit.toml")?;
    if m.repo(&spec.name).is_none() {
        m.repos.push(RepoEntry {
            name: spec.name.clone(),
            id: id.clone(),
            url: spec.url.clone(),
            path: task.dir().join(&spec.name),
            base_sha: None,
            branch: branch.to_owned(),
            base_ref: None,
            continues: None,
            sparse: spec.sparse.clone(),
            mode: None,
            state: RepoState::Pending,
        });
    }
    let e = m.repo_mut(&spec.name).expect("just inserted");
    let is_clone = e.path.join(".git").is_dir();
    match e.state {
        RepoState::Ready if is_clone => {}
        RepoState::Ready => e.state = RepoState::Pending,
        RepoState::Pending if is_clone && e.base_sha.is_some() => e.state = RepoState::Ready,
        RepoState::Pending => {
            if e.path.symlink_metadata().is_ok() {
                return Err(Error::new(
                    format!("{} exists but is not a task clone", e.path.display()),
                    format!("move it away, then rerun bitgit run {}", task.id()),
                ));
            }
            e.id = id;
            e.url = spec.url.clone();
            e.branch = branch.to_owned();
            e.sparse = spec.sparse.clone();
            e.base_sha = None;
            e.continues = None;
            e.mode = None;
        }
    }
    Ok(())
}

/// Resolves one repo before any task file is written: the Store exists
/// and is fresh enough, the base commit, and (when origin already has the task's branch) the commit
/// to continue from. `task_ref` is the task's `--ref` name.
fn resolve_base(
    ctx: &Ctx,
    spec: &RepoSpec,
    entry: &RepoEntry,
    wanted: Option<&GitRef>,
    task_ref: Option<&str>,
) -> Result<(String, Option<String>)> {
    let store = Store::new(ctx.paths, &entry.id);
    let branches = ctx.config.fetch_patterns(&entry.id).unwrap_or(&[]);
    let origin = Origin {
        url: &entry.url,
        branches,
        seed: match store.exists() {
            true => None,
            false => ctx
                .seeds
                .get_or_init(|| common::seeds(ctx.root, ctx.config))
                .get(&entry.id)
                .map(PathBuf::as_path),
        },
        fetch_timeout: Some(ctx.config.fetch_timeout),
    };
    let created = store.ensure(&origin, DEFAULT_LOCK_TIMEOUT)?;
    if !created {
        store.refresh(&RefreshOpts {
            ttl: ctx.config.freshness_ttl,
            force: ctx.fresh,
            lock_timeout: DEFAULT_LOCK_TIMEOUT,
            fetch_timeout: ctx.config.refresh_timeout,
        })?;
    }
    let default = default_branch(store.path())?;
    let r = match wanted {
        Some(r) => r.to_string(),
        None => default.clone(),
    };
    let base = store.resolve(&r).map_err(|e| match (task_ref, wanted) {
        (Some(name), Some(GitRef::Branch(b))) => Error::new(
            format!(
                "no branch {b} for --ref {name}{}",
                similar_branches(store.path(), name)
            ),
            format!(
                "add refs = {{ {name} = \"<branch>\" }} to [[repo]] {} in .bitgit.toml",
                spec.name
            ),
        ),
        _ => e,
    })?;

    let b = &entry.branch;
    let task = ctx.task.id();
    if super::done::protected_branches(default, wanted.cloned(), Some(spec)).contains(b) {
        return Err(Error::new(
            format!("-b {b} is this repo's default or base branch; done --push never pushes it"),
            format!("pick another name: bitgit run {task} -b <new branch>"),
        ));
    }
    // Origin has the branch (a pushed PR branch): go on from it, never
    // start it over from the base and leave its commits behind.
    let continues = match (store.resolve(b).ok(), task_ref) {
        (None, _) => {
            // The Store only has the branches the fetch patterns name: origin may have this one.
            if !branches.is_empty() && !fetch_covers(branches, b) {
                diag::warn(format!(
                    "{}: branch {b} is outside the fetch patterns of {} in config.toml; if origin has it, it is not continued: a new {b} starts from {r}",
                    spec.name, entry.id
                ));
            }
            None
        }
        (Some(_), Some(name)) => {
            return Err(Error::new(
                format!("{b} already exists on origin; --ref {name} would start it over from {r}"),
                format!(
                    "bitgit run {task} -b {} without --ref adds to it; another -b name starts a new branch from --ref {name}",
                    quote_if_needed(b)
                ),
            ));
        }
        (Some(sha), None) => Some(sha),
    };
    Ok((base, continues))
}

/// `b` matches one of the Store's `fetch` patterns (names or one-`*` globs).
fn fetch_covers(patterns: &[String], b: &str) -> bool {
    patterns.iter().any(|p| match p.split_once('*') {
        Some((pre, post)) => {
            b.len() >= pre.len() + post.len() && b.starts_with(pre) && b.ends_with(post)
        }
        None => p == b,
    })
}

/// `b` as typed, shell-quoted only when it has characters a shell could take apart.
fn quote_if_needed(b: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._/-".contains(c);
    match b.chars().all(plain) {
        true => b.to_owned(),
        false => common::shell_quote(b),
    }
}

/// `" (it has a, b)"`: up to 5 Store branches whose name contains `name`,
/// those starting with it first (`testing-old` before `feat/x-testing`).
fn similar_branches(store: &Path, name: &str) -> String {
    let all = Git::new(store)
        .args(["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .read()
        .unwrap_or_default();
    let mut near: Vec<&str> = all.lines().filter(|b| b.contains(name)).collect();
    near.sort_by_key(|b| !b.starts_with(name));
    near.truncate(5);
    match near.is_empty() {
        true => String::new(),
        false => format!(" (it has {})", near.join(", ")),
    }
}

/// Builds the task clone of one repo whose base is resolved. Returns the
/// entry as it is to be recorded (`ready`); the caller writes it.
fn assemble(ctx: &Ctx, spec: &RepoSpec, entry: RepoEntry) -> Result<RepoEntry> {
    if entry.state == RepoState::Ready {
        return Ok(entry);
    }
    let started = Instant::now();
    let base = entry.base_sha.clone().expect("resolved before assembling");

    // Template + copy-on-write, or the clone --local fallback.
    let variant = spec.template_variant();
    let tpl = Template::new(ctx.paths, &entry.id, variant.as_deref());
    let cfg = common::clone_config(spec, ctx.upload_pack);
    if ctx.cow {
        tpl.ensure(&cfg, ctx.config.template_max_age)?;
    }
    let start = entry.continues.as_deref().unwrap_or(&base);
    let track = entry.continues.is_some();
    let mode = taskclone::create(
        &tpl,
        &cfg,
        &entry.path,
        &entry.branch,
        start,
        !ctx.cow,
        track,
    )?;

    // Ready.
    let path = match mode {
        CloneMode::Cow => RunPath::Cow,
        CloneMode::Hardlink => RunPath::Fallback,
    };
    let mut e = entry;
    e.mode = Some(match mode {
        CloneMode::Cow => manifest::CloneMode::Cow,
        CloneMode::Hardlink => manifest::CloneMode::Hardlink,
    });
    e.state = RepoState::Ready;
    let ms = metrics::millis(started.elapsed());
    metrics::record(ctx.paths, &e.id, Kind::Run { ms, path });
    Ok(e)
}

/// The Store's default branch (its `HEAD`, set from the remote's).
pub(crate) fn default_branch(store: &Path) -> Result<String> {
    let head = Git::new(store).args(["symbolic-ref", "HEAD"]).read()?;
    head.strip_prefix("refs/heads/")
        .map(str::to_owned)
        .ok_or_else(|| Error::new(format!("Store HEAD is {head}"), "bitgit sync"))
}

fn run_failed(task: &TaskId, total: usize, failures: Vec<(String, Error)>) -> Error {
    common::partial_failure(total, failures, "failed", &format!("bitgit run {task}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_covers_names_and_one_star_globs() {
        let p = ["main".to_owned(), "release/*".to_owned()];
        assert!(fetch_covers(&p, "main") && fetch_covers(&p, "release/1.2"));
        assert!(!fetch_covers(&p, "feat/x") && !fetch_covers(&p, "mainx"));
    }

    #[test]
    fn branch_is_quoted_only_when_a_shell_would_split_it() {
        assert_eq!(quote_if_needed("feat/PROJ-1_x.y"), "feat/PROJ-1_x.y");
        assert_eq!(quote_if_needed("feat/a&b"), "'feat/a&b'");
        assert_eq!(quote_if_needed("it's"), r"'it'\''s'");
    }
}
