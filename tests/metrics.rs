//! Event log and `bitgit status --metrics`.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use bitgit::gitx::testutil::{self, TestDir, TestRemote, git};
use bitgit::metrics::{self, Kind, UploadPackResult};
use bitgit::paths::Paths;
use bitgit::repoid::RepoId;
use bitgit::store::Store;
use common::age;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_bitgit");

fn bitgit(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    testutil::isolate();
    Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env("BITGIT_HOME", home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn ok(home: &Path, cwd: &Path, args: &[&str]) -> String {
    let out = bitgit(home, cwd, args);
    assert!(
        out.status.success(),
        "{args:?}:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn metrics_json(home: &Path, cwd: &Path) -> Value {
    let v: Value =
        serde_json::from_str(&ok(home, cwd, &["status", "--metrics", "--json"])).unwrap();
    v["metrics"].clone()
}

fn events_file(home: &Path) -> PathBuf {
    home.join("logs").join(metrics::FILE_NAME)
}

/// A project `proj` with one repo `api` on `remote`, plus its home.
fn setup(remote: &TestRemote) -> (PathBuf, PathBuf) {
    let home = remote.root().join("home");
    let proj = remote.root().join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(
        proj.join(".bitgit.toml"),
        format!(
            "[project]\nname = \"p\"\n\n[[repo]]\nname = \"api\"\nurl = \"{}\"\n",
            remote.url()
        ),
    )
    .unwrap();
    (home, proj.canonicalize().unwrap())
}

#[test]
fn no_events_reports_zeros() {
    let dir = TestDir::new();
    let home = dir.path().join("home"); // does not even exist
    let m = metrics_json(&home, dir.path());
    assert_eq!(m["events"], 0);
    assert_eq!(m["skipped_lines"], 0);
    assert_eq!(m["repos"], Value::Array(vec![]));
    let t = &m["total"];
    assert_eq!(t["run"]["count"], 0);
    assert_eq!(t["run"]["p50_ms"], Value::Null);
    assert_eq!(t["fetch"]["count"], 0);
    assert_eq!(t["fetch"]["per_task_start"], Value::Null);
    assert_eq!(t["upload_pack"]["hit_ratio"], Value::Null);
    assert_eq!(t["done_blocked"], 0);
    assert_eq!(t["disk"]["store_bytes"], 0);

    // An empty file is the same.
    std::fs::create_dir_all(home.join("logs")).unwrap();
    std::fs::write(events_file(&home), "").unwrap();
    assert_eq!(metrics_json(&home, dir.path())["events"], 0);
    let human = ok(&home, dir.path(), &["status", "--metrics"]);
    assert!(human.contains("task starts: 0"), "{human}");
    assert!(human.contains("apparent"), "{human}");
}

#[test]
fn run_fetch_upload_pack_and_done_are_counted() {
    let remote = TestRemote::new();
    let (home, proj) = setup(&remote);
    for task in ["T-1", "T-2"] {
        ok(&home, &proj, &["run", "--task", task]);
    }
    let t1 = proj.join(".agents/T-1/api");
    let t2 = proj.join(".agents/T-2/api");

    // Transparent fetches: within the TTL of the Store creation (hit), then
    // after aging the Store (miss: a fetch from the remote).
    git(&t1, &["fetch", "--quiet"]);
    let store = Store::new(
        &Paths::new(&home),
        &RepoId::from_url(&remote.url()).unwrap(),
    );
    age(&store);
    remote.commit("new.txt", "new\n");
    git(&t1, &["fetch", "--quiet"]);

    // done blocked once: unpushed commit.
    std::fs::write(t2.join("w.txt"), "w").unwrap();
    git(&t2, &["add", "-A"]);
    git(&t2, &["commit", "--quiet", "-m", "w"]);
    assert!(
        !bitgit(&home, &proj, &["done", "--task", "T-2"])
            .status
            .success()
    );

    let m = metrics_json(&home, &proj);
    assert_eq!(m["skipped_lines"], 0, "{m}");
    let repos = m["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 1, "{m}");
    let r = &repos[0];
    assert_eq!(r["id"], store.id().as_str());

    assert_eq!(r["run"]["count"], 2, "{m}");
    let cow = r["run"]["cow"].as_u64().unwrap();
    assert_eq!(cow + r["run"]["fallback"].as_u64().unwrap(), 2);
    assert!(r["run"]["p50_ms"].as_u64().unwrap() <= r["run"]["p95_ms"].as_u64().unwrap());

    // Creation + the aged refresh.
    assert_eq!(r["fetch"]["count"], 2, "{m}");
    assert_eq!(r["fetch"]["failed"], 0);
    assert!(r["fetch"]["bytes"].as_u64().unwrap() > 0);
    assert_eq!(r["fetch"]["per_task_start"], 1.0);

    assert_eq!(r["upload_pack"]["count"], 2, "{m}");
    assert_eq!(r["upload_pack"]["ttl_hits"], 1);
    assert_eq!(r["upload_pack"]["hit_ratio"], 0.5);
    assert_eq!(r["done_blocked"], 1);

    let disk = &r["disk"];
    assert!(disk["store_bytes"].as_u64().unwrap() > 0);
    assert_eq!(disk["tasks"].as_array().unwrap().len(), 2);
    assert!(disk["task_bytes"].as_u64().unwrap() > 0);
    assert_eq!(m["total"]["run"]["count"], 2);
    assert_eq!(
        m["total"]["disk"]["tasks"].as_array().unwrap().len(),
        2,
        "{m}"
    );
    let shown = ok(&home, &proj, &["status", "--metrics"]);
    let total = shown.split("\n  total\n").nth(1).unwrap_or_default();
    assert!(
        total.lines().next().unwrap_or_default().ends_with(" in 2"),
        "{shown}"
    );
    assert_eq!(m["total"]["done_blocked"], 1);

    // Every line is a complete event; none carries the remote URL.
    let text = std::fs::read_to_string(events_file(&home)).unwrap();
    assert!(!text.contains(&remote.url()), "{text}");
    for line in text.lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        for key in ["ts", "repo", "event"] {
            assert!(v.get(key).is_some(), "{line}");
        }
    }

    let human = ok(&home, &proj, &["status", "--metrics"]);
    assert!(human.contains("task starts: 2"), "{human}");
    assert!(human.contains("done blocked: 1"), "{human}");
}

#[test]
fn concurrent_writers_never_produce_bad_lines() {
    let dir = TestDir::new();
    let paths = Paths::new(dir.path().join("home"));
    // Long task ids make each line ~200 bytes, so torn writes would show.
    let threads: Vec<_> = (0..16)
        .map(|t| {
            let paths = paths.clone();
            std::thread::spawn(move || {
                let id = RepoId::parse(&format!("github.com-org-repo{t}")).unwrap();
                for i in 0..300 {
                    metrics::record(
                        &paths,
                        &id,
                        Kind::DoneBlocked {
                            task: format!("{t}-{i}-{}", "x".repeat(90)),
                        },
                    );
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let (events, skipped) = metrics::read(&metrics::file(&paths)).unwrap();
    assert_eq!(skipped, 0);
    assert_eq!(events.len(), 16 * 300);
}

#[test]
// Twenty processes at once.
#[ignore = "heavy"]
fn concurrent_processes_never_produce_bad_lines() {
    let remote = TestRemote::new();
    let store = common::create(&remote, "home", &[], None);
    let home = remote.root().join("home");
    let children: Vec<_> = (0..20)
        .map(|_| {
            Command::new(BIN)
                .arg("upload-pack")
                .arg(store.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut c in children {
        c.wait().unwrap();
    }
    let (events, skipped) = metrics::read(&events_file(&home)).unwrap();
    assert_eq!(skipped, 0);
    let uploads = events
        .iter()
        .filter(|e| matches!(e.kind, Kind::UploadPack { .. }))
        .count();
    assert_eq!(uploads, 20);
}

/// `upload-pack` with EOF on stdin: the ref advertisement on stdout.
fn advertise(program: &str, args: &[&str], store: &Path) -> Output {
    testutil::isolate();
    Command::new(program)
        .args(args)
        .arg(store)
        .env_remove("GIT_PROTOCOL")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn upload_pack_stdout_is_only_the_git_protocol() {
    let remote = TestRemote::new();
    let store = common::create(&remote, "home", &[], None);
    let home = remote.root().join("home");
    let expected = advertise("git", &["upload-pack"], store.path());
    assert!(!expected.stdout.is_empty());

    let check = |what: &str| {
        let got = advertise(BIN, &["upload-pack"], store.path());
        assert_eq!(got.status.code(), expected.status.code(), "{what}");
        assert!(got.stdout == expected.stdout, "{what}: stdout differs");
    };
    check("within the TTL");
    age(&store);
    check("after a fetch from the remote");
    let (events, _) = metrics::read(&events_file(&home)).unwrap();
    let results: Vec<UploadPackResult> = events
        .iter()
        .filter_map(|e| match e.kind {
            Kind::UploadPack { result } => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [UploadPackResult::Fresh, UploadPackResult::Fetched]
    );

    // Recording fails (logs/ is a file): same output, same exit status.
    std::fs::remove_dir_all(home.join("logs")).unwrap();
    std::fs::write(home.join("logs"), "not a directory").unwrap();
    check("with an unwritable log");
    age(&store);
    check("fetching with an unwritable log");
}
