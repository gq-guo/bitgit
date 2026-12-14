//! Event log behind `bitgit status --metrics`.
//!
//! Events are appended to `<BITGIT_HOME>/logs/events.jsonl`, one JSON object
//! per line, e.g.
//!
//! ```text
//! {"ts":"2026-01-01T00:00:01.123+00:00","repo":"github.com-org-api","event":"run","ms":812,"path":"cow"}
//! ```
//!
//! Rules: recording never fails a command and never writes anything but the
//! log file (in particular not stdout, the git protocol channel of
//! `bitgit upload-pack`). Each event is one `write` of one whole line to a
//! file opened with `O_APPEND`, so concurrent processes cannot interleave
//! lines. Events carry no URLs, credentials or file contents.
//!
//! Past [`MAX_BYTES`] the log is renamed to `events.jsonl.1` (replacing the
//! previous one) and a new one starts; readers read both.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Local};
use serde::{Deserialize, Serialize};

use crate::paths::Paths;
use crate::repoid::RepoId;

pub const FILE_NAME: &str = "events.jsonl";

/// Size past which the log is rotated: it then keeps 10 to 20 MB, months
/// of events for a busy machine.
pub const MAX_BYTES: u64 = 10 * 1024 * 1024;

/// One line of the event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub ts: DateTime<FixedOffset>,
    pub repo: RepoId,
    #[serde(flatten)]
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Kind {
    /// `bitgit run` assembled one repo of a task (reused `ready` repos are
    /// not recorded, nor are failures).
    Run { ms: u64, path: RunPath },
    /// The Store fetched from the remote (creation or refresh).
    Fetch {
        ms: u64,
        ok: bool,
        /// Growth of `<store>/objects` in bytes; see [`dir_bytes`] for the error.
        bytes: u64,
        /// The fetch that created the Store.
        initial: bool,
    },
    /// One `bitgit upload-pack` call (a transparent fetch by an agent).
    UploadPack { result: UploadPackResult },
    /// `done` refused to delete a task because this repo would lose work.
    DoneBlocked { task: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunPath {
    /// Copy-on-write from the template.
    Cow,
    /// `clone --local` from the Store.
    Fallback,
}

/// What the Store refresh of an `upload-pack` call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UploadPackResult {
    /// Within the TTL: no network.
    Fresh,
    /// Another process fetched while this one waited: no network.
    Joined,
    /// This call fetched from the remote.
    Fetched,
    /// The fetch failed; existing data was served.
    Stale,
    /// The refresh failed outright.
    Error,
}

impl UploadPackResult {
    /// No remote fetch was needed (a TTL hit).
    pub fn ttl_hit(self) -> bool {
        matches!(self, Self::Fresh | Self::Joined)
    }
}

/// `<BITGIT_HOME>/logs/events.jsonl`.
pub fn file(paths: &Paths) -> PathBuf {
    paths.logs_dir().join(FILE_NAME)
}

/// Appends an event, timestamped now. Errors are ignored on purpose.
pub fn record(paths: &Paths, repo: &RepoId, kind: Kind) {
    let event = Event {
        ts: Local::now().fixed_offset(),
        repo: repo.clone(),
        kind,
    };
    let _ = append(&file(paths), &event, MAX_BYTES);
}

fn append(file: &Path, event: &Event, max: u64) -> io::Result<()> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    // One write(2) of the whole line on an O_APPEND descriptor: the kernel
    // positions and writes it atomically, so lines of concurrent writers
    // never interleave (lines are a few hundred bytes at most).
    let mut f = OpenOptions::new().create(true).append(true).open(file)?;
    if f.write(&line)? != line.len() {
        return Err(io::Error::other("short write"));
    }
    if f.metadata()?.len() > max {
        rotate(file, max)?;
    }
    Ok(())
}

/// `events.jsonl.1`
pub fn rotated(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// Renames a log past `max` to [`rotated`]. One rotator at a time, and
/// it checks the size again: a second process that saw the same large
/// file must not rotate the fresh one over it. Writers that opened the old
/// file finish their line there; it is read too.
fn rotate(file: &Path, max: u64) -> io::Result<()> {
    let lock = rotated(file).with_extension("lock");
    let Ok(Some(_held)) = crate::lock::Lock::try_acquire(&lock, crate::lock::Mode::Exclusive)
    else {
        return Ok(()); // someone else is rotating it
    };
    if fs::metadata(file)?.len() > max {
        fs::rename(file, rotated(file))?;
    }
    Ok(())
}

/// [`read`] of the rotated log, then the current one.
pub fn read_all(file: &Path) -> io::Result<(Vec<Event>, usize)> {
    let (mut events, mut skipped) = read(&rotated(file))?;
    let (newer, more) = read(file)?;
    events.extend(newer);
    skipped += more;
    Ok((events, skipped))
}

/// Reads the event log. A missing file is empty; unparsable lines (e.g. a
/// newer event type, or a torn line after a crash) are skipped and counted.
pub fn read(file: &Path) -> io::Result<(Vec<Event>, usize)> {
    let text = match fs::read(file) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(e) => return Err(e),
    };
    let mut events = Vec::new();
    let mut skipped = 0;
    for line in text.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        match serde_json::from_slice(line) {
            Ok(e) => events.push(e),
            Err(_) => skipped += 1,
        }
    }
    Ok((events, skipped))
}

/// Nearest-rank percentile (`p` in 0..=100) of unsorted values.
pub fn percentile(values: &[u64], p: u32) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let mut v = values.to_vec();
    v.sort_unstable();
    let rank = (u64::from(p) * v.len() as u64).div_ceil(100).max(1);
    Some(v[rank as usize - 1])
}

/// Milliseconds, saturating.
pub fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Apparent size of a tree: the sum of `st_size` of every entry under
/// `path` (not following symlinks; a missing path is 0). A file with
/// several hard links counts once across every call sharing `seen`.
///
/// This is what `stat` shows, not disk usage: APFS / reflink clones share
/// blocks without any trace in `stat`, so a copy-on-write task clone looks
/// as big as the template it was cloned from.
pub fn dir_bytes(path: &Path, seen: &mut HashSet<(u64, u64)>) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.nlink() > 1 && !meta.is_dir() && !seen.insert((meta.dev(), meta.ino())) {
        return 0;
    }
    let mut total = if meta.is_dir() { 0 } else { meta.len() };
    if meta.is_dir() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            total += dir_bytes(&entry.path(), seen);
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitx::testutil::TestDir;

    #[test]
    fn events_round_trip_and_bad_lines_are_skipped() {
        let dir = TestDir::new();
        let paths = Paths::new(dir.path());
        let id = RepoId::parse("github.com-org-api").unwrap();
        record(
            &paths,
            &id,
            Kind::UploadPack {
                result: UploadPackResult::Fresh,
            },
        );
        let mut f = OpenOptions::new().append(true).open(file(&paths)).unwrap();
        f.write_all(b"{\"torn\":\n{\"ts\":\"x\"}\n").unwrap();
        record(
            &paths,
            &id,
            Kind::Run {
                ms: 5,
                path: RunPath::Cow,
            },
        );

        let (events, skipped) = read(&file(&paths)).unwrap();
        assert_eq!(skipped, 2);
        let kinds: Vec<&Kind> = events.iter().map(|e| &e.kind).collect();
        assert_eq!(
            kinds,
            [
                &Kind::UploadPack {
                    result: UploadPackResult::Fresh
                },
                &Kind::Run {
                    ms: 5,
                    path: RunPath::Cow
                }
            ]
        );
        let line = fs::read_to_string(file(&paths)).unwrap();
        assert!(line.starts_with("{\"ts\":"), "{line}");
        assert!(line.contains("\"repo\":\"github.com-org-api\",\"event\":\"upload_pack\""));
    }

    fn run_event(id: &RepoId, ms: u64) -> Event {
        Event {
            ts: Local::now().fixed_offset(),
            repo: id.clone(),
            kind: Kind::Run {
                ms,
                path: RunPath::Cow,
            },
        }
    }

    fn run_ms(events: &[Event]) -> Vec<u64> {
        events
            .iter()
            .map(|e| match e.kind {
                Kind::Run { ms, .. } => ms,
                _ => unreachable!(),
            })
            .collect()
    }

    /// Appends events numbered from `from` until a write rotates the log;
    /// returns the number after the last one written. A write past the size
    /// may find the rotation lock busy and leave it to a later write: a
    /// child that another thread is forking holds a copy of the lock's
    /// descriptor until it execs.
    fn append_until_rotated(log: &Path, id: &RepoId, from: u64, max: u64) -> u64 {
        for ms in from..from + 100 {
            append(log, &run_event(id, ms), max).unwrap();
            if !log.exists() {
                return ms + 1;
            }
        }
        panic!("the log never rotated");
    }

    #[test]
    fn the_log_rotates_past_its_size_and_both_parts_are_read() {
        let dir = TestDir::new();
        let log = dir.path().join("logs").join(FILE_NAME);
        let id = RepoId::parse("github.com-org-api").unwrap();
        let line = serde_json::to_vec(&run_event(&id, 0)).unwrap().len() as u64 + 1;
        let max = 3 * line;
        // Rotates on a write that takes it past three lines (the fourth,
        // unless the lock was busy then).
        let n = append_until_rotated(&log, &id, 0, max);
        assert!(n >= 4, "rotated at {n} lines");
        assert_eq!(
            run_ms(&read(&rotated(&log)).unwrap().0),
            (0..n).collect::<Vec<_>>()
        );
        append(&log, &run_event(&id, n), max).unwrap();
        let (all, skipped) = read_all(&log).unwrap();
        assert_eq!((run_ms(&all), skipped), ((0..=n).collect(), 0));
        // The next rotation replaces the older part.
        let m = append_until_rotated(&log, &id, n + 1, max);
        assert_eq!(
            run_ms(&read_all(&log).unwrap().0),
            (n..m).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_rotation_skipped_while_the_lock_is_held_happens_on_a_later_write() {
        let dir = TestDir::new();
        let log = dir.path().join("logs").join(FILE_NAME);
        let id = RepoId::parse("github.com-org-api").unwrap();
        let line = serde_json::to_vec(&run_event(&id, 0)).unwrap().len() as u64 + 1;
        let held = crate::lock::Lock::try_acquire(
            rotated(&log).with_extension("lock"),
            crate::lock::Mode::Exclusive,
        )
        .unwrap()
        .unwrap();
        for ms in 0..5 {
            append(&log, &run_event(&id, ms), 3 * line).unwrap();
        }
        assert_eq!(read(&log).unwrap().0.len(), 5, "rotated under a held lock");
        drop(held);
        // A write after the release rotates (a later one if a forked child
        // still holds a copy of the lock now).
        let m = append_until_rotated(&log, &id, 5, 3 * line);
        assert_eq!(
            run_ms(&read(&rotated(&log)).unwrap().0),
            (0..m).collect::<Vec<_>>()
        );
    }

    #[test]
    fn missing_file_reads_as_empty() {
        let dir = TestDir::new();
        assert_eq!(read(&dir.path().join("nope")).unwrap(), (Vec::new(), 0));
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        assert_eq!(percentile(&[], 50), None);
        assert_eq!(percentile(&[7], 95), Some(7));
        let v: Vec<u64> = (1..=20).rev().collect();
        assert_eq!(percentile(&v, 50), Some(10));
        assert_eq!(percentile(&v, 95), Some(19));
        assert_eq!(percentile(&v, 100), Some(20));
    }

    #[test]
    fn hard_links_are_counted_once() {
        let dir = TestDir::new();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("sub/f"), vec![0u8; 1000]).unwrap();
        fs::write(a.join("g"), vec![0u8; 10]).unwrap();
        fs::hard_link(a.join("sub/f"), b.join("f")).unwrap();
        fs::write(b.join("h"), vec![0u8; 3]).unwrap();

        let mut seen = HashSet::new();
        assert_eq!(dir_bytes(&a, &mut seen), 1010);
        assert_eq!(dir_bytes(&b, &mut seen), 3, "f was counted under a");
        assert_eq!(dir_bytes(&dir.path().join("missing"), &mut seen), 0);
    }
}
