//! Test helpers shared by every module's unit tests and by `tests/`.
//!
//! Always compiled (it is tiny) so integration tests can use it too; hidden
//! from docs. Helpers panic with git's stderr on failure.
//!
//! ```no_run
//! use bitgit::gitx::testutil::TestRemote;
//! let remote = TestRemote::new();            // bare "GitHub" with one commit on main
//! let sha = remote.commit("src/a.txt", "hi"); // commit on main and push
//! remote.branch("feature");                   // create, check out and push a branch
//! remote.tag("v1");                           // tag HEAD and push the tag
//! let home = remote.root().join("bitgit-home"); // sibling dir on the same volume
//! ```

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, PoisonError};

use tempfile::TempDir;

use super::Git;

/// Makes every git process started by this test process ignore the user's
/// and the system's git config, never prompt, and use a fixed identity.
/// Also points `HOME` at a nonexistent directory and unsets `BITGIT_HOME`, so
/// code that wrongly falls back to the real `~/.bitgit` fails loudly.
///
/// Idempotent; every helper here calls it. Tests that spawn git without any
/// helper must call it first.
pub fn isolate() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let set = [
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_AUTHOR_NAME", "bitgit test"),
            ("GIT_AUTHOR_EMAIL", "test@bitgit.invalid"),
            ("GIT_COMMITTER_NAME", "bitgit test"),
            ("GIT_COMMITTER_EMAIL", "test@bitgit.invalid"),
            ("HOME", "/nonexistent/bitgit-test-home"),
            // Tests never ask the public repository for releases.
            ("BITGIT_NO_UPDATE_CHECK", "1"),
        ];
        let unset = [
            "BITGIT_HOME",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "XDG_CONFIG_HOME",
            "BITGIT_UPDATE_URL",
            "GIT_SSH",
            "GIT_SSH_COMMAND",
            "BITGIT_SSH_MUX",
            // doctor runs `gh auth status`: a machine's real gh then finds no login and asks no server.
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GITHUB_ENTERPRISE_TOKEN",
            "GH_CONFIG_DIR",
        ];
        // SAFETY: runs once, and every test that starts processes calls this
        // first, so no other thread reads the environment concurrently.
        unsafe {
            for (k, v) in set {
                std::env::set_var(k, v);
            }
            for k in unset {
                std::env::remove_var(k);
            }
        }
    });
}

/// A temporary directory with a canonical path (macOS `/var` is a symlink to
/// `/private/var`; git reports canonical paths). Deleted on drop.
pub struct TestDir {
    _dir: TempDir,
    path: PathBuf,
}

impl TestDir {
    pub fn new() -> Self {
        isolate();
        let dir = tempfile::Builder::new()
            .prefix("bitgit-test-")
            .tempdir()
            .expect("create temp dir");
        let path = dir.path().canonicalize().expect("canonicalize temp dir");
        TestDir { _dir: dir, path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Default for TestDir {
    fn default() -> Self {
        TestDir::new()
    }
}

/// Runs `git -C dir args...` and returns trimmed stdout; panics on failure.
pub fn git(dir: &Path, args: &[&str]) -> String {
    isolate();
    Git::new(dir)
        .args(args)
        .read()
        .unwrap_or_else(|e| panic!("{e}"))
}

/// A fake upstream ("GitHub"): a bare repository plus a working clone used
/// to author commits, branches and tags and push them to it.
///
/// Layout under [`TestRemote::root`]: `remote.git` (bare) and `work/`.
pub struct TestRemote {
    dir: TestDir,
    bare: PathBuf,
    work: PathBuf,
}

impl TestRemote {
    /// Default branch `main` with one commit (`README.md`).
    pub fn new() -> Self {
        TestRemote::with_default_branch("main")
    }

    /// Like [`TestRemote::new`], with the bare repo's HEAD on `branch`.
    pub fn with_default_branch(branch: &str) -> Self {
        let remote = TestRemote::from_dir(TestDir::new());
        remote_snapshot(branch).write_to(remote.root());
        remote
    }

    /// Builds the remote with git.
    fn build(branch: &str) -> Self {
        let remote = TestRemote::from_dir(TestDir::new());
        let root = remote.root();
        git(
            root,
            &["init", "--quiet", "--bare", "-b", branch, "remote.git"],
        );
        git(root, &["init", "--quiet", "-b", branch, "work"]);
        git(&remote.work, &["remote", "add", "origin", &remote.url()]);
        remote.write("README.md", "test remote\n");
        git(&remote.work, &["add", "-A"]);
        git(&remote.work, &["commit", "--quiet", "-m", "init"]);
        git(&remote.work, &["push", "--quiet", "-u", "origin", branch]);
        remote
    }

    /// A remote whose `remote.git` and `work/` the caller puts in `dir`.
    pub fn from_dir(dir: TestDir) -> Self {
        TestRemote {
            bare: dir.path().join("remote.git"),
            work: dir.path().join("work"),
            dir,
        }
    }

    /// Temp root holding `remote.git` and `work/`; create sibling dirs here
    /// (e.g. a `BITGIT_HOME` or a project) to stay on the same volume.
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    /// The bare repository.
    pub fn path(&self) -> &Path {
        &self.bare
    }

    /// URL to clone / fetch from (the bare repository's path).
    pub fn url(&self) -> String {
        self.bare.to_string_lossy().into_owned()
    }

    /// The authoring clone.
    pub fn work(&self) -> &Path {
        &self.work
    }

    /// Writes `file` (parents created), commits it on the current branch of
    /// the authoring clone, pushes, and returns the new commit sha.
    pub fn commit(&self, file: &str, content: &str) -> String {
        self.write(file, content);
        git(&self.work, &["add", "-A"]);
        git(
            &self.work,
            &["commit", "--quiet", "-m", &format!("update {file}")],
        );
        git(&self.work, &["push", "--quiet", "origin", "HEAD"]);
        git(&self.work, &["rev-parse", "HEAD"])
    }

    /// Creates `name` at the current HEAD, checks it out and pushes it.
    pub fn branch(&self, name: &str) {
        git(&self.work, &["checkout", "--quiet", "-b", name]);
        git(&self.work, &["push", "--quiet", "-u", "origin", name]);
    }

    /// Checks out an existing branch in the authoring clone.
    pub fn checkout(&self, name: &str) {
        git(&self.work, &["checkout", "--quiet", name]);
    }

    /// Deletes branch `name` on the remote (and locally if it exists).
    pub fn delete_branch(&self, name: &str) {
        git(&self.work, &["push", "--quiet", "origin", "--delete", name]);
        let _ = Git::new(&self.work).args(["branch", "-D", name]).run();
    }

    /// Creates a lightweight tag at HEAD and pushes it.
    pub fn tag(&self, name: &str) {
        git(&self.work, &["tag", name]);
        git(
            &self.work,
            &["push", "--quiet", "origin", &format!("refs/tags/{name}")],
        );
    }

    /// `rev-parse` of `rev` in the bare repository.
    pub fn sha(&self, rev: &str) -> String {
        git(&self.bare, &["rev-parse", "--verify", rev])
    }

    fn write(&self, file: &str, content: &str) {
        let path = self.work.join(file);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(&path, content).expect("write file");
    }
}

/// What [`TestRemote::with_default_branch`] writes, built once per branch
/// name and test process.
fn remote_snapshot(branch: &str) -> &'static Snapshot {
    static CACHE: Mutex<BTreeMap<String, &'static Snapshot>> = Mutex::new(BTreeMap::new());
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.entry(branch.to_owned()).or_insert_with(|| {
        let remote = TestRemote::build(branch);
        Box::leak(Box::new(Snapshot::of(remote.root())))
    })
}

/// A directory tree kept in memory, to write out copies of repositories that
/// were built once: building a repository starts git processes, writing a
/// copy starts none.
pub struct Snapshot {
    root: String,
    /// Path relative to the root, parents first; `None` is a directory.
    entries: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl Snapshot {
    /// Everything under `root` except git's sample hooks (`hooks/` is kept empty).
    pub fn of(root: &Path) -> Snapshot {
        let mut entries = Vec::new();
        read_tree(root, root, &mut entries);
        Snapshot {
            root: root.to_str().expect("UTF-8 temp path").to_owned(),
            entries,
        }
    }

    /// Writes the tree into `dir`, with every path to the old root in a text
    /// file (remote URLs, `FETCH_HEAD`) pointing at `dir` instead.
    pub fn write_to(&self, dir: &Path) {
        let new_root = dir.to_str().expect("UTF-8 temp path");
        for (rel, content) in &self.entries {
            let path = dir.join(rel);
            let Some(c) = content else {
                std::fs::create_dir(&path).expect("create dir");
                continue;
            };
            let text = std::str::from_utf8(c).ok();
            let mut c = match text {
                Some(t) if t.contains(&self.root) => t.replace(&self.root, new_root).into_bytes(),
                _ => c.clone(),
            };
            if rel.file_name() == Some("config".as_ref())
                && text.is_some_and(|t| t.starts_with("[core]"))
            {
                // Auto maintenance is one more process per commit and fetch.
                c.extend_from_slice(b"[maintenance]\n\tauto = false\n");
            }
            std::fs::write(&path, c).expect("write file");
        }
    }
}

fn read_tree(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Option<Vec<u8>>)>) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("read dir entry").path();
        let rel = path.strip_prefix(root).unwrap().to_owned();
        if rel.ends_with("hooks") {
            out.push((rel, None));
            continue;
        }
        let meta = std::fs::symlink_metadata(&path).expect("stat");
        // Copies are plain files and directories: no links, no exec bits.
        assert!(
            !meta.file_type().is_symlink(),
            "symlink in snapshot: {rel:?}"
        );
        if meta.is_dir() {
            out.push((rel, None));
            read_tree(root, &path, out);
        } else {
            assert!(
                meta.permissions().mode() & 0o111 == 0 || is_git_template_file(&rel),
                "executable in snapshot: {rel:?}"
            );
            out.push((rel, Some(std::fs::read(&path).expect("read file"))));
        }
    }
}

/// Whether `rel` is a file `git init` copies, mode included, from its template
/// directory, which some machines (GitHub's Ubuntu image) make executable.
fn is_git_template_file(rel: &Path) -> bool {
    ["description", "info/exclude"].iter().any(|file| {
        rel.ends_with(file)
            && rel
                .ancestors()
                .nth(Path::new(file).components().count())
                .and_then(Path::file_name)
                .is_some_and(|dir| dir.as_encoded_bytes().ends_with(b".git"))
    })
}

impl Default for TestRemote {
    fn default() -> Self {
        TestRemote::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_has_commits_branches_and_tags() {
        let remote = TestRemote::new();
        let first = remote.sha("main");
        let second = remote.commit("src/a.txt", "a\n");
        assert_ne!(first, second);
        assert_eq!(remote.sha("main"), second);

        remote.branch("feature/x");
        let third = remote.commit("b.txt", "b\n");
        assert_eq!(remote.sha("refs/heads/feature/x"), third);
        assert_eq!(remote.sha("main"), second, "main untouched");

        remote.tag("v1");
        assert_eq!(remote.sha("refs/tags/v1"), third);

        remote.checkout("main");
        remote.delete_branch("feature/x");
        let heads = git(
            remote.path(),
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        );
        assert_eq!(heads, "refs/heads/main");
    }

    #[test]
    fn copies_of_the_cached_remote_are_independent() {
        let (a, b) = (TestRemote::new(), TestRemote::new());
        assert_eq!(git(a.work(), &["remote", "get-url", "origin"]), a.url());
        assert_eq!(git(b.work(), &["config", "maintenance.auto"]), "false");
        assert_eq!(git(a.work(), &["status", "--porcelain"]), "");
        b.commit("x.txt", "x\n");
        assert_ne!(a.sha("main"), b.sha("main"));
        assert_eq!(git(a.work(), &["rev-parse", "HEAD"]), a.sha("main"));
    }

    fn make_executable(path: &Path) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn snapshot_accepts_executable_git_template_files() {
        let remote = TestRemote::new();
        for git_dir in [remote.work().join(".git"), remote.path().to_owned()] {
            for file in ["description", "info/exclude"] {
                // Written here: a machine's git may have no templates.
                std::fs::create_dir_all(git_dir.join("info")).unwrap();
                std::fs::write(git_dir.join(file), "# template\n").unwrap();
                make_executable(&git_dir.join(file));
            }
        }
        let dir = TestDir::new();
        Snapshot::of(remote.root()).write_to(dir.path());
        let copy = TestRemote::from_dir(dir);
        assert_eq!(git(copy.work(), &["status", "--porcelain"]), "");
        let sha = copy.commit("x.txt", "x\n");
        assert_eq!(copy.sha("main"), sha);
    }

    #[test]
    #[should_panic(expected = "executable in snapshot")]
    fn snapshot_refuses_an_executable_work_tree_file() {
        let remote = TestRemote::new();
        // The name of a template file, but not in a git directory.
        remote.commit("description", "x\n");
        make_executable(&remote.work().join("description"));
        Snapshot::of(remote.root());
    }

    #[test]
    fn default_branch_can_differ_and_clone_works() {
        let remote = TestRemote::with_default_branch("trunk");
        assert_eq!(
            git(remote.path(), &["symbolic-ref", "HEAD"]),
            "refs/heads/trunk"
        );
        let dst = remote.root().join("clone");
        git(remote.root(), &["clone", "--quiet", &remote.url(), "clone"]);
        assert_eq!(git(&dst, &["rev-parse", "HEAD"]), remote.sha("trunk"));
        assert!(dst.join("README.md").is_file());
    }
}
