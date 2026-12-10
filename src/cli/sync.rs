//! `bitgit sync`: force-refresh every Store of a project and the templates
//! that already exist and lag behind their Store (for cron / launchd
//! warm-up). Stores that do not exist yet are created; templates are only
//! made by `run`.

use std::collections::BTreeMap;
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

    // Repos sharing a Store form one group: its Store is fetched once, then
    // their templates are refreshed from it in order. Groups run in parallel.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut by_id: BTreeMap<_, usize> = BTreeMap::new();
    for (i, spec) in project.repos.iter().enumerate() {
        match spec.repo_id(&config) {
            Ok(id) => match by_id.get(&id) {
                Some(&g) => groups[g].push(i),
                None => {
                    by_id.insert(id, groups.len());
                    groups.push(vec![i]);
                }
            },
            Err(_) => groups.push(vec![i]),
        }
    }
    let sync_one = |spec: &crate::config::RepoSpec, first: bool| -> Result<String> {
        let id = spec
            .repo_id(&config)
            .hint("fix the repo url in .bitgit.toml")?;
        let store = Store::new(&paths, &id);
        let store_note = if !first {
            "store already synced"
        } else if store.ensure(
            &Origin {
                url: &spec.url,
                branches: config.fetch_patterns(&id).unwrap_or(&[]),
                seed: seeds.get(&id).map(PathBuf::as_path),
                fetch_timeout: Some(config.fetch_timeout),
            },
            DEFAULT_LOCK_TIMEOUT,
        )? {
            "store created"
        } else {
            match store.refresh(&RefreshOpts {
                ttl: config.freshness_ttl,
                force: true,
                lock_timeout: DEFAULT_LOCK_TIMEOUT,
                fetch_timeout: config.refresh_timeout,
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
            match tpl.refresh_if_behind(&common::clone_config(spec, &upload_pack))? {
                Ensured::Fresh => "template refreshed by another process",
                Ensured::Current => "template up to date",
                _ => "template refreshed",
            }
        };
        Ok(format!("{store_note}, {tpl_note}"))
    };
    let mut results: Vec<(usize, Result<String>)> = common::parallel(&groups, |g| {
        g.iter()
            .enumerate()
            .map(|(k, &i)| (i, sync_one(&project.repos[i], k == 0)))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect();
    results.sort_by_key(|(i, _)| *i);
    let mut failures = Vec::new();
    for (i, res) in results {
        let spec = &project.repos[i];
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
