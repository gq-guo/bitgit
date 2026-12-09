//! Helpers shared by the Store integration tests.
#![allow(dead_code)] // each test crate uses a different subset

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bitgit::gitx::testutil::{TestRemote, git};
use bitgit::paths::Paths;
use bitgit::repoid::RepoId;
use bitgit::store::{DEFAULT_LOCK_TIMEOUT, Origin, Store};

/// The (not yet created) Store of `remote` under `<root>/<home>`.
pub fn store_in(remote: &TestRemote, home: &str) -> Store {
    let id = RepoId::from_url(&remote.url()).unwrap();
    Store::new(&Paths::new(remote.root().join(home)), &id)
}

pub fn create(remote: &TestRemote, home: &str, branches: &[String], seed: Option<&Path>) -> Store {
    let store = store_in(remote, home);
    let origin = Origin {
        url: &remote.url(),
        branches,
        seed,
        fetch_timeout: None,
    };
    assert!(store.ensure(&origin, DEFAULT_LOCK_TIMEOUT).unwrap());
    store
}

/// `<refname> <sha>` of every ref, one per line.
pub fn refs(repo: &Path) -> String {
    git(repo, &["for-each-ref", "--format=%(refname) %(objectname)"])
}

/// Counts the Store's fetches from the remote: wraps its `upload-pack` so
/// each remote connection appends a line to the returned file.
pub fn count_fetches(store: &Store) -> PathBuf {
    let count = store.path().parent().unwrap().join("fetch-count");
    std::fs::write(&count, "").unwrap();
    let wrapper = format!("echo x >> '{}'; git upload-pack", count.display());
    git(
        store.path(),
        &["config", "remote.origin.uploadpack", &wrapper],
    );
    count
}

pub fn fetches(count: &Path) -> usize {
    std::fs::read_to_string(count).unwrap().lines().count()
}

/// Makes the Store's last fetch an hour old, i.e. past any test TTL.
pub fn age(store: &Store) {
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(store.fetch_mark())
        .unwrap()
        .set_modified(hour_ago)
        .unwrap();
}
