//! Helpers shared by the subcommands: locating the project, the global
//! paths and config, and what every clone bitgit makes is configured with.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::{self, Config, ProjectManifest, RepoSpec};
use crate::error::{Error, HintExt, Result};
use crate::gitx::Git;
use crate::paths::Paths;
use crate::repoid::RepoId;
use crate::template::CloneConfig;

/// The task id of `run` / `done`: `bitgit run PROJ-70` or `--task PROJ-70`.
#[derive(Debug, clap::Args)]
pub struct TaskArg {
    /// Task id, unique within the project
    #[arg(value_name = "TASK", required_unless_present = "task")]
    id: Option<String>,
    /// Same as TASK
    #[arg(long = "task", value_name = "TASK", conflicts_with = "id")]
    task: Option<String>,
}

impl TaskArg {
    pub fn get(&self) -> &str {
        self.id
            .as_deref()
            .or(self.task.as_deref())
            .expect("clap requires TASK or --task")
    }
}

/// `BITGIT_HOME` (or `~/.bitgit`) and its `config.toml`.
pub fn home() -> Result<(Paths, Config)> {
    let paths = Paths::from_env().hint("set BITGIT_HOME to an absolute path")?;
    let config = Config::load(&paths).hint(format!(
        "fix {}",
        shell_quote(&paths.config_file().display().to_string())
    ))?;
    Ok((paths, config))
}

/// The project root (canonical) and its manifest: `dir` itself if given,
/// otherwise the nearest `.bitgit.toml` above the current directory.
pub fn project(dir: Option<&Path>) -> Result<(PathBuf, ProjectManifest)> {
    let root = match dir {
        Some(d) => {
            let d = d
                .canonicalize()
                .map_err(|e| Error::new(format!("cannot open {}: {e}", d.display()), "ls"))?;
            if !d.join(config::project::FILE_NAME).is_file() {
                return Err(Error::new(
                    format!("no {} in {}", config::project::FILE_NAME, d.display()),
                    "bitgit init",
                ));
            }
            d
        }
        None => {
            let cwd = std::env::current_dir()?;
            config::find_project_root(&cwd)?.ok_or_else(|| {
                Error::new(
                    format!(
                        "no {} in {} or any parent directory",
                        config::project::FILE_NAME,
                        cwd.display()
                    ),
                    "bitgit init",
                )
            })?
        }
    };
    let manifest = ProjectManifest::load(&root).hint(format!(
        "fix {}",
        shell_quote(&root.join(config::project::FILE_NAME).display().to_string())
    ))?;
    Ok((root, manifest))
}

/// Existing clones directly under the project root, by repo id: seeds for
/// Stores that do not exist yet.
pub fn seeds(root: &Path, config: &Config) -> BTreeMap<RepoId, PathBuf> {
    let Ok(found) = config::scan_repos(root) else {
        return BTreeMap::new();
    };
    found
        .into_iter()
        .filter_map(|r| {
            let id = RepoId::from_url(&normalize_url(r.origin_url.as_deref()?)).ok()?;
            Some((config.resolve_id(&id).ok()?, r.path))
        })
        .collect()
}

/// The branch checked out in `clone`: `None` when HEAD is detached or the
/// clone is missing.
pub fn current_branch(clone: &Path) -> Option<String> {
    if !clone.join(".git").is_dir() {
        return None;
    }
    // Read HEAD directly (no git process per repo); git decides anything
    // unusual, e.g. the placeholder HEAD of a reftable repository.
    if let Ok(head) = std::fs::read_to_string(clone.join(".git/HEAD")) {
        let head = head.trim_end_matches('\n');
        match head.strip_prefix("ref: refs/heads/") {
            Some(b) if b != ".invalid" && !b.is_empty() && !b.contains(['\n', '\r']) => {
                return Some(b.to_owned());
            }
            None if head.len() >= 40 && head.bytes().all(|c| c.is_ascii_hexdigit()) => {
                return None; // detached
            }
            _ => {}
        }
    }
    crate::gitx::Git::new(clone)
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .read()
        .ok()
}

/// How `run` and `status` show a clone's branch: the one checked out, or
/// `(detached)`; `fallback` (the manifest's) when there is no clone.
pub fn branch_label(clone: &Path, fallback: &str) -> String {
    match current_branch(clone) {
        Some(b) => b,
        None if clone.join(".git").is_dir() => "(detached)".to_owned(),
        None => fallback.to_owned(),
    }
}

/// git keeps a local origin as given (`/x/proj/../remote.git`), which has
/// no repo id; resolve such paths. Other URLs are returned unchanged.
pub fn normalize_url(url: &str) -> String {
    match Path::new(url).canonicalize() {
        Ok(abs) if url.starts_with('/') => abs.display().to_string(),
        _ => url.to_owned(),
    }
}

/// `remote.origin.uploadpack` for every clone: this executable's absolute
/// path, shell-quoted (git runs the value through `sh -c`), + ` upload-pack`.
/// The path is the one that survives upgrades ([`crate::update::stable_exe`]).
pub fn upload_pack_command() -> Result<String> {
    let exe = crate::update::stable_exe().hint("bitgit doctor")?;
    Ok(format!(
        "{} upload-pack",
        shell_quote(&exe.display().to_string())
    ))
}

/// The per-repo clone settings.
pub fn clone_config(spec: &RepoSpec, upload_pack: &str) -> CloneConfig {
    CloneConfig {
        push_url: spec.url.clone(),
        upload_pack: Some(upload_pack.to_owned()),
        sparse: spec.sparse.clone(),
        setup: spec.setup.clone(),
    }
}

/// At most this many repos are worked on at once (each runs git, often
/// with ssh, holding pipes and files open): bounds open files and load.
pub fn max_parallel() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get().clamp(4, 8))
}

/// `f` on every item on up to [`max_parallel`] threads; results in input
/// order.
pub fn parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<Option<R>>> = Mutex::new(items.iter().map(|_| None).collect());
    let workers = max_parallel().min(items.len());
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break };
                        let r = f(item);
                        done.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(r);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("worker panicked");
        }
    });
    let done = done.into_inner().unwrap_or_else(|e| e.into_inner());
    done.into_iter()
        .map(|r| r.expect("every item was worked on"))
        .collect()
}

/// POSIX shell single-quoting.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Fails with a plain "git is not on PATH" when git cannot be started at
/// all; otherwise the first git command's failure would read like a fetch
/// problem.
pub fn require_git() -> Result<()> {
    match Git::without_dir().arg("--version").read() {
        Err(crate::gitx::GitError::Spawn { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Err(Error::new(
                "git is not on PATH",
                "install git 2.36 or later, or add it to PATH",
            ))
        }
        _ => Ok(()),
    }
}

/// Takes the task's `run`/`done` lock. Only a timeout means another
/// command of the task is running; anything else (a full disk) says so.
pub fn lock_task(task: &crate::manifest::Task) -> Result<crate::lock::Lock> {
    use crate::lock::LockError;
    task.lock(crate::template::LOCK_TIMEOUT).map_err(|e| {
        let hint = match &e {
            LockError::Timeout { .. } => {
                format!("another bitgit run/done of task {} is active", task.id())
            }
            LockError::Io { source, .. } if source.raw_os_error() == Some(libc::ENOSPC) => {
                "free some disk space, then retry".to_owned()
            }
            LockError::Io { .. } => crate::error::DEFAULT_HINT.to_owned(),
        };
        Error::from(e).with_hint(hint)
    })
}

/// One repo's failure in `--json` output: its name and [`Error::to_json`].
#[derive(Debug, serde::Serialize)]
pub struct FailedRepo {
    pub name: String,
    #[serde(flatten)]
    pub error: serde_json::Value,
}

pub fn failed_repos(failures: &[(String, Error)]) -> Vec<FailedRepo> {
    failures
        .iter()
        .map(|(name, e)| FailedRepo {
            name: name.clone(),
            error: e.to_json(),
        })
        .collect()
}

/// One error for some of `total` repos failing, e.g. "1 of 2 repos failed
/// (web: ...)"; each failure's reason, hint and detail go in the detail.
pub fn partial_failure(
    total: usize,
    failures: Vec<(String, Error)>,
    failed: &str,
    rerun: &str,
) -> Error {
    let detail: Vec<String> = failures
        .iter()
        .map(|(name, e)| {
            let mut s = format!("{name}: {}\n  hint: {}", e.reason, e.hint);
            if let Some(d) = &e.detail {
                s.push_str(&format!("\n  {}", d.trim_end().replace('\n', "\n  ")));
            }
            s
        })
        .collect();
    let first = &failures[0];
    // One failure: its own hint is the next command.
    let hint = match failures.as_slice() {
        [(_, e)] => e.hint.clone(),
        _ => format!("fix the cause, then rerun {rerun}"),
    };
    Error::new(
        format!(
            "{} of {total} repos {failed} ({}: {})",
            failures.len(),
            first.0,
            first.1.reason
        ),
        hint,
    )
    .with_detail(detail.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::{current_branch, max_parallel, parallel, shell_quote};
    use crate::gitx::testutil::{TestDir, git, isolate};

    /// What `git symbolic-ref --short -q HEAD` says (the old way).
    fn by_git(dir: &std::path::Path) -> Option<String> {
        crate::gitx::Git::new(dir)
            .args(["symbolic-ref", "--short", "-q", "HEAD"])
            .read()
            .ok()
    }

    #[test]
    fn parallel_keeps_order_and_stays_under_the_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (now, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let items: Vec<usize> = (0..40).collect();
        let out = parallel(&items, |&i| {
            let n = now.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(n, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(5 * (i as u64 % 3)));
            now.fetch_sub(1, Ordering::SeqCst);
            i * 2
        });
        assert_eq!(out, items.iter().map(|i| i * 2).collect::<Vec<_>>());
        let peak = peak.into_inner();
        assert!(peak <= max_parallel() && peak > 1, "peak {peak}");
        assert!(parallel(&[] as &[u8], |_| 0).is_empty());
    }

    #[test]
    fn current_branch_reads_head_like_git() {
        isolate();
        let tmp = TestDir::new();
        for format in ["files", "reftable"] {
            let dir = tmp.path().join(format);
            git(
                tmp.path(),
                &[
                    "init",
                    "-q",
                    "-b",
                    "main",
                    &format!("--ref-format={format}"),
                    format,
                ],
            );
            git(&dir, &["commit", "-q", "--allow-empty", "-m", "x"]);
            for step in [
                vec!["switch", "-q", "-c", "feat/a-ü"],
                vec!["switch", "-q", "--detach"],
                vec!["switch", "-q", "-c", "x"],
                vec!["switch", "-q", "--orphan", "unborn"],
            ] {
                git(&dir, &step);
                assert_eq!(current_branch(&dir), by_git(&dir), "{format} {step:?}");
            }
        }
        assert_eq!(
            current_branch(&tmp.path().join("files")).as_deref(),
            Some("unborn")
        );
        assert_eq!(current_branch(&tmp.path().join("nope")), None);
    }

    #[test]
    fn shell_quote_round_trips_through_sh() {
        for s in ["/a b/bitgit", "it's", "$(x) `y` \\ \"z\"", ""] {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("printf %s {}", shell_quote(s)))
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), s);
        }
    }
}
