//! Per-task clones, copy-on-write main path and clone --local fallback.
//!
//! Every clone is built completely in `<dest>.tmp` (copy or clone, local
//! fetch, checkout of the task branch) and only then renamed to `<dest>`, so
//! an interrupted `run` never leaves a complete-looking directory. Removal
//! renames to a sibling `.trash-*` first; [`clean_residue`] removes
//! what a crash left behind.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::error::{DEFAULT_HINT, Error, Result};
use crate::gitx::Git;
use crate::lock::{Lock, Mode};
use crate::template::{self, CloneConfig, LOCK_TIMEOUT, Template};

/// Which path produced a task clone; recorded as the manifest's `mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloneMode {
    /// Copy-on-write copy of the template.
    Cow,
    /// `git clone --local` from the Store (objects hard-linked, files not).
    Hardlink,
}

impl fmt::Display for CloneMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CloneMode::Cow => "cow",
            CloneMode::Hardlink => "hardlink",
        })
    }
}

/// Whether `path` exists (a symlink is not followed). Only "not found" is
/// `false`: a path that cannot be looked at is an error, never "missing",
/// for callers that delete or judge safety by the answer.
pub fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display()))?,
    }
}

/// `<path>.tmp`, the staging directory next to `path`.
pub fn tmp_path(path: &Path) -> PathBuf {
    let mut s = OsString::from(path.as_os_str());
    s.push(".tmp");
    PathBuf::from(s)
}

/// Creates the task clone `dest` on `branch` (reset to `base_sha`; with
/// `track`, its upstream is `origin/<branch>`, else none). Copies the template when it exists, unless `force_fallback`;
/// otherwise clones from the Store with `cfg` applied (`cfg.setup` is not
/// run there). Returns the path taken.
///
/// The caller must have ensured the template (only on volumes that support
/// copy-on-write, see [`crate::fsprobe::cow_supported`]) and that `base_sha`
/// is in the Store. Fails if `dest` exists; a stale `<dest>.tmp` is removed.
pub fn create(
    template: &Template,
    cfg: &CloneConfig,
    dest: &Path,
    branch: &str,
    base_sha: &str,
    force_fallback: bool,
    track: bool,
) -> Result<CloneMode> {
    if !is_sha(base_sha) {
        return Err(Error::new(
            format!("base sha {base_sha:?} is not a full commit id"),
            DEFAULT_HINT,
        ));
    }
    if present(dest)? {
        return Err(Error::new(
            format!("task clone {} already exists", dest.display()),
            "bitgit status",
        ));
    }
    let tmp = tmp_path(dest);
    if present(&tmp)? {
        std::fs::remove_dir_all(&tmp)
            .with_context(|| format!("cannot remove stale {}", tmp.display()))?;
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let res =
        build(template, cfg, &tmp, branch, base_sha, force_fallback, track).and_then(|mode| {
            std::fs::rename(&tmp, dest)
                .with_context(|| format!("cannot rename into {}", dest.display()))?;
            Ok(mode)
        });
    if res.is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    res
}

fn build(
    t: &Template,
    cfg: &CloneConfig,
    tmp: &Path,
    branch: &str,
    base_sha: &str,
    force_fallback: bool,
    track: bool,
) -> Result<CloneMode> {
    let copied = !force_fallback && {
        let _lock = Lock::acquire(&t.lock, Mode::Shared, LOCK_TIMEOUT)?;
        t.exists() && {
            cow_copy(&t.dir, tmp)?;
            true
        }
    };
    let mode = if copied {
        // The template may have been made by another project (same repo id,
        // other URL spelling) or another bitgit binary path.
        template::set_remotes(tmp, cfg)?;
        template::fetch_local(tmp)?; // commits newer than the template
        CloneMode::Cow
    } else {
        template::clone_from_store(&t.store, &t.store_lock, tmp)?;
        template::configure(tmp, cfg)?;
        CloneMode::Hardlink
    };
    Git::new(tmp)
        .args(["checkout", "--quiet", "--no-track", "-B", branch, base_sha])
        .run()?;
    if track {
        // Config, not --track: origin/<branch> may be newer than base_sha.
        let key = |k: &str| format!("branch.{branch}.{k}");
        Git::new(tmp)
            .args(["config", &key("remote"), "origin"])
            .run()?;
        Git::new(tmp)
            .args(["config", &key("merge"), &format!("refs/heads/{branch}")])
            .run()?;
    }
    template::delete_local_branches(tmp, Some(branch))?;
    Ok(mode)
}

fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Copy-on-write copy of a whole directory tree, preserving modes and times.
fn cow_copy(src: &Path, dst: &Path) -> Result<()> {
    // macOS: one clonefile(2) of the directory clones the whole hierarchy in
    // the kernel: 0.35s for 50k files where `cp -cRp` takes 10s. Apple's man
    // page prefers copyfile(3) for directories; `cp -cRp` stays as fallback.
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
        if let (Ok(s), Ok(d)) = (c(src), c(dst)) {
            // SAFETY: both are valid NUL-terminated paths that outlive the call.
            if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
                return Ok(());
            }
            let _ = std::fs::remove_dir_all(dst); // partial clone, if any
        }
    }
    let mut cmd = Command::new("cp");
    if cfg!(target_os = "macos") {
        cmd.arg("-cRp");
    } else {
        cmd.args(["-a", "--reflink=always"]);
    }
    let out = cmd
        .arg(src)
        .arg(dst)
        .stdin(Stdio::null())
        .output()
        .context("cannot start cp")?;
    if out.status.success() {
        return Ok(());
    }
    Err(Error::new(
        format!(
            "copy-on-write copy {} -> {} failed: {}",
            src.display(),
            dst.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        DEFAULT_HINT,
    ))
}

/// Deletes `path` (a task directory or template): renames it to a sibling
/// `.trash-*` so it vanishes from its place atomically, then removes that
/// in a detached `bitgit rm-trash` process, so the caller does not wait for
/// a large tree. The trash's lock ([`trash_lock`] in `locks_dir`) is
/// taken before the rename and handed to that process, which holds it until
/// the tree is gone: `gc` and `doctor` leave a locked `.trash-*` alone, the
/// way they leave a `.tmp` under construction. If the process cannot be
/// started, deletes here. A missing `path` is not an error.
pub fn remove(path: &Path, locks_dir: &Path) -> Result<()> {
    match to_trash(path, locks_dir)? {
        Some(trash) => trash.delete(),
        None => Ok(()),
    }
}

/// A directory renamed to `.trash-*`, with its lock held: see [`remove`].
pub struct Trash {
    pub dir: PathBuf,
    lock: Lock,
}

/// The first half of [`remove`]: renames `path` to a `.trash-*` next to it,
/// holding its lock. `None` if `path` is missing.
pub fn to_trash(path: &Path, locks_dir: &Path) -> Result<Option<Trash>> {
    if !present(path)? {
        return Ok(None);
    }
    let parent = path
        .parent()
        .with_context(|| format!("{} has no parent", path.display()))?;
    // rename(2) may replace an empty directory, so a fresh unique empty dir
    // is the target. 12 random characters: the lock is named after them.
    let trash = tempfile::Builder::new()
        .prefix(TRASH_PREFIX)
        .rand_bytes(12)
        .tempdir_in(parent)
        .with_context(|| format!("cannot create trash dir in {}", parent.display()))?
        .keep();
    let lock_path = trash_lock(locks_dir, &trash).context("trash dir name")?;
    let lock = Lock::acquire(&lock_path, Mode::Exclusive, LOCK_TIMEOUT)?;
    let moved = std::fs::rename(path, &trash)
        .with_context(|| format!("cannot move {} to trash", path.display()));
    if moved.is_err() {
        let _ = std::fs::remove_dir(&trash);
        let _ = std::fs::remove_file(&lock_path);
    }
    moved?;
    Ok(Some(Trash { dir: trash, lock }))
}

impl Trash {
    /// The second half of [`remove`]: deletes in the background if it can.
    pub fn delete(self) -> Result<()> {
        if spawn_remover(&self.dir, &self.lock).is_ok() {
            return Ok(()); // dropping `lock` closes only our descriptor
        }
        self.delete_now()
    }

    /// Deletes it here and now, for a caller that needs the space back.
    pub fn delete_now(self) -> Result<()> {
        remove_tree(&self.dir)?;
        let _ = std::fs::remove_file(self.lock.path());
        Ok(())
    }

    /// Renames it back to `path` (best effort), for a caller that failed
    /// between [`to_trash`] and [`Trash::delete`].
    pub fn restore(self, path: &Path) {
        if std::fs::rename(&self.dir, path).is_ok() {
            let _ = std::fs::remove_file(self.lock.path());
        }
    }
}

const TRASH_PREFIX: &str = ".trash-";

/// `<locks_dir>/trash-<suffix>.lock` for `<dir>/.trash-<suffix>`; `None` if
/// `trash` is not named `.trash-*`. Named after the random suffix only, so
/// `gc` finds it from any spelling of the project path.
pub fn trash_lock(locks_dir: &Path, trash: &Path) -> Option<PathBuf> {
    let suffix = trash.file_name()?.to_str()?.strip_prefix(TRASH_PREFIX)?;
    (!suffix.is_empty() && !suffix.contains('/'))
        .then(|| locks_dir.join(format!("trash-{suffix}.lock")))
}

/// Starts `bitgit rm-trash <trash> <lock>` in its own session, with stdio on
/// /dev/null (a caller piping our output must not wait for it) and `lock`'s
/// descriptor inherited, so the lock stays held after we exit. Only when
/// this executable is bitgit: in unit tests it is the test harness.
fn spawn_remover(trash: &Path, lock: &Lock) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    if exe.file_name().is_none_or(|n| n != "bitgit") {
        return Err(std::io::Error::other("not the bitgit binary"));
    }
    let fd = lock.as_raw_fd();
    let mut cmd = Command::new(exe);
    cmd.arg("rm-trash")
        .arg(trash)
        .arg(lock.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid and fcntl are async-signal-safe; nothing else runs
    // between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 || libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().map(drop) // not waited for: it outlives us, init reaps it
}

/// `bitgit rm-trash`: the background half of [`remove`]. Deletes `trash`
/// only if it is a `.trash-*` directory whose lock is `lock` and is held
/// already (by the descriptor inherited from [`remove`]), then the lock file.
pub fn remove_trash(trash: &Path, lock: &Path) -> Result<()> {
    let expected = lock.parent().and_then(|d| trash_lock(d, trash));
    let is_dir = trash.symlink_metadata().is_ok_and(|m| m.is_dir());
    if !trash.is_absolute() || expected.as_deref() != Some(lock) || !is_dir {
        return Err(Error::new(
            format!("{} is not a bitgit trash directory", trash.display()),
            "internal command, run by bitgit done",
        ));
    }
    // A second descriptor of ours conflicts with the inherited one: getting
    // the lock means nobody handed it to us.
    if Lock::try_acquire(lock, Mode::Exclusive)?.is_some() {
        return Err(Error::new(
            format!("{} is not locked by the caller", trash.display()),
            "internal command, run by bitgit done",
        ));
    }
    if let Err(e) = remove_tree(trash) {
        // Nobody sees our stderr: leave the reason where doctor looks.
        let left = first_left(trash)
            .map(|p| format!(", e.g. {}", p.display()))
            .unwrap_or_default();
        let _ = std::fs::write(trash.join(FAILED), format!("{}{left}\n", e.reason));
        return Err(e);
    }
    let _ = std::fs::remove_file(lock);
    Ok(())
}

/// The file `bitgit rm-trash` leaves in a trash it could not delete, with
/// the reason; deleted with the trash.
const FAILED: &str = "bitgit-delete-failed";

/// Why the background delete of `trash` gave up, if it did.
pub fn delete_failure(trash: &Path) -> Option<String> {
    let text = std::fs::read_to_string(trash.join(FAILED)).ok()?;
    Some(text.trim_end().to_owned())
}

/// A path still in `dir` after a failed delete: what could not be deleted.
fn first_left(dir: &Path) -> Option<PathBuf> {
    let mut p = dir.to_owned();
    loop {
        let next = std::fs::read_dir(&p).ok()?.flatten().next()?.path();
        if !next.symlink_metadata().ok()?.is_dir() {
            return Some(next);
        }
        p = next;
    }
}

/// `remove_dir_all`, and if that fails (read-only directories such as a Go
/// module cache, mode 0555), make every directory owner-writable and retry.
/// A `path` that is already gone counts as removed: `gc` and `done` may
/// delete the same `.trash-*` at once, and whichever finishes second would
/// otherwise fail (std's `remove_dir_all` already ignores entries below
/// `path` vanishing meanwhile).
pub fn remove_tree(path: &Path) -> Result<()> {
    let gone = |r: std::io::Result<()>| {
        r.or_else(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(e),
        })
    };
    if gone(std::fs::remove_dir_all(path)).is_ok() {
        return Ok(());
    }
    make_dirs_writable(path);
    gone(std::fs::remove_dir_all(path))
        .with_context(|| format!("cannot delete {}", path.display()))?;
    Ok(())
}

/// Adds `u+rwx` to `path` and every directory below it, without following
/// symlinks. Best effort: errors surface in the retried removal.
fn make_dirs_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = path.symlink_metadata() else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mut perm = meta.permissions();
    perm.set_mode(perm.mode() | 0o700);
    let _ = std::fs::set_permissions(path, perm);
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            make_dirs_writable(&entry.path());
        }
    }
}

/// Removes leftovers in `dir` from interrupted runs: `*.tmp` staging dirs
/// and `.trash-*` dirs. Returns what was removed; a missing `dir` is empty.
/// For `bitgit gc`: call it only when no `run` / `done` is active in `dir`,
/// since an in-progress `.tmp` looks the same as a stale one.
pub fn clean_residue(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", dir.display()))?,
    };
    let mut removed = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.ends_with(".tmp") || name.starts_with(TRASH_PREFIX)) && entry.file_type()?.is_dir()
        {
            remove_tree(&entry.path())?;
            removed.push(entry.path());
        }
    }
    removed.sort();
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_check() {
        assert!(is_sha(&"a".repeat(40)));
        assert!(is_sha(&"0".repeat(64)));
        assert!(!is_sha("main"));
        assert!(!is_sha(&format!("-{}", "a".repeat(39))));
    }

    #[test]
    fn tmp_path_appends() {
        assert_eq!(tmp_path(Path::new("/a/b")), Path::new("/a/b.tmp"));
    }

    #[test]
    fn mode_serializes_as_manifest_strings() {
        assert_eq!(serde_json::to_string(&CloneMode::Cow).unwrap(), "\"cow\"");
        assert_eq!(CloneMode::Hardlink.to_string(), "hardlink");
    }
}
