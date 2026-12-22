//! `bitgit status`: tasks of every registered project, Stores and templates,
//! and with `--metrics` the disk / event summary. URLs are shown with
//! credentials redacted.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Local};
use serde::Serialize;

use super::common;
use crate::config::projects;
use crate::diag::redact;
use crate::error::{Error, HintExt, Result};
use crate::gitx::Git;
use crate::manifest::{self, RepoState, TaskManifest};
use crate::metrics::{self, Kind, RunPath};
use crate::paths::Paths;
use crate::repoid::RepoId;
use crate::store::Store;
use crate::template::Template;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Only show this task
    #[arg(value_name = "TASK")]
    pub id: Option<String>,
    /// Same as TASK
    #[arg(long = "task", value_name = "TASK", conflicts_with = "id")]
    pub task: Option<String>,
    /// Print the result as JSON on stdout
    #[arg(long)]
    pub json: bool,
    /// Include disk and fetch metrics
    #[arg(long)]
    pub metrics: bool,
}

#[derive(Debug, Serialize)]
struct Status {
    projects: Vec<ProjectStatus>,
    stores: Vec<StoreStatus>,
    templates: Vec<TemplateStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metrics: Option<Metrics>,
}

#[derive(Debug, Serialize)]
struct ProjectStatus {
    root: PathBuf,
    tasks: Vec<TaskStatus>,
    /// Tasks whose manifest cannot be read: their clones are still on disk.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unreadable: Vec<Unreadable>,
}

#[derive(Debug, Serialize)]
struct Unreadable {
    task: String,
    manifest: PathBuf,
    error: String,
}

#[derive(Debug, Serialize)]
struct TaskStatus {
    task: String,
    cwd: PathBuf,
    state: manifest::TaskState,
    created_at: String,
    repos: Vec<RepoStatus>,
}

#[derive(Debug, Serialize)]
struct RepoStatus {
    name: String,
    id: RepoId,
    url: String,
    path: PathBuf,
    branch: String,
    /// The branch checked out now (`null` if detached or missing).
    current_branch: Option<String>,
    base_sha: Option<String>,
    /// Text output only: the sha the branch started from when it continues one.
    #[serde(skip)]
    continues: Option<String>,
    mode: Option<manifest::CloneMode>,
    state: RepoState,
    /// The clone directory exists.
    exists: bool,
}

#[derive(Debug, Serialize)]
struct StoreStatus {
    id: RepoId,
    path: PathBuf,
    url: String,
    /// Start of the last successful fetch (RFC 3339), if any.
    fetched_at: Option<String>,
}

#[derive(Debug, Serialize)]
struct TemplateStatus {
    name: String,
    path: PathBuf,
    age_secs: Option<u64>,
}

pub fn run(args: Args) -> Result<()> {
    let (paths, _) = common::home()?;
    let only = args.id.as_deref().or(args.task.as_deref());
    let metrics = match args.metrics {
        true => Some(metrics(&paths)?),
        false => None,
    };
    let mut roots = projects::list(&paths)?;
    // The project here, also when not registered (moved or copied: `run`
    // registers it again).
    let here = std::env::current_dir().ok();
    if let Some(root) = here.and_then(|d| crate::config::find_project_root(&d).ok().flatten())
        && !roots.contains(&root)
    {
        roots.push(root);
    }
    let status = Status {
        metrics,
        projects: roots
            .into_iter()
            .map(|root| {
                let (tasks, unreadable) = tasks(&root, only);
                ProjectStatus {
                    tasks,
                    unreadable,
                    root,
                }
            })
            .filter(|p| only.is_none() || !p.tasks.is_empty() || !p.unreadable.is_empty())
            .collect(),
        stores: stores(&paths),
        templates: templates(&paths),
    };
    let status = match only {
        Some(t) => {
            let found = status.projects.iter().flat_map(|p| &p.tasks).next();
            let bad = status.projects.iter().flat_map(|p| &p.unreadable).next();
            match (found, bad) {
                (Some(_), _) => only_task(status),
                (None, Some(u)) => {
                    return Err(Error::new(
                        format!("task {t}: manifest is unreadable"),
                        "bitgit doctor",
                    )
                    .with_detail(&u.error));
                }
                (None, None) => {
                    return Err(Error::new(
                        format!("no task {t}"),
                        "bitgit status (lists every task)",
                    ));
                }
            }
        }
        None => status,
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        print_human(&status);
        if let Some(m) = &status.metrics {
            print_metrics(m);
        }
    }
    Ok(())
}

/// `status <task>`: only the Stores and templates of that task's repos.
fn only_task(mut s: Status) -> Status {
    let ids: HashSet<String> = s
        .projects
        .iter()
        .flat_map(|p| &p.tasks)
        .flat_map(|t| &t.repos)
        .map(|r| r.id.to_string())
        .collect();
    s.stores.retain(|st| ids.contains(&st.id.to_string()));
    s.templates.retain(|t| {
        ids.iter().any(|id| {
            t.name
                .strip_prefix(id.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('@'))
        })
    });
    s
}

/// The tasks of a project, and those whose manifest exists but cannot be
/// read. A directory without a manifest is left to `doctor` (`run` may be
/// creating it).
fn tasks(root: &Path, only: Option<&str>) -> (Vec<TaskStatus>, Vec<Unreadable>) {
    let Ok(entries) = std::fs::read_dir(root.join(manifest::AGENTS_DIR)) else {
        return (Vec::new(), Vec::new());
    };
    let mut bad = Vec::new();
    let mut out: Vec<TaskStatus> = entries
        .flatten()
        .filter(|e| only.is_none_or(|t| e.file_name() == t))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| manifest::TaskId::parse(&e.file_name().to_string_lossy()).is_ok())
        .filter_map(|e| {
            let path = e.path().join(manifest::FILE_NAME);
            match TaskManifest::load(&path) {
                Ok(m) => Some(m),
                Err(manifest::ManifestError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    None
                }
                Err(err) => {
                    bad.push(Unreadable {
                        task: e.file_name().to_string_lossy().into_owned(),
                        manifest: path,
                        error: err.to_string(),
                    });
                    None
                }
            }
        })
        .map(|m| TaskStatus {
            cwd: root.join(manifest::AGENTS_DIR).join(m.task.as_str()),
            task: m.task.to_string(),
            state: m.state,
            created_at: m.created_at.to_rfc3339(),
            repos: m
                .repos
                .into_iter()
                .map(|r| RepoStatus {
                    exists: r.path.join(".git").is_dir(),
                    current_branch: common::current_branch(&r.path),
                    url: redact(&r.url),
                    name: r.name,
                    id: r.id,
                    path: r.path,
                    branch: r.branch,
                    base_sha: r.base_sha,
                    continues: r.continues,
                    mode: r.mode,
                    state: r.state,
                })
                .collect(),
        })
        .collect();
    out.sort_by(|a, b| a.task.cmp(&b.task));
    bad.sort_by(|a, b| a.task.cmp(&b.task));
    (out, bad)
}

/// Directory entries of `dir` that are not staging / trash leftovers.
fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.ends_with(".tmp") && !n.starts_with('.'))
        .collect();
    v.sort();
    v
}

fn stores(paths: &Paths) -> Vec<StoreStatus> {
    names(&paths.stores_dir())
        .iter()
        .filter_map(|n| RepoId::parse(n.strip_suffix(".git")?).ok())
        .map(|id| {
            let store = Store::new(paths, &id);
            StoreStatus {
                url: Git::new(store.path())
                    .args(["config", "remote.origin.url"])
                    .read()
                    .map(|u| redact(&u))
                    .unwrap_or_default(),
                fetched_at: store.fetched_at().map(rfc3339),
                path: store.path().to_owned(),
                id,
            }
        })
        .collect()
}

fn templates(paths: &Paths) -> Vec<TemplateStatus> {
    names(&paths.templates_dir())
        .into_iter()
        .map(|name| {
            let dir = paths.templates_dir().join(&name);
            let tpl = Template {
                dir: dir.clone(),
                lock: PathBuf::new(),
                store: PathBuf::new(),
                store_lock: PathBuf::new(),
            };
            TemplateStatus {
                age_secs: tpl.age().map(|a| a.as_secs()),
                path: dir,
                name,
            }
        })
        .collect()
}

fn rfc3339(t: SystemTime) -> String {
    DateTime::<Local>::from(t).to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

fn print_human(s: &Status) {
    let empty = |p: &ProjectStatus| p.tasks.is_empty() && p.unreadable.is_empty();
    if s.projects.iter().all(empty) {
        println!("no tasks");
    }
    for p in s.projects.iter().filter(|p| !empty(p)) {
        println!("{}", p.root.display());
        for u in &p.unreadable {
            println!("  {}  unreadable  {}", u.task, u.manifest.display());
        }
        for t in &p.tasks {
            println!("  {}  {}  {}", t.task, state_word(t.state), t.cwd.display());
            for r in &t.repos {
                let sha = (r.continues.as_deref())
                    .or(r.base_sha.as_deref())
                    .unwrap_or("-");
                let state = match (r.state, r.exists) {
                    (RepoState::Ready, true) => "ready",
                    (RepoState::Ready, false) => "missing",
                    (RepoState::Pending, _) => "pending",
                };
                println!(
                    "    {}  {state}  {}  {}  {}",
                    r.name,
                    common::branch_label(&r.path, &r.branch),
                    &sha[..sha.len().min(12)],
                    r.url
                );
            }
        }
    }
    println!("stores:");
    for st in &s.stores {
        println!(
            "  {}  fetched {}  {}",
            st.id,
            st.fetched_at.as_deref().unwrap_or("never"),
            st.url
        );
    }
    println!("templates:");
    for t in &s.templates {
        let age = t
            .age_secs
            .map_or_else(|| "age unknown".to_owned(), |a| format!("{}m old", a / 60));
        println!("  {}  {age}", t.name);
    }
}

fn state_word(s: manifest::TaskState) -> &'static str {
    match s {
        manifest::TaskState::Active => "active",
        manifest::TaskState::Done => "done",
    }
}

// ---------------------------------------------------------------------------
// --metrics

const SIZE_NOTE: &str = "apparent sizes: sum of st_size, hard links counted once; \
copy-on-write clones (APFS clonefile, reflink) share blocks that stat cannot see, \
so actual disk use is lower and the share is unknown";

#[derive(Debug, Serialize)]
struct Metrics {
    events_file: PathBuf,
    events: usize,
    /// Lines of the event file that could not be parsed.
    skipped_lines: usize,
    size_note: &'static str,
    repos: Vec<RepoMetrics>,
    total: RepoMetrics,
}

#[derive(Debug, Serialize)]
struct RepoMetrics {
    id: String,
    disk: Disk,
    run: RunStats,
    fetch: FetchStats,
    upload_pack: UploadPackStats,
    done_blocked: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
struct Disk {
    store_bytes: u64,
    template_bytes: u64,
    task_bytes: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tasks: Vec<TaskDisk>,
}

#[derive(Debug, Clone, Serialize)]
struct TaskDisk {
    task: String,
    path: PathBuf,
    bytes: u64,
}

/// Task starts (`run`, one per repo assembled).
#[derive(Debug, Serialize)]
struct RunStats {
    count: usize,
    p50_ms: Option<u64>,
    p95_ms: Option<u64>,
    cow: u64,
    fallback: u64,
}

/// Store fetches from the remote.
#[derive(Debug, Serialize)]
struct FetchStats {
    count: u64,
    failed: u64,
    /// Growth of the Store's objects (approximate transfer size).
    bytes: u64,
    per_task_start: Option<f64>,
    bytes_per_task_start: Option<f64>,
}

/// Transparent fetches (`bitgit upload-pack`).
#[derive(Debug, Serialize)]
struct UploadPackStats {
    count: u64,
    /// No remote fetch needed: within the TTL, or joined another's fetch.
    ttl_hits: u64,
    hit_ratio: Option<f64>,
}

#[derive(Debug, Default, Clone)]
struct Acc {
    disk: Disk,
    runs: Vec<u64>,
    cow: u64,
    fallback: u64,
    fetches: u64,
    fetch_failed: u64,
    fetch_bytes: u64,
    uploads: u64,
    upload_hits: u64,
    blocked: u64,
}

impl Acc {
    fn add(&mut self, o: &Acc) {
        self.disk.store_bytes += o.disk.store_bytes;
        self.disk.template_bytes += o.disk.template_bytes;
        self.disk.task_bytes += o.disk.task_bytes;
        self.disk.tasks.extend(o.disk.tasks.iter().cloned());
        self.runs.extend(&o.runs);
        self.cow += o.cow;
        self.fallback += o.fallback;
        self.fetches += o.fetches;
        self.fetch_failed += o.fetch_failed;
        self.fetch_bytes += o.fetch_bytes;
        self.uploads += o.uploads;
        self.upload_hits += o.upload_hits;
        self.blocked += o.blocked;
    }

    fn finish(self, id: String) -> RepoMetrics {
        let ratio = |n: u64, d: usize| (d > 0).then(|| n as f64 / d as f64);
        RepoMetrics {
            id,
            run: RunStats {
                count: self.runs.len(),
                p50_ms: metrics::percentile(&self.runs, 50),
                p95_ms: metrics::percentile(&self.runs, 95),
                cow: self.cow,
                fallback: self.fallback,
            },
            fetch: FetchStats {
                count: self.fetches,
                failed: self.fetch_failed,
                bytes: self.fetch_bytes,
                per_task_start: ratio(self.fetches, self.runs.len()),
                bytes_per_task_start: ratio(self.fetch_bytes, self.runs.len()),
            },
            upload_pack: UploadPackStats {
                count: self.uploads,
                ttl_hits: self.upload_hits,
                hit_ratio: ratio(self.upload_hits, self.uploads as usize),
            },
            done_blocked: self.blocked,
            disk: self.disk,
        }
    }
}

fn metrics(paths: &Paths) -> Result<Metrics> {
    let file = metrics::file(paths);
    let (events, skipped) = metrics::read_all(&file).hint(format!("check {}", file.display()))?;
    let mut by_repo: BTreeMap<String, Acc> = BTreeMap::new();

    // Disk: Stores first, so hard links into them (clone --local) are not
    // counted again under templates and task clones.
    let mut seen = HashSet::new();
    for n in names(&paths.stores_dir()) {
        let Some(id) = n.strip_suffix(".git") else {
            continue;
        };
        let bytes = metrics::dir_bytes(&paths.stores_dir().join(&n), &mut seen);
        by_repo.entry(id.to_owned()).or_default().disk.store_bytes += bytes;
    }
    for n in names(&paths.templates_dir()) {
        let id = n.split('@').next().unwrap_or(&n).to_owned();
        let bytes = metrics::dir_bytes(&paths.templates_dir().join(&n), &mut seen);
        by_repo.entry(id).or_default().disk.template_bytes += bytes;
    }
    for root in projects::list(paths)? {
        for t in tasks(&root, None).0 {
            for r in t.repos.iter().filter(|r| r.path.exists()) {
                let bytes = metrics::dir_bytes(&r.path, &mut seen);
                let disk = &mut by_repo.entry(r.id.to_string()).or_default().disk;
                disk.task_bytes += bytes;
                disk.tasks.push(TaskDisk {
                    task: t.task.clone(),
                    path: r.path.clone(),
                    bytes,
                });
            }
        }
    }

    for e in &events {
        let acc = by_repo.entry(e.repo.to_string()).or_default();
        match &e.kind {
            Kind::Run { ms, path } => {
                acc.runs.push(*ms);
                match path {
                    RunPath::Cow => acc.cow += 1,
                    RunPath::Fallback => acc.fallback += 1,
                }
            }
            Kind::Fetch { ok, bytes, .. } => {
                acc.fetches += 1;
                acc.fetch_failed += u64::from(!ok);
                acc.fetch_bytes += bytes;
            }
            Kind::UploadPack { result } => {
                acc.uploads += 1;
                acc.upload_hits += u64::from(result.ttl_hit());
            }
            Kind::DoneBlocked { .. } => acc.blocked += 1,
        }
    }

    let mut total = Acc::default();
    for acc in by_repo.values() {
        total.add(acc);
    }
    Ok(Metrics {
        events_file: file,
        events: events.len(),
        skipped_lines: skipped,
        size_note: SIZE_NOTE,
        repos: by_repo
            .into_iter()
            .map(|(id, acc)| acc.finish(id))
            .collect(),
        total: total.finish("total".to_owned()),
    })
}

fn print_metrics(m: &Metrics) {
    println!(
        "metrics ({}: {} events, {} unreadable lines skipped):",
        m.events_file.display(),
        m.events,
        m.skipped_lines
    );
    println!("  note: {}", m.size_note);
    for r in m.repos.iter().chain([&m.total]) {
        println!("  {}", r.id);
        let d = &r.disk;
        println!(
            "    disk (apparent): store {}, templates {}, task clones {} in {}",
            human_bytes(d.store_bytes),
            human_bytes(d.template_bytes),
            human_bytes(d.task_bytes),
            d.tasks.len(),
        );
        let ms = |v: Option<u64>| v.map_or_else(|| "-".to_owned(), |ms| format!("{ms}ms"));
        println!(
            "    task starts: {} (cow {}, fallback {}), p50 {}, p95 {}",
            r.run.count,
            r.run.cow,
            r.run.fallback,
            ms(r.run.p50_ms),
            ms(r.run.p95_ms)
        );
        let per = r
            .fetch
            .per_task_start
            .map_or_else(|| "-".to_owned(), |x| format!("{x:.2}"));
        let bytes_per = r
            .fetch
            .bytes_per_task_start
            .map_or_else(|| "-".to_owned(), |x| human_bytes(x as u64));
        println!(
            "    remote fetches: {} ({} failed), ~{} transferred; per task start: {per} fetches, ~{bytes_per}",
            r.fetch.count,
            r.fetch.failed,
            human_bytes(r.fetch.bytes),
        );
        let pct = r
            .upload_pack
            .hit_ratio
            .map_or_else(|| "-".to_owned(), |x| format!("{:.0}%", x * 100.0));
        println!(
            "    transparent fetches: {}, {} within TTL ({pct})",
            r.upload_pack.count, r.upload_pack.ttl_hits
        );
        println!("    done blocked: {}", r.done_blocked);
    }
}

fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if b < 1024 {
        return format!("{b} B");
    }
    let mut x = b as f64 / 1024.0;
    let mut unit = UNITS[0];
    for u in &UNITS[1..] {
        if x < 1024.0 {
            break;
        }
        x /= 1024.0;
        unit = u;
    }
    format!("{x:.1} {unit}")
}
