//! Hot templates, variants, refresh and setup hook.
//!
//! A template is a `clone --local --no-checkout` of the Store, checked out
//! at the default branch tip as a detached HEAD, with no local branches,
//! `origin` fetching from the Store and pushing to the real remote, and the
//! optional `setup` command already run in it. Task clones are
//! copy-on-write copies of it ([`crate::taskclone`]).
//!
//! Locks: create / refresh hold the template lock exclusively, the
//! `clone --local` from the Store holds the Store lock shared, and copying
//! a template into a task holds the template lock shared.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;

use crate::error::{Error, Result};
use crate::gitx::Git;
use crate::lock::{Lock, Mode};
use crate::paths::Paths;
use crate::repoid::RepoId;
use crate::taskclone;

/// How long template and Store locks are waited for. Long, because a
/// template refresh may be running a slow `setup` (e.g. `pnpm install`).
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Stamp written inside the template's `.git` after every create / refresh;
/// holds the Unix time in seconds.
const STAMP: &str = "bitgit-template";

/// Per-repo settings applied to every clone bitgit makes (template or
/// fallback task clone). All values come from the caller (project manifest
/// and global config); nothing here reads `.bitgit.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloneConfig {
    /// The real remote URL, set as `remote.origin.pushurl`.
    pub push_url: String,
    /// Value for `remote.origin.uploadpack` (e.g. `/abs/bitgit upload-pack`);
    /// `None` leaves it unset.
    pub upload_pack: Option<String>,
    /// Cone-mode sparse-checkout directories; empty = full checkout.
    pub sparse: Vec<String>,
    /// Shell command run with `sh -c` in the template (not in fallback task
    /// clones). Comes verbatim from the project's manifest.
    pub setup: Option<String>,
}

/// Where a template and its Store live, and their lock files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub dir: PathBuf,
    pub lock: PathBuf,
    pub store: PathBuf,
    pub store_lock: PathBuf,
}

/// What [`Template::ensure`] had to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ensured {
    Fresh,
    Created,
    Refreshed,
    /// [`Template::refresh_if_behind`]: already at the Store's tip.
    Current,
}

impl Template {
    /// The standard layout: `templates/<id>[@<variant>]`, `stores/<id>.git`
    /// and their locks under `paths`.
    pub fn new(paths: &Paths, id: &RepoId, variant: Option<&str>) -> Self {
        Template {
            dir: paths.template(id, variant),
            lock: paths.template_lock(id, variant),
            store: paths.store(id),
            store_lock: paths.store_lock(id),
        }
    }

    /// Where the trash locks of its removals go: next to its own lock.
    fn locks_dir(&self) -> &Path {
        self.lock.parent().unwrap_or(Path::new("."))
    }

    /// Whether the template directory holds a git repository.
    pub fn exists(&self) -> bool {
        self.dir.join(".git").is_dir()
    }

    /// Time since the last create / refresh; `None` if missing, unknown or
    /// in the future (the clock went back): such a template is refreshed,
    /// not trusted until the clock catches up.
    pub fn age(&self) -> Option<Duration> {
        let secs: u64 = std::fs::read_to_string(self.dir.join(".git").join(STAMP))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        SystemTime::now()
            .duration_since(UNIX_EPOCH + Duration::from_secs(secs))
            .ok()
    }

    fn is_fresh(&self, max_age: Duration) -> bool {
        self.age().is_some_and(|age| age < max_age)
    }

    /// Creates the template if missing, refreshes it if older than
    /// `max_age`, otherwise does nothing. Safe to call concurrently.
    pub fn ensure(&self, cfg: &CloneConfig, max_age: Duration) -> Result<Ensured> {
        if self.is_fresh(max_age) {
            return Ok(Ensured::Fresh);
        }
        let _lock = Lock::acquire(&self.lock, Mode::Exclusive, LOCK_TIMEOUT)?;
        if self.is_fresh(max_age) {
            return Ok(Ensured::Fresh); // refreshed by someone else while we waited
        }
        if self.exists() {
            self.refresh_locked(cfg)?;
            Ok(Ensured::Refreshed)
        } else {
            self.create_locked(cfg)?;
            Ok(Ensured::Created)
        }
    }

    /// Refreshes (or creates) the template now, regardless of its age.
    pub fn refresh(&self, cfg: &CloneConfig) -> Result<Ensured> {
        self.ensure(cfg, Duration::ZERO)
    }

    /// `bitgit sync`: refreshes the template only if it is not at the
    /// Store's tip. If it is, only restamps it, under the shared lock, so
    /// `run`s copying it are not held up.
    pub fn refresh_if_behind(&self, cfg: &CloneConfig) -> Result<Ensured> {
        if self.exists() {
            let _shared = Lock::acquire(&self.lock, Mode::Shared, LOCK_TIMEOUT)?;
            if self.exists() && self.at_store_tip() {
                write_stamp(&self.dir)?;
                return Ok(Ensured::Current);
            }
        }
        self.refresh(cfg)
    }

    fn at_store_tip(&self) -> bool {
        let commit = |dir: &Path| {
            Git::new(dir)
                .args(["rev-parse", "-q", "--verify", "HEAD^{commit}"])
                .read()
        };
        matches!((commit(&self.store), commit(&self.dir)), (Ok(a), Ok(b)) if a == b)
    }

    /// Whether `bitgit gc` may skip rebuilding it: at the Store's tip, its
    /// tracked files as checked out, and every object file (packs, their
    /// indexes, loose objects) the same file as the Store's at the same
    /// place, so a rebuild would change nothing on disk. Checked under the
    /// shared lock, waiting up to `timeout`; any doubt (lock not got, an
    /// error) is `false`.
    pub fn up_to_date(&self, timeout: Duration) -> bool {
        let Ok(_shared) = Lock::acquire(&self.lock, Mode::Shared, timeout) else {
            return false;
        };
        self.exists()
            && self.at_store_tip()
            && objects_linked(&self.dir.join(".git/objects"), &self.store.join("objects"))
                .unwrap_or(false)
            && Git::new(&self.dir)
                .args([
                    "--no-optional-locks",
                    "status",
                    "--porcelain",
                    "--untracked-files=no",
                ])
                .read()
                .is_ok_and(|s| s.is_empty())
    }

    /// Rebuilds the template from scratch (`bitgit gc`): a fresh
    /// `clone --local` hard-links every object from the Store again, where
    /// a refresh fetched copies. Waits up to `timeout` for the exclusive lock
    /// (task copies hold it shared, so no `run` ever copies a half-built
    /// template); returns `Ok(false)` if the wait timed out. The old template
    /// stays in place until the new one is complete.
    pub fn rebuild(&self, cfg: &CloneConfig, timeout: Duration) -> Result<bool> {
        let _lock = match Lock::acquire(&self.lock, Mode::Exclusive, timeout) {
            Ok(lock) => lock,
            Err(crate::lock::LockError::Timeout { .. }) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        self.create_locked(cfg)?;
        Ok(true)
    }

    /// Builds the whole template in `<dir>.tmp` and renames it into place,
    /// so a failure (including `setup`) never leaves a usable-looking
    /// template behind.
    fn create_locked(&self, cfg: &CloneConfig) -> Result<()> {
        let tmp = taskclone::tmp_path(&self.dir);
        remove_stale(&tmp)?;
        let res = (|| -> Result<()> {
            clone_from_store(&self.store, &self.store_lock, &tmp)?;
            configure(&tmp, cfg)?;
            checkout_default(&tmp, &self.store)?;
            delete_local_branches(&tmp, None)?;
            run_setup(&tmp, cfg)?;
            settle_index(&tmp)?;
            write_stamp(&tmp)?;
            if self.dir.exists() {
                taskclone::remove(&self.dir, self.locks_dir())?; // the old one (rebuild) or a broken leftover
            }
            std::fs::rename(&tmp, &self.dir)
                .with_context(|| format!("cannot rename into {}", self.dir.display()))?;
            Ok(())
        })();
        if res.is_err() {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        res
    }

    /// Local fetch, detached checkout of the default branch tip, `setup`
    /// again. Unchanged files are not rewritten. On failure the template is
    /// deleted so a half-refreshed one is never copied; the next `ensure`
    /// rebuilds it.
    fn refresh_locked(&self, cfg: &CloneConfig) -> Result<()> {
        let res = (|| -> Result<()> {
            let before = head(&self.dir);
            fetch_local(&self.dir)?;
            checkout_default(&self.dir, &self.store)?;
            run_setup(&self.dir, cfg)?;
            // Same commit: checkout wrote no file, the index is still settled.
            if head(&self.dir) != before {
                settle_index(&self.dir)?;
            }
            write_stamp(&self.dir)
        })();
        if res.is_err() {
            let _ = taskclone::remove(&self.dir, self.locks_dir());
        }
        res
    }
}

/// Whether every file under `tpl` (a template's `objects`) is the same
/// file (device and inode) as the one at the same path under `store`.
/// `info/` is left out: the Store rewrites its commit-graph on every gc,
/// and the template's older one only lacks newer commits.
fn objects_linked(tpl: &Path, store: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    for top in std::fs::read_dir(tpl)? {
        let top = top?;
        if top.file_name() == "info" {
            continue;
        }
        let files = match top.file_type()?.is_dir() {
            true => std::fs::read_dir(top.path())?
                .map(|e| e.map(|e| e.path()))
                .collect::<std::io::Result<Vec<_>>>()?,
            false => vec![top.path()],
        };
        for f in files {
            let ours = f.symlink_metadata()?;
            let rel = f.strip_prefix(tpl).map_err(std::io::Error::other)?;
            let theirs = match store.join(rel).symlink_metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            };
            if !ours.is_file() || (ours.dev(), ours.ino()) != (theirs.dev(), theirs.ino()) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn remove_stale(path: &Path) -> Result<()> {
    if path.symlink_metadata().is_ok() {
        std::fs::remove_dir_all(path)
            .with_context(|| format!("cannot remove stale {}", path.display()))?;
    }
    Ok(())
}

/// `git clone --local --no-checkout <store> <dest>` under the Store's shared
/// lock (no pack may be deleted while hard links are being made).
pub(crate) fn clone_from_store(store: &Path, store_lock: &Path, dest: &Path) -> Result<()> {
    let _lock = Lock::acquire(store_lock, Mode::Shared, LOCK_TIMEOUT)?;
    Git::without_dir()
        .args(["clone", "--quiet", "--local", "--no-checkout"])
        .arg(store)
        .arg(dest)
        .run()?;
    Ok(())
}

/// The template's git config (no auto gc, cheap first `git status`,
/// remotes), plus sparse-checkout (set before the first checkout so
/// only the cone is ever written).
pub(crate) fn configure(dir: &Path, cfg: &CloneConfig) -> Result<()> {
    let git = |args: &[&str]| Git::new(dir).args(args).run();
    git(&["config", "gc.auto", "0"])?;
    git(&["config", "maintenance.auto", "false"])?;
    // A copy has new inodes and ctimes, so by default the first `git status`
    // in every task clone re-hashes the whole worktree (6s at 50k files).
    // Compare only mtime, size and mode, which the copy preserves.
    git(&["config", "core.checkStat", "minimal"])?;
    git(&["config", "core.trustctime", "false"])?;
    set_remotes(dir, cfg)?;
    if !cfg.sparse.is_empty() {
        Git::new(dir)
            .args(["sparse-checkout", "set", "--cone", "--"])
            .args(&cfg.sparse)
            .run()?;
    }
    Ok(())
}

/// The per-project remote settings: `origin`'s pushurl and uploadpack. Run
/// on every template and again on every copied task clone, since a
/// template is shared by repo id and carries whichever URL spelling
/// (https / ssh) its creator's manifest had.
pub(crate) fn set_remotes(dir: &Path, cfg: &CloneConfig) -> Result<()> {
    let git = |args: &[&str]| Git::new(dir).args(args).run();
    git(&["remote", "set-url", "--push", "origin", &cfg.push_url])?;
    if let Some(up) = &cfg.upload_pack {
        git(&["config", "remote.origin.uploadpack", up])?;
    }
    Ok(())
}

/// `git fetch origin` from the Store. Forces plain `git-upload-pack` so a
/// configured `bitgit upload-pack` (and its possible network fetch) is not
/// re-entered: bitgit has just freshened the Store itself. `--tags` makes
/// tags that are not on any branch available as a base too.
pub(crate) fn fetch_local(dir: &Path) -> Result<()> {
    Git::new(dir)
        .args([
            "fetch",
            "--quiet",
            "--prune",
            "--tags",
            "--upload-pack",
            "git-upload-pack",
            "origin",
        ])
        .run()?;
    Ok(())
}

fn head(dir: &Path) -> Option<String> {
    Git::new(dir).args(["rev-parse", "HEAD"]).read().ok()
}

/// Rewrites the index in a later second than every file in the work tree.
/// git without nanosecond timestamps (the default build) treats an entry
/// whose mtime is in the same second as the index as "racily clean" and
/// re-hashes the file on every read until the index is rewritten later:
/// without this, each task clone copied from the template re-hashes every
/// file in its first checkout (most of `run`'s time on a 5,000-file repo).
/// Waits at most one second, once per template build or refresh that
/// moved the template to another commit.
fn settle_index(dir: &Path) -> Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let rest = Duration::from_secs(1) - Duration::from_nanos(u64::from(now.subsec_nanos()));
    std::thread::sleep(rest + Duration::from_millis(10));
    Git::new(dir)
        .args(["update-index", "-q", "--really-refresh"])
        .run()?;
    Ok(())
}

/// Points `origin/HEAD` at the Store's default branch and checks its tip
/// out as a detached HEAD.
fn checkout_default(dir: &Path, store: &Path) -> Result<()> {
    let head = Git::new(store).args(["symbolic-ref", "HEAD"]).read()?;
    let branch = head.strip_prefix("refs/heads/").ok_or_else(|| {
        Error::new(
            format!("Store {} HEAD is {head}, not a branch", store.display()),
            crate::error::DEFAULT_HINT,
        )
    })?;
    let tracking = format!("refs/remotes/origin/{branch}");
    Git::new(dir)
        .args(["symbolic-ref", "refs/remotes/origin/HEAD", &tracking])
        .run()?;
    Git::new(dir)
        // --force: `setup` may have edited tracked files (a lockfile); it runs again next.
        .args(["checkout", "--quiet", "--force", "--detach", &tracking])
        .run()?;
    Ok(())
}

/// Deletes every local branch except `keep` (clone creates the default
/// branch even with `--no-checkout`; a stale local `main` must never reach
/// a task).
pub(crate) fn delete_local_branches(dir: &Path, keep: Option<&str>) -> Result<()> {
    let keep = keep.map(|b| format!("refs/heads/{b}"));
    let refs = Git::new(dir)
        .args(["for-each-ref", "--format=%(refname)", "refs/heads"])
        .read()?;
    for r in refs.lines().filter(|r| Some(*r) != keep.as_deref()) {
        Git::new(dir).args(["update-ref", "-d", r]).run()?;
    }
    Ok(())
}

/// Runs the manifest's `setup` verbatim with `sh -c` in `dir`.
fn run_setup(dir: &Path, cfg: &CloneConfig) -> Result<()> {
    let Some(cmd) = &cfg.setup else {
        return Ok(());
    };
    let mut sh = Command::new("sh");
    // Its git calls must reach `dir`, not a repository bitgit was run from.
    crate::gitx::clear_repo_env(&mut sh);
    let out = sh
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .context("cannot start sh for the setup command")?;
    if out.status.success() {
        return Ok(());
    }
    Err(Error::new(
        format!("template setup command `{cmd}` failed ({})", out.status),
        "fix the repo's `setup` in .bitgit.toml, then retry",
    )
    .with_detail(String::from_utf8_lossy(&out.stderr).into_owned()))
}

fn write_stamp(dir: &Path) -> Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    std::fs::write(dir.join(".git").join(STAMP), format!("{now}\n"))
        .context("cannot write template stamp")?;
    Ok(())
}
