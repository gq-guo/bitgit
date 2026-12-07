//! Helpers shared by the subcommands: locating the project, the global
//! paths and config, and what every clone bitgit makes is configured with.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::{self, Config, ProjectManifest, RepoSpec};
use crate::error::{Error, HintExt, Result};
use crate::paths::Paths;
use crate::repoid::RepoId;
use crate::template::CloneConfig;

/// The task id of `run` / `done`: `bitgit run PROJ-70` or `--task PROJ-70`.
#[derive(Debug, clap::Args)]
pub struct TaskArg {
    /// Task id, unique within the project
    #[arg(value_name = "TASK", required_unless_present = "task")]
    id: Option<String>,
    /// Same as TASK
    #[arg(long = "task", value_name = "TASK", conflicts_with = "id")]
    task: Option<String>,
}

impl TaskArg {
    pub fn get(&self) -> &str {
        self.id
            .as_deref()
            .or(self.task.as_deref())
            .expect("clap requires TASK or --task")
    }
}

/// `BITGIT_HOME` (or `~/.bitgit`) and its `config.toml`.
pub fn home() -> Result<(Paths, Config)> {
    let paths = Paths::from_env().hint("set BITGIT_HOME to an absolute path")?;
    let config = Config::load(&paths).hint(format!(
        "fix {}",
        shell_quote(&paths.config_file().display().to_string())
    ))?;
    Ok((paths, config))
}

/// The project root (canonical) and its manifest: `dir` itself if given,
/// otherwise the nearest `.bitgit.toml` above the current directory.
pub fn project(dir: Option<&Path>) -> Result<(PathBuf, ProjectManifest)> {
    let root = match dir {
        Some(d) => {
            let d = d
                .canonicalize()
                .map_err(|e| Error::new(format!("cannot open {}: {e}", d.display()), "ls"))?;
            if !d.join(config::project::FILE_NAME).is_file() {
                return Err(Error::new(
                    format!("no {} in {}", config::project::FILE_NAME, d.display()),
                    "bitgit init",
                ));
            }
            d
        }
        None => {
            let cwd = std::env::current_dir()?;
            config::find_project_root(&cwd)?.ok_or_else(|| {
                Error::new(
                    format!(
                        "no {} in {} or any parent directory",
                        config::project::FILE_NAME,
                        cwd.display()
                    ),
                    "bitgit init",
                )
            })?
        }
    };
    let manifest = ProjectManifest::load(&root).hint(format!(
        "fix {}",
        shell_quote(&root.join(config::project::FILE_NAME).display().to_string())
    ))?;
    Ok((root, manifest))
}

/// Existing clones directly under the project root, by repo id: seeds for
/// Stores that do not exist yet.
pub fn seeds(root: &Path, config: &Config) -> BTreeMap<RepoId, PathBuf> {
    let Ok(found) = config::scan_repos(root) else {
        return BTreeMap::new();
    };
    found
        .into_iter()
        .filter_map(|r| {
            let id = RepoId::from_url(&normalize_url(r.origin_url.as_deref()?)).ok()?;
            Some((config.resolve_id(&id).ok()?, r.path))
        })
        .collect()
}

/// The branch checked out in `clone`: `None` when HEAD is detached or the
/// clone is missing.
pub fn current_branch(clone: &Path) -> Option<String> {
    if !clone.join(".git").is_dir() {
        return None;
    }
    crate::gitx::Git::new(clone)
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .read()
        .ok()
}

/// How `run` and `status` show a clone's branch: the one checked out, or
/// `(detached)`; `fallback` (the manifest's) when there is no clone.
pub fn branch_label(clone: &Path, fallback: &str) -> String {
    match current_branch(clone) {
        Some(b) => b,
        None if clone.join(".git").is_dir() => "(detached)".to_owned(),
        None => fallback.to_owned(),
    }
}

/// git keeps a local origin as given (`/x/proj/../remote.git`), which has
/// no repo id; resolve such paths. Other URLs are returned unchanged.
pub fn normalize_url(url: &str) -> String {
    match Path::new(url).canonicalize() {
        Ok(abs) if url.starts_with('/') => abs.display().to_string(),
        _ => url.to_owned(),
    }
}

/// `remote.origin.uploadpack` for every clone: this executable's absolute
/// path, shell-quoted (git runs the value through `sh -c`), + ` upload-pack`.
/// The path is the one that survives upgrades ([`crate::update::stable_exe`]).
pub fn upload_pack_command() -> Result<String> {
    let exe = crate::update::stable_exe().hint("bitgit doctor")?;
    Ok(format!(
        "{} upload-pack",
        shell_quote(&exe.display().to_string())
    ))
}

/// The per-repo clone settings.
pub fn clone_config(spec: &RepoSpec, upload_pack: &str) -> CloneConfig {
    CloneConfig {
        push_url: spec.url.clone(),
        upload_pack: Some(upload_pack.to_owned()),
        sparse: spec.sparse.clone(),
        setup: spec.setup.clone(),
    }
}

/// POSIX shell single-quoting.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::shell_quote;

    #[test]
    fn shell_quote_round_trips_through_sh() {
        for s in ["/a b/bitgit", "it's", "$(x) `y` \\ \"z\"", ""] {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("printf %s {}", shell_quote(s)))
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), s);
        }
    }
}
