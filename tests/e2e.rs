//! End-to-end acceptance through the real `bitgit` binary.
//! `TestRemote` plays GitHub; `BITGIT_HOME` and the project
//! directories live under its root so everything is on one volume.

mod common;
mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use bitgit::gitx::testutil::{self, TestRemote, git};
use bitgit::paths::Paths;
use bitgit::repoid::RepoId;
use bitgit::store::Store;
use common::{age, count_fetches, fetches};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_bitgit");

/// A `BITGIT_HOME` plus helpers to run the binary against it.
struct Env {
    home: PathBuf,
}

impl Env {
    fn new(root: &Path) -> Env {
        Env {
            home: root.join("home"),
        }
    }

    fn cmd(&self, cwd: &Path, args: &[&str]) -> Command {
        self.cmd_with(BIN, cwd, args)
    }

    fn cmd_with(&self, bin: impl AsRef<std::ffi::OsStr>, cwd: &Path, args: &[&str]) -> Command {
        testutil::isolate();
        let mut c = Command::new(bin);
        c.args(args).current_dir(cwd).env("BITGIT_HOME", &self.home);
        c
    }

    fn out(&self, cwd: &Path, args: &[&str]) -> Output {
        self.cmd(cwd, args).output().unwrap()
    }

    /// Runs and asserts success; returns stdout.
    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.out(cwd, args);
        assert!(out.status.success(), "{args:?} failed:\n{}", stderr(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    /// A `run ... --json` with extra arguments.
    fn run_args(&self, proj: &Path, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(proj, args)).unwrap()
    }

    /// `bitgit run --task <task> --json` in `proj`.
    fn run(&self, proj: &Path, task: &str) -> Value {
        serde_json::from_str(&self.ok(proj, &["run", "--task", task, "--json"])).unwrap()
    }

    /// Sets a Store TTL no test run outlives, for tests whose premise is
    /// "the Store has not fetched since `run`" (a busy machine can take
    /// longer than the default 30s between two steps).
    fn long_ttl(&self) {
        std::fs::create_dir_all(&self.home).unwrap();
        std::fs::write(self.home.join("config.toml"), "[freshness]\nttl = \"2d\"\n").unwrap();
    }

    fn store(&self, remote: &TestRemote) -> Store {
        Store::new(
            &Paths::new(&self.home),
            &RepoId::from_url(&remote.url()).unwrap(),
        )
    }

    fn archived(&self) -> usize {
        std::fs::read_dir(self.home.join("archive"))
            .map(|d| d.count())
            .unwrap_or(0)
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Writes `<dir>/.bitgit.toml` with `repos` = `(name, url, ref)`.
fn project(dir: &Path, repos: &[(&str, &str, Option<&str>)]) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let mut toml = String::from("[project]\nname = \"p\"\n");
    for (name, url, r) in repos {
        toml.push_str(&format!("\n[[repo]]\nname = \"{name}\"\nurl = \"{url}\"\n"));
        if let Some(r) = r {
            toml.push_str(&format!("ref = \"{r}\"\n"));
        }
    }
    std::fs::write(dir.join(".bitgit.toml"), toml).unwrap();
    dir.canonicalize().unwrap()
}

fn repo_path(run: &Value, name: &str) -> PathBuf {
    let r = run["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("no repo {name} in {run}"));
    PathBuf::from(r["path"].as_str().unwrap())
}

fn wait_all(children: Vec<Child>) -> Vec<Output> {
    children
        .into_iter()
        .map(|c| c.wait_with_output().unwrap())
        .collect()
}

fn head(dir: &Path) -> String {
    git(dir, &["rev-parse", "HEAD"])
}

fn branch(dir: &Path) -> String {
    git(dir, &["symbolic-ref", "--short", "HEAD"])
}

fn commit(dir: &Path, file: &str, msg: &str) -> String {
    std::fs::write(dir.join(file), msg).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", msg]);
    head(dir)
}

/// Lines of `<home>/stores` (Store directories, no leftovers).
fn store_dirs(env: &Env) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(env.home.join("stores"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// Ten tasks `T-0`..`T-9` run concurrently in `proj`; returns their JSON.
fn ten_concurrent_runs(env: &Env, proj: &Path, extra_env: &[(&str, &str)]) -> Vec<Value> {
    let children: Vec<Child> = (0..10)
        .map(|i| {
            let mut c = env.cmd(proj, &["run", "--task", &format!("T-{i}"), "--json"]);
            c.envs(extra_env.iter().copied())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    wait_all(children)
        .into_iter()
        .map(|o| {
            assert!(o.status.success(), "run failed:\n{}", stderr(&o));
            serde_json::from_slice(&o.stdout).unwrap()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// M1: one repo, ten concurrent tasks

#[test]
// Ten concurrent `bitgit run`s.
#[ignore = "heavy"]
fn m1_ten_concurrent_runs_share_one_store_and_fetch_once() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);

    // Log the protocol of every connection to the remote (not to the
    // Store), so creation's fetch can be told apart from its HEAD lookup.
    let proto = remote.root().join("remote-protocol.log");
    let conns = remote.root().join("remote-connections.log");
    let wrapper = format!(
        "f() {{ if [ \"$1\" = '{r}' ]; then echo c >> '{c}'; tee -a '{p}' | git upload-pack \"$1\"; else git upload-pack \"$1\"; fi; }}; f",
        r = remote.url(),
        c = conns.display(),
        p = proto.display()
    );
    let runs = ten_concurrent_runs(
        &env,
        &proj,
        &[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "remote.origin.uploadpack"),
            ("GIT_CONFIG_VALUE_0", &wrapper),
        ],
    );

    let base = remote.sha("main");
    let store = env.store(&remote);
    assert_eq!(
        store_dirs(&env),
        [store.path().file_name().unwrap().to_string_lossy()]
    );
    let protocol = std::fs::read_to_string(&proto).unwrap();
    assert_eq!(
        protocol.matches("command=fetch").count(),
        1,
        "exactly one fetch from the remote"
    );
    // The creating process also asks the remote for its HEAD symref
    // (ls-remote): two connections, one of them a fetch.
    let conns = std::fs::read_to_string(&conns).unwrap().lines().count();
    assert_eq!(conns, 2, "{protocol}");

    let mut cwds = std::collections::BTreeSet::new();
    for (i, run) in runs.iter().enumerate() {
        assert!(cwds.insert(run["cwd"].as_str().unwrap().to_owned()));
        assert_eq!(run["resumed"], false);
        assert_eq!(run["repos"][0]["base_sha"], base.as_str());
        let clone = repo_path(run, "api");
        assert_eq!(branch(&clone), format!("agent/T-{i}"));
        assert_eq!(head(&clone), base);
        assert_eq!(git(&clone, &["status", "--porcelain"]), "");
        // A copy has new inodes/ctimes: without this, the first `git status`
        // re-hashes the whole worktree.
        assert_eq!(git(&clone, &["config", "core.checkStat"]), "minimal");
    }
}

#[test]
// Ten concurrent `bitgit run`s.
#[ignore = "heavy"]
fn transparent_fetch_ten_pulls_one_remote_fetch() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let runs = ten_concurrent_runs(&env, &proj, &[]);
    let store = env.store(&remote);
    let count = count_fetches(&store);

    let new = remote.commit("new.txt", "new\n");
    age(&store); // past the TTL: the first pull must fetch
    let clones: Vec<PathBuf> = runs.iter().map(|r| repo_path(r, "api")).collect();
    let children = clones
        .iter()
        .map(|c| {
            Command::new("git")
                .arg("-C")
                .arg(c)
                .args(["pull", "--quiet", "origin", "main"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for o in wait_all(children) {
        assert!(o.status.success(), "{}", stderr(&o));
    }
    for c in &clones {
        assert_eq!(head(c), new);
        assert!(branch(c).starts_with("agent/T-"));
    }
    assert_eq!(fetches(&count), 1);
}

#[test]
fn task_clones_are_isolated() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let a = repo_path(&env.run(&proj, "A"), "api");
    let b = repo_path(&env.run(&proj, "B"), "api");

    std::fs::write(a.join("README.md"), "edit in A\n").unwrap();
    git(&a, &["stash", "push", "--quiet", "-m", "A's stash"]);
    assert!(git(&a, &["stash", "list"]).contains("A's stash"));
    assert_eq!(git(&b, &["stash", "list"]), "");

    // The default branch can be checked out in every clone at once.
    git(&a, &["checkout", "--quiet", "main"]);
    git(&b, &["checkout", "--quiet", "main"]);
    assert_eq!(head(&a), remote.sha("main"));
    assert_eq!(branch(&b), "main");
}

// ---------------------------------------------------------------------------
// M2: multi-repo projects sharing a repo

#[test]
fn m2_shared_repo_has_one_store_and_sha_pinning_works() {
    let lib = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(lib.root());
    let old = lib.sha("main");
    let new = lib.commit("v2.txt", "v2\n");
    let a = project(
        &lib.root().join("proj-a"),
        &[("lib", &lib.url(), None), ("web", &web.url(), None)],
    );
    let b = project(
        &lib.root().join("proj-b"),
        &[("lib", &lib.url(), Some(&format!("sha:{old}")))],
    );

    let ra = env.run(&a, "PROJ-1");
    let rb = env.run(&b, "PROJ-2");
    let lib_store = env.store(&lib).path().file_name().unwrap().to_owned();
    let stores = store_dirs(&env);
    assert_eq!(stores.len(), 2, "{stores:?}");
    assert_eq!(
        stores
            .iter()
            .filter(|s| **s == *lib_store.to_string_lossy())
            .count(),
        1
    );

    let (a_lib, b_lib) = (repo_path(&ra, "lib"), repo_path(&rb, "lib"));
    assert_eq!(head(&a_lib), new);
    assert_eq!(head(&b_lib), old, "sha: pin gives the old commit");
    assert_eq!(head(&repo_path(&ra, "web")), web.sha("main"));

    let mine = commit(&a_lib, "a-only.txt", "work in A");
    assert!(!b_lib.join("a-only.txt").exists());
    assert_eq!(git(&b_lib, &["status", "--porcelain"]), "");
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&b_lib)
            .args(["cat-file", "-e", &mine])
            .status()
            .map(|s| !s.success())
            .unwrap(),
        "A's commit must not exist in B's clone"
    );
}

// ---------------------------------------------------------------------------
// Idempotence and recovery

#[test]
fn task_id_can_be_written_without_task_option() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let run: Value = serde_json::from_str(&env.ok(&proj, &["run", "T-1", "--json"])).unwrap();
    assert_eq!(run["task"], "T-1");
    assert!(env.ok(&proj, &["status", "T-1"]).contains("T-1"));
    let again: Value =
        serde_json::from_str(&env.ok(&proj, &["run", "--task", "T-1", "--json"])).unwrap();
    assert_eq!(again["resumed"], true);
    env.ok(&proj, &["done", "T-1"]);
    assert_eq!(env.archived(), 1);
}

/// A remote with branch `name` one commit ahead of main; returns its sha.
fn side_branch(remote: &TestRemote, name: &str) -> String {
    remote.branch(name);
    let sha = remote.commit(&format!("{name}.txt"), name);
    remote.checkout("main");
    sha
}

fn manifest(proj: &Path, task: &str) -> Value {
    let text = std::fs::read(proj.join(".agents").join(task).join("bitgit-task.json")).unwrap();
    serde_json::from_slice(&text).unwrap()
}

#[test]
fn run_branch_name_is_used_everywhere_and_kept_on_resume() {
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let proj = project(
        &api.root().join("proj"),
        &[("api", &api.url(), None), ("web", &web.url(), None)],
    );

    for bad in ["feat..x", "feat/x.lock", "-rf"] {
        let out = env.out(&proj, &["run", "T-1", &format!("--branch={bad}")]);
        assert_eq!(out.status.code(), Some(1), "{bad}");
        assert!(
            stderr(&out).contains("not a valid branch name"),
            "{}",
            stderr(&out)
        );
    }
    assert!(!proj.join(".agents/T-1").exists());

    let out = env.ok(
        &proj,
        &[
            "run",
            "T-1",
            "-b",
            "feat/T-1-fix",
            "--repo",
            "api",
            "--json",
        ],
    );
    let run: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(run["repos"][0]["branch"], "feat/T-1-fix");
    assert_eq!(branch(&repo_path(&run, "api")), "feat/T-1-fix");
    assert_eq!(manifest(&proj, "T-1")["repos"][0]["branch"], "feat/T-1-fix");
    assert!(env.ok(&proj, &["status", "T-1"]).contains("feat/T-1-fix"));

    // A repo added later gets the task's branch without repeating -b.
    let more: Value =
        serde_json::from_str(&env.ok(&proj, &["run", "T-1", "--repo", "web", "--json"])).unwrap();
    assert_eq!(branch(&repo_path(&more, "web")), "feat/T-1-fix");
    // Repeating the same -b is fine; another one is refused.
    env.ok(&proj, &["run", "T-1", "-b", "feat/T-1-fix"]);
    let out = env.out(&proj, &["run", "T-1", "-b", "fix/other"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("already uses branch feat/T-1-fix"),
        "{}",
        stderr(&out)
    );
}

/// A repo named twice by `--repo` is built once: two threads in one
/// `<dest>.tmp` would delete each other's work.
#[test]
fn repeated_repo_flags_build_each_repo_once_in_first_mention_order() {
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let proj = project(
        &api.root().join("proj"),
        &[("api", &api.url(), None), ("web", &web.url(), None)],
    );
    let names = |v: &Value| -> Vec<String> {
        v["repos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap().to_owned())
            .collect()
    };

    let run = env.run_args(
        &proj,
        &["run", "T-1", "--repo", "api", "--repo", "api", "--json"],
    );
    assert_eq!(names(&run), ["api"]);
    let text = env.ok(
        &proj,
        &[
            "run", "T-2", "--repo", "web", "--repo", "api", "--repo", "web",
        ],
    );
    let listed: Vec<&str> = text
        .lines()
        .skip(1)
        .map(|l| l.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(listed, ["web", "api"], "{text}");
    let run = env.run_args(
        &proj,
        &[
            "run", "T-3", "--repo", "api", "--repo", "web", "--repo", "api", "--json",
        ],
    );
    assert_eq!(names(&run), ["api", "web"]);

    let (events, _) =
        bitgit::metrics::read(&env.home.join("logs").join(bitgit::metrics::FILE_NAME)).unwrap();
    let builds = events
        .iter()
        .filter(|e| matches!(e.kind, bitgit::metrics::Kind::Run { .. }))
        .count();
    assert_eq!(builds, 5, "one build per (task, repo)");
    for (task, want) in [("T-1", 1), ("T-2", 2), ("T-3", 2)] {
        let m = manifest(&proj, task);
        let repos = m["repos"].as_array().unwrap();
        assert_eq!(repos.len(), want, "{m}");
        for r in repos {
            assert_eq!(r["state"], "ready", "{m}");
            let dir = PathBuf::from(r["path"].as_str().unwrap());
            git(&dir, &["fsck", "--no-progress"]);
            git(&dir, &["diff", "--quiet", "HEAD"]);
        }
    }
}

/// Two repos never share a directory: `api` and `API` are one directory
/// on macOS, and building `api` first clears `api.tmp`, its staging
/// directory, which would be the clone of a repo named so.
#[test]
fn repos_that_would_share_a_directory_are_refused_before_anything_is_touched() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let url = remote.url();
    let proj = project(
        &remote.root().join("proj"),
        &[
            ("api", &url, None),
            ("api.tmp", &url, None),
            ("API", &url, None),
        ],
    );
    let refused = |args: &[&str], names: &str| {
        let out = env.out(&proj, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let err = stderr(&out);
        assert!(
            err.contains(names) && err.contains("cannot both be in task"),
            "{err}"
        );
        assert!(err.contains("rename one of them in .bitgit.toml"), "{err}");
    };

    refused(
        &["run", "T-1", "--repo", "api", "--repo", "API"],
        r#""api" and "API""#,
    );
    assert!(!proj.join(".agents/T-1").exists());

    let run = env.run_args(&proj, &["run", "T-2", "--repo", "api.tmp", "--json"]);
    let work = repo_path(&run, "api.tmp").join("WORK");
    std::fs::write(&work, "uncommitted").unwrap();
    refused(&["run", "T-2", "--repo", "api"], r#""api" and "api.tmp""#);
    assert_eq!(std::fs::read_to_string(&work).unwrap(), "uncommitted");
    let m = manifest(&proj, "T-2");
    assert_eq!(m["repos"].as_array().unwrap().len(), 1, "{m}");
    // Resuming what the task has is unaffected.
    env.ok(&proj, &["run", "T-2"]);
}

/// `run` does not take over a directory it did not make: other agents keep
/// their skills in `.agents/skills/`, and `done` would delete it with the
/// task. An empty directory, or one holding only the manifest's temp file
/// (a first `run` killed while saving it), is taken over.
#[test]
fn run_refuses_a_directory_that_is_not_a_task() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let skills = proj.join(".agents/skills");
    std::fs::create_dir_all(skills.join("bitgit")).unwrap();
    std::fs::write(skills.join("bitgit/SKILL.md"), "skill").unwrap();
    let listing = |d: &Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };

    for args in [&["run", "skills"][..], &["run", "skills", "--json"]] {
        let out = env.out(&proj, args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{err}");
        if args.contains(&"--json") {
            let v: Value = serde_json::from_slice(&out.stdout).expect("stdout is one JSON value");
            assert_eq!(v["task"], "skills", "{v}");
            assert!(
                v["error"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("is not a bitgit task"),
                "{v}"
            );
            assert!(
                v["error"]["hint"]
                    .as_str()
                    .unwrap()
                    .contains("bitgit run skills-2"),
                "{v}"
            );
        } else {
            assert!(out.stdout.is_empty(), "{args:?}");
        }
        assert!(
            err.starts_with(&format!(
                "bitgit: {} is not a bitgit task (it has no bitgit-task.json) and already holds: bitgit\n",
                skills.display()
            )),
            "{err}"
        );
        assert!(
            err.contains("hint: pick another task name, e.g. bitgit run skills-2"),
            "{err}"
        );
    }
    assert_eq!(listing(&skills), ["bitgit"]);
    assert_eq!(
        std::fs::read_to_string(skills.join("bitgit/SKILL.md")).unwrap(),
        "skill"
    );

    let many = proj.join(".agents/many");
    std::fs::create_dir_all(&many).unwrap();
    for i in 0..7 {
        std::fs::write(many.join(format!("f{i}")), "x").unwrap();
    }
    let err = stderr(&env.out(&proj, &["run", "many"]));
    assert!(
        err.contains("already holds: f0, f1, f2, f3, f4 and 2 more"),
        "{err}"
    );

    std::fs::create_dir_all(proj.join(".agents/empty")).unwrap();
    env.ok(&proj, &["run", "empty"]);
    let finder = proj.join(".agents/finder");
    std::fs::create_dir_all(&finder).unwrap();
    std::fs::write(finder.join(".DS_Store"), "x").unwrap();
    env.ok(&proj, &["run", "finder"]);
    let mixed = proj.join(".agents/mixed");
    std::fs::create_dir_all(mixed.join(".idea")).unwrap();
    std::fs::write(mixed.join(".DS_Store"), "x").unwrap();
    let err = stderr(&env.out(&proj, &["run", "mixed"]));
    assert!(err.contains("already holds: .idea\n"), "{err}");
    let killed = proj.join(".agents/killed");
    std::fs::create_dir_all(&killed).unwrap();
    std::fs::write(killed.join(".bitgit-tmp-abc123"), "{").unwrap();
    env.ok(&proj, &["run", "killed"]);
    assert!(listing(&killed).contains(&"bitgit-task.json".to_owned()));
}

#[test]
fn run_ref_uses_per_repo_aliases_and_fails_before_creating_anything() {
    // The testing baseline is staging in one repo, testing in another.
    let api = TestRemote::new();
    let web = TestRemote::new();
    side_branch(&api, "feat/x-testing");
    side_branch(&api, "testing-old");
    let api_testing = side_branch(&api, "staging");
    let web_testing = side_branch(&web, "testing");
    let env = Env::new(api.root());
    let dir = api.root().join("proj");
    let proj = project(
        &dir,
        &[("api", &api.url(), None), ("web", &web.url(), None)],
    );

    let out = env.out(&proj, &["run", "T-1-testing", "--ref", "testing"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.lines().next().unwrap().ends_with(
            "(api: no branch testing for --ref testing (it has testing-old, feat/x-testing))"
        ),
        "{err}"
    );
    assert_eq!(
        hint(&out),
        "add refs = { testing = \"<branch>\" } to [[repo]] api in .bitgit.toml"
    );
    assert!(
        !proj.join(".agents/T-1-testing").exists(),
        "nothing created"
    );

    let toml = std::fs::read_to_string(proj.join(".bitgit.toml")).unwrap();
    let toml = toml.replacen(
        &format!("url = \"{}\"\n", api.url()),
        &format!(
            "url = \"{}\"\nrefs = {{ testing = \"staging\" }}\n",
            api.url()
        ),
        1,
    );
    std::fs::write(proj.join(".bitgit.toml"), toml).unwrap();
    let out = env.ok(
        &proj,
        &[
            "run",
            "T-1-testing",
            "--ref",
            "testing",
            "-b",
            "feat/T-1-testing",
            "--json",
        ],
    );
    let run: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(head(&repo_path(&run, "api")), api_testing);
    assert_eq!(head(&repo_path(&run, "web")), web_testing);
    assert_eq!(branch(&repo_path(&run, "api")), "feat/T-1-testing");
    let m = manifest(&proj, "T-1-testing");
    assert_eq!(m["ref"], "testing");
    assert_eq!(m["repos"][0]["base_ref"], "staging");
    assert_eq!(m["repos"][1]["base_ref"], "testing");

    let out = env.out(&proj, &["run", "T-1-testing", "--ref", "release"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "another --ref on an existing task"
    );
}

#[test]
fn rerun_without_repo_resumes_only_the_tasks_repos() {
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let proj = project(
        &api.root().join("proj"),
        &[("api", &api.url(), None), ("web", &web.url(), None)],
    );
    env.ok(&proj, &["run", "T-1", "--repo", "api"]);
    let again = env.run(&proj, "T-1");
    assert_eq!(again["resumed"], true);
    assert_eq!(again["repos"].as_array().unwrap().len(), 1, "{again}");
    assert!(!proj.join(".agents/T-1/web").exists());
    let more: Value =
        serde_json::from_str(&env.ok(&proj, &["run", "T-1", "--repo", "web", "--json"])).unwrap();
    assert_eq!(more["repos"][0]["name"], "web");
    assert!(proj.join(".agents/T-1/web").exists());
    assert_eq!(env.run(&proj, "T-1")["repos"].as_array().unwrap().len(), 2);
}

#[test]
fn run_records_every_clone_ready_and_recovers_a_crash_before_that() {
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let proj = project(
        &api.root().join("proj"),
        &[("api", &api.url(), None), ("web", &web.url(), None)],
    );
    env.run(&proj, "T-1");
    let file = proj.join(".agents/T-1/bitgit-task.json");
    let m: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    for r in m["repos"].as_array().unwrap() {
        assert_eq!(r["state"], "ready", "{m}");
        assert!(r["mode"].is_string(), "{m}");
        assert!(r["base_sha"].is_string(), "{m}");
    }

    // Killed after the clones were built, before they were recorded.
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace("\"ready\"", "\"pending\"")).unwrap();
    let marker = proj.join(".agents/T-1/web/kept.txt");
    std::fs::write(&marker, "x").unwrap();
    let again = env.run(&proj, "T-1");
    assert_eq!(again["resumed"], true);
    assert_eq!(again["repos"].as_array().unwrap().len(), 2, "{again}");
    assert!(marker.is_file(), "the clone was rebuilt");
    let m: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    for r in m["repos"].as_array().unwrap() {
        assert_eq!(r["state"], "ready", "{m}");
    }
}

#[test]
// Twenty repositories in one run.
#[ignore = "heavy"]
fn run_of_twenty_repos_works_with_few_open_files() {
    let remotes: Vec<TestRemote> = (0..20).map(|_| TestRemote::new()).collect();
    let env = Env::new(remotes[0].root());
    let names: Vec<String> = (0..20).map(|i| format!("r{i:02}")).collect();
    let urls: Vec<String> = remotes.iter().map(TestRemote::url).collect();
    let repos: Vec<(&str, &str, Option<&str>)> = names
        .iter()
        .zip(&urls)
        .map(|(n, u)| (n.as_str(), u.as_str(), None))
        .collect();
    let proj = project(&remotes[0].root().join("proj"), &repos);
    // Uncapped (one thread and git per repo at once) this ran out of files.
    let out = env
        .cmd_with(
            "sh",
            &proj,
            &["-c", "ulimit -n 64 && exec \"$0\" run T-1 --json", BIN],
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(!err.contains("open files"), "{err}");
    assert!(!err.contains("warning"), "{err}");
    let run: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(run["repos"].as_array().unwrap().len(), 20);
}

#[test]
fn resume_and_status_show_the_branch_checked_out() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    git(&clone, &["switch", "--quiet", "-c", "feat/T-1-mine"]);

    let out = env.ok(&proj, &["run", "T-1"]);
    assert!(out.contains("  api  feat/T-1-mine  "), "{out}");
    let run = env.run(&proj, "T-1");
    assert_eq!(run["repos"][0]["current_branch"], "feat/T-1-mine");
    assert_eq!(run["repos"][0]["branch"], "agent/T-1");
    let out = env.ok(&proj, &["status", "T-1"]);
    assert!(out.contains("api  ready  feat/T-1-mine  "), "{out}");
    git(&clone, &["switch", "--quiet", "--detach"]);
    assert!(env.ok(&proj, &["status", "T-1"]).contains("(detached)"));
}

#[test]
fn status_of_one_task_shows_only_its_stores_and_templates() {
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let proj = project(
        &api.root().join("proj"),
        &[("api", &api.url(), None), ("web", &web.url(), None)],
    );
    env.ok(&proj, &["run", "T-1", "--repo", "api"]);
    env.ok(&proj, &["run", "T-2", "--repo", "web"]);
    let api_id = RepoId::from_url(&api.url()).unwrap().to_string();
    let web_id = RepoId::from_url(&web.url()).unwrap().to_string();

    let all: Value = serde_json::from_str(&env.ok(&proj, &["status", "--json"])).unwrap();
    assert_eq!(all["stores"].as_array().unwrap().len(), 2);
    let one: Value = serde_json::from_str(&env.ok(&proj, &["status", "T-1", "--json"])).unwrap();
    let stores: Vec<&str> = one["stores"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(stores, [api_id.as_str()]);
    for t in one["templates"].as_array().unwrap() {
        assert!(t["name"].as_str().unwrap().starts_with(&api_id), "{one}");
    }
    let human = env.ok(&proj, &["status", "T-1"]);
    assert!(
        !human.contains(&web_id) && !human.contains("T-2"),
        "{human}"
    );
}

#[test]
fn run_twice_returns_the_same_workspace_with_changes_intact() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let first = env.run(&proj, "T-1");
    let clone = repo_path(&first, "api");
    std::fs::write(clone.join("wip.txt"), "not committed\n").unwrap();

    let second = env.run(&proj, "T-1");
    assert_eq!(second["cwd"], first["cwd"]);
    assert_eq!(second["resumed"], true);
    assert_eq!(second["repos"], first["repos"]);
    assert_eq!(
        std::fs::read_to_string(clone.join("wip.txt")).unwrap(),
        "not committed\n"
    );
}

#[test]
fn unknown_ref_creates_nothing_and_works_after_fixing_the_manifest() {
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let dir = api.root().join("proj");
    let proj = project(
        &dir,
        &[
            ("api", &api.url(), None),
            ("web", &web.url(), Some("no-such-branch")),
        ],
    );

    let out = env.out(&proj, &["run", "--task", "T-1", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.lines().next().unwrap().contains("1 of 2 repos failed"),
        "{err}"
    );
    assert!(err.contains("not found"), "{err}");
    // --json: nothing built, the failed repo named with its own error.
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["repos"], serde_json::json!([]), "{v}");
    assert_eq!(v["failed"][0]["name"], "web", "{v}");
    assert!(
        v["failed"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("not found"),
        "{v}"
    );
    assert!(
        v["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("1 of 2 repos failed"),
        "{v}"
    );
    let task_dir = proj.join(".agents/T-1");
    assert!(!task_dir.exists(), "nothing of the task is created");

    project(
        &dir,
        &[("api", &api.url(), None), ("web", &web.url(), Some("main"))],
    );
    let run = env.run(&proj, "T-1");
    assert_eq!(run["resumed"], false);
    assert_eq!(head(&repo_path(&run, "web")), web.sha("main"));
    assert_eq!(head(&repo_path(&run, "api")), api.sha("main"));
}

// ---------------------------------------------------------------------------
// done

#[test]
fn done_untouched_task_is_deleted_and_archived() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let run = env.run(&proj, "T-1");
    env.ok(&proj, &["done", "--task", "T-1"]);
    assert!(!Path::new(run["cwd"].as_str().unwrap()).exists());
    assert_eq!(env.archived(), 1);
    assert!(
        !git(remote.path(), &["branch", "--list"]).contains("agent/T-1"),
        "nothing pushed"
    );
}

#[test]
fn done_keeps_uncommitted_and_unpushed_work_until_pushed() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let run = env.run(&proj, "T-1");
    let clone = repo_path(&run, "api");

    std::fs::write(clone.join("wip.txt"), "x").unwrap();
    let out = env.out(&proj, &["done", "--task", "T-1"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("?? wip.txt"), "{}", stderr(&out));
    assert!(clone.join("wip.txt").exists());

    let sha = commit(&clone, "wip.txt", "my work");
    let out = env.out(&proj, &["done", "--task", "T-1"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains("unpushed commits (1)") && err.contains("my work"),
        "{err}"
    );
    assert!(clone.exists());
    assert_eq!(env.archived(), 0);

    env.ok(&proj, &["done", "--task", "T-1", "--push"]);
    assert!(!clone.exists());
    assert_eq!(remote.sha("refs/heads/agent/T-1"), sha);
    assert_eq!(env.archived(), 1);
}

#[test]
fn done_discard_prints_what_is_lost_then_deletes() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    commit(&clone, "a.txt", "doomed commit");
    std::fs::write(clone.join("b.txt"), "doomed file").unwrap();

    let out = env.ok(&proj, &["done", "--task", "T-1", "--discard"]);
    assert!(out.starts_with("discarding:"), "{out}");
    assert!(
        out.contains("doomed commit") && out.contains("?? b.txt"),
        "{out}"
    );
    assert!(!clone.exists());
    assert_eq!(env.archived(), 1);
}

#[test]
fn done_blocks_a_commit_left_behind_on_a_detached_head() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    git(&clone, &["checkout", "--quiet", "--detach"]);
    let sha = commit(&clone, "d.txt", "detached work");
    git(&clone, &["switch", "--quiet", "agent/T-1"]);

    let out = env.out(&proj, &["done", "--task", "T-1"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("would lose work"), "{err}");
    assert!(
        err.contains("detached work") && err.contains(&format!("git branch <name> {}", &sha[..12])),
        "{err}"
    );
    assert!(clone.exists());
    // Not a branch: --push has nothing to push and keeps blocking.
    assert_eq!(
        env.out(&proj, &["done", "--task", "T-1", "--push"])
            .status
            .code(),
        Some(1)
    );
    assert!(clone.exists());

    let out = env.ok(&proj, &["done", "--task", "T-1", "--discard"]);
    assert!(
        out.starts_with("discarding:") && out.contains("detached work"),
        "{out}"
    );
    assert!(!clone.exists());
}

#[test]
fn done_catches_same_size_edit_with_restored_mtime() {
    // Task clones use core.checkStat=minimal; tools that keep mtimes
    // (cp -p, rsync -t) can change a file invisibly to a plain git status.
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    let readme = clone.join("README.md");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let set_mtime = || {
        std::fs::File::options()
            .write(true)
            .open(&readme)
            .unwrap()
            .set_modified(old)
            .unwrap()
    };
    set_mtime();
    git(&clone, &["update-index", "-q", "--refresh"]); // index newer than the file
    let content = std::fs::read_to_string(&readme).unwrap();
    std::fs::write(&readme, content.to_uppercase()).unwrap();
    set_mtime();
    assert_eq!(
        git(&clone, &["status", "--porcelain"]),
        "",
        "plain status misses it"
    );

    let out = env.out(&proj, &["done", "--task", "T-1"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains(" M README.md"), "{}", stderr(&out));
    assert!(readme.exists());
    assert_eq!(env.archived(), 0);
}

#[test]
fn done_deletes_nothing_if_any_repo_is_unsafe() {
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let proj = project(
        &api.root().join("proj"),
        &[("api", &api.url(), None), ("web", &web.url(), None)],
    );
    let run = env.run(&proj, "T-1");
    std::fs::write(repo_path(&run, "web").join("wip.txt"), "x").unwrap();

    let out = env.out(&proj, &["done", "--task", "T-1"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).starts_with("bitgit: task T-1: web would lose work"));
    assert!(
        repo_path(&run, "api").exists(),
        "the clean repo is kept too"
    );
    assert!(repo_path(&run, "web").exists());
    assert!(proj.join(".agents/T-1/bitgit-task.json").exists());
    assert_eq!(env.archived(), 0);
}

/// A clone whose path cannot be looked at (here: under a directory without
/// search permission) is not "never created": done keeps the task and says
/// why; `--discard` lists it, like any repo it could not verify, then deletes.
#[test]
fn done_refuses_a_clone_it_cannot_look_at() {
    use std::os::unix::fs::PermissionsExt;
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    std::fs::write(clone.join("wip.txt"), "work").unwrap();
    // The manifest stays readable while the clone cannot be looked at.
    let file = proj.join(".agents/T-1/bitgit-task.json");
    let mode = |m| std::fs::set_permissions(&clone, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    if std::fs::read_dir(&clone).is_ok() {
        mode(0o755);
        eprintln!("skipping: permissions are not enforced (running as root?)");
        return;
    }

    let out = env.out(&proj, &["done", "T-1"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with("bitgit: task T-1: api would lose work; nothing deleted"),
        "{err}"
    );
    assert!(
        err.contains(&format!("{}:\n  cannot verify: ", clone.display()))
            && err.contains("Permission denied"),
        "{err}"
    );
    assert!(file.exists());
    assert_eq!(env.archived(), 0);

    let out = env.out(&proj, &["done", "T-1", "--discard"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    if clone.exists() {
        mode(0o755);
    }
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout.starts_with("discarding:\n"), "{stdout}");
    assert!(
        stdout.contains(&format!("{}:\n  cannot verify: ", clone.display())),
        "{stdout}"
    );
    assert!(!proj.join(".agents/T-1").exists());
    assert_eq!(env.archived(), 1);
}

/// What sits where nobody can look is not "nothing": `git status` skips a
/// directory it cannot open with only a warning, and a skip-worktree file
/// that cannot be looked at may still be there.
#[test]
fn done_refuses_work_in_a_directory_it_cannot_open() {
    use std::os::unix::fs::PermissionsExt;
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    // Not unwrapped: a done that wrongly deleted the directory must fail on
    // the assertions below, not here.
    let set = |d: &Path, m| {
        let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(m));
    };

    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    let secret = clone.join("secret");
    std::fs::create_dir(&secret).unwrap();
    std::fs::write(secret.join("notes.txt"), "work").unwrap();
    set(&secret, 0o000);
    if std::fs::read_dir(&secret).is_ok() {
        set(&secret, 0o755);
        eprintln!("skipping: permissions are not enforced (running as root?)");
        return;
    }
    let out = env.out(&proj, &["done", "T-1"]);
    set(&secret, 0o755);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("cannot verify: git could not open directory 'secret/'"),
        "{err}"
    );
    assert!(secret.join("notes.txt").exists());

    // A tracked file under an ignored directory: git status does not open
    // that directory, so only the skip-worktree check can see the edit.
    let clone = repo_path(&env.run(&proj, "T-2"), "api");
    let d = clone.join("d");
    std::fs::create_dir(&d).unwrap();
    std::fs::write(clone.join(".gitignore"), "d/\n").unwrap();
    std::fs::write(d.join("f"), "pushed\n").unwrap();
    git(&clone, &["add", ".gitignore"]);
    git(&clone, &["add", "-f", "d/f"]);
    commit(&clone, "g.txt", "d/f");
    git(&clone, &["push", "--quiet", "-u", "origin", "HEAD"]);
    git(&clone, &["update-index", "--skip-worktree", "d/f"]);
    std::fs::write(d.join("f"), "edited\n").unwrap();
    set(&d, 0o000);
    let out = env.out(&proj, &["done", "T-2"]);
    set(&d, 0o755);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("skip-worktree d/f"), "{err}");
    assert_eq!(std::fs::read_to_string(d.join("f")).unwrap(), "edited\n");
}

/// What bitgit did not put in the task directory (an agent's notes, a
/// skills directory) is work `done` would delete: it stops and lists it, and
/// pushes nothing. bitgit's own leftovers there do not count.
#[test]
fn done_stops_at_files_in_the_task_directory_bitgit_did_not_make() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);

    // bitgit's own: manifest, clone, <repo>.tmp, .trash-*, manifest temp file.
    let run = env.run(&proj, "T-1");
    let dir = PathBuf::from(run["cwd"].as_str().unwrap());
    std::fs::create_dir(dir.join("api.tmp")).unwrap();
    std::fs::create_dir(dir.join(".trash-abcdefghijkl")).unwrap();
    std::fs::write(dir.join(".bitgit-tmp-xyz"), "{").unwrap();
    std::fs::write(dir.join(".DS_Store"), "finder").unwrap(); // goes with the task
    env.ok(&proj, &["done", "T-1"]);

    let run = env.run(&proj, "T-2");
    let dir = PathBuf::from(run["cwd"].as_str().unwrap());
    let clone = repo_path(&run, "api");
    std::fs::write(dir.join("notes.md"), "plan").unwrap();
    std::fs::create_dir_all(dir.join("skills/bitgit")).unwrap();
    std::fs::write(dir.join("skills/bitgit/SKILL.md"), "skill").unwrap();
    std::fs::create_dir(dir.join("cache.tmp")).unwrap(); // not a repo's staging dir
    std::fs::write(dir.join(".DS_Store"), "finder").unwrap(); // not listed
    let listed = format!(
        "{}:\n  not made by bitgit (3):\n    cache.tmp/\n    notes.md\n    skills/\n",
        dir.display()
    );

    let out = env.out(&proj, &["done", "T-2"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with(
            "bitgit: task T-2: files not made by bitgit would lose work; nothing deleted\n"
        ),
        "{err}"
    );
    assert!(err.contains(&listed), "{err}");
    let hint = format!(
        "hint: move them out of '{}', then rerun bitgit done T-2; to delete them with the task, bitgit done T-2 --discard",
        dir.display()
    );
    let hint_line = err.lines().find(|l| l.starts_with("hint: ")).unwrap();
    assert_eq!(hint_line, hint, "{err}");
    assert!(dir.join("notes.md").exists());
    assert_eq!(env.archived(), 1);

    // A commit --push would fix: nothing is pushed while the files are there.
    commit(&clone, "a.txt", "unpushed");
    let out = env.out(&proj, &["done", "T-2", "--push"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(
            "bitgit: task T-2: api, files not made by bitgit would lose work; nothing deleted\n"
        ),
        "{err}"
    );
    assert!(
        err.contains("unpushed commits (1)") && err.contains(&listed),
        "{err}"
    );
    // The repo's commits would go too: no --discard, and --push kept.
    let hint_line = err.lines().find(|l| l.starts_with("hint: ")).unwrap();
    assert_eq!(
        hint_line,
        format!(
            "hint: move them out of '{}', then rerun bitgit done T-2 --push",
            dir.display()
        ),
        "{err}"
    );
    assert_eq!(
        git(
            remote.root(),
            &["ls-remote", &remote.url(), "refs/heads/agent/T-2"]
        ),
        "",
        "nothing pushed"
    );

    let out = env.out(&proj, &["done", "T-2", "--discard"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("discarding:\n") && stdout.contains(&listed),
        "{stdout}"
    );
    assert!(!dir.exists());
    assert_eq!(env.archived(), 2);
}

/// `cp -R src dst`, the way a user copies a project.
fn copy_tree(src: &Path, dst: &Path) {
    let st = Command::new("cp")
        .arg("-R")
        .arg(src)
        .arg(dst)
        .status()
        .unwrap();
    assert!(st.success());
}

#[test]
fn done_in_a_moved_project_checks_the_clones_it_deletes() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    commit(&clone, "a.txt", "unpushed work");
    let out = env.out(&proj, &["done", "--task", "T-1"]);
    assert_eq!(out.status.code(), Some(1), "in place: blocked");

    let moved = remote.root().join("moved");
    std::fs::rename(&proj, &moved).unwrap();
    let clone = moved.join(".agents/T-1/api");
    let out = env.out(&moved, &["done", "--task", "T-1"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("unpushed commits (1)") && err.contains("unpushed work"),
        "{err}"
    );
    assert!(err.contains(&clone.display().to_string()), "{err}");
    assert!(clone.join("a.txt").exists());
    assert_eq!(env.archived(), 0);

    // status there shows it, although only the old place is registered.
    let st: Value = serde_json::from_str(&env.ok(&moved, &["status", "--json"])).unwrap();
    let here: Vec<&Value> = st["projects"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["root"] == moved.to_str().unwrap())
        .collect();
    assert_eq!(here.len(), 1, "{st}");
    assert_eq!(
        here[0]["tasks"][0]["repos"][0]["path"],
        clone.to_str().unwrap(),
        "{st}"
    );
    assert_eq!(here[0]["tasks"][0]["repos"][0]["exists"], true, "{st}");

    // Continuing it works on the clone that is there.
    let run = env.run(&moved, "T-1");
    assert_eq!(repo_path(&run, "api"), clone);
    let out = env.ok(&moved, &["done", "--task", "T-1", "--discard"]);
    assert!(out.contains("unpushed work"), "{out}");
    assert!(!moved.join(".agents/T-1").exists());
}

#[test]
fn done_in_a_copied_project_leaves_the_original_alone() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let a = project(&remote.root().join("a"), &[("api", &remote.url(), None)]);
    let a_clone = repo_path(&env.run(&a, "T-2"), "api");
    let a_sha = commit(&a_clone, "a.txt", "work in a");
    let a_manifest = std::fs::read(a.join(".agents/T-2/bitgit-task.json")).unwrap();

    let c = remote.root().join("c");
    copy_tree(&a, &c);
    let c_clone = c.join(".agents/T-2/api");
    // Continuing it in the copy hands out the copy's clone.
    assert_eq!(repo_path(&env.run(&c, "T-2"), "api"), c_clone);
    let c_sha = commit(&c_clone, "c.txt", "work in c");
    let out = env.out(&c, &["done", "--task", "T-2"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("work in c") && err.contains(&c_clone.display().to_string()),
        "{err}"
    );
    assert_eq!(head(&c_clone), c_sha);

    let out = env.ok(&c, &["done", "--task", "T-2", "--discard"]);
    assert!(out.contains("work in c"), "{out}");
    assert!(!c.join(".agents/T-2").exists());
    // The original: its task, clone, commit and manifest as they were.
    assert_eq!(head(&a_clone), a_sha);
    assert!(a_clone.join("a.txt").exists() && !a_clone.join("c.txt").exists());
    assert_eq!(
        std::fs::read(a.join(".agents/T-2/bitgit-task.json")).unwrap(),
        a_manifest
    );
    let out = env.out(&a, &["done", "--task", "T-2"]);
    assert!(stderr(&out).contains("work in a"), "{}", stderr(&out));
}

#[test]
fn done_right_after_push_and_fetch_prune() {
    // The Store is within its TTL and has not seen the pushed branch, so the
    // agent's `git fetch --prune` (through the Store) deletes the fresh
    // tracking ref. done verifies with the remote and lets it pass.
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    env.long_ttl();
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    let sha = commit(&clone, "a.txt", "pushed work");
    git(&clone, &["push", "--quiet", "-u", "origin", "HEAD"]);
    assert_eq!(git(&clone, &["rev-parse", "origin/agent/T-1"]), sha);
    git(&clone, &["fetch", "--quiet", "--prune"]);
    let gone = Command::new("git")
        .arg("-C")
        .arg(&clone)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/remotes/origin/agent/T-1",
        ])
        .output()
        .unwrap();
    assert!(
        !gone.status.success(),
        "fetch --prune removed the tracking ref"
    );

    let out = env.out(&proj, &["done", "--task", "T-1"]);
    assert!(out.status.success(), "{}", stderr(&out));
    // Asking the remote is the one network step: its start and end lines.
    let err = stderr(&out);
    let lines: Vec<&str> = err.lines().collect();
    let start = format!("bitgit: checking api: {}", remote.url());
    assert_eq!(lines.len(), 2, "{err}");
    assert_eq!(lines[0], start);
    assert!(lines[1].starts_with(&format!("{start}: done in ")), "{err}");
    assert!(!clone.exists());
}

/// The `hint:` line of a failed command.
fn hint(out: &Output) -> String {
    stderr(out)
        .lines()
        .find_map(|l| l.strip_prefix("hint: "))
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn done_passes_after_task_branch_renamed_or_deleted() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);

    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    git(&clone, &["branch", "-m", "agent/T-1", "feat/T-1-renamed"]);
    env.ok(&proj, &["done", "--task", "T-1"]);
    assert!(!clone.exists());

    let clone = repo_path(&env.run(&proj, "T-2"), "api");
    git(&clone, &["switch", "--quiet", "-c", "fix/T-2-own"]);
    git(&clone, &["branch", "-D", "agent/T-2"]);
    env.ok(&proj, &["done", "--task", "T-2"]);
    assert!(!clone.exists());
}

#[test]
fn done_blocks_commit_on_own_branch_and_push_pushes_that_branch() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    git(
        &clone,
        &["switch", "--quiet", "-c", "feat/T-1-own", "origin/main"],
    );
    let sha = commit(&clone, "own.txt", "own work");

    let out = env.out(&proj, &["done", "--task", "T-1"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("own work"), "{}", stderr(&out));
    assert_eq!(
        hint(&out),
        "bitgit done T-1 --push (or --pr to open a pull request)"
    );

    env.ok(&proj, &["done", "--task", "T-1", "--push"]);
    assert!(!clone.exists());
    assert_eq!(remote.sha("refs/heads/feat/T-1-own"), sha);
    assert!(
        !git(remote.path(), &["branch", "--list"]).contains("agent/T-1"),
        "the untouched task branch is not pushed"
    );
}

#[test]
fn done_push_never_pushes_the_default_branch() {
    // An agent slips: a commit on its own branch, then one on main.
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-5"), "api");
    git(&clone, &["switch", "--quiet", "-c", "feat/T-5-own"]);
    let own = commit(&clone, "own.txt", "own work");
    git(&clone, &["switch", "--quiet", "main"]);
    let slip = commit(&clone, "slip.txt", "commit on main");
    let main_before = remote.sha("main");

    for args in [&["done", "T-5", "--push"][..], &["done", "T-5"]] {
        let out = env.out(&proj, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let err = stderr(&out);
        assert!(err.contains("--push will not push main"), "{err}");
        assert_eq!(
            hint(&out),
            format!(
                "git -C '{}' branch -m main T-5-main, then bitgit done T-5 --push",
                clone.display()
            )
        );
        assert_eq!(remote.sha("main"), main_before, "main untouched");
        assert!(
            !git(remote.path(), &["branch", "--list"]).contains("feat/T-5-own"),
            "nothing pushed when any branch is refused"
        );
        assert!(clone.exists());
    }

    // Following the hint fixes it.
    git(&clone, &["branch", "-m", "main", "T-5-main"]);
    env.ok(&proj, &["done", "T-5", "--push"]);
    assert_eq!(remote.sha("main"), main_before);
    assert_eq!(remote.sha("refs/heads/T-5-main"), slip);
    assert_eq!(remote.sha("refs/heads/feat/T-5-own"), own);
    assert!(!clone.exists());
}

#[test]
fn done_push_never_pushes_the_tasks_base_or_someone_elses_branch() {
    let remote = TestRemote::new();
    let base_before = side_branch(&remote, "staging");
    let other_before = side_branch(&remote, "feat/other");
    let env = Env::new(remote.root());
    let dir = remote.root().join("proj");
    let proj = project(&dir, &[("api", &remote.url(), None)]);
    let toml = std::fs::read_to_string(proj.join(".bitgit.toml")).unwrap();
    std::fs::write(
        proj.join(".bitgit.toml"),
        format!("{toml}refs = {{ testing = \"staging\" }}\n"),
    )
    .unwrap();

    // On the base branch the --ref alias points at.
    let clone = repo_path(
        &env.run_args(&proj, &["run", "T-1", "--ref", "testing", "--json"]),
        "api",
    );
    git(&clone, &["switch", "--quiet", "staging"]);
    commit(&clone, "t.txt", "commit on the base");
    let out = env.out(&proj, &["done", "T-1", "--push"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("--push will not push staging"),
        "{}",
        stderr(&out)
    );
    assert_eq!(remote.sha("refs/heads/staging"), base_before);

    // On a branch origin already has and this clone never pushed.
    let clone = repo_path(&env.run(&proj, "T-2"), "api");
    git(&clone, &["switch", "--quiet", "feat/other"]);
    commit(&clone, "o.txt", "commit on someone else's branch");
    let out = env.out(&proj, &["done", "T-2", "--push"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains(
            "--push will not push feat/other: origin already has it and this clone never pushed it"
        ),
        "{err}"
    );
    assert_eq!(remote.sha("refs/heads/feat/other"), other_before);
    assert!(clone.exists());
}

#[test]
fn done_push_still_pushes_own_and_already_pushed_branches() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(
        &env.run_args(&proj, &["run", "T-1", "-b", "feat/T-1-x", "--json"]),
        "api",
    );
    commit(&clone, "a.txt", "first");
    git(&clone, &["push", "--quiet", "-u", "origin", "HEAD"]);
    let second = commit(&clone, "b.txt", "second, not pushed yet");
    env.ok(&proj, &["done", "T-1", "--push"]);
    assert_eq!(remote.sha("refs/heads/feat/T-1-x"), second);
}

#[test]
fn done_right_after_pushing_own_branch_and_fetch_prune() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    env.long_ttl();
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    git(&clone, &["switch", "--quiet", "-c", "feat/T-1-own"]);
    commit(&clone, "a.txt", "pushed work");
    git(&clone, &["push", "--quiet", "-u", "origin", "HEAD"]);
    git(&clone, &["fetch", "--quiet", "--prune"]);
    let tracking = git(&clone, &["for-each-ref", "refs/remotes/origin/feat"]);
    assert_eq!(tracking, "", "fetch --prune removed the tracking ref");

    env.ok(&proj, &["done", "--task", "T-1"]);
    assert!(!clone.exists());
}

#[test]
fn done_hint_matches_the_reason() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    std::fs::write(clone.join("notes.txt"), "x").unwrap();
    let out = env.out(&proj, &["done", "--task", "T-1"]);
    assert_eq!(out.status.code(), Some(1));
    let h = hint(&out);
    assert_ne!(
        h, "bitgit done T-1 --push (or --pr to open a pull request)",
        "push cannot save an untracked file"
    );
    assert!(
        h.contains("commit") && h.contains("bitgit done T-1 --discard"),
        "{h}"
    );
}

/// Upstream of the current branch (`origin/x`), empty if none.
fn upstream(dir: &Path) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--abbrev-ref", "@{upstream}"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn run_b_on_a_pushed_branch_continues_it_per_repo() {
    // A PR branch exists on api only; a new task with -b picks it up.
    let api = TestRemote::new();
    let web = TestRemote::new();
    let pr_sha = side_branch(&api, "docs/plan");
    let env = Env::new(api.root());
    let proj = project(
        &api.root().join("proj"),
        &[("api", &api.url(), None), ("web", &web.url(), None)],
    );

    let out = env.out(&proj, &["run", "T-2", "-b", "docs/plan", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("api: continuing origin/docs/plan"), "{err}");
    assert!(!err.contains("web: continuing"), "{err}");
    let run: Value = serde_json::from_slice(&out.stdout).unwrap();
    let (a, w) = (repo_path(&run, "api"), repo_path(&run, "web"));
    assert_eq!(head(&a), pr_sha, "api starts at the pushed branch");
    assert_eq!(branch(&a), "docs/plan");
    assert_eq!(upstream(&a), "origin/docs/plan");
    assert_eq!(
        head(&w),
        web.sha("main"),
        "web starts a new branch from main"
    );
    assert_eq!(upstream(&w), "");
    let m = manifest(&proj, "T-2");
    assert_eq!(m["repos"][0]["continues"], pr_sha);
    assert!(m["repos"][1].get("continues").is_none(), "{m}");
    assert_eq!(m["repos"][0]["base_sha"], api.sha("main"));
    // Text output: the sha column is where the branch started, not base.
    let (pr12, main12) = (&pr_sha[..12], api.sha("main")[..12].to_string());
    for out in [
        env.ok(&proj, &["run", "T-2"]),
        env.ok(&proj, &["status", "T-2"]),
    ] {
        let line = out
            .lines()
            .find(|l| l.trim_start().starts_with("api "))
            .unwrap();
        assert!(line.contains(pr12) && !line.contains(&main12), "{out}");
    }

    // A commit on it: done asks for --push (or --pr), --push fast-forwards it.
    let new = commit(&a, "more.txt", "more on the PR");
    let out = env.out(&proj, &["done", "T-2"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        hint(&out),
        "bitgit done T-2 --push (or --pr to open a pull request)"
    );
    env.ok(&proj, &["done", "T-2", "--push"]);
    assert_eq!(api.sha("refs/heads/docs/plan"), new);
    assert!(!a.exists());
}

#[test]
fn run_right_after_done_push_sees_the_pushed_branch() {
    // The Store is within its TTL; done --push tells it about the push.
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    env.long_ttl();
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(
        &env.run_args(&proj, &["run", "T-1", "-b", "feat/x", "--json"]),
        "api",
    );
    let sha = commit(&clone, "a.txt", "first round");
    let store = env.store(&remote);
    let count = count_fetches(&store);
    let mark = store.fetched_at();
    env.ok(&proj, &["done", "T-1", "--push"]);
    // Taken from the task clone: no fetch from origin, and the Store is
    // not marked fresher than it is.
    assert_eq!(fetches(&count), 0);
    assert_eq!(store.fetched_at(), mark);
    assert_eq!(git(store.path(), &["rev-parse", "refs/heads/feat/x"]), sha);

    let again = repo_path(
        &env.run_args(&proj, &["run", "T-2", "-b", "feat/x", "--json"]),
        "api",
    );
    assert_eq!(head(&again), sha, "continues the branch just pushed");
    assert_eq!(upstream(&again), "origin/feat/x");
    assert_eq!(fetches(&count), 0);
}

#[test]
fn done_push_falls_back_to_fetching_when_the_store_cannot_fast_forward() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(
        &env.run_args(&proj, &["run", "T-1", "-b", "feat/y", "--json"]),
        "api",
    );
    let sha = commit(&clone, "a.txt", "mine");
    // The Store has an unrelated feat/y (as if origin's was rewritten).
    let store = env.store(&remote);
    let tree = git(store.path(), &["rev-parse", "main^{tree}"]);
    let other = git(store.path(), &["commit-tree", &tree, "-m", "other"]);
    git(store.path(), &["update-ref", "refs/heads/feat/y", &other]);
    let count = count_fetches(&store);

    let out = env.out(&proj, &["done", "T-1", "--push"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("bitgit: fetching origin for api: done in "),
        "{}",
        stderr(&out)
    );
    // The forced refresh: fetch, then ls-remote for the default branch.
    assert_eq!(fetches(&count), 2);
    assert_eq!(git(store.path(), &["rev-parse", "refs/heads/feat/y"]), sha);
}

#[test]
fn run_b_refuses_base_branches_and_existing_branches_with_ref() {
    let remote = TestRemote::new();
    side_branch(&remote, "staging");
    side_branch(&remote, "feat/pr");
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let toml = std::fs::read_to_string(proj.join(".bitgit.toml")).unwrap();
    std::fs::write(
        proj.join(".bitgit.toml"),
        format!("{toml}refs = {{ testing = \"staging\" }}\n"),
    )
    .unwrap();

    for b in ["main", "staging"] {
        let out = env.out(&proj, &["run", "T-1", "-b", b]);
        assert_eq!(out.status.code(), Some(1), "-b {b}");
        let err = stderr(&out);
        assert!(
            err.contains(&format!(
                "(api: -b {b} is this repo's default or base branch"
            )),
            "{err}"
        );
        assert!(
            hint(&out).contains("bitgit run T-1 -b <new branch>"),
            "{err}"
        );
        assert!(!proj.join(".agents/T-1").exists(), "nothing created");
    }

    let out = env.out(&proj, &["run", "T-1", "--ref", "testing", "-b", "feat/pr"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("feat/pr already exists on origin"), "{err}");
    assert!(hint(&out).contains("without --ref"), "{err}");
    assert!(!proj.join(".agents/T-1").exists(), "nothing created");
}

#[test]
fn done_push_continues_only_by_fast_forward() {
    let remote = TestRemote::new();
    side_branch(&remote, "docs/plan");
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(
        &env.run_args(&proj, &["run", "T-1", "-b", "docs/plan", "--json"]),
        "api",
    );
    commit(&clone, "mine.txt", "mine");
    // Someone else adds to the branch meanwhile.
    remote.checkout("docs/plan");
    let theirs = remote.commit("theirs.txt", "theirs");
    remote.checkout("main");

    let out = env.out(&proj, &["done", "T-1", "--push"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains(
            "--push will not push docs/plan: origin has commits on it this clone does not have"
        ),
        "{err}"
    );
    assert_eq!(
        hint(&out),
        format!(
            "git -C '{}' pull --rebase origin docs/plan, then bitgit done T-1 --push",
            clone.display()
        )
    );
    assert_eq!(remote.sha("refs/heads/docs/plan"), theirs, "never forced");
    assert!(clone.exists());
}

#[test]
fn done_hint_for_a_branch_origin_has_depends_on_fast_forward() {
    let remote = TestRemote::new();
    side_branch(&remote, "feat/other");
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);

    // switch tracks origin/feat/other: pushing it by hand is a fast-forward.
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    git(&clone, &["switch", "--quiet", "feat/other"]);
    commit(&clone, "o.txt", "on top of feat/other");
    let out = env.out(&proj, &["done", "T-1", "--push"]);
    assert_eq!(out.status.code(), Some(1));
    let q = format!("'{}'", clone.display());
    assert_eq!(
        hint(&out),
        format!("git -C {q} push origin feat/other, then bitgit done T-1")
    );

    // Same name, unrelated history: move the commits to a new branch.
    let clone = repo_path(&env.run(&proj, "T-2"), "api");
    git(
        &clone,
        &["switch", "--quiet", "-c", "feat/other", "origin/main"],
    );
    commit(&clone, "p.txt", "unrelated");
    let out = env.out(&proj, &["done", "T-2", "--push"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        hint(&out),
        format!(
            "git -C '{}' branch -m feat/other T-2-feat-other, then bitgit done T-2 --push",
            clone.display()
        )
    );
}

// ---------------------------------------------------------------------------
// Errors and edge cases

#[test]
fn run_across_volumes_fails_with_reason_and_hint() {
    // /dev is devfs (macOS) / devtmpfs (Linux): never the temp dir's volume.
    let remote = TestRemote::new();
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let home = Path::new("/dev/bitgit-e2e-home");
    assert_ne!(
        bitgit::fsprobe::device_of(Path::new("/dev")).unwrap(),
        bitgit::fsprobe::device_of(&proj).unwrap()
    );
    testutil::isolate();
    let out = Command::new(BIN)
        .args(["run", "--task", "T-1"])
        .current_dir(&proj)
        .env("BITGIT_HOME", home)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let err = stderr(&out);
    let lines: Vec<&str> = err.lines().collect();
    assert!(
        lines[0].starts_with("bitgit: BITGIT_HOME /dev/bitgit-e2e-home (volume /dev")
            && lines[0].contains("are on different volumes"),
        "{err}"
    );
    assert!(lines[1].starts_with("hint: export BITGIT_HOME="), "{err}");
    assert!(!home.exists());
    assert!(!proj.join(".agents").exists());
}

#[test]
fn credentials_in_urls_never_reach_the_output() {
    const SECRET: &str = "not-a-real-token";
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let url = format!("https://example-user:{SECRET}@127.0.0.1:9/org/repo.git");
    let proj = project(&remote.root().join("proj"), &[("api", &url, None)]);

    let mut cmd = env.cmd(&proj, &["run", "--task", "T-1"]);
    for v in [
        "http_proxy",
        "https_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "all_proxy",
    ] {
        cmd.env_remove(v);
    }
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains("https://***@127.0.0.1:9/org/repo.git"),
        "{err}"
    );
    assert!(!err.contains(SECRET), "{err}");
    assert!(!proj.join(".agents/T-1").exists());

    // Same URL, now reachable (git rewrites it to the TestRemote).
    let mut cmd = env.cmd(&proj, &["run", "--task", "T-1"]);
    cmd.env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            format!("url.{}.insteadOf", remote.url()),
        )
        .env("GIT_CONFIG_VALUE_0", &url);
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out));
    assert!(!all.contains(SECRET), "{all}");

    for args in [
        &["status"][..],
        &["status", "--json"],
        &["status", "--task", "T-1"],
    ] {
        let out = env.out(&proj, args);
        let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out));
        assert!(out.status.success() && all.contains("***@"), "{all}");
        assert!(!all.contains(SECRET), "{args:?}: {all}");
    }
    // The manifest keeps the URL as configured.
    let manifest = std::fs::read_to_string(proj.join(".agents/T-1/bitgit-task.json")).unwrap();
    assert!(manifest.contains(SECRET));
}

#[test]
fn upload_pack_path_with_spaces_is_quoted() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let dir = remote.root().join("bin dir's copy");
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("bitgit");
    std::fs::copy(BIN, &bin).unwrap();

    // Linux: a child forked by another test thread may still hold the copy's
    // write fd until it execs, so exec fails with ETXTBSY for a moment.
    let out = (0..100)
        .find_map(|_| {
            match env
                .cmd_with(&bin, &proj, &["run", "--task", "T-1", "--json"])
                .output()
            {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    None
                }
                res => Some(res.unwrap()),
            }
        })
        .expect("still ETXTBSY after 2s");
    assert!(out.status.success(), "{}", stderr(&out));
    let run: Value = serde_json::from_slice(&out.stdout).unwrap();
    let clone = repo_path(&run, "api");
    let up = git(&clone, &["config", "remote.origin.uploadpack"]);
    assert!(
        up.ends_with(" upload-pack") && up.contains("bin dir"),
        "{up}"
    );

    let new = remote.commit("new.txt", "new\n");
    age(&env.store(&remote));
    git(&clone, &["pull", "--quiet", "origin", "main"]);
    assert_eq!(head(&clone), new);
}

#[test]
fn init_writes_manifest_once_and_sync_refreshes() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let dir = remote.root().join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["clone", "--quiet", &remote.url(), "api"]);

    let out = env.ok(&dir, &["init"]);
    assert!(out.contains("api"), "{out}");
    let toml = std::fs::read_to_string(dir.join(".bitgit.toml")).unwrap();
    assert!(
        toml.contains(&format!("url = \"{}\"", remote.url())),
        "{toml}"
    );
    let again = env.out(&dir, &["init"]);
    assert_eq!(again.status.code(), Some(1));
    assert!(stderr(&again).contains("already exists"));
    assert_eq!(
        std::fs::read_to_string(dir.join(".bitgit.toml")).unwrap(),
        toml
    );

    let run = env.run(&dir, "T-1");
    assert_eq!(head(&repo_path(&run, "api")), remote.sha("main"));

    let new = remote.commit("new.txt", "new\n");
    let out = env.ok(&dir, &["sync"]);
    let paths = Paths::new(&env.home);
    let store = env.store(&remote);
    assert_eq!(store.resolve("main").unwrap(), new);
    // Templates exist only on volumes with copy-on-write (tmpfs, ext4: none).
    if support::expect_cow(bitgit::fsprobe::cow_supported(&paths, &env.home, false).unwrap()) {
        assert!(
            out.contains("api: store fetched, template refreshed"),
            "{out}"
        );
        assert_eq!(head(&paths.template(&store.id().clone(), None)), new);
    } else {
        assert!(out.contains("api: store fetched, no template"), "{out}");
    }
}

/// `.bitgit.toml` with `api` (whose template setup fails once `flag`
/// exists) and, if given, a repo `gone` at a URL that does not exist.
fn setup_project(dir: &Path, api: &str, flag: &Path, gone: Option<&str>) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let mut toml = format!(
        "[project]\nname = \"p\"\n\n[[repo]]\nname = \"api\"\nurl = \"{api}\"\nsetup = \"test ! -e '{}' || {{ echo boom-setup >&2; exit 3; }}\"\n",
        flag.display()
    );
    if let Some(g) = gone {
        toml.push_str(&format!("\n[[repo]]\nname = \"gone\"\nurl = \"{g}\"\n"));
    }
    std::fs::write(dir.join(".bitgit.toml"), toml).unwrap();
    dir.canonicalize().unwrap()
}

#[test]
fn run_json_failure_lists_built_repos_and_names_the_failed_one() {
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let flag = api.root().join("flag");
    std::fs::write(&flag, "").unwrap();
    let dir = setup_project(&api.root().join("proj"), &web.url(), &flag, None);
    // web's setup fails; api has none.
    let toml = std::fs::read_to_string(dir.join(".bitgit.toml"))
        .unwrap()
        .replace("name = \"api\"", "name = \"web\"");
    std::fs::write(
        dir.join(".bitgit.toml"),
        format!(
            "{toml}\n[[repo]]\nname = \"api\"\nurl = \"{}\"\n",
            api.url()
        ),
    )
    .unwrap();

    let out = env.out(&dir, &["run", "T-1", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).expect("stdout is one JSON value");
    // Templates (and so setup) exist only on volumes with copy-on-write.
    if !support::expect_cow(
        bitgit::fsprobe::cow_supported(&Paths::new(&env.home), &env.home, false).unwrap(),
    ) {
        assert!(out.status.success(), "{}", stderr(&out));
        return;
    }
    assert_eq!(out.status.code(), Some(1), "{v}");
    let err = &v["error"];
    assert!(
        err["reason"]
            .as_str()
            .unwrap()
            .starts_with("1 of 2 repos failed (web: "),
        "{v}"
    );
    assert!(!err["hint"].as_str().unwrap().is_empty(), "{v}");
    assert!(
        err["detail"].as_str().unwrap().contains("boom-setup"),
        "{v}"
    );
    // Only built repos are in `repos`, each path a real clone.
    let names: Vec<&str> = v["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["api"], "{v}");
    assert!(repo_path(&v, "api").join(".git").exists());
    assert_eq!(v["task"], "T-1");
    assert_eq!(v["resumed"], false);
    let failed = v["failed"].as_array().unwrap();
    assert_eq!(failed.len(), 1, "{v}");
    assert_eq!(failed[0]["name"], "web");
    assert!(
        failed[0]["reason"].as_str().unwrap().contains("setup"),
        "{v}"
    );
    assert!(
        failed[0]["detail"].as_str().unwrap().contains("boom-setup"),
        "{v}"
    );
    // stderr unchanged: reason, hint, then the detail.
    let e = stderr(&out);
    assert!(e.starts_with("bitgit: 1 of 2 repos failed"), "{e}");
    assert!(e.lines().nth(1).unwrap().starts_with("hint: "), "{e}");
    assert!(e.contains("boom-setup"), "{e}");
}

#[test]
fn run_json_failure_before_any_repo_is_the_task_and_error() {
    let api = TestRemote::new();
    let env = Env::new(api.root());
    let proj = project(&api.root().join("proj"), &[("api", &api.url(), None)]);
    let out = env.out(&proj, &["run", "a/b", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).expect("stdout is one JSON value");
    assert_eq!(v.as_object().unwrap().len(), 2, "{v}");
    assert_eq!(v["task"], "a/b");
    assert!(!v["error"]["reason"].as_str().unwrap().is_empty(), "{v}");
    assert_eq!(
        v["error"]["hint"],
        "task ids are letters, digits, '-', '_' and '.'"
    );
    assert!(stderr(&out).starts_with("bitgit: "));
}

#[test]
fn sync_json_reports_each_repo_and_keeps_the_setup_stderr() {
    let api = TestRemote::new();
    let env = Env::new(api.root());
    let flag = api.root().join("flag");
    let gone = api.root().join("gone.git").display().to_string();
    let dir = api.root().join("proj");
    let proj = setup_project(&dir, &api.url(), &flag, Some(&gone));
    env.ok(&proj, &["run", "T-1", "--repo", "api"]);
    let cow = support::expect_cow(
        bitgit::fsprobe::cow_supported(&Paths::new(&env.home), &env.home, false).unwrap(),
    );

    // The template is behind and its setup now fails; gone cannot be fetched.
    std::fs::write(&flag, "").unwrap();
    api.commit("new.txt", "new\n");
    let out = env.out(&proj, &["sync", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let v: Value = serde_json::from_slice(&out.stdout).expect("stdout is one JSON value");
    let err = &v["error"];
    assert!(
        err["reason"]
            .as_str()
            .unwrap()
            .contains("repos failed to sync"),
        "{v}"
    );
    assert!(!err["hint"].as_str().unwrap().is_empty(), "{v}");
    let repos = v["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 2, "{v}");
    assert_eq!(repos[1]["name"], "gone");
    assert_eq!(repos[1]["ok"], false);
    assert!(
        !repos[1]["error"]["reason"].as_str().unwrap().is_empty(),
        "{v}"
    );
    assert!(repos[1].get("store").is_none(), "{v}");
    assert_eq!(repos[0]["name"], "api");
    if cow {
        assert_eq!(repos[0]["ok"], false, "{v}");
        assert!(
            repos[0]["error"]["detail"]
                .as_str()
                .unwrap()
                .contains("boom-setup"),
            "{v}"
        );
        // The human output keeps setup's stderr too.
        assert!(stderr(&out).contains("boom-setup"), "{}", stderr(&out));
        assert!(err["reason"].as_str().unwrap().starts_with("2 of 2"), "{v}");
    } else {
        assert_eq!(repos[0]["ok"], true, "{v}");
        assert_eq!(repos[0]["template"], "no template", "{v}");
    }

    // Success: one entry per repo, no `error`.
    setup_project(&dir, &api.url(), &flag, None);
    std::fs::remove_file(&flag).unwrap();
    let v: Value = serde_json::from_str(&env.ok(&proj, &["sync", "--json"])).unwrap();
    assert!(v.get("error").is_none(), "{v}");
    assert_eq!(v["repos"][0]["name"], "api");
    assert_eq!(v["repos"][0]["ok"], true);
    assert_eq!(v["repos"][0]["store"], "store fetched", "{v}");
    assert!(v["repos"][0]["template"].is_string(), "{v}");
    assert!(v["repos"][0].get("error").is_none(), "{v}");
}

#[test]
fn sync_fetches_each_store_once_and_reports_in_manifest_order() {
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let gone = api.root().join("gone.git").display().to_string();
    let proj = project(
        &api.root().join("proj"),
        &[
            ("web", &web.url(), None),
            ("api", &api.url(), None),
            ("api-again", &api.url(), None),
            ("gone", &gone, None),
        ],
    );
    let new = api.commit("new.txt", "new\n");
    let out = env.out(&proj, &["sync"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let lines: Vec<String> = String::from_utf8(out.stdout.clone())
        .unwrap()
        .lines()
        .map(|l| l.split(',').next().unwrap().to_owned())
        .collect();
    assert_eq!(
        lines,
        [
            "web: store created",
            "api: store created",
            "api-again: store already synced"
        ]
    );
    assert!(stderr(&out).contains("1 of 4 repos failed to sync"));
    assert_eq!(env.store(&api).resolve("main").unwrap(), new);
}

#[test]
fn init_skips_worktrees_and_second_clones_of_a_repo() {
    // A worktree layout: main clones plus linked worktrees (a `.git` file) and a
    // second clone of the same repo.
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let dir = api.root().join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["clone", "--quiet", &api.url(), "api"]);
    git(&dir, &["clone", "--quiet", &api.url(), "api2"]);
    git(&dir, &["clone", "--quiet", &web.url(), "web"]);
    git(
        &dir.join("api"),
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "feat/x",
            "../api-feat-x",
        ],
    );

    env.ok(&dir, &["init"]);
    let toml = std::fs::read_to_string(dir.join(".bitgit.toml")).unwrap();
    let m = bitgit::config::ProjectManifest::parse(&toml).unwrap();
    let names: Vec<&str> = m.repos.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["api", "web"], "{toml}");
}

#[test]
fn projects_spelling_one_repo_differently_each_push_to_their_own_url() {
    // Both spellings normalize to one repo id, so one Store and one shared
    // template; git rewrites both to the TestRemote.
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let https = "https://github.com/acme/api";
    let ssh = "git@github.com:acme/api.git";
    let run = |proj: &Path| -> PathBuf {
        let out = env
            .cmd(proj, &["run", "--task", "T-1", "--json"])
            .env("GIT_CONFIG_COUNT", "2")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.{}.insteadOf", remote.url()),
            )
            .env("GIT_CONFIG_VALUE_0", https)
            .env(
                "GIT_CONFIG_KEY_1",
                format!("url.{}.insteadOf", remote.url()),
            )
            .env("GIT_CONFIG_VALUE_1", ssh)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        repo_path(&serde_json::from_slice(&out.stdout).unwrap(), "api")
    };
    let first = run(&project(&remote.root().join("a"), &[("api", https, None)]));
    let second = run(&project(&remote.root().join("b"), &[("api", ssh, None)]));
    assert_eq!(store_dirs(&env).len(), 1);
    // `config` shows the raw values, not rewritten by insteadOf.
    for (clone, url) in [(&first, https), (&second, ssh)] {
        assert_eq!(git(clone, &["config", "remote.origin.pushurl"]), url);
    }
}

#[test]
fn closed_stdout_ends_quietly_without_panic() {
    // `bitgit run --task X | true`: the reader is gone before bitgit prints.
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("p"), &[("api", &remote.url(), None)]);
    let mut child = env
        .cmd(&proj, &["run", "--task", "T-1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    let err = stderr(&out);
    assert!(!err.contains("panicked"), "{err}");
    assert_ne!(out.status.code(), Some(101), "{err}");
    assert!(err.is_empty(), "{err}");
    // The work was done before printing: the next run resumes it.
    let again = env.out(&proj, &["run", "--task", "T-1"]);
    assert!(again.status.success());
    assert!(stderr(&again).contains("resuming"), "{}", stderr(&again));
}

/// Starts `done <task> --push` for every task at once.
fn concurrent_done_push(env: &Env, proj: &Path, tasks: &[&str]) -> Vec<Output> {
    let children = tasks
        .iter()
        .map(|t| {
            env.cmd(proj, &["done", t, "--push"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    wait_all(children)
}

#[test]
fn concurrent_done_push_of_two_branches_of_one_repo() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let mut shas = Vec::new();
    for (task, b) in [("T-1", "feat/one"), ("T-2", "feat/two")] {
        let clone = repo_path(
            &env.run_args(&proj, &["run", task, "-b", b, "--json"]),
            "api",
        );
        shas.push(commit(&clone, &format!("{task}.txt"), task));
    }
    let store = env.store(&remote);
    let count = count_fetches(&store);

    for out in concurrent_done_push(&env, &proj, &["T-1", "T-2"]) {
        assert!(out.status.success(), "{}", stderr(&out));
    }
    // Both pushed, both in the Store (one after the other under its lock),
    // without a fetch from origin.
    for (b, sha) in ["feat/one", "feat/two"].iter().zip(&shas) {
        assert_eq!(&remote.sha(&format!("refs/heads/{b}")), sha);
        assert_eq!(
            &git(store.path(), &["rev-parse", &format!("refs/heads/{b}")]),
            sha
        );
    }
    assert_eq!(fetches(&count), 0);
    assert_eq!(env.archived(), 2);

    for (task, (b, sha)) in ["T-3", "T-4"]
        .iter()
        .zip(["feat/one", "feat/two"].iter().zip(&shas))
    {
        let again = repo_path(
            &env.run_args(&proj, &["run", task, "-b", b, "--json"]),
            "api",
        );
        assert_eq!(&head(&again), sha, "{b} continues");
        assert_eq!(upstream(&again), format!("origin/{b}"));
    }
}

#[test]
fn concurrent_done_push_of_one_branch_name_pushes_only_one() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let mut clones = Vec::new();
    for task in ["T-1", "T-2"] {
        let clone = repo_path(
            &env.run_args(&proj, &["run", task, "-b", "feat/same", "--json"]),
            "api",
        );
        let sha = commit(&clone, &format!("{task}.txt"), task);
        clones.push((clone, sha));
    }

    let outs = concurrent_done_push(&env, &proj, &["T-1", "T-2"]);
    let ok: Vec<bool> = outs.iter().map(|o| o.status.success()).collect();
    assert_eq!(ok.iter().filter(|&&s| s).count(), 1, "{ok:?}");
    let (won, lost) = if ok[0] { (0, 1) } else { (1, 0) };
    assert_eq!(outs[lost].status.code(), Some(1), "{}", stderr(&outs[lost]));
    // The winner's commit is on origin, not overwritten (no force).
    assert_eq!(remote.sha("refs/heads/feat/same"), clones[won].1);
    // The loser's task is kept as it was: its commit, its branch.
    let (clone, sha) = &clones[lost];
    assert_eq!(head(clone), *sha);
    assert_eq!(branch(clone), "feat/same");
    assert_eq!(git(clone, &["status", "--porcelain"]), "");
    assert!(!clones[won].0.exists());
    assert_eq!(env.archived(), 1);
}

#[test]
fn gc_archives_the_manifest_of_a_task_done_left_in_the_trash() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    env.run(&proj, "T-1");
    let agents = proj.join(".agents");
    // As if `done` was killed right after renaming the task directory away.
    std::fs::rename(agents.join("T-1"), agents.join(".trash-killedindone")).unwrap();
    let doctor = env.ok(&proj, &["doctor"]);
    assert!(doctor.contains(".trash-killedindone"), "{doctor}");
    env.ok(&proj, &["gc"]);
    assert_eq!(std::fs::read_dir(&agents).unwrap().count(), 0);
    let archived: Vec<String> = std::fs::read_dir(env.home.join("archive"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        archived.len() == 1 && archived[0].contains("-T-1-"),
        "{archived:?}"
    );
}

/// A trash directory whose manifest cannot be looked at is kept, not
/// deleted unarchived; once it can be read, gc archives it as usual.
#[test]
fn gc_keeps_a_trashed_task_whose_manifest_it_cannot_look_at() {
    use std::os::unix::fs::PermissionsExt;
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    env.run(&proj, "T-1");
    let agents = proj.join(".agents");
    let trash = agents.join(".trash-killedindone");
    std::fs::rename(agents.join("T-1"), &trash).unwrap();
    let mode = |m| {
        let _ = std::fs::set_permissions(&trash, std::fs::Permissions::from_mode(m));
    };
    mode(0o600);
    if trash.join("bitgit-task.json").symlink_metadata().is_ok() {
        mode(0o755);
        eprintln!("skipping: permissions are not enforced (running as root?)");
        return;
    }

    let out = env.out(&proj, &["gc", "--json"]);
    mode(0o755);
    assert!(out.status.success(), "{}", stderr(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let skipped = v["skipped"].as_array().unwrap();
    assert!(
        skipped.iter().any(|s| s["path"] == trash.to_str().unwrap()
            && s["reason"]
                .as_str()
                .unwrap()
                .contains("task manifest not archived: cannot read")),
        "{v}"
    );
    assert!(trash.join("bitgit-task.json").is_file());
    assert_eq!(env.archived(), 0);

    env.ok(&proj, &["gc"]);
    assert!(!trash.exists());
    assert_eq!(env.archived(), 1);
}

#[test]
fn done_keeps_the_task_when_its_manifest_cannot_be_archived() {
    use std::os::unix::fs::PermissionsExt;
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    let archive = env.home.join("archive");
    std::fs::create_dir_all(&archive).unwrap();
    std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o500)).unwrap();

    let out = env.out(&proj, &["done", "--task", "T-1"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(proj.join(".agents/T-1/bitgit-task.json").is_file());
    assert!(clone.join(".git").is_dir());
    let left: Vec<_> = std::fs::read_dir(proj.join(".agents")).unwrap().collect();
    assert_eq!(left.len(), 1, "a .trash-* stayed behind");

    std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o700)).unwrap();
    env.ok(&proj, &["done", "--task", "T-1"]);
    assert_eq!(env.archived(), 1);
    assert!(!proj.join(".agents/T-1").exists());
}

#[test]
fn doctor_reports_a_task_directory_without_its_manifest_and_gc_keeps_it() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    // What an older bitgit left when killed between archiving and renaming.
    std::fs::create_dir_all(env.home.join("archive")).unwrap();
    std::fs::rename(
        proj.join(".agents/T-1/bitgit-task.json"),
        env.home.join("archive/old.json"),
    )
    .unwrap();

    let out = env.ok(&proj, &["doctor"]);
    assert!(out.contains("bitgit clones but no manifest"), "{out}");
    assert!(
        out.contains(&format!("git -C '{}' status", clone.display())) && out.contains("rm -rf"),
        "{out}"
    );
    let gc: Value = serde_json::from_str(&env.ok(&proj, &["gc", "--json"])).unwrap();
    assert!(gc["skipped"].to_string().contains("no manifest"), "{gc}");
    assert!(clone.join(".git").is_dir());
}

#[test]
fn doctor_fails_on_an_unreadable_task_manifest_and_says_what_to_do() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    let m = proj.join(".agents/T-1/bitgit-task.json");
    let text = std::fs::read(&m).unwrap();
    std::fs::write(&m, &text[..100]).unwrap();

    let run = env.out(&proj, &["run", "--task", "T-1"]);
    assert_eq!(run.status.code(), Some(1));
    assert!(stderr(&run).contains("bitgit doctor"), "{}", stderr(&run));
    let out = env.out(&proj, &["doctor"]);
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("FAIL  residue: task manifest is unreadable"),
        "{text}"
    );
    assert!(
        text.contains(&format!("git -C '{}' status", clone.display())) && text.contains("rm -rf"),
        "{text}"
    );
    let gc: Value = serde_json::from_str(&env.ok(&proj, &["gc", "--json"])).unwrap();
    assert!(gc["skipped"].to_string().contains("unreadable"), "{gc}");
    assert!(clone.join(".git").is_dir());
}

/// A file the owner cannot delete without root on Linux, so macOS only.
#[cfg(target_os = "macos")]
#[test]
fn a_failed_background_delete_is_explained_by_doctor() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let clone = repo_path(&env.run(&proj, "T-1"), "api");
    let stuck = clone.join("stuck.txt");
    std::fs::write(&stuck, "x").unwrap();
    git(&clone, &["add", "stuck.txt"]);
    git(&clone, &["commit", "-qm", "stuck"]);
    git(
        &clone,
        &["push", "-q", "origin", "HEAD:refs/heads/agent/T-1"],
    );
    let chflags = |flag: &str, path: &Path| {
        let ok = Command::new("chflags")
            .arg(flag)
            .arg(path)
            .status()
            .unwrap();
        assert!(ok.success());
    };
    chflags("uchg", &stuck);

    env.ok(&proj, &["done", "--task", "T-1"]);
    let trash = || {
        std::fs::read_dir(proj.join(".agents"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".trash-")
            })
    };
    let t = trash().expect("the immutable file keeps the trash");
    // Wait for the background deleter to give up.
    let mut doctor = String::new();
    for _ in 0..100 {
        doctor = env.ok(&proj, &["doctor"]);
        if doctor.contains("did not finish") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        doctor.contains("background delete did not finish: cannot delete")
            && doctor.contains("stuck.txt"),
        "{doctor}"
    );
    let moved = t.join("api/stuck.txt");
    chflags("nouchg", &moved);
    // This trash's own lock: gc's template rebuild may still be deleting the
    // old template in the background, holding a trash lock of its own.
    let suffix = t.file_name().unwrap().to_string_lossy();
    let lock = env.home.join("locks").join(format!(
        "trash-{}.lock",
        suffix.strip_prefix(".trash-").unwrap()
    ));
    assert!(lock.exists(), "{}", lock.display());
    env.ok(&proj, &["gc"]);
    assert!(trash().is_none());
    assert!(!lock.exists(), "{}", lock.display());
}

#[test]
fn run_says_so_when_git_is_not_on_path() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let out = env
        .cmd(&proj, &["run", "--task", "T-1"])
        .env("PATH", remote.root().join("no-such-dir"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        "bitgit: git is not on PATH\nhint: install git 2.36 or later, or add it to PATH\n"
    );
    assert!(!proj.join(".agents").exists());
}

// ---------------------------------------------------------------------------
// ssh options for bitgit's own remote calls

/// A fake `ssh` first on PATH: logs its arguments, one line per call, then
/// runs the remote git command locally.
fn fake_ssh(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = dir.join("ssh.log");
    let ssh = bin.join("ssh");
    std::fs::write(
        &ssh,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nfor last; do :; done\neval \"git ${{last#git-}}\"\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

fn ssh_calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Runs `args` with the fake ssh on PATH and `vars` set; returns the calls.
fn with_fake_ssh(
    env: &Env,
    proj: &Path,
    args: &[&str],
    bin: &Path,
    vars: &[(&str, String)],
) -> Output {
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let mut cmd = env.cmd(proj, args);
    cmd.env("PATH", path);
    for (k, v) in vars {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    out
}

/// A project in `dir` whose one repo is `remote` behind an ssh URL.
fn ssh_project(remote: &TestRemote, dir: &Path) -> PathBuf {
    let url = format!("ssh://git@fake.invalid{}", remote.path().display());
    project(&dir.join("proj"), &[("api", &url, None)])
}

#[test]
fn own_ssh_calls_get_batch_mode_and_connection_reuse() {
    let remote = TestRemote::new();
    let (bin, log) = fake_ssh(remote.root());
    // A short home, so the socket path fits on every platform, and the
    // project beside it (on Linux /tmp can be another volume than TMPDIR).
    let tmp = tempfile::Builder::new()
        .prefix("bg")
        .tempdir_in("/tmp")
        .unwrap();
    let short = tmp.path().canonicalize().unwrap();
    let env = Env {
        home: short.join("h"),
    };
    let proj = ssh_project(&remote, &short);
    let out = with_fake_ssh(&env, &proj, &["run", "--task", "T-1", "--json"], &bin, &[]);
    let clone = repo_path(&serde_json::from_slice(&out.stdout).unwrap(), "api");
    let sha = commit(&clone, "a.txt", "work");
    with_fake_ssh(&env, &proj, &["done", "--task", "T-1", "--push"], &bin, &[]);
    assert_eq!(remote.sha("refs/heads/agent/T-1"), sha);

    let calls = ssh_calls(&log);
    let sockets = env.home.join("ssh");
    // Store: ls-remote and fetch; done: ls-remote and push.
    assert!(calls.len() >= 4, "{calls:#?}");
    for c in &calls {
        for opt in [
            "-o BatchMode=yes".to_owned(),
            "-o ControlMaster=auto".to_owned(),
            format!("-o ControlPath={}/%C", sockets.display()),
            "-o ControlPersist=60s".to_owned(),
        ] {
            assert!(c.contains(&opt), "{opt} missing in {c}");
        }
    }
    assert!(calls.iter().any(|c| c.contains("git-receive-pack")));
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&sockets).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn own_ssh_options_step_aside() {
    let remote = TestRemote::new();
    let (bin, log) = fake_ssh(remote.root());
    let fake = bin.join("ssh").display().to_string();
    let long = remote.root().join("x".repeat(80));
    // (case, home, variables, BatchMode expected); reuse never.
    let cases = [
        ("socket path too long", long.clone(), vec![], true),
        (
            "switched off",
            remote.root().join("h1"),
            vec![("BITGIT_SSH_MUX", "0".into())],
            false,
        ),
        (
            "GIT_SSH_COMMAND",
            remote.root().join("h2"),
            vec![("GIT_SSH_COMMAND", fake.clone())],
            false,
        ),
        (
            "GIT_SSH",
            remote.root().join("h3"),
            vec![("GIT_SSH", fake.clone())],
            false,
        ),
        (
            "core.sshCommand",
            remote.root().join("h4"),
            vec![
                ("GIT_CONFIG_COUNT", "1".into()),
                ("GIT_CONFIG_KEY_0", "core.sshCommand".into()),
                ("GIT_CONFIG_VALUE_0", fake.clone()),
            ],
            false,
        ),
    ];
    let proj = ssh_project(&remote, remote.root());
    for (case, home, vars, batch) in cases {
        let _ = std::fs::remove_file(&log);
        let env = Env { home: home.clone() };
        with_fake_ssh(&env, &proj, &["run", "--task", "T-1"], &bin, &vars);
        let calls = ssh_calls(&log);
        assert!(!calls.is_empty(), "{case}: ssh not called");
        for c in &calls {
            assert_eq!(c.contains("BatchMode=yes"), batch, "{case}: {c}");
            assert!(!c.contains("ControlMaster"), "{case}: {c}");
        }
        assert!(!home.join("ssh").exists(), "{case}");
        std::fs::remove_dir_all(proj.join(".agents")).unwrap();
    }
}

#[test]
fn a_refused_ssh_login_explains_batch_mode() {
    use std::os::unix::fs::PermissionsExt;
    let remote = TestRemote::new();
    let bin = remote.root().join("denybin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(
        bin.join("ssh"),
        "#!/bin/sh\necho 'git@fake.invalid: Permission denied (publickey).' >&2\nexit 255\n",
    )
    .unwrap();
    std::fs::set_permissions(bin.join("ssh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = Env::new(remote.root());
    let proj = ssh_project(&remote, remote.root());
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let err = |mux: &str| {
        let out = env
            .cmd(&proj, &["run", "--task", "T-1"])
            .env("PATH", &path)
            .env("BITGIT_SSH_MUX", mux)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        stderr(&out)
    };
    let on = err("1");
    assert!(
        on.contains("BatchMode=yes") && on.contains("ssh-add") && on.contains("BITGIT_SSH_MUX=0"),
        "{on}"
    );
    assert!(!err("0").contains("BatchMode"));
}

#[test]
fn init_warns_when_an_origin_url_carries_credentials() {
    const SECRET: &str = "not-a-real-token";
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let dir = remote.root().join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["clone", "--quiet", &remote.url(), "api"]);
    git(&dir, &["clone", "--quiet", &remote.url(), "web"]);
    let url = format!("https://example-user:{SECRET}@127.0.0.1:9/org/api.git");
    git(&dir.join("api"), &["remote", "set-url", "origin", &url]);

    let out = env.out(&dir, &["init"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    let warning: Vec<&str> = err.lines().filter(|l| l.contains("warning")).collect();
    assert_eq!(warning.len(), 1, "{err}");
    assert!(
        warning[0].contains("api: its origin URL carries credentials"),
        "{err}"
    );
    assert!(
        warning[0].contains("credential helper or an ssh URL"),
        "{err}"
    );
    let all = format!("{}{err}", String::from_utf8_lossy(&out.stdout));
    assert!(!all.contains(SECRET), "{all}");
    // Kept as configured: stripping it would break the user's fetches.
    let toml = std::fs::read_to_string(dir.join(".bitgit.toml")).unwrap();
    assert!(toml.contains(&url), "{toml}");
}

#[test]
fn init_across_volumes_fails_with_reason_and_hint() {
    // /dev: never the temp dir's volume; the home does not exist, so its
    // nearest existing ancestor (/dev) decides.
    let remote = TestRemote::new();
    let dir = remote.root().join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["clone", "--quiet", &remote.url(), "api"]);
    let home = Path::new("/dev/bitgit-e2e-home");
    testutil::isolate();
    let out = Command::new(BIN)
        .arg("init")
        .current_dir(&dir)
        .env("BITGIT_HOME", home)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    let lines: Vec<&str> = err.lines().collect();
    assert!(
        lines[0].starts_with("bitgit: BITGIT_HOME /dev/bitgit-e2e-home (volume /dev")
            && lines[0].contains("are on different volumes"),
        "{err}"
    );
    assert!(lines[1].starts_with("hint: export BITGIT_HOME="), "{err}");
    assert!(!home.exists());
    assert!(!dir.join(".bitgit.toml").exists());
}

#[test]
fn status_fails_for_a_missing_task_and_lists_unreadable_ones() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    env.ok(&proj, &["run", "T-1"]);
    env.ok(&proj, &["run", "T-2"]);

    let out = env.out(&proj, &["status", "TYPO"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains("no task TYPO") && err.contains("bitgit status"),
        "{err}"
    );
    let out = env.out(&proj, &["status", "TYPO", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!out.status.success());
    assert_eq!(v["task"], "TYPO");
    assert!(
        v["error"]["reason"].as_str().unwrap().contains("TYPO"),
        "{v}"
    );

    let bad = proj.join(".agents/T-2/bitgit-task.json");
    std::fs::write(&bad, "{not json").unwrap();
    let human = env.ok(&proj, &["status"]);
    let row = human.lines().find(|l| l.contains("T-2")).unwrap();
    assert!(
        row.contains("unreadable") && row.contains(&*bad.to_string_lossy()),
        "{human}"
    );
    assert!(human.contains("T-1  active"), "{human}");
    let v: Value = serde_json::from_str(&env.ok(&proj, &["status", "--json"])).unwrap();
    let p = &v["projects"][0];
    assert_eq!(p["tasks"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(p["unreadable"][0]["task"], "T-2", "{v}");
    assert_eq!(
        p["unreadable"][0]["manifest"],
        bad.to_string_lossy().as_ref()
    );

    let out = env.out(&proj, &["status", "T-2"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains("unreadable") && err.contains("bitgit doctor"),
        "{err}"
    );
}

#[test]
fn resume_warns_about_repos_gone_from_the_config_and_fails_with_none_left() {
    let api = TestRemote::new();
    let web = TestRemote::new();
    let env = Env::new(api.root());
    let dir = api.root().join("proj");
    let proj = project(
        &dir,
        &[("api", &api.url(), None), ("web", &web.url(), None)],
    );
    env.ok(&proj, &["run", "T-1"]);
    let web_clone = proj.join(".agents/T-1/web");

    project(
        &dir,
        &[("api", &api.url(), None), ("www", &web.url(), None)],
    );
    let out = env.out(&proj, &["run", "T-1", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("repo web of task T-1 is no longer in .bitgit.toml")
            && err.contains(&*web_clone.to_string_lossy()),
        "{err}"
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["repos"].as_array().unwrap().len(), 1, "{v}");
    assert!(web_clone.join(".git").is_dir());

    project(&dir, &[("www", &web.url(), None)]);
    let out = env.out(&proj, &["run", "T-1", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains("none of its repos is in .bitgit.toml") && err.contains("bitgit done T-1"),
        "{err}"
    );
    assert!(err.contains("repo api of task T-1"), "{err}");
}

#[test]
fn run_b_warns_when_the_branch_is_outside_the_fetch_patterns() {
    let remote = TestRemote::new();
    side_branch(&remote, "feat/pr");
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url(), None)]);
    let id = RepoId::from_url(&remote.url()).unwrap();
    std::fs::create_dir_all(&env.home).unwrap();
    std::fs::write(
        env.home.join("config.toml"),
        format!("[repo.\"{id}\"]\nfetch = [\"main\"]\n"),
    )
    .unwrap();
    let out = env.out(&proj, &["run", "T-1", "-b", "feat/pr"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("api: branch feat/pr is outside the fetch patterns") && err.contains("main"),
        "{err}"
    );

    // Covered by a pattern (a Store made with it): origin's branch continues, no warning.
    let env = Env::new(&remote.root().join("other"));
    std::fs::create_dir_all(&env.home).unwrap();
    std::fs::write(
        env.home.join("config.toml"),
        format!("[repo.\"{id}\"]\nfetch = [\"main\", \"feat/*\"]\n"),
    )
    .unwrap();
    let out = env.out(&proj, &["run", "T-2", "-b", "feat/pr"]);
    let err = stderr(&out);
    assert!(out.status.success(), "{err}");
    assert!(!err.contains("outside the fetch patterns"), "{err}");
    assert!(err.contains("continuing origin/feat/pr"), "{err}");
}
