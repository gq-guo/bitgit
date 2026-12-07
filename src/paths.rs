//! Global layout under `BITGIT_HOME` (default `~/.bitgit`).
//!
//! ```text
//! <home>/config.toml   projects.json
//!        stores/<id>.git   templates/<id>[@<variant>]
//!        locks/store-<id>.lock   locks/template-<id>[@<variant>].lock
//!        archive/   logs/
//! ```
//!
//! Path functions are pure; only [`Paths::ensure_dirs`] touches the disk.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::repoid::RepoId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    home: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathsError {
    #[error("BITGIT_HOME must be an absolute path, got {0:?}")]
    RelativeBitgitHome(PathBuf),
    #[error("cannot locate ~/.bitgit: HOME is unset or not absolute; set BITGIT_HOME")]
    NoHome,
}

impl Paths {
    /// Uses `home` as-is (tests, or an already-resolved home).
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Paths { home: home.into() }
    }

    /// Resolves from the process environment: `BITGIT_HOME`, else `$HOME/.bitgit`.
    pub fn from_env() -> Result<Self, PathsError> {
        Paths::resolve(std::env::var_os("BITGIT_HOME"), std::env::var_os("HOME"))
    }

    /// Pure version of [`Paths::from_env`]. An empty `BITGIT_HOME` counts as
    /// unset. Relative paths are rejected: they end up in git config
    /// (`remote.origin.url`) and must not depend on the cwd.
    pub fn resolve(
        bitgit_home: Option<OsString>,
        home: Option<OsString>,
    ) -> Result<Self, PathsError> {
        if let Some(h) = bitgit_home.filter(|h| !h.is_empty()) {
            let h = PathBuf::from(h);
            return if h.is_absolute() {
                Ok(Paths::new(h))
            } else {
                Err(PathsError::RelativeBitgitHome(h))
            };
        }
        match home.map(PathBuf::from) {
            Some(h) if h.is_absolute() => Ok(Paths::new(h.join(".bitgit"))),
            _ => Err(PathsError::NoHome),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    pub fn projects_file(&self) -> PathBuf {
        self.home.join("projects.json")
    }

    pub fn stores_dir(&self) -> PathBuf {
        self.home.join("stores")
    }

    pub fn templates_dir(&self) -> PathBuf {
        self.home.join("templates")
    }

    pub fn locks_dir(&self) -> PathBuf {
        self.home.join("locks")
    }

    pub fn archive_dir(&self) -> PathBuf {
        self.home.join("archive")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.home.join("logs")
    }

    /// `stores/<id>.git`
    pub fn store(&self, id: &RepoId) -> PathBuf {
        self.stores_dir().join(format!("{id}.git"))
    }

    /// `templates/<id>` or `templates/<id>@<variant>`.
    pub fn template(&self, id: &RepoId, variant: Option<&str>) -> PathBuf {
        self.templates_dir().join(template_name(id, variant))
    }

    /// `locks/store-<id>.lock`
    pub fn store_lock(&self, id: &RepoId) -> PathBuf {
        self.locks_dir().join(format!("store-{id}.lock"))
    }

    /// `locks/template-<id>[@<variant>].lock`
    pub fn template_lock(&self, id: &RepoId, variant: Option<&str>) -> PathBuf {
        self.locks_dir()
            .join(format!("template-{}.lock", template_name(id, variant)))
    }

    /// Creates the home and all its subdirectories (idempotent).
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        for dir in [
            self.stores_dir(),
            self.templates_dir(),
            self.locks_dir(),
            self.archive_dir(),
            self.logs_dir(),
        ] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }
}

/// Panics on a variant that is not plain ASCII alphanumerics: variants are
/// computed hashes, never user input.
fn template_name(id: &RepoId, variant: Option<&str>) -> String {
    match variant {
        None => id.to_string(),
        Some(v) => {
            assert!(
                !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric()),
                "template variant must be ASCII alphanumeric, got {v:?}"
            );
            format!("{id}@{v}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitx::testutil::TestDir;

    fn os(s: &str) -> Option<OsString> {
        Some(s.into())
    }

    #[test]
    fn resolve_prefers_bitgit_home() {
        let p = Paths::resolve(os("/data/bg"), os("/Users/x")).unwrap();
        assert_eq!(p.home(), Path::new("/data/bg"));
        let p = Paths::resolve(None, os("/Users/x")).unwrap();
        assert_eq!(p.home(), Path::new("/Users/x/.bitgit"));
        let p = Paths::resolve(os(""), os("/Users/x")).unwrap();
        assert_eq!(p.home(), Path::new("/Users/x/.bitgit"), "empty means unset");
    }

    #[test]
    fn resolve_rejects_relative_or_missing() {
        assert_eq!(
            Paths::resolve(os("rel/bg"), os("/Users/x")),
            Err(PathsError::RelativeBitgitHome("rel/bg".into()))
        );
        assert_eq!(Paths::resolve(None, None), Err(PathsError::NoHome));
        assert_eq!(Paths::resolve(None, os("relhome")), Err(PathsError::NoHome));
    }

    #[test]
    fn layout_matches_design() {
        let p = Paths::new("/h");
        let id = RepoId::parse("github.com-org-api").unwrap();
        let cases: [(PathBuf, &str); 13] = [
            (p.config_file(), "/h/config.toml"),
            (p.projects_file(), "/h/projects.json"),
            (p.stores_dir(), "/h/stores"),
            (p.templates_dir(), "/h/templates"),
            (p.locks_dir(), "/h/locks"),
            (p.archive_dir(), "/h/archive"),
            (p.logs_dir(), "/h/logs"),
            (p.store(&id), "/h/stores/github.com-org-api.git"),
            (p.template(&id, None), "/h/templates/github.com-org-api"),
            (
                p.template(&id, Some("1a2b3c4d")),
                "/h/templates/github.com-org-api@1a2b3c4d",
            ),
            (p.store_lock(&id), "/h/locks/store-github.com-org-api.lock"),
            (
                p.template_lock(&id, None),
                "/h/locks/template-github.com-org-api.lock",
            ),
            (
                p.template_lock(&id, Some("1a2b3c4d")),
                "/h/locks/template-github.com-org-api@1a2b3c4d.lock",
            ),
        ];
        for (got, want) in cases {
            assert_eq!(got, Path::new(want));
        }
    }

    #[test]
    #[should_panic(expected = "template variant")]
    fn variant_must_be_alphanumeric() {
        let id = RepoId::parse("x-y").unwrap();
        Paths::new("/h").template(&id, Some("../evil"));
    }

    #[test]
    fn ensure_dirs_creates_layout() {
        let tmp = TestDir::new();
        let p = Paths::new(tmp.path().join("home"));
        p.ensure_dirs().unwrap();
        p.ensure_dirs().unwrap();
        for d in ["stores", "templates", "locks", "archive", "logs"] {
            assert!(p.home().join(d).is_dir(), "{d}");
        }
    }
}
