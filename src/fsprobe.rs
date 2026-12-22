//! Filesystem probes: same-volume check and copy-on-write support.
//!
//! - [`check_same_volume`]: `BITGIT_HOME` and the project must share a device,
//!   otherwise hard links and copy-on-write silently degrade to full copies.
//! - [`cow_supported`]: tries a real clone of a temp file on the target volume
//!   and caches the answer per device in `<BITGIT_HOME>/fsprobe.json`.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::paths::Paths;

/// File name of the probe cache under `BITGIT_HOME`.
pub const STATE_FILE: &str = "fsprobe.json";

/// Device id of `path`, or of its nearest existing ancestor (so a
/// `BITGIT_HOME` that does not exist yet is judged by where it will live).
pub fn device_of(path: &Path) -> io::Result<u64> {
    let mut p = path;
    loop {
        match std::fs::metadata(p) {
            Ok(m) => return Ok(m.dev()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => match p.parent() {
                Some(parent) => p = parent,
                None => return Err(e),
            },
            Err(e) => return Err(e),
        }
    }
}

/// Fails unless `home` (`BITGIT_HOME`) and `project` are on the same device.
/// No fallback to full copies, by design. Both paths should be absolute.
pub fn check_same_volume(home: &Path, project: &Path) -> Result<()> {
    check_same_volume_with(home, project, device_of)
}

/// [`check_same_volume`] with an injectable "device of path" function.
pub fn check_same_volume_with(
    home: &Path,
    project: &Path,
    dev: impl Fn(&Path) -> io::Result<u64>,
) -> Result<()> {
    let stat = |p: &Path| dev(p).with_context(|| format!("cannot stat {}", p.display()));
    let (home_dev, project_dev) = (stat(home)?, stat(project)?);
    if home_dev == project_dev {
        return Ok(());
    }
    let home_mount = mount_point(home, home_dev, &dev);
    let project_mount = mount_point(project, project_dev, &dev);
    Err(Error::new(
        format!(
            "BITGIT_HOME {} (volume {}, device {home_dev}) and project {} (volume {}, device {project_dev}) are on different volumes",
            home.display(),
            home_mount.display(),
            project.display(),
            project_mount.display(),
        ),
        format!(
            "export BITGIT_HOME={}",
            shell_quote(&project_mount.join(".bitgit"))
        ),
    )
    .with_detail(
        "hard links and copy-on-write only work within one volume; bitgit does not fall back to full copies, which would put a whole copy of each repository in every task",
    ))
}

/// The highest ancestor of `path` still on device `id`, i.e. its mount point.
fn mount_point(path: &Path, id: u64, dev: &impl Fn(&Path) -> io::Result<u64>) -> PathBuf {
    path.ancestors()
        .take_while(|p| !p.as_os_str().is_empty() && dev(p).ok() == Some(id))
        .last()
        .unwrap_or(path)
        .to_owned()
}

fn shell_quote(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

/// One cached probe result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProbe {
    pub cow: bool,
    /// Seconds since the Unix epoch.
    pub probed_at: u64,
    /// Directory the probe ran in, for `bitgit doctor`.
    pub probed_in: PathBuf,
}

/// Content of [`STATE_FILE`]: probe results keyed by device id (as a string).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ProbeState {
    #[serde(default)]
    pub devices: BTreeMap<String, DeviceProbe>,
}

/// Path of the probe cache: `<BITGIT_HOME>/fsprobe.json`.
pub fn state_file(paths: &Paths) -> PathBuf {
    paths.home().join(STATE_FILE)
}

/// Whether the volume holding `dir` (an existing directory) supports
/// copy-on-write clones. Uses the per-device cache unless `force`, in which
/// case it re-probes and overwrites the cached entry.
///
/// shortcut: keyed by device id, which can be reused by another volume after
/// a remount or reboot; `force` (e.g. from `bitgit doctor`) fixes it.
pub fn cow_supported(paths: &Paths, dir: &Path, force: bool) -> Result<bool> {
    let key = device_of(dir)
        .with_context(|| format!("cannot stat {}", dir.display()))?
        .to_string();
    let file = state_file(paths);
    let mut state = read_state(&file);
    if !force && let Some(hit) = state.devices.get(&key) {
        return Ok(hit.cow);
    }
    let cow = probe_cow(dir)
        .with_context(|| format!("copy-on-write probe failed in {}", dir.display()))?;
    let probed_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    state.devices.insert(
        key,
        DeviceProbe {
            cow,
            probed_at,
            probed_in: dir.to_owned(),
        },
    );
    write_state(&file, &state).with_context(|| format!("cannot write {}", file.display()))?;
    Ok(cow)
}

/// Reads the cache; a missing or unreadable file is an empty cache (it is
/// only a cache: the worst case is one extra probe).
pub fn read_state(file: &Path) -> ProbeState {
    std::fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

// shortcut: concurrent first probes on two devices can lose one entry
// (last rename wins); it is just probed again next time.
fn write_state(file: &Path, state: &ProbeState) -> anyhow::Result<()> {
    let dir = file.parent().context("state file has no parent")?;
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut tmp, state)?;
    tmp.persist(file)?;
    Ok(())
}

/// Actually clones a temp file inside `dir` and reports whether the
/// filesystem did a copy-on-write clone. No caching.
pub fn probe_cow(dir: &Path) -> io::Result<bool> {
    let tmp = tempfile::Builder::new()
        .prefix(".bitgit-cowprobe-")
        .tempdir_in(dir)?;
    let src = tmp.path().join("src");
    std::fs::write(&src, b"bitgit copy-on-write probe\n")?;
    let res = clone_file(&src, &tmp.path().join("dst"));
    tmp.close()?;
    res
}

/// macOS: call clonefile(2) directly, because `cp -c` silently falls back
/// to a full copy when cloning is unsupported.
#[cfg(target_os = "macos")]
fn clone_file(src: &Path, dst: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other);
    let (s, d) = (c(src)?, c(dst)?);
    // SAFETY: both are valid NUL-terminated paths that outlive the call.
    if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EXDEV) => Ok(false),
        _ => Err(err),
    }
}

/// Linux: `cp --reflink=always` fails (rather than copying) when the
/// filesystem cannot reflink.
#[cfg(not(target_os = "macos"))]
fn clone_file(src: &Path, dst: &Path) -> io::Result<bool> {
    let status = std::process::Command::new("cp")
        .arg("--reflink=always")
        .arg(src)
        .arg(dst)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    Ok(status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitx::testutil::TestDir;

    #[test]
    fn same_volume_passes() {
        let tmp = TestDir::new();
        let home = tmp.path().join("not-created-yet/.bitgit");
        let project = tmp.path().join("proj");
        std::fs::create_dir(&project).unwrap();
        check_same_volume(&home, &project).unwrap();
    }

    #[test]
    fn different_volumes_fail_with_both_volumes_and_hint() {
        let fake = |p: &Path| -> io::Result<u64> {
            Ok(if p.starts_with("/Volumes/Code") { 7 } else { 3 })
        };
        let err = check_same_volume_with(
            Path::new("/Users/x/.bitgit"),
            Path::new("/Volumes/Code/work/proj-a"),
            fake,
        )
        .unwrap_err();
        assert_eq!(
            err.reason,
            "BITGIT_HOME /Users/x/.bitgit (volume /, device 3) and project \
             /Volumes/Code/work/proj-a (volume /Volumes/Code, device 7) are on different volumes"
        );
        assert_eq!(err.hint, "export BITGIT_HOME='/Volumes/Code/.bitgit'");
        assert!(
            err.detail
                .unwrap()
                .contains("does not fall back to full copies")
        );
    }

    #[test]
    fn stat_failure_is_an_error() {
        let fail = |_: &Path| -> io::Result<u64> { Err(io::Error::other("boom")) };
        let err = check_same_volume_with(Path::new("/a"), Path::new("/b"), fail).unwrap_err();
        assert!(err.reason.contains("cannot stat /a"), "{}", err.reason);
    }

    #[test]
    fn quote_survives_single_quotes() {
        assert_eq!(shell_quote(Path::new("/it's")), r"'/it'\''s'");
    }

    #[test]
    fn probe_is_cached_per_device_and_can_be_forced() {
        let tmp = TestDir::new();
        let paths = Paths::new(tmp.path().join("home"));
        let real = cow_supported(&paths, tmp.path(), false).unwrap();
        // Same switch as tests/support's expect_cow: CI on APFS or btrfs must not see "no".
        if std::env::var_os("BITGIT_TEST_EXPECT_COW").is_some_and(|v| v == "1") {
            assert!(
                real,
                "BITGIT_TEST_EXPECT_COW=1 but the copy-on-write probe says no"
            );
        }
        let file = state_file(&paths);
        let mut state = read_state(&file);
        let key = device_of(tmp.path()).unwrap().to_string();
        assert_eq!(state.devices[&key].cow, real);
        assert_eq!(state.devices[&key].probed_in, tmp.path());

        // Tamper with the cache: a non-forced call must trust it ...
        state.devices.get_mut(&key).unwrap().cow = !real;
        write_state(&file, &state).unwrap();
        assert_eq!(cow_supported(&paths, tmp.path(), false).unwrap(), !real);
        // ... and a forced call must re-probe and fix it.
        assert_eq!(cow_supported(&paths, tmp.path(), true).unwrap(), real);
        assert_eq!(read_state(&file).devices[&key].cow, real);
        // The probe leaves nothing behind.
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("cowprobe"))
            .collect();
        assert!(leftovers.is_empty());
    }
}
