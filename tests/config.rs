//! Global config, project manifest `.bitgit.toml`, projects.json.

use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use bitgit::config::{
    Config, GitRef, ProjectManifest, RepoSpec, find_project_root, projects, scan_repos,
};
use bitgit::gitx::testutil::{TestDir, TestRemote, git};
use bitgit::manifest::TaskId;
use bitgit::paths::Paths;
use bitgit::repoid::RepoId;

/// A sample `.bitgit.toml` with comments (no `refs` or `[pr]`).
const EXAMPLE: &str = r#"
[project]
name = "proj-a"

[[repo]]
name = "api"                               # 目录名，任务工作区内使用
url = "git@github.com:org/api.git"
ref = "main"                               # 或 "sha:..." 锁定版本，或 "tag:v2.3"
sparse = ["src/server"]                  # 可选，默认关闭
setup = "pnpm install --frozen-lockfile"   # 可选，在模板内执行

[[repo]]
name = "web"
url = "git@github.com:org/web.git"
ref = "main"

[task]
branch_prefix = "agent"                    # 可选，默认 agent
"#;

fn spec(name: &str) -> RepoSpec {
    RepoSpec {
        name: name.into(),
        url: format!("git@github.com:org/{name}.git"),
        git_ref: None,
        sparse: vec![],
        setup: None,
        refs: Default::default(),
    }
}

fn invalid(text: &str) -> String {
    match ProjectManifest::parse(text) {
        Ok(m) => panic!("expected an error, parsed {m:?}"),
        Err(e) => e.to_string(),
    }
}

fn one_repo(fields: &str) -> String {
    format!("[project]\nname = \"p\"\n[[repo]]\n{fields}\n")
}

// ---------------------------------------------------------------------------
// .bitgit.toml

#[test]
fn design_example_parses() {
    let m = ProjectManifest::parse(EXAMPLE).unwrap();
    assert_eq!(m.project.name, "proj-a");
    assert_eq!(m.task.branch_prefix, "agent");
    assert_eq!(m.repos.len(), 2);
    let api = m.repo("api").unwrap();
    assert_eq!(api.url, "git@github.com:org/api.git");
    assert_eq!(api.git_ref, Some(GitRef::Branch("main".into())));
    assert_eq!(api.sparse, ["src/server"]);
    assert_eq!(api.setup.as_deref(), Some("pnpm install --frozen-lockfile"));
    let web = m.repo("web").unwrap();
    assert_eq!(web.sparse, Vec::<String>::new());
    assert_eq!(web.setup, None);
    assert_eq!(
        m.branch_for(&TaskId::parse("PROJ-123").unwrap()),
        "agent/PROJ-123"
    );
    assert_eq!(
        api.repo_id(&Config::default()).unwrap().as_str(),
        "github.com-org-api"
    );
}

#[test]
fn ref_forms_and_defaults() {
    let m = ProjectManifest::parse(
        r#"
[project]
name = "p"
[[repo]]
name = "a"
url = "https://github.com/org/a"
ref = "sha:a1B2c3d4"
[[repo]]
name = "b"
url = "https://github.com/org/b"
ref = "tag:v2.3"
[[repo]]
name = "c"
url = "https://github.com/org/c"
ref = "release/1.x"
[[repo]]
name = "d"
url = "https://github.com/org/d"
"#,
    )
    .unwrap();
    let refs: Vec<_> = m.repos.iter().map(|r| r.git_ref.clone()).collect();
    assert_eq!(
        refs,
        [
            Some(GitRef::Sha("a1B2c3d4".into())),
            Some(GitRef::Tag("v2.3".into())),
            Some(GitRef::Branch("release/1.x".into())),
            None,
        ]
    );
    assert_eq!(m.task.branch_prefix, "agent", "missing [task] → default");
}

#[test]
fn round_trip() {
    let m = ProjectManifest::parse(EXAMPLE).unwrap();
    let again = ProjectManifest::parse(&m.to_toml().unwrap()).unwrap();
    assert_eq!(m, again);

    let mut built = ProjectManifest::new("x", vec![spec("api"), spec("web")]);
    built.repos[0].git_ref = Some(GitRef::Tag("v1".into()));
    built.repos[1].sparse = vec!["a".into(), "b/c".into()];
    built.task.branch_prefix = "bots/agent".into();
    let tmp = TestDir::new();
    built.save(tmp.path()).unwrap();
    assert_eq!(ProjectManifest::load(tmp.path()).unwrap(), built);
}

#[test]
fn pr_title_prefix_parses_and_is_checked() {
    let m = ProjectManifest::parse("[project]\nname = \"p\"\n").unwrap();
    assert!(m.pr.title_prefix.is_empty());
    assert!(
        !m.to_toml().unwrap().contains("[pr]"),
        "absent stays absent"
    );

    let text = "[project]\nname = \"p\"\n[pr]\ntitle_prefix = { testing = \"[WIP] \" }\n";
    let m = ProjectManifest::parse(text).unwrap();
    assert_eq!(m.pr.title_prefix["testing"], "[WIP] ");
    assert_eq!(ProjectManifest::parse(&m.to_toml().unwrap()).unwrap(), m);

    let e = invalid("[project]\nname = \"p\"\n[pr]\ntitle_prefix = { testing = 1 }\n");
    assert!(e.contains("string"), "{e}");
    let e = invalid("[project]\nname = \"p\"\n[pr]\ntitle = \"x\"\n");
    assert!(e.contains("title"), "{e}");
    let e = invalid("[project]\nname = \"p\"\n[pr]\ntitle_prefix = { \"a b\" = \"x\" }\n");
    assert!(e.contains("pr.title_prefix"), "{e}");
}

#[test]
fn rejects_unknown_fields() {
    let e = invalid(&one_repo("name = \"a\"\nurl = \"/srv/a\"\nbranch = \"x\""));
    assert!(e.contains("branch"), "{e}");
    let e = invalid("[project]\nname = \"p\"\ncolour = 1\n");
    assert!(e.contains("colour"), "{e}");
}

#[test]
fn rejects_bad_repo_names() {
    for bad in ["", ".", "..", "a/b", "a\\\\b", "-x", ".x"] {
        let e = invalid(&one_repo(&format!("name = \"{bad}\"\nurl = \"/srv/a\"")));
        assert!(e.contains("repo name"), "{bad:?}: {e}");
    }
}

#[test]
fn rejects_duplicate_names() {
    let text = "[project]\nname = \"p\"\n\
        [[repo]]\nname = \"a\"\nurl = \"/srv/a\"\n\
        [[repo]]\nname = \"a\"\nurl = \"/srv/b\"\n";
    assert!(invalid(text).contains("duplicate repo name"));
}

#[test]
fn rejects_bad_url() {
    for bad in ["", "not a url", "https://github.com/"] {
        let e = invalid(&one_repo(&format!("name = \"a\"\nurl = \"{bad}\"")));
        assert!(e.contains("repo id"), "{bad:?}: {e}");
    }
}

#[test]
fn rejects_bad_refs() {
    for bad in ["sha:xyz123", "sha:abc", "tag:", "-main", "", "has space"] {
        let e = invalid(&one_repo(&format!(
            "name = \"a\"\nurl = \"/srv/a\"\nref = \"{bad}\""
        )));
        assert!(e.contains("ref"), "{bad:?}: {e}");
    }
}

#[test]
fn rejects_bad_branch_prefix() {
    for bad in ["", "a//b", "-x", "a b", "x.lock", "/agent"] {
        let e = invalid(&format!(
            "[project]\nname = \"p\"\n[task]\nbranch_prefix = \"{bad}\"\n"
        ));
        assert!(e.contains("branch_prefix"), "{bad:?}: {e}");
    }
}

#[test]
fn rejects_empty_project_name_and_missing_project() {
    assert!(invalid("[project]\nname = \"\"\n").contains("project.name"));
    assert!(invalid("[[repo]]\nname = \"a\"\nurl = \"/srv/a\"\n").contains("project"));
}

#[test]
fn template_variant() {
    let plain = spec("api");
    assert_eq!(plain.template_variant(), None);

    let mut a = spec("api");
    a.sparse = vec!["src/server".into(), "lib".into()];
    a.setup = Some("pnpm install".into());
    let v = a.template_variant().unwrap();
    assert_eq!(v.len(), 8);
    assert!(
        v.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "{v}"
    );

    // Same config (modulo normalization) → same variant.
    let mut same = spec("other-name");
    same.sparse = vec!["lib/".into(), " src/server".into(), "lib".into()];
    same.setup = Some("  pnpm install\n".into());
    assert_eq!(same.template_variant().as_deref(), Some(v.as_str()));

    // Different config → different variant.
    let mut diff = a.clone();
    diff.setup = Some("npm ci".into());
    assert_ne!(diff.template_variant().as_deref(), Some(v.as_str()));
    let mut only_sparse = spec("api");
    only_sparse.sparse = vec!["lib".into()];
    let mut only_setup = spec("api");
    only_setup.setup = Some("lib".into());
    assert!(only_sparse.template_variant().is_some());
    assert_ne!(
        only_sparse.template_variant(),
        only_setup.template_variant()
    );

    // Blank setup counts as unset.
    let mut blank = spec("api");
    blank.setup = Some("  ".into());
    assert_eq!(blank.template_variant(), None);

    // Usable as a template path component.
    let id = RepoId::parse("github.com-org-api").unwrap();
    Paths::new("/h").template(&id, Some(&v));
}

#[test]
fn find_root_walks_up() {
    let tmp = TestDir::new();
    let root = tmp.path().join("proj");
    let deep = root.join("api/src/x");
    fs::create_dir_all(&deep).unwrap();
    assert_eq!(find_project_root(&deep).unwrap(), None);
    ProjectManifest::new("proj", vec![]).save(&root).unwrap();
    assert_eq!(find_project_root(&deep).unwrap(), Some(root.clone()));
    assert_eq!(find_project_root(&root).unwrap(), Some(root));
}

#[test]
fn scan_finds_direct_child_repos() {
    let remote = TestRemote::new();
    let proj = remote.root().join("proj");
    fs::create_dir_all(proj.join("plain-dir")).unwrap();
    fs::create_dir_all(proj.join(".agents/T/x/.git")).unwrap();
    fs::write(proj.join("file.txt"), "x").unwrap();
    git(&proj, &["clone", "-q", &remote.url(), "api"]);
    git(&proj, &["init", "-q", "local-only"]);

    let found = scan_repos(&proj).unwrap();
    let names: Vec<_> = found.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["api", "local-only"]);
    assert_eq!(found[0].origin_url.as_deref(), Some(remote.url().as_str()));
    assert_eq!(found[0].path, proj.join("api"));
    assert_eq!(found[1].origin_url, None);
}

// ---------------------------------------------------------------------------
// config.toml

#[test]
fn config_missing_file_gives_defaults() {
    let tmp = TestDir::new();
    let cfg = Config::load(&Paths::new(tmp.path().join("nope"))).unwrap();
    assert_eq!(cfg, Config::default());
    assert_eq!(cfg.freshness_ttl, Duration::from_secs(30));
    assert_eq!(cfg.fetch_timeout, Duration::from_secs(3600));
    assert_eq!(cfg.refresh_timeout, Duration::from_secs(600));
    assert_eq!(cfg.template_max_age, Duration::from_secs(24 * 3600));
    assert_eq!(Config::parse("").unwrap(), Config::default());
}

#[test]
fn config_full() {
    let tmp = TestDir::new();
    let paths = Paths::new(tmp.path());
    fs::write(
        paths.config_file(),
        r#"
[freshness]
ttl = "5m"
fetch_timeout = "2h"

[template]
max_age = "2h"

[alias]
"github.com-org-oldname" = "github.com-org-api"

[repo."github.com-org-api"]
fetch = ["main", "release/*"]
"#,
    )
    .unwrap();
    let cfg = Config::load(&paths).unwrap();
    assert_eq!(cfg.freshness_ttl, Duration::from_secs(300));
    assert_eq!(cfg.fetch_timeout, Duration::from_secs(7200));
    // Set before the two were split, it still bounds refreshes too.
    assert_eq!(cfg.refresh_timeout, Duration::from_secs(7200));
    assert_eq!(cfg.template_max_age, Duration::from_secs(7200));
    let api = RepoId::parse("github.com-org-api").unwrap();
    assert_eq!(
        cfg.fetch_patterns(&api).unwrap(),
        ["main".to_string(), "release/*".to_string()]
    );
    assert_eq!(
        cfg.fetch_patterns(&RepoId::parse("github.com-org-web").unwrap()),
        None
    );

    // Alias applies to ids derived from manifest urls.
    let mut old = spec("api");
    old.url = "https://github.com/org/oldname.git".into();
    assert_eq!(old.repo_id(&cfg).unwrap(), api);
    assert_eq!(
        old.repo_id(&Config::default()).unwrap().as_str(),
        "github.com-org-oldname"
    );
}

#[test]
fn refresh_timeout_is_its_own_or_follows_fetch_timeout() {
    let both =
        Config::parse("[freshness]\nfetch_timeout = \"2h\"\nrefresh_timeout = \"3m\"\n").unwrap();
    assert_eq!(both.fetch_timeout, Duration::from_secs(7200));
    assert_eq!(both.refresh_timeout, Duration::from_secs(180));
    let only = Config::parse("[freshness]\nrefresh_timeout = \"3m\"\n").unwrap();
    assert_eq!(only.fetch_timeout, Duration::from_secs(3600));
    assert_eq!(only.refresh_timeout, Duration::from_secs(180));
}

#[test]
fn config_unknown_fields_named() {
    for (text, field) in [
        ("[freshness]\nttl = \"1s\"\nttll = \"2s\"\n", "ttll"),
        ("[templates]\nmax_age = \"1h\"\n", "templates"),
        ("[repo.\"a-b\"]\nfetchh = [\"main\"]\n", "fetchh"),
        ("color = true\n", "color"),
    ] {
        let e = Config::parse(text).unwrap_err().to_string();
        assert!(e.contains(field), "{field}: {e}");
    }
}

#[test]
fn config_bad_values() {
    for (text, needle) in [
        ("[freshness]\nttl = \"30x\"\n", "freshness.ttl"),
        ("[freshness]\nttl = 30\n", "ttl"),
        (
            "[freshness]\nfetch_timeout = \"0s\"\n",
            "freshness.fetch_timeout",
        ),
        (
            "[freshness]\nrefresh_timeout = \"0s\"\n",
            "freshness.refresh_timeout",
        ),
        ("[template]\nmax_age = \"\"\n", "template.max_age"),
        ("[alias]\n\"a/b\" = \"c\"\n", "alias"),
        ("[alias]\n\"a\" = \"b\"\n\"b\" = \"a\"\n", "cycle"),
        ("[repo.\"x\"]\nfetch = []\n", "fetch"),
        ("[repo.\"x\"]\nfetch = [\"-x\"]\n", "fetch"),
        ("[repo.\"x\"]\nfetch = [\"a:b\"]\n", "fetch"),
        ("[repo.\"..\"]\nfetch = [\"main\"]\n", "repo"),
    ] {
        let e = Config::parse(text).unwrap_err().to_string();
        assert!(e.contains(needle), "{text:?}: {e}");
    }
}

// ---------------------------------------------------------------------------
// projects.json

#[test]
fn projects_register_list_prune() {
    let tmp = TestDir::new();
    let paths = Paths::new(tmp.path().join("home"));
    assert_eq!(
        projects::list(&paths).unwrap(),
        Vec::<std::path::PathBuf>::new()
    );
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    assert!(projects::register(&paths, &b).unwrap());
    assert!(projects::register(&paths, &a).unwrap());
    assert!(!projects::register(&paths, &a).unwrap(), "dedup");
    assert!(
        !projects::register(&paths, &a.join("../a")).unwrap(),
        "dedup after canonicalize"
    );
    assert_eq!(projects::list(&paths).unwrap(), [a.clone(), b.clone()]);

    fs::remove_dir(&b).unwrap();
    assert_eq!(projects::prune(&paths).unwrap().gone, [b]);
    assert_eq!(projects::list(&paths).unwrap(), [a]);
}

#[test]
fn damaged_projects_file_reads_as_empty_and_is_rewritten() {
    let tmp = TestDir::new();
    let paths = Paths::new(tmp.path().join("home"));
    fs::create_dir_all(paths.home()).unwrap();
    fs::write(paths.projects_file(), "{\"version\": 1, \"proj").unwrap();
    assert!(projects::list(&paths).unwrap().is_empty());
    assert_eq!(
        projects::prune(&paths).unwrap(),
        projects::Pruned::default()
    );
    let a = tmp.path().join("a");
    fs::create_dir_all(&a).unwrap();
    assert!(projects::register(&paths, &a).unwrap());
    assert_eq!(projects::list(&paths).unwrap(), [a.canonicalize().unwrap()]);
}

#[test]
fn projects_concurrent_register_loses_nothing() {
    let tmp = TestDir::new();
    let paths = Arc::new(Paths::new(tmp.path().join("home")));
    let dirs: Vec<_> = (0..16)
        .map(|i| {
            let d = tmp.path().join(format!("p{i:02}"));
            fs::create_dir_all(&d).unwrap();
            d
        })
        .collect();
    let handles: Vec<_> = dirs
        .iter()
        .cloned()
        .map(|d| {
            let paths = Arc::clone(&paths);
            thread::spawn(move || projects::register(&paths, &d).unwrap())
        })
        .collect();
    for h in handles {
        assert!(h.join().unwrap());
    }
    assert_eq!(projects::list(&paths).unwrap(), dirs);
}

#[test]
fn repo_ref_aliases() {
    let m = ProjectManifest::parse(
        r#"
[project]
name = "p"

[[repo]]
name = "core"
url = "git@github.com:org/core.git"
refs = { testing = "staging", pin = "sha:abcdef12" }

[[repo]]
name = "cli"
url = "git@github.com:org/cli.git"
"#,
    )
    .unwrap();
    let core = m.repo("core").unwrap();
    assert_eq!(core.ref_for("testing").unwrap().to_string(), "staging");
    assert_eq!(core.ref_for("pin").unwrap().to_string(), "sha:abcdef12");
    assert_eq!(core.ref_for("release").unwrap().to_string(), "release");
    let cli = m.repo("cli").unwrap();
    assert_eq!(cli.ref_for("testing").unwrap().to_string(), "testing");
    assert!(cli.ref_for("-x").is_err());
    // Round trip through to_toml keeps the table.
    let again = ProjectManifest::parse(&m.to_toml().unwrap()).unwrap();
    assert_eq!(again, m);

    let bad = invalid(
        "[project]\nname = \"p\"\n[[repo]]\nname = \"a\"\nurl = \"git@github.com:o/a.git\"\nrefs = { \"-x\" = \"main\" }\n",
    );
    assert!(bad.contains("refs key"), "{bad}");
}
