//! Task manifest bitgit-task.json, atomic writes, archive.
//!
//! A task lives at `<project>/.agents/<task>/` and its machine-written state
//! at `<project>/.agents/<task>/bitgit-task.json`. Locks live under
//! `<BITGIT_HOME>/locks/`, never inside the task directory, because `done`
//! renames and deletes that directory while holding the task lock.

use std::fmt;
use std::fs;
use std::io::{self, BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Local, SubsecRound};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::lock::{Lock, LockError, Mode};
use crate::paths::Paths;
use crate::repoid::RepoId;

/// The manifest format version this build reads and writes.
pub const VERSION: u32 = 2;
/// File name of the task manifest inside the task directory.
pub const FILE_NAME: &str = "bitgit-task.json";
/// Directory under the project root that holds task workspaces.
pub const AGENTS_DIR: &str = ".agents";
/// Prefix of [`write_atomic`]'s temp file, next to the file it replaces.
pub const TEMP_PREFIX: &str = ".bitgit-tmp-";
/// What macOS Finder leaves in a directory it showed: not work, it goes
/// with the task (and only this name; editors' directories still count).
pub const FINDER_FILE: &str = ".DS_Store";

/// How long a manifest read-modify-write waits for another writer.
const UPDATE_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{}: manifest version {found} is newer than this bitgit supports ({VERSION}); upgrade bitgit", path.display())]
    TooNew { path: PathBuf, found: u64 },
    #[error("{}: invalid task manifest: {message}", path.display())]
    Invalid { path: PathBuf, message: String },
    #[error("task {task} has no repo named {name:?}")]
    NoSuchRepo { task: TaskId, name: String },
    #[error(transparent)]
    Lock(#[from] LockError),
}

// ---------------------------------------------------------------------------
// Task id

/// A validated task id, safe as a directory name and as the last component
/// of a branch name (`agent/<task>`).
///
/// Allowed: 1-100 ASCII letters, digits, `-`, `_`, `.`; starts with a letter
/// or digit; no `..`; does not end with `.` or `.lock`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TaskId(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid task id {id:?}: {why}")]
pub struct TaskIdError {
    pub id: String,
    pub why: &'static str,
}

impl TaskId {
    pub fn parse(id: &str) -> Result<TaskId, TaskIdError> {
        check_component(id).map_err(|why| TaskIdError {
            id: id.to_owned(),
            why,
        })?;
        Ok(TaskId(id.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One path/refname component under the task-id rules. Also used for each
/// `/`-separated segment of `[task] branch_prefix`.
pub fn check_component(s: &str) -> Result<(), &'static str> {
    if s.is_empty() {
        return Err("empty");
    }
    if s.len() > 100 {
        return Err("longer than 100 characters");
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err("only ASCII letters, digits, '-', '_' and '.' are allowed");
    }
    if !s.as_bytes()[0].is_ascii_alphanumeric() {
        return Err("must start with a letter or digit");
    }
    if s.contains("..") {
        return Err("must not contain '..'");
    }
    if s.ends_with('.') || s.ends_with(".lock") {
        return Err("must not end with '.' or '.lock'");
    }
    Ok(())
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for TaskId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TaskId {
    type Error = TaskIdError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        TaskId::parse(&s)
    }
}

impl From<TaskId> for String {
    fn from(id: TaskId) -> String {
        id.0
    }
}

// ---------------------------------------------------------------------------
// Manifest data

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskManifest {
    pub version: u32,
    pub task: TaskId,
    pub project: PathBuf,
    pub created_at: DateTime<FixedOffset>,
    pub state: TaskState,
    /// `run --ref <name>`, applied to every repo of the task (repos added
    /// later included). Absent in manifests written before it existed.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    pub repos: Vec<RepoEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Active,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoEntry {
    pub name: String,
    pub id: RepoId,
    pub url: String,
    pub path: PathBuf,
    /// `null` until `run` resolves the ref in the Store.
    #[serde(deserialize_with = "required_nullable")]
    pub base_sha: Option<String>,
    pub branch: String,
    /// The ref `base_sha` was resolved from when one was chosen (`--ref`
    /// after aliases, or `.bitgit.toml` `ref`); `None` = default branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    /// Set when `run` found `branch` on origin and started from it instead
    /// of `base_sha`: the sha of `origin/<branch>` it started at. `done
    /// --push` may then fast-forward that branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<String>,
    pub sparse: Vec<String>,
    /// `null` until the clone is made.
    #[serde(deserialize_with = "required_nullable")]
    pub mode: Option<CloneMode>,
    pub state: RepoState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoState {
    Pending,
    Ready,
}

/// `cow`: copied from a template (main path); `hardlink`: `clone --local`
/// fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloneMode {
    Cow,
    Hardlink,
}

/// A custom `deserialize_with` makes serde treat the field as required, so a
/// missing `base_sha` / `mode` is an error while an explicit `null` is not.
fn required_nullable<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d)
}

impl TaskManifest {
    /// A new active manifest with no repos, `created_at` = now (local time).
    pub fn new(task: TaskId, project: impl Into<PathBuf>) -> Self {
        TaskManifest {
            version: VERSION,
            task,
            project: project.into(),
            created_at: Local::now().fixed_offset().trunc_subsecs(0),
            state: TaskState::Active,
            git_ref: None,
            repos: Vec::new(),
        }
    }

    pub fn repo(&self, name: &str) -> Option<&RepoEntry> {
        self.repos.iter().find(|r| r.name == name)
    }

    pub fn repo_mut(&mut self, name: &str) -> Option<&mut RepoEntry> {
        self.repos.iter_mut().find(|r| r.name == name)
    }

    /// Parses manifest JSON. `path` is only used in error messages.
    pub fn parse(text: &str, path: &Path) -> Result<Self, ManifestError> {
        let invalid = |message: String| ManifestError::Invalid {
            path: path.to_owned(),
            message,
        };
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| invalid(e.to_string()))?;
        // Check the version before the shape: a newer format may differ anywhere.
        match value.get("version").map(|v| v.as_u64()) {
            None => return Err(invalid("missing field `version`".into())),
            Some(None) => return Err(invalid("`version` is not a number".into())),
            Some(Some(v)) if v > VERSION as u64 => {
                return Err(ManifestError::TooNew {
                    path: path.to_owned(),
                    found: v,
                });
            }
            Some(Some(v)) if v < VERSION as u64 => {
                return Err(invalid(format!("unsupported old version {v}")));
            }
            Some(Some(_)) => {}
        }
        let m: TaskManifest = serde_json::from_value(value).map_err(|e| invalid(e.to_string()))?;
        let mut names = std::collections::BTreeSet::new();
        for r in &m.repos {
            crate::config::check_repo_name(&r.name)
                .map_err(|why| invalid(format!("repo name {:?}: {why}", r.name)))?;
            if !names.insert(r.name.as_str()) {
                return Err(invalid(format!("duplicate repo name {:?}", r.name)));
            }
        }
        Ok(m)
    }

    /// Reads a manifest file, its paths pointed at where it was read from
    /// (see [`TaskManifest::relocate`]).
    pub fn load(path: &Path) -> Result<Self, ManifestError> {
        let text = fs::read_to_string(path).map_err(|source| ManifestError::Io {
            path: path.to_owned(),
            source,
        })?;
        let mut m = Self::parse(&text, path)?;
        m.relocate(path.parent().unwrap_or(Path::new("")));
        Ok(m)
    }

    /// Points the repo paths at `<dir>/<repo name>` and the project at the
    /// directory holding `.agents`, `dir` being the manifest's directory.
    /// The stored absolute paths still name the old place after a project
    /// is moved or copied: checked there, done would check one clone and
    /// delete another, or touch the original project.
    pub fn relocate(&mut self, dir: &Path) {
        for r in &mut self.repos {
            r.path = dir.join(&r.name);
        }
        let agents = dir
            .parent()
            .filter(|a| a.file_name() == Some(AGENTS_DIR.as_ref()));
        if let Some(project) = agents.and_then(Path::parent) {
            self.project = project.to_owned();
        }
    }

    /// Writes the manifest atomically (temp file + rename), pretty-printed.
    pub fn save(&self, path: &Path) -> Result<(), ManifestError> {
        write_atomic(path, |w| {
            serde_json::to_writer_pretty(&mut *w, self)?;
            w.write_all(b"\n")
        })
        .map_err(|source| ManifestError::Io {
            path: path.to_owned(),
            source,
        })
    }
}

// ---------------------------------------------------------------------------
// Task handle: paths, locks, read-modify-write, archive

/// One task of one project. All methods take the project root as given:
/// pass the canonical root (as returned by `config::find_project_root`), so
/// that every process derives the same lock and archive names.
#[derive(Debug, Clone)]
pub struct Task {
    paths: Paths,
    project: PathBuf,
    id: TaskId,
}

impl Task {
    pub fn new(paths: &Paths, project_root: impl Into<PathBuf>, id: TaskId) -> Self {
        Task {
            paths: paths.clone(),
            project: project_root.into(),
            id,
        }
    }

    pub fn id(&self) -> &TaskId {
        &self.id
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    /// `<project>/.agents/<task>`: the task workspace root (the agent's cwd).
    pub fn dir(&self) -> PathBuf {
        self.project.join(AGENTS_DIR).join(self.id.as_str())
    }

    /// `<project>/.agents/<task>/bitgit-task.json`
    pub fn manifest_path(&self) -> PathBuf {
        self.dir().join(FILE_NAME)
    }

    /// `<project-dir-name>-<hash8 of project path>-<task>`: unique per
    /// (project, task), readable, a single path component.
    pub fn key(&self) -> String {
        let digest = Sha256::digest(self.project.as_os_str().as_bytes());
        let hash: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
        let base: String = self
            .project
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        format!("{base}-{hash}-{}", self.id)
    }

    /// `locks/task-<key>.lock`: held exclusively by `run` and `done`.
    pub fn lock_path(&self) -> PathBuf {
        self.paths
            .locks_dir()
            .join(format!("task-{}.lock", self.key()))
    }

    /// Takes the task's exclusive `run`/`done` lock.
    pub fn lock(&self, timeout: Duration) -> Result<Lock, LockError> {
        Lock::acquire(self.lock_path(), Mode::Exclusive, timeout)
    }

    /// `locks/task-<key>.manifest.lock`: serializes manifest read-modify-write.
    /// Separate from the task lock so that a `run` holding the task lock can
    /// update repos from several threads.
    fn update_lock(&self) -> Result<Lock, LockError> {
        let path = self
            .paths
            .locks_dir()
            .join(format!("task-{}.manifest.lock", self.key()));
        Lock::acquire(path, Mode::Exclusive, UPDATE_LOCK_TIMEOUT)
    }

    /// The manifest, or `None` if the task has none yet.
    pub fn load(&self) -> Result<Option<TaskManifest>, ManifestError> {
        let path = self.manifest_path();
        match TaskManifest::load(&path) {
            Err(ManifestError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                Ok(None)
            }
            other => other.map(Some),
        }
    }

    /// Writes the whole manifest (atomically, under the update lock),
    /// creating the task directory if needed.
    pub fn save(&self, m: &TaskManifest) -> Result<(), ManifestError> {
        let _guard = self.update_lock()?;
        let dir = self.dir();
        fs::create_dir_all(&dir).map_err(|source| ManifestError::Io { path: dir, source })?;
        m.save(&self.manifest_path())
    }

    /// Read-modify-write of an existing manifest under the update lock.
    /// Returns the manifest as written.
    pub fn update(
        &self,
        f: impl FnOnce(&mut TaskManifest) -> Result<(), ManifestError>,
    ) -> Result<TaskManifest, ManifestError> {
        let _guard = self.update_lock()?;
        let path = self.manifest_path();
        let mut m = TaskManifest::load(&path)?;
        f(&mut m)?;
        m.save(&path)?;
        Ok(m)
    }

    /// Updates one repo entry (e.g. fill `base_sha`/`mode`, set `state`).
    pub fn update_repo(
        &self,
        name: &str,
        f: impl FnOnce(&mut RepoEntry),
    ) -> Result<TaskManifest, ManifestError> {
        self.update(|m| {
            let task = m.task.clone();
            let entry = m.repo_mut(name).ok_or_else(|| ManifestError::NoSuchRepo {
                task,
                name: name.to_owned(),
            })?;
            f(entry);
            Ok(())
        })
    }

    pub fn set_repo_state(
        &self,
        name: &str,
        state: RepoState,
    ) -> Result<TaskManifest, ManifestError> {
        self.update_repo(name, |r| r.state = state)
    }

    /// Moves the manifest to `archive/<key>-<YYYYmmddTHHMMSS>[-N].json` and
    /// returns the new path. Never overwrites an earlier archive (the same
    /// task id may be run and finished again later).
    pub fn archive(&self) -> Result<PathBuf, ManifestError> {
        self.archive_from(&self.manifest_path())
    }

    /// [`Task::archive`] of the manifest at `src`: the task directory may
    /// already be renamed to a `.trash-*` (`done`, `gc`).
    pub fn archive_from(&self, src: &Path) -> Result<PathBuf, ManifestError> {
        // hard_link fails if dst exists: an atomic "rename without clobber".
        let dst = self.archive_with(src, |dst| fs::hard_link(src, dst))?;
        fs::remove_file(src).map_err(|source| ManifestError::Io {
            path: src.to_owned(),
            source,
        })?;
        Ok(dst)
    }

    /// [`Task::archive`] of a manifest's `bytes`, read before its task
    /// directory was deleted (`done` on a full disk).
    pub fn archive_bytes(&self, bytes: &[u8]) -> Result<PathBuf, ManifestError> {
        self.archive_with(Path::new("(manifest in memory)"), |dst| {
            let mut f = fs::File::options().write(true).create_new(true).open(dst)?;
            f.write_all(bytes)
                .and_then(|()| f.sync_all())
                .inspect_err(|_| {
                    let _ = fs::remove_file(dst);
                })
        })
    }

    /// Puts the archive at the first free `archive/<key>-<time>[-N].json`
    /// with `put`, which fails with AlreadyExists when the name is taken.
    fn archive_with(
        &self,
        src: &Path,
        put: impl Fn(&Path) -> io::Result<()>,
    ) -> Result<PathBuf, ManifestError> {
        let _guard = self.update_lock()?;
        let dir = self.paths.archive_dir();
        let io_err = |path: &Path| {
            let path = path.to_owned();
            move |source| ManifestError::Io { path, source }
        };
        fs::create_dir_all(&dir).map_err(io_err(&dir))?;
        let stem = format!("{}-{}", self.key(), Local::now().format("%Y%m%dT%H%M%S"));
        for n in 1.. {
            let name = if n == 1 {
                format!("{stem}.json")
            } else {
                format!("{stem}-{n}.json")
            };
            let dst = dir.join(name);
            match put(&dst) {
                Ok(()) => return Ok(dst),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_err(src)(e)),
            }
        }
        unreachable!()
    }
}

// ---------------------------------------------------------------------------
// Atomic write

/// Writes a file atomically: `write` fills a temp file in the same
/// directory, which is fsynced and renamed over `path`. If `write` fails,
/// `path` is untouched and the temp file is removed. New files get mode
/// 0666 minus umask, like any other file.
pub fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let tmp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .permissions(fs::Permissions::from_mode(0o666))
        .tempfile_in(dir)?;
    let mut w = BufWriter::new(tmp);
    write(&mut w)?;
    let tmp = w.into_inner().map_err(|e| e.into_error())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    // Make the rename itself durable.
    fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_id_rules() {
        for ok in ["PROJ-123", "a", "fix_1.2", "x".repeat(100).as_str()] {
            TaskId::parse(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for bad in [
            "",
            "a/b",
            "a\\b",
            "..",
            "a..b",
            ".hidden",
            "-rf",
            "_x",
            "has space",
            "tab\t",
            "a~1",
            "a^1",
            "a:b",
            "a?",
            "a*",
            "a[",
            "a@{1}",
            "end.",
            "x.lock",
            "中文",
            &"x".repeat(101),
        ] {
            assert!(TaskId::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn task_id_serde_validates() {
        let err = serde_json::from_str::<TaskId>("\"../x\"").unwrap_err();
        assert!(err.to_string().contains("invalid task id"), "{err}");
    }

    #[test]
    fn key_distinguishes_projects_with_same_name() {
        let p = Paths::new("/h");
        let id = TaskId::parse("T-1").unwrap();
        let a = Task::new(&p, "/w/a/proj", id.clone());
        let b = Task::new(&p, "/w/b/proj", id);
        assert_ne!(a.key(), b.key());
        assert!(a.key().starts_with("proj-") && a.key().ends_with("-T-1"));
        assert_eq!(a.dir(), Path::new("/w/a/proj/.agents/T-1"));
        assert_eq!(
            a.manifest_path(),
            Path::new("/w/a/proj/.agents/T-1/bitgit-task.json")
        );
    }

    #[test]
    fn key_sanitizes_odd_project_names() {
        let t = Task::new(
            &Paths::new("/h"),
            "/w/my proj!",
            TaskId::parse("T").unwrap(),
        );
        assert!(t.key().starts_with("my_proj_-"), "{}", t.key());
    }
}
