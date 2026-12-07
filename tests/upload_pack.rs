//! End-to-end transparent fetch: a clone whose
//! `remote.origin.uploadpack` is `bitgit upload-pack` gets new remote
//! commits with a plain `git pull`, through the Store.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use bitgit::gitx::testutil::{TestRemote, git};
use bitgit::store::Store;
use common::{age, count_fetches, create, fetches};

/// A task-clone-like clone of the Store: fetch via bitgit, push to the remote.
fn clone_of(store: &Store, remote: &TestRemote, name: &str) -> PathBuf {
    git(
        remote.root(),
        &["clone", "--quiet", store.path().to_str().unwrap(), name],
    );
    let dir = remote.root().join(name);
    let uploadpack = format!("{} upload-pack", env!("CARGO_BIN_EXE_bitgit"));
    git(&dir, &["config", "remote.origin.uploadpack", &uploadpack]);
    git(&dir, &["config", "remote.origin.pushurl", &remote.url()]);
    dir
}

fn git_out(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn git_pull_goes_through_the_store_and_push_goes_to_the_remote() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    let clone = clone_of(&store, &remote, "task");
    let count = count_fetches(&store);

    let new = remote.commit("new.txt", "new\n");
    age(&store);
    let out = git_out(&clone, &["pull", "--quiet"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), new);
    assert_eq!(fetches(&count), 1);

    // Within the TTL another pull does not touch the remote.
    let out = git_out(&clone, &["pull", "--quiet"]);
    assert!(out.status.success());
    assert_eq!(fetches(&count), 1);

    std::fs::write(clone.join("mine.txt"), "mine\n").unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "--quiet", "-m", "mine"]);
    git(
        &clone,
        &["push", "--quiet", "origin", "HEAD:refs/heads/agent/T-1"],
    );
    assert_eq!(
        remote.sha("refs/heads/agent/T-1"),
        git(&clone, &["rev-parse", "HEAD"])
    );
}

#[test]
fn concurrent_git_fetches_hit_the_remote_once() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    let clones: Vec<PathBuf> = (0..4)
        .map(|i| clone_of(&store, &remote, &format!("task{i}")))
        .collect();
    let count = count_fetches(&store);
    let new = remote.commit("new.txt", "new\n");
    age(&store);

    let children: Vec<_> = clones
        .iter()
        .map(|c| {
            Command::new("git")
                .arg("-C")
                .arg(c)
                .args(["fetch", "--quiet", "origin"])
                .spawn()
                .unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(fetches(&count), 1);
    for c in &clones {
        assert_eq!(git(c, &["rev-parse", "origin/main"]), new);
    }
}

#[test]
fn pull_still_works_offline_with_a_warning() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    let clone = clone_of(&store, &remote, "task");
    let head = git(&clone, &["rev-parse", "HEAD"]);
    std::fs::rename(remote.path(), remote.root().join("unreachable.git")).unwrap();
    age(&store);

    let out = git_out(&clone, &["pull"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("bitgit: warning: cannot fetch"), "{stderr}");
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), head);
}

#[test]
fn freshness_ttl_comes_from_config_toml() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    let clone = clone_of(&store, &remote, "task");
    let count = count_fetches(&store);
    remote.commit("new.txt", "new\n");
    age(&store); // last fetch an hour ago: stale under the 30s default

    let home = remote.root().join("home");
    std::fs::write(home.join("config.toml"), "[freshness]\nttl = \"2h\"\n").unwrap();
    assert!(git_out(&clone, &["fetch", "--quiet"]).status.success());
    assert_eq!(
        fetches(&count),
        0,
        "an hour-old fetch is fresh under ttl = 2h"
    );

    std::fs::write(home.join("config.toml"), "[freshness]\nttl = \"30m\"\n").unwrap();
    assert!(git_out(&clone, &["fetch", "--quiet"]).status.success());
    assert_eq!(fetches(&count), 1);
}
