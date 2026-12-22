//! `bitgit skill install`: writes the agent skill this binary carries into
//! agents' skills directories, so every install method has it and `doctor
//! --fix` (thus `upgrade`) can refresh copies that went stale.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::manifest::write_atomic;

/// `skills/bitgit/SKILL.md` as of this build.
pub const SKILL: &str = include_str!("../../skills/bitgit/SKILL.md");

/// User-level skills directories agents read, under the home directory
/// (the README's table).
pub const KNOWN_DIRS: [&str; 3] = [".claude/skills", ".agents/skills", ".gemini/config/skills"];

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Write the bundled skill to <dir>/bitgit/SKILL.md [default: the known skills directories that exist]
    Install(InstallArgs),
}

#[derive(Debug, clap::Args)]
pub struct InstallArgs {
    /// Skills directory to install into (repeatable); created if missing
    #[arg(long = "dir", value_name = "SKILLS_DIR")]
    pub dirs: Vec<PathBuf>,
    /// Also overwrite a SKILL.md bitgit did not write
    #[arg(long)]
    pub force: bool,
}

/// What `<dir>/bitgit` holds.
#[derive(Debug, PartialEq, Eq)]
pub enum State {
    Missing,
    /// The same text as this binary's skill.
    Current,
    /// A bitgit skill (front matter `name: bitgit`) of another version.
    Stale,
    /// A link (today's manual install): it follows its source.
    Symlink(PathBuf),
    /// Something else: a SKILL.md of another skill, or not a directory.
    Foreign,
}

pub fn state(dir: &Path) -> State {
    let entry = dir.join("bitgit");
    match entry.symlink_metadata() {
        Err(_) => State::Missing,
        Ok(m) if m.file_type().is_symlink() => {
            State::Symlink(std::fs::read_link(&entry).unwrap_or_default())
        }
        Ok(m) if !m.is_dir() => State::Foreign,
        Ok(_) => match std::fs::read_to_string(entry.join("SKILL.md")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::Missing,
            Err(_) => State::Foreign,
            Ok(text) if text == SKILL => State::Current,
            Ok(text) if skill_name(&text) == Some("bitgit") => State::Stale,
            Ok(_) => State::Foreign,
        },
    }
}

/// `name:` of the YAML front matter.
fn skill_name(text: &str) -> Option<&str> {
    let mut lines = text.lines();
    (lines.next()? == "---").then_some(())?;
    lines
        .take_while(|l| *l != "---")
        .find_map(|l| l.strip_prefix("name:"))
        .map(|v| v.trim().trim_matches(['"', '\'']))
}

/// Writes `<dir>/bitgit/SKILL.md` (temp file + rename).
pub fn write(dir: &Path) -> std::io::Result<()> {
    let entry = dir.join("bitgit");
    std::fs::create_dir_all(&entry)?;
    write_atomic(&entry.join("SKILL.md"), |w| w.write_all(SKILL.as_bytes()))
}

/// The known skills directories that exist under `home`.
pub fn known_dirs(home: &Path) -> Vec<PathBuf> {
    KNOWN_DIRS
        .iter()
        .map(|d| home.join(d))
        .filter(|d| d.is_dir())
        .collect()
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
}

pub fn run(args: Args) -> Result<()> {
    let Command::Install(a) = args.command;
    let dirs = match a.dirs.is_empty() {
        false => a.dirs,
        true => {
            let home = home_dir().ok_or_else(|| {
                Error::new(
                    "HOME is unset or not absolute",
                    "bitgit skill install --dir <skills-dir>",
                )
            })?;
            let found = known_dirs(&home);
            if found.is_empty() {
                let list: Vec<String> = KNOWN_DIRS
                    .iter()
                    .map(|d| format!("  {}", home.join(d).display()))
                    .collect();
                return Err(Error::new(
                    "none of the known agent skills directories exists",
                    "bitgit skill install --dir <the skills directory your agent reads>",
                )
                .with_detail(format!("looked for:\n{}", list.join("\n"))));
            }
            found
        }
    };
    let mut refused = Vec::new();
    for dir in &dirs {
        let file = dir.join("bitgit").join("SKILL.md");
        let done = match state(dir) {
            State::Current => "up to date",
            State::Symlink(to) => {
                println!(
                    "{}: a link to {}, left alone (it follows its source)",
                    dir.join("bitgit").display(),
                    to.display()
                );
                continue;
            }
            State::Foreign if !a.force => {
                println!("{}: not bitgit's skill, left alone", file.display());
                refused.push(dir.clone());
                continue;
            }
            State::Foreign if !dir.join("bitgit").is_dir() => {
                return Err(Error::new(
                    format!("{} is not a directory", dir.join("bitgit").display()),
                    "move it away, then bitgit skill install again",
                ));
            }
            State::Missing => "installed",
            State::Stale | State::Foreign => "updated",
        };
        if done != "up to date" {
            write(dir).map_err(|e| {
                Error::new(
                    format!("cannot write {}: {e}", file.display()),
                    "check the directory's permissions, or pick another with --dir",
                )
            })?;
        }
        println!("{}: {done}", file.display());
    }
    if refused.is_empty() {
        return Ok(());
    }
    let dirs: Vec<String> = refused
        .iter()
        .map(|d| format!("--dir {}", super::common::shell_quote(&d.to_string_lossy())))
        .collect();
    Err(Error::new(
        format!(
            "{} skills director{} hold a bitgit/SKILL.md that bitgit did not write",
            refused.len(),
            if refused.len() == 1 { "y" } else { "ies" }
        ),
        format!(
            "look at it; to replace it: bitgit skill install --force {}",
            dirs.join(" ")
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_skill_is_named_bitgit() {
        assert_eq!(skill_name(SKILL), Some("bitgit"));
        assert_eq!(skill_name("---\nname: \"other\"\n---\n"), Some("other"));
        assert_eq!(skill_name("# no front matter\nname: bitgit\n"), None);
        assert_eq!(skill_name("---\ndescription: x\n---\nname: bitgit\n"), None);
    }
}
