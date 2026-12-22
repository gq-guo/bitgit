//! `bitgit gc` through the real binary.

mod support;

use std::collections::BTreeSet;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use bitgit::config::projects;
use bitgit::gitx::testutil::{TestDir, TestRemote, git};
use bitgit::manifest::{Task, TaskId};
use support::{Env, commit_files, fsck, paths_in, project, stderr, wait_for, wait_until};

/// Inodes of the `.pack` files of a repository (`.git` dir or bare).
fn pack_inodes(git_dir: &Path) -> BTreeSet<u64> {
    std::fs::read_dir(git_dir.join("objects/pack"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".pack"))
        .map(|e| e.metadata().unwrap().ino())
        .collect()
}

/// Object files of a template (`objects/` but `info/`) that are not the
/// same file as the Store's at the same place.
fn unlinked_objects(tpl: &Path, store: &Path) -> Vec<PathBuf> {
    let objects = tpl.join(".git/objects");
    let mut out = Vec::new();
    for top in std::fs::read_dir(&objects).unwrap().flatten() {
        if top.file_name() == "info" || !top.path().is_dir() {
            continue;
        }
        for f in std::fs::read_dir(top.path()).unwrap().flatten() {
            let rel = f.path().strip_prefix(&objects).unwrap().to_owned();
            let same = std::fs::metadata(store.join("objects").join(&rel))
                .is_ok_and(|m| m.ino() == f.metadata().unwrap().ino());
            if !same {
                out.push(rel);
            }
        }
    }
    out
}

/// Replaces one object file of the template by a copy: it is no longer the
/// Store's file, so gc must rebuild the template.
fn copy_one_object(tpl: &Path) {
    let objects = tpl.join(".git/objects");
    let f = std::fs::read_dir(&objects)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name() != "info" && e.path().is_dir())
        .flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten())
        .map(|e| e.path())
        .next()
        .expect("an object file");
    let tmp = f.with_extension("copy");
    std::fs::copy(&f, &tmp).unwrap();
    std::fs::rename(&tmp, &f).unwrap();
}

/// The template directory's inode: a rebuild puts a new directory in place.
fn ino(p: &Path) -> u64 {
    std::fs::metadata(p).unwrap().ino()
}

/// A task-clone post-checkout hook planted by `setup` in the template: every
/// `run` then spends `secs` inside `<task>/<repo>.tmp` (checkout happens there).
fn slow_checkout_setup(secs: u32) -> String {
    format!(
        "printf '#!/bin/sh\\\\nsleep {secs}\\\\n' > .git/hooks/post-checkout && chmod +x .git/hooks/post-checkout"
    )
}

#[test]
fn repack_keeps_task_clones_intact_and_rebuilds_templates() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    let first = env.run(&proj, "T-1");

    // Two fetches of >100 objects each: two packs of similar size in the
    // Store, and the template refresh copies their objects (no hard links).
    commit_files(&remote, "a", 150);
    env.ok(&proj, &["sync"]);
    let tip = commit_files(&remote, "b", 150);
    env.ok(&proj, &["sync"]);
    let second = env.run(&proj, "T-2");

    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    let repo = &v["repos"][0];
    assert_eq!(repo["error"], serde_json::Value::Null, "{v}");
    let before = repo["packs_before"]["count"].as_u64().unwrap();
    let after = repo["packs_after"]["count"].as_u64().unwrap();
    assert!(before >= 2 && after >= 1 && after < before, "{v}");
    assert_eq!(repo["full_repack_suggested"], false);
    let cow = env.cow();
    let templates = if cow {
        vec![env.template(&remote)]
    } else {
        vec![]
    };
    assert_eq!(paths_in(&repo["templates_rebuilt"]), templates);

    // Old packs are gone from the Store, the clones keep their hard links.
    fsck(&first);
    fsck(&second);
    git(&first, &["fetch", "--quiet", "origin"]);
    assert_eq!(git(&first, &["rev-parse", "origin/main"]), tip);

    // The rebuilt template's packs are hard links of the Store's again.
    if cow {
        let store = pack_inodes(&env.store(&remote));
        let tpl = pack_inodes(&env.template(&remote).join(".git"));
        assert!(
            !tpl.is_empty() && tpl.is_subset(&store),
            "{tpl:?} vs {store:?}"
        );
        let unlinked = unlinked_objects(&env.template(&remote), &env.store(&remote));
        assert!(unlinked.is_empty(), "{unlinked:?}");
    }
    assert!(
        env.store(&remote)
            .join("objects/info/commit-graph")
            .is_file()
    );

    let third = env.run(&proj, "T-3");
    fsck(&third);
    assert_eq!(git(&third, &["rev-parse", "HEAD"]), tip);

    // Nothing changed since: the template is left as it is.
    let human = env.ok(&proj, &["gc"]);
    let line = match cow {
        true => "0 template(s) rebuilt, 1 up to date",
        false => "0 template(s) rebuilt\n",
    };
    assert!(human.contains("packs") && human.contains(line), "{human}");
    assert!(!human.contains("full repack"), "{human}");
}

/// `gc --json` twice-safe: the repo report of the only repo.
fn gc_repo(env: &Env, proj: &Path) -> serde_json::Value {
    let (code, v, err) = env.json(proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    v["repos"][0].clone()
}

#[test]
fn an_up_to_date_template_is_not_rebuilt() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    if !env.cow() {
        eprintln!("skipping: volume does not support copy-on-write (no template)");
        return;
    }
    let tpl = env.template(&remote);
    copy_one_object(&tpl);
    let repo = gc_repo(&env, &proj);
    assert_eq!(
        paths_in(&repo["templates_rebuilt"]),
        std::slice::from_ref(&tpl)
    );
    let built = ino(&tpl);

    for _ in 0..2 {
        let repo = gc_repo(&env, &proj);
        assert!(paths_in(&repo["templates_rebuilt"]).is_empty(), "{repo}");
        assert_eq!(
            paths_in(&repo["templates_up_to_date"]),
            std::slice::from_ref(&tpl)
        );
        assert_eq!(ino(&tpl), built, "the template was replaced");
    }
    assert!(unlinked_objects(&tpl, &env.store(&remote)).is_empty());
}

/// Each way a template stops being what a rebuild would make: gc rebuilds
/// it, and afterwards every object file is the Store's.
#[test]
fn a_template_that_is_not_up_to_date_is_rebuilt() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    if !env.cow() {
        eprintln!("skipping: volume does not support copy-on-write (no template)");
        return;
    }
    let tpl = env.template(&remote);
    let store = env.store(&remote);
    let rebuilt = |why: &str| {
        let before = ino(&tpl);
        let repo = gc_repo(&env, &proj);
        assert_eq!(
            paths_in(&repo["templates_rebuilt"]),
            std::slice::from_ref(&tpl),
            "{why}: {repo}"
        );
        assert_ne!(ino(&tpl), before, "{why}");
        let unlinked = unlinked_objects(&tpl, &store);
        assert!(unlinked.is_empty(), "{why}: {unlinked:?}");
    };

    // The Store's objects were packed anew: the template still links the
    // loose objects the Store has deleted.
    git(&store, &["repack", "-q", "-a", "-d"]);
    rebuilt("store repacked");

    // The Store moved on without the template (fetched outside sync).
    let tip = remote.commit("new.txt", "new\n");
    git(
        &store,
        &["fetch", "--quiet", "origin", "+refs/heads/*:refs/heads/*"],
    );
    rebuilt("behind the store");
    assert_eq!(git(&tpl, &["rev-parse", "HEAD"]), tip);

    // A tracked file was deleted or changed in the template (after a gc
    // that left it alone, so that nothing else calls for a rebuild).
    let repo = gc_repo(&env, &proj);
    if !paths_in(&repo["templates_rebuilt"]).is_empty() {
        gc_repo(&env, &proj); // that one packed the fetch: settled now
    }
    let repo = gc_repo(&env, &proj);
    assert_eq!(
        paths_in(&repo["templates_up_to_date"]),
        std::slice::from_ref(&tpl),
        "{repo}"
    );
    std::fs::remove_file(tpl.join("new.txt")).unwrap();
    rebuilt("file deleted");
    assert!(tpl.join("new.txt").is_file());
}

#[test]
fn incremental_packs_over_30_percent_of_base_suggest_full_repack() {
    let remote = TestRemote::new();
    commit_files(&remote, "base", 150); // the Store's first fetch is a .keep pack
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    let pack_dir = env.store(&remote).join("objects/pack");
    let keep: Vec<PathBuf> = std::fs::read_dir(&pack_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "keep"))
        .collect();
    assert_eq!(keep.len(), 1, "no base pack");
    let base = keep[0].with_extension("pack");
    let base_ino = base.metadata().unwrap().ino();

    commit_files(&remote, "more", 150);
    env.ok(&proj, &["sync"]);
    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    let repo = &v["repos"][0];
    assert!(repo["base_bytes"].as_u64().unwrap() > 0, "{v}");
    assert!(repo["incremental_ratio"].as_f64().unwrap() > 0.3, "{v}");
    assert_eq!(repo["full_repack_suggested"], true);
    // The base pack is never rewritten.
    assert!(keep[0].exists());
    assert_eq!(base.metadata().unwrap().ino(), base_ino);

    let human = env.ok(&proj, &["gc"]);
    assert!(human.contains("consider a full repack"), "{human}");
}

#[test]
fn leftovers_are_removed_and_missing_projects_unregistered() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    let clone = env.run(&proj, "T-1");
    let paths = env.paths();
    let id = support::id(&remote);
    let mkdir = |p: &Path| {
        std::fs::create_dir_all(p).unwrap();
        std::fs::write(p.join("f"), "x").unwrap();
        p.to_owned()
    };

    let task_tmp = mkdir(&proj.join(".agents/T-1/api.tmp"));
    // An agent's own directory, not the staging of a repo.
    let scratch = mkdir(&proj.join(".agents/T-1/scratch.tmp"));
    let task_trash = mkdir(&proj.join(".agents/.trash-abc/ro"));
    std::fs::set_permissions(&task_trash, std::fs::Permissions::from_mode(0o555)).unwrap();
    // A variant no project uses: gc's rebuild of the real template would
    // clear `<id>.tmp` itself (it builds there) before the cleanup looks.
    let tpl_tmp = mkdir(&paths.templates_dir().join(format!("{id}@0badcafe.tmp")));
    let tpl_trash = mkdir(&paths.templates_dir().join(".trash-xyz"));
    let store_tmp = mkdir(&paths.stores_dir().join(format!("{id}.git.tmp")));
    let old_temp = env.home.join(".bitgit-tmp-old");
    std::fs::write(&old_temp, "x").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&old_temp)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(7200))
        .unwrap();
    let new_temp = env.home.join(".bitgit-tmp-new");
    std::fs::write(&new_temp, "x").unwrap();

    let gone = remote.root().join("gone");
    std::fs::create_dir_all(&gone).unwrap();
    projects::register(&paths, &gone).unwrap();
    let gone = gone.canonicalize().unwrap();
    std::fs::remove_dir(&gone).unwrap();

    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    let removed: BTreeSet<PathBuf> = paths_in(&v["removed"]).into_iter().collect();
    let trash_root = proj.join(".agents/.trash-abc");
    for p in [
        &task_tmp,
        &trash_root,
        &tpl_tmp,
        &tpl_trash,
        &store_tmp,
        &old_temp,
    ] {
        assert!(removed.contains(p), "{} not removed: {v}", p.display());
        assert!(!p.exists(), "{} still exists", p.display());
    }
    assert!(new_temp.exists());
    assert!(scratch.join("f").exists(), "{v}");
    assert!(!v.to_string().contains("scratch.tmp"), "{v}");
    assert!(
        v["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["path"] == new_temp.to_str().unwrap()
                && s["reason"].as_str().unwrap().contains("younger")),
        "{v}"
    );
    assert_eq!(paths_in(&v["pruned_projects"]), [gone]);
    assert_eq!(projects::list(&paths).unwrap(), std::slice::from_ref(&proj));
    fsck(&clone);

    // Unreadable manifest: no repo list, so even `api.tmp` may be a clone.
    let task = Task::new(&paths, &proj, TaskId::parse("T-1").unwrap());
    let manifest = std::fs::read(task.manifest_path()).unwrap();
    std::fs::write(task.manifest_path(), "not a manifest {").unwrap();
    let kept = mkdir(&task_tmp);
    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(kept.join("f").exists(), "{v}");
    assert!(scratch.join("f").exists(), "{v}");
    std::fs::write(task.manifest_path(), manifest).unwrap();
}

#[test]
fn a_project_that_cannot_be_checked_stays_registered() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let locked = remote.root().join("locked");
    let proj = project(&locked.join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    let paths = env.paths();
    let locks = || {
        let mut v: Vec<String> = std::fs::read_dir(paths.locks_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("task-"))
            .collect();
        v.sort();
        v
    };
    let before = locks();
    assert!(!before.is_empty());

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let enforced = std::fs::read_dir(&locked).is_err();
    let json = env.json(remote.root(), &["gc", "--json"]);
    let text = env.out(remote.root(), &["gc"]);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    if !enforced {
        eprintln!("skipping: permissions are not enforced (running as root?)");
        return;
    }

    let (code, v, err) = json;
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        paths_in(&v["pruned_projects"]),
        Vec::<PathBuf>::new(),
        "{v}"
    );
    assert!(
        v["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["path"] == proj.to_str().unwrap()
                && s["reason"]
                    .as_str()
                    .unwrap()
                    .starts_with("project kept registered: cannot check it: ")),
        "{v}"
    );
    assert_eq!(text.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        stdout.contains(&format!(
            "skipped {}: project kept registered: ",
            proj.display()
        )),
        "{stdout}"
    );
    assert_eq!(projects::list(&paths).unwrap(), std::slice::from_ref(&proj));
    assert_eq!(locks(), before, "lock files of its tasks were removed");
}

/// `run` holds the task lock for its whole duration, so a held task lock is
/// exactly what gc sees while a run builds `<repo>.tmp`.
#[test]
fn task_tmp_is_kept_while_the_task_lock_is_held() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    let tmp = proj.join(".agents/T-1/api.tmp");
    std::fs::create_dir_all(&tmp).unwrap();

    let task = Task::new(&env.paths(), &proj, TaskId::parse("T-1").unwrap());
    let lock = task.lock(Duration::from_secs(5)).unwrap();
    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(tmp.exists());
    let skip = v["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["path"] == tmp.to_str().unwrap())
        .unwrap_or_else(|| panic!("{v}"));
    assert!(skip["reason"].as_str().unwrap().contains("in use"), "{v}");

    drop(lock);
    let (_, v, _) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(paths_in(&v["removed"]), std::slice::from_ref(&tmp));
    assert!(!tmp.exists());
}

#[test]
fn concurrent_run_and_gc_do_not_break_each_other() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let setup = slow_checkout_setup(5);
    let proj = project(
        &remote.root().join("proj"),
        &[("api", &remote.url())],
        Some(&setup),
    );
    let first = env.run(&proj, "T-0"); // builds the template with the hook
    if let Some(tpl) = env.template_named(&remote, "") {
        copy_one_object(&tpl); // so that gc rebuilds it under the run
    }

    let mut cmd = env.cmd(&proj, &["run", "--task", "T-1", "--json"]);
    // Without copy-on-write there is no template and `setup` is not run in
    // the `clone --local` fallback: plant the same hook through git's own
    // template directory instead.
    let hooks = TestDir::new();
    if !env.cow() {
        let hook = hooks.path().join("hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        cmd.env("GIT_TEMPLATE_DIR", hooks.path());
    }
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let tmp = proj.join(".agents/T-1/api.tmp");
    wait_for(&tmp);
    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !paths_in(&v["removed"]).contains(&tmp),
        "gc deleted the .tmp of a running run: {v}"
    );
    assert!(
        paths_in(&v["skipped"]).contains(&tmp),
        "run finished before gc looked: {v}"
    );
    // A template only on copy-on-write volumes; gc rebuilds it under the run.
    let templates: Vec<PathBuf> = env.template_named(&remote, "").into_iter().collect();
    assert_eq!(templates.len(), usize::from(env.cow()), "{v}");
    assert_eq!(paths_in(&v["repos"][0]["templates_rebuilt"]), templates);

    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "run failed:\n{}", stderr(&out));
    let second = proj.join(".agents/T-1/api");
    fsck(&first);
    fsck(&second);
    assert_eq!(git(&second, &["rev-parse", "HEAD"]), remote.sha("main"));
    assert!(!tmp.exists());
}

#[test]
fn template_being_built_is_left_alone() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(
        &remote.root().join("proj"),
        &[("api", &remote.url())],
        Some("sleep 5"),
    );
    if !env.cow() {
        eprintln!("skipping: volume does not support copy-on-write (no template)");
        return;
    }
    let child = env
        .cmd(&proj, &["run", "--task", "T-1", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let tpl_tmp = support::wait_until("template .tmp", || env.template_named(&remote, ".tmp"));
    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(paths_in(&v["skipped"]).contains(&tpl_tmp), "{v}");
    assert!(!paths_in(&v["removed"]).contains(&tpl_tmp), "{v}");

    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "run failed:\n{}", stderr(&out));
    let tpl = env.template_named(&remote, "").unwrap();
    assert!(tpl.join(".git").is_dir());
    fsck(&proj.join(".agents/T-1/api"));
}

#[test]
fn partial_packs_of_killed_fetches_are_removed() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    let pack_dir = env.store(&remote).join("objects/pack");
    let planted = ["tmp_pack_abc", "tmp_idx_abc", "tmp_rev_abc"];
    for (i, name) in planted.iter().enumerate() {
        std::fs::write(pack_dir.join(name), vec![0u8; 100 * (i + 1)]).unwrap();
    }

    let repo = gc_repo(&env, &proj);
    assert_eq!(repo["tmp_pack_bytes"], 600, "{repo}");
    for name in planted {
        assert!(!pack_dir.join(name).exists(), "{name} left behind");
    }
    fsck(&env.store(&remote));

    std::fs::write(pack_dir.join("tmp_pack_def"), [0u8; 10]).unwrap();
    let human = env.ok(&proj, &["gc"]);
    assert!(
        human.contains("removed 10 bytes of partial packs"),
        "{human}"
    );
    assert_eq!(gc_repo(&env, &proj)["tmp_pack_bytes"], 0);
}

#[test]
fn one_failing_repo_does_not_stop_the_others() {
    let good = TestRemote::new();
    let bad = TestRemote::new();
    let env = Env::new(good.root());
    let proj = project(
        &good.root().join("proj"),
        &[("api", &good.url()), ("web", &bad.url())],
        None,
    );
    env.run(&proj, "T-1");
    std::fs::write(env.store(&bad).join("HEAD"), "garbage\n").unwrap();

    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_ne!(code, 0);
    let bad_id = support::id(&bad).to_string();
    assert!(err.lines().next().unwrap().contains("gc failed"), "{err}");
    assert!(err.contains(&bad_id), "{err}");
    // Each failure keeps its own hint, not only its reason.
    assert!(err.contains("not a git repository"), "{err}");
    assert!(err.contains(&format!("{bad_id}: ")), "{err}");
    assert!(err.contains("\n  hint: "), "{err}");
    let repos = v["repos"].as_array().unwrap();
    let find = |id: &str| repos.iter().find(|r| r["id"] == id).unwrap();
    assert!(find(&bad_id)["error"].is_string(), "{v}");
    let ok = find(support::id(&good).as_str());
    assert!(ok["error"].is_null(), "{v}");
    assert!(ok["packs_after"]["count"].as_u64().unwrap() >= 1, "{v}");
    let templates = if env.cow() {
        vec![env.template(&good)]
    } else {
        vec![]
    };
    // Rebuilt: gc packed the Store's loose objects the template linked.
    assert_eq!(paths_in(&ok["templates_rebuilt"]), templates);
    assert!(v["failures"].as_array().unwrap().len() == 1, "{v}");
}

#[test]
fn empty_home_has_nothing_to_do() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let out = env.ok(remote.root(), &["gc"]);
    assert_eq!(out.trim(), "nothing to do");
    assert!(!env.home.exists(), "gc created BITGIT_HOME");
}

/// `.trash-*` entries of `dir`.
fn trash_in(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".trash-"))
        .map(|e| e.path())
        .collect()
}

/// `done` renames the task away and leaves the deletion to a detached
/// process: the path is gone when it returns, the same task name runs again
/// at once, a concurrent gc does not trip over the deletion, and the trash
/// and its lock disappear on their own.
#[test]
fn done_deletes_in_the_background() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    let clone = env.run(&proj, "T-1");
    // Inside .git, so the safety checks don't see it: enough files that
    // deleting them outlasts `done`'s exit.
    let bulk = clone.join(".git/bulk");
    for d in 0..50 {
        let dir = bulk.join(d.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..200 {
            std::fs::write(dir.join(f.to_string()), "x").unwrap();
        }
    }
    let agents = proj.join(".agents");

    let out = env.ok(&proj, &["done", "T-1"]);
    assert!(out.contains("deleted"), "{out}");
    assert!(!agents.join("T-1").exists());
    let trash = trash_in(&agents);
    assert_eq!(trash.len(), 1, "deletion should still be running");
    let lock = bitgit::taskclone::trash_lock(&env.paths().locks_dir(), &trash[0]).unwrap();
    assert!(lock.exists());

    env.run(&proj, "T-1"); // same name, immediately
    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    let skipped = v["skipped"].as_array().unwrap();
    assert!(
        !trash[0].exists()
            || skipped
                .iter()
                .any(|s| s["path"] == trash[0].to_str().unwrap()
                    && s["reason"].as_str().unwrap().contains("background")),
        "{v}"
    );

    wait_until("background deletion", || {
        (trash_in(&agents).is_empty() && !lock.exists()).then_some(())
    });
    assert!(agents.join("T-1/api/.git").is_dir());
}

/// A `.trash-*` whose lock is held (the deleter at work) is skipped by gc;
/// once the lock is free (deleter killed), gc removes it and its lock file.
#[test]
fn trash_is_kept_while_its_deleter_holds_the_lock() {
    use bitgit::lock::{Lock, Mode};
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    let trash = proj.join(".agents/.trash-0123456789ab");
    std::fs::create_dir_all(trash.join("d")).unwrap();
    let lock_path = bitgit::taskclone::trash_lock(&env.paths().locks_dir(), &trash).unwrap();
    let held = Lock::acquire(&lock_path, Mode::Exclusive, Duration::from_secs(5)).unwrap();

    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(trash.exists(), "{v}");
    assert!(
        v["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["path"] == trash.to_str().unwrap()),
        "{v}"
    );

    drop(held); // as if the deleter was killed
    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(paths_in(&v["removed"]).contains(&trash), "{v}");
    assert!(!trash.exists() && !lock_path.exists());
}

/// `bitgit rm-trash` deletes only a `.trash-*` whose lock its caller holds.
#[test]
fn rm_trash_refuses_what_it_was_not_handed() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let dir = remote.root().join("x");
    let trash = dir.join(".trash-0123456789ab");
    let plain = dir.join("work");
    for d in [&trash, &plain] {
        std::fs::create_dir_all(d).unwrap();
    }
    let locks = env.paths().locks_dir();
    let lock = bitgit::taskclone::trash_lock(&locks, &trash).unwrap();
    let rm = |t: &Path, l: &Path| {
        env.out(
            &dir,
            &["rm-trash", t.to_str().unwrap(), l.to_str().unwrap()],
        )
    };
    assert!(!rm(&trash, &lock).status.success()); // lock not inherited
    assert!(!rm(&plain, &locks.join("trash-work.lock")).status.success());
    assert!(!rm(&trash, &locks.join("trash-other.lock")).status.success());
    assert!(trash.exists() && plain.exists());
}

#[test]
fn lock_files_of_finished_tasks_are_removed_unless_held() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    env.run(&proj, "T-2");
    let ok = env.cmd(&proj, &["done", "--task", "T-2"]).output().unwrap();
    assert!(ok.status.success(), "{}", stderr(&ok));
    let paths = env.paths();
    let task = |id: &str| Task::new(&paths, &proj, TaskId::parse(id).unwrap());
    let held = task("T-3").lock(Duration::from_secs(5)).unwrap(); // a run starting
    let locks = || -> BTreeSet<String> {
        std::fs::read_dir(paths.locks_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("task-"))
            .collect()
    };
    let name = |id: &str| format!("task-{}.lock", task(id).key());
    assert!(locks().contains(&name("T-2")), "{:?}", locks());

    let out = env.cmd(&proj, &["gc"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("removed 2 lock file(s) of finished tasks"),
        "{text}"
    );
    let left = locks();
    assert!(!left.iter().any(|n| n.contains("-T-2.")), "{left:?}");
    assert!(
        left.contains(&name("T-1")) && left.contains(&name("T-3")),
        "{left:?}"
    );
    drop(held);
    // The task still works after its lock files were deleted.
    env.run(&proj, "T-2");
}

/// A directory in `.agents/` without a manifest is not a task (other agents
/// keep `.agents/skills/` there): gc and doctor leave everything in it
/// alone, even names bitgit uses for its own leftovers and a git clone.
#[test]
fn gc_and_doctor_leave_a_directory_that_is_not_a_task_alone() {
    let remote = TestRemote::new();
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1"); // registers the project
    let skills = proj.join(".agents/skills");
    std::fs::create_dir_all(skills.join("bitgit")).unwrap();
    std::fs::write(skills.join("bitgit/SKILL.md"), "skill").unwrap();
    git(
        remote.root(),
        &[
            "clone",
            "--quiet",
            &remote.url(),
            skills.join("repo").to_str().unwrap(),
        ],
    );
    for d in ["cache.tmp", ".trash-mine"] {
        std::fs::create_dir(skills.join(d)).unwrap();
        std::fs::write(skills.join(d).join("f"), "x").unwrap();
    }
    std::fs::write(skills.join(".bitgit-tmp-x"), "x").unwrap();
    let names = || {
        let mut v: Vec<String> = std::fs::read_dir(&skills)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    let before = names();

    let (code, v, err) = env.json(&proj, &["doctor", "--json"]);
    assert!(code == 0 || code == 1, "{err}");
    assert!(!v.to_string().contains(".agents/skills"), "{v}");
    let (code, v, err) = env.json(&proj, &["gc", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(!v.to_string().contains(".agents/skills"), "{v}");
    assert_eq!(names(), before);
    assert_eq!(
        std::fs::read_to_string(skills.join("cache.tmp/f")).unwrap(),
        "x"
    );
    fsck(&skills.join("repo"));
}
