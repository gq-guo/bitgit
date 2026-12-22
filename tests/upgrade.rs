//! Update check, `bitgit upgrade` and the binary path written into git
//! config, through the real binary. The release
//! repository is a local bare repo; `brew` is a fake script on PATH.

mod support;

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use bitgit::gitx::testutil::{TestDir, TestRemote, git};
use bitgit::update::{self, Install, State, Version};
use serde_json::Value;
use support::{BIN, Env, project, stderr, wait_until};

/// The version of this build, and `n` patch releases above it: the tests
/// mean the same whatever version `Cargo.toml` says.
fn cur() -> String {
    Version::current().to_string()
}

fn up(n: u64) -> String {
    let Version(major, minor, patch) = Version::current();
    Version(major, minor, patch + n).to_string()
}

fn tag(version: &str) -> String {
    format!("v{version}")
}

fn notice() -> String {
    format!(
        "bitgit: {} is available (you have {}); run: bitgit upgrade",
        up(1),
        cur()
    )
}

struct Fx {
    remote: TestRemote,
    rel: TestRemote,
    env: Env,
    proj: PathBuf,
}

/// A project with one repo, and a release repository with `tags`.
fn fx(tags: &[String]) -> Fx {
    let remote = TestRemote::new();
    let rel = TestRemote::new();
    for t in tags {
        rel.tag(t);
    }
    let env = Env::new(remote.root());
    let proj = project(&remote.root().join("proj"), &[("api", &remote.url())], None);
    Fx {
        remote,
        rel,
        env,
        proj,
    }
}

impl Fx {
    /// bitgit with the update check on, asking the local release repo.
    fn cmd_with(&self, bin: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Command {
        let mut c = self.env.cmd_with(bin, &self.proj, args);
        c.env_remove(update::ENV_OFF)
            .env(update::ENV_URL, self.rel.url());
        c
    }

    fn out(&self, args: &[&str]) -> Output {
        self.cmd_with(BIN, args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.out(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        out
    }

    fn state(&self) -> State {
        State::load(&self.env.paths())
    }

    fn state_file(&self) -> PathBuf {
        self.env.home.join("update.json")
    }

    /// Waits for the background check to record a result.
    fn wait_checked(&self) -> State {
        wait_until("update check result", || {
            let s = self.state();
            s.latest_at.is_some().then_some(s)
        })
    }
}

fn doctor_update(out: &Output) -> Value {
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "update")
        .cloned()
        .unwrap_or_else(|| panic!("no update check: {v}"))
}

fn uploadpack(clone: &Path) -> String {
    git(clone, &["config", "--get", "remote.origin.uploadpack"])
}

fn quoted(p: &Path) -> String {
    format!("'{}' upload-pack", p.display())
}

#[test]
fn notice_is_one_stderr_line_and_json_stdout_is_unchanged() {
    let f = fx(&[tag(&cur()), tag(&up(1)), format!("{}-rc1", tag(&up(2)))]);
    let first = f.ok(&["run", "t1", "--json"]);
    assert!(!stderr(&first).contains("available"), "{}", stderr(&first));
    let st = f.wait_checked();
    assert_eq!(
        st.latest.as_deref(),
        Some(up(1).as_str()),
        "rc tags are not releases"
    );

    // The same resumed run, check off and on: identical stdout.
    let quiet = f
        .cmd_with(BIN, &["run", "t1", "--json"])
        .env(update::ENV_OFF, "1")
        .output()
        .unwrap();
    assert_eq!(stderr(&quiet).matches("available").count(), 0);
    let loud = f.ok(&["run", "t1", "--json"]);
    assert_eq!(loud.stdout, quiet.stdout);
    let lines: Vec<&str> = std::str::from_utf8(&loud.stderr).unwrap().lines().collect();
    assert!(lines.contains(&notice().as_str()), "{lines:?}");
    assert!(!String::from_utf8_lossy(&loud.stdout).contains("available"));

    // Once per version per day: not again, also not from done.
    let again = f.ok(&["run", "t1"]);
    assert!(!stderr(&again).contains("available"), "{}", stderr(&again));
    let done = f.ok(&["done", "t1"]);
    assert!(!stderr(&done).contains("available"), "{}", stderr(&done));

    // A day later it shows again, at the end of done too.
    let mut st = f.state();
    st.notified_at = st.notified_at.map(|t| t - 25 * 3600);
    st.save(&f.env.paths());
    f.ok(&["run", "t2"]);
    let mut st = f.state();
    st.notified_at = st.notified_at.map(|t| t - 25 * 3600);
    st.save(&f.env.paths());
    let done = f.ok(&["done", "t2"]);
    let err = stderr(&done);
    assert_eq!(err.lines().last(), Some(notice().as_str()), "{err}");
}

/// A `git` on PATH that logs each `ls-remote` (what the update check runs)
/// before running the real git.
struct Tracer {
    dir: TestDir,
}

impl Tracer {
    fn new() -> Tracer {
        let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|d| d.join("git"))
            .find(|p| p.is_file())
            .expect("git on PATH");
        let dir = TestDir::new();
        let log = dir.path().join("ls-remote.log");
        let script = format!(
            "#!/bin/sh\ncase \" $* \" in *' ls-remote '*) echo \"$@\" >> '{}';; esac\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        );
        let git = dir.path().join("git");
        std::fs::write(&git, script).unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        Tracer { dir }
    }

    fn path(&self) -> String {
        path_with(self.dir.path())
    }

    /// Update checks that asked `url` so far.
    fn queries(&self, url: &str) -> usize {
        std::fs::read_to_string(self.dir.path().join("ls-remote.log"))
            .map_or(0, |s| s.lines().filter(|l| l.ends_with(url)).count())
    }
}

/// Runs `cmd` and returns once it and everything it started, the detached
/// update check included, have exited: each inherits the write end of a
/// pipe, so EOF on the read end means none is left.
fn settled(cmd: &mut Command) -> Output {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let (mut r, w) = std::io::pipe().unwrap();
    let fd = w.as_raw_fd();
    // SAFETY: fcntl is async-signal-safe; clears close-on-exec on our fd only.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = cmd.output().unwrap();
    drop(w);
    r.read_to_end(&mut Vec::new()).unwrap();
    out
}

#[test]
fn checks_at_most_once_a_day() {
    let f = fx(&[tag(&up(1))]);
    let t = Tracer::new();
    let run = |args: &[&str]| {
        let out = settled(f.cmd_with(BIN, args).env("PATH", t.path()));
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    };
    run(&["status"]);
    assert_eq!(t.queries(&f.rel.url()), 1);
    let st = f.state();
    assert_eq!(st.latest.as_deref(), Some(up(1).as_str()), "{st:?}");
    run(&["run", "t1"]);
    run(&["status"]);
    assert_eq!(t.queries(&f.rel.url()), 1, "no second check");
    assert_eq!(f.state().checked_at, st.checked_at);

    // A day later the next command checks again.
    let mut old = f.state();
    old.checked_at = old.checked_at.map(|t| t - 25 * 3600);
    old.latest_at = old.checked_at;
    old.save(&f.env.paths());
    f.rel.commit("x", "x");
    f.rel.tag(&tag(&up(2)));
    run(&["status"]);
    assert_eq!(t.queries(&f.rel.url()), 2);
    assert_eq!(f.state().latest, Some(up(2)));
}

#[test]
fn off_switches_never_check_or_notify() {
    let f = fx(&[tag(&up(1))]);
    let t = Tracer::new();
    // Environment variable.
    let out = settled(
        f.cmd_with(BIN, &["run", "t1"])
            .env(update::ENV_OFF, "1")
            .env("PATH", t.path()),
    );
    assert!(out.status.success());
    assert_eq!(t.queries(&f.rel.url()), 0, "nothing checked");
    assert!(!f.state_file().exists(), "nothing checked");
    let out = f
        .cmd_with(BIN, &["doctor", "--json"])
        .env(update::ENV_OFF, "1")
        .output()
        .unwrap();
    assert_eq!(
        doctor_update(&out)["message"],
        "update check is off (BITGIT_NO_UPDATE_CHECK is set)"
    );

    // config.toml, with a known newer version: no notice either.
    std::fs::write(f.env.home.join("config.toml"), "[update]\ncheck = false\n").unwrap();
    State {
        latest: Some(up(1)),
        latest_at: Some(update::now()),
        ..State::default()
    }
    .save(&f.env.paths());
    let out = settled(f.cmd_with(BIN, &["run", "t2"]).env("PATH", t.path()));
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!stderr(&out).contains("available"), "{}", stderr(&out));
    assert_eq!(t.queries(&f.rel.url()), 0, "no check started");
    assert_eq!(f.state().checked_at, None, "no check started");
    let out = f.out(&["doctor", "--json"]);
    assert_eq!(
        doctor_update(&out)["message"],
        "update check is off (config.toml has update.check = false)"
    );
}

#[test]
fn failed_check_is_silent() {
    let f = fx(&[]);
    let t = Tracer::new();
    let missing = format!("file://{}", f.remote.root().join("missing.git").display());
    let out = settled(
        f.cmd_with(BIN, &["run", "t1"])
            .env(update::ENV_URL, &missing)
            .env("PATH", t.path()),
    );
    assert!(out.status.success());
    assert_eq!(t.queries(&missing), 1, "the check ran");
    assert!(
        !stderr(&out).contains("warning") && !stderr(&out).contains("update"),
        "{}",
        stderr(&out)
    );
    let st = f.state();
    assert!(st.checked_at.is_some() && st.latest.is_none(), "{st:?}");
    let out = f.out(&["doctor", "--json"]);
    assert_eq!(doctor_update(&out)["message"], "not checked yet");
}

#[test]
fn doctor_reports_update_state() {
    let f = fx(&[tag(&cur())]);
    let msg = |f: &Fx| {
        let u = doctor_update(&f.out(&["doctor", "--json"]));
        (
            u["status"].as_str().unwrap().to_owned(),
            u["message"].as_str().unwrap().to_owned(),
        )
    };
    assert_eq!(msg(&f), ("ok".into(), "not checked yet".into()));
    f.ok(&["upgrade", "--check"]);
    let (status, m) = msg(&f);
    assert_eq!(status, "ok");
    assert!(
        m.starts_with(&format!("{} is the latest release (checked ", cur())),
        "{m}"
    );
    f.rel.tag(&tag(&up(1)));
    f.ok(&["upgrade", "--check"]);
    assert_eq!(
        msg(&f),
        (
            "warn".into(),
            format!("{} is available (you have {})", up(1), cur())
        )
    );
    let human = f.ok(&["doctor"]);
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(
        text.contains(&format!(
            "warn  update: {} is available (you have {})\n      hint: bitgit upgrade",
            up(1),
            cur()
        )),
        "{text}"
    );
}

#[test]
fn upgrade_when_up_to_date_does_nothing() {
    let f = fx(&[tag(&cur())]);
    let out = f.ok(&["upgrade"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains(&format!("latest   {} (up to date)\n", cur())),
        "{text}"
    );
    assert!(!text.contains("upgrade  "), "{text}");
    assert!(!stderr(&out).contains("running:"), "{}", stderr(&out));
}

#[test]
fn upgrade_reports_a_broken_url() {
    let f = fx(&[]);
    let out = f
        .cmd_with(BIN, &["upgrade", "--check"])
        .env(update::ENV_URL, "ext::sh -c touch% /tmp/x")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("BITGIT_UPDATE_URL: must"),
        "{}",
        stderr(&out)
    );
    for args in [&["upgrade", "--check"][..], &["upgrade"]] {
        let out = f.out(args);
        assert_eq!(out.status.code(), Some(1));
        assert!(
            stderr(&out).contains("has no release tags"),
            "{}",
            stderr(&out)
        );
    }
}

#[test]
fn check_reports_a_source_install() {
    let f = fx(&[tag(&up(1))]);
    let out = f.ok(&["upgrade", "--check"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.starts_with(&format!(
            "current  {}\nlatest   {}\n",
            bitgit::VERSION,
            up(1)
        )),
        "{text}"
    );
    if Path::new(bitgit::SOURCE_DIR).join(".git").exists() {
        let want = format!("install  source checkout {} (at ", bitgit::SOURCE_DIR);
        assert!(text.contains(&want), "{text}");
        assert!(
            text.contains(&format!(
                "upgrade  cargo install --locked --path {}\n",
                bitgit::SOURCE_DIR
            )),
            "{text}"
        );
    }
}

/// `<root>/brew/Cellar/bitgit/<version>/bin/bitgit` (a copy of the binary) and
/// Homebrew's link `<root>/brew/bin/bitgit` to it. Returns (prefix, cellar binary).
fn homebrew(root: &Path, version: &str) -> (PathBuf, PathBuf) {
    let prefix = root.join("brew");
    let cellar = prefix.join(format!("Cellar/bitgit/{version}/bin"));
    std::fs::create_dir_all(&cellar).unwrap();
    std::fs::create_dir_all(prefix.join("bin")).unwrap();
    let bin = cellar.join("bitgit");
    std::fs::copy(BIN, &bin).unwrap();
    symlink(
        format!("../Cellar/bitgit/{version}/bin/bitgit"),
        prefix.join("bin/bitgit"),
    )
    .unwrap();
    (prefix, bin)
}

fn path_with(dir: &Path) -> String {
    format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

#[test]
fn records_the_link_it_was_started_by() {
    let f = fx(&[]);
    let links = TestDir::new();
    let link = links.path().join("bitgit");
    symlink(BIN, &link).unwrap();
    // Started by its absolute path.
    let out = f
        .cmd_with(&link, &["run", "t1", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let clone = f.proj.join(".agents/t1/api");
    assert_eq!(uploadpack(&clone), quoted(&link));
    if f.env.cow() {
        assert_eq!(uploadpack(&f.env.template(&f.remote)), quoted(&link));
    }
    // Started by name from PATH.
    let out = f
        .cmd_with("bitgit", &["run", "t2"])
        .env("PATH", path_with(links.path()))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(uploadpack(&f.proj.join(".agents/t2/api")), quoted(&link));
    // Not through a link: the binary itself.
    f.ok(&["run", "t3"]);
    let real = Path::new(BIN).canonicalize().unwrap();
    assert_eq!(uploadpack(&f.proj.join(".agents/t3/api")), quoted(&real));
}

#[test]
fn homebrew_binary_records_the_bin_link_not_the_cellar() {
    let f = fx(&[]);
    let (prefix, cellar_bin) = homebrew(f.remote.root(), &cur());
    let link = prefix.join("bin/bitgit");
    // Even when started by its Cellar path.
    let out = f.cmd_with(&cellar_bin, &["run", "t1"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(uploadpack(&f.proj.join(".agents/t1/api")), quoted(&link));
    let out = f
        .cmd_with("bitgit", &["run", "t2"])
        .env("PATH", path_with(&prefix.join("bin")))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(uploadpack(&f.proj.join(".agents/t2/api")), quoted(&link));
}

/// A fake `brew` that records its arguments and performs an upgrade like
/// Homebrew: new Cellar version, relinked `bin`, old version removed.
fn fake_brew(prefix: &Path, log: &Path) -> TestDir {
    let dir = TestDir::new();
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{log}'\nset -e\ncd '{p}'\nmkdir -p Cellar/bitgit/{new}/bin\n\
         cp Cellar/bitgit/{old}/bin/bitgit Cellar/bitgit/{new}/bin/bitgit\n\
         ln -sfn ../Cellar/bitgit/{new}/bin/bitgit bin/bitgit\nrm -rf Cellar/bitgit/{old}\n",
        log = log.display(),
        p = prefix.display(),
        old = cur(),
        new = up(1)
    );
    let path = dir.path().join("brew");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

#[test]
fn homebrew_upgrade_runs_brew_then_repairs_git_config() {
    let f = fx(&[tag(&cur()), tag(&up(1))]);
    let (prefix, cellar_bin) = homebrew(f.remote.root(), &cur());
    let log = f.remote.root().join("brew.log");
    let brew = fake_brew(&prefix, &log);
    let path = format!(
        "{}:{}",
        brew.path().display(),
        path_with(&prefix.join("bin"))
    );
    let run = |args: &[&str]| {
        f.cmd_with("bitgit", args)
            .env("PATH", &path)
            .output()
            .unwrap()
    };
    let out = run(&["run", "t1"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let clone = f.proj.join(".agents/t1/api");
    // A clone written by an older bitgit that recorded the Cellar path.
    git(
        &clone,
        &["config", "remote.origin.uploadpack", &quoted(&cellar_bin)],
    );
    let out = run(&["doctor", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let warned = v["checks"].as_array().unwrap().iter().any(|c| {
        c["check"] == "uploadpack"
            && c["status"] == "warn"
            && c["fixable"] == true
            && c["message"].as_str().unwrap().contains("Homebrew Cellar")
    });
    assert!(warned, "{v}");

    // --check changes nothing.
    let out = run(&["upgrade", "--check"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        text.contains(&format!(
            "install  Homebrew ({})\nupgrade  brew upgrade bitgit\n",
            cellar_bin.canonicalize().unwrap().display()
        )),
        "{text}"
    );
    assert!(!log.exists());

    let out = run(&["upgrade"]);
    assert!(
        out.status.success(),
        "{}\n{}",
        stderr(&out),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr(&out).contains("bitgit: running: brew upgrade bitgit"),
        "{}",
        stderr(&out)
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "upgrade bitgit\n");
    assert!(!cellar_bin.exists(), "old version removed");
    let link = prefix.join("bin/bitgit");
    assert_eq!(
        uploadpack(&clone),
        quoted(&link),
        "repaired by doctor --fix"
    );
    if f.env.cow() {
        assert_eq!(uploadpack(&f.env.template(&f.remote)), quoted(&link));
    }
    f.remote.commit("new", "new");
    git(&clone, &["fetch", "--quiet", "origin"]);
}

/// A fake `brew` whose tap index predates the release: `upgrade` prints
/// nothing and changes nothing (Homebrew's "already installed"), until
/// `update` refreshes the index; then `upgrade` installs the next version.
/// `update_status` is the exit status `update` reports.
fn fake_brew_with_a_stale_tap(prefix: &Path, log: &Path, update_status: u8) -> TestDir {
    let dir = TestDir::new();
    let tap = log.with_extension("updated");
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{log}'\nset -e\ncd '{p}'\n\
         if [ \"$1\" = update ]; then touch '{tap}'; exit {update_status}; fi\n\
         [ -f '{tap}' ] || exit 0\n\
         mkdir -p Cellar/bitgit/{new}/bin\n\
         cp Cellar/bitgit/{old}/bin/bitgit Cellar/bitgit/{new}/bin/bitgit\n\
         ln -sfn ../Cellar/bitgit/{new}/bin/bitgit bin/bitgit\n\
         rm -rf Cellar/bitgit/{old}\n",
        log = log.display(),
        tap = tap.display(),
        p = prefix.display(),
        update_status = update_status,
        old = cur(),
        new = up(1)
    );
    let path = dir.path().join("brew");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

/// A fake `brew` whose formula never has the release: every call succeeds
/// and changes nothing.
fn fake_brew_without_the_release(log: &Path) -> TestDir {
    let dir = TestDir::new();
    let script = format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display());
    let path = dir.path().join("brew");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

#[test]
fn homebrew_upgrade_refreshes_a_stale_tap_and_retries() {
    let f = fx(&[tag(&cur()), tag(&up(1))]);
    let (prefix, cellar_bin) = homebrew(f.remote.root(), &cur());
    let log = f.remote.root().join("brew.log");
    let brew = fake_brew_with_a_stale_tap(&prefix, &log, 0);
    let path = format!(
        "{}:{}",
        brew.path().display(),
        path_with(&prefix.join("bin"))
    );
    let run = |args: &[&str]| {
        f.cmd_with("bitgit", args)
            .env("PATH", &path)
            .output()
            .unwrap()
    };

    let out = run(&["upgrade"]);
    assert!(
        out.status.success(),
        "{}\n{}",
        stderr(&out),
        String::from_utf8_lossy(&out.stdout)
    );
    let err = stderr(&out);
    assert!(
        err.contains(&format!("Homebrew's tap index has no {}", up(1))),
        "{err}"
    );
    assert!(err.contains("bitgit: running: brew update"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "upgrade bitgit\nupdate\nupgrade bitgit\n",
        "the upgrade runs again only after the tap is refreshed"
    );
    assert!(!cellar_bin.exists(), "the retry removed the old version");
    let link = prefix.join("bin/bitgit");
    assert!(
        link.canonicalize()
            .unwrap()
            .starts_with(prefix.join(format!("Cellar/bitgit/{}", up(1)))),
        "bin/bitgit points at the new version"
    );
}

#[test]
fn homebrew_upgrade_retries_when_brew_update_fails_but_refreshes() {
    let f = fx(&[tag(&cur()), tag(&up(1))]);
    let (prefix, cellar_bin) = homebrew(f.remote.root(), &cur());
    let log = f.remote.root().join("brew.log");
    // `brew update` can report failure over another tap and still refresh
    // this one; the retry decides whether the release came in.
    let brew = fake_brew_with_a_stale_tap(&prefix, &log, 1);
    let path = format!(
        "{}:{}",
        brew.path().display(),
        path_with(&prefix.join("bin"))
    );
    let run = |args: &[&str]| {
        f.cmd_with("bitgit", args)
            .env("PATH", &path)
            .output()
            .unwrap()
    };

    let out = run(&["upgrade"]);
    assert!(
        out.status.success(),
        "{}\n{}",
        stderr(&out),
        String::from_utf8_lossy(&out.stdout)
    );
    let err = stderr(&out);
    assert!(
        err.contains("warning: brew update failed") && err.contains("trying brew upgrade anyway"),
        "{err}"
    );
    assert!(!cellar_bin.exists(), "the retry removed the old version");
}

#[test]
fn homebrew_upgrade_reports_a_tap_that_never_gets_the_release() {
    let f = fx(&[tag(&cur()), tag(&up(1))]);
    let (prefix, cellar_bin) = homebrew(f.remote.root(), &cur());
    let log = f.remote.root().join("brew.log");
    let brew = fake_brew_without_the_release(&log);
    let path = format!(
        "{}:{}",
        brew.path().display(),
        path_with(&prefix.join("bin"))
    );
    let run = |args: &[&str]| {
        f.cmd_with("bitgit", args)
            .env("PATH", &path)
            .output()
            .unwrap()
    };

    let out = run(&["upgrade"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains(&format!(
            "Homebrew still has bitgit {}, not {}",
            cur(),
            up(1)
        )),
        "{err}"
    );
    assert!(
        err.contains("hint: brew update && brew upgrade bitgit"),
        "{err}"
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "upgrade bitgit\nupdate\nupgrade bitgit\n"
    );
    assert!(cellar_bin.exists(), "nothing was upgraded");
}

#[test]
fn install_detection() {
    let d = TestDir::new();
    let root = d.path();
    let mk = |p: &str| {
        let p = root.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "").unwrap();
        p
    };
    let src = root.join("src/bitgit");
    std::fs::create_dir_all(src.join(".git")).unwrap();
    let cargo = root.join("cargo");
    let cargo_bin = mk("cargo/bin/bitgit");
    let cellar = mk(&format!("brew/Cellar/bitgit/{}/bin/bitgit", cur()));
    let other = mk("opt/bitgit");
    let gone = root.join("gone");

    assert_eq!(
        update::detect(&cellar, &src, Some(&cargo)),
        Install::Homebrew
    );
    assert_eq!(
        update::detect(&cargo_bin, &src, Some(&cargo)),
        Install::Source(src.clone())
    );
    assert_eq!(
        update::detect(&other, &src, Some(&cargo)),
        Install::Source(src.clone())
    );
    assert_eq!(
        update::detect(&cargo_bin, &gone, Some(&cargo)),
        Install::Cargo
    );
    assert_eq!(
        update::detect(&other, &gone, Some(&cargo)),
        Install::Unknown
    );
    assert_eq!(update::detect(&other, &gone, None), Install::Unknown);
    // cargo's own checkout of `cargo install --git` is not a source install.
    let checkout = root.join("cargo/git/checkouts/bitgit-1a2b/abc1234");
    std::fs::create_dir_all(checkout.join(".git")).unwrap();
    assert_eq!(
        update::detect(&cargo_bin, &checkout, Some(&cargo)),
        Install::Cargo
    );
    let marked = root.join("elsewhere");
    std::fs::create_dir_all(marked.join(".git")).unwrap();
    std::fs::write(marked.join(".cargo-ok"), "").unwrap();
    assert_eq!(
        update::detect(&cargo_bin, &marked, Some(&cargo)),
        Install::Cargo
    );
}

#[test]
fn stable_path_cases() {
    let d = TestDir::new();
    let root = d.path();
    let (prefix, cellar_bin) = homebrew(root, &cur());
    let real = cellar_bin.canonicalize().unwrap();
    let link = prefix.join("bin/bitgit");
    let path_var = prefix.join("bin").into_os_string();
    let sp = |argv0: &str, path: Option<&std::ffi::OsStr>| {
        update::stable_path(&real, Some(argv0.as_ref()), path, root)
    };
    assert_eq!(sp(cellar_bin.to_str().unwrap(), None), link);
    assert_eq!(sp("bitgit", Some(&path_var)), link);
    assert_eq!(sp("brew/bin/bitgit", None), link, "relative to cwd");
    // A link to some other binary is not ours.
    let other = root.join("other");
    std::fs::write(&other, "").unwrap();
    let wrong = root.join("wrong");
    std::fs::create_dir_all(&wrong).unwrap();
    symlink(&other, wrong.join("bitgit")).unwrap();
    let only_wrong = wrong.into_os_string();
    std::fs::remove_file(&link).unwrap();
    assert_eq!(
        sp("bitgit", Some(&only_wrong)),
        real,
        "no stable path: the real one"
    );
    assert!(update::in_cellar(&real) && !update::in_cellar(Path::new("/opt/homebrew/bin/bitgit")));
    assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
}

#[test]
fn source_install_reinstalls_from_the_checkout_only_when_it_moved() {
    let f = fx(&[tag(&up(1))]);
    let src = Path::new(bitgit::SOURCE_DIR);
    if !src.join(".git").exists() {
        eprintln!("skipping: built from a source archive, not a git checkout");
        return;
    }
    let log = f.remote.root().join("cargo.log");
    let bin = TestDir::new();
    let cargo = bin.path().join("cargo");
    std::fs::write(
        &cargo,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = f
        .cmd_with(BIN, &["upgrade"])
        .env("PATH", path_with(bin.path()))
        .output()
        .unwrap();
    let built = bitgit::VERSION
        .split(['(', ' ', '-'])
        .nth(2)
        .unwrap()
        .to_owned();
    let head = Command::new("git")
        .args(["-C", bitgit::SOURCE_DIR, "rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
    if head.is_some_and(|h| h.starts_with(&built)) {
        assert_eq!(out.status.code(), Some(1));
        let err = stderr(&out);
        assert!(err.contains("there is nothing new to install"), "{err}");
        assert!(
            err.contains(&format!(
                "hint: git -C '{}' pull, then bitgit upgrade",
                src.display()
            )),
            "{err}"
        );
        assert!(!log.exists(), "cargo not run");
    } else {
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("install --locked --path {}\n", src.display())
        );
        // The fake cargo installs nothing: the bitgit in use is still this one.
        assert_eq!(out.status.code(), Some(1));
        let err = stderr(&out);
        assert!(err.contains("the bitgit in use is not upgraded"), "{err}");
        assert!(err.contains("put that directory first on PATH"), "{err}");
    }
}
