//! `bitgit doctor`: checks the git
//! version, the filesystem of `BITGIT_HOME`, registered projects, the
//! `remote.origin.uploadpack` of every template and task clone, template
//! config, leftovers and `gh`, and reports each as ok / warn / fail.
//!
//! Read-only except for the copy-on-write probe cache, which it always
//! re-measures (a reused device id makes the cache wrong). `--fix`
//! rewrites broken uploadpack paths and adds missing template config.

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::{common, gc, skill};
use crate::config::{Config, projects};
use crate::error::{Error, HintExt, Result};
use crate::fsprobe;
use crate::gitx::Git;
use crate::manifest::{self, RepoState, TaskManifest};
use crate::paths::Paths;
use crate::taskclone;
use crate::update::{self, State, Version};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Repair what can be repaired: uploadpack paths, template config
    #[arg(long)]
    pub fix: bool,
    /// Print the result as JSON on stdout
    #[arg(long)]
    pub json: bool,
}

/// Oldest git with everything bitgit uses: `repack --geometric` (2.32),
/// `worktree list --porcelain -z` (2.36), `rev-parse --end-of-options` (2.30).
const MIN_GIT: (u32, u32) = (2, 36);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Serialize)]
struct Finding {
    check: &'static str,
    status: Status,
    message: String,
    path: Option<PathBuf>,
    hint: Option<String>,
    /// `--fix` can repair it.
    fixable: bool,
    /// `--fix` repaired it.
    fixed: bool,
}

#[derive(Debug, Serialize)]
struct Report {
    checks: Vec<Finding>,
}

fn finding(check: &'static str, status: Status, message: impl Into<String>) -> Finding {
    Finding {
        check,
        status,
        message: message.into(),
        path: None,
        hint: None,
        fixable: false,
        fixed: false,
    }
}

impl Finding {
    fn at(mut self, path: &Path) -> Self {
        self.path = Some(path.to_owned());
        self
    }

    fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Marks it fixable and, with `--fix`, runs `repair`.
    fn fix(mut self, enabled: bool, repair: impl FnOnce() -> Result<()>) -> Self {
        self.fixable = true;
        if enabled {
            match repair() {
                Ok(()) => self.fixed = true,
                Err(e) => self
                    .message
                    .push_str(&format!(" (fix failed: {})", e.reason)),
            }
        }
        self
    }
}

pub fn run(args: Args) -> Result<()> {
    let paths = Paths::from_env().hint("set BITGIT_HOME to an absolute path")?;
    let mut out = vec![
        finding("bitgit", Status::Ok, format!("bitgit {}", crate::VERSION))
            .at(Path::new(crate::SOURCE_DIR)),
    ];
    check_git(&mut out);
    if let Err(e) = Config::load(&paths) {
        out.push(finding("config", Status::Fail, e.to_string()).at(&paths.config_file()));
    }
    let projects = match projects::list(&paths) {
        Ok(p) => p,
        Err(e) => {
            out.push(finding("projects", Status::Fail, e.to_string()).at(&paths.projects_file()));
            Vec::new()
        }
    };
    check_fs(&paths, &mut out);
    check_volumes(&paths, &projects, &mut out);
    let templates = templates(&paths);
    check_upload_pack(&templates, &task_clones(&projects), args.fix, &mut out)?;
    check_template_config(&templates, args.fix, &mut out);
    check_residue(&paths, &projects, &mut out);
    check_gh(&mut out);
    check_skill(args.fix, &mut out);
    check_update(&paths, &mut out);

    let report = Report { checks: out };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human(&report);
    }
    let failing: Vec<&Finding> = report
        .checks
        .iter()
        .filter(|f| f.status == Status::Fail && !f.fixed)
        .collect();
    if failing.is_empty() {
        return Ok(());
    }
    let hint = if !args.fix && failing.iter().any(|f| f.fixable) {
        "bitgit doctor --fix"
    } else {
        "fix the failing checks listed above, then bitgit doctor"
    };
    Err(Error::new(
        format!("doctor found {} failing check(s)", failing.len()),
        hint,
    ))
}

fn check_git(out: &mut Vec<Finding>) {
    let need = format!("install git {}.{} or later", MIN_GIT.0, MIN_GIT.1);
    out.push(match Git::without_dir().arg("--version").read() {
        Err(e) => finding("git", Status::Fail, format!("git is not usable: {e}")).hint(need),
        Ok(v) => match git_version(&v) {
            Some(ver) if ver >= MIN_GIT => finding("git", Status::Ok, v),
            Some(_) => finding(
                "git",
                Status::Fail,
                format!(
                    "{v} is too old: bitgit needs {}.{}+ (repack --geometric, worktree list -z)",
                    MIN_GIT.0, MIN_GIT.1
                ),
            )
            .hint(need),
            None => finding("git", Status::Warn, format!("cannot parse {v:?}")),
        },
    });
}

/// `(major, minor)` of `git version 2.39.5 (Apple Git-154)`.
fn git_version(s: &str) -> Option<(u32, u32)> {
    let mut nums = s.strip_prefix("git version ")?.split(['.', ' ']);
    Some((nums.next()?.parse().ok()?, nums.next()?.parse().ok()?))
}

fn check_fs(paths: &Paths, out: &mut Vec<Finding>) {
    let home = paths.home();
    if !home.is_dir() {
        // Nothing to cache in yet: probe the directory `run` will create it in.
        let base = home.ancestors().skip(1).find(|a| a.is_dir());
        match base.map(|b| (b, fsprobe::probe_cow(b))) {
            Some((b, Ok(cow))) => {
                let note = format!(
                    " (probed in {}: BITGIT_HOME does not exist yet)",
                    b.display()
                );
                out.push(cow_finding(cow, &note).at(b));
                out.push(hard_link_finding(b, &note));
            }
            _ => out.push(
                finding(
                    "filesystem",
                    Status::Warn,
                    "BITGIT_HOME does not exist yet (bitgit run creates it); not probed",
                )
                .at(home),
            ),
        }
        return;
    }
    // `run` probes in templates/; same device as the home in practice.
    let dir = match paths.templates_dir() {
        d if d.is_dir() => d,
        _ => home.to_owned(),
    };
    let cached = fsprobe::device_of(&dir).ok().and_then(|dev| {
        fsprobe::read_state(&fsprobe::state_file(paths))
            .devices
            .get(&dev.to_string())
            .map(|p| p.cow)
    });
    out.push(
        match fsprobe::cow_supported(paths, &dir, true) {
            Ok(cow) => {
                let note = match cached {
                    Some(c) if c != cow => format!(" (cached result was {c}; cache corrected)"),
                    _ => String::new(),
                };
                cow_finding(cow, &note)
            }
            Err(e) => finding(
                "filesystem",
                Status::Fail,
                format!("copy-on-write probe failed: {}", e.reason),
            ),
        }
        .at(&dir),
    );
    out.push(hard_link_finding(home, ""));
}

fn cow_finding(cow: bool, note: &str) -> Finding {
    if cow {
        finding(
            "filesystem",
            Status::Ok,
            format!("copy-on-write supported{note}"),
        )
    } else {
        finding(
            "filesystem",
            Status::Warn,
            format!("copy-on-write not supported{note}: task clones use clone --local, one worktree copy per task"),
        )
        .hint("for large repos, set sparse = [\"<dir>\", ...] in .bitgit.toml to check out fewer files")
    }
}

fn hard_link_finding(dir: &Path, note: &str) -> Finding {
    match hard_link_works(dir) {
        Ok(()) => finding("filesystem", Status::Ok, format!("hard links work{note}")),
        Err(e) => finding(
            "filesystem",
            Status::Fail,
            format!("hard links do not work ({e}){note}: clone --local would copy every object"),
        ),
    }
    .at(dir)
}

fn hard_link_works(dir: &Path) -> std::io::Result<()> {
    let tmp = tempfile::Builder::new()
        .prefix(".bitgit-tmp-")
        .tempdir_in(dir)?;
    let a = tmp.path().join("a");
    std::fs::write(&a, b"bitgit hard link probe\n")?;
    std::fs::hard_link(&a, tmp.path().join("b"))
}

fn check_volumes(paths: &Paths, projects: &[PathBuf], out: &mut Vec<Finding>) {
    let mut same = 0;
    for root in projects {
        if !root.is_dir() {
            if let Some(why) = projects::unreachable(root) {
                out.push(
                    finding(
                        "volume",
                        Status::Warn,
                        format!("registered project cannot be reached: {why}"),
                    )
                    .at(root)
                    .hint(format!(
                        "mount its volume or fix the permissions; if it is gone for good, remove it from the \"projects\" list in {} (keep it valid JSON)",
                        paths.projects_file().display()
                    )),
                );
                continue;
            }
            out.push(
                finding(
                    "volume",
                    Status::Warn,
                    "registered project no longer exists",
                )
                .at(root)
                .hint("bitgit gc"),
            );
            continue;
        }
        match fsprobe::check_same_volume(paths.home(), root) {
            Ok(()) => same += 1,
            Err(e) => out.push(
                finding("volume", Status::Fail, e.reason)
                    .at(root)
                    .hint(e.hint),
            ),
        }
    }
    if same == projects.len() {
        out.push(finding(
            "volume",
            Status::Ok,
            format!("{same} registered project(s) on the volume of BITGIT_HOME"),
        ));
    }
}

/// Template directories (complete ones: no staging or trash).
fn templates(paths: &Paths) -> Vec<PathBuf> {
    gc::entries(&paths.templates_dir())
        .into_iter()
        .filter(|e| e.is_dir && !e.name.starts_with('.') && !e.name.ends_with(".tmp"))
        .filter(|e| e.path.join(".git").is_dir())
        .map(|e| e.path)
        .collect()
}

/// Every existing task clone of the registered projects, per manifests.
fn task_clones(projects: &[PathBuf]) -> Vec<PathBuf> {
    manifests(projects)
        .into_iter()
        .flat_map(|m| m.repos)
        .map(|r| r.path)
        .filter(|p| p.join(".git").is_dir())
        .collect()
}

fn manifests(projects: &[PathBuf]) -> Vec<TaskManifest> {
    projects
        .iter()
        .flat_map(|root| gc::entries(&root.join(manifest::AGENTS_DIR)))
        .filter(|e| e.is_dir)
        .filter_map(|e| TaskManifest::load(&e.path.join(manifest::FILE_NAME)).ok())
        .collect()
}

fn check_upload_pack(
    templates: &[PathBuf],
    clones: &[PathBuf],
    fix: bool,
    out: &mut Vec<Finding>,
) -> Result<()> {
    let current = common::upload_pack_command()?;
    let set = |dir: &Path| -> Result<()> {
        Git::new(dir)
            .args(["config", "remote.origin.uploadpack", &current])
            .run()?;
        Ok(())
    };
    let mut good = 0;
    let dirs: Vec<&PathBuf> = templates.iter().chain(clones).collect();
    // Reads in parallel; any --fix runs after, one repository at a time.
    let values = common::parallel(&dirs, |dir| {
        Git::new(dir)
            .args(["config", "--get", "remote.origin.uploadpack"])
            .read()
            .unwrap_or_default()
    });
    for (dir, value) in dirs.into_iter().zip(values) {
        let problem = if value.is_empty() {
            finding(
                "uploadpack",
                Status::Warn,
                "remote.origin.uploadpack is not set: git fetch here bypasses bitgit",
            )
            .fix(fix, || set(dir))
        } else {
            match upload_pack_binary(&value) {
                // Works today, but `brew upgrade` removes this directory.
                Some(bin) if is_executable(&bin) && update::in_cellar(&bin) && value != current => {
                    finding(
                        "uploadpack",
                        Status::Warn,
                        format!(
                            "remote.origin.uploadpack points into a Homebrew Cellar ({}), which brew upgrade removes",
                            bin.display()
                        ),
                    )
                    .fix(fix, || set(dir))
                }
                Some(bin) if is_executable(&bin) => {
                    good += 1;
                    continue;
                }
                Some(bin) => finding(
                    "uploadpack",
                    Status::Fail,
                    format!(
                        "remote.origin.uploadpack points to {}, which is not an executable",
                        bin.display()
                    ),
                )
                .fix(fix, || set(dir)),
                None => finding(
                    "uploadpack",
                    Status::Warn,
                    format!("remote.origin.uploadpack is not a bitgit command: {value}"),
                ),
            }
        };
        out.push(problem.at(dir).hint("bitgit doctor --fix"));
    }
    if good == templates.len() + clones.len() {
        out.push(finding(
            "uploadpack",
            Status::Ok,
            format!("{good} template(s) and task clone(s) point to an existing bitgit"),
        ));
    }
    Ok(())
}

/// The binary in a `'<path>' upload-pack` value written by
/// [`common::upload_pack_command`].
fn upload_pack_binary(value: &str) -> Option<PathBuf> {
    shell_unquote(value.strip_suffix(" upload-pack")?).map(PathBuf::from)
}

/// Inverse of [`common::shell_quote`] (`'...'` runs joined by `\'`); also
/// accepts a bare absolute path without shell metacharacters.
fn shell_unquote(s: &str) -> Option<String> {
    if !s.starts_with('\'') {
        let bare = s.starts_with('/')
            && !s.contains(|c: char| c.is_whitespace() || "'\"\\$`;&|<>()*?[]#~".contains(c));
        return bare.then(|| s.to_owned());
    }
    let mut out = String::new();
    let mut rest = s;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('\'') {
            let end = r.find('\'')?;
            out.push_str(&r[..end]);
            rest = &r[end + 1..];
        } else {
            rest = rest.strip_prefix("\\'")?;
            out.push('\'');
        }
    }
    Some(out)
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Older templates lack the stat settings that keep the first
/// `git status` of a copy from re-hashing every file.
fn check_template_config(templates: &[PathBuf], fix: bool, out: &mut Vec<Finding>) {
    const WANT: [(&str, &str); 2] = [("core.checkStat", "minimal"), ("core.trustctime", "false")];
    let mut good = 0;
    let configured = common::parallel(templates, |dir| {
        let get = |key| Git::new(dir).args(["config", "--get", key]).read().ok();
        WANT.iter().all(|(k, v)| get(*k).as_deref() == Some(*v))
    });
    for (dir, ok) in templates.iter().zip(configured) {
        if ok {
            good += 1;
            continue;
        }
        out.push(
            finding(
                "template-config",
                Status::Warn,
                "template lacks core.checkStat=minimal / core.trustctime=false: the first git status in each task clone re-hashes every file",
            )
            .fix(fix, || {
                for (k, v) in WANT {
                    Git::new(dir).args(["config", k, v]).run()?;
                }
                Ok(())
            })
            .at(dir)
            .hint("bitgit doctor --fix"),
        );
    }
    if good == templates.len() {
        out.push(finding(
            "template-config",
            Status::Ok,
            format!("{good} template(s) configured"),
        ));
    }
}

fn check_residue(paths: &Paths, projects: &[PathBuf], out: &mut Vec<Finding>) {
    let before = out.len();
    for r in gc::residue(paths, projects) {
        let what = match &r.guard {
            gc::Guard::Trash(lock) if gc::lock_held(lock) => continue, // done's deleter at work
            gc::Guard::Trash(_) => match taskclone::delete_failure(&r.path) {
                Some(why) => format!("background delete did not finish: {why}"),
                None => "background delete did not finish (it was killed or the machine shut down)"
                    .to_owned(),
            },
            // Its builder holds this lock from start to finish.
            gc::Guard::Lock(lock) if gc::lock_held(lock) => continue,
            gc::Guard::Lock(_) => {
                "left by an interrupted bitgit command (nothing is building it): bitgit gc removes it"
                    .to_owned()
            }
            _ => "leftover from an interrupted bitgit command".to_owned(),
        };
        out.push(
            finding("residue", Status::Warn, what)
                .at(&r.path)
                .hint("bitgit gc"),
        );
    }
    for m in manifests(projects) {
        for r in m.repos.iter().filter(|r| r.state == RepoState::Ready) {
            if !r.path.join(".git").is_dir() {
                out.push(
                    finding(
                        "residue",
                        Status::Warn,
                        format!(
                            "task {} repo {} is ready in its manifest but the clone is missing",
                            m.task, r.name
                        ),
                    )
                    .at(&r.path)
                    .hint(format!(
                        "bitgit run {0} (rebuilds it) or bitgit done {0}",
                        m.task
                    )),
                );
            }
        }
    }
    for b in gc::broken_tasks(paths, projects) {
        // Unreadable: `run` and `done` of that task fail and point here.
        let status = if b.problem.starts_with("task manifest is unreadable") {
            Status::Fail
        } else {
            Status::Warn
        };
        let check: String = b
            .clones
            .iter()
            .map(|c| {
                let c = common::shell_quote(&c.to_string_lossy());
                format!("git -C {c} status; git -C {c} log --branches --not --remotes --oneline; ")
            })
            .collect();
        out.push(finding("residue", status, b.problem).at(&b.dir).hint(format!(
            "no bitgit command can finish this task: check its clones ({check}keep what you need), then rm -rf {}",
            common::shell_quote(&b.dir.to_string_lossy())
        )));
    }
    if out.len() == before {
        out.push(finding("residue", Status::Ok, "no leftovers"));
    }
}

fn check_gh(out: &mut Vec<Finding>) {
    let found = std::env::var_os("PATH")
        .map(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("gh"))
                .find(|p| is_executable(p))
        })
        .unwrap_or_default();
    out.push(match found {
        Some(p) => match gh_logged_in(&p) {
            Ok(()) => finding("gh", Status::Ok, "gh found, logged in").at(&p),
            Err(why) => finding(
                "gh",
                Status::Warn,
                format!("gh is not logged in ({why}): only bitgit done --pr needs it"),
            )
            .at(&p)
            .hint("gh auth login"),
        },
        None => finding(
            "gh",
            Status::Warn,
            "gh is not on PATH: only bitgit done --pr needs it",
        )
        .hint("install the GitHub CLI (gh)"),
    });
}

/// The bundled agent skill in each known skills directory that exists.
fn check_skill(fix: bool, out: &mut Vec<Finding>) {
    let dirs = skill::home_dir()
        .map(|h| skill::known_dirs(&h))
        .unwrap_or_default();
    if dirs.is_empty() {
        out.push(
            finding(
                "skill",
                Status::Ok,
                "no known agent skills directory exists in the home directory",
            )
            .hint("bitgit skill install --dir <skills-dir>"),
        );
    }
    for dir in dirs {
        let at = dir.join("bitgit");
        let f = match skill::state(&dir) {
            skill::State::Current => finding("skill", Status::Ok, "bitgit skill up to date"),
            skill::State::Symlink(to) if at.join("SKILL.md").is_file() => finding(
                "skill",
                Status::Ok,
                format!(
                    "bitgit skill is a link to {} (follows its source)",
                    to.display()
                ),
            ),
            skill::State::Symlink(to) => finding(
                "skill",
                Status::Warn,
                format!(
                    "bitgit skill is a link to {}, which has no SKILL.md",
                    to.display()
                ),
            )
            .hint(format!(
                "rm {}; bitgit skill install",
                common::shell_quote(&at.to_string_lossy())
            )),
            skill::State::Missing => {
                finding("skill", Status::Warn, "bitgit skill is not installed here")
                    .hint("bitgit skill install")
            }
            skill::State::Stale => finding(
                "skill",
                Status::Warn,
                "bitgit skill differs from this bitgit's: agents follow old instructions",
            )
            .hint("bitgit doctor --fix")
            .fix(fix, || {
                skill::write(&dir).map_err(|e| Error::new(e.to_string(), "bitgit skill install"))
            }),
            skill::State::Foreign => finding(
                "skill",
                Status::Warn,
                "bitgit/ here is not the skill bitgit installs",
            )
            .hint("look at it; to replace it: bitgit skill install --force"),
        };
        out.push(f.at(&at));
    }
}

/// `gh auth status` on `gh`, killed after a few seconds (it asks GitHub).
fn gh_logged_in(gh: &Path) -> std::result::Result<(), String> {
    use std::process::{Command, Stdio};
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
    let child = Command::new(gh)
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    match rx.recv_timeout(LIMIT) {
        Ok(Ok(o)) if o.status.success() => Ok(()),
        Ok(Ok(o)) => {
            let text = String::from_utf8_lossy(if o.stderr.is_empty() {
                &o.stdout
            } else {
                &o.stderr
            })
            .into_owned();
            let line = text.lines().map(str::trim).find(|l| !l.is_empty());
            Err(format!("gh auth status: {}", line.unwrap_or("failed")))
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => {
            // SAFETY: kill(2) of the child we started, which has not exited yet.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            Err(format!(
                "gh auth status gave no answer in {}s",
                LIMIT.as_secs()
            ))
        }
    }
}

/// One line on the update check: off, not checked yet, up to
/// date or a newer version available. Reads `update.json` only.
fn check_update(paths: &Paths, out: &mut Vec<Finding>) {
    let settings = match update::Settings::load(paths) {
        Ok(s) => s,
        Err(e) => {
            out.push(finding(
                "update",
                Status::Warn,
                format!("update check is off: {e}"),
            ));
            return;
        }
    };
    if let Some(why) = settings.off {
        out.push(finding(
            "update",
            Status::Ok,
            format!("update check is off ({why})"),
        ));
        return;
    }
    let st = State::load(paths);
    let current = Version::current();
    let ago = |t: Option<i64>| {
        let h = (update::now() - t.unwrap_or(0)).max(0) / 3600;
        if h < 1 {
            "less than an hour ago".to_owned()
        } else {
            format!("{h}h ago")
        }
    };
    let f = match (st.latest_at, st.latest()) {
        (None, _) => {
            finding("update", Status::Ok, "not checked yet").hint("bitgit upgrade --check")
        }
        (Some(_), Some(latest)) if latest > current => finding(
            "update",
            Status::Warn,
            format!("{latest} is available (you have {current})"),
        )
        .hint("bitgit upgrade"),
        (Some(t), _) => finding(
            "update",
            Status::Ok,
            format!("{current} is the latest release (checked {})", ago(Some(t))),
        ),
    };
    out.push(f);
}

fn print_human(r: &Report) {
    for f in &r.checks {
        let status = match f.status {
            Status::Ok => "ok  ",
            Status::Warn => "warn",
            Status::Fail => "FAIL",
        };
        let at = f
            .path
            .as_ref()
            .map(|p| format!(" [{}]", p.display()))
            .unwrap_or_default();
        let fixed = if f.fixed { " (fixed)" } else { "" };
        println!("{status}  {}: {}{at}{fixed}", f.check, f.message);
        if let (Some(h), false) = (&f.hint, f.fixed || f.status == Status::Ok) {
            println!("      hint: {h}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unquote_inverts_shell_quote() {
        for s in ["/a b/bitgit", "/x/it's", "/$(x) `y` \\ \"z\"", "/plain"] {
            assert_eq!(shell_unquote(&common::shell_quote(s)).as_deref(), Some(s));
        }
        assert_eq!(
            shell_unquote("/usr/bin/bitgit").as_deref(),
            Some("/usr/bin/bitgit")
        );
        assert_eq!(shell_unquote("echo x; git"), None);
        assert_eq!(shell_unquote("'unterminated"), None);
        assert_eq!(
            upload_pack_binary("'/a b/bitgit' upload-pack"),
            Some(PathBuf::from("/a b/bitgit"))
        );
        assert_eq!(upload_pack_binary("git upload-pack"), None);
    }

    #[test]
    fn git_versions() {
        assert_eq!(git_version("git version 2.56.0"), Some((2, 56)));
        assert_eq!(
            git_version("git version 2.39.5 (Apple Git-154)"),
            Some((2, 39))
        );
        assert_eq!(git_version("git version 3.0"), Some((3, 0)));
        assert_eq!(git_version("nope"), None);
    }
}
