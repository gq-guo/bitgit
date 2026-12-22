//! Command-line surface (clap derive).
//!
//! Each subcommand lives in its own file and owns its `Args` struct and its
//! `run(args) -> error::Result<()>` function. All subcommands are already
//! wired up below, so implementing one only touches its own file.

use clap::{Parser, Subcommand};

use crate::error::Result;
use crate::update;

mod common;
mod doctor;
mod done;
mod gc;
mod init;
mod rm_trash;
mod run;
mod skill;
mod status;
mod sync;
mod upgrade;
mod upload_pack;

#[derive(Debug, Parser)]
#[command(
    name = "bitgit",
    version = crate::VERSION,
    about = "Git workspaces for concurrent coding agents"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Write .bitgit.toml for this project, seeding Stores from existing clones
    Init(init::Args),
    /// Assemble a task workspace and print its cwd (idempotent)
    Run(run::Args),
    /// Safety-check a task, optionally push / open PRs, then delete it
    Done(done::Args),
    /// Show tasks, Stores and templates
    Status(status::Args),
    /// Refresh every Store and template of a project (for cron / launchd)
    Sync(sync::Args),
    /// Maintenance: incremental repack, template rebuild, leftover cleanup
    Gc(gc::Args),
    /// Check git, filesystem, volumes, uploadpack paths, template config, leftovers, gh and the agent skill
    Doctor(doctor::Args),
    /// Check for a newer release and upgrade the way bitgit was installed
    Upgrade(upgrade::Args),
    /// Install the bundled agent skill into agents' skills directories
    Skill(skill::Args),
    /// Internal: invoked by git as remote.origin.uploadpack
    UploadPack(upload_pack::Args),
    /// Internal: deletes the directory `done` moved to trash, in the background
    #[command(name = "rm-trash", hide = true)]
    RmTrash(rm_trash::Args),
    /// Internal: the background update check
    #[command(name = "update-check", hide = true)]
    UpdateCheck,
}

/// Runs the parsed subcommand. After a user-facing command, starts the
/// background update check if one is due; after a successful `run` or
/// `done`, prints the update notice on stderr if one is due.
/// Internal commands never do either.
pub fn dispatch(cli: Cli) -> Result<()> {
    let notify = matches!(cli.command, Command::Run(_) | Command::Done(_));
    // With --json a failure still prints one object on stdout: the command's
    // partial result (or the task it was given) plus `error`.
    let json_base = match &cli.command {
        Command::Run(a) if a.json => Some(serde_json::json!({"task": a.task.get()})),
        Command::Done(a) if a.json => Some(serde_json::json!({"task": a.task.get()})),
        Command::Sync(a) if a.json => Some(serde_json::json!({})),
        Command::Status(a) if a.json => {
            Some(serde_json::json!({"task": a.id.as_ref().or(a.task.as_ref())}))
        }
        _ => None,
    };
    // upload-pack takes its home from the Store path instead.
    if !matches!(cli.command, Command::UploadPack(_))
        && let Ok(paths) = crate::paths::Paths::from_env()
    {
        crate::ssh::enable(paths.home());
    }
    let result = match cli.command {
        Command::Init(a) => init::run(a),
        Command::Run(a) => run::run(a),
        Command::Done(a) => done::run(a),
        Command::Status(a) => status::run(a),
        Command::Sync(a) => sync::run(a),
        Command::Gc(a) => gc::run(a),
        Command::Doctor(a) => doctor::run(a),
        Command::Skill(a) => skill::run(a),
        Command::Upgrade(a) => return upgrade::run(a),
        Command::UploadPack(a) => return upload_pack::run(a),
        Command::RmTrash(a) => return rm_trash::run(a),
        Command::UpdateCheck => {
            update::background_check();
            return Ok(());
        }
    };
    if let Ok(paths) = crate::paths::Paths::from_env() {
        if notify
            && result.is_ok()
            && let Some(msg) = update::notice(&paths)
        {
            crate::diag::info(msg);
        }
        update::spawn_check_if_due(&paths);
    }
    if let (Err(e), Some(base)) = (&result, json_base)
        && let Ok(out) = serde_json::to_string_pretty(&e.json_object(base))
    {
        println!("{out}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
