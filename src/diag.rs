//! Diagnostics for humans. Everything here goes to stderr: stdout is reserved
//! for command results, and for `bitgit upload-pack` it is the git protocol
//! channel, so no diagnostic may ever reach it.
//!
//! Every message passes through [`redact`]: remote URLs may carry tokens
//! (`https://user:token@host/...`), which must never reach a terminal or log.

use std::fmt::Display;

/// Progress or status message, e.g. `bitgit: fetching origin`.
pub fn info(msg: impl Display) {
    crate::progress::line(&format!("bitgit: {}", redact(&msg.to_string())));
}

/// Non-fatal problem, e.g. a failed fetch that falls back to stale data.
pub fn warn(msg: impl Display) {
    crate::progress::line(&format!("bitgit: warning: {}", redact(&msg.to_string())));
}

/// Replaces the user info of every `scheme://user[:password]@host` in `text`
/// with `***`, e.g. `https://***@github.com/org/api.git`. SCP-style
/// addresses (`git@host:path`) carry no password and are left alone.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c == '/' || c.is_whitespace() || "'\"<>`".contains(c))
            .unwrap_or(tail.len());
        rest = match tail[..end].rfind('@') {
            Some(at) => {
                out.push_str("***");
                &tail[at..]
            }
            None => tail,
        };
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redacts_userinfo_of_every_url() {
        assert_eq!(
            redact("https://x:tok@github.com/a/b.git"),
            "https://***@github.com/a/b.git"
        );
        assert_eq!(
            redact("cannot fetch 'https://tok@h:8/a' and ssh://git@h/b."),
            "cannot fetch 'https://***@h:8/a' and ssh://***@h/b."
        );
        assert_eq!(redact("https://u:p@h"), "https://***@h");
        for same in [
            "git@github.com:a/b.git",
            "https://github.com/a@b",
            "/srv/x.git",
            "a://",
            "",
        ] {
            assert_eq!(redact(same), same);
        }
    }
}
