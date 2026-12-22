//! Update check and install detection.
//!
//! - Releases are the `v<major>.<minor>.<patch>` tags of one repository
//!   (default [`DEFAULT_URL`]), listed with `git ls-remote --tags --refs`:
//!   nothing is sent but that request.
//! - The check runs at most once per [`INTERVAL`], in a detached
//!   `bitgit update-check` process, so it never slows a command down; the
//!   result goes to `BITGIT_HOME/update.json`. Failures are silent.
//! - `run` / `done` print one stderr line when a newer version is known, at
//!   most once per version per [`INTERVAL`].
//! - [`stable_exe`]: the bitgit path written into git config, chosen to stay
//!   valid across upgrades (a Homebrew `bin` link, not the versioned Cellar).

use std::ffi::OsStr;
use std::fmt;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::paths::Paths;

pub const DEFAULT_URL: &str = "https://github.com/gq-guo/bitgit.git";
/// Minimum time between two checks, and between two notices of a version.
pub const INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// `BITGIT_NO_UPDATE_CHECK=1` turns the background check and notices off.
pub const ENV_OFF: &str = "BITGIT_NO_UPDATE_CHECK";
/// Overrides `[update] url` (tests use a local bare repository).
pub const ENV_URL: &str = "BITGIT_UPDATE_URL";
const STATE_FILE: &str = "update.json";
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// A release version: digits only, no pre-release or build suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

impl Version {
    /// `"1.2.3"`; anything else (`"1.2"`, `"1.2.3-rc1"`, `"+1.2.3"`) is `None`.
    pub fn parse(s: &str) -> Option<Version> {
        let mut it = s.split('.').map(|p| {
            (!p.is_empty() && p.len() <= 18 && p.bytes().all(|b| b.is_ascii_digit()))
                .then(|| p.parse().ok())
                .flatten()
        });
        let v = Version(it.next()??, it.next()??, it.next()??);
        it.next().is_none().then_some(v)
    }

    /// This binary's version.
    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo.toml version is x.y.z")
    }

    /// The tag of this release, `v1.2.3`.
    pub fn tag(&self) -> String {
        format!("v{self}")
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The highest `refs/tags/v<x.y.z>` in `git ls-remote` output.
pub fn latest_in(ls_remote: &str) -> Option<Version> {
    ls_remote
        .lines()
        .filter_map(|l| l.split_once('\t')?.1.strip_prefix("refs/tags/v"))
        .filter_map(Version::parse)
        .max()
}

/// Accepts `https://`, `http://`, `ssh://`, `file://`, an absolute path or
/// `user@host:path`; rejects whitespace, control characters and a leading
/// `-` (the value becomes a git argument).
pub fn check_url(url: &str) -> Result<(), &'static str> {
    if url.is_empty()
        || url.starts_with('-')
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("must be a non-empty URL without spaces, not starting with '-'");
    }
    let scheme = ["https://", "http://", "ssh://", "file://"]
        .iter()
        .any(|s| url.starts_with(s));
    let scp = url.split_once(':').is_some_and(|(host, path)| {
        host.contains('@') && !host.contains('/') && !path.is_empty() && !path.starts_with("//")
    });
    if scheme || url.starts_with('/') || scp {
        Ok(())
    } else {
        Err("must start with https://, http://, ssh://, file://, / or user@host:")
    }
}

/// Whether the check is on, and which repository it asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// `None` = on; otherwise what turned it off.
    pub off: Option<&'static str>,
    pub url: String,
}

impl Settings {
    /// From the environment and `config.toml`. A broken `config.toml` turns
    /// the background check off (the command itself reports the config).
    pub fn load(paths: &Paths) -> Result<Settings, String> {
        let cfg = Config::load(paths).map_err(|e| e.to_string())?;
        let env_off = std::env::var_os(ENV_OFF).is_some_and(|v| !v.is_empty() && v != "0");
        let off = if env_off {
            Some("BITGIT_NO_UPDATE_CHECK is set")
        } else if !cfg.update_check {
            Some("config.toml has update.check = false")
        } else {
            None
        };
        let url = match std::env::var(ENV_URL) {
            Ok(u) if !u.is_empty() => {
                check_url(&u).map_err(|why| format!("{ENV_URL}: {why}"))?;
                u
            }
            _ => cfg.update_url.unwrap_or_else(|| DEFAULT_URL.to_owned()),
        };
        Ok(Settings { off, url })
    }
}

/// `BITGIT_HOME/update.json`. Times are Unix seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Last attempt, successful or not (the 24-hour throttle).
    pub checked_at: Option<i64>,
    /// Highest release seen by the last successful check.
    pub latest: Option<String>,
    /// Time of the last successful check.
    pub latest_at: Option<i64>,
    /// The version last announced by a notice, and when.
    pub notified: Option<String>,
    pub notified_at: Option<i64>,
}

impl State {
    pub fn load(paths: &Paths) -> State {
        std::fs::read(paths.home().join(STATE_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Best effort: an unwritable home only repeats checks and notices.
    pub fn save(&self, paths: &Paths) {
        let _ = std::fs::create_dir_all(paths.home());
        let _ = crate::manifest::write_atomic(&paths.home().join(STATE_FILE), |w| {
            serde_json::to_writer_pretty(&mut *w, self)?;
            w.write_all(b"\n")
        });
    }

    pub fn latest(&self) -> Option<Version> {
        Version::parse(self.latest.as_deref()?)
    }

    /// No attempt within [`INTERVAL`] (a clock set back counts as due).
    pub fn check_due(&self, now: i64) -> bool {
        self.checked_at
            .is_none_or(|t| !(0..INTERVAL.as_secs() as i64).contains(&(now - t)))
    }

    /// The version to announce now, if any: newer than `current` and not
    /// announced within [`INTERVAL`].
    pub fn notice_due(&self, current: Version, now: i64) -> Option<Version> {
        let latest = self.latest().filter(|l| *l > current)?;
        let recent = self.notified.as_deref() == Some(&latest.to_string())
            && self
                .notified_at
                .is_some_and(|t| (0..INTERVAL.as_secs() as i64).contains(&(now - t)));
        (!recent).then_some(latest)
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Lists the tags of `url` now and returns the highest release (`None`: no
/// release tags). Gives up after 30 seconds.
pub fn query(url: &str) -> Result<Option<Version>, String> {
    check_url(url)?;
    let mut child = crate::gitx::Git::without_dir()
        .into_command()
        .args(["ls-remote", "--tags", "--refs", url])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run git: {e}"))?;
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let out = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + QUERY_TIMEOUT;
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(s) => break s,
            None if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no answer within {}s", QUERY_TIMEOUT.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let (out, err) = (
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
    );
    if !status.success() {
        let last = err.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("");
        return Err(crate::diag::redact(last.trim()));
    }
    Ok(latest_in(&out))
}

/// [`query`] and record the result (and the attempt) in `update.json`.
pub fn check_now(paths: &Paths, url: &str) -> Result<Option<Version>, String> {
    let result = query(url);
    let mut st = State::load(paths);
    let t = now();
    st.checked_at = Some(t);
    if let Ok(v) = &result {
        st.latest = v.map(|v| v.to_string());
        st.latest_at = Some(t);
    }
    st.save(paths);
    result
}

/// After a user-facing command: start a background check if one is due.
/// Claims the slot first, so commands running together start one check.
pub fn spawn_check_if_due(paths: &Paths) {
    let Ok(s) = Settings::load(paths) else { return };
    let mut st = State::load(paths);
    let t = now();
    if s.off.is_some() || !st.check_due(t) {
        return;
    }
    st.checked_at = Some(t);
    st.save(paths);
    let _ = spawn_detached(&["update-check"]);
}

/// `bitgit update-check` (internal): the background half.
pub fn background_check() {
    let Ok(paths) = Paths::from_env() else { return };
    if let Ok(s) = Settings::load(&paths)
        && s.off.is_none()
    {
        let _ = check_now(&paths, &s.url);
    }
}

/// The notice for `run` / `done`, if due; records that it was shown.
pub fn notice(paths: &Paths) -> Option<String> {
    let s = Settings::load(paths).ok()?;
    if s.off.is_some() {
        return None;
    }
    let mut st = State::load(paths);
    let current = Version::current();
    let t = now();
    let latest = st.notice_due(current, t)?;
    st.notified = Some(latest.to_string());
    st.notified_at = Some(t);
    st.save(paths);
    Some(format!(
        "{latest} is available (you have {current}); run: bitgit upgrade"
    ))
}

/// Starts `bitgit <args>` in its own session with stdio on /dev/null, not
/// waited for. Only when this executable is bitgit (not a test harness).
fn spawn_detached(args: &[&str]) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    if exe.file_name().is_none_or(|n| n != "bitgit") {
        return Err(std::io::Error::other("not the bitgit binary"));
    }
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe; nothing else runs between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().map(drop)
}

// ---------------------------------------------------------------------------
// Where bitgit is installed

/// The Homebrew prefix of a path inside `<prefix>/Cellar/<formula>/<version>/`.
fn cellar_prefix(p: &Path) -> Option<PathBuf> {
    let comps: Vec<Component> = p.components().collect();
    let i = comps.iter().position(|c| c.as_os_str() == "Cellar")?;
    (comps.len() > i + 3).then(|| comps[..i].iter().collect())
}

/// Inside a Homebrew Cellar (a versioned directory `brew upgrade` removes).
pub fn in_cellar(p: &Path) -> bool {
    cellar_prefix(p).is_some()
}

/// The formula version of the keg `real` resolves to, from the `<version>` in
/// `<prefix>/Cellar/bitgit/<version>/`: `None` for anything that is not a
/// `bitgit` keg, or whose keg name is not a release version. A Homebrew
/// revision such as `0.2.0_1` reads as its release version, `0.2.0`.
pub fn keg_version(real: &Path) -> Option<Version> {
    let comps: Vec<Component> = real.components().collect();
    let i = comps.iter().position(|c| c.as_os_str() == "Cellar")?;
    if comps.get(i + 1)?.as_os_str() != "bitgit" {
        return None;
    }
    let name = comps.get(i + 2)?.as_os_str().to_str()?;
    Version::parse(name.split_once('_').map_or(name, |(v, _)| v))
}

/// The path git config should record for the executable whose resolved path
/// is `real`, given how it was started (`argv0`, `PATH`, `cwd`):
///
/// 1. the path it was started by, if that is not inside a Homebrew Cellar
///    (`argv0` with a `/`, else its first match on `PATH`): a symlink such as
///    `/usr/local/bin/bitgit` stays valid when the binary behind it changes;
/// 2. for a Cellar binary, `<prefix>/bin/<name>` (Homebrew's link);
/// 3. otherwise `real`.
///
/// A candidate counts only if it resolves to `real`.
pub fn stable_path(
    real: &Path,
    argv0: Option<&OsStr>,
    path_var: Option<&OsStr>,
    cwd: &Path,
) -> PathBuf {
    let is_us = |p: &Path| p.canonicalize().is_ok_and(|c| c == real);
    let invoked = argv0.and_then(|a| {
        let a = Path::new(a);
        if a.components().count() > 1 {
            std::path::absolute(cwd.join(a)).ok()
        } else {
            std::env::split_paths(path_var?)
                .filter(|d| d.is_absolute())
                .map(|d| d.join(a))
                .find(|p| p.is_file())
        }
    });
    if let Some(p) = invoked.filter(|p| !in_cellar(p) && is_us(p)) {
        return p;
    }
    if let (Some(prefix), Some(name)) = (cellar_prefix(real), real.file_name()) {
        let link = prefix.join("bin").join(name);
        if is_us(&link) {
            return link;
        }
    }
    real.to_owned()
}

/// [`stable_path`] for this process.
pub fn stable_exe() -> std::io::Result<PathBuf> {
    let real = std::env::current_exe()?.canonicalize()?;
    let argv0 = std::env::args_os().next();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    Ok(stable_path(
        &real,
        argv0.as_deref(),
        std::env::var_os("PATH").as_deref(),
        &cwd,
    ))
}

/// How bitgit was installed, which decides how `bitgit upgrade` upgrades it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Install {
    /// The binary is inside a Homebrew Cellar.
    Homebrew,
    /// Built from this git checkout, which still exists.
    Source(PathBuf),
    /// In cargo's `bin` directory, source gone (`cargo install --git`).
    Cargo,
    Unknown,
}

/// `real`: the resolved executable; `source`: the directory it was built
/// from ([`crate::SOURCE_DIR`]); `cargo_home`: `$CARGO_HOME` or `~/.cargo`.
/// cargo's own checkouts (`cargo install --git`) are not a source checkout.
pub fn detect(real: &Path, source: &Path, cargo_home: Option<&Path>) -> Install {
    if in_cellar(real) {
        return Install::Homebrew;
    }
    let cargo_home = cargo_home.and_then(|h| h.canonicalize().ok());
    let cargo_managed = source.join(".cargo-ok").exists()
        || cargo_home
            .as_ref()
            .is_some_and(|h| source.canonicalize().is_ok_and(|s| s.starts_with(h)));
    if !cargo_managed && source.join(".git").exists() {
        return Install::Source(source.to_owned());
    }
    if cargo_home.is_some_and(|h| real.parent() == Some(&h.join("bin"))) {
        return Install::Cargo;
    }
    Install::Unknown
}

/// The command `bitgit upgrade` runs for `install` (`None`: unknown, the
/// user picks). Arguments, never a shell string; `url` and `latest` are
/// validated by [`check_url`] and [`Version::parse`].
pub fn upgrade_command(install: &Install, url: &str, latest: Version) -> Option<Vec<String>> {
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect();
    match install {
        Install::Homebrew => Some(v(&["brew", "upgrade", "bitgit"])),
        Install::Source(dir) => {
            let dir = dir.display().to_string();
            Some(v(&["cargo", "install", "--locked", "--path", &dir]))
        }
        Install::Cargo => {
            let tag = latest.tag();
            Some(v(&[
                "cargo", "install", "--locked", "--git", url, "--tag", &tag,
            ]))
        }
        Install::Unknown => None,
    }
}

/// `$CARGO_HOME`, else `$HOME/.cargo`.
pub fn cargo_home() -> Option<PathBuf> {
    match std::env::var_os("CARGO_HOME").filter(|v| !v.is_empty()) {
        Some(h) => Some(PathBuf::from(h)),
        None => Some(PathBuf::from(std::env::var_os("HOME")?).join(".cargo")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_and_compare() {
        assert_eq!(Version::parse("0.10.2"), Some(Version(0, 10, 2)));
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.3-rc1",
            "+1.2.3",
            "1..3",
            "a.b.c",
            " 1.2.3",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
        assert!(Version(0, 10, 0) > Version(0, 9, 9));
        assert!(Version(1, 0, 0) > Version(0, 99, 99));
        assert_eq!(Version(1, 2, 3).tag(), "v1.2.3");
    }

    #[test]
    fn latest_ignores_other_tags() {
        let out = "a\trefs/tags/v0.2.0\nb\trefs/tags/v0.10.0\nc\trefs/tags/v1.0.0-rc1\n\
                   d\trefs/tags/release-9\ne\trefs/heads/v9.9.9\n";
        assert_eq!(latest_in(out), Some(Version(0, 10, 0)));
        assert_eq!(latest_in(""), None);
    }

    #[test]
    fn urls_are_checked() {
        for ok in [
            DEFAULT_URL,
            "ssh://git@github.com/a/b.git",
            "git@github.com:a/b.git",
            "file:///tmp/x.git",
            "/tmp/x.git",
        ] {
            assert_eq!(check_url(ok), Ok(()), "{ok}");
        }
        for bad in [
            "",
            "-u",
            "ext::sh -c x",
            "ext::sh",
            "a b",
            "x.git",
            "github.com:a/b",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn upgrade_commands_per_install() {
        let v = Version(0, 2, 0);
        let cmd = |i: &Install| upgrade_command(i, DEFAULT_URL, v).map(|a| a.join(" "));
        assert_eq!(cmd(&Install::Homebrew).unwrap(), "brew upgrade bitgit");
        assert_eq!(
            upgrade_command(&Install::Source("/src/my bitgit".into()), DEFAULT_URL, v).unwrap(),
            ["cargo", "install", "--locked", "--path", "/src/my bitgit"],
            "the path is one argument"
        );
        assert_eq!(
            cmd(&Install::Cargo).unwrap(),
            "cargo install --locked --git https://github.com/gq-guo/bitgit.git --tag v0.2.0"
        );
        assert_eq!(cmd(&Install::Unknown), None);
    }

    #[test]
    fn keg_version_reads_the_cellar_version() {
        let keg = |p: &str| keg_version(Path::new(p));
        assert_eq!(
            keg("/opt/homebrew/Cellar/bitgit/0.2.0/bin/bitgit"),
            Some(Version(0, 2, 0))
        );
        assert_eq!(
            keg("/opt/homebrew/Cellar/bitgit/0.2.0_1/bin/bitgit"),
            Some(Version(0, 2, 0)),
            "a formula revision is not part of the release version"
        );
        assert_eq!(keg("/opt/homebrew/bin/bitgit"), None, "not a keg");
        assert_eq!(
            keg("/opt/homebrew/Cellar/other/0.2.0/bin/other"),
            None,
            "not bitgit's keg"
        );
        assert_eq!(
            keg("/opt/homebrew/Cellar/bitgit/HEAD-abc/bin/bitgit"),
            None,
            "not a release version"
        );
    }

    #[test]
    fn checks_are_throttled_to_one_a_day() {
        let day = INTERVAL.as_secs() as i64;
        let st = |t| State {
            checked_at: t,
            ..State::default()
        };
        assert!(st(None).check_due(1000));
        assert!(!st(Some(1000)).check_due(1000 + day - 1));
        assert!(st(Some(1000)).check_due(1000 + day));
        assert!(st(Some(1000)).check_due(999), "clock set back");
    }

    #[test]
    fn notices_once_a_day_per_version() {
        let day = INTERVAL.as_secs() as i64;
        let cur = Version(0, 1, 0);
        let mut st = State {
            latest: Some("0.2.0".into()),
            ..State::default()
        };
        assert_eq!(st.notice_due(cur, 10), Some(Version(0, 2, 0)));
        st.notified = Some("0.2.0".into());
        st.notified_at = Some(10);
        assert_eq!(st.notice_due(cur, 10 + day - 1), None);
        assert_eq!(st.notice_due(cur, 10 + day), Some(Version(0, 2, 0)));
        st.latest = Some("0.3.0".into());
        assert_eq!(
            st.notice_due(cur, 11),
            Some(Version(0, 3, 0)),
            "new version"
        );
        st.latest = Some("0.1.0".into());
        assert_eq!(st.notice_due(cur, 10 + 2 * day), None, "not newer");
    }
}
