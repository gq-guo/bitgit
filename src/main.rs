use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    let cli = bitgit::cli::Cli::parse();
    if !matches!(cli.command, bitgit::cli::Command::UploadPack(_)) {
        // A closed stdout (`bitgit run … | head -1`) ends bitgit quietly by
        // SIGPIPE, like git, instead of println! panicking with exit 101.
        // Every write is crash-safe (tmp + rename, flock). upload-pack keeps
        // Rust's default: it never writes stdout and execs git upload-pack.
        // SAFETY: single-threaded here; only changes this signal's disposition.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    match bitgit::cli::dispatch(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = err.report(&mut std::io::stderr().lock());
            ExitCode::from(u8::try_from(err.code).ok().filter(|c| *c != 0).unwrap_or(1))
        }
    }
}
