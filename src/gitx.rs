//! The single entry point for running the `git` CLI.
//!
//! ```no_run
//! # use bitgit::gitx::Git;
//! let head = Git::new("/path/to/repo").args(["rev-parse", "HEAD"]).read()?;
//! # Ok::<(), bitgit::gitx::GitError>(())
//! ```
//!
//! stdin is closed, stdout and stderr are captured; a non-zero exit becomes
//! [`GitError::Failed`] carrying git's stderr. Nothing is printed.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

#[doc(hidden)]
pub mod testutil;

/// Builder for one `git` invocation.
#[derive(Debug)]
pub struct Git {
    cmd: Command,
    /// Arguments as given (excluding `-C <dir>`), for error messages.
    args: Vec<OsString>,
}

/// Failure of a git invocation.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// git could not be started (not installed, not on PATH, ...).
    #[error("cannot run `{cmd}`: {source}")]
    Spawn {
        cmd: String,
        #[source]
        source: std::io::Error,
    },
    /// git ran and exited non-zero (or was killed: `code` is `None`).
    #[error("`{cmd}` failed ({}): {}", exit_desc(*.code), .stderr.trim())]
    Failed {
        cmd: String,
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
}

impl Git {
    /// `git -C <dir> ...`. git itself reports a missing `dir`.
    pub fn new(dir: impl AsRef<Path>) -> Self {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(dir.as_ref());
        Git::wrap(cmd)
    }

    /// `git ...` in the current directory, for commands that need no
    /// repository (`ls-remote <url>`, `clone`, `init`, `--version`).
    pub fn without_dir() -> Self {
        Git::wrap(Command::new("git"))
    }

    fn wrap(mut cmd: Command) -> Self {
        // bitgit's own git calls never use the user's fsmonitor: each one
        // would wait ~1s for a daemon to start in a Store, template, `.tmp`
        // or task clone. Not persisted anywhere.
        cmd.args(["-c", "core.fsmonitor=false"]);
        cmd.stdin(Stdio::null());
        Git {
            cmd,
            args: Vec::new(),
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.cmd.arg(arg.as_ref());
        self.args.push(arg.as_ref().to_owned());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for a in args {
            self = self.arg(a);
        }
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, val: impl AsRef<OsStr>) -> Self {
        self.cmd.env(key, val);
        self
    }

    /// Runs git and returns its raw output; non-zero exit is an error.
    pub fn run(self) -> Result<Output, GitError> {
        let (out, cmd) = self.output()?;
        if out.status.success() {
            Ok(out)
        } else {
            Err(GitError::Failed {
                cmd,
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            })
        }
    }

    /// Runs git and returns stdout (lossy UTF-8) without trailing newlines.
    pub fn read(self) -> Result<String, GitError> {
        let out = self.run()?;
        let s = String::from_utf8_lossy(&out.stdout);
        Ok(s.trim_end_matches(['\n', '\r']).to_owned())
    }

    /// Runs git and reports whether it exited 0. For predicates such as
    /// `rev-parse --verify --quiet` or `diff --quiet`; only a spawn failure
    /// or death by signal is an error.
    pub fn succeeds(self) -> Result<bool, GitError> {
        let (out, cmd) = self.output()?;
        match out.status.code() {
            Some(code) => Ok(code == 0),
            None => Err(GitError::Failed {
                cmd,
                code: None,
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            }),
        }
    }

    /// The underlying command, for cases the helpers above do not cover
    /// (inherited stdio, `exec` for `upload-pack`, streaming).
    pub fn into_command(self) -> Command {
        self.cmd
    }

    fn output(mut self) -> Result<(Output, String), GitError> {
        let cmd = self.to_string();
        match self.cmd.output() {
            Ok(out) => Ok((out, cmd)),
            Err(source) => Err(GitError::Spawn { cmd, source }),
        }
    }
}

impl fmt::Display for Git {
    /// `git <args>` as a human would type it (without `-C <dir>`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("git")?;
        for a in &self.args {
            write!(f, " {}", a.to_string_lossy())?;
        }
        Ok(())
    }
}

impl GitError {
    /// git's stderr, empty for spawn failures.
    pub fn stderr(&self) -> &str {
        match self {
            GitError::Spawn { .. } => "",
            GitError::Failed { stderr, .. } => stderr,
        }
    }
}

fn exit_desc(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("exit {c}"),
        None => "killed by signal".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitx::testutil::{self, TestRemote};

    #[test]
    fn read_trims_trailing_newline() {
        let remote = TestRemote::new();
        let sha = Git::new(remote.work())
            .args(["rev-parse", "HEAD"])
            .read()
            .unwrap();
        assert_eq!(sha.len(), 40);
        assert_eq!(sha, remote.sha("main"));
    }

    #[test]
    fn failure_carries_stderr_and_command() {
        let remote = TestRemote::new();
        let err = Git::new(remote.work())
            .args(["rev-parse", "--verify", "no-such-ref"])
            .read()
            .unwrap_err();
        match &err {
            GitError::Failed {
                cmd, code, stderr, ..
            } => {
                assert_eq!(cmd, "git rev-parse --verify no-such-ref");
                assert_eq!(*code, Some(128));
                assert!(stderr.contains("fatal"), "{stderr}");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(err.to_string().contains("exit 128"), "{err}");
        assert!(err.stderr().contains("fatal"));
    }

    #[test]
    fn missing_dir_is_a_git_failure() {
        testutil::isolate();
        let err = Git::new("/nonexistent/bitgit-test")
            .arg("status")
            .run()
            .unwrap_err();
        assert!(err.stderr().contains("cannot change to"), "{err}");
    }

    #[test]
    fn succeeds_maps_exit_status() {
        let remote = TestRemote::new();
        let verify = |r: &str| {
            Git::new(remote.work())
                .args(["rev-parse", "--verify", "--quiet", r])
                .succeeds()
                .unwrap()
        };
        assert!(verify("main"));
        assert!(!verify("nope"));
    }

    #[test]
    fn env_is_passed_through() {
        let remote = TestRemote::new();
        let name = Git::new(remote.work())
            .env("GIT_AUTHOR_NAME", "Someone Else")
            .args(["var", "GIT_AUTHOR_IDENT"])
            .read()
            .unwrap();
        assert!(name.starts_with("Someone Else <"), "{name}");
    }

    #[test]
    fn fsmonitor_is_off_for_bitgit_but_not_persisted() {
        let remote = TestRemote::new();
        let work = remote.work();
        testutil::git(work, &["config", "core.fsmonitor", "true"]);
        let seen = Git::new(work)
            .args(["config", "core.fsmonitor"])
            .read()
            .unwrap();
        assert_eq!(seen, "false");
        let stored = Git::new(work)
            .args(["config", "--local", "core.fsmonitor"])
            .read()
            .unwrap();
        assert_eq!(stored, "true", "the repo's own setting is untouched");
    }

    #[test]
    fn global_config_is_isolated() {
        testutil::isolate();
        // GIT_CONFIG_GLOBAL=/dev/null: nothing from the user's ~/.gitconfig.
        let out = Git::without_dir()
            .args(["config", "--global", "--list"])
            .run();
        let listed = out.map(|o| o.stdout).unwrap_or_default();
        assert!(listed.is_empty(), "{}", String::from_utf8_lossy(&listed));
    }
}
