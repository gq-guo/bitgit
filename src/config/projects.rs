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

/// Drops roots whose directory no longer exists; returns the dropped ones.
pub fn prune(paths: &Paths) -> Result<Vec<PathBuf>, ConfigError> {
    let _guard = lock(paths)?;
    let file = paths.projects_file();
    let (keep, gone): (Vec<_>, Vec<_>) = read(&file)?.into_iter().partition(|p| p.is_dir());
    if !gone.is_empty() {
        write(&file, keep)?;
    }
    Ok(gone)
}
