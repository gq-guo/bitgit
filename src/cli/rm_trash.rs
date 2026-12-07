//! `bitgit rm-trash` (internal): the detached background half of
//! `bitgit done`'s deletion, see [`crate::taskclone::remove`].

use std::path::PathBuf;

use crate::error::Result;
use crate::taskclone;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// The `.trash-*` directory `done` just renamed the task directory to
    pub trash: PathBuf,
    /// Its lock, held through a descriptor inherited from `done`
    pub lock: PathBuf,
}

pub fn run(args: Args) -> Result<()> {
    taskclone::remove_trash(&args.trash, &args.lock)
}
