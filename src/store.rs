//! Bare Store creation, seeding, freshness (TTL) and transparent fetch.
//!
//! A Store is the only repository that talks to the real remote. All fetches
//! from the remote take the exclusive `locks/store-<id>.lock`; within the TTL
//! nobody touches the network at all.
//!
//! Freshness is the mtime of `<store>/bitgit-fetched`, set to the moment the
//! last *successful* fetch started (so a fetch that began before a caller
//! asked never counts as "fresh enough" for a forced refresh).

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::diag;
use crate::error::{Error, Result};
use crate::gitx::{Git, GitError};
use crate::lock::{Lock, Mode};
use crate::metrics;
use crate::paths::Paths;
use crate::repoid::RepoId;

/// Default `freshness.ttl`.
pub const DEFAULT_TTL: Duration = Duration::from_secs(30);
/// How long a caller waits for another process's fetch before giving up.
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(600);
/// A refresh that may fall back to existing data waits no longer than this
/// for another process's fetch.
pub const STALE_WAIT: Duration = Duration::from_secs(60);
pub use crate::config::{DEFAULT_FETCH_TIMEOUT, DEFAULT_REFRESH_TIMEOUT};

const FETCH_MARK: &str = "bitgit-fetched";
/// mtime = when the last failed refresh fetch gave up.
const FAILED_MARK: &str = "bitgit-fetch-failed";

/// A Store on disk (it may not exist yet: see [`Store::ensure`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    id: RepoId,
    path: PathBuf,
    lock: PathBuf,
}

/// Where a new Store gets its data from.
#[derive(Debug, Clone, Copy, Default)]
pub struct Origin<'a> {
    /// The real remote URL (fetch URL of the Store's `origin`).
    pub url: &'a str,
    /// Branch patterns to fetch (`main`, `release/*`); empty = all branches.
    /// Tags are always fetched.
    pub branches: &'a [String],
    /// An existing local clone whose objects are fetched first (absolute path).
    pub seed: Option<&'a Path>,
    /// Limit for the first fetch from `url`; `None` = [`DEFAULT_FETCH_TIMEOUT`].
    pub fetch_timeout: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshOpts {
    pub ttl: Duration,
    /// Ignore the TTL (`run --fresh`); a failed fetch is then an error.
    pub force: bool,
    /// Without `force`, at most [`STALE_WAIT`] of it is spent waiting for
    /// another process's fetch.
    pub lock_timeout: Duration,
    /// A fetch still running after this is killed.
    pub fetch_timeout: Duration,
}

impl Default for RefreshOpts {
    fn default() -> Self {
        RefreshOpts {
            ttl: DEFAULT_TTL,
            force: false,
            lock_timeout: DEFAULT_LOCK_TIMEOUT,
            fetch_timeout: DEFAULT_REFRESH_TIMEOUT,
        }
    }
}

/// What [`Store::refresh`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
    /// Within the TTL: no network.
    Fresh,
    /// Another process fetched while we waited for the lock: no network.
    Joined,
    /// We fetched from the remote.
    Fetched,
    /// Fetch (or the lock) failed; a warning was printed and the existing
    /// data is used.
    Stale,
}

impl Store {
    /// The Store of `id` under `paths` (no I/O).
    pub fn new(paths: &Paths, id: &RepoId) -> Store {
        Store {
            id: id.clone(),
            path: paths.store(id),
            lock: paths.store_lock(id),
        }
    }

    /// Opens a Store by its path `<home>/stores/<id>.git` (for `upload-pack`,
    /// which only gets the path from git).
    pub fn at(path: &Path) -> Result<Store> {
        let bad = |why: &str| {
            Error::new(
                format!("{} is not a bitgit Store: {why}", path.display()),
                "bitgit doctor",
            )
        };
        let path = path
            .canonicalize()
            .map_err(|e| bad(&format!("cannot resolve it ({e})")))?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".git"))
            .ok_or_else(|| bad("name does not end in .git"))?;
        let id = RepoId::parse(name).map_err(|e| bad(&e.to_string()))?;
        let stores = path.parent().ok_or_else(|| bad("no parent directory"))?;
        let home = stores
            .parent()
            .filter(|_| stores.file_name().is_some_and(|n| n == "stores"))
            .ok_or_else(|| bad("not inside a stores/ directory"))?;
        Ok(Store::new(&Paths::new(home), &id))
    }

    pub fn id(&self) -> &RepoId {
        &self.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `locks/store-<id>.lock`: exclusive for remote fetch and repack,
    /// shared for `clone --local` from the Store.
    pub fn lock_path(&self) -> &Path {
        &self.lock
    }

    /// File whose mtime is the start of the last successful remote fetch.
    pub fn fetch_mark(&self) -> PathBuf {
        self.path.join(FETCH_MARK)
    }

    pub fn fetched_at(&self) -> Option<SystemTime> {
        fs::metadata(self.fetch_mark()).ok()?.modified().ok()
    }

    /// When the last failed refresh fetch gave up.
    fn failed_at(&self) -> Option<SystemTime> {
        fs::metadata(self.path.join(FAILED_MARK))
            .ok()?
            .modified()
            .ok()
    }

    /// Stores are created under a temporary name and renamed into place, so
    /// an existing directory is a complete Store.
    pub fn exists(&self) -> bool {
        self.path.is_dir()
    }

    /// Creates the Store if it does not exist. Returns whether
    /// it was created. Safe to call concurrently: creation holds the store lock.
    pub fn ensure(&self, origin: &Origin, lock_timeout: Duration) -> Result<bool> {
        if self.exists() {
            return Ok(false);
        }
        if origin.url.is_empty() || origin.url.starts_with('-') {
            return Err(Error::new(
                format!("invalid remote URL {:?} for {}", origin.url, self.id),
                "check the repo url in .bitgit.toml",
            ));
        }
        let refspecs = refspecs(origin.branches)?;
        if let Some(seed) = origin.seed
            && !seed.is_absolute()
        {
            return Err(Error::new(
                format!("seed path {} is not absolute", seed.display()),
                "pass an absolute path",
            ));
        }

        let _lock = self.acquire(lock_timeout)?;
        if self.exists() {
            return Ok(false);
        }
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        if tmp.exists() {
            fs::remove_dir_all(&tmp)?; // leftover of a crashed creation; we hold the lock
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        match self.build(&tmp, origin, &refspecs) {
            Ok(()) => fs::rename(&tmp, &self.path)?,
            Err(e) => {
                let _ = fs::remove_dir_all(&tmp);
                return Err(e);
            }
        }
        Ok(true)
    }

    fn build(&self, dir: &Path, origin: &Origin, refspecs: &[String]) -> Result<()> {
        Git::without_dir()
            .args(["init", "--quiet", "--bare"])
            .arg(dir)
            .run()?;
        let config = |key: &str, val: &str| Git::new(dir).args(["config", key, val]).run();
        config("remote.origin.url", origin.url)?;
        for spec in refspecs {
            Git::new(dir)
                .args(["config", "--add", "remote.origin.fetch", spec])
                .run()?;
        }
        config("gc.auto", "0")?;
        config("maintenance.auto", "false")?;

        if let Some(seed) = origin.seed {
            let seeded = Git::new(dir)
                .args(["fetch", "--quiet", "--no-tags"])
                .arg(seed)
                .arg("+refs/heads/*:refs/seed/*")
                .run();
            if let Err(e) = seeded {
                diag::warn(format!(
                    "cannot seed {} from {}: {e}",
                    self.id,
                    seed.display()
                ));
            }
        }

        let limit = origin.fetch_timeout.unwrap_or(DEFAULT_FETCH_TIMEOUT);
        let started = SystemTime::now();
        fetch_origin(&self.id, dir, true, limit).map_err(|e| {
            Error::new(
                format!("cannot fetch {} from {}", self.id, origin.url),
                format!("git ls-remote {}", origin.url),
            )
            .with_detail(e.to_string())
        })?;

        let seeds = Git::new(dir)
            .args(["for-each-ref", "--format=%(refname)", "refs/seed/"])
            .read()?;
        for seed_ref in seeds.lines() {
            Git::new(dir).args(["update-ref", "-d", seed_ref]).run()?;
        }

        self.set_head(dir, origin.url, limit)?;
        keep_largest_pack(dir)?;
        write_mark(dir, FETCH_MARK, started)?;
        Ok(())
    }

    /// Points the HEAD of the Store at `dir` to the remote's default branch.
    fn set_head(&self, dir: &Path, url: &str, limit: Duration) -> Result<()> {
        let branch = remote_default_branch(dir, limit).map_err(|e| {
            Error::new(
                format!("cannot read the default branch of {url}"),
                format!("git ls-remote --symref {url} HEAD"),
            )
            .with_detail(e)
        })?;
        let head = format!("refs/heads/{branch}");
        if !Git::new(dir)
            .args(["rev-parse", "--verify", "--quiet", &head])
            .succeeds()?
        {
            return Err(Error::new(
                format!("default branch {branch} of {} is not fetched", self.id),
                format!("add \"{branch}\" to the fetch patterns of {}", self.id),
            ));
        }
        Git::new(dir).args(["symbolic-ref", "HEAD", &head]).run()?;
        Ok(())
    }

    /// After a fetch: follows the remote's default branch when HEAD no longer
    /// resolves (renamed upstream and pruned) or `force`, i.e. `sync` and
    /// `--fresh` (a changed default whose old branch stays). Only warns:
    /// the fetched data is good either way.
    fn follow_head(&self, force: bool, limit: Duration) {
        let resolves = || {
            Git::new(&self.path)
                .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
                .succeeds()
                .unwrap_or(false)
        };
        if !force && resolves() {
            return;
        }
        let res = self.set_head(&self.path, self.id.as_str(), limit);
        if let Err(e) = res {
            diag::warn(format!("{}; HEAD of {} not updated", e.reason, self.id));
        }
    }

    /// Makes the Store fresh enough: no network within the TTL, else one
    /// fetch under the exclusive lock (waiters re-check and reuse it); if the
    /// fetch fails and the Store has data, warns and keeps it, unless forced.
    /// A failure is shared like a success: whoever was already waiting for
    /// that fetch uses the existing data instead of trying again.
    pub fn refresh(&self, opts: &RefreshOpts) -> Result<Refresh> {
        if !self.exists() {
            return Err(Error::new(
                format!("Store {} does not exist", self.path.display()),
                "bitgit run",
            ));
        }
        let asked = SystemTime::now();
        if !opts.force && self.is_fresh(opts.ttl) {
            return Ok(Refresh::Fresh);
        }
        let wait = if opts.force {
            opts.lock_timeout
        } else {
            opts.lock_timeout.min(STALE_WAIT)
        };
        let _lock = match self.acquire(wait) {
            Ok(lock) => lock,
            Err(e) if !opts.force && self.has_data() => {
                diag::warn(format!("{}; using existing data of {}", e.reason, self.id));
                return Ok(Refresh::Stale);
            }
            Err(e) => return Err(e),
        };
        // Double check: someone may have fetched while we waited.
        let joined = if opts.force {
            self.fetched_at().is_some_and(|t| t >= asked)
        } else {
            self.is_fresh(opts.ttl)
        };
        if joined {
            return Ok(Refresh::Joined);
        }
        if !opts.force && self.failed_at().is_some_and(|t| t >= asked) && self.has_data() {
            diag::warn(format!(
                "another bitgit could not fetch {} just now, using existing data",
                self.id
            ));
            return Ok(Refresh::Stale);
        }
        let started = SystemTime::now();
        let fetched = fetch_origin(&self.id, &self.path, false, opts.fetch_timeout);
        if fetched.is_err() {
            let _ = write_mark(&self.path, FAILED_MARK, SystemTime::now());
        }
        match fetched {
            Ok(()) => {
                self.follow_head(opts.force, opts.fetch_timeout);
                write_mark(&self.path, FETCH_MARK, started)?;
                if let Err(e) = repack_if_loose(&self.path, LOOSE_LIMIT) {
                    diag::warn(format!("cannot repack {}: {}", self.id, e.reason));
                }
                Ok(Refresh::Fetched)
            }
            Err(e) if !opts.force && self.has_data() => {
                diag::warn(format!(
                    "cannot fetch {}, using existing data: {}",
                    self.id,
                    e.stderr().trim()
                ));
                Ok(Refresh::Stale)
            }
            Err(e) => Err(Error::new(
                format!("cannot fetch {}", self.id),
                format!("git -C {} fetch --prune origin", self.path.display()),
            )
            .with_detail(e.to_string())),
        }
    }

    /// Takes `branches`, just pushed from the task clone `clone`, into the
    /// Store's `refs/heads/` without the network: under the exclusive lock,
    /// fast-forward only, and only branches the Store fetches. The fetch
    /// mark stays: the other branches are no fresher than they were.
    pub fn take_pushed(&self, clone: &Path, branches: &[String]) -> Result<()> {
        let specs = Git::new(&self.path)
            .args(["config", "--get-all", "remote.origin.fetch"])
            .read()?;
        let refspecs: Vec<String> = branches
            .iter()
            .map(|b| format!("refs/heads/{b}"))
            .filter(|r| fetched(&specs, r))
            .map(|r| format!("{r}:{r}"))
            .collect();
        if refspecs.is_empty() {
            return Ok(());
        }
        let _lock = self.acquire(DEFAULT_LOCK_TIMEOUT)?;
        Git::new(&self.path)
            .args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"])
            .arg(clone)
            .args(&refspecs)
            .run()?;
        Ok(())
    }

    /// Resolves a manifest `ref` (`main`, `sha:<sha>`, `tag:<name>`) to a
    /// full commit sha in this Store.
    pub fn resolve(&self, r: &str) -> Result<String> {
        let bad = || {
            Error::new(
                format!("invalid ref {r:?}: expected a branch name, sha:<hex> or tag:<name>"),
                "fix the ref in .bitgit.toml",
            )
        };
        let rev = if let Some(sha) = r.strip_prefix("sha:") {
            if !(4..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(bad());
            }
            sha.to_owned()
        } else {
            let full = match r.strip_prefix("tag:") {
                Some(tag) => format!("refs/tags/{tag}"),
                None => format!("refs/heads/{r}"),
            };
            if !valid_ref(&full, false)? {
                return Err(bad());
            }
            full
        };
        let sha = Git::new(&self.path)
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(format!("{rev}^{{commit}}"))
            .read();
        match sha {
            Ok(sha) if !sha.is_empty() => Ok(sha),
            _ => Err(Error::new(
                format!("ref {r:?} not found in Store {}", self.id),
                "check the ref in .bitgit.toml, or retry with bitgit run --fresh",
            )),
        }
    }

    fn acquire(&self, timeout: Duration) -> Result<Lock> {
        Ok(Lock::acquire(&self.lock, Mode::Exclusive, timeout)?)
    }

    fn is_fresh(&self, ttl: Duration) -> bool {
        self.fetched_at()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < ttl)
    }

    fn has_data(&self) -> bool {
        Git::new(&self.path)
            .args(["for-each-ref", "--count=1"])
            .read()
            .is_ok_and(|s| !s.is_empty())
    }
}

/// `git fetch --prune origin`, never prompting for credentials and killed
/// (with ssh or whatever else it started) after `limit`. Records a `fetch`
/// event in the logs of the `BITGIT_HOME` that holds `dir`.
fn fetch_origin(
    id: &RepoId,
    dir: &Path,
    initial: bool,
    limit: Duration,
) -> std::result::Result<(), GitError> {
    // Transfer size = growth of objects/ (only Store-lock holders write
    // there). Approximate: received packs are stored as sent plus their
    // .idx/.rev (~30 bytes/object more); fetches under fetch.unpackLimit
    // are exploded into loose, undeltified objects (can be several times
    // the wire size). A concurrent shrink (none today) would read as 0.
    let objects = dir.join("objects");
    let before = metrics::dir_bytes(&objects, &mut Default::default());
    let started = Instant::now();
    let res = Git::new(dir)
        .args(["fetch", "--prune", "--quiet", "origin"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .own_ssh()
        .timeout(limit)
        .run()
        .map(drop);
    let kind = metrics::Kind::Fetch {
        ms: metrics::millis(started.elapsed()),
        ok: res.is_ok(),
        bytes: metrics::dir_bytes(&objects, &mut Default::default()).saturating_sub(before),
        initial,
    };
    // dir is <home>/stores/<id>.git or its .tmp sibling.
    if let Some(home) = dir.parent().and_then(Path::parent) {
        metrics::record(&Paths::new(home), id, kind);
    }
    res
}

/// Loose objects past which a refresh packs them. Fetches of fewer than
/// 100 objects arrive loose and the Store never runs `git gc` on its own.
pub const LOOSE_LIMIT: usize = 1000;

/// What `bitgit gc` does to a Store's packs (`repack -d --geometric=2`,
/// which also packs and then deletes the loose objects), when there are
/// more than `limit` loose objects. The caller holds the Store lock.
/// Returns whether it repacked.
pub fn repack_if_loose(dir: &Path, limit: usize) -> Result<bool> {
    let objects = dir.join("objects");
    let loose: usize = std::fs::read_dir(&objects)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            n.len() == 2 && n.to_string_lossy().bytes().all(|b| b.is_ascii_hexdigit())
        })
        .map(|e| std::fs::read_dir(e.path()).map_or(0, |d| d.count()))
        .sum();
    if loose <= limit {
        return Ok(false);
    }
    Git::new(dir)
        .args(["repack", "-q", "--geometric=2", "-d"])
        .run()?;
    Ok(true)
}

/// `full` (`refs/heads/<b>`) is the destination of one of `specs`, the
/// Store's `remote.origin.fetch` lines (one-`*` globs).
fn fetched(specs: &str, full: &str) -> bool {
    specs
        .lines()
        .filter_map(|s| s.split_once(':'))
        .any(|(_, dst)| match dst.split_once('*') {
            Some((pre, post)) => {
                full.len() >= pre.len() + post.len()
                    && full.starts_with(pre)
                    && full.ends_with(post)
            }
            None => dst == full,
        })
}

fn refspecs(branches: &[String]) -> Result<Vec<String>> {
    let mut specs = Vec::new();
    if branches.is_empty() {
        specs.push("+refs/heads/*:refs/heads/*".to_owned());
    }
    for pat in branches {
        let full = format!("refs/heads/{pat}");
        if pat.is_empty() || !valid_ref(&full, true)? {
            return Err(Error::new(
                format!("invalid branch fetch pattern {pat:?}"),
                "use branch names or one-* globs such as \"release/*\" in config.toml",
            ));
        }
        specs.push(format!("+{full}:{full}"));
    }
    specs.push("+refs/tags/*:refs/tags/*".to_owned());
    Ok(specs)
}

/// `git check-ref-format` on a full ref name (always starts with `refs/`,
/// so it can never be taken for an option).
pub(crate) fn valid_ref(full: &str, pattern: bool) -> Result<bool> {
    let mut git = Git::without_dir().arg("check-ref-format");
    if pattern {
        git = git.arg("--refspec-pattern");
    }
    Ok(git.arg(full).succeeds()?)
}

/// Default branch from `git ls-remote --symref origin HEAD`.
fn remote_default_branch(dir: &Path, limit: Duration) -> std::result::Result<String, String> {
    let out = Git::new(dir)
        .args(["ls-remote", "--symref", "origin", "HEAD"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .own_ssh()
        .timeout(limit)
        .read()
        .map_err(|e| e.to_string())?;
    parse_symref(&out).ok_or_else(|| format!("no HEAD symref in ls-remote output:\n{out}"))
}

fn parse_symref(ls_remote: &str) -> Option<String> {
    ls_remote.lines().find_map(|line| {
        let (target, name) = line.strip_prefix("ref: ")?.split_once('\t')?;
        let branch = target.strip_prefix("refs/heads/")?;
        (name == "HEAD" && !branch.is_empty()).then(|| branch.to_owned())
    })
}

/// Marks the largest pack `.keep` so later maintenance never rewrites it:
/// templates and task clones hard-link it, and a rewritten copy would double
/// the disk use. Small fetches may leave only loose objects: then there is
/// nothing to keep.
fn keep_largest_pack(dir: &Path) -> Result<()> {
    let pack_dir = dir.join("objects/pack");
    let Ok(entries) = fs::read_dir(&pack_dir) else {
        return Ok(());
    };
    let mut largest: Option<(u64, PathBuf)> = None;
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "pack") {
            let len = fs::metadata(&path)?.len();
            if largest.as_ref().is_none_or(|(l, _)| len > *l) {
                largest = Some((len, path));
            }
        }
    }
    if let Some((_, pack)) = largest {
        fs::write(pack.with_extension("keep"), "bitgit base pack\n")?;
    }
    Ok(())
}

fn write_mark(dir: &Path, name: &str, at: SystemTime) -> Result<()> {
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.join(name))?;
    file.set_modified(at)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_symref() {
        let out = "ref: refs/heads/trunk\tHEAD\n1234567890abcdef\tHEAD";
        assert_eq!(parse_symref(out).as_deref(), Some("trunk"));
        assert_eq!(parse_symref("1234\tHEAD"), None);
        assert_eq!(parse_symref("ref: refs/tags/x\tHEAD"), None);
    }

    #[test]
    fn fetched_matches_refspec_destinations() {
        let all = "+refs/heads/*:refs/heads/*\n+refs/tags/*:refs/tags/*";
        assert!(fetched(all, "refs/heads/feat/x"));
        let some = "+refs/heads/main:refs/heads/main\n+refs/heads/release/*:refs/heads/release/*";
        assert!(fetched(some, "refs/heads/main"));
        assert!(fetched(some, "refs/heads/release/1/2"));
        assert!(!fetched(some, "refs/heads/feat/x"));
        assert!(!fetched(some, "refs/heads/mainline"));
        assert!(!fetched("", "refs/heads/main"));
    }

    #[test]
    fn refspecs_default_and_narrowed() {
        crate::gitx::testutil::isolate();
        assert_eq!(
            refspecs(&[]).unwrap(),
            ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"]
        );
        let pats = ["main".to_owned(), "release/*".to_owned()];
        assert_eq!(
            refspecs(&pats).unwrap(),
            [
                "+refs/heads/main:refs/heads/main",
                "+refs/heads/release/*:refs/heads/release/*",
                "+refs/tags/*:refs/tags/*"
            ]
        );
        for bad in ["", "a:b", "a b", "*/*", "x^", "..", "a..b"] {
            assert!(refspecs(&[bad.to_owned()]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn at_rejects_paths_outside_stores() {
        let dir = crate::gitx::testutil::TestDir::new();
        let p = dir.path().join("x.git");
        fs::create_dir(&p).unwrap();
        assert!(Store::at(&p).is_err());
        let home = dir.path().join("home");
        let id = RepoId::parse("github.com-org-api").unwrap();
        let store = Store::new(&Paths::new(&home), &id);
        fs::create_dir_all(store.path()).unwrap();
        assert_eq!(Store::at(store.path()).unwrap(), store);
    }
}
