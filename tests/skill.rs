//! `bitgit skill install`, with HOME pointed at a temp directory.

use std::path::Path;
use std::process::{Command, Output};

use bitgit::gitx::testutil::{self, TestDir};

const SKILL: &str = include_str!("../skills/bitgit/SKILL.md");

fn install(home: &Path, args: &[&str]) -> Output {
    testutil::isolate();
    Command::new(env!("CARGO_BIN_EXE_bitgit"))
        .args(["skill", "install"])
        .args(args)
        .env("HOME", home)
        .env("BITGIT_HOME", home.join(".bitgit"))
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

#[test]
fn without_a_known_directory_it_lists_them_and_creates_nothing() {
    let home = TestDir::new();
    let out = install(home.path(), &[]);
    assert_eq!(out.status.code(), Some(1));
    let t = text(&out);
    assert!(
        t.contains("none of the known agent skills directories exists")
            && t.contains("--dir")
            && t.contains(".claude/skills")
            && t.contains(".gemini/config/skills"),
        "{t}"
    );
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0, "{t}");
}

#[test]
fn installs_into_the_known_directories_that_exist_then_is_idempotent() {
    let home = TestDir::new();
    let (claude, agents) = (
        home.path().join(".claude/skills"),
        home.path().join(".agents/skills"),
    );
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::create_dir_all(&agents).unwrap();
    let out = install(home.path(), &[]);
    assert!(out.status.success(), "{}", text(&out));
    for d in [&claude, &agents] {
        assert_eq!(read(&d.join("bitgit/SKILL.md")), SKILL);
    }
    assert!(!home.path().join(".gemini").exists());
    assert_eq!(
        text(&out).matches(": installed").count(),
        2,
        "{}",
        text(&out)
    );
    let out = install(home.path(), &[]);
    assert!(out.status.success());
    assert_eq!(
        text(&out).matches(": up to date").count(),
        2,
        "{}",
        text(&out)
    );
}

#[test]
fn stale_copies_are_updated_foreign_ones_need_force_links_are_left_alone() {
    let home = TestDir::new();
    let claude = home.path().join(".claude/skills");
    let agents = home.path().join(".agents/skills");
    let gemini = home.path().join(".gemini/config/skills");
    for d in [&claude, &agents, &gemini] {
        std::fs::create_dir_all(d.join("bitgit")).unwrap();
    }
    std::fs::write(
        claude.join("bitgit/SKILL.md"),
        "---\nname: bitgit\n---\nold\n",
    )
    .unwrap();
    let foreign = "---\nname: someone-else\n---\nmine\n";
    std::fs::write(agents.join("bitgit/SKILL.md"), foreign).unwrap();
    // A link, as the manual install makes.
    let src = home.path().join("checkout/skills/bitgit");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("SKILL.md"), "---\nname: bitgit\n---\nlinked\n").unwrap();
    std::fs::remove_dir(gemini.join("bitgit")).unwrap();
    std::os::unix::fs::symlink(&src, gemini.join("bitgit")).unwrap();

    let out = install(home.path(), &[]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(
        t.contains("bitgit did not write") && t.contains("--force"),
        "{t}"
    );
    assert!(t.contains("left alone (it follows its source)"), "{t}");
    assert_eq!(
        read(&claude.join("bitgit/SKILL.md")),
        SKILL,
        "stale copy updated"
    );
    assert_eq!(
        read(&agents.join("bitgit/SKILL.md")),
        foreign,
        "foreign kept"
    );
    assert!(
        gemini
            .join("bitgit")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        read(&src.join("SKILL.md")),
        "---\nname: bitgit\n---\nlinked\n"
    );

    let dir = agents.to_string_lossy();
    let out = install(home.path(), &["--force", "--dir", &dir]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(read(&agents.join("bitgit/SKILL.md")), SKILL);
}

#[test]
fn dir_option_creates_the_directory() {
    let home = TestDir::new();
    let d = home.path().join("custom/skills");
    let out = install(home.path(), &["--dir", &d.to_string_lossy()]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(read(&d.join("bitgit/SKILL.md")), SKILL);
    let leftovers: Vec<_> = std::fs::read_dir(d.join("bitgit"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(leftovers, ["SKILL.md"]);
}
