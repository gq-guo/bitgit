//! Task manifest bitgit-task.json.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use bitgit::gitx::testutil::TestDir;
use bitgit::lock::Lock;
use bitgit::lock::Mode;
use bitgit::manifest::{
    CloneMode, FILE_NAME, ManifestError, RepoEntry, RepoState, Task, TaskId, TaskManifest,
    TaskState, write_atomic,
};
use bitgit::paths::Paths;
use bitgit::repoid::RepoId;

/// A complete sample manifest.
const EXAMPLE: &str = r#"{
  "version": 2,
  "task": "PROJ-123",
  "project": "/Users/x/Work/proj-a",
  "created_at": "2026-01-01T00:00:00Z",
  "state": "active",
  "repos": [
    {
      "name": "api",
      "id": "github.com-org-api",
      "url": "git@github.com:org/api.git",
      "path": "/Users/x/Work/proj-a/.agents/PROJ-123/api",
      "base_sha": "a1b2c3...",
      "branch": "agent/PROJ-123",
      "sparse": ["src/server"],
      "mode": "cow",
      "state": "ready"
    }
  ]
}"#;

fn parse(text: &str) -> Result<TaskManifest, ManifestError> {
    TaskManifest::parse(text, Path::new("bitgit-task.json"))
}

fn entry(task: &Task, name: &str) -> RepoEntry {
    RepoEntry {
        name: name.into(),
        id: RepoId::parse(&format!("github.com-org-{name}")).unwrap(),
        url: format!("git@github.com:org/{name}.git"),
        path: task.dir().join(name),
        base_sha: None,
        branch: format!("agent/{}", task.id()),
        base_ref: None,
        continues: None,
        sparse: vec![],
        mode: None,
        state: RepoState::Pending,
    }
}

fn setup(names: &[&str]) -> (TestDir, Task) {
    let tmp = TestDir::new();
    let project = tmp.path().join("proj");
    fs::create_dir_all(&project).unwrap();
    let task = Task::new(
        &Paths::new(tmp.path().join("home")),
        &project,
        TaskId::parse("PROJ-123").unwrap(),
    );
    let mut m = TaskManifest::new(task.id().clone(), &project);
    m.repos = names.iter().map(|n| entry(&task, n)).collect();
    task.save(&m).unwrap();
    (tmp, task)
}

#[test]
fn design_example_parses() {
    let m = parse(EXAMPLE).unwrap();
    assert_eq!(m.version, 2);
    assert_eq!(m.task.as_str(), "PROJ-123");
    assert_eq!(m.project, Path::new("/Users/x/Work/proj-a"));
    assert_eq!(m.created_at.to_rfc3339(), "2026-01-01T00:00:00+00:00");
    assert_eq!(m.state, TaskState::Active);
    let api = m.repo("api").unwrap();
    assert_eq!(api.id.as_str(), "github.com-org-api");
    assert_eq!(api.base_sha.as_deref(), Some("a1b2c3..."));
    assert_eq!(api.sparse, ["src/server"]);
    assert_eq!(api.mode, Some(CloneMode::Cow));
    assert_eq!(api.state, RepoState::Ready);

    // Serializing back yields the same document.
    let back: serde_json::Value = serde_json::to_value(&m).unwrap();
    let orig: serde_json::Value = serde_json::from_str(EXAMPLE).unwrap();
    assert_eq!(back, orig);
}

#[test]
fn task_ref_and_base_ref_are_optional_and_round_trip() {
    let m = parse(EXAMPLE).unwrap();
    assert_eq!(m.git_ref, None);
    assert_eq!(m.repo("api").unwrap().base_ref, None);
    let text = EXAMPLE
        .replace(
            "\"state\": \"active\",",
            "\"state\": \"active\",\n  \"ref\": \"testing\",",
        )
        .replace(
            "\"branch\": \"agent/PROJ-123\",",
            "\"branch\": \"feat/proj-123-x\",\n      \"base_ref\": \"staging\",",
        );
    let m = parse(&text).unwrap();
    assert_eq!(m.git_ref.as_deref(), Some("testing"));
    let api = m.repo("api").unwrap();
    assert_eq!(api.base_ref.as_deref(), Some("staging"));
    assert_eq!(api.branch, "feat/proj-123-x");
    let back: serde_json::Value = serde_json::to_value(&m).unwrap();
    assert_eq!(
        back,
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    );
}

#[test]
fn hardlink_mode_and_pending_nulls() {
    let text = EXAMPLE
        .replace("\"cow\"", "\"hardlink\"")
        .replace("\"ready\"", "\"pending\"");
    let m = parse(&text).unwrap();
    assert_eq!(m.repos[0].mode, Some(CloneMode::Hardlink));
    assert_eq!(m.repos[0].state, RepoState::Pending);
    let text = text
        .replace("\"a1b2c3...\"", "null")
        .replace("\"hardlink\"", "null");
    let m = parse(&text).unwrap();
    assert_eq!((m.repos[0].base_sha.clone(), m.repos[0].mode), (None, None));
}

#[test]
fn newer_version_is_a_clear_error() {
    let text = EXAMPLE.replace("\"version\": 2", "\"version\": 3");
    let e = parse(&text).unwrap_err();
    assert!(matches!(e, ManifestError::TooNew { found: 3, .. }), "{e:?}");
    assert!(e.to_string().contains("upgrade bitgit"), "{e}");

    // A newer version is reported even if the rest of the shape changed.
    let e = parse(r#"{"version": 9, "whatever": true}"#).unwrap_err();
    assert!(matches!(e, ManifestError::TooNew { found: 9, .. }), "{e:?}");
}

#[test]
fn missing_fields_are_clear_errors() {
    for field in ["version", "task", "project", "created_at", "state", "repos"] {
        let mut v: serde_json::Value = serde_json::from_str(EXAMPLE).unwrap();
        v.as_object_mut().unwrap().remove(field);
        let e = parse(&v.to_string()).unwrap_err().to_string();
        assert!(
            e.contains(&format!("missing field `{field}`")),
            "{field}: {e}"
        );
    }
    for field in [
        "name", "id", "url", "path", "base_sha", "branch", "sparse", "mode", "state",
    ] {
        let mut v: serde_json::Value = serde_json::from_str(EXAMPLE).unwrap();
        v["repos"][0].as_object_mut().unwrap().remove(field);
        let e = parse(&v.to_string()).unwrap_err().to_string();
        assert!(
            e.contains(&format!("missing field `{field}`")),
            "repos[0].{field}: {e}"
        );
    }
}

#[test]
fn bad_values_rejected() {
    for (from, to) in [
        ("\"PROJ-123\",", "\"../x\","),
        ("\"name\": \"api\"", "\"name\": \"../api\""),
        ("\"cow\"", "\"copy\""),
        ("\"state\": \"ready\"", "\"state\": \"done\""),
        ("\"version\": 2", "\"version\": 1"),
    ] {
        let text = EXAMPLE.replacen(from, to, 1);
        assert_ne!(text, EXAMPLE, "{from}");
        assert!(parse(&text).is_err(), "{from} -> {to}");
    }
}

#[test]
fn save_load_update() {
    let (_tmp, task) = setup(&["api", "web"]);
    let m = task.load().unwrap().unwrap();
    assert_eq!(m.repos.len(), 2);
    assert!(m.created_at.timestamp_subsec_nanos() == 0);

    let m = task
        .update_repo("api", |r| {
            r.base_sha = Some("abc123".into());
            r.mode = Some(CloneMode::Cow);
            r.state = RepoState::Ready;
        })
        .unwrap();
    assert_eq!(task.load().unwrap().unwrap(), m);
    assert_eq!(m.repo("api").unwrap().state, RepoState::Ready);
    assert_eq!(m.repo("web").unwrap().state, RepoState::Pending);

    let e = task.set_repo_state("nope", RepoState::Ready).unwrap_err();
    assert!(matches!(e, ManifestError::NoSuchRepo { .. }), "{e:?}");
}

#[test]
fn a_moved_manifest_reads_as_where_it_is() {
    let (tmp, task) = setup(&["api", "web"]);
    let moved = tmp.path().join("moved");
    fs::rename(task.project(), &moved).unwrap();
    let dir = moved.join(".agents/PROJ-123");
    let m = TaskManifest::load(&dir.join(FILE_NAME)).unwrap();
    assert_eq!(m.project, moved);
    let paths: Vec<PathBuf> = m.repos.iter().map(|r| r.path.clone()).collect();
    assert_eq!(paths, [dir.join("api"), dir.join("web")]);

    // Not in `.agents` (a manifest in the archive): the project stays.
    let other = tmp.path().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::copy(dir.join(FILE_NAME), other.join(FILE_NAME)).unwrap();
    let m = TaskManifest::load(&other.join(FILE_NAME)).unwrap();
    assert_eq!(m.project, task.project());
    assert_eq!(m.repos[0].path, other.join("api"));
}

#[test]
fn load_missing_is_none() {
    let tmp = TestDir::new();
    let task = Task::new(
        &Paths::new(tmp.path().join("home")),
        tmp.path().join("proj"),
        TaskId::parse("T1").unwrap(),
    );
    assert_eq!(task.load().unwrap(), None);
}

#[test]
fn concurrent_repo_updates_all_land() {
    let names: Vec<String> = (0..8).map(|i| format!("r{i}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let (_tmp, task) = setup(&refs);
    let task = Arc::new(task);
    let handles: Vec<_> = names
        .iter()
        .cloned()
        .map(|name| {
            let task = Arc::clone(&task);
            thread::spawn(move || {
                task.update_repo(&name, |r| r.base_sha = Some(format!("sha-{}", r.name)))
                    .unwrap();
                task.set_repo_state(&name, RepoState::Ready).unwrap();
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let m = task.load().unwrap().unwrap();
    for r in &m.repos {
        assert_eq!(r.state, RepoState::Ready, "{}", r.name);
        assert_eq!(
            r.base_sha.as_deref(),
            Some(format!("sha-{}", r.name).as_str())
        );
    }
}

#[test]
fn failed_write_leaves_old_file_and_no_temp() {
    let tmp = TestDir::new();
    let path = tmp.path().join("bitgit-task.json");
    fs::write(&path, "old contents").unwrap();
    let err = write_atomic(&path, |w| {
        w.write_all(&[b'x'; 100_000])?; // bigger than the write buffer: reaches the disk
        Err(io::Error::other("boom"))
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "boom");
    assert_eq!(fs::read_to_string(&path).unwrap(), "old contents");
    let entries: Vec<PathBuf> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(
        entries,
        std::slice::from_ref(&path),
        "temp file must be cleaned up"
    );

    // New file: a failed write creates nothing.
    let fresh = tmp.path().join("new.json");
    write_atomic(&fresh, |_| Err(io::Error::other("boom"))).unwrap_err();
    assert!(!fresh.exists());
}

#[test]
fn archive_moves_manifest_without_clobbering() {
    let (tmp, task) = setup(&["api"]);
    let src = task.manifest_path();
    let first = task.archive().unwrap();
    assert!(!src.exists());
    assert!(first.starts_with(tmp.path().join("home/archive")));
    let name = first.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("proj-") && name.contains("-PROJ-123-"),
        "{name}"
    );
    assert_eq!(
        TaskManifest::load(&first).unwrap().task.as_str(),
        "PROJ-123"
    );

    // Same task id run again and archived within the same second: kept apart.
    let m = TaskManifest::new(task.id().clone(), task.project());
    task.save(&m).unwrap();
    let second = task.archive().unwrap();
    assert_ne!(first, second);
    assert!(first.exists() && second.exists());

    // Same task id in a different project with the same directory name.
    let other_proj = tmp.path().join("elsewhere/proj");
    fs::create_dir_all(&other_proj).unwrap();
    let other = Task::new(
        &Paths::new(tmp.path().join("home")),
        &other_proj,
        task.id().clone(),
    );
    other
        .save(&TaskManifest::new(task.id().clone(), &other_proj))
        .unwrap();
    let third = other.archive().unwrap();
    assert_ne!(third, first);
    assert_ne!(third, second);
}

#[test]
fn archive_bytes_writes_a_manifest_read_before_the_task_was_deleted() {
    let (_tmp, task) = setup(&["api"]);
    let bytes = fs::read(task.manifest_path()).unwrap();
    fs::remove_file(task.manifest_path()).unwrap();
    let a = task.archive_bytes(&bytes).unwrap();
    let b = task.archive_bytes(&bytes).unwrap();
    assert_ne!(a, b, "never overwrites an earlier archive");
    for p in [&a, &b] {
        assert_eq!(fs::read(p).unwrap(), bytes);
        assert_eq!(TaskManifest::load(p).unwrap().task.as_str(), "PROJ-123");
    }
}

#[test]
fn task_lock_is_exclusive() {
    let (_tmp, task) = setup(&[]);
    let held = task.lock(Duration::from_secs(1)).unwrap();
    assert!(
        Lock::try_acquire(task.lock_path(), Mode::Exclusive)
            .unwrap()
            .is_none()
    );
    // Manifest updates use a different lock, so they work while run holds the task lock.
    task.update(|m| {
        m.state = TaskState::Done;
        Ok(())
    })
    .unwrap();
    drop(held);
    assert!(
        Lock::try_acquire(task.lock_path(), Mode::Exclusive)
            .unwrap()
            .is_some()
    );
}
