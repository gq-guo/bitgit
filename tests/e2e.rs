//! End-to-end acceptance through the real `bitgit` binary.
//! `TestRemote` plays GitHub; `BITGIT_HOME` and the project
//! directories live under its root so everything is on one volume.

mod common;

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

    let out = env.out(&proj, &["run", "--task", "T-1"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.lines().next().unwrap().contains("1 of 2 repos failed"),
        "{err}"
    );
    assert!(err.contains("not found"), "{err}");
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
    assert_eq!(fetches(&count), 1);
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
    if bitgit::fsprobe::cow_supported(&paths, &env.home, false).unwrap() {
        assert!(
            out.contains("api: store fetched, template refreshed"),
            "{out}"
        );
        assert_eq!(head(&paths.template(&store.id().clone(), None)), new);
    } else {
        assert!(out.contains("api: store fetched, no template"), "{out}");
    }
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
