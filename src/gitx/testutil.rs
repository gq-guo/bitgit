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

use std::path::{Path, PathBuf};
use std::sync::Once;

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
        let dir = TestDir::new();
        let bare = dir.path().join("remote.git");
        let work = dir.path().join("work");
        let root = dir.path();
        git(
            root,
            &["init", "--quiet", "--bare", "-b", branch, "remote.git"],
        );
        git(root, &["init", "--quiet", "-b", branch, "work"]);
        let remote = TestRemote { dir, bare, work };
        git(&remote.work, &["remote", "add", "origin", &remote.url()]);
        remote.write("README.md", "test remote\n");
        git(&remote.work, &["add", "-A"]);
        git(&remote.work, &["commit", "--quiet", "-m", "init"]);
        git(&remote.work, &["push", "--quiet", "-u", "origin", branch]);
        remote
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
