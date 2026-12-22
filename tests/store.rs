//! Store layer against a local bare "GitHub" (`TestRemote`).

mod common;

use std::sync::{Arc, Barrier};
use std::time::Duration;

use bitgit::gitx::testutil::{TestRemote, git};
use bitgit::store::{DEFAULT_LOCK_TIMEOUT, Origin, Refresh, RefreshOpts};
use common::{age, count_fetches, create, fetches, refs, store_in};

fn expired() -> RefreshOpts {
    RefreshOpts {
        ttl: Duration::ZERO,
        ..RefreshOpts::default()
    }
}

#[test]
fn head_follows_remote_default_branch_and_store_is_clonable() {
    let remote = TestRemote::with_default_branch("trunk");
    let store = create(&remote, "home", &[], None);
    assert_eq!(
        git(store.path(), &["symbolic-ref", "HEAD"]),
        "refs/heads/trunk"
    );
    git(
        remote.root(),
        &["clone", "--quiet", store.path().to_str().unwrap(), "clone"],
    );
    let clone = remote.root().join("clone");
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), remote.sha("trunk"));
    assert_eq!(git(&clone, &["branch", "--show-current"]), "trunk");

    let cfg = |k: &str| git(store.path(), &["config", "--get-all", k]);
    assert_eq!(cfg("remote.origin.url"), remote.url());
    assert_eq!(
        cfg("remote.origin.fetch"),
        "+refs/heads/*:refs/heads/*\n+refs/tags/*:refs/tags/*"
    );
    assert_eq!(cfg("gc.auto"), "0");
    assert_eq!(cfg("maintenance.auto"), "false");
    assert!(store.fetched_at().is_some());
}

#[test]
fn fetches_heads_and_tags_but_not_pull_refs() {
    let remote = TestRemote::new();
    remote.branch("feature/x");
    remote.commit("f.txt", "f\n");
    remote.tag("v1");
    let main = remote.sha("main");
    git(remote.path(), &["update-ref", "refs/pull/1/head", &main]);

    let store = create(&remote, "home", &[], None);
    let all = refs(store.path());
    assert!(!all.contains("refs/pull/"), "{all}");
    assert_eq!(
        all,
        format!(
            "refs/heads/feature/x {f}\nrefs/heads/main {main}\nrefs/tags/v1 {f}",
            f = remote.sha("feature/x")
        )
    );
}

#[test]
fn branch_patterns_narrow_the_fetch() {
    let remote = TestRemote::new();
    remote.branch("release/1");
    remote.branch("feature");
    remote.tag("v1");
    remote.checkout("main");
    let pats = ["main".to_owned(), "release/*".to_owned()];
    let store = create(&remote, "home", &pats, None);
    let heads = git(
        store.path(),
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/tags",
        ],
    );
    assert_eq!(heads, "refs/heads/main\nrefs/heads/release/1\nrefs/tags/v1");

    // Default branch not covered: error, nothing left behind.
    let store = store_in(&remote, "home2");
    let only = ["release/*".to_owned()];
    let origin = Origin {
        url: &remote.url(),
        branches: &only,
        seed: None,
        fetch_timeout: None,
    };
    let err = store.ensure(&origin, DEFAULT_LOCK_TIMEOUT).unwrap_err();
    assert!(err.reason.contains("default branch main"), "{err:?}");
    assert!(!store.exists());
    let stores = std::fs::read_dir(store.path().parent().unwrap()).unwrap();
    assert_eq!(stores.count(), 0, "no .tmp left behind");

    let bad = ["a:b".to_owned()];
    let origin = Origin {
        branches: &bad,
        ..origin
    };
    assert!(store.ensure(&origin, DEFAULT_LOCK_TIMEOUT).is_err());
}

#[test]
fn seeding_gives_the_same_store_and_drops_seed_refs() {
    let remote = TestRemote::new();
    remote.tag("v1");
    git(remote.root(), &["clone", "--quiet", &remote.url(), "seed"]);
    let seed = remote.root().join("seed");
    git(&seed, &["checkout", "--quiet", "-b", "local-only"]);
    std::fs::write(seed.join("l.txt"), "l\n").unwrap();
    git(&seed, &["add", "-A"]);
    git(&seed, &["commit", "--quiet", "-m", "local"]);
    git(&seed, &["tag", "local-tag"]);
    remote.commit("after-seed.txt", "x\n");

    let seeded = create(&remote, "seeded", &[], Some(&seed));
    let plain = create(&remote, "plain", &[], None);
    assert_eq!(refs(seeded.path()), refs(plain.path()));
    assert_eq!(
        git(seeded.path(), &["for-each-ref", "refs/seed/"]),
        "",
        "refs/seed/* removed"
    );
    assert_eq!(
        git(seeded.path(), &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );
}

#[test]
fn base_pack_gets_a_keep_file() {
    let remote = TestRemote::new();
    // More than fetch.unpackLimit (100) objects so the fetch keeps a pack.
    for i in 0..150 {
        std::fs::write(remote.work().join(format!("f{i}.txt")), format!("{i}\n")).unwrap();
    }
    remote.commit("last.txt", "last\n");
    let store = create(&remote, "home", &[], None);
    let pack_dir = store.path().join("objects/pack");
    let keeps: Vec<_> = std::fs::read_dir(&pack_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "keep"))
        .collect();
    assert_eq!(keeps.len(), 1, "{keeps:?}");
    assert!(keeps[0].with_extension("pack").is_file());
}

#[test]
fn ensure_is_idempotent_and_failed_creation_leaves_nothing() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    let origin = Origin {
        url: &remote.url(),
        ..Origin::default()
    };
    assert!(!store.ensure(&origin, DEFAULT_LOCK_TIMEOUT).unwrap());

    let missing = store_in(&remote, "home2");
    let gone = remote
        .root()
        .join("nope.git")
        .to_string_lossy()
        .into_owned();
    let err = missing
        .ensure(
            &Origin {
                url: &gone,
                ..Origin::default()
            },
            DEFAULT_LOCK_TIMEOUT,
        )
        .unwrap_err();
    assert!(err.reason.contains("cannot fetch"), "{err:?}");
    assert!(err.hint.starts_with("git ls-remote"), "{err:?}");
    assert!(!missing.exists());
}

#[test]
fn ttl_skips_the_network_until_it_expires() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    let count = count_fetches(&store);
    let new = remote.commit("b.txt", "b\n");

    assert_eq!(
        store.refresh(&RefreshOpts::default()).unwrap(),
        Refresh::Fresh
    );
    assert_eq!(fetches(&count), 0);
    assert_ne!(store.resolve("main").unwrap(), new);

    age(&store);
    assert_eq!(
        store.refresh(&RefreshOpts::default()).unwrap(),
        Refresh::Fetched
    );
    assert_eq!(fetches(&count), 1);
    assert_eq!(store.resolve("main").unwrap(), new);

    // Fresh again, but --fresh ignores the TTL.
    let force = RefreshOpts {
        force: true,
        ..RefreshOpts::default()
    };
    assert_eq!(store.refresh(&force).unwrap(), Refresh::Fetched);
    assert_eq!(
        fetches(&count),
        3,
        "fetch + ls-remote for the default branch"
    );
}

#[test]
fn fetch_prunes_deleted_branches() {
    let remote = TestRemote::new();
    remote.branch("gone");
    remote.checkout("main");
    let store = create(&remote, "home", &[], None);
    remote.delete_branch("gone");
    store.refresh(&expired()).unwrap();
    assert!(store.resolve("gone").is_err());
}

#[test]
fn concurrent_refreshes_fetch_once() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    let count = count_fetches(&store);
    let new = remote.commit("c.txt", "c\n");
    age(&store);

    let n = 8;
    let barrier = Arc::new(Barrier::new(n));
    let threads: Vec<_> = (0..n)
        .map(|_| {
            let (store, barrier) = (store.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                store.refresh(&RefreshOpts::default()).unwrap()
            })
        })
        .collect();
    let outcomes: Vec<Refresh> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(fetches(&count), 1, "{outcomes:?}");
    assert_eq!(
        outcomes.iter().filter(|o| **o == Refresh::Fetched).count(),
        1,
        "{outcomes:?}"
    );
    assert!(
        outcomes
            .iter()
            .all(|o| matches!(o, Refresh::Fetched | Refresh::Joined | Refresh::Fresh)),
        "{outcomes:?}"
    );
    assert_eq!(store.resolve("main").unwrap(), new);
}

#[test]
fn offline_warns_but_forced_refresh_fails() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    let before = store.resolve("main").unwrap();
    std::fs::rename(remote.path(), remote.root().join("unreachable.git")).unwrap();

    assert_eq!(store.refresh(&expired()).unwrap(), Refresh::Stale);
    assert_eq!(store.resolve("main").unwrap(), before);

    let force = RefreshOpts {
        force: true,
        ..RefreshOpts::default()
    };
    let err = store.refresh(&force).unwrap_err();
    assert!(err.reason.contains("cannot fetch"), "{err:?}");
    assert!(err.hint.contains("fetch --prune origin"), "{err:?}");
}

/// Replaces the Store's remote `upload-pack` with `script` (run by `sh`);
/// each connection first appends a line to the returned file.
fn remote_runs(store: &bitgit::store::Store, script: &str) -> std::path::PathBuf {
    let count = count_fetches(store);
    let wrapper = format!("echo x >> '{}'; {script}", count.display());
    git(
        store.path(),
        &["config", "remote.origin.uploadpack", &wrapper],
    );
    count
}

#[test]
fn waiters_do_not_retry_a_fetch_that_just_failed() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    let before = store.resolve("main").unwrap();
    let count = remote_runs(&store, "sleep 1; echo denied >&2; exit 1");
    age(&store);

    let n = 6;
    let barrier = Arc::new(Barrier::new(n));
    let threads: Vec<_> = (0..n)
        .map(|_| {
            let (store, barrier) = (store.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                store.refresh(&expired()).unwrap()
            })
        })
        .collect();
    let outcomes: Vec<Refresh> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(fetches(&count), 1, "one failed fetch, not one per waiter");
    assert!(
        outcomes.iter().all(|o| *o == Refresh::Stale),
        "{outcomes:?}"
    );
    assert_eq!(store.resolve("main").unwrap(), before);

    // A later caller tries again (and a forced one always does).
    assert_eq!(store.refresh(&expired()).unwrap(), Refresh::Stale);
    assert_eq!(fetches(&count), 2);
}

#[test]
fn hanging_remote_is_given_up_on() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    let before = store.resolve("main").unwrap();
    // `#`: git appends the repository path to the command.
    let count = remote_runs(&store, "sleep 30 #");
    age(&store);
    let started = std::time::Instant::now();
    let waiter = |delay: u64, opts: RefreshOpts| {
        let store = store.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(delay));
            let r = store.refresh(&opts).unwrap();
            (r, started.elapsed())
        })
    };
    // Waits for the hung fetch, then reuses its failure.
    let patient = waiter(300, expired());
    // Gives up waiting before the fetch does.
    let impatient = waiter(
        300,
        RefreshOpts {
            lock_timeout: Duration::from_millis(500),
            ..expired()
        },
    );
    let opts = RefreshOpts {
        fetch_timeout: Duration::from_secs(3),
        ..expired()
    };
    assert_eq!(store.refresh(&opts).unwrap(), Refresh::Stale);
    let killed_at = started.elapsed();
    assert!(killed_at >= Duration::from_secs(3), "{killed_at:?}");
    let (r, at) = impatient.join().unwrap();
    assert_eq!(r, Refresh::Stale);
    assert!(at < killed_at, "impatient waiter took {at:?}");
    let (r, _) = patient.join().unwrap();
    assert_eq!(r, Refresh::Stale);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(15), "took {took:?}");
    assert_eq!(fetches(&count), 1, "nobody retried the hung fetch");
    assert_eq!(store.resolve("main").unwrap(), before);
}

#[test]
fn resolves_branch_sha_and_tag_refs() {
    let remote = TestRemote::new();
    let first = remote.sha("main");
    remote.tag("v1");
    git(remote.work(), &["tag", "-a", "-m", "annotated", "v2"]);
    git(
        remote.work(),
        &["push", "--quiet", "origin", "refs/tags/v2"],
    );
    let second = remote.commit("x.txt", "x\n");
    remote.branch("release/1");
    let store = create(&remote, "home", &[], None);

    assert_eq!(store.resolve("main").unwrap(), second);
    assert_eq!(store.resolve("release/1").unwrap(), second);
    assert_eq!(store.resolve("tag:v1").unwrap(), first);
    assert_eq!(
        store.resolve("tag:v2").unwrap(),
        first,
        "peeled to the commit"
    );
    assert_eq!(store.resolve(&format!("sha:{first}")).unwrap(), first);
    assert_eq!(
        store.resolve(&format!("sha:{}", &first[..8])).unwrap(),
        first
    );

    for missing in ["nope", "tag:nope", "sha:deadbeef"] {
        let err = store.resolve(missing).unwrap_err();
        assert!(err.reason.contains("not found"), "{missing}: {err:?}");
    }
    for bad in [
        "", "main^", "main~1", "a..b", "tag:", "sha:xyz", "sha:12", "HEAD@{1}",
    ] {
        let err = store.resolve(bad).unwrap_err();
        assert!(err.reason.contains("invalid ref"), "{bad}: {err:?}");
    }
}

fn loose_objects(store: &bitgit::store::Store) -> usize {
    std::fs::read_dir(store.path().join("objects"))
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name().len() == 2 && e.file_name() != "..")
        .map(|e| std::fs::read_dir(e.path()).unwrap().count())
        .sum()
}

#[test]
// Over a thousand loose objects: almost half of this file's time.
#[ignore = "heavy"]
fn refreshes_pack_loose_objects_once_there_are_many() {
    let remote = TestRemote::new();
    let store = create(&remote, "home", &[], None);
    // Each fetch brings fewer than fetch.unpackLimit (100) objects: loose.
    let mut most = 0;
    for round in 0..12 {
        for i in 0..90 {
            let f = remote.work().join(format!("r{round}-{i}.txt"));
            std::fs::write(f, format!("{round} {i}\n")).unwrap();
        }
        remote.commit(&format!("r{round}.txt"), "x\n");
        assert_eq!(store.refresh(&expired()).unwrap(), Refresh::Fetched);
        most = most.max(loose_objects(&store));
    }
    assert!(most > 900, "loose objects never piled up: {most}");
    assert!(
        loose_objects(&store) <= bitgit::store::LOOSE_LIMIT,
        "never repacked"
    );
    git(
        store.path(),
        &["fsck", "--connectivity-only", "--no-progress"],
    );
    assert!(store.resolve("main").is_ok());
}

#[test]
fn head_follows_a_renamed_default_branch() {
    let remote = TestRemote::with_default_branch("master");
    let store = create(&remote, "home", &[], None);
    let tip = remote.sha("master");
    git(remote.path(), &["branch", "-m", "master", "main"]);
    assert_eq!(
        git(remote.path(), &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );

    store.refresh(&expired()).unwrap();
    assert_eq!(
        git(store.path(), &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );
    assert_eq!(git(store.path(), &["rev-parse", "HEAD"]), tip);
}

#[test]
fn forced_refresh_follows_a_changed_default_branch() {
    let remote = TestRemote::new();
    remote.branch("next");
    let store = create(&remote, "home", &[], None);
    git(remote.path(), &["symbolic-ref", "HEAD", "refs/heads/next"]);
    let count = count_fetches(&store);

    // Unforced, HEAD still resolves: the fetch alone, no ls-remote.
    store.refresh(&expired()).unwrap();
    assert_eq!(fetches(&count), 1);
    assert_eq!(
        git(store.path(), &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );

    let force = RefreshOpts {
        force: true,
        ..RefreshOpts::default()
    };
    store.refresh(&force).unwrap();
    assert_eq!(fetches(&count), 3, "fetch + ls-remote");
    assert_eq!(
        git(store.path(), &["symbolic-ref", "HEAD"]),
        "refs/heads/next"
    );
}
