//! `bitgit upload-pack`: transparent fetch through the Store.
//!
//! stdout is the git protocol channel: never print to it; use `crate::diag`.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::config::Config;
use crate::diag;
use crate::error::{Error, Result};
use crate::gitx::Git;
use crate::metrics::{self, Kind, UploadPackResult};
use crate::paths::Paths;
use crate::store::{Refresh, RefreshOpts, Store};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Path of the Store (bare repository) git asked to fetch from
    pub store: PathBuf,
}

/// Refreshes the Store within its TTL, then becomes `git upload-pack`.
/// Refresh problems are only warnings: the agent's fetch must still work.
pub fn run(args: Args) -> Result<()> {
    match Store::at(&args.store) {
        Ok(store) => {
            // Store::at checked the path is <home>/stores/<id>.git.
            let home = store.path().parent().and_then(Path::parent);
            if let Some(h) = home {
                crate::ssh::enable(h);
            }
            let config = match home.map(|h| Config::load(&Paths::new(h))) {
                Some(Ok(config)) => config,
                Some(Err(e)) => {
                    diag::warn(format!("{e}; using the default freshness.ttl"));
                    Config::default()
                }
                None => Config::default(),
            };
            let opts = RefreshOpts {
                ttl: config.freshness_ttl,
                fetch_timeout: config.refresh_timeout,
                ..RefreshOpts::default()
            };
            let result = match store.refresh(&opts) {
                Ok(Refresh::Fresh) => UploadPackResult::Fresh,
                Ok(Refresh::Joined) => UploadPackResult::Joined,
                Ok(Refresh::Fetched) => UploadPackResult::Fetched,
                Ok(Refresh::Stale) => UploadPackResult::Stale,
                Err(e) => {
                    diag::warn(e.reason);
                    UploadPackResult::Error
                }
            };
            if let Some(h) = home {
                metrics::record(&Paths::new(h), store.id(), Kind::UploadPack { result });
            }
        }
        Err(e) => diag::warn(format!("{}; serving it without refreshing", e.reason)),
    }
    let err = Git::without_dir()
        .arg("upload-pack")
        .arg(&args.store)
        .into_command()
        .stdin(Stdio::inherit())
        .exec();
    Err(Error::new(
        format!("cannot run git upload-pack: {err}"),
        "check that git is on PATH",
    ))
}
