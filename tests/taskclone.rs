//! Integration tests: templates, task clones, removal.
//!
//! The Store is built by hand (the `store` module is not used).

mod support;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use bitgit::fsprobe;
use bitgit::gitx::testutil::{Snapshot, TestDir, TestRemote, git};
use bitgit::paths::Paths;
use bitgit::repoid::RepoId;
use bitgit::taskclone::{self, CloneMode};
use bitgit::template::{CloneConfig, Ensured, Template};

const SETUP: &str = "mkdir -p node_modules && echo run >> node_modules/runs";
const DAY: Duration = Duration::from_secs(24 * 3600);

struct Fx {
    remote: TestRemote,
    paths: Paths,
    tpl: Template,
    cfg: CloneConfig,
}

impl Fx {
    /// Remote with `.gitignore` (ignores the setup output), `a/` and `b/`;
    /// a hand-built Store; template location under a fresh `BITGIT_HOME`.
    /// A copy of one built with git.
    fn new() -> Fx {
        static BUILT: OnceLock<(Snapshot, PathBuf)> = OnceLock::new();
        let (snapshot, store) = BUILT.get_or_init(|| {
            let fx = Fx::build();
            let root = fx.remote.root();
            let store = fx.tpl.store.strip_prefix(root).unwrap().to_owned();
            (Snapshot::of(root), store)
        });
        let dir = TestDir::new();
        snapshot.write_to(dir.path());
        let remote = TestRemote::from_dir(dir);
        let fx = Fx::at(remote);
        // The Store's name comes from the remote's path, which differs.
        std::fs::rename(fx.remote.root().join(store), &fx.tpl.store).unwrap();
        fx
    }

    fn at(remote: TestRemote) -> Fx {
        let paths = Paths::new(remote.root().join("home"));
        let id = RepoId::from_url(&remote.url()).unwrap();
        let tpl = Template::new(&paths, &id, None);
        let cfg = CloneConfig {
            push_url: "git@github.com:org/api.git".into(),
            upload_pack: None,
            sparse: vec![],
            setup: Some(SETUP.into()),
        };
        Fx {
            remote,
            paths,
            tpl,
            cfg,
        }
    }

    /// Built with git.
    fn build() -> Fx {
        let remote = TestRemote::new();
        remote.commit(".gitignore", "node_modules/\n");
        remote.commit("a/x.txt", "x\n");
        remote.commit("b/y.txt", "y\n");
        let fx = Fx::at(remote);
        let (remote, tpl) = (&fx.remote, &fx.tpl);
        let store = tpl.store.to_str().unwrap();
        git(remote.root(), &["init", "--quiet", "--bare", store]);
        let s = &tpl.store;
        git(s, &["remote", "add", "origin", &remote.url()]);
        git(
            s,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/heads/*",
            ],
        );
        git(
            s,
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/tags/*:refs/tags/*",
            ],
        );
        git(s, &["config", "gc.auto", "0"]);
        git(s, &["fetch", "--quiet", "--prune", "origin"]);
        git(s, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        fx
    }

    /// `bitgit`'s own Store fetch, done by hand.
    fn update_store(&self) {
        git(&self.tpl.store, &["fetch", "--quiet", "--prune", "origin"]);
    }

    fn task(&self, name: &str) -> PathBuf {
        self.remote.root().join("proj/.agents/T-1").join(name)
    }

    fn cow(&self) -> bool {
        std::fs::create_dir_all(self.paths.home()).unwrap();
        support::expect_cow(fsprobe::cow_supported(&self.paths, self.paths.home(), false).unwrap())
    }
}

fn local_branches(dir: &Path) -> String {
    git(dir, &["for-each-ref", "--format=%(refname)", "refs/heads"])
}

#[test]
fn template_is_detached_branchless_and_set_up() {
    let fx = Fx::new();
    assert_eq!(fx.tpl.ensure(&fx.cfg, DAY).unwrap(), Ensured::Created);
    let t = &fx.tpl.dir;
    assert_eq!(local_branches(t), "");
    assert!(
        bitgit::gitx::Git::new(t)
            .args(["symbolic-ref", "-q", "HEAD"])
            .run()
            .is_err(),
        "HEAD must be detached"
    );
    assert_eq!(git(t, &["rev-parse", "HEAD"]), fx.remote.sha("main"));
    assert_eq!(
        git(t, &["remote", "get-url", "origin"]),
        fx.tpl.store.to_str().unwrap()
    );
    assert_eq!(
        git(t, &["remote", "get-url", "--push", "origin"]),
        "git@github.com:org/api.git"
    );
    assert_eq!(git(t, &["config", "gc.auto"]), "0");
    assert_eq!(git(t, &["config", "maintenance.auto"]), "false");
    assert!(
        bitgit::gitx::Git::new(t)
            .args(["config", "remote.origin.uploadpack"])
            .run()
            .is_err(),
        "uploadpack unset when not given"
    );
    assert_eq!(
        std::fs::read_to_string(t.join("node_modules/runs")).unwrap(),
        "run\n"
    );
    assert_eq!(git(t, &["status", "--porcelain"]), "");
    assert!(!taskclone::tmp_path(t).exists());

    // Second ensure is a no-op; a forced refresh re-runs setup.
    assert_eq!(fx.tpl.ensure(&fx.cfg, DAY).unwrap(), Ensured::Fresh);
    assert!(fx.tpl.age().unwrap() < DAY);
    assert_eq!(fx.tpl.refresh(&fx.cfg).unwrap(), Ensured::Refreshed);
    assert_eq!(
        std::fs::read_to_string(t.join("node_modules/runs")).unwrap(),
        "run\nrun\n"
    );
}

/// Every tracked file is older (in whole seconds) than the index, so git
/// never treats an entry as "racily clean" and re-hashes it.
fn assert_index_settled(dir: &Path) {
    let secs = |p: &Path| {
        std::fs::symlink_metadata(p)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let index = secs(&dir.join(".git/index"));
    for f in git(dir, &["ls-files"]).lines() {
        assert!(
            secs(&dir.join(f)) < index,
            "{f} is racily clean in {}",
            dir.display()
        );
    }
}

#[test]
fn template_index_is_never_racily_clean() {
    let fx = Fx::new();
    fx.tpl.ensure(&fx.cfg, DAY).unwrap();
    assert_index_settled(&fx.tpl.dir);
    fx.remote.commit("a/x.txt", "x2\n");
    fx.update_store();
    assert_eq!(fx.tpl.refresh(&fx.cfg).unwrap(), Ensured::Refreshed);
    assert_eq!(
        std::fs::read_to_string(fx.tpl.dir.join("a/x.txt")).unwrap(),
        "x2\n"
    );
    assert_index_settled(&fx.tpl.dir);
}

#[test]
fn template_sets_upload_pack_when_given() {
    let fx = Fx::new();
    let cfg = CloneConfig {
        upload_pack: Some("/opt/bitgit upload-pack".into()),
        setup: None,
        ..fx.cfg.clone()
    };
    fx.tpl.ensure(&cfg, DAY).unwrap();
    assert_eq!(
        git(&fx.tpl.dir, &["config", "remote.origin.uploadpack"]),
        "/opt/bitgit upload-pack"
    );
}

#[test]
fn failed_setup_leaves_no_template() {
    let fx = Fx::new();
    let cfg = CloneConfig {
        setup: Some("echo partial > half && echo boom-on-stderr >&2 && exit 3".into()),
        ..fx.cfg.clone()
    };
    let err = fx.tpl.ensure(&cfg, DAY).unwrap_err();
    assert!(err.reason.contains("setup command"), "{}", err.reason);
    assert!(err.detail.unwrap().contains("boom-on-stderr"));
    assert!(!fx.tpl.dir.exists());
    assert!(!taskclone::tmp_path(&fx.tpl.dir).exists());
    // A later good config builds it.
    assert_eq!(fx.tpl.ensure(&fx.cfg, DAY).unwrap(), Ensured::Created);
}

#[test]
fn failed_refresh_setup_removes_template() {
    let fx = Fx::new();
    fx.tpl.ensure(&fx.cfg, DAY).unwrap();
    let bad = CloneConfig {
        setup: Some("exit 1".into()),
        ..fx.cfg.clone()
    };
    assert!(fx.tpl.refresh(&bad).is_err());
    assert!(!fx.tpl.dir.exists());
    assert_eq!(fx.tpl.ensure(&fx.cfg, DAY).unwrap(), Ensured::Created);
}

#[test]
fn sparse_template_and_clones_only_have_the_cone() {
    let fx = Fx::new();
    let cfg = CloneConfig {
        sparse: vec!["a".into()],
        setup: None,
        ..fx.cfg.clone()
    };
    fx.tpl.ensure(&cfg, DAY).unwrap();
    assert!(fx.tpl.dir.join("a/x.txt").is_file());
    assert!(
        fx.tpl.dir.join("README.md").is_file(),
        "cone keeps top-level files"
    );
    assert!(!fx.tpl.dir.join("b").exists());

    let base = fx.remote.sha("main");
    for (name, fallback) in [("cow", false), ("hl", true)] {
        // Linux `cp --reflink=always` fails where macOS `cp -c` copies.
        if !fallback && !fx.cow() {
            eprintln!("skipping cow: volume does not support copy-on-write");
            continue;
        }
        let dest = fx.task(name);
        taskclone::create(&fx.tpl, &cfg, &dest, "agent/T-1", &base, fallback, false).unwrap();
        assert!(dest.join("a/x.txt").is_file(), "{name}");
        assert!(!dest.join("b").exists(), "{name}");
        assert_eq!(git(&dest, &["status", "--porcelain"]), "", "{name}");
    }
}

/// Shared assertions for a fresh task clone at `base` on `agent/T-1`.
fn assert_task_clone(fx: &Fx, dest: &Path, base: &str) {
    assert_eq!(git(dest, &["symbolic-ref", "--short", "HEAD"]), "agent/T-1");
    assert_eq!(git(dest, &["rev-parse", "HEAD"]), base);
    assert_eq!(git(dest, &["status", "--porcelain"]), "");
    assert_eq!(local_branches(dest), "refs/heads/agent/T-1");
    assert!(
        bitgit::gitx::Git::new(dest)
            .args(["config", "branch.agent/T-1.remote"])
            .run()
            .is_err(),
        "--no-track"
    );
    assert_eq!(
        git(dest, &["remote", "get-url", "--push", "origin"]),
        "git@github.com:org/api.git"
    );
    assert_eq!(
        git(dest, &["remote", "get-url", "origin"]),
        fx.tpl.store.to_str().unwrap()
    );
    git(dest, &["checkout", "--quiet", "main"]);
    assert_eq!(git(dest, &["rev-parse", "HEAD"]), fx.remote.sha("main"));
    assert_eq!(
        git(dest, &["rev-parse", "--abbrev-ref", "main@{upstream}"]),
        "origin/main"
    );
    git(dest, &["checkout", "--quiet", "agent/T-1"]);
}

#[test]
fn fallback_clone_is_on_branch_at_base() {
    let fx = Fx::new();
    let base = fx.remote.sha("main~1"); // older than main, so `checkout main` moves
    let dest = fx.task("api");
    let mode = taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", &base, true, false).unwrap();
    assert_eq!(mode, CloneMode::Hardlink);
    assert_task_clone(&fx, &dest, &base);
    assert!(
        !dest.join("node_modules").exists(),
        "setup runs only in templates"
    );
    assert!(!taskclone::tmp_path(&dest).exists());
}

#[test]
fn fallback_when_no_template_exists() {
    let fx = Fx::new();
    let base = fx.remote.sha("main");
    let dest = fx.task("api");
    let mode =
        taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", &base, false, false).unwrap();
    assert_eq!(mode, CloneMode::Hardlink);
    assert_task_clone(&fx, &dest, &base);
}

#[test]
fn cow_clone_is_on_branch_at_base_with_setup_output() {
    let fx = Fx::new();
    if !fx.cow() {
        eprintln!("skipping: volume does not support copy-on-write");
        return;
    }
    fx.tpl.ensure(&fx.cfg, DAY).unwrap();
    let base = fx.remote.sha("main~1");
    let dest = fx.task("api");
    let mode =
        taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", &base, false, false).unwrap();
    assert_eq!(mode, CloneMode::Cow);
    assert_task_clone(&fx, &dest, &base);
    assert_eq!(
        std::fs::read_to_string(dest.join("node_modules/runs")).unwrap(),
        "run\n"
    );
    assert!(!taskclone::tmp_path(&dest).exists());
}

#[test]
fn cow_clone_reaches_base_newer_than_template() {
    let fx = Fx::new();
    if !fx.cow() {
        eprintln!("skipping: volume does not support copy-on-write");
        return;
    }
    fx.tpl.ensure(&fx.cfg, DAY).unwrap();
    let new = fx.remote.commit("a/new.txt", "new\n");
    fx.update_store();
    let dest = fx.task("api");
    let mode = taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", &new, false, false).unwrap();
    assert_eq!(mode, CloneMode::Cow);
    assert_task_clone(&fx, &dest, &new);
    assert!(dest.join("a/new.txt").is_file());
    assert_ne!(
        git(&fx.tpl.dir, &["rev-parse", "HEAD"]),
        new,
        "template untouched"
    );

    // A stale template is refreshed to the new tip.
    assert_eq!(
        fx.tpl.ensure(&fx.cfg, Duration::ZERO).unwrap(),
        Ensured::Refreshed
    );
    assert_eq!(git(&fx.tpl.dir, &["rev-parse", "HEAD"]), new);
    assert_eq!(local_branches(&fx.tpl.dir), "");
}

#[test]
fn stashes_are_isolated_between_task_clones() {
    let fx = Fx::new();
    let base = fx.remote.sha("main");
    let cow = fx.cow();
    if cow {
        fx.tpl.ensure(&fx.cfg, DAY).unwrap();
    }
    let one = fx.task("one");
    let two = fx.task("two");
    taskclone::create(&fx.tpl, &fx.cfg, &one, "agent/T-1", &base, !cow, false).unwrap();
    taskclone::create(&fx.tpl, &fx.cfg, &two, "agent/T-1", &base, !cow, false).unwrap();
    std::fs::write(one.join("README.md"), "dirty\n").unwrap();
    git(&one, &["stash", "push", "--quiet", "-m", "mine"]);
    assert!(git(&one, &["stash", "list"]).contains("mine"));
    assert_eq!(git(&two, &["stash", "list"]), "");
    assert_eq!(git(&two, &["status", "--porcelain"]), "");
}

#[test]
fn concurrent_copies_from_one_template_all_succeed() {
    let fx = Fx::new();
    let cow = fx.cow();
    if cow {
        fx.tpl.ensure(&fx.cfg, DAY).unwrap();
    }
    let base = fx.remote.sha("main");
    let want = if cow {
        CloneMode::Cow
    } else {
        CloneMode::Hardlink
    };
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let (fx, base) = (&fx, &base);
                s.spawn(move || {
                    let dest = fx.task(&format!("r{i}"));
                    let mode =
                        taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", base, false, false)
                            .unwrap();
                    (dest, mode)
                })
            })
            .collect();
        for h in handles {
            let (dest, mode) = h.join().unwrap();
            assert_eq!(mode, want);
            assert_eq!(git(&dest, &["rev-parse", "HEAD"]), base);
            assert_eq!(git(&dest, &["status", "--porcelain"]), "");
        }
    });
}

#[test]
fn existing_dest_is_an_error_and_stale_tmp_is_cleared() {
    let fx = Fx::new();
    let base = fx.remote.sha("main");
    let dest = fx.task("api");
    let tmp = taskclone::tmp_path(&dest);
    std::fs::create_dir_all(tmp.join("junk")).unwrap();
    taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", &base, true, false).unwrap();
    assert!(!tmp.exists());

    let err =
        taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", &base, true, false).unwrap_err();
    assert!(err.reason.contains("already exists"), "{}", err.reason);

    let err = taskclone::create(
        &fx.tpl,
        &fx.cfg,
        &fx.task("x"),
        "agent/T-1",
        "main",
        true,
        false,
    )
    .unwrap_err();
    assert!(
        err.reason.contains("not a full commit id"),
        "{}",
        err.reason
    );
}

#[test]
fn unknown_base_fails_without_leftovers() {
    let fx = Fx::new();
    let dest = fx.task("api");
    let missing = "0123456789abcdef0123456789abcdef01234567";
    assert!(taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", missing, true, false).is_err());
    assert!(!dest.exists());
    assert!(!taskclone::tmp_path(&dest).exists());
}

#[test]
fn remove_deletes_without_leftovers() {
    let fx = Fx::new();
    let base = fx.remote.sha("main");
    let dest = fx.task("api");
    taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", &base, true, false).unwrap();
    let task_dir = dest.parent().unwrap();
    let locks = fx.tpl.lock.parent().unwrap();

    // In-process (not the bitgit binary): the synchronous fallback.
    taskclone::remove(&dest, locks).unwrap();
    assert!(!dest.exists());
    let trash_locks = std::fs::read_dir(locks)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("trash-")
        })
        .count();
    assert_eq!(trash_locks, 0, "trash lock file left behind");
    let names = |d: &Path| -> Vec<String> {
        std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    };
    assert!(names(task_dir).is_empty(), "{:?}", names(task_dir));
    taskclone::remove(&dest, locks).unwrap(); // idempotent
}

#[test]
fn remove_handles_read_only_directories() {
    use std::os::unix::fs::PermissionsExt;
    let dir = bitgit::gitx::testutil::TestDir::new();
    let dest = dir.path().join("task/api");
    // Like a Go module cache: files inside directories of mode 0555, one
    // level nested so the parent must be fixed before the child.
    let ro = dest.join("pkg/mod/cache");
    std::fs::create_dir_all(&ro).unwrap();
    std::fs::write(ro.join("f.go"), "package x\n").unwrap();
    for d in [ro.as_path(), ro.parent().unwrap(), &dest.join("pkg")] {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o555)).unwrap();
    }

    taskclone::remove(&dest, &dir.path().join("locks")).unwrap();
    assert!(!dest.exists());
    let left: Vec<_> = std::fs::read_dir(dir.path().join("task"))
        .unwrap()
        .collect();
    assert!(left.is_empty(), "leftover trash: {left:?}");
}

#[test]
fn task_clones_take_the_pushurl_from_their_own_config() {
    // A template is shared by repo id: another project may have made it
    // with a different URL spelling.
    let fx = Fx::new();
    let cow = fx.cow();
    if cow {
        fx.tpl.ensure(&fx.cfg, DAY).unwrap(); // git@ spelling
    } else {
        eprintln!("skipping cow: volume does not support copy-on-write");
    }
    let https = CloneConfig {
        push_url: "https://github.com/org/api".into(),
        ..fx.cfg.clone()
    };
    let base = fx.remote.sha("main");
    for (task, fallback) in [("cow", false), ("hardlink", true)] {
        if !fallback && !cow {
            continue;
        }
        let dest = fx.task(task);
        let mode =
            taskclone::create(&fx.tpl, &https, &dest, "agent/T-1", &base, fallback, false).unwrap();
        assert_eq!(mode.to_string(), task);
        assert_eq!(
            git(&dest, &["remote", "get-url", "--push", "origin"]),
            "https://github.com/org/api"
        );
    }
}

#[test]
fn gc_and_done_removing_one_trash_dir_both_succeed() {
    // `done` deletes the `.trash-*` it renamed its task to; `gc` deletes any
    // `.trash-*` it finds. Either may finish first.
    let dir = tempfile::tempdir().unwrap();
    let fill = |p: &Path| {
        for d in 0..20 {
            let sub = p.join(format!("d{d}/sub"));
            std::fs::create_dir_all(&sub).unwrap();
            for f in 0..20 {
                std::fs::write(sub.join(format!("f{f}")), "x").unwrap();
            }
        }
    };
    for i in 0..20 {
        let p = dir.path().join(format!(".trash-{i}"));
        fill(&p);
        std::thread::scope(|s| {
            let a = s.spawn(|| taskclone::remove_tree(&p));
            let b = s.spawn(|| taskclone::remove_tree(&p));
            a.join().unwrap().unwrap();
            b.join().unwrap().unwrap();
        });
        assert!(!p.exists());
    }
    // The other side already finished before this one started.
    let p = dir.path().join(".trash-late");
    fill(&p);
    taskclone::remove_tree(&p).unwrap();
    taskclone::remove_tree(&p).unwrap();
}

#[test]
fn sync_refreshes_a_template_only_when_it_is_behind() {
    use bitgit::lock::{Lock, Mode};
    let fx = Fx::new();
    fx.tpl.ensure(&fx.cfg, DAY).unwrap();
    let runs = fx.tpl.dir.join("node_modules/runs");
    let setups = || std::fs::read_to_string(&runs).unwrap().lines().count();
    let before = setups();
    // A run copying the template holds its lock shared: no waiting for it.
    let id = RepoId::from_url(&fx.remote.url()).unwrap();
    let copying = Lock::acquire(fx.paths.template_lock(&id, None), Mode::Shared, DAY).unwrap();
    assert_eq!(fx.tpl.refresh_if_behind(&fx.cfg).unwrap(), Ensured::Current);
    drop(copying);
    assert_eq!(setups(), before, "setup ran again");
    assert!(fx.tpl.age().unwrap() < Duration::from_secs(5));

    let new = fx.remote.commit("a/x.txt", "x2\n");
    fx.update_store();
    assert_eq!(
        fx.tpl.refresh_if_behind(&fx.cfg).unwrap(),
        Ensured::Refreshed
    );
    assert_eq!(git(&fx.tpl.dir, &["rev-parse", "HEAD"]), new);
    assert_eq!(setups(), before + 1);
}

#[test]
fn a_template_stamped_in_the_future_is_refreshed() {
    let fx = Fx::new();
    fx.tpl.ensure(&fx.cfg, DAY).unwrap();
    let later = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let stamp = fx.tpl.dir.join(".git/bitgit-template");
    std::fs::write(&stamp, format!("{later}\n")).unwrap();
    assert_eq!(fx.tpl.age(), None);
    assert_eq!(fx.tpl.ensure(&fx.cfg, DAY).unwrap(), Ensured::Refreshed);
    assert!(fx.tpl.age().unwrap() < Duration::from_secs(5));
}

/// A path that cannot be looked at (here: its parent has no search
/// permission) is an error naming it, never "missing": `to_trash` must not
/// answer "nothing there", `create` must not go on to build it.
#[test]
fn a_path_that_cannot_be_looked_at_is_an_error_not_missing() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fx::new();
    let base = fx.remote.sha("main");
    let dest = fx.task("api");
    taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", &base, true, false).unwrap();
    let task = dest.parent().unwrap();
    let mode = |m| std::fs::set_permissions(task, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o600);
    let denied = dest
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
    if !denied {
        mode(0o755);
        eprintln!("skipping: permissions are not enforced (running as root?)");
        return;
    }

    let err = taskclone::to_trash(&dest, &fx.paths.locks_dir())
        .err()
        .expect("to_trash must not take an unreadable path for a missing one");
    assert!(
        err.reason
            .contains(&format!("cannot read {}", dest.display())),
        "{}",
        err.reason
    );
    let web = fx.task("web");
    let err =
        taskclone::create(&fx.tpl, &fx.cfg, &web, "agent/T-1", &base, true, false).unwrap_err();
    assert!(
        err.reason
            .contains(&format!("cannot read {}", web.display())),
        "{}",
        err.reason
    );

    mode(0o755);
    assert!(dest.join("a/x.txt").exists());
    assert!(!web.exists() && !taskclone::tmp_path(&web).exists());
}

#[test]
fn force_pushed_default_branch_leaves_nothing_behind_in_a_fresh_clone() {
    let fx = Fx::new();
    if !fx.cow() {
        eprintln!("skipping: volume does not support copy-on-write");
        return;
    }
    fx.tpl.ensure(&fx.cfg, DAY).unwrap();
    let old = git(&fx.tpl.dir, &["rev-parse", "HEAD"]);
    // Rewrite main to a commit that does not contain the template's.
    let w = fx.remote.work();
    git(w, &["reset", "--quiet", "--hard", "main~2"]);
    std::fs::write(w.join("c.txt"), "c\n").unwrap();
    git(w, &["add", "-A"]);
    git(w, &["commit", "--quiet", "-m", "rewritten"]);
    git(w, &["push", "--quiet", "--force", "origin", "HEAD:main"]);
    fx.update_store();
    let new = fx.remote.sha("main");
    let dest = fx.task("api");
    taskclone::create(&fx.tpl, &fx.cfg, &dest, "agent/T-1", &new, false, false).unwrap();
    assert!(
        bitgit::gitx::Git::new(&dest)
            .args(["merge-base", "--is-ancestor", &old, &new])
            .run()
            .is_err()
    );
    let report = bitgit::safety::check(&dest).unwrap();
    assert!(report.safe, "{report:?}");

    // A commit the agent really left on a detached HEAD is still reported.
    git(&dest, &["checkout", "--quiet", "--detach"]);
    std::fs::write(dest.join("lost.txt"), "lost\n").unwrap();
    git(&dest, &["add", "-A"]);
    git(&dest, &["commit", "--quiet", "-m", "lost"]);
    let lost = git(&dest, &["rev-parse", "HEAD"]);
    git(&dest, &["checkout", "--quiet", "agent/T-1"]);
    let report = bitgit::safety::check(&dest).unwrap();
    assert!(!report.safe);
    assert!(
        report
            .unpushed
            .iter()
            .any(|u| u.commits.iter().any(|c| c.sha == lost)),
        "{report:?}"
    );
}

#[test]
fn setup_editing_a_tracked_file_breaks_no_refresh_and_no_clone() {
    let fx = Fx::new();
    let lock = fx.remote.commit("package-lock.json", "v1\n");
    fx.update_store();
    // Like `npm install` rewriting the lockfile, plus its untracked output.
    let cfg = CloneConfig {
        setup: Some(format!("{SETUP} && echo setup >> package-lock.json")),
        ..fx.cfg.clone()
    };
    fx.tpl.ensure(&cfg, DAY).unwrap();
    let new = fx.remote.commit("package-lock.json", "v2\n");
    fx.update_store();
    assert_eq!(fx.tpl.refresh(&cfg).unwrap(), Ensured::Refreshed);
    assert_eq!(git(&fx.tpl.dir, &["rev-parse", "HEAD"]), new);
    assert_eq!(
        std::fs::read_to_string(fx.tpl.dir.join("package-lock.json")).unwrap(),
        "v2\nsetup\n"
    );
    if !fx.cow() {
        eprintln!("skipping clones: volume does not support copy-on-write");
        return;
    }
    // A base with another lockfile, and the template's own commit.
    for (name, base) in [("old", &lock), ("same", &new)] {
        let dest = fx.task(name);
        let mode =
            taskclone::create(&fx.tpl, &cfg, &dest, "agent/T-1", base, false, false).unwrap();
        assert_eq!(mode, CloneMode::Cow);
        assert_eq!(git(&dest, &["rev-parse", "HEAD"]), *base);
        let report = bitgit::safety::check(&dest).unwrap();
        assert!(report.safe, "{name}: {report:?}");
        assert!(dest.join("node_modules/runs").is_file(), "{name}");
    }
}
