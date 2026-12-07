//! Repo identity: normalize a remote URL into a global id such
//! as `github.com-org-api`, and resolve `[alias]` entries.
//!
//! Rules, in order:
//! 1. SCP style `user@host:path` → `ssh://user@host/path`.
//! 2. Drop scheme, user info, trailing `/` and `.git`.
//! 3. Lowercase the host; keep the path's case.
//! 4. `host/org/name` → `host-org-name` (`/` becomes `-`).
//!
//! Local repositories (an absolute path or `file://` URL, as used in tests)
//! get host `file`: `/srv/git/api.git` → `file-srv-git-api`.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// A validated repo id: non-empty, no `/`, no NUL or control characters,
/// not `.` or `..` — safe to use as a single path component.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoId(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RepoIdError {
    #[error("cannot derive a repo id from URL {url:?}: {why}")]
    BadUrl { url: String, why: &'static str },
    #[error("invalid repo id {id:?}: {why}")]
    BadId { id: String, why: &'static str },
    #[error("alias cycle: {}", .0.join(" -> "))]
    AliasCycle(Vec<String>),
}

impl RepoId {
    /// Normalizes a remote URL (SCP style, `ssh://`, `https://`, `git://`,
    /// `file://` or an absolute path) into its repo id.
    pub fn from_url(url: &str) -> Result<RepoId, RepoIdError> {
        let (host, segments) = Self::host_and_path(url)?;
        let id = std::iter::once(host.as_str())
            .chain(segments.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("-");
        validate(&id).map_err(|why| RepoIdError::BadUrl {
            url: url.to_owned(),
            why,
        })?;
        Ok(RepoId(id))
    }

    /// The normalized parts [`RepoId::from_url`] joins with `-`: the
    /// lowercased host (`file` for local paths) and the path segments
    /// without `.git`, e.g. `("github.com", ["org", "api"])`. Unlike the id,
    /// this keeps segment boundaries (`my-org/api` vs `my/org-api`).
    pub fn host_and_path(url: &str) -> Result<(String, Vec<String>), RepoIdError> {
        let bad = |why| RepoIdError::BadUrl {
            url: url.to_owned(),
            why,
        };
        let s = url.trim();
        if s.is_empty() {
            return Err(bad("empty URL"));
        }

        let (host, path) = if let Some(local) = s.strip_prefix("file://") {
            ("file".to_owned(), local)
        } else if s.starts_with('/') {
            ("file".to_owned(), s)
        } else {
            let rest = match s.split_once("://") {
                Some((scheme, rest)) if !scheme.is_empty() => rest,
                Some(_) => return Err(bad("missing scheme")),
                // SCP style: `[user@]host:path`. The ':' must come before any '/'.
                None => match s.find(':') {
                    Some(colon) if !s[..colon].contains('/') => {
                        return Self::from_host_path(&s[..colon], &s[colon + 1..]).map_err(bad);
                    }
                    _ => return Err(bad("not a URL, SCP-style address or absolute path")),
                },
            };
            let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
            return Self::from_host_path(authority, path).map_err(bad);
        };
        Self::from_parts(&host, path).map_err(bad)
    }

    /// `authority` may carry user info (`git@`, `user:token@`), which is dropped.
    fn from_host_path(authority: &str, path: &str) -> Result<(String, Vec<String>), &'static str> {
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        if host.is_empty() {
            return Err("missing host");
        }
        Self::from_parts(&host.to_ascii_lowercase(), path)
    }

    fn from_parts(host: &str, path: &str) -> Result<(String, Vec<String>), &'static str> {
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        let segments: Vec<String> = path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if segments.is_empty() {
            return Err("missing repository path");
        }
        if segments.iter().any(|s| s == "." || s == "..") {
            return Err("path contains '.' or '..'");
        }
        Ok((host.to_owned(), segments))
    }

    /// Validates an id read back from config, a manifest or a directory name.
    pub fn parse(id: &str) -> Result<RepoId, RepoIdError> {
        validate(id).map_err(|why| RepoIdError::BadId {
            id: id.to_owned(),
            why,
        })?;
        Ok(RepoId(id.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Follows the `[alias]` table (old id → new id) until an id that is not
    /// an alias. Chains are allowed; cycles and invalid targets are errors.
    pub fn resolve_alias(&self, aliases: &BTreeMap<String, String>) -> Result<RepoId, RepoIdError> {
        let mut seen = vec![self.0.clone()];
        let mut cur = self.clone();
        while let Some(next) = aliases.get(cur.as_str()) {
            let next = RepoId::parse(next)?;
            if seen.contains(&next.0) {
                seen.push(next.0);
                return Err(RepoIdError::AliasCycle(seen));
            }
            seen.push(next.0.clone());
            cur = next;
        }
        Ok(cur)
    }
}

fn validate(id: &str) -> Result<(), &'static str> {
    if id.is_empty() {
        Err("empty")
    } else if id == "." || id == ".." {
        Err("'.' and '..' are not allowed")
    } else if id.contains('/') {
        Err("contains '/'")
    } else if id.chars().any(char::is_control) {
        Err("contains control characters")
    } else {
        Ok(())
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for RepoId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepoId {
    type Error = RepoIdError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        RepoId::parse(&s)
    }
}

impl From<RepoId> for String {
    fn from(id: RepoId) -> String {
        id.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_url_table() {
        let cases = [
            // The scp-like, https and ssh:// forms converge on one id.
            ("git@github.com:org/api.git", "github.com-org-api"),
            ("https://github.com/org/api", "github.com-org-api"),
            ("ssh://git@github.com/org/api.git", "github.com-org-api"),
            // Trailing slash / .git in any combination.
            ("https://github.com/org/api.git", "github.com-org-api"),
            ("https://github.com/org/api/", "github.com-org-api"),
            ("https://github.com/org/api.git/", "github.com-org-api"),
            ("git@github.com:org/api", "github.com-org-api"),
            // Host lowercased, path case kept.
            ("https://GitHub.COM/Org/API.git", "github.com-Org-API"),
            ("git@GITHUB.com:Org/Api.git", "github.com-Org-Api"),
            // User info dropped.
            (
                "https://user:token@github.com/org/api.git",
                "github.com-org-api",
            ),
            ("ssh://github.com/org/api", "github.com-org-api"),
            // Other schemes and nested paths.
            (
                "git://example.com/group/sub/repo.git",
                "example.com-group-sub-repo",
            ),
            ("http://gitlab.local/a/b", "gitlab.local-a-b"),
            ("  git@github.com:org/api.git\n", "github.com-org-api"),
            // Ports are kept as part of the host (not normalized).
            (
                "ssh://git@host.example:2222/org/api.git",
                "host.example:2222-org-api",
            ),
            // Local repositories.
            ("/srv/git/api.git", "file-srv-git-api"),
            ("file:///srv/git/api.git", "file-srv-git-api"),
            // A fork is a different repo.
            ("git@github.com:someone/api.git", "github.com-someone-api"),
        ];
        for (url, want) in cases {
            let got = RepoId::from_url(url).unwrap_or_else(|e| panic!("{url}: {e}"));
            assert_eq!(got.as_str(), want, "{url}");
        }
    }

    #[test]
    fn from_url_rejects() {
        for url in [
            "",
            "   ",
            "api",
            "relative/path",
            "https://github.com",
            "https://github.com/",
            "git@github.com:",
            "git@github.com:.git",
            "://github.com/org/api",
            "https:///org/api",
            "ssh://git@/org/api",
            "https://github.com/org/../api",
            "file:///",
        ] {
            assert!(RepoId::from_url(url).is_err(), "{url:?} should be rejected");
        }
    }

    #[test]
    fn parse_validates_ids() {
        assert!(RepoId::parse("github.com-org-api").is_ok());
        for bad in ["", ".", "..", "a/b", "a\nb", "a\0b"] {
            assert!(RepoId::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn aliases_resolve_and_detect_cycles() {
        let id = |s: &str| RepoId::parse(s).unwrap();
        let mut aliases = BTreeMap::new();
        aliases.insert(
            "github.com-org-oldname".to_owned(),
            "github.com-org-api".to_owned(),
        );
        aliases.insert(
            "github.com-org-older".to_owned(),
            "github.com-org-oldname".to_owned(),
        );

        let r = |s| id(s).resolve_alias(&aliases).unwrap();
        assert_eq!(r("github.com-org-oldname"), id("github.com-org-api"));
        assert_eq!(r("github.com-org-older"), id("github.com-org-api"));
        assert_eq!(r("github.com-org-api"), id("github.com-org-api"));

        aliases.insert(
            "github.com-org-api".to_owned(),
            "github.com-org-older".to_owned(),
        );
        let err = id("github.com-org-api")
            .resolve_alias(&aliases)
            .unwrap_err();
        assert!(matches!(err, RepoIdError::AliasCycle(_)), "{err}");

        let bad = BTreeMap::from([("x-a".to_owned(), "../etc".to_owned())]);
        assert!(id("x-a").resolve_alias(&bad).is_err());
    }

    #[test]
    fn serde_round_trip_validates() {
        let id: RepoId = serde_json::from_str("\"github.com-org-api\"").unwrap();
        assert_eq!(
            serde_json::to_string(&id).unwrap(),
            "\"github.com-org-api\""
        );
        assert!(serde_json::from_str::<RepoId>("\"../x\"").is_err());
    }
}
