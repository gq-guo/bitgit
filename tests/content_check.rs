//! `done`'s content check split into parts that run at once
//! ([`safety::check_with`]) must report exactly what one `git status` does:
//! same verdict, same lists, same order.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bitgit::gitx::testutil::{TestRemote, git};
use bitgit::safety::{self, Hashing};

/// Pushes go to a local remote: never near any limit.
const LIMIT: Duration = Duration::from_secs(600);

const SPLIT: Hashing = Hashing {
    jobs: 4,
    min_files: 0,
};

/// A pushed clone with root files, a dotfile, an ignore file, a symlink,
/// names with spaces and non-ASCII, and several directories.
fn clone() -> (TestRemote, PathBuf) {
    let remote = TestRemote::new();
    let clone = remote.root().join("clone");
    git(
        remote.root(),
        &["clone", "--quiet", &remote.url(), clone.to_str().unwrap()],
    );
    git(&clone, &["checkout", "--quiet", "-b", "agent/t"]);
    for d in ["d0", "d1", "d2", "d3/deep", "ü dir"] {
        fs::create_dir_all(clone.join(d)).unwrap();
        for i in 0..8 {
            fs::write(
                clone.join(d).join(format!("f{i}.txt")),
                format!("{d} {i}\n"),
            )
            .unwrap();
        }
    }
    for (f, body) in [
        ("root.txt", "root\n"),
        ("sp ace.txt", "space\n"),
        ("ünï.txt", "uni\n"),
        (".hidden", "dot\n"),
        (".gitignore", "*.log\nignored-dir/\n"),
    ] {
        fs::write(clone.join(f), body).unwrap();
    }
    symlink("d0", clone.join("link")).unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "--quiet", "-m", "tree"]);
    safety::push(&clone, "agent/t", LIMIT).unwrap();
    (remote, clone)
}

/// Asserts the split check equals the serial one; returns whether it split.
fn same(clone: &Path) -> bool {
    let serial = safety::check(clone).unwrap();
    let split = safety::check_with(clone, SPLIT).unwrap();
    assert_eq!(split, serial, "split differs from serial");
    let parts = safety::content_parts(clone, SPLIT.jobs).unwrap();
    if let Some(parts) = &parts {
        assert_covers(clone, parts);
    }
    parts.is_some()
}

/// Every top-level name in the index or on disk is in exactly one part.
fn assert_covers(clone: &Path, parts: &[Vec<String>]) {
    let mut want: BTreeSet<String> = git(clone, &["ls-files", "-z"])
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(|p| p.split('/').next().unwrap().to_owned())
        .collect();
    for e in fs::read_dir(clone).unwrap() {
        let name = e.unwrap().file_name().into_string().unwrap();
        if name != ".git" {
            want.insert(name);
        }
    }
    let mut got: Vec<&String> = parts.iter().flatten().collect();
    got.sort();
    let unique: BTreeSet<String> = got.iter().map(|s| s.to_string()).collect();
    assert_eq!(got.len(), unique.len(), "a name is in two parts: {parts:?}");
    assert_eq!(unique, want);
}

fn statuses(clone: &Path) -> Vec<(String, String)> {
    safety::check_with(clone, SPLIT)
        .unwrap()
        .uncommitted
        .into_iter()
        .map(|c| (c.status, c.path))
        .collect()
}

#[test]
fn split_check_finds_every_kind_of_change() {
    let (_remote, c) = clone();
    assert!(same(&c));
    assert!(statuses(&c).is_empty());

    // Same size, mtime put back: only a content comparison sees it.
    let f = c.join("d1/f3.txt");
    let mtime = fs::metadata(&f).unwrap().modified().unwrap();
    fs::write(&f, "D1 3\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&f)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    fs::write(c.join("root.txt"), "root changed\n").unwrap();
    fs::write(c.join(".hidden"), "dot changed\n").unwrap();
    fs::write(c.join("sp ace.txt"), "space changed\n").unwrap();
    fs::remove_dir_all(c.join("d2")).unwrap(); // a whole directory gone
    fs::remove_file(c.join("d3/deep/f0.txt")).unwrap();
    fs::rename(c.join("d0/f1.txt"), c.join("ü dir/moved.txt")).unwrap();
    fs::create_dir_all(c.join("empty/inner")).unwrap();
    fs::create_dir_all(c.join("new dir")).unwrap();
    fs::write(c.join("new dir/n.txt"), "n").unwrap();
    fs::write(c.join(".new-dot"), "n").unwrap();
    fs::write(c.join("d1/x.log"), "ignored").unwrap();
    fs::create_dir_all(c.join("ignored-dir")).unwrap();
    fs::write(c.join("ignored-dir/y"), "ignored").unwrap();
    fs::remove_file(c.join("link")).unwrap();
    symlink("d1", c.join("link")).unwrap();
    symlink("nowhere", c.join("new-link")).unwrap();
    let p = c.join("ünï.txt");
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(same(&c), "split was not used");
    let got = statuses(&c);
    let has = |code: &str, path: &str| got.contains(&(code.to_owned(), path.to_owned()));
    for (code, path) in [
        (" M", "d1/f3.txt"),
        (" M", "root.txt"),
        (" M", ".hidden"),
        (" M", "sp ace.txt"),
        (" M", "ünï.txt"),
        (" M", "link"),
        (" D", "d2/f0.txt"),
        (" D", "d2/f7.txt"),
        (" D", "d3/deep/f0.txt"),
        (" D", "d0/f1.txt"),
        ("??", "ü dir/moved.txt"),
        ("??", "new dir/n.txt"),
        ("??", ".new-dot"),
        ("??", "new-link"),
    ] {
        assert!(has(code, path), "{code} {path} missing from {got:?}");
    }
    assert!(
        !got.iter()
            .any(|(_, p)| p.ends_with(".log") || p.starts_with("ignored-dir"))
    );
    assert!(!got.iter().any(|(_, p)| p.starts_with("empty")));
}

/// Small deterministic generator (no extra crates).
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn tracked(c: &Path) -> Vec<String> {
    git(c, &["ls-files", "-z"])
        .split('\0')
        .filter(|p| !p.is_empty() && c.join(p).is_file())
        .map(str::to_owned)
        .collect()
}

#[test]
// Sixty rounds: most of this file's git processes.
#[ignore = "heavy"]
fn split_and_serial_agree_on_random_changes() {
    let (_remote, c) = clone();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut rounds, mut split) = (0, 0);
    for round in 0..60 {
        git(&c, &["reset", "--quiet", "--hard"]);
        git(&c, &["clean", "-qfdx"]);
        for op in 0..1 + rng.below(6) {
            let files = tracked(&c);
            let f = c.join(&files[rng.below(files.len())]);
            let tops = [
                "d0",
                "d1",
                "d2",
                "d3",
                "ü dir",
                "new",
                "sp ace dir",
                ".dotdir",
            ];
            let top = c.join(tops[rng.below(tops.len())]);
            let name = format!("r{round}-{op} ü.txt");
            // Staging makes the check serial: only every eighth round.
            let kinds = if round % 8 == 7 { 15 } else { 13 };
            match rng.below(kinds) {
                0 => fs::write(&f, "appended\n").unwrap(),
                1 => {
                    let mtime = fs::metadata(&f).unwrap().modified().unwrap();
                    let mut body = fs::read(&f).unwrap();
                    body[0] ^= 0x20;
                    fs::write(&f, body).unwrap();
                    let t = mtime.max(SystemTime::UNIX_EPOCH + Duration::from_secs(1));
                    fs::File::options()
                        .write(true)
                        .open(&f)
                        .unwrap()
                        .set_modified(t)
                        .unwrap();
                }
                2 => fs::remove_file(&f).unwrap(),
                3 | 12 => {
                    let _ = fs::remove_dir_all(&top);
                }
                4 => {
                    fs::create_dir_all(&top).unwrap();
                    fs::write(top.join(&name), "new").unwrap();
                }
                5 => {
                    fs::create_dir_all(&top).unwrap();
                    fs::write(top.join(format!("{name}.log")), "ignored").unwrap();
                }
                6 => {
                    fs::create_dir_all(&top).unwrap();
                    fs::rename(&f, top.join(&name)).unwrap();
                }
                7 => fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap(),
                8 => {
                    fs::remove_file(&f).unwrap();
                    symlink("elsewhere", &f).unwrap();
                }
                9 => fs::create_dir_all(top.join("empty")).unwrap(),
                10 => fs::write(c.join(format!(".{name}")), "dot").unwrap(),
                11 => fs::write(c.join(&name), "root").unwrap(),
                13 => {
                    fs::write(&f, "staged\n").unwrap();
                    git(&c, &["add", "-A"]); // index differs from HEAD: serial
                }
                _ => {
                    fs::write(c.join(&name), "intent").unwrap();
                    git(&c, &["add", "-N", &name]); // intent-to-add: serial
                }
            }
        }
        rounds += 1;
        if same(&c) {
            split += 1;
        }
    }
    assert!(
        split >= rounds / 2,
        "split used in only {split} of {rounds}"
    );
}

#[test]
fn unusual_clones_are_checked_with_one_status() {
    let (_remote, c) = clone();
    let unsplit = |c: &Path| {
        assert!(!same(c), "split used");
    };
    assert_eq!(safety::content_parts(&c, 1).unwrap(), None);

    // Something staged (a rename is only reported whole by one status).
    git(&c, &["mv", "d0/f0.txt", "d1/renamed.txt"]);
    unsplit(&c);
    assert!(statuses(&c).contains(&("R ".to_owned(), "d1/renamed.txt".to_owned())));
    git(&c, &["reset", "--quiet", "--hard"]);

    // A submodule entry.
    let head = git(&c, &["rev-parse", "HEAD"]);
    git(
        &c,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},sub"),
        ],
    );
    git(&c, &["commit", "--quiet", "-m", "sub"]);
    fs::write(c.join("root.txt"), "x").unwrap();
    unsplit(&c);
    git(&c, &["reset", "--quiet", "--hard", "HEAD~1"]);

    // A sparse checkout.
    git(&c, &["sparse-checkout", "set", "d0"]);
    fs::write(c.join("root.txt"), "x").unwrap();
    unsplit(&c);
    git(&c, &["sparse-checkout", "disable"]);
    git(&c, &["reset", "--quiet", "--hard"]);
    unsplit(&c); // the sparse-checkout file is still there: stay careful
    fs::remove_file(c.join(".git/info/sparse-checkout")).unwrap();
    assert!(same(&c), "split not used once back to normal");

    // No commit yet.
    let fresh = c.parent().unwrap().join("fresh");
    git(c.parent().unwrap(), &["init", "--quiet", "fresh"]);
    fs::write(fresh.join("a"), "a").unwrap();
    fs::write(fresh.join("b"), "b").unwrap();
    unsplit(&fresh);
}

#[test]
fn submodule_work_blocks_and_a_pushed_submodule_does_not() {
    let (_remote, c) = clone();
    let lib = TestRemote::new();
    let sub = c.join("lib");
    git(
        &c,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            &lib.url(),
            "lib",
        ],
    );
    git(&c, &["commit", "--quiet", "-m", "add lib"]);
    safety::push(&c, "agent/t", LIMIT).unwrap();
    let r = safety::check(&c).unwrap();
    assert!(r.safe, "clean, pushed submodule: {r:#?}");

    // `ignore = all` hides a dirty submodule from a plain `git status`.
    git(&c, &["config", "submodule.lib.ignore", "all"]);
    fs::write(sub.join("edit.txt"), "x").unwrap();
    let r = safety::check(&c).unwrap();
    assert!(!r.safe, "{r:#?}");
    assert_eq!(r.submodules.len(), 1, "{r:#?}");
    assert!(
        r.loss_summary()
            .contains("submodule lib has work only here")
    );
    assert!(!r.push_would_fix());
    fs::remove_file(sub.join("edit.txt")).unwrap();

    // Committed in the submodule, gitlink committed and pushed, submodule not.
    git(&sub, &["switch", "--quiet", "-c", "feat"]);
    fs::write(sub.join("edit.txt"), "x").unwrap();
    git(&sub, &["add", "-A"]);
    git(&sub, &["commit", "--quiet", "-m", "only here"]);
    git(&c, &["add", "lib"]);
    git(&c, &["commit", "--quiet", "-m", "bump lib"]);
    safety::push(&c, "agent/t", LIMIT).unwrap();
    let r = safety::check(&c).unwrap();
    assert!(!r.safe, "{r:#?}");
    assert!(r.uncommitted.is_empty() && r.unpushed.is_empty(), "{r:#?}");
    assert_eq!(r.submodules[0].unpushed.len(), 1, "{r:#?}");
    assert!(
        r.loss_summary().contains("only here"),
        "{}",
        r.loss_summary()
    );
    assert!(r.pushable().is_empty());
}
