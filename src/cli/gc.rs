//! `bitgit gc`: per Store an incremental repack and
//! commit-graph update under the exclusive store lock, then a rebuild of its
//! templates; afterwards removal of leftovers and of registered projects
//! that no longer exist.
//!
//! Never runs `git gc` and never rewrites the `.keep` base pack: a full
//! repack would double the disk, because task clones keep their hard links
//! to the old packs. It only reports when the incremental packs exceed 30%
//! of the base pack, and leaves the full repack to a human.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use super::common;
use crate::config::{Config, RepoSpec, projects};
use crate::error::{Error, Result};
use crate::gitx::Git;
use crate::lock::{Lock, Mode};
use crate::manifest::{self, Task, TaskId, TaskManifest};
use crate::paths::Paths;
use crate::repoid::RepoId;
use crate::store::{DEFAULT_LOCK_TIMEOUT, Store};
use crate::taskclone;
use crate::template::Template;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Print the result as JSON on stdout
    #[arg(long)]
    pub json: bool,
}

/// How long a template rebuild waits for running copies (`run` holds the
/// template lock shared while copying, normally well under a second).
const REBUILD_WAIT: Duration = Duration::from_secs(60);

/// Above this incremental / base pack size ratio gc suggests a full repack.
const FULL_REPACK_RATIO: f64 = 0.30;

/// Temp files of atomic writes and copy-on-write probes exist for
/// milliseconds; one an hour old was left by a crash.
const TEMP_MIN_AGE: Duration = Duration::from_secs(3600);

#[derive(Debug, Serialize)]
struct Report {
    repos: Vec<RepoReport>,
    removed: Vec<PathBuf>,
    skipped: Vec<Skip>,
    pruned_projects: Vec<PathBuf>,
    failures: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RepoReport {
    id: RepoId,
    store: PathBuf,
    packs_before: Option<Packs>,
    packs_after: Option<Packs>,
    /// Bytes of the `.keep` base pack(s) after the repack.
    base_bytes: Option<u64>,
    /// Bytes of all other packs after the repack.
    incremental_bytes: Option<u64>,
    /// `incremental_bytes / base_bytes`; `None` without a base pack.
    incremental_ratio: Option<f64>,
    full_repack_suggested: bool,
    templates_rebuilt: Vec<PathBuf>,
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct Packs {
    count: usize,
    bytes: u64,
}

#[derive(Debug, Serialize)]
struct Skip {
    path: PathBuf,
    reason: String,
}

pub fn run(args: Args) -> Result<()> {
    let (paths, config) = common::home()?;
    let mut report = Report {
        repos: Vec::new(),
        removed: Vec::new(),
        skipped: Vec::new(),
        pruned_projects: Vec::new(),
        failures: Vec::new(),
    };
    if paths.home().is_dir() {
        collect(&paths, &config, &mut report)?;
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human(&report);
    }
    if report.failures.is_empty() {
        return Ok(());
    }
    Err(Error::new(
        format!("gc failed for {} item(s)", report.failures.len()),
        "bitgit doctor",
    )
    .with_detail(report.failures.join("\n")))
}

fn collect(paths: &Paths, config: &Config, report: &mut Report) -> Result<()> {
    report.pruned_projects = projects::prune(paths)?;
    let projects = projects::list(paths)?;
    let specs = specs(&projects, config, &mut report.skipped);
    let upload_pack = common::upload_pack_command()?;

    // Stores in parallel; results merged in id order, as before.
    let done = common::parallel(&store_ids(paths), |id| {
        let id = id.clone();
        let store = Store::new(paths, &id);
        let mut skipped = Vec::new();
        let mut r = RepoReport {
            id: id.clone(),
            store: store.path().to_owned(),
            packs_before: None,
            packs_after: None,
            base_bytes: None,
            incremental_bytes: None,
            incremental_ratio: None,
            full_repack_suggested: false,
            templates_rebuilt: Vec::new(),
            error: None,
        };
        let res = gc_store(paths, &store, &specs, &upload_pack, &mut r, &mut skipped);
        (r, skipped, res.err())
    });
    for (mut r, skipped, err) in done {
        report.skipped.extend(skipped);
        if let Some(e) = err {
            report.failures.push(format!("{}: {}", r.id, e.reason));
            r.error = Some(e.reason);
        }
        report.repos.push(r);
    }

    for res in residue(paths, &projects) {
        match clean(&res) {
            Ok(None) => report.removed.push(res.path),
            Ok(Some(reason)) => report.skipped.push(Skip {
                path: res.path,
                reason,
            }),
            Err(e) => report
                .failures
                .push(format!("{}: {}", res.path.display(), e.reason)),
        }
    }
    Ok(())
}

/// The repo spec behind every template variant used by a registered
/// project: a rebuild needs its push URL, sparse cone and `setup`.
fn specs(
    projects: &[PathBuf],
    config: &Config,
    skipped: &mut Vec<Skip>,
) -> BTreeMap<(RepoId, Option<String>), RepoSpec> {
    let mut out = BTreeMap::new();
    for root in projects {
        match crate::config::ProjectManifest::load(root) {
            Ok(m) => {
                for spec in m.repos {
                    if let Ok(id) = spec.repo_id(config) {
                        out.entry((id, spec.template_variant())).or_insert(spec);
                    }
                }
            }
            Err(e) => skipped.push(Skip {
                path: root.join(crate::config::project::FILE_NAME),
                reason: format!("cannot read: {e}"),
            }),
        }
    }
    out
}

/// Ids of the complete Stores (`stores/<id>.git`), sorted.
fn store_ids(paths: &Paths) -> Vec<RepoId> {
    let mut ids: Vec<RepoId> = entries(&paths.stores_dir())
        .into_iter()
        .filter(|e| e.is_dir)
        .filter_map(|e| RepoId::parse(e.name.strip_suffix(".git")?).ok())
        .collect();
    ids.sort();
    ids
}

fn gc_store(
    paths: &Paths,
    store: &Store,
    specs: &BTreeMap<(RepoId, Option<String>), RepoSpec>,
    upload_pack: &str,
    r: &mut RepoReport,
    skipped: &mut Vec<Skip>,
) -> Result<()> {
    {
        let _lock = Lock::acquire(store.lock_path(), Mode::Exclusive, DEFAULT_LOCK_TIMEOUT)?;
        r.packs_before = Some(packs(store.path())?.0);
        Git::new(store.path())
            .args(["repack", "-q", "--geometric=2", "-d"])
            .run()?;
        Git::new(store.path())
            .args(["commit-graph", "write", "--reachable", "--no-progress"])
            .run()?;
        let (after, base) = packs(store.path())?;
        let incremental = after.bytes - base;
        r.packs_after = Some(after);
        r.base_bytes = Some(base);
        r.incremental_bytes = Some(incremental);
        r.incremental_ratio = (base > 0).then(|| incremental as f64 / base as f64);
        r.full_repack_suggested = r.incremental_ratio.is_some_and(|x| x > FULL_REPACK_RATIO);
    }

    let id = store.id();
    for e in entries(&paths.templates_dir()) {
        let variant = match e.name.strip_prefix(id.as_str()) {
            Some("") => None,
            Some(v) => match v.strip_prefix('@') {
                Some(v) if is_variant(v) => Some(v.to_owned()),
                _ => continue,
            },
            None => continue,
        };
        let tpl = Template::new(paths, id, variant.as_deref());
        if !tpl.exists() {
            continue;
        }
        let Some(spec) = specs.get(&(id.clone(), variant)) else {
            skipped.push(Skip {
                path: tpl.dir,
                reason: "template not rebuilt: no registered project uses it".into(),
            });
            continue;
        };
        if tpl.rebuild(&common::clone_config(spec, upload_pack), REBUILD_WAIT)? {
            r.templates_rebuilt.push(tpl.dir);
        } else {
            skipped.push(Skip {
                path: tpl.dir,
                reason: format!(
                    "template not rebuilt: still in use after {}s",
                    REBUILD_WAIT.as_secs()
                ),
            });
        }
    }
    Ok(())
}

/// All packs of a repository, and the bytes of those kept by a `.keep`.
fn packs(repo: &Path) -> Result<(Packs, u64)> {
    let mut all = Packs { count: 0, bytes: 0 };
    let mut kept = 0;
    for e in entries(&repo.join("objects").join("pack")) {
        if e.is_dir || !e.name.ends_with(".pack") {
            continue;
        }
        let len = std::fs::metadata(&e.path)?.len();
        all.count += 1;
        all.bytes += len;
        if e.path.with_extension("keep").exists() {
            kept += len;
        }
    }
    Ok((all, kept))
}

fn is_variant(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// A leftover of an interrupted bitgit command.
pub(super) struct Residue {
    pub path: PathBuf,
    pub guard: Guard,
}

/// What proves nobody is using a leftover.
pub(super) enum Guard {
    /// `.trash-*`: its owner renamed it away to delete it and nothing opens
    /// it again. While the detached deleter (`done`, template rebuild) runs it
    /// holds this lock (`locks/trash-<suffix>.lock`, see
    /// `taskclone::remove`); free lock = deleter finished or killed.
    Trash(PathBuf),
    /// A `.trash-*` without a lock name (bare `.trash-`): can go at any time.
    None,
    /// A staging `.tmp` (or a task's manifest temp file). Its builder holds
    /// this lock exclusively from before creating it until after renaming
    /// it into place: `run` the task lock, template creation the template
    /// lock, Store creation the store lock. Free lock = nobody building.
    Lock(PathBuf),
    /// Temp file of an atomic write or a copy-on-write probe in
    /// `BITGIT_HOME`, which take no lock; one older than [`TEMP_MIN_AGE`] is
    /// a crash leftover.
    MinAge,
}

/// Every leftover bitgit knows about: `.trash-*`, staging `.tmp`
/// directories and temp files in `BITGIT_HOME`, and `.trash-*` / `<repo>.tmp`
/// in the task directories of the given projects. Lists only; see [`clean`].
pub(super) fn residue(paths: &Paths, projects: &[PathBuf]) -> Vec<Residue> {
    let mut out = Vec::new();
    let mut push = |path, guard| out.push(Residue { path, guard });
    for home_dir in [
        paths.home().to_owned(),
        paths.stores_dir(),
        paths.templates_dir(),
    ] {
        let in_root = home_dir == paths.home();
        for e in entries(&home_dir) {
            if is_temp(&e.name) {
                push(e.path, Guard::MinAge);
            } else if in_root || !e.is_dir {
                continue;
            } else if e.name.starts_with(".trash-") {
                let guard = trash_guard(paths, &e.path);
                push(e.path, guard);
            } else if let Some(lock) = staging_lock(paths, &home_dir, &e.name) {
                push(e.path, Guard::Lock(lock));
            }
        }
    }
    for root in projects {
        for e in entries(&root.join(manifest::AGENTS_DIR)) {
            if !e.is_dir {
                continue;
            }
            if e.name.starts_with(".trash-") {
                let guard = trash_guard(paths, &e.path);
                push(e.path, guard);
                continue;
            }
            let Ok(id) = TaskId::parse(&e.name) else {
                continue;
            };
            let task = Task::new(paths, root, id);
            // A repo may itself be named `x.tmp`; never take it for staging.
            let repos: Vec<String> = TaskManifest::load(&task.manifest_path())
                .map(|m| m.repos.into_iter().map(|r| r.name).collect())
                .unwrap_or_default();
            for f in entries(&e.path) {
                let staging = f.is_dir
                    && (f.name.starts_with(".trash-")
                        || (f.name.ends_with(".tmp") && !repos.contains(&f.name)));
                if staging || (!f.is_dir && f.name.starts_with(".bitgit-tmp-")) {
                    push(f.path, Guard::Lock(task.lock_path()));
                }
            }
        }
    }
    out
}

fn trash_guard(paths: &Paths, trash: &Path) -> Guard {
    taskclone::trash_lock(&paths.locks_dir(), trash).map_or(Guard::None, Guard::Trash)
}

/// Whether the background deleter of a `.trash-*` is still running. Read
/// only when the lock file exists: a missing one was never held.
pub(super) fn trash_in_use(lock: &Path) -> bool {
    lock.exists() && matches!(Lock::try_acquire(lock, Mode::Exclusive), Ok(None))
}

/// The lock held while `stores/<id>.git.tmp` or `templates/<name>.tmp` is built.
fn staging_lock(paths: &Paths, dir: &Path, name: &str) -> Option<PathBuf> {
    if dir == paths.stores_dir() {
        let id = RepoId::parse(name.strip_suffix(".git.tmp")?).ok()?;
        return Some(paths.store_lock(&id));
    }
    let name = name.strip_suffix(".tmp")?;
    let (id, variant) = match name.split_once('@') {
        Some((id, v)) if is_variant(v) => (id, Some(v)),
        Some(_) => return None,
        None => (name, None),
    };
    Some(paths.template_lock(&RepoId::parse(id).ok()?, variant))
}

/// Temp names bitgit's atomic writes (`manifest::write_atomic`,
/// `tempfile`'s default `.tmp*`) and copy-on-write probes use.
fn is_temp(name: &str) -> bool {
    [".bitgit-tmp-", ".bitgit-cowprobe-", ".tmp"]
        .iter()
        .any(|p| name.starts_with(p))
}

/// Deletes a leftover if its guard allows; `Ok(Some(reason))` if kept.
fn clean(r: &Residue) -> Result<Option<String>> {
    let _held = match &r.guard {
        Guard::None => None,
        Guard::Trash(lock) => match Lock::try_acquire(lock, Mode::Exclusive)? {
            Some(held) => Some(held),
            None => {
                return Ok(Some("being deleted in the background".into()));
            }
        },
        Guard::Lock(lock) => match Lock::try_acquire(lock, Mode::Exclusive)? {
            Some(held) => Some(held),
            None => {
                return Ok(Some(format!(
                    "in use: {} is held (a run or build is in progress)",
                    lock.display()
                )));
            }
        },
        Guard::MinAge => {
            let age = r
                .path
                .symlink_metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok());
            if age.is_none_or(|a| a < TEMP_MIN_AGE) {
                return Ok(Some("temp file younger than 1 hour".into()));
            }
            None
        }
    };
    match r.path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // gone meanwhile
        Ok(m) if m.is_dir() => taskclone::remove_tree(&r.path)?,
        _ => std::fs::remove_file(&r.path)?,
    }
    if let Guard::Trash(lock) = &r.guard {
        let _ = std::fs::remove_file(lock); // still held: nobody else is in it
    }
    Ok(None)
}

pub(super) struct Entry {
    pub name: String,
    pub path: PathBuf,
    /// A real directory (symlinks are not followed).
    pub is_dir: bool,
}

/// Entries of `dir`, sorted by name; a missing or unreadable `dir` is empty.
pub(super) fn entries(dir: &Path) -> Vec<Entry> {
    let mut v: Vec<Entry> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| Entry {
            name: e.file_name().to_string_lossy().into_owned(),
            is_dir: e.file_type().is_ok_and(|t| t.is_dir()),
            path: e.path(),
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

fn print_human(r: &Report) {
    for repo in &r.repos {
        if let Some(e) = &repo.error {
            println!("{}: failed: {e}", repo.id);
            continue;
        }
        let (Some(b), Some(a)) = (repo.packs_before, repo.packs_after) else {
            continue;
        };
        println!(
            "{}: packs {} -> {} ({} -> {} bytes), {} template(s) rebuilt",
            repo.id,
            b.count,
            a.count,
            b.bytes,
            a.bytes,
            repo.templates_rebuilt.len()
        );
        if let (true, Some(ratio)) = (repo.full_repack_suggested, repo.incremental_ratio) {
            println!(
                "  incremental packs are {:.0}% of the base pack: consider a full repack of the Store while no task is active, then bitgit gc to rebuild templates",
                ratio * 100.0
            );
        }
    }
    for p in &r.removed {
        println!("removed {}", p.display());
    }
    for s in &r.skipped {
        println!("skipped {}: {}", s.path.display(), s.reason);
    }
    for p in &r.pruned_projects {
        println!("unregistered missing project {}", p.display());
    }
    if r.repos.is_empty() && r.removed.is_empty() && r.skipped.is_empty() {
        println!("nothing to do");
    }
}
