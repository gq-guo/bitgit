//! ssh options for bitgit's own remote git calls: the Store's fetch and
//! `ls-remote`, and `done`'s `ls-remote` and push. Never for the git an
//! agent runs in a task clone.
//!
//! `GIT_SSH_COMMAND` becomes `ssh -o BatchMode=yes` plus connection reuse
//! (`ControlMaster=auto`, `ControlPersist=60s`, sockets in
//! `<BITGIT_HOME>/ssh/`): one ssh handshake (about 2 s to GitHub) serves the
//! calls of the next minute. Nothing is added when the user chose their own
//! ssh (`core.sshCommand`, `GIT_SSH`, `GIT_SSH_COMMAND`) or set
//! `BITGIT_SSH_MUX=0`. Reuse alone is left out when the socket path would
//! not fit a unix socket address or contains a `"`. The user's `~/.ssh/config` and keys are
//! neither read nor changed.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::gitx::Git;

/// `BITGIT_SSH_MUX=0` turns both reuse and `BatchMode` off.
pub const SWITCH: &str = "BITGIT_SSH_MUX";

/// `sun_path` size, terminating NUL included.
const SUN_PATH: usize = if cfg!(target_os = "linux") { 108 } else { 104 };

/// `/%C` (40 hex digits) and the `.XXXXXXXXXXXXXXXX` ssh appends while
/// it sets up the master.
const SOCKET_NAME: usize = 1 + 40 + 17;

static HOME: OnceLock<PathBuf> = OnceLock::new();

/// Turns the options on for this process, with sockets under `home`.
/// Until it is called (library use, tests) nothing is added.
pub fn enable(home: &Path) {
    let _ = HOME.set(home.to_owned());
}

/// The `GIT_SSH_COMMAND` for a remote git call in `dir` (`None`: no repo),
/// or `None` to leave ssh as the user has it.
pub fn command(dir: Option<&Path>) -> Option<String> {
    let home = HOME.get()?;
    if std::env::var_os(SWITCH).is_some_and(|v| v == "0")
        || ["GIT_SSH", "GIT_SSH_COMMAND"]
            .iter()
            .any(|k| std::env::var_os(k).is_some())
    {
        return None;
    }
    let git = match dir {
        Some(d) => Git::new(d),
        None => Git::without_dir(),
    };
    // Any scope: system, global, the repo's own. Unsure: leave it alone.
    if git
        .args(["config", "--get", "core.sshCommand"])
        .succeeds()
        .unwrap_or(true)
    {
        return None;
    }
    let mut cmd = String::from("ssh -o BatchMode=yes");
    if let Some(path) = socket_dir(home).as_deref().and_then(control_path) {
        cmd.push_str(" -o ControlMaster=auto -o ");
        cmd.push_str(&quote(&path));
        cmd.push_str(" -o ControlPersist=60s");
    }
    Some(cmd)
}

/// `<home>/ssh`, created private, if its sockets fit `sun_path`.
fn socket_dir(home: &Path) -> Option<String> {
    let dir = home.join("ssh");
    let s = dir.to_str()?;
    if !fits(s) {
        return None;
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .ok()?;
    Some(s.to_owned())
}

/// The `ControlPath` option for sockets in `dir`, as ssh splits an `-o`
/// value again: double-quoted around whitespace or `'`; `None` (no reuse)
/// for a `"`, which ssh cannot take inside quotes.
fn control_path(dir: &str) -> Option<String> {
    if dir.contains('"') {
        return None;
    }
    let path = format!("{}/%C", dir.replace('%', "%%"));
    Some(if path.contains(|c: char| c.is_whitespace() || c == '\'') {
        format!("ControlPath=\"{path}\"")
    } else {
        format!("ControlPath={path}")
    })
}

fn fits(dir: &str) -> bool {
    dir.len() + SOCKET_NAME < SUN_PATH
}

/// Single-quoted for the shell git runs `GIT_SSH_COMMAND` with.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Added to the error of a remote git call made with `BatchMode=yes` when
/// ssh gave up on something it would otherwise have asked about.
pub fn hint(stderr: &str) -> Option<&'static str> {
    const ASKS: [&str; 3] = [
        "Permission denied (publickey",
        "Host key verification failed",
        "passphrase",
    ];
    ASKS.iter().any(|a| stderr.contains(a)).then_some(
        "bitgit runs ssh with BatchMode=yes, so ssh cannot ask for a key passphrase or whether to trust \
         a new host. If it needs to: add the key to ssh-agent (ssh-add), connect once with plain ssh to \
         accept the host key, or set BITGIT_SSH_MUX=0",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_paths_must_fit() {
        assert!(fits("/Users/someone/.bitgit/ssh"));
        assert!(!fits(&format!("/{}", "x".repeat(SUN_PATH - SOCKET_NAME))));
    }

    #[test]
    fn quoting_survives_the_shell() {
        assert_eq!(quote("a b'c"), r"'a b'\''c'");
    }

    #[test]
    fn control_path_survives_ssh_splitting() {
        assert_eq!(control_path("/h/ssh").unwrap(), "ControlPath=/h/ssh/%C");
        assert_eq!(control_path("/a%b").unwrap(), "ControlPath=/a%%b/%C");
        assert_eq!(control_path("/x\"y"), None);
        // ssh -G prints the parsed config and connects nowhere.
        for dir in ["/My Disk/ssh", "/o'n/ssh", "/t\tab/ssh", "/plain/ssh"] {
            let opt = control_path(dir).unwrap();
            let out = std::process::Command::new("ssh")
                .args(["-F", "/dev/null", "-G", "-o", &opt, "localhost"])
                .output()
                .unwrap();
            let config = String::from_utf8_lossy(&out.stdout);
            assert!(
                config
                    .lines()
                    .any(|l| l.starts_with(&format!("controlpath {dir}/"))),
                "{opt}: {out:?}"
            );
        }
    }

    #[test]
    fn hints_only_for_what_ssh_would_have_asked() {
        assert!(hint("git@github.com: Permission denied (publickey).").is_some());
        assert!(hint("Host key verification failed.").is_some());
        assert!(hint("fatal: repository not found").is_none());
    }
}
