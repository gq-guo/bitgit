//! Waiting lines for network steps on stderr.
//!
//! - stderr not a terminal (agents, pipes, CI): one plain line when a step
//!   starts and one when it ends, e.g. `bitgit: pushing api: agent/x` then
//!   `bitgit: pushing api: agent/x: done in 1.2s`.
//! - stderr a terminal: one live line, redrawn in place with a turning mark
//!   and the seconds waited (`⠙ pushing api: agent/x … 3s`, or `pushing 3
//!   repos … 4s` while several run in parallel); each step that ends leaves
//!   its end line above it.
//!
//! No percentages: every step is one network round trip with nothing to
//! measure. All of bitgit's stderr lines go through here ([`line`]), so
//! threads never write over each other or over the live line.

use std::fmt::Display;
use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::diag::redact;

const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const TICK: Duration = Duration::from_millis(100);

/// One output stream with its running steps.
pub struct Progress {
    tty: bool,
    state: Mutex<State>,
}

struct State {
    out: Box<dyn Write + Send>,
    /// `(id, verb, item, started)` of the running steps, oldest first.
    active: Vec<(u64, String, String, Instant)>,
    next: u64,
    ticking: bool,
    frame: usize,
}

/// A running step; it ends as failed if dropped without [`Step::done`].
pub struct Step {
    progress: Arc<Progress>,
    id: u64,
    ended: bool,
}

fn global() -> &'static Arc<Progress> {
    static GLOBAL: OnceLock<Arc<Progress>> = OnceLock::new();
    GLOBAL.get_or_init(|| Progress::new(Box::new(io::stderr()), io::stderr().is_terminal()))
}

/// Starts a step on stderr, e.g. `step("pushing", "api: agent/x")`.
pub fn step(verb: &str, item: impl Display) -> Step {
    global().begin(verb, item)
}

/// Prints a finished line on stderr (above the live line, if any).
pub fn line(text: &str) {
    global().print(text);
}

impl Progress {
    /// `tty`: draw the live line (only for a terminal).
    pub fn new(out: Box<dyn Write + Send>, tty: bool) -> Arc<Progress> {
        Arc::new(Progress {
            tty,
            state: Mutex::new(State {
                out,
                active: Vec::new(),
                next: 0,
                ticking: false,
                frame: 0,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn begin(self: &Arc<Self>, verb: &str, item: impl Display) -> Step {
        let item = redact(&item.to_string());
        let mut s = self.lock();
        let id = s.next;
        s.next += 1;
        s.active
            .push((id, verb.to_owned(), item.clone(), Instant::now()));
        if self.tty {
            if !s.ticking {
                s.ticking = true;
                let p = Arc::clone(self);
                std::thread::spawn(move || p.tick());
            }
            s.draw();
        } else {
            let _ = writeln!(s.out, "bitgit: {verb} {item}");
        }
        Step {
            progress: Arc::clone(self),
            id,
            ended: false,
        }
    }

    pub fn print(&self, text: &str) {
        let mut s = self.lock();
        s.finished(self.tty, text);
    }

    fn end(&self, id: u64, ok: bool) {
        let mut s = self.lock();
        let Some(i) = s.active.iter().position(|a| a.0 == id) else {
            return;
        };
        let (_, verb, item, started) = s.active.remove(i);
        let how = if ok { "done in" } else { "failed after" };
        let secs = started.elapsed().as_secs_f64();
        s.finished(
            self.tty,
            &format!("bitgit: {verb} {item}: {how} {secs:.1}s"),
        );
    }

    /// Redraws the live line until no step runs.
    fn tick(&self) {
        loop {
            std::thread::sleep(TICK);
            let mut s = self.lock();
            if s.active.is_empty() {
                s.ticking = false;
                return;
            }
            s.frame += 1;
            s.draw();
        }
    }
}

impl State {
    /// Writes `text` as a line of its own, keeping the live line below it.
    fn finished(&mut self, tty: bool, text: &str) {
        if tty {
            let _ = write!(self.out, "\r\x1b[2K{text}\n");
            if !self.active.is_empty() {
                self.draw();
            }
        } else {
            let _ = writeln!(self.out, "{text}");
        }
        let _ = self.out.flush();
    }

    fn draw(&mut self) {
        let Some((_, verb, item, first)) = self.active.first() else {
            return;
        };
        let what = match self.active.len() {
            1 => format!("{verb} {item}"),
            n if self.active.iter().all(|a| &a.1 == verb) => format!("{verb} {n} repos"),
            n => format!("{n} steps"),
        };
        let mark = FRAMES[self.frame % FRAMES.len()];
        let secs = first.elapsed().as_secs();
        let _ = write!(self.out, "\r\x1b[2K{mark} {what} … {secs}s");
        let _ = self.out.flush();
    }
}

impl Step {
    pub fn done(mut self, ok: bool) {
        self.ended = true;
        self.progress.end(self.id, ok);
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        if !self.ended {
            self.progress.end(self.id, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shared buffer to read back what was written.
    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Buf {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// Two parallel steps (one fails by being dropped) and a plain line.
    fn exercise(p: &Arc<Progress>) {
        std::thread::scope(|s| {
            s.spawn(|| {
                let st = p.begin("pushing", "api: agent/x");
                std::thread::sleep(Duration::from_millis(250));
                st.done(true);
            });
            s.spawn(|| {
                let _st = p.begin("pushing", "web: https://u:tok@h/x");
                std::thread::sleep(Duration::from_millis(150));
            });
        });
        p.print("bitgit: warning: something");
    }

    #[test]
    fn plain_lines_without_a_terminal() {
        let buf = Buf::default();
        let p = Progress::new(Box::new(buf.clone()), false);
        exercise(&p);
        let text = buf.text();
        assert!(!text.contains('\r') && !text.contains('\x1b'), "{text:?}");
        let mut lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.pop(), Some("bitgit: warning: something"));
        lines.sort();
        assert_eq!(lines.len(), 4, "{text}");
        assert_eq!(lines[0], "bitgit: pushing api: agent/x");
        assert!(lines[1].starts_with("bitgit: pushing api: agent/x: done in "));
        assert_eq!(lines[2], "bitgit: pushing web: https://***@h/x");
        assert!(lines[3].starts_with("bitgit: pushing web: https://***@h/x: failed after "));
    }

    #[test]
    fn live_line_on_a_terminal_ends_cleared() {
        let buf = Buf::default();
        let p = Progress::new(Box::new(buf.clone()), true);
        exercise(&p);
        let text = buf.text();
        assert!(text.contains("pushing 2 repos … 0s"), "{text:?}");
        assert!(text.contains(" pushing api: agent/x … 0s"), "{text:?}");
        assert!(text.contains("\r\x1b[2Kbitgit: pushing api: agent/x: done in "));
        assert!(text.contains("bitgit: pushing web: https://***@h/x: failed after "));
        assert!(!text.contains("tok"), "{text:?}");
        // The live line is gone: the output ends with a finished line.
        assert!(
            text.ends_with("\r\x1b[2Kbitgit: warning: something\n"),
            "{text:?}"
        );
    }
}
