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
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[doc(hidden)]
pub mod testutil;

/// What `git rev-parse --local-env-vars` lists, minus `GIT_CONFIG_PARAMETERS`
/// and `GIT_CONFIG_COUNT` (the user's `-c` settings, e.g. `url.*.insteadOf`),
/// plus `GIT_NAMESPACE` and `GIT_INTERNAL_SUPER_PREFIX`.
pub(crate) const REPO_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CONFIG",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_INTERNAL_SUPER_PREFIX",
];

/// Drops repository variables inherited from a hook or a bare-repo setup:
/// `GIT_DIR` beats `-C`, so they would point git at the user's repository.
pub(crate) fn clear_repo_env(cmd: &mut Command) {
    for k in REPO_ENV {
        cmd.env_remove(k);
    }
}

/// Builder for one `git` invocation.
#[derive(Debug)]
pub struct Git {
    cmd: Command,
    /// Arguments as given (excluding `-C <dir>`), for error messages.
    args: Vec<OsString>,
    /// Kill git if it runs longer (see [`Git::timeout`]).
    timeout: Option<Duration>,
    /// The `-C` directory, if any.
    dir: Option<std::path::PathBuf>,
    /// [`Git::own_ssh`] set `BatchMode=yes`: failures may get a hint.
    batch_ssh: bool,
}

/// Failure of a git invocation.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// git could not be started (not installed, not on PATH, ...).
    #[error("cannot run `{cmd}`: {source}{}", too_many_files(source))]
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
        Git {
            dir: Some(dir.as_ref().to_owned()),
            ..Git::wrap(cmd)
        }
    }

    /// `git ...` in the current directory, for commands that need no
    /// repository (`ls-remote <url>`, `clone`, `init`, `--version`).
    pub fn without_dir() -> Self {
        Git::wrap(Command::new("git"))
    }

    fn wrap(mut cmd: Command) -> Self {
        clear_repo_env(&mut cmd);
        // bitgit's own git calls never use the user's fsmonitor: each one
        // would wait ~1s for a daemon to start in a Store, template, `.tmp`
        // or task clone. Not persisted anywhere.
        cmd.args(["-c", "core.fsmonitor=false"]);
        // Signature lines would break every parser of `git log` output.
        cmd.args(["-c", "log.showSignature=false"]);
        cmd.stdin(Stdio::null());
        Git {
            cmd,
            args: Vec::new(),
            timeout: None,
            dir: None,
            batch_ssh: false,
        }
    }

    /// For bitgit's own calls to a remote: ssh with `BatchMode=yes` and
    /// connection reuse, unless the user configured ssh (see [`crate::ssh`]).
    pub fn own_ssh(mut self) -> Self {
        if let Some(cmd) = crate::ssh::command(self.dir.as_deref()) {
            self.cmd.env("GIT_SSH_COMMAND", cmd);
            self.batch_ssh = true;
        }
        self
    }

    /// Kills git and every process it started (ssh, a remote helper) with
    /// `SIGKILL` if it has not exited after `limit`; the result is then
    /// [`GitError::Failed`] with no exit code. git stays in our process
    /// group, so Ctrl-C and a terminal prompt (ssh passphrase) still work.
    pub fn timeout(mut self, limit: Duration) -> Self {
        self.timeout = Some(limit);
        self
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
        let batch_ssh = self.batch_ssh;
        let (out, cmd) = self.output()?;
        if out.status.success() {
            return Ok(out);
        }
        let mut stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if let Some(h) = crate::ssh::hint(&stderr).filter(|_| batch_ssh) {
            stderr = format!("{}\n{h}\n", stderr.trim_end());
        }
        Err(GitError::Failed {
            cmd,
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr,
        })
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
        let out = match self.timeout {
            None => self.cmd.output(),
            Some(limit) => output_within(&mut self.cmd, limit),
        };
        match out {
            Ok(out) => Ok((out, cmd)),
            Err(source) => Err(GitError::Spawn { cmd, source }),
        }
    }
}

/// Like [`Command::output`], but kills the child and its descendants after
/// `limit`. Output is read on threads; after a kill they are given a moment
/// to finish and are otherwise left behind (a process that escaped the kill
/// may hold the pipes open).
fn output_within(cmd: &mut Command, limit: Duration) -> std::io::Result<Output> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            let _ = tx.send(buf);
        });
        rx
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = Instant::now() + limit;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Output {
                status,
                stdout: stdout.recv().unwrap_or_default(),
                stderr: stderr.recv().unwrap_or_default(),
            });
        }
        if Instant::now() >= deadline {
            kill_tree(child.id());
            break child.wait()?;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    };
    let grace = Duration::from_millis(500);
    let mut err = stderr.recv_timeout(grace).unwrap_or_default();
    err.extend_from_slice(
        format!("killed after {}s without finishing\n", limit.as_secs()).as_bytes(),
    );
    Ok(Output {
        status,
        stdout: stdout.recv_timeout(grace).unwrap_or_default(),
        stderr: err,
    })
}

/// `SIGKILL` to `pid` and all its descendants, found with `ps` (only `pid`
/// itself when `ps` is not available).
fn kill_tree(pid: u32) {
    let mut tree = vec![pid];
    let listed = Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Ok(out) = listed {
        let pairs: Vec<(u32, u32)> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace().map(str::parse::<u32>);
                Some((f.next()?.ok()?, f.next()?.ok()?))
            })
            .collect();
        let mut i = 0;
        while i < tree.len() {
            let parent = tree[i];
            for &(p, pp) in &pairs {
                if pp == parent && !tree.contains(&p) {
                    tree.push(p);
                }
            }
            i += 1;
        }
    }
    for p in tree {
        // SAFETY: kill(2) on pids we just listed as our descendants.
        unsafe {
            libc::kill(p as libc::pid_t, libc::SIGKILL);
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

fn too_many_files(e: &std::io::Error) -> &'static str {
    match e.raw_os_error() {
        Some(libc::EMFILE | libc::ENFILE) => " (too many open files: raise `ulimit -n`)",
        _ => "",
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
    fn inherited_repo_env_is_dropped() {
        let remote = TestRemote::new();
        let cmd = Git::new(remote.work()).into_command();
        let envs: Vec<_> = cmd.get_envs().collect();
        for k in REPO_ENV {
            assert!(envs.contains(&(OsStr::new(k), None)), "{k} kept");
        }
        // A later `env` (safety::status's GIT_INDEX_FILE) still wins.
        let cmd = Git::new(remote.work())
            .env("GIT_INDEX_FILE", "/x")
            .into_command();
        assert!(
            cmd.get_envs()
                .any(|e| e == (OsStr::new("GIT_INDEX_FILE"), Some(OsStr::new("/x"))))
        );
        // GIT_DIR set for the child only, as an inherited one would be.
        let other = TestRemote::new();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "gitx::tests::reads_own_dir_child", "--nocapture"])
            .env("GIT_DIR", other.work().join(".git"))
            .env("BITGIT_TEST_OWN_DIR", remote.work());
        let out = cmd.output().unwrap();
        let log = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && log.contains("1 passed"), "{log}");
    }

    /// Run only by `inherited_repo_env_is_dropped`, with `GIT_DIR` inherited.
    #[test]
    fn reads_own_dir_child() {
        let Some(dir) = std::env::var_os("BITGIT_TEST_OWN_DIR") else {
            return;
        };
        assert!(std::env::var_os("GIT_DIR").is_some());
        let dir = Path::new(&dir);
        let git_dir = Git::new(dir)
            .args(["rev-parse", "--absolute-git-dir"])
            .read()
            .unwrap();
        assert_eq!(
            Path::new(&git_dir).canonicalize().unwrap(),
            dir.join(".git").canonicalize().unwrap()
        );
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
    fn timeout_kills_git_and_what_it_started() {
        let remote = TestRemote::new();
        let work = remote.work();
        // Unique per test process, so parallel runs never see each other's sleep.
        let hang = format!("sleep {}", 100_000 + std::process::id());
        testutil::git(work, &["config", "alias.hang", &format!("!{hang} && :")]);
        let started = Instant::now();
        let err = Git::new(work)
            .timeout(Duration::from_millis(300))
            .arg("hang")
            .run()
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(err.stderr().contains("killed after"), "{err}");
        let ps = Command::new("ps")
            .args(["-A", "-o", "command="])
            .output()
            .unwrap();
        let left = String::from_utf8_lossy(&ps.stdout)
            .lines()
            .any(|l| l.trim() == hang);
        assert!(!left, "the process git started is still running");
        // Within the limit nothing changes.
        let sha = Git::new(work)
            .timeout(Duration::from_secs(30))
            .args(["rev-parse", "HEAD"])
            .read()
            .unwrap();
        assert_eq!(sha, remote.sha("main"));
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
