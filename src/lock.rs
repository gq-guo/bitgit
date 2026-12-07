//! flock-based file locks: shared / exclusive, with a timeout
//! and a record of holder PID and time for diagnostics.
//!
//! The kernel releases a lock when its holder exits, however it exits, so a
//! crashed bitgit never leaves a lock behind; at most it leaves a stale
//! holder record, which [`holders`] filters out by checking the PID.
//!
//! Holder records are lines `<pid> <shared|exclusive> <unix-seconds>` in the
//! lock file itself. An exclusive holder truncates the file and writes its
//! line, and truncates again on release. Shared holders append a line and
//! cannot remove it on release, so for shared holders the record is
//! best-effort: a live process may be listed after it released the lock.

use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Shared,
    Exclusive,
}

/// A held lock. Released when dropped (or when the process exits).
#[derive(Debug)]
pub struct Lock {
    file: File,
    path: PathBuf,
    mode: Mode,
}

/// A recorded lock holder whose process is still alive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub mode: Mode,
    /// When the lock was acquired, in seconds since the Unix epoch.
    pub since_unix: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("timed out after {waited:?} waiting for {mode} lock on {}{}", path.display(), describe(holders))]
    Timeout {
        path: PathBuf,
        mode: Mode,
        waited: Duration,
        holders: Vec<Holder>,
    },
    #[error("lock {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl Lock {
    /// Blocks until the lock is acquired or `timeout` elapses. Creates the
    /// lock file and its parent directory if needed.
    pub fn acquire(
        path: impl AsRef<Path>,
        mode: Mode,
        timeout: Duration,
    ) -> Result<Lock, LockError> {
        let path = path.as_ref();
        let start = Instant::now();
        let mut backoff = Duration::from_millis(5);
        loop {
            if let Some(lock) = Lock::try_acquire(path, mode)? {
                return Ok(lock);
            }
            let waited = start.elapsed();
            if waited >= timeout {
                return Err(LockError::Timeout {
                    path: path.to_owned(),
                    mode,
                    waited,
                    holders: holders(path).unwrap_or_default(),
                });
            }
            std::thread::sleep(backoff.min(timeout - waited));
            backoff = (backoff * 2).min(Duration::from_millis(100));
        }
    }

    /// Acquires the lock if it is free right now; `Ok(None)` if it is held.
    pub fn try_acquire(path: impl AsRef<Path>, mode: Mode) -> Result<Option<Lock>, LockError> {
        let path = path.as_ref();
        let io_err = |source| LockError::Io {
            path: path.to_owned(),
            source,
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io_err)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)
            .map_err(io_err)?;
        let res = match mode {
            Mode::Shared => file.try_lock_shared(),
            Mode::Exclusive => file.try_lock(),
        };
        match res {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(io_err(e)),
        }
        let mut lock = Lock {
            file,
            path: path.to_owned(),
            mode,
        };
        lock.record().map_err(io_err)?;
        Ok(Some(lock))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    fn record(&mut self) -> std::io::Result<()> {
        if self.mode == Mode::Exclusive {
            self.file.set_len(0)?;
        }
        let line = format!("{} {} {}\n", std::process::id(), self.mode, now_unix());
        // O_APPEND: one small write lands whole even with concurrent shared holders.
        self.file.write_all(line.as_bytes())
    }
}

/// For handing the lock to a child process (`taskclone::remove`).
impl std::os::fd::AsRawFd for Lock {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.file.as_raw_fd()
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if self.mode == Mode::Exclusive {
            let _ = self.file.set_len(0);
        }
        // Closing the file releases the flock.
    }
}

/// Holder records of `path` whose processes are still alive. A missing
/// lock file means no holders.
pub fn holders(path: impl AsRef<Path>) -> std::io::Result<Vec<Holder>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(text
        .lines()
        .filter_map(parse_record)
        .filter(|h| pid_alive(h.pid))
        .collect())
}

fn parse_record(line: &str) -> Option<Holder> {
    let mut it = line.split_whitespace();
    let pid = it.next()?.parse().ok()?;
    let mode = match it.next()? {
        "shared" => Mode::Shared,
        "exclusive" => Mode::Exclusive,
        _ => return None,
    };
    let since_unix = it.next()?.parse().ok()?;
    Some(Holder {
        pid,
        mode,
        since_unix,
    })
}

fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks for existence and permission.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn describe(holders: &[Holder]) -> String {
    if holders.is_empty() {
        return String::new();
    }
    let now = now_unix();
    let list: Vec<String> = holders
        .iter()
        .map(|h| {
            format!(
                "pid {} ({}, {}s ago)",
                h.pid,
                h.mode,
                now.saturating_sub(h.since_unix)
            )
        })
        .collect();
    format!("; held by {}", list.join(", "))
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Mode::Shared => "shared",
            Mode::Exclusive => "exclusive",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitx::testutil::{self, TestDir};
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    const CHILD_PATH: &str = "BITGIT_TEST_LOCK_PATH";
    const CHILD_MODE: &str = "BITGIT_TEST_LOCK_MODE";
    const READY: &str = "BITGIT-TEST-LOCKED";

    /// Not a real test: the body of the child process used below. It takes
    /// the lock, announces it on stdout, then holds it until killed.
    #[test]
    #[ignore = "helper process for cross-process lock tests"]
    fn child_lock_holder() {
        let Ok(path) = std::env::var(CHILD_PATH) else {
            return;
        };
        let mode = match std::env::var(CHILD_MODE).as_deref() {
            Ok("shared") => Mode::Shared,
            _ => Mode::Exclusive,
        };
        let _lock = Lock::acquire(&path, mode, Duration::from_secs(10)).unwrap();
        println!("{READY}");
        std::io::stdout().flush().unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    /// Starts the child holding `path` in `mode`; returns once it holds it.
    fn spawn_holder(path: &Path, mode: Mode) -> Child {
        testutil::isolate();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lock::tests::child_lock_holder",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_PATH, path)
            .env(CHILD_MODE, mode.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        // The harness may print "test <name> ... " on the same line first.
        let ready = stdout.lines().any(|l| l.is_ok_and(|l| l.contains(READY)));
        if !ready {
            let _ = child.wait();
            panic!("child exited before taking the lock");
        }
        child
    }

    fn kill(mut child: Child) {
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn in_process_modes() {
        let tmp = TestDir::new();
        let path = tmp.path().join("locks/a.lock");
        let ex = Lock::try_acquire(&path, Mode::Exclusive).unwrap().unwrap();
        assert!(Lock::try_acquire(&path, Mode::Exclusive).unwrap().is_none());
        assert!(Lock::try_acquire(&path, Mode::Shared).unwrap().is_none());
        drop(ex);

        // After a release, a child forked by another test thread may hold
        // the lock fd until it execs: wait briefly, as callers do.
        let wait = Duration::from_secs(10);
        let s1 = Lock::acquire(&path, Mode::Shared, wait).unwrap();
        let s2 = Lock::acquire(&path, Mode::Shared, wait).unwrap();
        assert!(Lock::try_acquire(&path, Mode::Exclusive).unwrap().is_none());
        drop((s1, s2));
        Lock::acquire(&path, Mode::Exclusive, wait).unwrap();
    }

    #[test]
    fn exclusive_records_holder_and_clears_on_release() {
        let tmp = TestDir::new();
        let path = tmp.path().join("x.lock");
        let lock = Lock::acquire(&path, Mode::Exclusive, Duration::ZERO).unwrap();
        let hs = holders(&path).unwrap();
        assert_eq!(hs.len(), 1);
        assert_eq!(hs[0].pid, std::process::id());
        assert_eq!(hs[0].mode, Mode::Exclusive);
        assert!(now_unix() - hs[0].since_unix < 60);
        drop(lock);
        assert!(holders(&path).unwrap().is_empty());
        assert!(holders(tmp.path().join("missing.lock")).unwrap().is_empty());
    }

    #[test]
    fn records_of_dead_processes_are_ignored() {
        let tmp = TestDir::new();
        let path = tmp.path().join("x.lock");
        std::fs::write(&path, "999999999 exclusive 1\ngarbage\n").unwrap();
        assert!(holders(&path).unwrap().is_empty());
    }

    #[test]
    fn cross_process_exclusive_then_released_on_exit() {
        let tmp = TestDir::new();
        let path = tmp.path().join("store-x.lock");
        let child = spawn_holder(&path, Mode::Exclusive);

        assert!(Lock::try_acquire(&path, Mode::Exclusive).unwrap().is_none());
        assert!(Lock::try_acquire(&path, Mode::Shared).unwrap().is_none());
        let err = Lock::acquire(&path, Mode::Exclusive, Duration::from_millis(150)).unwrap_err();
        match &err {
            LockError::Timeout { holders, .. } => {
                assert_eq!(holders.len(), 1, "{err}");
                assert_eq!(holders[0].pid, child.id());
                assert_eq!(holders[0].mode, Mode::Exclusive);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(
            err.to_string().contains(&format!("pid {}", child.id())),
            "{err}"
        );

        // SIGKILL: no destructor runs, the kernel still drops the flock.
        kill(child);
        let lock = Lock::acquire(&path, Mode::Exclusive, Duration::from_secs(5)).unwrap();
        // The dead child's stale record was replaced by ours.
        let hs = holders(&path).unwrap();
        assert_eq!(hs.len(), 1);
        assert_eq!(hs[0].pid, std::process::id());
        drop(lock);
    }

    #[test]
    fn cross_process_shared_allows_shared_only() {
        let tmp = TestDir::new();
        let path = tmp.path().join("template-x.lock");
        let child = spawn_holder(&path, Mode::Shared);

        let shared = Lock::acquire(&path, Mode::Shared, Duration::from_secs(1)).unwrap();
        assert!(Lock::try_acquire(&path, Mode::Exclusive).unwrap().is_none());
        drop(shared);
        assert!(Lock::try_acquire(&path, Mode::Exclusive).unwrap().is_none());
        let pids: Vec<u32> = holders(&path).unwrap().iter().map(|h| h.pid).collect();
        assert!(pids.contains(&child.id()), "{pids:?}");

        kill(child);
        assert!(Lock::acquire(&path, Mode::Exclusive, Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn waiter_gets_lock_when_holder_exits() {
        let tmp = TestDir::new();
        let path = tmp.path().join("w.lock");
        let child = spawn_holder(&path, Mode::Exclusive);
        let pid = child.id();
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            kill(child);
        });
        let start = Instant::now();
        let lock = Lock::acquire(&path, Mode::Exclusive, Duration::from_secs(10)).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(150));
        killer.join().unwrap();
        assert!(!holders(&path).unwrap().iter().any(|h| h.pid == pid));
        drop(lock);
    }
}
