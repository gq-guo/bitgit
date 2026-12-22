//! Black-box checks of the `bitgit` binary. Also proves `gitx::testutil` is
//! usable from integration tests.

use std::process::Command;

use bitgit::gitx::testutil;

const SUBCOMMANDS: [&str; 9] = [
    "init",
    "run",
    "done",
    "status",
    "sync",
    "gc",
    "doctor",
    "skill",
    "upload-pack",
];

fn bitgit(args: &[&str]) -> std::process::Output {
    testutil::isolate();
    Command::new(env!("CARGO_BIN_EXE_bitgit"))
        .args(args)
        .output()
        .unwrap()
}

/// `bitgit <version> (<sha>[-dirty] <YYYY-MM-DD>)`, or `(unknown)` outside git.
fn version_ok(line: &str) -> bool {
    let Some(inner) = line
        .strip_prefix(&format!("bitgit {} (", env!("CARGO_PKG_VERSION")))
        .and_then(|r| r.strip_suffix(')'))
    else {
        return false;
    };
    if inner == "unknown" {
        return true;
    }
    let Some((sha, date)) = inner.split_once(' ') else {
        return false;
    };
    let sha = sha.strip_suffix("-dirty").unwrap_or(sha);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let d: Vec<&str> = date.split('-').collect();
    sha.len() >= 7
        && sha.bytes().all(|b| b.is_ascii_hexdigit())
        && d.len() == 3
        && d.iter().all(|p| digits(p))
        && [4, 2, 2] == [d[0].len(), d[1].len(), d[2].len()]
}

#[test]
fn version_names_the_commit() {
    let out = bitgit(&["--version"]);
    assert!(out.status.success());
    let line = String::from_utf8(out.stdout).unwrap();
    assert!(version_ok(line.trim_end()), "{line:?}");
    for good in [
        "bitgit <v> (abc1234 2026-01-01)",
        "bitgit <v> (abc1234-dirty 2026-01-01)",
        "bitgit <v> (unknown)",
    ] {
        assert!(version_ok(&good.replace("<v>", env!("CARGO_PKG_VERSION"))));
    }
    for bad in [
        "bitgit <v>",
        "bitgit <v> (abc1234)",
        "bitgit <v> (xyz 2026-01-01)",
    ] {
        assert!(!version_ok(&bad.replace("<v>", env!("CARGO_PKG_VERSION"))));
    }
}

#[test]
fn help_lists_every_subcommand() {
    let out = bitgit(&["--help"]);
    assert!(out.status.success());
    let help = String::from_utf8(out.stdout).unwrap();
    for cmd in SUBCOMMANDS {
        assert!(
            help.contains(&format!("  {cmd} ")),
            "{cmd} missing:\n{help}"
        );
    }
}

#[test]
fn task_id_is_positional_or_task_option() {
    for cmd in ["run", "done"] {
        let out = bitgit(&[cmd]);
        assert_eq!(out.status.code(), Some(2), "{cmd} without a task id");
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(err.contains("<TASK>"), "{err}");
        let both = bitgit(&[cmd, "T-1", "--task", "T-2"]);
        assert_eq!(both.status.code(), Some(2), "{cmd}: both forms at once");
    }
    let both = bitgit(&["status", "T-1", "--task", "T-2"]);
    assert_eq!(both.status.code(), Some(2));
}
