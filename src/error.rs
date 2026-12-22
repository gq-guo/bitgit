//! Command-level error carrying the stderr contract: on failure,
//! the first stderr line is the reason, the second is a command to run next.
//! Anything after those two lines is free-form detail.

use std::fmt;
use std::io::{self, Write};

use crate::diag::redact;

/// Hint used when an error has no more specific suggestion.
pub const DEFAULT_HINT: &str = "bitgit doctor";

/// Hint for any failure caused by a full disk.
pub const DISK_FULL_HINT: &str = "free some disk space, then retry";

/// Whether a full disk (ENOSPC) is anywhere in `err`'s source chain.
pub fn is_disk_full(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(err);
    while let Some(e) = next {
        // By kind: a wrapped error (tempfile's, with the path) has no OS code.
        if e.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::StorageFull)
        {
            return true;
        }
        next = e.source();
    }
    false
}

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
    /// A full disk caused it: set by the conversion from the source error,
    /// and kept when a caller changes the hint.
    pub disk_full: bool,
    /// With `--json`: what the command got done before failing, printed on
    /// stdout with this error added as `error`.
    pub partial: Option<serde_json::Value>,
}

impl Error {
    /// Exit code 1, the given reason and hint.
    pub fn new(reason: impl Into<String>, hint: impl Into<String>) -> Self {
        Error {
            reason: reason.into(),
            hint: hint.into(),
            detail: None,
            code: 1,
            disk_full: false,
            partial: None,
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

    /// Attaches the partial `--json` result (a serializable object).
    pub fn with_partial(mut self, partial: impl serde::Serialize) -> Self {
        self.partial = serde_json::to_value(partial).ok();
        self
    }

    /// `{"reason", "hint", "detail"?}`, redacted and one-line like [`Error::report`].
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "reason": redact(&one_line(&self.reason)),
            "hint": redact(&one_line(&self.hint)),
        });
        if let Some(d) = &self.detail {
            v["detail"] = redact(d.trim_end()).into();
        }
        v
    }

    /// The `--json` failure object: the attached partial result, else
    /// `base`, with `error` added.
    pub fn json_object(&self, base: serde_json::Value) -> serde_json::Value {
        let mut out = match self.partial.clone() {
            Some(serde_json::Value::Object(o)) => o,
            _ => base.as_object().cloned().unwrap_or_default(),
        };
        out.insert("error".into(), self.to_json());
        serde_json::Value::Object(out)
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

/// Any `std::error::Error` or `anyhow::Error` converts with the default
/// hint, or [`DISK_FULL_HINT`] when a full disk caused it.
impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(err: E) -> Self {
        let err = err.into();
        let disk_full = err.chain().any(is_disk_full);
        let hint = match disk_full {
            true => DISK_FULL_HINT,
            false => DEFAULT_HINT,
        };
        // `{:#}` joins the context chain as "outer: inner: root".
        Error {
            disk_full,
            ..Error::new(format!("{err:#}"), hint)
        }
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
        let j = e.to_json().to_string();
        assert!(
            !j.contains("SECRET") && j.contains("https://***@h/x"),
            "{j}"
        );
    }

    #[test]
    fn json_object_adds_error_to_the_partial_or_the_base() {
        let base = serde_json::json!({"task": "T"});
        let e = Error::new("boom\nx", "bitgit doctor");
        assert_eq!(
            e.json_object(base.clone()),
            serde_json::json!({"task": "T", "error": {"reason": "boom; x", "hint": "bitgit doctor"}})
        );
        let e = e
            .with_detail("d\n")
            .with_partial(serde_json::json!({"repos": []}));
        assert_eq!(
            e.json_object(base),
            serde_json::json!({"repos": [], "error": {"reason": "boom; x", "hint": "bitgit doctor", "detail": "d"}})
        );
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

    #[test]
    fn a_full_disk_says_so_in_the_hint() {
        let full = || std::io::Error::from_raw_os_error(libc::ENOSPC);
        let e: Error = full().into();
        assert_eq!(e.hint, DISK_FULL_HINT);
        assert!(e.disk_full);
        assert!(e.with_hint("x").disk_full, "a new hint keeps the mark");
        assert!(!Error::from(std::io::Error::other("x")).disk_full);
        let e: Error = anyhow::Error::new(full()).context("writing x").into();
        assert_eq!(e.hint, DISK_FULL_HINT);
        let e: Error = crate::manifest::ManifestError::Io {
            path: "m".into(),
            source: full(),
        }
        .into();
        assert_eq!(e.hint, DISK_FULL_HINT);
        // tempfile's error: the kind is kept, the OS code is not.
        let wrapped = std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            format!("{} at path \"x\"", full()),
        );
        let e: Error = wrapped.into();
        assert_eq!(e.hint, DISK_FULL_HINT);
        // An explicit hint still wins.
        let r: std::result::Result<(), std::io::Error> = Err(full());
        assert_eq!(r.hint("bitgit gc").unwrap_err().hint, "bitgit gc");
    }
}
