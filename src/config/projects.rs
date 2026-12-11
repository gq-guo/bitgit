//! Registry of known project roots, `~/.bitgit/projects.json`,
//! scanned by `status` and `gc`.
//!
//! Format: `{"version": 1, "projects": ["/abs/root", ...]}`, sorted, unique.
//! Every read-modify-write holds `locks/projects.lock` and replaces the file
//! atomically, so concurrent registrations never lose an entry. A file that
//! is not valid JSON reads as empty and is rewritten by the next register.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::ConfigError;
use crate::lock::{Lock, Mode};
use crate::manifest::write_atomic;
use crate::paths::Paths;

const VERSION: u32 = 1;
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectsFile {
    version: u32,
    projects: Vec<PathBuf>,
}

fn lock(paths: &Paths) -> Result<Lock, ConfigError> {
    Ok(Lock::acquire(
        paths.locks_dir().join("projects.lock"),
        Mode::Exclusive,
        LOCK_TIMEOUT,
    )?)
}

fn read(path: &Path) -> Result<Vec<PathBuf>, ConfigError> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(ConfigError::io(path)(e)),
    };
    // Only a cache of known roots (each `run` registers its project again),
    // so a damaged file is dropped, like fsprobe.json and update.json.
    let f: ProjectsFile = match serde_json::from_str(&text) {
        Ok(f) => f,
        Err(e) => {
            crate::diag::warn(format!(
                "{} is damaged ({e}); treating it as empty, the next bitgit run rewrites it",
                path.display()
            ));
            return Ok(Vec::new());
        }
    };
    if f.version != VERSION {
        return Err(ConfigError::invalid(
            path,
            format!("unsupported version {} (expected {VERSION})", f.version),
        ));
    }
    Ok(f.projects)
}

fn write(path: &Path, mut projects: Vec<PathBuf>) -> Result<(), ConfigError> {
    projects.sort();
    projects.dedup();
    let f = ProjectsFile {
        version: VERSION,
        projects,
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(ConfigError::io(dir))?;
    }
    write_atomic(path, |w| {
        serde_json::to_writer_pretty(&mut *w, &f)?;
        w.write_all(b"\n")
    })
    .map_err(ConfigError::io(path))
}

/// Registers a project root (canonicalized; it must exist). Returns `true`
/// if it was not registered before.
pub fn register(paths: &Paths, root: &Path) -> Result<bool, ConfigError> {
    let root = fs::canonicalize(root).map_err(ConfigError::io(root))?;
    let _guard = lock(paths)?;
    let file = paths.projects_file();
    let mut projects = read(&file)?;
    if projects.contains(&root) {
        return Ok(false);
    }
    projects.push(root);
    write(&file, projects)?;
    Ok(true)
}

/// All registered roots, sorted. Missing file = none.
pub fn list(paths: &Paths) -> Result<Vec<PathBuf>, ConfigError> {
    read(&paths.projects_file())
}

/// What [`prune`] did with the registered roots.
#[derive(Debug, Default, PartialEq)]
pub struct Pruned {
    /// Unregistered: the directory is surely gone.
    pub gone: Vec<PathBuf>,
    /// Kept registered although they cannot be reached now, with the reason.
    pub unreachable: Vec<(PathBuf, String)>,
}

/// Where removable volumes are mounted, and whether they go one level
/// down, in a directory per user (`/media/<user>/<volume>`). A missing
/// project under one of them whose volume is not mounted stays registered.
#[cfg(target_os = "macos")]
const MOUNT_ROOTS: &[(&str, bool)] = &[("/Volumes", false)];
#[cfg(not(target_os = "macos"))]
const MOUNT_ROOTS: &[(&str, bool)] = &[("/media", true), ("/run/media", true), ("/mnt", false)];

fn mount_roots() -> Vec<(&'static Path, bool)> {
    MOUNT_ROOTS
        .iter()
        .map(|&(r, u)| (Path::new(r), u))
        .collect()
}

/// Drops roots whose directory is surely gone. A root that cannot be
/// checked (permissions) or whose volume is not mounted stays.
pub fn prune(paths: &Paths) -> Result<Pruned, ConfigError> {
    let _guard = lock(paths)?;
    let file = paths.projects_file();
    let mut keep = Vec::new();
    let mut out = Pruned::default();
    for p in read(&file)? {
        if p.is_dir() {
            keep.push(p);
        } else if let Some(why) = unreachable(&p) {
            out.unreachable.push((p.clone(), why));
            keep.push(p);
        } else {
            out.gone.push(p);
        }
    }
    if !out.gone.is_empty() {
        write(&file, keep)?;
    }
    Ok(out)
}

/// Why the project root `p`, missing or unreadable, stays registered;
/// `None` when it is there or surely gone.
pub fn unreachable(p: &Path) -> Option<String> {
    match reach(p, &mount_roots()) {
        Reach::Unreachable(why) => Some(why),
        Reach::Here | Reach::Gone => None,
    }
}

#[derive(Debug, PartialEq)]
enum Reach {
    Here,
    Gone,
    Unreachable(String),
}

/// Whether the project directory `p` is there, surely gone, or cannot be
/// reached now. Only NotFound is gone, and not under one of `mount_roots`
/// where its nearest existing ancestor looks like an unmounted volume's
/// place (see [`unmounted_at`]).
fn reach(p: &Path, mount_roots: &[(&Path, bool)]) -> Reach {
    let not_found = match fs::metadata(p) {
        Ok(m) if m.is_dir() => return Reach::Here,
        Ok(_) => return Reach::Gone, // a file in its place
        Err(e) if e.kind() == io::ErrorKind::NotFound => e,
        Err(e) => return Reach::Unreachable(format!("cannot check it: {e}")),
    };
    let Some(&(root, per_user)) = mount_roots.iter().find(|(r, _)| p.starts_with(r)) else {
        return Reach::Gone;
    };
    let mut dir = p.parent();
    while let Some(d) = dir {
        match fs::metadata(d) {
            Ok(m) => {
                return match unmounted_at(d, &m, root, per_user) {
                    true => Reach::Unreachable(format!(
                        "its volume under {} is not mounted ({not_found})",
                        root.display()
                    )),
                    false => Reach::Gone,
                };
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => dir = d.parent(),
            Err(e) => return Reach::Unreachable(format!("cannot check it: {e}")),
        }
    }
    Reach::Gone
}

/// Whether `d`, the nearest existing ancestor of a missing project under
/// the mount root `root`, is where a volume that is not mounted would be:
/// the root itself or above it (macOS removes `/Volumes/<name>`), the
/// per-user level (`/media/<user>`), or an empty directory on the root's
/// own device (the mount point Linux leaves). Anything else, a directory
/// with content or an empty mounted volume, means the project was deleted.
fn unmounted_at(d: &Path, m: &fs::Metadata, root: &Path, per_user: bool) -> bool {
    use std::os::unix::fs::MetadataExt;
    if d == root || !d.starts_with(root) || (per_user && d.parent() == Some(root)) {
        return true;
    }
    let empty = fs::read_dir(d).is_ok_and(|mut e| e.next().is_none());
    empty && fs::metadata(root).is_ok_and(|r| r.dev() == m.dev())
}

#[cfg(test)]
mod tests {
    use super::{Reach, reach};
    use crate::gitx::testutil::TestDir;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_a_project_surely_gone_is_unregistered() {
        let tmp = TestDir::new();
        let vols = tmp.path().join("Volumes");
        let media = tmp.path().join("media");
        fs::create_dir_all(vols.join("Mounted/here")).unwrap();
        fs::create_dir_all(vols.join("Empty")).unwrap();
        fs::create_dir_all(media.join("u/Other/x")).unwrap();
        let run_media = tmp.path().join("run/media"); // missing
        let roots = [
            (vols.as_path(), false),
            (media.as_path(), true),
            (run_media.as_path(), true),
        ];

        assert_eq!(reach(&vols.join("Mounted/here"), &roots), Reach::Here);
        // Not under a mount root: gone.
        assert_eq!(reach(&tmp.path().join("deleted/proj"), &roots), Reach::Gone);
        // A directory with content under the root: the project was deleted.
        assert_eq!(reach(&vols.join("Mounted/gone"), &roots), Reach::Gone);
        // Its volume is not mounted: the mount point is gone too (macOS),
        // an empty mount point is left (Linux), the per-user level is left
        // (with another volume mounted in it), or the root is missing.
        for p in [
            vols.join("Ext/proj"),
            vols.join("Empty/proj"),
            media.join("u/Vol/proj"),
            media.join("gone-user/Vol/proj"),
            run_media.join("u/Vol/proj"),
        ] {
            let r = reach(&p, &roots);
            assert!(
                matches!(&r, Reach::Unreachable(w) if w.contains("is not mounted")),
                "{}: {r:?}",
                p.display()
            );
        }
        // A file in its place: the directory is gone.
        fs::write(tmp.path().join("file"), "x").unwrap();
        assert_eq!(reach(&tmp.path().join("file"), &roots), Reach::Gone);

        // Cannot be checked: kept.
        let locked = tmp.path().join("locked");
        fs::create_dir_all(locked.join("proj")).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let r = reach(&locked.join("proj"), &roots);
        let enforced = fs::read_dir(&locked).is_err();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if !enforced {
            eprintln!("skipping: permissions are not enforced (running as root?)");
            return;
        }
        assert!(
            matches!(&r, Reach::Unreachable(w) if w.starts_with("cannot check it: ")),
            "{r:?}"
        );
    }
}
