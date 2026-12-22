//! Helpers for the black-box `gc` / `doctor` tests: a `BITGIT_HOME` under a
//! `TestRemote` root (same volume) and the real binary.
#![allow(dead_code)] // each test crate uses a different subset

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use bitgit::gitx::testutil::{self, TestRemote, git};
use bitgit::paths::Paths;
use bitgit::repoid::RepoId;
use serde_json::Value;

pub const BIN: &str = env!("CARGO_BIN_EXE_bitgit");

pub struct Env {
    pub home: PathBuf,
}

impl Env {
    pub fn new(root: &Path) -> Env {
        Env {
            home: root.join("home"),
        }
    }

    pub fn paths(&self) -> Paths {
        Paths::new(&self.home)
    }

    pub fn cmd(&self, cwd: &Path, args: &[&str]) -> Command {
        self.cmd_with(BIN, cwd, args)
    }

    pub fn cmd_with(&self, bin: impl AsRef<std::ffi::OsStr>, cwd: &Path, args: &[&str]) -> Command {
        testutil::isolate();
        let mut c = Command::new(bin);
        c.args(args).current_dir(cwd).env("BITGIT_HOME", &self.home);
        c
    }

    pub fn out(&self, cwd: &Path, args: &[&str]) -> Output {
        self.cmd(cwd, args).output().unwrap()
    }

    /// Runs and asserts success; returns stdout.
    pub fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.out(cwd, args);
        assert!(out.status.success(), "{args:?} failed:\n{}", stderr(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    /// `bitgit run --task <task> --json` in `proj`; returns the clone of `api`.
    pub fn run(&self, proj: &Path, task: &str) -> PathBuf {
        let v: Value =
            serde_json::from_str(&self.ok(proj, &["run", "--task", task, "--json"])).unwrap();
        PathBuf::from(v["repos"][0]["path"].as_str().unwrap())
    }

    /// Runs a `--json` command, success or not; returns (exit code, JSON).
    pub fn json(&self, cwd: &Path, args: &[&str]) -> (i32, Value, String) {
        let out = self.out(cwd, args);
        let v = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: bad JSON ({e}):\n{}", stderr(&out)));
        (out.status.code().unwrap(), v, stderr(&out))
    }

    pub fn template(&self, remote: &TestRemote) -> PathBuf {
        self.paths().template(&id(remote), None)
    }

    /// The one template directory whose name (variant included) starts with
    /// `remote`'s id and ends with `suffix` ("" = a complete template).
    pub fn template_named(&self, remote: &TestRemote, suffix: &str) -> Option<PathBuf> {
        let id = id(remote).to_string();
        std::fs::read_dir(self.paths().templates_dir())
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                let n = p.file_name().unwrap().to_string_lossy();
                n.starts_with(&id)
                    && if suffix.is_empty() {
                        !n.ends_with(".tmp")
                    } else {
                        n.ends_with(suffix)
                    }
            })
    }

    pub fn store(&self, remote: &TestRemote) -> PathBuf {
        self.paths().store(&id(remote))
    }

    /// Whether `BITGIT_HOME`'s volume has copy-on-write, as bitgit decides it:
    /// templates exist only then; otherwise tasks use `clone --local`.
    pub fn cow(&self) -> bool {
        std::fs::create_dir_all(&self.home).unwrap();
        expect_cow(bitgit::fsprobe::cow_supported(&self.paths(), &self.home, false).unwrap())
    }
}

/// Passes the probe's answer through; with `BITGIT_TEST_EXPECT_COW=1` a "no"
/// fails the test, so a broken probe cannot turn copy-on-write tests into skips.
pub fn expect_cow(cow: bool) -> bool {
    if std::env::var_os("BITGIT_TEST_EXPECT_COW").is_some_and(|v| v == "1") {
        assert!(
            cow,
            "BITGIT_TEST_EXPECT_COW=1 but the copy-on-write probe says no"
        );
    }
    cow
}

pub fn id(remote: &TestRemote) -> RepoId {
    RepoId::from_url(&remote.url()).unwrap()
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Writes `<dir>/.bitgit.toml` with repos `(name, url)`, each with the
/// given `setup` (a TOML basic string body) if any.
pub fn project(dir: &Path, repos: &[(&str, &str)], setup: Option<&str>) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let mut toml = String::from("[project]\nname = \"p\"\n");
    for (name, url) in repos {
        toml.push_str(&format!("\n[[repo]]\nname = \"{name}\"\nurl = \"{url}\"\n"));
        if let Some(s) = setup {
            toml.push_str(&format!("setup = \"{s}\"\n"));
        }
    }
    std::fs::write(dir.join(".bitgit.toml"), toml).unwrap();
    dir.canonicalize().unwrap()
}

/// One commit of `n` new files `<prefix>-<i>` on the remote's main.
pub fn commit_files(remote: &TestRemote, prefix: &str, n: usize) -> String {
    for i in 0..n {
        std::fs::write(
            remote.work().join(format!("{prefix}-{i}")),
            format!("{prefix} file {i}\n"),
        )
        .unwrap();
    }
    git(remote.work(), &["add", "-A"]);
    git(remote.work(), &["commit", "--quiet", "-m", prefix]);
    git(remote.work(), &["push", "--quiet", "origin", "HEAD"]);
    remote.sha("main")
}

pub fn fsck(dir: &Path) {
    git(dir, &["fsck", "--full", "--no-progress"]);
}

/// Waits until `find` returns something (panics after 30s).
pub fn wait_until<T>(what: &str, mut find: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(x) = find() {
            return x;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{what} never appeared"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until `path` exists (panics after 30s).
pub fn wait_for(path: &Path) {
    wait_until(&path.display().to_string(), || path.exists().then_some(()));
}

/// Paths in a JSON array of strings, or of objects with a `path` field.
pub fn paths_in(v: &Value) -> Vec<PathBuf> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| PathBuf::from(x.as_str().or_else(|| x["path"].as_str()).unwrap()))
        .collect()
}
