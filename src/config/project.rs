//! The project manifest `.bitgit.toml`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Config, ConfigError, check_ref_name, check_repo_name};
use crate::gitx::{Git, GitError};
use crate::manifest::{TaskId, check_component, write_atomic};
use crate::repoid::{RepoId, RepoIdError};

pub const FILE_NAME: &str = ".bitgit.toml";
pub const DEFAULT_BRANCH_PREFIX: &str = "agent";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectManifest {
    pub project: ProjectInfo,
    #[serde(rename = "repo", default)]
    pub repos: Vec<RepoSpec>,
    #[serde(default)]
    pub task: TaskSettings,
    #[serde(default, skip_serializing_if = "PrSettings::is_empty")]
    pub pr: PrSettings,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectInfo {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSettings {
    #[serde(default = "default_prefix")]
    pub branch_prefix: String,
}

/// `[pr]`: how `done --pr` opens pull requests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrSettings {
    /// `title_prefix = { testing = "[WIP] " }`: put before the title of a new
    /// pull request; keyed by the task's `--ref` name or the PR's base branch.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub title_prefix: BTreeMap<String, String>,
}

impl PrSettings {
    fn is_empty(&self) -> bool {
        self.title_prefix.is_empty()
    }
}

fn default_prefix() -> String {
    DEFAULT_BRANCH_PREFIX.to_owned()
}

impl Default for TaskSettings {
    fn default() -> Self {
        TaskSettings {
            branch_prefix: default_prefix(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoSpec {
    /// Directory name inside the task workspace.
    pub name: String,
    pub url: String,
    /// `None`: the remote's default branch.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<GitRef>,
    /// Cone-mode directories. Empty = sparse checkout off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sparse: Vec<String>,
    /// Command run inside the template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
    /// `run --ref <name>` aliases for this repo, e.g. `{ testing =
    /// "staging" }`. A name not listed means the branch of that name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub refs: BTreeMap<String, GitRef>,
}

/// `ref = "main"`, `"sha:<hex>"` or `"tag:<name>"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum GitRef {
    Branch(String),
    Sha(String),
    Tag(String),
}

impl GitRef {
    pub fn parse(s: &str) -> Result<GitRef, String> {
        if let Some(sha) = s.strip_prefix("sha:") {
            if !(4..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("ref {s:?}: sha must be 4-64 hex digits"));
            }
            Ok(GitRef::Sha(sha.to_owned()))
        } else if let Some(tag) = s.strip_prefix("tag:") {
            check_ref_name(tag).map_err(|why| format!("ref {s:?}: tag name {why}"))?;
            Ok(GitRef::Tag(tag.to_owned()))
        } else {
            check_ref_name(s).map_err(|why| format!("ref {s:?}: branch name {why}"))?;
            Ok(GitRef::Branch(s.to_owned()))
        }
    }
}

impl fmt::Display for GitRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GitRef::Branch(b) => f.write_str(b),
            GitRef::Sha(s) => write!(f, "sha:{s}"),
            GitRef::Tag(t) => write!(f, "tag:{t}"),
        }
    }
}

impl TryFrom<String> for GitRef {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        GitRef::parse(&s)
    }
}

impl From<GitRef> for String {
    fn from(r: GitRef) -> String {
        r.to_string()
    }
}

impl RepoSpec {
    /// The global repo id: derived from `url`, then `[alias]` applied.
    pub fn repo_id(&self, config: &Config) -> Result<RepoId, RepoIdError> {
        config.resolve_id(&RepoId::from_url(&self.url)?)
    }

    /// What `run --ref <name>` means for this repo: its `refs` alias, or
    /// the branch `name` itself.
    pub fn ref_for(&self, name: &str) -> Result<GitRef, String> {
        match self.refs.get(name) {
            Some(r) => Ok(r.clone()),
            None => GitRef::parse(name),
        }
    }

    /// Template variant: `None` when neither `sparse` nor `setup` is
    /// set, else the first 8 hex digits of the sha256 of their normalized
    /// form. Normalization: sparse entries trimmed of surrounding whitespace
    /// and trailing `/`, sorted, deduplicated; setup trimmed.
    pub fn template_variant(&self) -> Option<String> {
        let mut sparse: Vec<&str> = self
            .sparse
            .iter()
            .map(|s| s.trim().trim_end_matches('/'))
            .collect();
        sparse.sort_unstable();
        sparse.dedup();
        let setup = self
            .setup
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if sparse.is_empty() && setup.is_none() {
            return None;
        }
        // JSON encoding keeps the input unambiguous (no separator collisions).
        let canon = serde_json::json!({ "sparse": sparse, "setup": setup }).to_string();
        let digest = Sha256::digest(canon.as_bytes());
        Some(digest[..4].iter().map(|b| format!("{b:02x}")).collect())
    }
}

impl ProjectManifest {
    /// A manifest with default `[task]` settings.
    pub fn new(name: impl Into<String>, repos: Vec<RepoSpec>) -> Self {
        ProjectManifest {
            project: ProjectInfo { name: name.into() },
            repos,
            task: TaskSettings::default(),
            pr: PrSettings::default(),
        }
    }

    /// Reads and validates `<root>/.bitgit.toml`.
    pub fn load(root: &Path) -> Result<Self, ConfigError> {
        let path = root.join(FILE_NAME);
        let text = fs::read_to_string(&path).map_err(ConfigError::io(&path))?;
        Self::parse_at(&text, &path)
    }

    /// Parses and validates manifest text (errors name `.bitgit.toml`).
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        Self::parse_at(text, Path::new(FILE_NAME))
    }

    fn parse_at(text: &str, path: &Path) -> Result<Self, ConfigError> {
        let m: ProjectManifest =
            toml::from_str(text).map_err(|e| ConfigError::invalid(path, e.to_string()))?;
        m.validate()
            .map_err(|msg| ConfigError::invalid(path, msg))?;
        Ok(m)
    }

    /// Checks every rule that serde does not: names, urls, branch prefix.
    pub fn validate(&self) -> Result<(), String> {
        if self.project.name.trim().is_empty() {
            return Err("project.name must not be empty".into());
        }
        let mut names = BTreeSet::new();
        for r in &self.repos {
            check_repo_name(&r.name).map_err(|why| format!("repo name {:?}: {why}", r.name))?;
            if !names.insert(r.name.as_str()) {
                return Err(format!("duplicate repo name {:?}", r.name));
            }
            RepoId::from_url(&r.url).map_err(|e| format!("repo {:?}: {e}", r.name))?;
            for name in r.refs.keys() {
                check_ref_name(name)
                    .map_err(|why| format!("repo {:?}: refs key {name:?} {why}", r.name))?;
            }
        }
        for name in self.pr.title_prefix.keys() {
            check_ref_name(name).map_err(|why| format!("pr.title_prefix key {name:?} {why}"))?;
        }
        for seg in self.task.branch_prefix.split('/') {
            check_component(seg).map_err(|why| {
                format!("task.branch_prefix {:?}: {why}", self.task.branch_prefix)
            })?;
        }
        Ok(())
    }

    /// `<branch_prefix>/<task>`, e.g. `agent/PROJ-123`.
    pub fn branch_for(&self, task: &TaskId) -> String {
        format!("{}/{task}", self.task.branch_prefix)
    }

    pub fn repo(&self, name: &str) -> Option<&RepoSpec> {
        self.repos.iter().find(|r| r.name == name)
    }

    pub fn to_toml(&self) -> Result<String, toml::ser::Error> {
        toml::to_string(self)
    }

    /// Validates, then writes `<root>/.bitgit.toml` atomically.
    pub fn save(&self, root: &Path) -> Result<(), ConfigError> {
        let path = root.join(FILE_NAME);
        self.validate()
            .map_err(|msg| ConfigError::invalid(&path, msg))?;
        let text = self
            .to_toml()
            .map_err(|e| ConfigError::invalid(&path, e.to_string()))?;
        write_atomic(&path, |w| w.write_all(text.as_bytes())).map_err(ConfigError::io(&path))
    }
}

/// Walks up from `start` (canonicalized first) to the nearest directory
/// containing `.bitgit.toml`. `Ok(None)` if there is none.
pub fn find_project_root(start: &Path) -> io::Result<Option<PathBuf>> {
    let start = fs::canonicalize(start)?;
    Ok(start
        .ancestors()
        .find(|d| d.join(FILE_NAME).is_file())
        .map(Path::to_path_buf))
}

/// A git repository found directly under a project directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedRepo {
    /// The directory name.
    pub name: String,
    pub path: PathBuf,
    /// `git remote get-url origin`; `None` if there is no `origin`.
    pub origin_url: Option<String>,
}

/// Lists direct subdirectories of `dir` that are clones (have a `.git`
/// directory), sorted by name. Linked worktrees and other gitfile checkouts
/// (`.git` is a file) are skipped: they share their main clone's refs, which
/// is the one to list and seed from. Hidden directories (`.agents`, ...) and
/// names that are not valid UTF-8 are skipped too.
pub fn scan_repos(dir: &Path) -> Result<Vec<ScannedRepo>, ConfigError> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).map_err(ConfigError::io(dir))? {
        let entry = entry.map_err(ConfigError::io(dir))?;
        let path = entry.path();
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') || !path.is_dir() || !path.join(".git").is_dir() {
            continue;
        }
        let origin_url = match Git::new(&path).args(["remote", "get-url", "origin"]).read() {
            Ok(url) => Some(url),
            Err(GitError::Failed { .. }) => None,
            Err(e) => return Err(e.into()),
        };
        out.push(ScannedRepo {
            name,
            path,
            origin_url,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}
