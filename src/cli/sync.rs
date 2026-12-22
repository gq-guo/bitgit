//! `bitgit sync`: force-refresh every Store of a project and the templates
//! that already exist and lag behind their Store (for cron / launchd
//! warm-up). Stores that do not exist yet are created; templates are only
//! made by `run`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::common;
use crate::error::{HintExt, Result};
use crate::fsprobe;
use crate::store::{DEFAULT_LOCK_TIMEOUT, Origin, Refresh, RefreshOpts, Store};
use crate::template::{Ensured, Template};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Project root (default: nearest .bitgit.toml above the current directory)
    pub project: Option<PathBuf>,
    /// Print the result as JSON on stdout
    #[arg(long)]
    pub json: bool,
}

/// The `--json` output.
#[derive(Debug, serde::Serialize)]
struct Output {
    repos: Vec<RepoOutput>,
}

#[derive(Debug, serde::Serialize)]
struct RepoOutput {
    name: String,
    ok: bool,
    /// What happened to the Store, e.g. "store fetched".
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<&'static str>,
    /// What happened to the template, e.g. "template up to date".
    #[serde(skip_serializing_if = "Option::is_none")]
    template: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<serde_json::Value>,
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
    let sync_one =
        |spec: &crate::config::RepoSpec, first: bool| -> Result<(&'static str, &'static str)> {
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
            Ok((store_note, tpl_note))
        };
    let mut results: Vec<(usize, Result<(&str, &str)>)> = common::parallel(&groups, |g| {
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
    let mut repos = Vec::new();
    for (i, res) in results {
        let spec = &project.repos[i];
        let (store, template, error) = match res {
            Ok((store, tpl)) => {
                if !args.json {
                    println!("{}: {store}, {tpl}", spec.name);
                }
                (Some(store), Some(tpl), None)
            }
            Err(e) => {
                let json = e.to_json();
                failures.push((spec.name.clone(), e));
                (None, None, Some(json))
            }
        };
        repos.push(RepoOutput {
            name: spec.name.clone(),
            ok: error.is_none(),
            store,
            template,
            error,
        });
    }
    let out = Output { repos };
    if failures.is_empty() {
        if args.json {
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        return Ok(());
    }
    Err(common::partial_failure(
        project.repos.len(),
        failures,
        "failed to sync",
        "bitgit sync",
    )
    .with_partial(out))
}
