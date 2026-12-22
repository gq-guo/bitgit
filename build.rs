//! Embeds the source commit in `bitgit --version` as `BITGIT_COMMIT`:
//! `<short sha>[-dirty] <commit date>`, or `unknown` when the source is not a
//! git checkout or git is missing. Never fails the build.
//!
//! A source archive has no `.git`: packagers building from one can set
//! `BITGIT_BUILD_COMMIT` (e.g. the tag, `vX.Y.Z`), used as is when it is
//! short and printable. Release builds run in a git checkout and need none.

use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo");
    let dir = Path::new(&dir);
    // Sources that make the tree dirty; untracked files and docs outside
    // these only show once the index changes.
    for p in [
        "build.rs",
        "Cargo.toml",
        "Cargo.lock",
        "src",
        "tests",
        "skills",
    ] {
        println!("cargo:rerun-if-changed={p}");
    }
    // HEAD, the branch it points to and the index, wherever this checkout
    // keeps them (in a worktree `.git` is a file). Missing paths are skipped:
    // cargo would rerun the script on every build for them.
    let mut watch = vec![
        "HEAD".to_owned(),
        "index".to_owned(),
        "packed-refs".to_owned(),
    ];
    if let Some(r) = git(dir, &["symbolic-ref", "--quiet", "HEAD"]) {
        watch.push(r);
    }
    for w in &watch {
        let args = ["rev-parse", "--path-format=absolute", "--git-path", w];
        if let Some(p) = git(dir, &args).filter(|p| Path::new(p).exists()) {
            println!("cargo:rerun-if-changed={p}");
        }
    }

    println!("cargo:rerun-if-env-changed=BITGIT_BUILD_COMMIT");
    let given = std::env::var("BITGIT_BUILD_COMMIT").ok().filter(|v| {
        !v.is_empty() && v.len() <= 64 && v.chars().all(|c| c.is_ascii_graphic() || c == ' ')
    });
    let info = given.or_else(|| {
        let sha = git(dir, &["rev-parse", "--short", "HEAD"])?;
        let date = git(dir, &["log", "-1", "--format=%cd", "--date=short", "HEAD"])?;
        let status = git(dir, &["status", "--porcelain", "--untracked-files=no"])?;
        let dirty = if status.is_empty() { "" } else { "-dirty" };
        Some(format!("{sha}{dirty} {date}"))
    });
    println!(
        "cargo:rustc-env=BITGIT_COMMIT={}",
        info.unwrap_or_else(|| "unknown".to_owned())
    );
}
