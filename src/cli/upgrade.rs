//! `bitgit upgrade [--check]`: asks the release repository for
//! its newest `v*` tag now, and upgrades the way bitgit was installed
//! (Homebrew, a source checkout, `cargo install --git`). Afterwards it runs
//! `bitgit doctor --fix` with the new binary, so git config of templates and
//! task clones points at a bitgit that exists.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::diag;
use crate::error::{Error, HintExt, Result};
use crate::gitx::Git;
use crate::paths::Paths;
use crate::update::{self, Install, Version};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Only report the current and latest version and how it would upgrade
    #[arg(long)]
    pub check: bool,
}

/// What `bitgit upgrade` would do.
struct Plan {
    install: Install,
    exe: PathBuf,
    /// The command to run; `None` when the install method is unknown.
    argv: Option<Vec<String>>,
}

fn plan(url: &str, latest: Version) -> Result<Plan> {
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .hint("bitgit doctor")?;
    let install = update::detect(
        &exe,
        Path::new(crate::SOURCE_DIR),
        update::cargo_home().as_deref(),
    );
    let argv = update::upgrade_command(&install, url, latest);
    Ok(Plan { install, exe, argv })
}

/// The commit this binary was built from (`BITGIT_COMMIT` without `-dirty`
/// and date), if known.
fn built_commit() -> Option<&'static str> {
    let sha = env!("BITGIT_COMMIT").split(' ').next()?;
    let sha = sha.strip_suffix("-dirty").unwrap_or(sha);
    (sha != "unknown").then_some(sha)
}

fn manual(url: &str, latest: Version) -> String {
    format!(
        "brew upgrade bitgit (Homebrew), or {} (cargo)",
        update::upgrade_command(&Install::Cargo, url, latest)
            .unwrap_or_default()
            .join(" ")
    )
}

/// Runs one upgrade command, printing it first, as a failure the user can
/// try again by hand.
fn run_command(argv: &[String]) -> Result<()> {
    let command = argv.join(" ");
    diag::info(format!("running: {command}"));
    let status = Command::new(&argv[0])
        .args(&argv[1..])
        .status()
        .map_err(|e| Error::new(format!("cannot run {}: {e}", argv[0]), command.clone()))?;
    if !status.success() {
        return Err(Error::new(
            format!("{command} failed ({status})"),
            command.clone(),
        ));
    }
    Ok(())
}

pub fn run(args: Args) -> Result<()> {
    let paths = Paths::from_env().hint("set BITGIT_HOME to an absolute path")?;
    let settings = update::Settings::load(&paths).map_err(|e| Error::new(e, "bitgit doctor"))?;
    let url = settings.url.as_str();
    let current = Version::current();

    let step = crate::progress::step("listing releases at", url);
    let found = update::check_now(&paths, url);
    step.done(found.is_ok());
    let latest = found
        .map_err(|why| {
            Error::new(
                format!("cannot list the tags of {url}: {why}"),
                format!("git ls-remote --tags {url}"),
            )
        })?
        .ok_or_else(|| {
            Error::new(
                format!("{url} has no release tags (v<major>.<minor>.<patch>)"),
                format!("git ls-remote --tags {url}"),
            )
        })?;
    let plan = plan(url, latest)?;
    let newer = latest > current;

    // Source checkout: is there anything new to build?
    let source_head = match &plan.install {
        Install::Source(dir) => Git::new(dir).args(["rev-parse", "HEAD"]).read().ok(),
        _ => None,
    };
    let source_is_built =
        matches!((&source_head, built_commit()), (Some(h), Some(b)) if h.starts_with(b));

    println!("current  {}", crate::VERSION);
    println!(
        "latest   {latest}{}",
        if newer { "" } else { " (up to date)" }
    );
    let how = match &plan.install {
        Install::Homebrew => format!("Homebrew ({})", plan.exe.display()),
        Install::Source(dir) => format!(
            "source checkout {} (at {}, built from {})",
            dir.display(),
            source_head
                .as_deref()
                .map_or("?", |h| &h[..h.len().min(12)]),
            built_commit().unwrap_or("an unknown commit"),
        ),
        Install::Cargo => format!("cargo install ({})", plan.exe.display()),
        Install::Unknown => format!("unknown ({})", plan.exe.display()),
    };
    println!("install  {how}");
    let command = match &plan.argv {
        Some(argv) => argv.join(" "),
        None => manual(url, latest),
    };
    if newer {
        println!("upgrade  {command}");
    }
    if args.check || !newer {
        return Ok(());
    }

    let Some(argv) = plan.argv else {
        return Err(Error::new(
            format!(
                "cannot tell how {} was installed; not upgrading",
                plan.exe.display()
            ),
            manual(url, latest),
        ));
    };
    if let (Install::Source(dir), true) = (&plan.install, source_is_built) {
        return Err(Error::new(
            format!(
                "{} is still at the commit this bitgit was built from; there is nothing new to install",
                dir.display()
            ),
            format!(
                "git -C {} pull, then bitgit upgrade",
                super::common::shell_quote(&dir.display().to_string())
            ),
        ));
    }

    // Resolve before upgrading: a Homebrew upgrade removes this binary.
    let stable = update::stable_exe().ok();
    run_command(&argv)?;

    // A Homebrew tap is a git clone, and `brew upgrade` reads it as of the
    // last `brew update`. Homebrew throttles that refresh, so a tap fetched
    // before the release makes `brew upgrade bitgit` answer "already
    // installed" and still exit 0. `bin/bitgit` then still points at the old
    // keg: refresh the tap, and try the upgrade once more.
    if plan.install == Install::Homebrew {
        let installed = || {
            stable
                .as_deref()?
                .canonicalize()
                .ok()
                .and_then(|p| update::keg_version(&p))
        };
        if installed().is_some_and(|v| v < latest) {
            diag::info(format!("Homebrew's tap index has no {latest} yet"));
            let refresh = ["brew".to_string(), "update".to_string()];
            let refreshed = match run_command(&refresh) {
                Ok(()) => true,
                Err(e) => {
                    diag::warn(format!("{}; trying brew upgrade anyway", e.reason));
                    false
                }
            };
            run_command(&argv)?;
            if let Some(have) = installed().filter(|v| *v < latest) {
                let reason = if refreshed {
                    format!(
                        "Homebrew still has bitgit {have}, not {latest}; its tap formula may not have the release yet"
                    )
                } else {
                    format!(
                        "cannot refresh Homebrew's tap index, and it still has bitgit {have}, not {latest}"
                    )
                };
                return Err(Error::new(reason, "brew update && brew upgrade bitgit"));
            }
        }
    }

    // Same repair as `doctor --fix`, by the new binary.
    let Some(stable) = stable.filter(|p| p.exists()) else {
        diag::warn("cannot find the new bitgit; run bitgit doctor --fix");
        return Ok(());
    };
    diag::info(format!(
        "updating paths in git config: {} doctor --fix",
        stable.display()
    ));
    let fixed = Command::new(&stable).args(["doctor", "--fix"]).status();
    if !fixed.is_ok_and(|s| s.success()) {
        diag::warn("bitgit doctor --fix reported problems (above); bitgit itself is upgraded");
    }
    Ok(())
}
