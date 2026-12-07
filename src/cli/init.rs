//! `bitgit init`: write `.bitgit.toml` from the clones in the current
//! directory. Never overwrites an existing file. The clones seed their
//! Stores later, when `run` or `sync` first creates them.

use std::collections::BTreeMap;

use super::common;
use crate::config::{self, ProjectManifest, RepoSpec, check_repo_name, projects};
use crate::diag;
use crate::error::{Error, Result};
use crate::repoid::RepoId;

#[derive(Debug, clap::Args)]
pub struct Args {}

pub fn run(_args: Args) -> Result<()> {
    let (paths, config) = common::home()?;
    let root = std::env::current_dir()?.canonicalize()?;
    let file = root.join(config::project::FILE_NAME);
    if file.symlink_metadata().is_ok() {
        return Err(Error::new(
            format!("{} already exists", file.display()),
            format!("edit {}", common::shell_quote(&file.display().to_string())),
        ));
    }

    let mut repos: Vec<RepoSpec> = Vec::new();
    let mut ids = BTreeMap::new();
    for found in config::scan_repos(&root)? {
        let Some(url) = found.origin_url.as_deref().map(common::normalize_url) else {
            diag::warn(format!("skipping {}: no origin remote", found.name));
            continue;
        };
        if let Err(why) = check_repo_name(&found.name) {
            diag::warn(format!("skipping {}: directory name {why}", found.name));
            continue;
        }
        let id = match RepoId::from_url(&url).and_then(|id| config.resolve_id(&id)) {
            Ok(id) => id,
            Err(e) => {
                diag::warn(format!("skipping {}: {e}", found.name));
                continue;
            }
        };
        if let Some(first) = ids.get(&id) {
            diag::warn(format!("skipping {}: same repo as {first}", found.name));
            continue;
        }
        ids.insert(id, found.name.clone());
        repos.push(RepoSpec {
            name: found.name,
            url,
            git_ref: None,
            sparse: Vec::new(),
            setup: None,
            refs: Default::default(),
        });
    }
    let name = root.file_name().map_or_else(
        || "project".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let manifest = ProjectManifest::new(name, repos);
    manifest.save(&root)?;
    projects::register(&paths, &root)?;

    println!("wrote {}", file.display());
    for r in &manifest.repos {
        println!("  {}  {}", r.name, diag::redact(&r.url));
    }
    if manifest.repos.is_empty() {
        diag::info(format!(
            "no clones found; add [[repo]] entries to {}",
            file.display()
        ));
    }
    Ok(())
}
