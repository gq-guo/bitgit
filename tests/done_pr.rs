//! `bitgit done --pr` against a fake `gh` first on
//! PATH. Repos use `https://github.com/acme/<name>.git` URLs, which git
//! rewrites to local `TestRemote`s (`url.<path>.insteadOf`), so pushes and
//! `ls-remote` work offline while bitgit sees real GitHub push URLs. The
//! real `gh` is never run: PATH is only `<fake bin>`, which links the
//! programs bitgit starts by name (git, cp, sh; sleep for the fake gh) and holds the fake gh unless
//! a test leaves it out, wherever the machine keeps its own gh.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use bitgit::gitx::testutil::{self, TestDir, TestRemote, git};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_bitgit");

/// Logs its argv (tab-separated, one line per call) to `$FAKE_GH_LOG`.
/// `$FAKE_GH_MODES` = `owner/name=mode ...`; mode `ok` (default) creates
/// pull/1, `exists` fails create and lists pull/7, `two` fails create and
/// lists pull/3 and pull/4, `fail` fails with a token-bearing URL on
/// stderr, `listfail` fails `pr list` (and `pr create`), `slow` is `ok`
/// after 2 seconds, `late` is `ok` after writing `late.txt` in the clone,
/// `merged` is `ok` with a merged pull/5 in `pr list --state all`. `meet` is `ok` once both api's and web's `pr create`
/// have started (each leaves `$FAKE_GH_LOG.meet.<name>` and waits for the
/// other, failing after 30 s), so it passes only if they run at once;
/// `meetlast` sleeps 1 s more after that. `auth status --hostname <h>`
/// succeeds for the hosts in `$FAKE_GH_HOSTS`.
const FAKE_GH: &str = r#"#!/bin/sh
# One write per line: PR calls run at once.
line=$(printf 'gh'; for a in "$@"; do printf '\t%s' "$a"; done)
printf '%s\n' "$line" >> "$FAKE_GH_LOG"
if [ "$1" = "--version" ]; then echo "gh version 0.0.0 (fake)"; exit 0; fi
if [ "$1 $2 $3" = "auth status --hostname" ]; then
  for h in $FAKE_GH_HOSTS; do [ "$4" = "$h" ] && exit 0; done
  echo "You are not logged into any accounts on $4" >&2; exit 1
fi
repo=""; prev=""
for a in "$@"; do [ "$prev" = "--repo" ] && repo="$a"; prev="$a"; done
mode=ok
for kv in $FAKE_GH_MODES; do case "$kv" in "$repo="*) mode="${kv#*=}";; esac; done
case "$1 $2:$mode" in
  "pr create:meet"|"pr create:meetlast")
    : > "$FAKE_GH_LOG.meet.${repo#*/}"; i=0
    while [ ! -e "$FAKE_GH_LOG.meet.api" ] || [ ! -e "$FAKE_GH_LOG.meet.web" ]; do
      i=$((i+1)); [ "$i" -gt 300 ] && { echo "fake gh: the other pr create never started" >&2; exit 3; }
      sleep 0.1
    done
    [ "$mode" = meetlast ] && sleep 1
    echo "https://github.com/$repo/pull/2"; exit 0;;
  "pr create:slow") sleep 2; echo "https://github.com/$repo/pull/2"; exit 0;;
  "pr create:late") echo late > late.txt; echo "https://github.com/$repo/pull/1"; exit 0;;
  "pr create:ok"|"pr create:merged") echo "Creating pull request"; echo "https://github.com/$repo/pull/1"; exit 0;;
  "pr create:exists") printf 'a pull request for branch "x" into branch "main" already exists:\nhttps://github.com/%s/pull/7\n' "$repo" >&2; exit 1;;
  "pr list:exists") echo "[{\"url\":\"https://github.com/$repo/pull/7\"}]"; exit 0;;
  "pr create:two") echo "a pull request already exists" >&2; exit 1;;
  "pr list:two") echo "[{\"url\":\"https://github.com/$repo/pull/3\"},{\"url\":\"https://github.com/$repo/pull/4\"}]"; exit 0;;
  "pr "*":listfail") echo "HTTP 502 from https://example-user:not-a-real-token@api.example.com/graphql" >&2; exit 1;;
  "pr create:fail") echo "HTTP 422 from https://example-user:not-a-real-token@api.example.com/graphql" >&2; exit 1;;
  "pr list:merged") case "$*" in *"--state all"*) echo "[{\"url\":\"https://github.com/$repo/pull/5\",\"state\":\"MERGED\"}]";; *) echo "[]";; esac; exit 0;;
  "pr list:"*) echo "[]"; exit 0;;
esac
echo "fake gh: unexpected $*" >&2; exit 2
"#;

struct Env {
    api: TestRemote,
    web: TestRemote,
    dir: TestDir,
    home: PathBuf,
    proj: PathBuf,
    /// Links to `git`, `cp`, `sh`, `sleep` and, unless `gh` is false, the fake `gh`.
    bin: PathBuf,
    log: PathBuf,
    modes: String,
    /// Where the repos' URLs point (`https://<host>/acme/<name>.git`).
    host: String,
    /// Hosts the fake gh is logged in to, besides github.com.
    hosts: String,
}

impl Env {
    /// `api` and `web` repos; `github` picks GitHub URLs (else plain paths);
    /// `refs` are the `.bitgit.toml` refs.
    fn new(github: bool, refs: [Option<&str>; 2], gh: bool) -> Env {
        testutil::isolate();
        let api = TestRemote::new();
        let web = TestRemote::new();
        let dir = TestDir::new();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for tool in ["git", "cp", "sh", "sleep"] {
            std::os::unix::fs::symlink(on_path(tool), bin.join(tool)).unwrap();
        }
        if gh {
            let gh = bin.join("gh");
            std::fs::write(&gh, FAKE_GH).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let mut toml = String::from("[project]\nname = \"p\"\n");
        for ((name, remote), r) in [("api", &api), ("web", &web)].into_iter().zip(refs) {
            let url = if github {
                format!("https://github.com/acme/{name}.git")
            } else {
                remote.url()
            };
            toml.push_str(&format!("\n[[repo]]\nname = \"{name}\"\nurl = \"{url}\"\n"));
            if let Some(r) = r {
                toml.push_str(&format!("ref = \"{r}\"\n"));
            }
        }
        std::fs::write(proj.join(".bitgit.toml"), toml).unwrap();
        Env {
            home: dir.path().join("home"),
            proj: proj.canonicalize().unwrap(),
            log: dir.path().join("gh.log"),
            bin,
            modes: String::new(),
            host: "github.com".to_owned(),
            hosts: String::new(),
            api,
            web,
            dir,
        }
    }

    fn cmd(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .current_dir(cwd)
            .env("BITGIT_HOME", &self.home)
            .env("PATH", &self.bin)
            .env("FAKE_GH_LOG", &self.log)
            .env("FAKE_GH_MODES", &self.modes)
            .env("FAKE_GH_HOSTS", &self.hosts)
            .env("GIT_CONFIG_COUNT", "2");
        for (i, (name, remote)) in [("api", &self.api), ("web", &self.web)]
            .into_iter()
            .enumerate()
        {
            c.env(
                format!("GIT_CONFIG_KEY_{i}"),
                format!("url.{}.insteadOf", remote.url()),
            )
            .env(
                format!("GIT_CONFIG_VALUE_{i}"),
                format!("https://{}/acme/{name}.git", self.host),
            );
        }
        c
    }

    /// [`Env::new`] with GitHub URLs on `host` instead of github.com.
    fn on_host(host: &str) -> Env {
        let mut env = Env::new(true, [None, None], true);
        let toml = env.proj.join(".bitgit.toml");
        let text = std::fs::read_to_string(&toml).unwrap();
        std::fs::write(&toml, text.replace("github.com", host)).unwrap();
        env.host = host.to_owned();
        env
    }

    fn out(&self, args: &[&str]) -> Output {
        self.cmd(&self.proj, args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.out(args);
        assert!(out.status.success(), "{args:?}:\n{}", stderr(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    fn task_dir(&self, task: &str) -> PathBuf {
        self.proj.join(".agents").join(task)
    }

    /// Commits a file on the task branch of `repo`.
    fn commit(&self, task: &str, repo: &str) -> String {
        let clone = self.task_dir(task).join(repo);
        std::fs::write(clone.join("work.txt"), repo).unwrap();
        git(&clone, &["add", "-A"]);
        git(
            &clone,
            &["commit", "--quiet", "-m", &format!("work in {repo}")],
        );
        git(&clone, &["rev-parse", "HEAD"])
    }

    /// Every gh call's argv.
    fn gh_calls(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|l| l.split('\t').skip(1).map(str::to_owned).collect())
            .collect()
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

/// The git found on the test's own PATH.
/// `name` on the test's own PATH.
fn on_path(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("{name} not on PATH"))
}

/// Sha of `branch` on the remote, if it exists.
fn remote_branch(remote: &TestRemote, branch: &str) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(remote.path())
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).unwrap().trim().to_owned())
}

fn repo<'a>(json: &'a Value, name: &str) -> &'a Value {
    json["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {json}"))
}

fn creates(calls: &[Vec<String>]) -> Vec<&Vec<String>> {
    calls
        .iter()
        .filter(|c| c.starts_with(&pr("create")))
        .collect()
}

fn pr(sub: &str) -> [String; 2] {
    ["pr".to_owned(), sub.to_owned()]
}

#[test]
fn pr_pushes_and_opens_one_pr_per_changed_repo() {
    let env = Env::new(true, [Some("main"), None], true);
    env.ok(&["run", "--task", "T-1"]);
    let api_sha = env.commit("T-1", "api");
    let web_sha = env.commit("T-1", "web");

    // No --push: --pr implies it.
    let out: Value =
        serde_json::from_str(&env.ok(&["done", "--task", "T-1", "--pr", "--json"])).unwrap();

    assert_eq!(out["deleted"], true, "{out}");
    // Success keeps its shape: no `verdicts`, no `error`.
    let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["archived", "deleted", "repos", "task"], "{out}");
    assert!(Path::new(out["archived"].as_str().unwrap()).is_file());
    assert!(!env.task_dir("T-1").exists());
    for name in ["api", "web"] {
        let r = repo(&out, name);
        assert_eq!(r["pr_state"], "created", "{out}");
        assert_eq!(
            r["pr_url"],
            format!("https://github.com/acme/{name}/pull/1")
        );
    }
    assert_eq!(remote_branch(&env.api, "agent/T-1"), Some(api_sha));
    assert_eq!(remote_branch(&env.web, "agent/T-1"), Some(web_sha));

    let calls = env.gh_calls();
    assert_eq!(calls[0], ["--version"]);
    let creates = creates(&calls);
    assert_eq!(creates.len(), 2, "{calls:?}");
    assert!(
        creates.contains(
            &&vec![
                "pr",
                "create",
                "--repo",
                "acme/api",
                "--head",
                "agent/T-1",
                "--base",
                "main",
                "--fill"
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        )
    );
    // web has no ref in .bitgit.toml: gh picks the default branch.
    assert!(
        creates.contains(
            &&vec![
                "pr",
                "create",
                "--repo",
                "acme/web",
                "--head",
                "agent/T-1",
                "--fill"
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        )
    );
}

#[test]
fn pr_is_for_the_current_branch_whatever_its_name() {
    let env = Env::new(true, [None, None], true);
    env.ok(&["run", "--task", "T-5"]);
    let clone = env.task_dir("T-5").join("api");
    git(&clone, &["branch", "-m", "agent/T-5", "feat/t5-renamed"]);
    let sha = env.commit("T-5", "api");

    let out: Value =
        serde_json::from_str(&env.ok(&["done", "--task", "T-5", "--pr", "--json"])).unwrap();
    assert_eq!(out["deleted"], true, "{out}");
    assert_eq!(repo(&out, "api")["pr_state"], "created");
    assert_eq!(repo(&out, "web")["pr_state"], "skipped");
    assert_eq!(remote_branch(&env.api, "feat/t5-renamed"), Some(sha));
    assert_eq!(remote_branch(&env.api, "agent/T-5"), None);
    let calls = env.gh_calls();
    let creates = creates(&calls);
    assert_eq!(creates.len(), 1, "{calls:?}");
    assert_eq!(creates[0][4..6], ["--head", "feat/t5-renamed"]);
}

#[test]
fn pr_base_is_the_ref_the_task_was_based_on() {
    let env = Env::new(true, [None, None], true);
    env.api.branch("testing");
    env.api.commit("t.txt", "t");
    env.api.checkout("main");
    env.ok(&["run", "T-6", "--ref", "testing", "--repo", "api"]);
    env.commit("T-6", "api");
    let out: Value = serde_json::from_str(&env.ok(&["done", "T-6", "--pr", "--json"])).unwrap();
    assert_eq!(repo(&out, "api")["pr_state"], "created", "{out}");
    let calls = env.gh_calls();
    let creates = creates(&calls);
    assert_eq!(creates.len(), 1, "{calls:?}");
    assert_eq!(creates[0][6..8], ["--base", "testing"]);
}

#[test]
fn pr_never_pushes_a_commit_on_the_default_branch() {
    let env = Env::new(true, [None, None], true);
    env.ok(&["run", "T-8", "--repo", "api"]);
    let clone = env.task_dir("T-8").join("api");
    git(&clone, &["switch", "--quiet", "main"]);
    env.commit("T-8", "api");
    let before = remote_branch(&env.api, "main");

    let out = env.out(&["done", "T-8", "--pr"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("--push will not push main"),
        "{}",
        stderr(&out)
    );
    assert_eq!(remote_branch(&env.api, "main"), before);
    assert!(creates(&env.gh_calls()).is_empty());
    assert!(clone.exists());
}

#[test]
fn existing_pr_is_reported_and_untouched_repo_is_skipped() {
    // web keeps a plain-path URL: fine, because it has nothing to open.
    let mut env = Env::new(true, [None, None], true);
    env.ok(&["run", "--task", "T-2"]);
    let web_clone = env.task_dir("T-2").join("web");
    git(
        &web_clone,
        &["config", "remote.origin.pushurl", &env.web.url()],
    );
    env.commit("T-2", "api");
    env.modes = "acme/api=exists".to_owned();

    let stdout = env.ok(&["done", "--task", "T-2", "--pr"]);

    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "pull requests:", "{stdout}");
    assert!(
        lines.contains(&"  api  existing  https://github.com/acme/api/pull/7"),
        "{stdout}"
    );
    assert!(
        lines.contains(&"  web  skipped  (no commits ahead of base)"),
        "{stdout}"
    );
    assert!(stdout.contains("deleted "), "{stdout}");
    assert!(!env.task_dir("T-2").exists());
    assert_eq!(env.archived(), 1);
    let calls = env.gh_calls();
    assert!(
        calls.iter().all(|c| !c.contains(&"acme/web".to_owned())),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with(&pr("list")) && c.contains(&"agent/T-2".to_owned())),
        "{calls:?}"
    );
}

#[test]
fn failed_pr_keeps_the_task_and_reports_redacted_stderr() {
    let mut env = Env::new(true, [Some("main"), Some("main")], true);
    env.ok(&["run", "--task", "T-3"]);
    env.commit("T-3", "api");
    env.commit("T-3", "web");
    env.modes = "acme/api=fail".to_owned();

    let out = env.out(&["done", "--task", "T-3", "--pr", "--json"]);

    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["deleted"], false);
    assert_eq!(json["archived"], Value::Null);
    let api = repo(&json, "api");
    assert_eq!(api["pr_state"], "failed");
    assert_eq!(api["pr_url"], Value::Null);
    assert!(
        api["error"].as_str().unwrap().contains("HTTP 422"),
        "{json}"
    );
    // The other repo still got its PR.
    assert_eq!(repo(&json, "web")["pr_state"], "created");

    let err = stderr(&out);
    assert!(
        err.contains("could not open a pull request for api;"),
        "{err}"
    );
    assert!(err.contains("HTTP 422"), "{err}");
    for text in [&err, &String::from_utf8_lossy(&out.stdout).into_owned()] {
        assert!(!text.contains("not-a-real-token"), "token leaked: {text}");
    }
    // Pushed, but nothing deleted or archived.
    assert!(remote_branch(&env.api, "agent/T-3").is_some());
    assert!(env.task_dir("T-3").join("api/.git").is_dir());
    assert!(env.task_dir("T-3").join("bitgit-task.json").is_file());
    assert_eq!(env.archived(), 0);

    // Fixed: a rerun finishes (web's PR now exists, api's is created).
    env.modes = "acme/web=exists".to_owned();
    let json: Value =
        serde_json::from_str(&env.ok(&["done", "--task", "T-3", "--pr", "--json"])).unwrap();
    assert_eq!(repo(&json, "api")["pr_state"], "created");
    assert_eq!(repo(&json, "web")["pr_state"], "existing");
    assert!(!env.task_dir("T-3").exists());
}

#[test]
fn prs_are_opened_at_once_and_listed_in_manifest_order() {
    let mut env = Env::new(true, [Some("main"), Some("main")], true);
    env.ok(&["run", "--task", "T-9"]);
    env.commit("T-9", "api");
    env.commit("T-9", "web");
    // api is listed first but answers last.
    env.modes = "acme/api=slow".to_owned();
    let text = env.ok(&["done", "--task", "T-9", "--pr"]);
    let list: Vec<&str> = text
        .lines()
        .skip_while(|l| *l != "pull requests:")
        .skip(1)
        .take(2)
        .collect();
    assert_eq!(
        list,
        [
            "  api  created  https://github.com/acme/api/pull/2",
            "  web  created  https://github.com/acme/web/pull/1"
        ],
        "{text}"
    );

    env.ok(&["run", "--task", "T-10"]);
    env.commit("T-10", "api");
    env.commit("T-10", "web");
    // Each gh waits until the other has started: run one after the other,
    // the first gives up after 30 s and done fails. api still answers last.
    env.modes = "acme/api=meetlast acme/web=meet".to_owned();
    let json: Value =
        serde_json::from_str(&env.ok(&["done", "--task", "T-10", "--pr", "--json"])).unwrap();
    let names: Vec<&str> = json["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["api", "web"], "{json}");
    assert!(
        json["repos"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["pr_url"].as_str().is_some_and(|u| u.ends_with("/pull/2"))),
        "{json}"
    );
}

#[test]
fn missing_gh_fails_before_anything_is_pushed_or_deleted() {
    let env = Env::new(true, [None, None], false);
    env.ok(&["run", "--task", "T-4"]);
    env.commit("T-4", "api");

    let out = env.out(&["done", "--task", "T-4", "--pr"]);

    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    let lines: Vec<&str> = err.lines().collect();
    assert!(lines[0].contains("gh is not on PATH"), "{err}");
    assert!(lines[1].starts_with("hint: "), "{err}");
    assert!(out.stdout.is_empty());
    assert_eq!(remote_branch(&env.api, "agent/T-4"), None, "pushed anyway");
    assert!(env.task_dir("T-4").join("api/.git").is_dir());
    assert!(env.task_dir("T-4").join("bitgit-task.json").is_file());
    assert_eq!(env.archived(), 0);
}

#[test]
fn non_github_push_url_fails_before_anything_is_pushed() {
    let env = Env::new(false, [None, None], true);
    env.ok(&["run", "--task", "T-5"]);
    env.commit("T-5", "web");

    let out = env.out(&["done", "--task", "T-5", "--pr"]);

    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("repo web"), "{err}");
    assert!(err.contains("not a GitHub repository"), "{err}");
    assert_eq!(remote_branch(&env.web, "agent/T-5"), None, "pushed anyway");
    assert!(env.task_dir("T-5").join("web/.git").is_dir());
    assert_eq!(env.archived(), 0);
    assert!(creates(&env.gh_calls()).is_empty());
}

#[test]
fn unsafe_task_opens_no_pr() {
    let env = Env::new(true, [None, None], true);
    env.ok(&["run", "--task", "T-6"]);
    env.commit("T-6", "api");
    std::fs::write(env.task_dir("T-6").join("web/dirty.txt"), "x").unwrap();

    let out = env.out(&["done", "--task", "T-6", "--pr"]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("web would lose work"),
        "{}",
        stderr(&out)
    );
    assert!(creates(&env.gh_calls()).is_empty());
    assert!(env.task_dir("T-6").exists());
}

#[test]
fn json_needs_no_pr_and_pr_conflicts_with_discard() {
    let env = Env::new(true, [None, None], true);
    for args in [
        &["done", "--task", "T", "--pr", "--discard"][..],
        &["done", "--task", "T", "--push", "--discard"][..],
    ] {
        let out = env.out(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
    }
    // No such task: the usual error, and on stdout the task and `error`.
    let out = env.out(&["done", "--task", "T", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["task"], "T");
    assert_eq!(json["error"]["hint"], "bitgit status", "{json}");
    assert!(stderr(&out).starts_with("bitgit: no task T"));
    let _ = &env.dir;
}

#[test]
fn json_refusal_lists_every_repo_verdict() {
    let env = Env::new(true, [None, None], true);
    env.ok(&["run", "--task", "T-11"]);
    std::fs::write(env.task_dir("T-11").join("web/dirty.txt"), "x").unwrap();

    let out = env.out(&["done", "T-11", "--json"]);

    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout is one JSON value");
    let reason = json["error"]["reason"].as_str().unwrap();
    assert!(reason.contains("web would lose work"), "{json}");
    assert!(
        !json["error"]["hint"].as_str().unwrap().is_empty(),
        "{json}"
    );
    assert!(
        json["error"]["detail"]
            .as_str()
            .unwrap()
            .contains("dirty.txt"),
        "{json}"
    );
    assert_eq!(json["task"], "T-11");
    assert_eq!(json["deleted"], false);
    assert_eq!(json["repos"], serde_json::json!([]), "{json}");
    let v = json["verdicts"].as_array().unwrap();
    assert_eq!(v.len(), 2, "{json}");
    assert_eq!(v[0]["name"], "api");
    assert_eq!(v[0]["safe"], true);
    assert_eq!(v[0]["detail"], "");
    assert_eq!(v[0]["pushed"], serde_json::json!([]));
    assert_eq!(v[1]["name"], "web");
    assert_eq!(v[1]["safe"], false);
    assert!(
        v[1]["detail"].as_str().unwrap().contains("dirty.txt"),
        "{json}"
    );
    assert!(stderr(&out).starts_with("bitgit: task T-11: web would lose work"));
    assert!(env.task_dir("T-11").exists());
}

#[test]
fn json_push_without_pr_reports_the_delete() {
    let env = Env::new(true, [None, None], true);
    env.ok(&["run", "--task", "T-12"]);
    let sha = env.commit("T-12", "api");

    let json: Value = serde_json::from_str(&env.ok(&["done", "T-12", "--push", "--json"])).unwrap();

    let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["archived", "deleted", "repos", "task"], "{json}");
    assert_eq!(json["deleted"], true);
    assert!(json["archived"].is_string(), "{json}");
    assert_eq!(json["repos"], serde_json::json!([]));
    assert_eq!(
        remote_branch(&env.api, "agent/T-12").as_deref(),
        Some(sha.as_str())
    );
    assert!(!env.task_dir("T-12").exists());
    assert!(env.gh_calls().is_empty());
}

#[test]
fn pr_on_a_continued_branch_fast_forwards_and_reports_the_open_pr() {
    // The PR branch exists; a new task continues it and adds a commit.
    let mut env = Env::new(true, [None, None], true);
    git(env.api.work(), &["checkout", "--quiet", "-b", "docs/plan"]);
    let first = env.api.commit("plan.md", "first round");
    git(
        env.api.work(),
        &["push", "--quiet", "-u", "origin", "docs/plan"],
    );
    env.api.checkout("main");

    env.ok(&["run", "T-9", "-b", "docs/plan", "--repo", "api"]);
    let clone = env.task_dir("T-9").join("api");
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), first);
    let second = env.commit("T-9", "api");
    env.modes = "acme/api=exists".to_owned();

    let stdout = env.ok(&["done", "T-9", "--pr"]);
    assert!(
        stdout.contains("  api  existing  https://github.com/acme/api/pull/7"),
        "{stdout}"
    );
    assert_eq!(remote_branch(&env.api, "docs/plan"), Some(second));
    assert!(!clone.exists());
}

/// Appends `[pr]` with `title_prefix = <prefixes>` to `.bitgit.toml`, and
/// `refs` (a TOML inline table) to repo api.
fn configure(env: &Env, prefixes: &str, api_refs: Option<&str>) {
    let path = env.proj.join(".bitgit.toml");
    let mut toml = std::fs::read_to_string(&path).unwrap();
    if let Some(refs) = api_refs {
        let api = "url = \"https://github.com/acme/api.git\"\n";
        toml = toml.replacen(api, &format!("{api}refs = {refs}\n"), 1);
    }
    toml.push_str(&format!("\n[pr]\ntitle_prefix = {prefixes}\n"));
    std::fs::write(path, toml).unwrap();
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// The single `gh pr create` argv.
fn the_create(env: &Env) -> Vec<String> {
    let calls = env.gh_calls();
    let creates = creates(&calls);
    assert_eq!(creates.len(), 1, "{calls:?}");
    creates[0].clone()
}

#[test]
fn title_prefix_by_ref_name_wins_over_base_name() {
    let env = Env::new(true, [None, None], true);
    env.api.branch("staging");
    env.api.commit("t.txt", "t");
    env.api.checkout("main");
    configure(
        &env,
        r#"{ testing = "[WIP] ", staging = "[X] " }"#,
        Some(r#"{ testing = "staging" }"#),
    );
    env.ok(&["run", "T-1", "--ref", "testing", "--repo", "api"]);
    env.commit("T-1", "api");
    env.ok(&["done", "T-1", "--pr"]);
    assert_eq!(
        the_create(&env),
        strings(&[
            "pr",
            "create",
            "--repo",
            "acme/api",
            "--head",
            "agent/T-1",
            "--base",
            "staging",
            "--title",
            "[WIP] work in api",
            "--fill",
        ])
    );
}

#[test]
fn title_prefix_by_base_branch_and_by_default_branch() {
    // api's base is .bitgit.toml's ref = "main"; web's is the default branch.
    let env = Env::new(true, [Some("main"), None], true);
    configure(&env, r#"{ main = "[M] " }"#, None);
    env.ok(&["run", "T-2"]);
    env.commit("T-2", "api");
    env.commit("T-2", "web");
    env.ok(&["done", "T-2", "--pr"]);
    let calls = env.gh_calls();
    let creates = creates(&calls);
    assert_eq!(creates.len(), 2, "{calls:?}");
    for want in [
        strings(&[
            "pr",
            "create",
            "--repo",
            "acme/api",
            "--head",
            "agent/T-2",
            "--base",
            "main",
            "--title",
            "[M] work in api",
            "--fill",
        ]),
        strings(&[
            "pr",
            "create",
            "--repo",
            "acme/web",
            "--head",
            "agent/T-2",
            "--title",
            "[M] work in web",
            "--fill",
        ]),
    ] {
        assert!(creates.contains(&&want), "{want:?} not in {calls:?}");
    }
}

#[test]
fn title_prefix_without_a_match_changes_nothing() {
    let env = Env::new(true, [Some("main"), None], true);
    configure(&env, r#"{ release = "[R] " }"#, None);
    env.ok(&["run", "T-3", "--repo", "api"]);
    env.commit("T-3", "api");
    env.ok(&["done", "T-3", "--pr"]);
    assert_eq!(
        the_create(&env),
        strings(&[
            "pr",
            "create",
            "--repo",
            "acme/api",
            "--head",
            "agent/T-3",
            "--base",
            "main",
            "--fill",
        ])
    );
}

#[test]
fn title_prefix_is_not_doubled_and_follows_gh_for_several_commits() {
    let env = Env::new(true, [None, None], true);
    configure(&env, r#"{ main = "[WIP] " }"#, None);
    env.ok(&["run", "T-4", "--repo", "api"]);
    let clone = env.task_dir("T-4").join("api");
    std::fs::write(clone.join("a.txt"), "a").unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "--quiet", "-m", "[WIP] already there"]);
    env.ok(&["done", "T-4", "--pr"]);
    assert_eq!(the_create(&env)[6..8], ["--title", "[WIP] already there"]);

    // Two commits: gh's title is the branch, '-' and '_' as spaces.
    std::fs::remove_file(&env.log).unwrap();
    env.ok(&["run", "T-5", "-b", "feat/two_commits-x", "--repo", "api"]);
    let clone = env.task_dir("T-5").join("api");
    for f in ["b.txt", "c.txt"] {
        std::fs::write(clone.join(f), f).unwrap();
        git(&clone, &["add", "-A"]);
        git(&clone, &["commit", "--quiet", "-m", f]);
    }
    env.ok(&["done", "T-5", "--pr"]);
    assert_eq!(
        the_create(&env)[6..8],
        ["--title", "[WIP] feat/two commits x"]
    );
}

#[test]
fn title_prefix_leaves_an_existing_pr_alone() {
    let mut env = Env::new(true, [None, None], true);
    configure(&env, r#"{ main = "[WIP] " }"#, None);
    env.ok(&["run", "T-6", "--repo", "api"]);
    env.commit("T-6", "api");
    env.modes = "acme/api=exists".to_owned();
    let stdout = env.ok(&["done", "T-6", "--pr"]);
    assert!(
        stdout.contains("  api  existing  https://github.com/acme/api/pull/7"),
        "{stdout}"
    );
    // Only create (refused: it exists) and list: no gh pr edit.
    let calls = env.gh_calls();
    assert!(
        calls
            .iter()
            .skip(1)
            .all(|c| c.starts_with(&pr("create")) || c.starts_with(&pr("list"))),
        "{calls:?}"
    );
}

#[test]
fn done_prints_progress_for_network_steps_only() {
    let env = Env::new(true, [None, None], true);
    env.ok(&["run", "T-7"]);
    env.commit("T-7", "api");
    let out = env.out(&["done", "T-7", "--pr"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    // Not a terminal: one plain line when a step starts, one when it ends:
    // asking origin about the new branch, pushing it, opening the PR.
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(lines.len(), 6, "{err}");
    let starts = [
        "bitgit: checking api: ",
        "bitgit: pushing api: agent/T-7",
        "bitgit: opening a pull request for api: agent/T-7",
    ];
    for (pair, start) in lines.chunks(2).zip(starts) {
        assert!(pair[0].starts_with(start), "{err}");
        assert!(
            pair[1].starts_with(&format!("{}: done in ", pair[0])),
            "{err}"
        );
        assert!(pair[1].ends_with('s'), "{err}");
    }
    assert!(!err.contains('\r') && !err.contains('\x1b'), "{err:?}");
    assert!(!err.contains("web"), "{err}");

    // Nothing to push or ask: not a word.
    env.ok(&["run", "T-8"]);
    let out = env.out(&["done", "T-8"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stderr(&out), "");
}

/// The gh argv `pr list` for `branch` of acme/api (any base, open only).
fn api_list(branch: &str) -> Vec<String> {
    strings(&[
        "pr", "list", "--repo", "acme/api", "--head", branch, "--state", "open", "--json", "url",
    ])
}

/// `feat/x` holds a PR into `testing` (opened by task t-a, based on
/// `--ref testing`); task t-b continues it with one more commit, unpushed.
fn continued_testing_pr(env: &mut Env) -> String {
    env.api.branch("testing");
    env.api.commit("t.txt", "t");
    env.api.checkout("main");
    env.ok(&[
        "run", "t-a", "--ref", "testing", "-b", "feat/x", "--repo", "api",
    ]);
    env.commit("t-a", "api");
    env.ok(&["done", "t-a", "--pr"]);
    assert_eq!(the_create(env)[6..8], ["--base", "testing"]);
    std::fs::remove_file(&env.log).unwrap();

    env.ok(&["run", "t-b", "-b", "feat/x", "--repo", "api"]);
    let clone = env.task_dir("t-b").join("api");
    std::fs::write(clone.join("more.txt"), "more").unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "--quiet", "-m", "more"]);
    git(&clone, &["rev-parse", "HEAD"])
}

#[test]
fn continued_branch_with_a_pr_into_another_base_reports_it_and_creates_none() {
    let mut env = Env::new(true, [None, None], true);
    let sha = continued_testing_pr(&mut env);
    env.modes = "acme/api=exists".to_owned();

    let out = env.out(&["done", "t-b", "--pr"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("  api  existing  https://github.com/acme/api/pull/7\n"),
        "{stdout}"
    );
    assert_eq!(remote_branch(&env.api, "feat/x"), Some(sha));
    assert!(!env.task_dir("t-b").exists());
    assert_eq!(
        env.gh_calls(),
        [strings(&["--version"]), api_list("feat/x")],
        "no gh pr create"
    );
    let err = stderr(&out);
    assert!(
        err.contains("bitgit: looking up open pull requests for api: feat/x\n"),
        "{err}"
    );
    assert!(!err.contains("opening a pull request"), "{err}");
}

#[test]
fn continued_branch_without_an_open_pr_creates_one() {
    let mut env = Env::new(true, [None, None], true);
    continued_testing_pr(&mut env);
    // mode ok: pr list finds nothing open.
    let json: Value = serde_json::from_str(&env.ok(&["done", "t-b", "--pr", "--json"])).unwrap();
    let api = repo(&json, "api");
    assert_eq!(api["pr_state"], "created", "{json}");
    assert!(api.get("pr_urls").is_none(), "{json}");
    assert!(api.get("previous_pr_state").is_none(), "{json}");
    let calls = env.gh_calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert_eq!(calls[1], api_list("feat/x"));
    // Was its last PR merged or closed? The fake has none: no warning.
    assert_eq!(calls[2][6..8], ["--state", "all"]);
    // The task's base is the default branch now: gh's default, no --base.
    assert_eq!(
        calls[3],
        strings(&[
            "pr", "create", "--repo", "acme/api", "--head", "feat/x", "--fill"
        ])
    );
}

#[test]
fn continued_branch_with_two_open_prs_lists_both_and_creates_none() {
    let mut env = Env::new(true, [None, None], true);
    continued_testing_pr(&mut env);
    env.modes = "acme/api=two".to_owned();

    let stdout = env.ok(&["done", "t-b", "--pr"]);
    assert!(
        stdout.contains(
            "  api  existing  https://github.com/acme/api/pull/3\n  api  existing  https://github.com/acme/api/pull/4\n"
        ),
        "{stdout}"
    );
    assert!(creates(&env.gh_calls()).is_empty());

    // --json: pr_url keeps its meaning (one URL); pr_urls has them all.
    env.ok(&["run", "t-c", "-b", "feat/x", "--repo", "api"]);
    let clone = env.task_dir("t-c").join("api");
    std::fs::write(clone.join("third.txt"), "third").unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "--quiet", "-m", "third"]);
    let json: Value = serde_json::from_str(&env.ok(&["done", "t-c", "--pr", "--json"])).unwrap();
    let api = repo(&json, "api");
    assert_eq!(api["pr_state"], "existing", "{json}");
    assert_eq!(api["pr_url"], "https://github.com/acme/api/pull/3");
    assert_eq!(
        api["pr_urls"],
        serde_json::json!([
            "https://github.com/acme/api/pull/3",
            "https://github.com/acme/api/pull/4"
        ])
    );
    assert!(creates(&env.gh_calls()).is_empty());
}

#[test]
fn continued_branch_whose_pr_lookup_fails_creates_none_and_keeps_the_task() {
    let mut env = Env::new(true, [None, None], true);
    let sha = continued_testing_pr(&mut env);
    env.modes = "acme/api=listfail".to_owned();

    let out = env.out(&["done", "t-b", "--pr", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["deleted"], false);
    assert!(
        json["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("could not open a pull request"),
        "{json}"
    );
    assert!(
        !json["error"]["hint"].as_str().unwrap().is_empty(),
        "{json}"
    );
    let api = repo(&json, "api");
    assert_eq!(api["pr_state"], "failed", "{json}");
    assert!(
        api["error"].as_str().unwrap().contains("HTTP 502"),
        "{json}"
    );
    let err = stderr(&out);
    assert!(
        err.contains("could not open a pull request for api;"),
        "{err}"
    );
    assert!(
        err.contains("branches are pushed, nothing deleted"),
        "{err}"
    );
    for text in [&err, &String::from_utf8_lossy(&out.stdout).into_owned()] {
        assert!(!text.contains("not-a-real-token"), "token leaked: {text}");
    }
    assert!(creates(&env.gh_calls()).is_empty());
    assert_eq!(remote_branch(&env.api, "feat/x"), Some(sha));
    assert!(env.task_dir("t-b").join("bitgit-task.json").is_file());
    assert_eq!(env.archived(), 1, "only t-a");
}

#[test]
fn plain_task_gh_calls_are_unchanged() {
    // Not continued: no lookup before create; the list only after a refusal.
    for (mode, want) in [("ok", 2), ("exists", 3)] {
        let mut env = Env::new(true, [None, None], true);
        env.modes = format!("acme/api={mode}");
        env.ok(&["run", "T-1", "--repo", "api"]);
        env.commit("T-1", "api");
        env.ok(&["done", "T-1", "--pr"]);
        let mut expect = vec![
            strings(&["--version"]),
            strings(&[
                "pr",
                "create",
                "--repo",
                "acme/api",
                "--head",
                "agent/T-1",
                "--fill",
            ]),
            api_list("agent/T-1"),
        ];
        expect.truncate(want);
        assert_eq!(env.gh_calls(), expect, "{mode}");
    }
}

#[test]
fn rejected_push_keeps_its_hint_and_names_what_was_pushed() {
    let env = Env::new(false, [None, None], false);
    env.ok(&["run", "--task", "T-8"]);
    let api_sha = env.commit("T-8", "api");
    env.commit("T-8", "web");
    let hook = env.web.path().join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\necho 'no pushes today' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = env.out(&["done", "--task", "T-8", "--push"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let hint = err.lines().find(|l| l.starts_with("hint: ")).unwrap();
    assert!(
        hint.contains("push origin agent/T-8, then bitgit done T-8 --push"),
        "{err}"
    );
    assert!(!hint.contains("--discard"), "{err}");
    assert!(err.contains("no pushes today"), "{err}");
    assert!(
        err.contains("already pushed by this run:\n  api: agent/T-8"),
        "{err}"
    );
    assert_eq!(remote_branch(&env.api, "agent/T-8"), Some(api_sha));
    assert!(env.task_dir("T-8").join("web").exists());
}

#[test]
fn unreachable_origin_says_check_the_remote_not_rename() {
    let env = Env::new(false, [None, None], false);
    env.ok(&["run", "--task", "T-7", "--repo", "api"]);
    env.commit("T-7", "api");
    let clone = env.task_dir("T-7").join("api");
    let missing = env.dir.path().join("missing.git");
    git(
        &clone,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            missing.to_str().unwrap(),
        ],
    );

    let out = env.out(&["done", "--task", "T-7", "--push"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let hint = err.lines().find(|l| l.starts_with("hint: ")).unwrap();
    assert!(
        hint.contains("push --dry-run origin agent/T-7, then bitgit done T-7 --push"),
        "{err}"
    );
    assert!(!err.contains("branch -m"), "{err}");
    // git's own message, not only the URL.
    assert!(err.contains("missing.git' does not appear"), "{err}");
    assert!(clone.exists());
}

#[test]
fn pr_skipped_for_the_current_branch_stops_before_pushing_another() {
    let env = Env::new(true, [None, None], true);
    env.ok(&["run", "T-6", "--repo", "api"]);
    env.commit("T-6", "api");
    let clone = env.task_dir("T-6").join("api");
    git(&clone, &["switch", "--quiet", "--detach"]);

    let out = env.out(&["done", "T-6", "--pr"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("agent/T-6 has commits but its pull request would be skipped (detached HEAD)"),
        "{err}"
    );
    let hint = err.lines().find(|l| l.starts_with("hint: ")).unwrap();
    assert!(
        hint.contains("switch agent/T-6, then bitgit done T-6 --pr"),
        "{err}"
    );
    assert_eq!(remote_branch(&env.api, "agent/T-6"), None);
    assert!(creates(&env.gh_calls()).is_empty());
    assert!(clone.exists());
}

#[test]
fn pr_skip_reason_names_the_protected_current_branch() {
    let env = Env::new(true, [None, None], true);
    env.ok(&["run", "--task", "T-4"]);
    env.commit("T-4", "api");
    git(
        &env.task_dir("T-4").join("web"),
        &["switch", "--quiet", "main"],
    );

    let out: Value =
        serde_json::from_str(&env.ok(&["done", "--task", "T-4", "--pr", "--json"])).unwrap();
    let web = repo(&out, "web");
    assert_eq!(web["pr_state"], "skipped", "{out}");
    assert_eq!(
        web["skip_reason"], "current branch is the protected main",
        "{out}"
    );
    assert!(repo(&out, "api").get("skip_reason").is_none(), "{out}");
    assert_eq!(out["deleted"], true, "{out}");
}

#[test]
fn hint_quotes_a_branch_name_the_shell_would_run() {
    let env = Env::new(false, [None, None], false);
    env.ok(&["run", "T-9", "--repo", "api"]);
    let clone = env.task_dir("T-9").join("api");
    let branch = "x$(id)";
    git(&clone, &["switch", "--quiet", "-c", branch]);
    env.commit("T-9", "api");
    let hook = env.api.path().join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = env.out(&["done", "T-9", "--push"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let hint = err.lines().find(|l| l.starts_with("hint: ")).unwrap();
    assert!(
        hint.contains("push origin 'x$(id)', then bitgit done T-9 --push"),
        "{err}"
    );
    assert!(clone.exists());
}

#[test]
fn push_that_hangs_is_stopped_and_deletes_nothing() {
    let env = Env::new(false, [None, None], false);
    env.ok(&["run", "T-9", "--repo", "api"]);
    env.commit("T-9", "api");
    let hook = env.api.path().join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\nsleep 30\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        env.home.join("config.toml"),
        "[freshness]\nrefresh_timeout = \"1s\"\n",
    )
    .unwrap();

    let start = std::time::Instant::now();
    let out = env.out(&["done", "T-9", "--push"]);
    let err = stderr(&out);
    assert!(
        start.elapsed() < std::time::Duration::from_secs(20),
        "{err}"
    );
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("cannot verify: push of agent/T-9"), "{err}");
    assert!(err.contains("killed after 1s"), "{err}");
    let hint = err.lines().find(|l| l.starts_with("hint: ")).unwrap();
    assert!(
        hint.contains("push origin agent/T-9, then bitgit done T-9 --push"),
        "{err}"
    );
    assert!(env.task_dir("T-9").join("api/work.txt").exists());
    assert_eq!(env.archived(), 0);
}

#[test]
fn work_saved_while_prs_open_stops_the_delete() {
    let mut env = Env::new(true, [None, None], true);
    env.modes = "acme/api=late".to_owned();
    env.ok(&["run", "T-1"]);
    env.commit("T-1", "api");
    env.commit("T-1", "web");

    let out = env.out(&["done", "T-1", "--pr", "--json"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("task T-1: api changed while the pull requests were opened; nothing deleted"),
        "{err}"
    );
    assert!(err.contains("?? late.txt"), "{err}");
    assert!(
        err.contains("pull requests stay open:\n  api: https://github.com/acme/api/pull/1\n  web: https://github.com/acme/web/pull/1"),
        "{err}"
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["deleted"], false, "{json}");
    assert_eq!(repo(&json, "api")["pr_state"], "created", "{json}");
    assert!(env.task_dir("T-1").join("api/late.txt").exists());
    assert_eq!(env.archived(), 0);
}

#[test]
fn clone_without_its_own_git_gets_a_hint_that_helps() {
    let env = Env::new(false, [None, None], false);
    env.ok(&["run", "T-2", "--repo", "api"]);
    let clone = env.task_dir("T-2").join("api");
    std::fs::remove_dir_all(clone.join(".git")).unwrap();
    // git would otherwise judge the enclosing repository.
    git(&env.proj, &["init", "--quiet"]);

    let out = env.out(&["done", "T-2"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(&format!(
            "cannot verify: not a git repository of its own: {}",
            clone.display()
        )),
        "{err}"
    );
    let hint = err.lines().find(|l| l.starts_with("hint: ")).unwrap();
    assert_eq!(
        hint,
        format!(
            "hint: inspect '{}', move anything worth keeping out of it, then bitgit done T-2 --discard",
            clone.display()
        ),
        "{err}"
    );
    assert!(clone.exists());
}

#[test]
fn planning_reports_the_first_repo_in_manifest_order() {
    // Planned side by side: the error is still api's, whichever finishes first.
    for _ in 0..3 {
        let env = Env::new(false, [None, None], true);
        env.ok(&["run", "T-5"]);
        env.commit("T-5", "api");
        env.commit("T-5", "web");
        let out = env.out(&["done", "T-5", "--pr"]);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.starts_with("bitgit: repo api: push URL"), "{err}");
        assert!(creates(&env.gh_calls()).is_empty());
    }
}

#[test]
fn continued_branch_whose_pr_is_merged_opens_a_new_one_and_says_so() {
    let mut env = Env::new(true, [None, None], true);
    continued_testing_pr(&mut env);
    env.modes = "acme/api=merged".to_owned();

    let out = env.out(&["done", "t-b", "--pr", "--json"]);
    let err = stderr(&out);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains(
            "feat/x's pull request https://github.com/acme/api/pull/5 is merged; opening a new one"
        ),
        "{err}"
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let api = repo(&json, "api");
    assert_eq!(api["pr_state"], "created", "{json}");
    assert_eq!(api["previous_pr_state"], "merged", "{json}");
    let calls = env.gh_calls();
    assert_eq!(calls[1], api_list("feat/x"));
    assert_eq!(
        calls[2],
        strings(&[
            "pr",
            "list",
            "--repo",
            "acme/api",
            "--head",
            "feat/x",
            "--state",
            "all",
            "--json",
            "url,state"
        ])
    );
    assert_eq!(creates(&calls).len(), 1, "{calls:?}");
}

#[test]
fn pr_on_an_enterprise_host_gh_is_logged_in_to() {
    let mut env = Env::on_host("ghe.example.com");
    env.hosts = "ghe.example.com".to_owned();
    env.ok(&["run", "T-1"]);
    let sha = env.commit("T-1", "api");
    env.commit("T-1", "web");

    let json: Value = serde_json::from_str(&env.ok(&["done", "T-1", "--pr", "--json"])).unwrap();
    assert_eq!(json["deleted"], true, "{json}");
    for name in ["api", "web"] {
        assert_eq!(repo(&json, name)["pr_state"], "created", "{json}");
    }
    assert_eq!(remote_branch(&env.api, "agent/T-1"), Some(sha));
    let calls = env.gh_calls();
    let auth = strings(&["auth", "status", "--hostname", "ghe.example.com"]);
    assert_eq!(
        calls.iter().filter(|c| **c == auth).count(),
        1,
        "once per host: {calls:?}"
    );
    let mut repos: Vec<&str> = creates(&calls).iter().map(|c| c[3].as_str()).collect();
    repos.sort();
    assert_eq!(
        repos,
        ["ghe.example.com/acme/api", "ghe.example.com/acme/web"],
        "{calls:?}"
    );
}

#[test]
fn pr_on_an_enterprise_host_gh_does_not_know_pushes_nothing() {
    let env = Env::on_host("ghe.example.com");
    env.ok(&["run", "T-1", "--repo", "api"]);
    env.commit("T-1", "api");

    let out = env.out(&["done", "T-1", "--pr"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("is on ghe.example.com, which gh is not logged in to"),
        "{err}"
    );
    let hint = err.lines().find(|l| l.starts_with("hint: ")).unwrap();
    assert!(
        hint.starts_with(
            "hint: gh auth login --hostname ghe.example.com, then bitgit done T-1 --pr"
        ),
        "{err}"
    );
    assert_eq!(remote_branch(&env.api, "agent/T-1"), None, "pushed anyway");
    assert!(env.task_dir("T-1").join("api/work.txt").exists());
    assert!(creates(&env.gh_calls()).is_empty());
}
