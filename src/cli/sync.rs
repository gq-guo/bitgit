//! `bitgit sync`: force-refresh every Store of a project and the templates
//! that already exist (for cron / launchd warm-up). Stores that
//! do not exist yet are created; templates are only made by `run`.

use std::collections::BTreeSet;
use std::path::PathBuf;

use super::common;
use crate::error::{Error, HintExt, Result};
use crate::fsprobe;
use crate::store::{DEFAULT_LOCK_TIMEOUT, Origin, Refresh, RefreshOpts, Store};
use crate::template::{Ensured, Template};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Project root (default: nearest .bitgit.toml above the current directory)
    pub project: Option<PathBuf>,
}

pub fn run(args: Args) -> Result<()> {
    let (paths, config) = common::home()?;
    let (root, project) = common::project(args.project.as_deref())?;
    fsprobe::check_same_volume(paths.home(), &root)?;
    paths.ensure_dirs()?;
    let seeds = common::seeds(&root, &config);
    let upload_pack = common::upload_pack_command()?;

    let mut failures = Vec::new();
    let mut synced = BTreeSet::new();
    for spec in &project.repos {
        let res = (|| -> Result<String> {
            let id = spec
                .repo_id(&config)
                .hint("fix the repo url in .bitgit.toml")?;
            let store = Store::new(&paths, &id);
            let store_note = if !synced.insert(id.clone()) {
                "store already synced"
            } else if store.ensure(
                &Origin {
                    url: &spec.url,
                    branches: config.fetch_patterns(&id).unwrap_or(&[]),
                    seed: seeds.get(&id).map(PathBuf::as_path),
                },
                DEFAULT_LOCK_TIMEOUT,
            )? {
                "store created"
            } else {
                match store.refresh(&RefreshOpts {
                    ttl: config.freshness_ttl,
                    force: true,
                    lock_timeout: DEFAULT_LOCK_TIMEOUT,
                })? {
                    Refresh::Joined => "store fetched by another process",
                    _ => "store fetched",
                }
            };
            let variant = spec.template_variant();
            let tpl = Template::new(&paths, &id, variant.as_deref());
            let tpl_note = if !tpl.exists() {
                "no template"
            } else {
                match tpl.refresh(&common::clone_config(spec, &upload_pack))? {
                    Ensured::Fresh => "template refreshed by another process",
                    _ => "template refreshed",
                }
            };
            Ok(format!("{store_note}, {tpl_note}"))
        })();
        match res {
            Ok(note) => println!("{}: {note}", spec.name),
            Err(e) => failures.push(format!("{}: {}", spec.name, e.reason)),
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    Err(Error::new(
        format!(
            "{} of {} repos failed to sync",
            failures.len(),
            project.repos.len()
        ),
        "bitgit sync",
    )
    .with_detail(failures.join("\n")))
}
