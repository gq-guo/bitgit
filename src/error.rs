//! Command-level error carrying the stderr contract: on failure,
//! the first stderr line is the reason, the second is a command to run next.
//! Anything after those two lines is free-form detail.

use std::fmt;
use std::io::{self, Write};

use crate::diag::redact;

/// Hint used when an error has no more specific suggestion.
pub const DEFAULT_HINT: &str = "bitgit doctor";

/// Result alias for command entry points.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// A user-facing failure: reason line, hint line, optional detail, exit code.
///
/// It deliberately does not implement `std::error::Error`, so that `?`
/// converts any `std::error::Error` (and `anyhow::Error`) into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub reason: String,
    pub hint: String,
    pub detail: Option<String>,
    pub code: i32,
}

impl Error {
    /// Exit code 1, the given reason and hint.
    pub fn new(reason: impl Into<String>, hint: impl Into<String>) -> Self {
        Error {
            reason: reason.into(),
            hint: hint.into(),
            detail: None,
            code: 1,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    /// Extra lines printed after the reason and hint (e.g. a file list).
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn with_code(mut self, code: i32) -> Self {
        self.code = code;
        self
    }

    /// Writes the error in that format. Reason and hint are each forced
    /// onto a single line so that line 2 is always the hint. Credentials in
    /// URLs are redacted ([`crate::diag::redact`]).
    pub fn report(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "bitgit: {}", redact(&one_line(&self.reason)))?;
        writeln!(w, "hint: {}", redact(&one_line(&self.hint)))?;
        if let Some(detail) = &self.detail {
            writeln!(w, "{}", redact(detail.trim_end()))?;
        }
        Ok(())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

/// Any `std::error::Error` or `anyhow::Error` converts with the default hint.
impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(err: E) -> Self {
        // `{:#}` joins the context chain as "outer: inner: root".
        Error::new(format!("{:#}", err.into()), DEFAULT_HINT)
    }
}

/// Lets any fallible call attach a hint: `store.fetch().hint("bitgit doctor")?`.
pub trait HintExt<T> {
    fn hint(self, hint: impl Into<String>) -> Result<T>;
}

impl<T, E: Into<Error>> HintExt<T> for std::result::Result<T, E> {
    fn hint(self, hint: impl Into<String>) -> Result<T> {
        self.map_err(|e| e.into().with_hint(hint))
    }
}

fn one_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(e: &Error) -> String {
        let mut buf = Vec::new();
        e.report(&mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn report_is_reason_then_hint() {
        let e = Error::new("store is locked", "bitgit doctor");
        assert_eq!(render(&e), "bitgit: store is locked\nhint: bitgit doctor\n");
    }

    #[test]
    fn multiline_reason_stays_on_line_one_and_detail_follows() {
        let e = Error::new("fetch failed\nfatal: x\n\n", "bitgit run --task T --fresh")
            .with_detail("a.txt\nb.txt\n");
        assert_eq!(
            render(&e),
            "bitgit: fetch failed; fatal: x\nhint: bitgit run --task T --fresh\na.txt\nb.txt\n"
        );
    }

    #[test]
    fn report_redacts_url_credentials() {
        let e = Error::new(
            "cannot fetch https://u:SECRET@h/x",
            "git ls-remote https://SECRET@h/x",
        )
        .with_detail("fatal: https://u:SECRET@h/x: 403");
        let out = render(&e);
        assert!(!out.contains("SECRET"), "{out}");
        assert!(out.contains("https://***@h/x"), "{out}");
    }

    #[test]
    fn conversions_and_hint_ext() {
        let io = std::io::Error::other("disk full");
        let e: Error = io.into();
        assert_eq!(e.reason, "disk full");
        assert_eq!(e.hint, DEFAULT_HINT);
        assert_eq!(e.code, 1);

        let r: std::result::Result<(), anyhow::Error> =
            Err(anyhow::anyhow!("root").context("outer"));
        let e = r.hint("bitgit gc").unwrap_err();
        assert_eq!(e.reason, "outer: root");
        assert_eq!(e.hint, "bitgit gc");
    }
}
