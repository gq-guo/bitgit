//! Global config.toml and project .bitgit.toml parsing, aliases, projects.json.
//!
//! - [`Config`]: `~/.bitgit/config.toml`, human-written. Missing file = defaults.
//! - [`project`]: the project manifest `.bitgit.toml`.
//! - [`projects`]: the registry of known project roots, `projects.json`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::gitx::GitError;
use crate::lock::LockError;
use crate::paths::Paths;
use crate::repoid::{RepoId, RepoIdError};

pub mod project;
pub mod projects;

pub use project::{GitRef, ProjectManifest, RepoSpec, ScannedRepo, find_project_root, scan_repos};

pub const DEFAULT_TTL: Duration = Duration::from_secs(30);
pub const DEFAULT_TEMPLATE_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// Long enough for the first clone of a very large repository.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(3600);
/// A refresh fetches only what is new since the last one: even a busy
/// week of a large repository arrives in a few minutes. Short enough that a
/// hung remote does not hold the Store (and that `run`) for an hour.
pub const DEFAULT_REFRESH_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// Syntax errors, unknown fields and failed validation. `message` names
    /// the offending field.
    #[error("{}: {message}", path.display())]
    Invalid { path: PathBuf, message: String },
    #[error(transparent)]
    RepoId(#[from] RepoIdError),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Lock(#[from] LockError),
}

impl ConfigError {
    pub(crate) fn invalid(path: &Path, message: impl Into<String>) -> Self {
        ConfigError::Invalid {
            path: path.to_owned(),
            message: message.into(),
        }
    }

    pub(crate) fn io(path: &Path) -> impl FnOnce(io::Error) -> Self {
        let path = path.to_owned();
        move |source| ConfigError::Io { path, source }
    }
}

/// The global config (`config.toml`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// `[freshness] ttl`: how long a Store fetch stays fresh.
    pub freshness_ttl: Duration,
    /// `[freshness] fetch_timeout`: the first clone of a Store (its fetch
    /// and `ls-remote`) still running after this is killed.
    pub fetch_timeout: Duration,
    /// `[freshness] refresh_timeout`: the same for the fetch of a refresh.
    /// Unset, it is `fetch_timeout` when that is set (what it meant before
    /// the two were split), else [`DEFAULT_REFRESH_TIMEOUT`].
    pub refresh_timeout: Duration,
    /// `[template] max_age`: when `run` refreshes a template.
    pub template_max_age: Duration,
    /// `[alias]`: old repo id → new repo id. Validated, acyclic.
    pub aliases: BTreeMap<String, String>,
    /// `[repo."<id>"]` sections.
    pub repos: BTreeMap<RepoId, RepoConfig>,
    /// `[update] check`: `false` turns the background update check off.
    pub update_check: bool,
    /// `[update] url`: the repository whose `v*` tags are releases.
    pub update_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoConfig {
    /// `fetch = ["main", "release/*"]`: branch patterns the Store fetches.
    /// `None` = all heads and tags (the default).
    pub fetch: Option<Vec<String>>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            freshness_ttl: DEFAULT_TTL,
            fetch_timeout: DEFAULT_FETCH_TIMEOUT,
            refresh_timeout: DEFAULT_REFRESH_TIMEOUT,
            template_max_age: DEFAULT_TEMPLATE_MAX_AGE,
            aliases: BTreeMap::new(),
            repos: BTreeMap::new(),
            update_check: true,
            update_url: None,
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawConfig {
    freshness: RawFreshness,
    template: RawTemplate,
    alias: BTreeMap<String, String>,
    repo: BTreeMap<String, RawRepo>,
    update: RawUpdate,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawUpdate {
    check: Option<bool>,
    url: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawFreshness {
    ttl: Option<String>,
    fetch_timeout: Option<String>,
    refresh_timeout: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawTemplate {
    max_age: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawRepo {
    fetch: Option<Vec<String>>,
}

impl Config {
    /// Loads `paths.config_file()`; a missing file yields the defaults.
    pub fn load(paths: &Paths) -> Result<Config, ConfigError> {
        Self::load_file(&paths.config_file())
    }

    pub fn load_file(path: &Path) -> Result<Config, ConfigError> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse_at(&text, path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(ConfigError::io(path)(e)),
        }
    }

    /// Parses config text; errors are reported against `config.toml`.
    pub fn parse(text: &str) -> Result<Config, ConfigError> {
        Self::parse_at(text, Path::new("config.toml"))
    }

    fn parse_at(text: &str, path: &Path) -> Result<Config, ConfigError> {
        let raw: RawConfig =
            toml::from_str(text).map_err(|e| ConfigError::invalid(path, e.to_string()))?;
        let bad = |field: &str, msg: &str| ConfigError::invalid(path, format!("{field}: {msg}"));
        let duration = |field: &str, v: Option<String>, default| match v {
            None => Ok(default),
            Some(s) => parse_duration(&s).map_err(|why| bad(field, &format!("{s:?}: {why}"))),
        };

        let mut cfg = Config {
            freshness_ttl: duration("freshness.ttl", raw.freshness.ttl, DEFAULT_TTL)?,
            fetch_timeout: duration(
                "freshness.fetch_timeout",
                raw.freshness.fetch_timeout.clone(),
                DEFAULT_FETCH_TIMEOUT,
            )?,
            refresh_timeout: duration(
                "freshness.refresh_timeout",
                raw.freshness
                    .refresh_timeout
                    .or(raw.freshness.fetch_timeout),
                DEFAULT_REFRESH_TIMEOUT,
            )?,
            template_max_age: duration(
                "template.max_age",
                raw.template.max_age,
                DEFAULT_TEMPLATE_MAX_AGE,
            )?,
            aliases: raw.alias,
            repos: BTreeMap::new(),
            update_check: raw.update.check.unwrap_or(true),
            update_url: raw.update.url,
        };
        if cfg.fetch_timeout.is_zero() {
            return Err(bad("freshness.fetch_timeout", "must be more than 0s"));
        }
        if cfg.refresh_timeout.is_zero() {
            return Err(bad("freshness.refresh_timeout", "must be more than 0s"));
        }
        if let Some(url) = &cfg.update_url {
            crate::update::check_url(url).map_err(|why| bad("update.url", why))?;
        }

        for (from, to) in &cfg.aliases {
            for id in [from, to] {
                RepoId::parse(id).map_err(|e| bad(&format!("alias.{from:?}"), &e.to_string()))?;
            }
        }
        for from in cfg.aliases.keys() {
            let id = RepoId::parse(from)?;
            id.resolve_alias(&cfg.aliases)
                .map_err(|e| bad("alias", &e.to_string()))?;
        }

        for (id, r) in raw.repo {
            let field = format!("repo.{id:?}");
            let rid = RepoId::parse(&id).map_err(|e| bad(&field, &e.to_string()))?;
            if let Some(fetch) = &r.fetch {
                if fetch.is_empty() {
                    return Err(bad(&format!("{field}.fetch"), "must not be empty"));
                }
                for p in fetch {
                    check_ref_name(p)
                        .map_err(|why| bad(&format!("{field}.fetch"), &format!("{p:?}: {why}")))?;
                    if p.contains(':') {
                        return Err(bad(
                            &format!("{field}.fetch"),
                            &format!("{p:?}: must not contain ':'"),
                        ));
                    }
                }
            }
            cfg.repos.insert(rid, RepoConfig { fetch: r.fetch });
        }
        Ok(cfg)
    }

    /// Applies `[alias]` to an id derived from a URL.
    pub fn resolve_id(&self, id: &RepoId) -> Result<RepoId, RepoIdError> {
        id.resolve_alias(&self.aliases)
    }

    /// The `fetch` patterns configured for a Store, if narrowed.
    pub fn fetch_patterns(&self, id: &RepoId) -> Option<&[String]> {
        self.repos.get(id)?.fetch.as_deref()
    }
}

/// Parses `"30s"`, `"5m"`, `"24h"`, `"7d"`: a non-negative integer and one
/// unit (`s`, `m`, `h`, `d`).
pub fn parse_duration(s: &str) -> Result<Duration, &'static str> {
    let split = s
        .find(|c: char| !c.is_ascii_digit())
        .ok_or("missing unit (s, m, h or d)")?;
    let (num, unit) = s.split_at(split);
    if num.is_empty() {
        return Err("expected a number followed by s, m, h or d");
    }
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err("unknown unit, expected s, m, h or d"),
    };
    let n: u64 = num.parse().map_err(|_| "number too large")?;
    n.checked_mul(mult)
        .map(Duration::from_secs)
        .ok_or("number too large")
}

/// A repo `name` from `.bitgit.toml`: used as a directory name in the task
/// workspace, so it must be one safe path component.
pub fn check_repo_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        Err("empty")
    } else if name == "." || name == ".." {
        Err("'.' and '..' are not allowed")
    } else if name.contains('/') || name.contains('\\') {
        Err("must not contain '/' or '\\'")
    } else if name.starts_with('-') || name.starts_with('.') {
        Err("must not start with '-' or '.'")
    } else if name.chars().any(char::is_control) {
        Err("must not contain control characters")
    } else {
        Ok(())
    }
}

/// Light check for a branch / tag name or pattern that ends up as a git
/// argument: non-empty, no leading `-` (option injection), no whitespace or
/// control characters. Git itself enforces the rest.
pub fn check_ref_name(s: &str) -> Result<(), &'static str> {
    if s.is_empty() {
        Err("empty")
    } else if s.starts_with('-') {
        Err("must not start with '-'")
    } else if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Err("must not contain whitespace or control characters")
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("0s"), Ok(Duration::ZERO));
        assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("5m"), Ok(Duration::from_secs(300)));
        assert_eq!(parse_duration("24h"), Ok(Duration::from_secs(86400)));
        assert_eq!(parse_duration("2d"), Ok(Duration::from_secs(172800)));
        for bad in [
            "",
            "30",
            "s",
            "3.5s",
            "-1s",
            "30 s",
            "30sec",
            "1w",
            "99999999999999999999s",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn repo_names() {
        for ok in ["api", "web-2", "a.b", "Foo_Bar", "中文"] {
            assert_eq!(check_repo_name(ok), Ok(()), "{ok}");
        }
        for bad in ["", ".", "..", "a/b", "a\\b", "-x", ".x", "a\nb"] {
            assert!(check_repo_name(bad).is_err(), "{bad:?}");
        }
    }
}
