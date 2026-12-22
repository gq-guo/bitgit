//! Done-time safety checks against a simulated task clone:
//! remote.git ("GitHub") → store.git (bare clone) → clone (fetch from the
//! Store, pushurl = remote.git), on branch agent/t1.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use bitgit::gitx::Git;
use bitgit::gitx::testutil::{Snapshot, TestDir, TestRemote, git};
use bitgit::safety::{self, Operation, SafetyError};

const BRANCH: &str = "agent/t1";
/// Pushes go to a local remote: never near any limit.
const LIMIT: Duration = Duration::from_secs(600);

struct Fixture {
    remote: TestRemote,
    clone: PathBuf,
}

/// One [`Fixture`] built with git: about 20 processes, a copy none.
fn snapshot() -> &'static Snapshot {
    static SNAPSHOT: OnceLock<Snapshot> = OnceLock::new();
    SNAPSHOT.get_or_init(|| Snapshot::of(Fixture::with(|_| {}).remote.root()))
}

impl Fixture {
    fn new() -> Self {
        let dir = TestDir::new();
        snapshot().write_to(dir.path());
        let clone = dir.path().join("clone");
        Fixture {
            remote: TestRemote::from_dir(dir),
            clone,
        }
    }

    /// Built with git. `before_store` runs on the remote before the Store is
    /// cloned.
    fn with(before_store: impl FnOnce(&TestRemote)) -> Self {
        let remote = TestRemote::new();
        before_store(&remote);
        let root = remote.root();
        git(
            root,
            &["clone", "--quiet", "--bare", &remote.url(), "store.git"],
        );
        git(root, &["clone", "--quiet", "store.git", "clone"]);
        let clone = root.join("clone");
        git(
            &clone,
            &["remote", "set-url", "--push", "origin", &remote.url()],
        );
        git(&clone, &["checkout", "--quiet", "-b", BRANCH]);
        Fixture { remote, clone }
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.clone, args)
    }

    fn write(&self, file: &str, content: &str) {
        fs::write(self.clone.join(file), content).unwrap();
    }

    fn commit(&self, file: &str, content: &str, msg: &str) -> String {
        self.write(file, content);
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "-m", msg]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn push(&self) {
        safety::push(&self.clone, BRANCH, LIMIT).unwrap();
    }

    fn check(&self) -> safety::Report {
        safety::check(&self.clone).unwrap()
    }
}

fn fails(dir: &Path, args: &[&str]) {
    assert!(
        !Git::new(dir).args(args).succeeds().unwrap(),
        "{args:?} should fail"
    );
}

#[test]
fn clean_and_pushed_is_safe() {
    let f = Fixture::new();
    f.commit("a.txt", "a", "work");
    f.push();
    let r = f.check();
    assert!(r.safe, "{r:#?}");
    assert!(r.loss_summary().contains("nothing would be lost"));
}

#[test]
fn modified_tracked_file_is_unsafe() {
    let f = Fixture::new();
    f.push();
    f.write("README.md", "changed");
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.uncommitted.len(), 1);
    assert_eq!(r.uncommitted[0].path, "README.md");
    assert_eq!(r.uncommitted[0].status, " M");
}

#[test]
fn staged_change_is_unsafe() {
    let f = Fixture::new();
    f.push();
    f.write("new.txt", "x");
    f.git(&["add", "new.txt"]);
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.uncommitted.len(), 1);
    assert_eq!(r.uncommitted[0].path, "new.txt");
    assert_eq!(r.uncommitted[0].status, "A ");
}

#[test]
fn untracked_file_is_unsafe() {
    let f = Fixture::new();
    f.push();
    fs::create_dir(f.clone.join("dir")).unwrap();
    f.write("dir/new file.txt", "x");
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.uncommitted.len(), 1);
    assert_eq!(r.uncommitted[0].path, "dir/new file.txt");
    assert_eq!(r.uncommitted[0].status, "??");
}

#[test]
fn only_ignored_files_is_safe() {
    let f = Fixture::new();
    f.commit(".gitignore", "*.log\ntarget/\n", "ignore");
    f.push();
    f.write("debug.log", "x");
    fs::create_dir(f.clone.join("target")).unwrap();
    f.write("target/out", "x");
    let r = f.check();
    assert!(r.safe, "{r:#?}");
}

#[test]
fn assume_unchanged_file_is_unsafe() {
    let f = Fixture::new();
    f.push();
    f.git(&["update-index", "--assume-unchanged", "README.md"]);
    f.write("README.md", "hidden edit");
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.uncommitted[0].path, "README.md");
    assert_eq!(r.uncommitted[0].status, "assume-unchanged");
}

#[test]
fn unpushed_task_commit_is_unsafe_until_pushed() {
    let f = Fixture::new();
    let sha = f.commit("a.txt", "a", "add a");
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.unpushed.len(), 1);
    assert_eq!(r.unpushed[0].ref_name, format!("refs/heads/{BRANCH}"));
    assert_eq!(r.unpushed[0].commits.len(), 1);
    assert_eq!(r.unpushed[0].commits[0].sha, sha);
    assert_eq!(r.unpushed[0].commits[0].subject, "add a");

    f.push();
    let r = f.check();
    assert!(r.safe, "{r:#?}");
    assert_eq!(f.remote.sha(&format!("refs/heads/{BRANCH}")), sha);
}

#[test]
fn unpushed_commit_on_other_branch_is_unsafe() {
    let f = Fixture::new();
    f.push();
    f.git(&["checkout", "--quiet", "-b", "side"]);
    let sha = f.commit("s.txt", "s", "side work");
    f.git(&["checkout", "--quiet", BRANCH]);
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.unpushed.len(), 1);
    assert_eq!(r.unpushed[0].ref_name, "refs/heads/side");
    assert_eq!(r.unpushed[0].commits[0].sha, sha);
    assert!(r.loss_summary().contains("side:"));
}

#[test]
fn commit_on_detached_head_is_unsafe() {
    let f = Fixture::new();
    f.push();
    f.git(&["checkout", "--quiet", "--detach"]);
    let sha = f.commit("d.txt", "d", "detached work");
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.unpushed.len(), 1);
    assert_eq!(r.unpushed[0].ref_name, "HEAD");
    assert_eq!(r.unpushed[0].commits[0].sha, sha);
    assert!(r.loss_summary().contains("HEAD (detached)"));
}

#[test]
fn commit_left_on_detached_head_by_a_switch_is_unsafe() {
    let f = Fixture::new();
    f.push();
    f.git(&["checkout", "--quiet", "--detach"]);
    let sha = f.commit("d.txt", "d", "detached work");
    f.git(&["switch", "--quiet", BRANCH]);
    let r = f.check();
    assert!(!r.safe, "{r:#?}");
    assert_eq!(r.unpushed.len(), 1, "{r:#?}");
    assert!(r.unpushed[0].ref_name.starts_with("HEAD@{"), "{r:#?}");
    assert_eq!(r.unpushed[0].commits[0].sha, sha);
    assert!(
        r.pushable().is_empty(),
        "not a branch: --push cannot fix it"
    );
    let summary = r.loss_summary();
    assert!(
        summary.contains(&format!("git branch <name> {}", &sha[..12])),
        "{summary}"
    );

    // Kept on a branch: judged through that branch instead.
    f.git(&["branch", "rescue", &sha]);
    let r = f.check();
    assert_eq!(r.unpushed.len(), 1, "{r:#?}");
    assert_eq!(r.unpushed[0].ref_name, "refs/heads/rescue");
}

#[test]
fn commit_on_a_deleted_branch_is_unsafe() {
    let f = Fixture::new();
    f.push();
    f.git(&["switch", "--quiet", "-c", "side"]);
    let sha = f.commit("s.txt", "s", "side work");
    f.git(&["switch", "--quiet", BRANCH]);
    f.git(&["branch", "-D", "side"]);
    let r = f.check();
    assert!(!r.safe, "{r:#?}");
    assert_eq!(r.unpushed[0].commits[0].sha, sha);
}

/// Rewritten or dropped commits that no checkout left behind are not
/// reported: only the task branch's own commits count once it is pushed.
fn pushed_and_safe(f: &Fixture) {
    f.push();
    let r = f.check();
    assert!(r.safe, "{r:#?}");
}

#[test]
fn amended_commit_is_not_left_behind() {
    let f = Fixture::new();
    f.commit("a.txt", "a", "first");
    f.write("a.txt", "a2");
    f.git(&["commit", "--quiet", "-a", "--amend", "-m", "first, amended"]);
    pushed_and_safe(&f);
}

#[test]
fn rebased_commits_are_not_left_behind() {
    let f = Fixture::new();
    f.commit("a.txt", "a", "mine");
    // A checkout round trip first: the branch still exists, so the commit
    // it was on before the rebase is judged through the branch.
    f.git(&["switch", "--quiet", "-c", "base", "main"]);
    f.commit("b.txt", "b", "on base");
    f.git(&["switch", "--quiet", BRANCH]);
    f.git(&["rebase", "--quiet", "base"]);
    f.git(&["branch", "-D", "base"]);
    pushed_and_safe(&f);
}

#[test]
fn commit_dropped_by_reset_hard_is_not_left_behind() {
    let f = Fixture::new();
    f.commit("a.txt", "a", "keep");
    f.commit("b.txt", "b", "drop");
    f.git(&["reset", "--quiet", "--hard", "HEAD~1"]);
    pushed_and_safe(&f);
}

#[test]
fn cherry_pick_and_merge_leave_nothing_behind() {
    let f = Fixture::new();
    f.git(&["switch", "--quiet", "-c", "side"]);
    let picked = f.commit("s.txt", "s", "to pick");
    f.commit("t.txt", "t", "to merge");
    f.git(&["switch", "--quiet", BRANCH]);
    f.git(&["cherry-pick", picked.as_str()]);
    f.git(&["merge", "--quiet", "--no-edit", "--no-ff", "side"]);
    f.git(&["branch", "-D", "side"]);
    pushed_and_safe(&f);
}

#[test]
fn detached_round_trip_without_commits_leaves_nothing_behind() {
    let f = Fixture::new();
    f.git(&["checkout", "--quiet", "--detach", "main"]);
    f.git(&["switch", "--quiet", BRANCH]);
    assert!(f.check().safe);
}

#[test]
fn upstream_tag_is_ignored_but_local_tag_is_unsafe() {
    let f = Fixture::with(|remote| {
        // A tag on a commit no remote branch contains.
        let work = remote.work();
        git(work, &["checkout", "--quiet", "--detach"]);
        git(
            work,
            &["commit", "--quiet", "--allow-empty", "-m", "release"],
        );
        remote.tag("v1");
        git(work, &["checkout", "--quiet", "main"]);
    });
    f.push();
    assert!(f.check().safe, "{:#?}", f.check());

    f.git(&["checkout", "--quiet", "--detach"]);
    f.commit("t.txt", "t", "tagged work");
    f.git(&["tag", "mine"]);
    f.git(&["checkout", "--quiet", BRANCH]);
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.unpushed.len(), 1);
    assert_eq!(r.unpushed[0].ref_name, "refs/tags/mine");
}

#[test]
fn stash_is_unsafe() {
    let f = Fixture::new();
    f.push();
    f.write("README.md", "changed");
    f.git(&["stash", "push", "--quiet", "-m", "wip-safety"]);
    let r = f.check();
    assert!(!r.safe);
    assert!(r.uncommitted.is_empty());
    assert_eq!(r.stashes.len(), 1);
    assert_eq!(r.stashes[0].name, "stash@{0}");
    assert!(
        r.stashes[0].message.contains("wip-safety"),
        "{:?}",
        r.stashes
    );
    assert!(r.loss_summary().contains("wip-safety"));
}

#[test]
fn rebase_in_progress_is_unsafe() {
    let f = Fixture::new();
    f.commit("a.txt", "a", "add a");
    f.push();
    fails(&f.clone, &["rebase", "--exec", "false", "HEAD~1"]);
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.in_progress, vec![Operation::Rebase]);
    assert!(r.uncommitted.is_empty() && r.unpushed.is_empty(), "{r:#?}");
}

#[test]
fn merge_in_progress_is_unsafe() {
    let f = Fixture::new();
    f.push();
    f.git(&["checkout", "--quiet", "-b", "side"]);
    f.commit("s.txt", "s", "side work");
    f.git(&["push", "--quiet", "origin", "side"]);
    f.git(&["checkout", "--quiet", BRANCH]);
    f.git(&["merge", "--quiet", "--no-ff", "--no-commit", "side"]);
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.in_progress, vec![Operation::Merge]);
}

/// Pushes, then drops the tracking ref the way `git fetch --prune` does
/// through a Store that has not fetched the push yet.
fn push_then_prune(f: &Fixture, branch: &str) {
    f.git(&["push", "--quiet", "-u", "origin", branch]);
    f.git(&["update-ref", "-d", &format!("refs/remotes/origin/{branch}")]);
}

#[test]
fn pushed_branch_without_tracking_ref_is_verified_on_the_remote() {
    let f = Fixture::new();
    f.git(&["checkout", "--quiet", "-b", "feat/own"]);
    f.commit("a.txt", "a", "own work");
    push_then_prune(&f, "feat/own");
    let r = f.check();
    assert!(r.safe, "{r:#?}");

    // Renamed after the push: found through its upstream.
    f.git(&["branch", "-m", "feat/own", "feat/renamed"]);
    let r = f.check();
    assert!(r.safe, "{r:#?}");

    // A commit the remote does not have is still unpushed.
    let mine = f.commit("b.txt", "b", "not pushed");
    let r = f.check();
    assert!(!r.safe);
    let commits: Vec<_> = r.unpushed.iter().flat_map(|u| &u.commits).collect();
    assert_eq!(commits.len(), 1, "{r:#?}");
    assert_eq!(commits[0].sha, mine);
    assert_eq!(r.pushable(), ["feat/renamed"]);
    assert!(r.push_would_fix());
}

#[test]
fn branch_based_on_origin_main_is_not_pushed_to_main() {
    // `git switch -c x origin/main` sets main as x's upstream; a commit on
    // x is not on the remote's main, so it stays unpushed.
    let f = Fixture::new();
    f.git(&["switch", "--quiet", "-c", "feat/x", "origin/main"]);
    f.commit("x.txt", "x", "x work");
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.pushable(), ["feat/x"]);
}

#[test]
fn unreachable_remote_keeps_commits_unpushed() {
    let f = Fixture::new();
    f.commit("a.txt", "a", "work");
    push_then_prune(&f, BRANCH);
    let missing = f.remote.root().join("missing.git");
    f.git(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        missing.to_str().unwrap(),
    ]);
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.unreachable.len(), 1, "{r:#?}");
    assert!(r.unreachable[0].url.contains("missing.git"), "{r:#?}");
    assert!(!r.unreachable[0].error.is_empty(), "{r:#?}");
    assert!(
        r.loss_summary().contains("could not ask"),
        "{}",
        r.loss_summary()
    );
}

#[test]
fn renamed_or_deleted_task_branch_loses_nothing() {
    let f = Fixture::new();
    f.git(&["branch", "-m", BRANCH, "fix/renamed"]);
    assert!(f.check().safe);
    f.git(&["switch", "--quiet", "-c", "feat/other"]);
    f.git(&["branch", "-D", "fix/renamed"]);
    let r = f.check();
    assert!(r.safe, "{r:#?}");
}

#[test]
fn never_pushed_branch_without_new_commits_is_safe() {
    // An agent that never committed: deleting the clone loses nothing.
    let f = Fixture::new();
    let r = f.check();
    assert!(r.safe, "{r:#?}");
    assert!(r.unpushed.is_empty());
    assert!(r.pushable().is_empty());
}

#[test]
fn never_pushed_branch_with_a_commit_is_unsafe() {
    let f = Fixture::new();
    f.commit("a.txt", "a", "add a");
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.unpushed[0].ref_name, format!("refs/heads/{BRANCH}"));
}

#[test]
fn untouched_branch_does_not_excuse_anything_else() {
    // uncommitted
    let f = Fixture::new();
    f.write("new.txt", "x");
    assert!(!f.check().safe);
    // stash
    let f = Fixture::new();
    f.write("README.md", "edit");
    f.git(&["stash", "push", "--quiet"]);
    let r = f.check();
    assert!(!r.safe, "{r:#?}");
    // commits on another branch
    let f = Fixture::new();
    f.git(&["checkout", "--quiet", "-b", "side"]);
    f.commit("s.txt", "s", "side");
    f.git(&["checkout", "--quiet", BRANCH]);
    let r = f.check();
    assert!(!r.safe, "{r:#?}");
    // detached HEAD with a commit
    let f = Fixture::new();
    f.git(&["checkout", "--quiet", "--detach"]);
    f.commit("d.txt", "d", "detached");
    let r = f.check();
    assert!(!r.safe, "{r:#?}");
    // in-progress operation
    let f = Fixture::new();
    fs::write(
        f.clone.join(".git/MERGE_HEAD"),
        f.git(&["rev-parse", "HEAD"]),
    )
    .unwrap();
    let r = f.check();
    assert!(!r.safe, "{r:#?}");
}

#[test]
fn push_makes_remote_equal_local() {
    let f = Fixture::new();
    let sha = f.commit("a.txt", "a", "add a");
    f.push();
    assert_eq!(f.remote.sha(BRANCH), sha);
    assert_eq!(f.git(&["rev-parse", &format!("origin/{BRANCH}")]), sha);
}

#[test]
fn rejected_push_returns_stderr() {
    let f = Fixture::new();
    let pushed = f.commit("a.txt", "a", "first");
    f.push();
    f.git(&["reset", "--quiet", "--hard", "HEAD~1"]);
    f.commit("b.txt", "b", "diverged");
    match safety::push(&f.clone, BRANCH, LIMIT) {
        Err(SafetyError::Push { stderr, branch, .. }) => {
            assert_eq!(branch, BRANCH);
            assert!(stderr.contains("rejected"), "{stderr}");
        }
        other => panic!("expected Push error, got {other:?}"),
    }
    assert_eq!(f.remote.sha(BRANCH), pushed, "remote must be untouched");
}

#[test]
fn push_that_hangs_is_killed_and_fails() {
    let f = Fixture::new();
    f.commit("a.txt", "a", "first");
    f.git(&["config", "protocol.ext.allow", "always"]);
    f.git(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        "ext::sh -c sleep% 30",
    ]);
    let start = Instant::now();
    match safety::push(&f.clone, BRANCH, Duration::from_millis(300)) {
        Err(SafetyError::Push { stderr, .. }) => {
            assert!(stderr.contains("killed after"), "{stderr}")
        }
        other => panic!("expected Push error, got {other:?}"),
    }
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn loss_summary_lists_commits_files_and_stashes() {
    let f = Fixture::new();
    let sha = f.commit("a.txt", "a", "add a");
    f.write("README.md", "stashed");
    f.git(&["stash", "push", "--quiet", "-m", "wip-summary"]);
    f.write("u.txt", "u");
    let r = f.check();
    let s = r.loss_summary();
    assert!(s.contains("unpushed commits (1)"), "{s}");
    assert!(s.contains(&format!("{} add a", &sha[..12])), "{s}");
    assert!(s.contains("?? u.txt"), "{s}");
    assert!(s.contains("stash@{0}"), "{s}");
    // JSON-serializable for `done --json`.
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["safe"], false);
    assert_eq!(json["unpushed"][0]["commits"][0]["sha"], sha.as_str());
}

#[test]
fn linked_worktree_is_unsafe() {
    let f = Fixture::new();
    f.push();
    let wt = f.remote.root().join("wt");
    f.git(&[
        "worktree",
        "add",
        "--quiet",
        "--detach",
        wt.to_str().unwrap(),
    ]);
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.worktrees, vec![wt]);
}

/// Rewrites `file` with different content of the same size and puts its
/// mtime back, after making the index entry non-racy (index newer than the
/// file), so a stat-only comparison sees nothing.
fn same_size_edit_keeping_mtime(clone: &Path, file: &str) {
    let path = clone.join(file);
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    git(clone, &["update-index", "-q", "--refresh"]);
    let content = fs::read(&path).unwrap();
    let flipped: Vec<u8> = content.iter().map(|b| b.to_ascii_uppercase()).collect();
    assert_ne!(content, flipped);
    fs::write(&path, &flipped).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

#[test]
fn same_size_edit_with_restored_mtime_is_unsafe_under_checkstat_minimal() {
    // Task clones run with core.checkStat=minimal (fast status after a
    // copy); the safety check must not inherit that blind spot.
    let f = Fixture::new();
    f.push();
    f.git(&["config", "core.checkStat", "minimal"]);
    f.git(&["config", "core.trustctime", "false"]);
    same_size_edit_keeping_mtime(&f.clone, "README.md");
    assert_eq!(
        f.git(&["status", "--porcelain"]),
        "",
        "plain status misses it"
    );

    let r = f.check();
    assert!(!r.safe, "{r:#?}");
    assert_eq!(r.uncommitted.len(), 1);
    assert_eq!(r.uncommitted[0].path, "README.md");
    assert_eq!(r.uncommitted[0].status, " M");
    // The clone's own setting is left alone.
    assert_eq!(f.git(&["config", "core.checkStat"]), "minimal");
}

/// Like `gh pr checkout 1` in a clone with a `github` remote: a PR commit
/// that is only under `refs/pull/1/head` on the remote (never in the Store),
/// fetched into local branch `patch-1` whose upstream is that ref.
fn pr_checkout(f: &Fixture, remote: &str) -> String {
    let w = f.remote.work();
    git(w, &["checkout", "--quiet", "--detach"]);
    fs::write(w.join("pr.txt"), "pr").unwrap();
    git(w, &["add", "-A"]);
    git(w, &["commit", "--quiet", "-m", "pr work"]);
    git(w, &["push", "--quiet", "origin", "HEAD:refs/pull/1/head"]);
    let sha = git(w, &["rev-parse", "HEAD"]);
    git(w, &["checkout", "--quiet", "main"]);
    f.git(&["config", "remote.github.url", &f.remote.url()]);
    f.git(&["config", "remote.github.skipFetchAll", "true"]);
    let fetch_from = if remote == "origin" {
        f.remote.url()
    } else {
        remote.to_owned()
    };
    f.git(&["fetch", "--quiet", &fetch_from, "refs/pull/1/head:patch-1"]);
    f.git(&["config", "branch.patch-1.remote", remote]);
    f.git(&["config", "branch.patch-1.merge", "refs/pull/1/head"]);
    sha
}

/// Moves `refs/pull/1/head` on the remote to a new commit on top of it.
fn update_pr(f: &Fixture) {
    let w = f.remote.work();
    git(
        w,
        &[
            "checkout",
            "--quiet",
            "--detach",
            &f.remote.sha("refs/pull/1/head"),
        ],
    );
    fs::write(w.join("pr.txt"), "pr v2").unwrap();
    git(w, &["commit", "--quiet", "-am", "pr update"]);
    git(w, &["push", "--quiet", "origin", "HEAD:refs/pull/1/head"]);
    git(w, &["checkout", "--quiet", "main"]);
}

#[test]
fn pr_checkout_branch_on_its_remote_is_safe() {
    let f = Fixture::new();
    pr_checkout(&f, "github");
    let r = f.check();
    assert!(r.safe, "{r:#?}");
    assert!(r.unpushed.is_empty());
}

#[test]
fn pr_branch_tracking_origin_is_checked_against_the_pushurl() {
    // gh without a `github` remote records origin; origin fetches from the
    // Store, which has no refs/pull/*.
    let f = Fixture::new();
    pr_checkout(&f, "origin");
    let r = f.check();
    assert!(r.safe, "{r:#?}");
}

#[test]
fn pr_branch_with_a_local_commit_is_unsafe() {
    let f = Fixture::new();
    pr_checkout(&f, "github");
    f.git(&["checkout", "--quiet", "patch-1"]);
    let mine = f.commit("mine.txt", "x", "review fix");
    let r = f.check();
    assert!(!r.safe);
    let commits: Vec<_> = r.unpushed.iter().flat_map(|u| &u.commits).collect();
    // The PR commit is on the remote's refs/pull/1/head; only mine is not.
    assert_eq!(commits.len(), 1, "{r:#?}");
    assert_eq!(commits[0].sha, mine);
}

#[test]
fn pr_branch_behind_an_updated_pr_is_safe_only_if_the_update_is_known() {
    let f = Fixture::new();
    pr_checkout(&f, "github");
    update_pr(&f);
    // The new remote commit is not here: cannot prove ancestry, so unsafe.
    assert!(!f.check().safe);
    f.git(&["fetch", "--quiet", "github", "refs/pull/1/head"]);
    let r = f.check();
    assert!(r.safe, "{r:#?}");
}

#[test]
fn pr_ref_missing_or_unreachable_is_unsafe() {
    let f = Fixture::new();
    pr_checkout(&f, "github");
    git(f.remote.path(), &["update-ref", "-d", "refs/pull/1/head"]);
    let r = f.check();
    assert!(!r.safe);
    assert_eq!(r.unpushed[0].ref_name, "refs/heads/patch-1");

    let g = Fixture::new();
    pr_checkout(&g, "github");
    let missing = g.remote.root().join("missing.git");
    g.git(&["config", "remote.github.url", missing.to_str().unwrap()]);
    assert!(!g.check().safe);
}

#[test]
fn branch_tracking_a_local_branch_is_not_excused() {
    let f = Fixture::new();
    f.commit("a.txt", "a", "work");
    f.git(&["branch", "--quiet", "--track", "copy", BRANCH]);
    let r = f.check();
    assert!(!r.safe);
    assert!(!r.unpushed.is_empty());
}

#[test]
fn directory_inside_another_repository_is_not_checked_as_it() {
    // A clone whose .git is gone: git would find the enclosing repository.
    let f = Fixture::new();
    let nested = f.clone.join("nested");
    fs::create_dir(&nested).unwrap();
    match safety::check(&nested) {
        Err(e @ SafetyError::NotOwnRepo(_)) => {
            assert!(e.to_string().contains("nested"), "{e}")
        }
        other => panic!("{other:?}"),
    }
    assert!(f.check().safe);
}

#[test]
fn signed_commits_with_show_signature_still_parse() {
    let f = Fixture::new();
    f.push();
    // A throwaway ssh key: `log.showSignature` prints nothing for unsigned commits.
    let key = f.remote.root().join("sign-key");
    let out = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    for (k, v) in [
        ("gpg.format", "ssh"),
        ("user.signingKey", key.to_str().unwrap()),
        ("commit.gpgSign", "true"),
        ("log.showSignature", "true"),
    ] {
        f.git(&["config", k, v]);
    }
    f.git(&["checkout", "--quiet", "--detach"]);
    let left = f.commit("d.txt", "d", "detached work");
    f.git(&["switch", "--quiet", BRANCH]);
    let sha = f.commit("a.txt", "a", "add a");
    // The setting is live (plain git, not bitgit's): a signature line comes first.
    let out = std::process::Command::new("git")
        .args(["log", "-1", "--format=>%s"])
        .current_dir(&f.clone)
        .output()
        .unwrap();
    assert!(!out.stdout.starts_with(b">"), "{out:?}");
    let r = f.check();
    assert_eq!(r.unpushed.len(), 2, "{r:#?}");
    let commits: Vec<_> = r.unpushed.iter().map(|u| &u.commits[0]).collect();
    assert!(commits.iter().any(|c| c.sha == sha && c.subject == "add a"));
    assert!(commits.iter().any(|c| c.sha == left));
}
