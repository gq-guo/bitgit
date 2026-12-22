//! `bitgit doctor` through the real binary.

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use bitgit::fsprobe;
use bitgit::gitx::testutil::{TestDir, TestRemote, git};
use serde_json::Value;
use support::{BIN, Env, project, stderr};

/// An `Env` whose `gh` is a fake that is logged in, first on PATH: doctor
/// runs `gh auth status`, and the machine's own gh must never be asked.
fn env(root: &Path) -> Env {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join("doctor-fake-gh");
        std::fs::create_dir_all(&bin).unwrap();
        let gh = bin.join("gh");
        std::fs::write(&gh, "#!/bin/sh\necho 'Logged in to github.com (fake)'\n").unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        // SAFETY: std takes its environment lock here and when other test
        // threads spawn processes; nothing reads the environment outside std.
        unsafe {
            std::env::set_var("PATH", path);
        }
    });
    Env::new(root)
}

/// Findings of one check.
fn findings<'a>(v: &'a Value, check: &str) -> Vec<&'a Value> {
    v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["check"] == check)
        .collect()
}

fn statuses(v: &Value, check: &str) -> Vec<String> {
    findings(v, check)
        .iter()
        .map(|c| c["status"].as_str().unwrap().to_owned())
        .collect()
}

fn at(f: &Value) -> PathBuf {
    PathBuf::from(f["path"].as_str().unwrap())
}

/// Absolute path of `name` on the current PATH.
fn which(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("{name} not on PATH"))
}

/// A directory of `#!/bin/sh` scripts, for a controlled PATH.
fn script_dir(scripts: &[(&str, String)]) -> TestDir {
    let dir = TestDir::new();
    for (name, body) in scripts {
        let p = dir.path().join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

fn exec(path: &Path) -> String {
    format!("exec '{}' \"$@\"", path.display())
}

/// doctor with PATH set to exactly `dir`.
fn doctor_with_path(env: &Env, dir: &Path) -> (i32, Value) {
    let out = env
        .cmd(dir, &["doctor", "--json"])
        .env("PATH", dir)
        .output()
        .unwrap();
    let v = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("bad JSON ({e}):\n{}", stderr(&out)));
    (out.status.code().unwrap(), v)
}

#[test]
fn healthy_setup_reports_ok_and_exits_zero() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");

    let (code, v, err) = env.json(&proj, &["doctor", "--json"]);
    assert_eq!(code, 0, "{err}\n{v}");
    let me = findings(&v, "bitgit");
    assert_eq!(me.len(), 1, "{v}");
    let msg = me[0]["message"].as_str().unwrap();
    assert!(
        msg.starts_with(&format!("bitgit {} (", env!("CARGO_PKG_VERSION"))),
        "{v}"
    );
    assert_eq!(at(me[0]), PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    for check in [
        "git",
        "filesystem",
        "volume",
        "uploadpack",
        "template-config",
        "residue",
        "gh",
    ] {
        assert!(!findings(&v, check).is_empty(), "no {check} finding: {v}");
    }
    assert!(
        v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["status"] != "fail"),
        "{v}"
    );
    for check in ["git", "volume", "uploadpack", "template-config", "residue"] {
        assert_eq!(statuses(&v, check), ["ok"], "{v}");
    }
    let up = findings(&v, "uploadpack")[0]["message"].as_str().unwrap();
    let fs = findings(&v, "filesystem");
    let cow = fs
        .iter()
        .find(|f| f["message"].as_str().unwrap().contains("copy-on-write"))
        .unwrap_or_else(|| panic!("no copy-on-write finding: {v}"));
    if env.cow() {
        assert!(up.starts_with("2 "), "{up}"); // the template and the task clone
        assert_eq!(cow["status"], "ok", "{v}");
    } else {
        // No template: only the task clone; doctor warns about the fallback.
        assert!(up.starts_with("1 "), "{up}");
        assert_eq!(cow["status"], "warn", "{v}");
        let tc = findings(&v, "template-config")[0]["message"]
            .as_str()
            .unwrap();
        assert!(tc.starts_with("0 template"), "{tc}");
    }
    assert!(fs.iter().any(|f| f["message"] == "hard links work"), "{v}");

    let gh = findings(&v, "gh");
    assert!(
        at(gh[0]).starts_with(env!("CARGO_TARGET_TMPDIR")),
        "the fake gh: {v}"
    );
    let human = env.ok(&proj, &["doctor"]);
    assert!(human.contains("ok    git: git version"), "{human}");
}

#[test]
fn probe_cache_is_always_remeasured() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    let templates = env.paths().templates_dir();
    let actual = fsprobe::probe_cow(&templates).unwrap();
    let state = fsprobe::state_file(&env.paths());
    let key = fsprobe::device_of(&templates).unwrap().to_string();
    let mut json: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    json["devices"][&key]["cow"] = Value::Bool(!actual); // a reused device id
    std::fs::write(&state, json.to_string()).unwrap();

    let (_, v, _) = env.json(&proj, &["doctor", "--json"]);
    let msg = findings(&v, "filesystem")[0]["message"].as_str().unwrap();
    assert!(msg.contains("cache corrected"), "{v}");
    assert_eq!(fsprobe::read_state(&state).devices[&key].cow, actual);
}

#[test]
fn project_on_another_volume_fails_and_missing_project_warns() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    std::fs::create_dir_all(&env.home).unwrap();
    let missing = remote.root().join("gone");
    std::fs::write(
        env.paths().projects_file(),
        serde_json::json!({"version": 1, "projects": ["/dev", missing]}).to_string(),
    )
    .unwrap();

    let out = env.out(remote.root(), &["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.lines().next().unwrap().contains("1 failing check"),
        "{err}"
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let vol = findings(&v, "volume");
    let fail = vol
        .iter()
        .find(|f| f["status"] == "fail")
        .unwrap_or_else(|| panic!("{v}"));
    assert_eq!(at(fail), Path::new("/dev"));
    assert!(
        fail["message"]
            .as_str()
            .unwrap()
            .contains("different volumes"),
        "{v}"
    );
    let warn = vol.iter().find(|f| f["status"] == "warn").unwrap();
    assert_eq!(at(warn), missing);
}

#[test]
fn moved_binary_is_detected_and_fixed() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    let dir = remote.root().join("old bin");
    std::fs::create_dir_all(&dir).unwrap();
    let old = dir.join("bitgit");
    std::fs::copy(BIN, &old).unwrap();
    // Another test thread may fork while the copy is still open for writing
    // (until its exec closes it): Linux then refuses to run it, briefly.
    let out = (0..50)
        .find_map(|_| {
            match env
                .cmd_with(&old, &proj, &["run", "--task", "T-1", "--json"])
                .output()
            {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    None
                }
                res => Some(res.unwrap()),
            }
        })
        .expect("the copied binary stayed busy");
    assert!(out.status.success(), "{}", stderr(&out));
    let clone = proj.join(".agents/T-1/api");
    // The template too, where there is one (copy-on-write volumes only).
    let mut recorded = vec![clone.clone()];
    if env.cow() {
        recorded.insert(0, env.template(&remote));
    }
    std::fs::remove_file(&old).unwrap();

    let out = env.out(&proj, &["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("hint: bitgit doctor --fix"),
        "{}",
        stderr(&out)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let bad: Vec<PathBuf> = findings(&v, "uploadpack")
        .iter()
        .filter(|f| f["status"] == "fail" && f["fixable"] == true)
        .map(|f| at(f))
        .collect();
    assert_eq!(bad, recorded, "{v}");

    let (code, v, err) = env.json(&proj, &["doctor", "--fix", "--json"]);
    assert_eq!(code, 0, "{err}\n{v}");
    assert!(
        findings(&v, "uploadpack")
            .iter()
            .all(|f| f["fixed"] == true),
        "{v}"
    );
    let bin = Path::new(BIN).canonicalize().unwrap();
    for d in &recorded {
        let up = git(d, &["config", "remote.origin.uploadpack"]);
        assert!(up.contains(bin.to_str().unwrap()), "{up}");
    }
    let (code, v, _) = env.json(&proj, &["doctor", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(statuses(&v, "uploadpack"), ["ok"]);

    // The repaired clone fetches through bitgit again.
    let new = remote.commit("new.txt", "new\n");
    std::fs::File::options() // past the Store's 30s TTL
        .write(true)
        .open(env.store(&remote).join("bitgit-fetched"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    git(&clone, &["pull", "--quiet", "origin", "main"]);
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), new);
}

#[test]
fn doctor_fixes_the_clones_of_a_copied_project_not_the_original() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let a = project(&remote.root().join("a"), &[("api", &remote.url())], None);
    let a_clone = env.run(&a, "T-1");
    let c = remote.root().join("c");
    let st = std::process::Command::new("cp")
        .arg("-R")
        .arg(&a)
        .arg(&c)
        .status()
        .unwrap();
    assert!(st.success());
    // Both registered, the copy's clone without its uploadpack.
    let c_clone = env.run(&c, "T-1");
    assert_eq!(c_clone, c.join(".agents/T-1/api"));
    git(&c_clone, &["config", "--unset", "remote.origin.uploadpack"]);
    let a_up = git(&a_clone, &["config", "remote.origin.uploadpack"]);

    let (_, v, _) = env.json(&c, &["doctor", "--json"]);
    let warned: Vec<PathBuf> = findings(&v, "uploadpack")
        .iter()
        .filter(|f| f["status"] == "warn")
        .map(|f| at(f))
        .collect();
    assert_eq!(warned, std::slice::from_ref(&c_clone), "{v}");

    env.ok(&c, &["doctor", "--fix"]);
    assert!(!git(&c_clone, &["config", "remote.origin.uploadpack"]).is_empty());
    assert_eq!(git(&a_clone, &["config", "remote.origin.uploadpack"]), a_up);
}

#[test]
fn old_template_config_is_reported_and_fixed() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    if !env.cow() {
        eprintln!("skipping: volume does not support copy-on-write (no template)");
        return;
    }
    let tpl = env.template(&remote);
    git(&tpl, &["config", "--unset", "core.checkStat"]);
    git(&tpl, &["config", "--unset", "core.trustctime"]);

    let (code, v, _) = env.json(&proj, &["doctor", "--json"]);
    assert_eq!(code, 0, "a warning only: {v}");
    let f = findings(&v, "template-config");
    assert_eq!(f.len(), 1, "{v}");
    assert_eq!(
        (f[0]["status"].as_str(), at(f[0])),
        (Some("warn"), tpl.clone())
    );

    env.ok(&proj, &["doctor", "--fix"]);
    assert_eq!(git(&tpl, &["config", "core.checkStat"]), "minimal");
    assert_eq!(git(&tpl, &["config", "core.trustctime"]), "false");
    let (_, v, _) = env.json(&proj, &["doctor", "--json"]);
    assert_eq!(statuses(&v, "template-config"), ["ok"]);
}

#[test]
fn leftovers_are_reported_not_removed() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    let clone = env.run(&proj, "T-2");
    let tmp = proj.join(".agents/T-1/api.tmp");
    let trash = proj.join(".agents/.trash-abc");
    let tpl_trash = env.paths().templates_dir().join(".trash-1");
    for d in [&tmp, &trash, &tpl_trash] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::remove_dir_all(&clone).unwrap(); // ready in the manifest, gone on disk

    let (code, v, err) = env.json(&proj, &["doctor", "--fix", "--json"]);
    assert_eq!(code, 0, "{err}");
    let res = findings(&v, "residue");
    let reported: Vec<PathBuf> = res.iter().map(|f| at(f)).collect();
    for p in [&tmp, &trash, &tpl_trash, &clone] {
        assert!(reported.contains(p), "{} not reported: {v}", p.display());
    }
    assert!(res.iter().all(|f| f["status"] == "warn"));
    let missing = res.iter().find(|f| at(f) == clone).unwrap();
    assert!(
        missing["hint"].as_str().unwrap().contains("bitgit run T-2"),
        "{v}"
    );
    let stale = res.iter().find(|f| at(f) == tmp).unwrap();
    assert_eq!(stale["hint"], "bitgit gc");
    for p in [&tmp, &trash, &tpl_trash] {
        assert!(p.exists(), "doctor deleted {}", p.display());
    }
}

/// A `.trash-*` that `done`'s background deleter is still removing (its
/// lock is held) is not a leftover; the same one with a free lock is.
#[test]
fn trash_being_deleted_is_not_reported() {
    use bitgit::lock::{Lock, Mode};
    let remote = TestRemote::new();
    let env = env(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    let trash = proj.join(".agents/.trash-0123456789ab");
    std::fs::create_dir_all(&trash).unwrap();
    let lock = bitgit::taskclone::trash_lock(&env.paths().locks_dir(), &trash).unwrap();
    let held = Lock::acquire(&lock, Mode::Exclusive, std::time::Duration::from_secs(5)).unwrap();
    let reported = || {
        let (_, v, _) = env.json(&proj, &["doctor", "--json"]);
        findings(&v, "residue")
            .iter()
            .any(|f| f["path"] == trash.to_str().unwrap())
    };
    assert!(!reported());
    drop(held);
    assert!(reported());
}

#[test]
fn missing_gh_is_a_warning() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let tools = [("git", exec(&which("git"))), ("cp", exec(&which("cp")))];
    let dir = script_dir(&tools);
    let (code, v) = doctor_with_path(&env, dir.path());
    assert_eq!(code, 0, "{v}");
    assert_eq!(statuses(&v, "gh"), ["warn"]);

    let mut with_gh = tools.to_vec();
    with_gh.push(("gh", "exit 0".into()));
    let dir = script_dir(&with_gh);
    let (_, v) = doctor_with_path(&env, dir.path());
    assert_eq!(statuses(&v, "gh"), ["ok"]);
    assert_eq!(findings(&v, "gh")[0]["message"], "gh found, logged in");
}

#[test]
fn gh_not_logged_in_or_not_answering_is_a_warning() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let tools = [("git", exec(&which("git"))), ("cp", exec(&which("cp")))];
    let mut out = tools.to_vec();
    out.push((
        "gh",
        "[ \"$1 $2\" = 'auth status' ] || exit 9\necho 'You are not logged into any GitHub hosts.' >&2\nexit 1".into(),
    ));
    let dir = script_dir(&out);
    let (code, v) = doctor_with_path(&env, dir.path());
    assert_eq!(code, 0, "{v}");
    let gh = findings(&v, "gh");
    assert_eq!(gh[0]["status"], "warn", "{v}");
    let msg = gh[0]["message"].as_str().unwrap();
    assert!(
        msg.contains("not logged in") && msg.contains("You are not logged into any GitHub hosts"),
        "{msg}"
    );
    assert_eq!(gh[0]["hint"], "gh auth login");

    let mut hung = tools.to_vec();
    hung.push(("gh", format!("exec '{}' 30", which("sleep").display())));
    let dir = script_dir(&hung);
    let started = std::time::Instant::now();
    let (_, v) = doctor_with_path(&env, dir.path());
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let gh = findings(&v, "gh");
    assert_eq!(gh[0]["status"], "warn", "{v}");
    assert!(
        gh[0]["message"].as_str().unwrap().contains("no answer"),
        "{v}"
    );
}

#[test]
fn fresh_install_probes_the_directory_bitgit_home_will_be_made_in() {
    let remote = TestRemote::new();
    let env = env(&remote.root().join("not yet"));
    let parent = remote.root().canonicalize().unwrap();
    let (_, v, err) = env.json(remote.root(), &["doctor", "--json"]);
    let fs = findings(&v, "filesystem");
    assert_eq!(fs.len(), 2, "{err}\n{v}");
    for f in &fs {
        assert!(
            f["message"]
                .as_str()
                .unwrap()
                .contains("BITGIT_HOME does not exist yet"),
            "{v}"
        );
        assert_eq!(at(f).canonicalize().unwrap(), parent, "{v}");
    }
    assert!(fs.iter().any(|f| {
        f["message"]
            .as_str()
            .unwrap()
            .starts_with("hard links work")
    }));
    assert!(
        !remote.root().join("not yet").exists(),
        "doctor made BITGIT_HOME"
    );
    let left: Vec<_> = std::fs::read_dir(remote.root())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| n.to_string_lossy().starts_with(".bitgit"))
        .collect();
    assert!(left.is_empty(), "probe files left: {left:?}");

    // An ancestor it cannot write in: not probed, as before.
    let ro = remote.root().join("ro");
    std::fs::create_dir_all(&ro).unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
    let ro_env = Env::new(&ro.join("x"));
    let (_, v, _) = ro_env.json(remote.root(), &["doctor", "--json"]);
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fs = findings(&v, "filesystem");
    assert_eq!(fs.len(), 1, "{v}");
    assert!(
        fs[0]["message"].as_str().unwrap().contains("not probed"),
        "{v}"
    );
}

#[test]
fn old_or_missing_git_fails() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let cp = ("cp", exec(&which("cp")));
    let old = script_dir(&[("git", "echo 'git version 2.20.1'".into()), cp.clone()]);
    let (code, v) = doctor_with_path(&env, old.path());
    assert_eq!(code, 1, "{v}");
    let f = findings(&v, "git");
    assert_eq!(f[0]["status"], "fail");
    assert!(f[0]["message"].as_str().unwrap().contains("too old"), "{v}");

    let none = script_dir(&[cp]);
    let (code, v) = doctor_with_path(&env, none.path());
    assert_eq!(code, 1, "{v}");
    let f = findings(&v, "git");
    assert_eq!(f[0]["status"], "fail");
    assert!(
        f[0]["message"].as_str().unwrap().contains("not usable"),
        "{v}"
    );
}

/// A staging `.tmp` whose builder's lock is held is being built; with the
/// lock free it was left by a killed command, and doctor says gc clears it.
#[test]
fn tmp_being_built_is_not_reported_and_an_interrupted_one_says_so() {
    use bitgit::lock::{Lock, Mode};
    use bitgit::manifest::{Task, TaskId};
    let remote = TestRemote::new();
    let env = env(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    env.run(&proj, "T-1");
    let tmp = proj.join(".agents/T-1/api.tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let task = Task::new(&env.paths(), &proj, TaskId::parse("T-1").unwrap());
    let report = || {
        let (_, v, _) = env.json(&proj, &["doctor", "--json"]);
        findings(&v, "residue")
            .into_iter()
            .find(|f| f["path"] == tmp.to_str().unwrap())
            .cloned()
    };
    let held = Lock::acquire(
        task.lock_path(),
        Mode::Exclusive,
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    assert!(report().is_none());
    drop(held);
    let f = report().expect("an interrupted .tmp is reported");
    assert!(
        f["message"].as_str().unwrap().contains("interrupted") && f["hint"] == "bitgit gc",
        "{f}"
    );
}

#[test]
fn many_task_clones_are_checked_and_reported_in_order() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    let clones: Vec<PathBuf> = (0..12)
        .map(|i| env.run(&proj, &format!("T-{i:02}")))
        .collect();
    // Every other clone without its uploadpack: reported in task order, all fixed.
    let broken: Vec<PathBuf> = clones.iter().step_by(2).cloned().collect();
    for c in &broken {
        git(c, &["config", "--unset", "remote.origin.uploadpack"]);
    }
    let (_, v, _) = env.json(&proj, &["doctor", "--json"]);
    let warned: Vec<PathBuf> = findings(&v, "uploadpack").iter().map(|f| at(f)).collect();
    assert_eq!(warned, broken, "{v}");
    env.ok(&proj, &["doctor", "--fix"]);
    for c in &clones {
        assert!(!git(c, &["config", "remote.origin.uploadpack"]).is_empty());
    }
    let (_, v, _) = env.json(&proj, &["doctor", "--json"]);
    assert_eq!(statuses(&v, "uploadpack"), ["ok"]);
}

#[test]
fn skill_copies_are_reported_and_stale_ones_fixed() {
    let remote = TestRemote::new();
    let env = env(remote.root());
    let home = remote.root().join("user");
    let claude = home.join(".claude/skills");
    let agents = home.join(".agents/skills");
    std::fs::create_dir_all(claude.join("bitgit")).unwrap();
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        claude.join("bitgit/SKILL.md"),
        "---\nname: bitgit\n---\nold\n",
    )
    .unwrap();
    let doctor = |args: &[&str]| -> Value {
        let out = env
            .cmd(remote.root(), args)
            .env("HOME", &home)
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let v = doctor(&["doctor", "--json"]);
    let f = findings(&v, "skill");
    assert_eq!(f.len(), 2, "{v}");
    assert_eq!(
        (at(f[0]), f[0]["status"].as_str()),
        (claude.join("bitgit"), Some("warn"))
    );
    assert!(f[0]["message"].as_str().unwrap().contains("differs"), "{v}");
    assert_eq!(f[0]["fixable"], true);
    assert!(
        f[1]["message"].as_str().unwrap().contains("not installed"),
        "{v}"
    );

    let v = doctor(&["doctor", "--fix", "--json"]);
    assert_eq!(findings(&v, "skill")[0]["fixed"], true, "{v}");
    let skill = std::fs::read_to_string(claude.join("bitgit/SKILL.md")).unwrap();
    assert_eq!(skill, include_str!("../skills/bitgit/SKILL.md"));
    assert!(
        !agents.join("bitgit").exists(),
        "--fix installs nowhere new"
    );
    let v = doctor(&["doctor", "--json"]);
    assert_eq!(statuses(&v, "skill"), ["ok", "warn"], "{v}");
}
