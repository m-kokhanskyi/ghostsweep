use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use ghostsweep::assess::{Policy, Verdict};
use ghostsweep::claude::ClaudePaths;
use ghostsweep::config::Config;
use ghostsweep::disk::{
    ArtifactFinding, DiskThresholds, Places, assess_artifacts, contents, find_artifacts,
    remove_artifact,
};
use ghostsweep::executor::SysControl;
use ghostsweep::git::{checkout, linked_worktrees, tracks_anything_under};
use ghostsweep::log::Log;
use ghostsweep::os::canonical;
use ghostsweep::pass::{Assessment, Fresh, Scope, Setup, Summary, reap};
use ghostsweep::session::{Session, SessionState, Sessions};
use tempfile::TempDir;

const DAY: u64 = 86_400;
const THRESHOLDS: DiskThresholds = DiskThresholds {
    idle: Duration::from_secs(3 * DAY),
    archived: Duration::from_secs(3600),
    worktree: None,
};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn put(path: &Path, bytes: usize) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![b'x'; bytes]).unwrap();
}

/// Main checkout + linked worktree with build output in both.
struct Repo {
    _dir: TempDir,
    main: PathBuf,
    wt: PathBuf,
}

fn repo() -> Repo {
    let dir = TempDir::new().unwrap();
    let main = dir.path().join("repo");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    fs::write(main.join(".gitignore"), "build/\nnode_modules/\n").unwrap();
    put(&main.join("dist/keep.txt"), 1); // tracked: must never be touched
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "init"]);
    let wt = dir.path().join("wt");
    git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    for root in [&main, &wt] {
        put(&root.join("build/out.bin"), 1000);
        put(&root.join("packages/a/node_modules/x/index.js"), 300);
        put(
            &root.join("packages/a/node_modules/x/node_modules/y/index.js"),
            200,
        );
        put(&root.join("dist/new.js"), 50);
    }
    Repo {
        main: canonical(&main),
        wt: canonical(&wt),
        _dir: dir,
    }
}

fn names() -> Vec<String> {
    ["build", "node_modules", "dist"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn session(host: &str, cwd: &Path, state: SessionState, inactive_days: u64) -> Session {
    let mut s = Session::bare(Some(host.into()), vec![], state);
    s.cwd = Some(cwd.to_path_buf());
    s.last_activity = Some(SystemTime::now() - Duration::from_secs(inactive_days * DAY));
    s
}

fn sessions(list: Vec<Session>) -> Sessions {
    Sessions {
        sessions: list,
        desktop_available: true,
        ..Default::default()
    }
}

/// Git as it is, and these working dirs of processes that stay.
fn places(in_use: &[PathBuf]) -> Places<'_> {
    Places {
        in_use,
        stacks: Some(&[]),
        checkout: &|p| checkout(p),
        worktrees: &|p| linked_worktrees(p),
        may_forget: &|_| Ok(()),
    }
}

/// What a pass finds in the worktree of a session archived five days ago.
fn assess_stale(r: &Repo, policy: &Policy) -> Vec<ArtifactFinding> {
    assess_artifacts(
        &sessions(vec![session("local_a", &r.wt, SessionState::Archived, 5)]),
        policy,
        THRESHOLDS,
        &names(),
        SystemTime::now(),
        &places(&[]),
    )
}

#[test]
fn finds_outermost_ignored_artifact_dirs_only() {
    let r = repo();

    let mut found = find_artifacts(&r.wt, &names());
    found.sort();

    assert_eq!(
        found,
        [r.wt.join("build"), r.wt.join("packages/a/node_modules")]
    );
    assert_eq!(contents(&r.wt.join("packages/a/node_modules")).bytes, 500);
}

/// One project per language, as its tools leave it, all of it gitignored.
#[test]
fn build_output_of_each_language_is_found_and_look_alikes_are_not() {
    let r = repo();
    let output = [
        ("php/composer.json", "php/vendor"),
        ("go/go.mod", "go/vendor"),
        ("ruby/Gemfile", "ruby/vendor/bundle"),
        ("py/.venv/pyvenv.cfg", "py/.venv"),
        ("py/venv/pyvenv.cfg", "py/venv"),
        ("py/setup.py", "py/.mypy_cache"),
        ("ios/Podfile", "ios/Pods"),
        ("swift/Package.swift", "swift/.build"),
        ("net/App.csproj", "net/bin"),
        ("net/App.csproj", "net/obj"),
        ("rust/Cargo.toml", "rust/target"),
        ("java/pom.xml", "java/target"),
        ("kotlin/build.gradle.kts", "kotlin/.kotlin"),
        ("cpp/CMakeLists.txt", "cpp/cmake-build-debug"),
        ("dart/pubspec.yaml", "dart/.dart_tool"),
        ("ex/mix.exs", "ex/deps"),
        ("ex/mix.exs", "ex/_build"),
        ("hs/x.cabal", "hs/dist-newstyle"),
        ("web/package.json", "web/.nuxt"),
    ];
    let look_alikes = [
        "own/vendor",
        "own/bin",
        "own/obj",
        "own/venv",
        "own/deps",
        "own/Pods",
        "own/.build",
        "own/_build",
        "own/bundle",
    ];
    fs::write(r.wt.join(".gitignore"), "/x/\n").unwrap();
    for (project, dir) in output {
        put(&r.wt.join("x").join(project), 1);
        put(&r.wt.join("x").join(dir).join("some/file"), 1);
    }
    for dir in look_alikes {
        put(&r.wt.join("x").join(dir).join("some/file"), 1);
    }
    let sorted = |mut list: Vec<PathBuf>| {
        list.sort();
        list
    };

    let found = find_artifacts(&r.wt.join("x"), &Config::default().artifact_dirs());

    assert_eq!(
        sorted(found),
        sorted(output.map(|(_, dir)| r.wt.join("x").join(dir)).to_vec())
    );
    // Named without a condition, a directory counts wherever it is.
    assert_eq!(
        find_artifacts(&r.wt.join("x/own"), &["vendor".to_string()]),
        [r.wt.join("x/own/vendor")]
    );
}

#[test]
fn stale_worktree_of_dead_session_is_reaped_recent_one_kept() {
    let r = repo();
    let stale = sessions(vec![session("local_a", &r.wt, SessionState::Idle, 5)]);
    let recent = sessions(vec![session("local_a", &r.wt, SessionState::Idle, 2)]);

    let f1 = assess_artifacts(
        &stale,
        &Policy::default(),
        THRESHOLDS,
        &names(),
        SystemTime::now(),
        &places(&[]),
    );
    let f2 = assess_artifacts(
        &recent,
        &Policy::default(),
        THRESHOLDS,
        &names(),
        SystemTime::now(),
        &places(&[]),
    );

    assert_eq!(f1.len(), 2);
    assert!(
        f1.iter()
            .all(|f| f.judged.decision.verdict == Verdict::Reap),
        "{f1:#?}"
    );
    assert_eq!(f1.iter().map(|f| f.bytes).sum::<u64>(), 1500);
    assert!(
        f2.iter()
            .all(|f| f.judged.decision.verdict == Verdict::Keep)
    );
    assert_eq!(f2[0].judged.decision.rule.name(), "artifacts-recent");
}

#[test]
fn main_checkout_and_live_sessions_are_not_touched() {
    let r = repo();
    let s = sessions(vec![
        session("local_main", &r.main, SessionState::Archived, 10),
        session("local_live", &r.wt, SessionState::Running, 10),
    ]);

    let f = assess_artifacts(
        &s,
        &Policy::default(),
        THRESHOLDS,
        &names(),
        SystemTime::now(),
        &places(&[]),
    );

    assert!(
        f.iter().all(|f| f.judged.decision.verdict != Verdict::Reap),
        "{f:#?}"
    );
    assert!(
        f.iter()
            .all(|f| !f.path.starts_with(&r.main) || f.path.starts_with(&r.wt))
    );
}

#[test]
fn ignored_dir_holding_a_tracked_file_is_never_an_artifact() {
    let r = repo();
    put(&r.wt.join("packages/b/build/schema.json"), 10);
    git(&r.wt, &["add", "-f", "packages/b/build/schema.json"]);
    git(&r.wt, &["commit", "-q", "-m", "force-add"]);

    let found = find_artifacts(&r.wt, &names());

    assert!(!found.contains(&r.wt.join("packages/b/build")), "{found:?}");
    assert!(remove_artifact(&r.wt, &r.wt.join("packages/b/build")).is_err());
    assert!(r.wt.join("packages/b/build/schema.json").exists());
}

#[test]
fn artifacts_in_an_allowlisted_path_are_kept() {
    let r = repo();
    let s = sessions(vec![session("local_a", &r.wt, SessionState::Archived, 5)]);
    let policy = Policy {
        allow_paths: vec![r.wt.join("build")],
        ..Policy::default()
    };

    let f = assess_artifacts(
        &s,
        &policy,
        THRESHOLDS,
        &names(),
        SystemTime::now(),
        &places(&[]),
    );

    let build = f.iter().find(|f| f.path == r.wt.join("build")).unwrap();
    assert_eq!(build.judged.decision.rule.name(), "allowlist");
}

#[test]
fn archived_worktree_is_cleaned_after_an_hour_unless_a_session_there_was_only_left_idle() {
    let r = repo();
    let at = |host: &str, state, minutes: u64| {
        let mut s = session(host, &r.wt, state, 0);
        s.last_activity = Some(SystemTime::now() - Duration::from_secs(minutes * 60));
        s
    };
    let rules = |list: Vec<Session>, in_use: &[PathBuf]| {
        let f = assess_artifacts(
            &sessions(list),
            &Policy::default(),
            THRESHOLDS,
            &names(),
            SystemTime::now(),
            &places(in_use),
        );
        assert_eq!(f.len(), 2);
        f[0].judged.decision.rule.name()
    };
    let archived = |minutes| at("local_a", SessionState::Archived, minutes);
    let deleted = at("local_d", SessionState::Deleted, 300);
    let idle_2d = at("local_i", SessionState::Idle, 2 * 24 * 60);

    assert_eq!(rules(vec![archived(59)], &[]), "artifacts-recent");
    assert_eq!(rules(vec![archived(61)], &[]), "artifacts-stale");
    assert_eq!(rules(vec![archived(61), deleted], &[]), "artifacts-stale");
    // One session there was not archived: the longer threshold holds.
    assert_eq!(rules(vec![archived(61), idle_2d], &[]), "artifacts-recent");
    // Someone still works in the worktree, whoever they belong to.
    let inside = [r.wt.join("packages/a")];
    assert_eq!(rules(vec![archived(61)], &inside), "worktree-in-use");
    assert_eq!(
        rules(vec![archived(61)], std::slice::from_ref(&r.main)),
        "artifacts-stale"
    );
}

#[test]
fn an_artifact_holding_an_allowlisted_path_is_kept() {
    let r = repo();
    let policy = Policy {
        allow_paths: vec![r.wt.join("build/keep")],
        ..Policy::default()
    };

    let f = assess_stale(&r, &policy);

    let rule = |path: &str| {
        let found = f.iter().find(|f| f.path == r.wt.join(path)).unwrap();
        found.judged.decision.rule.name()
    };
    assert_eq!(rule("build"), "allowlist");
    assert_eq!(rule("packages/a/node_modules"), "artifacts-stale");
}

#[test]
fn build_output_of_a_nested_repository_or_worktree_is_left_alone() {
    let r = repo();
    let repository = r.wt.join("vendor");
    put(&repository.join("build/tracked.c"), 10);
    git(&repository, &["init", "-q"]);
    git(&repository, &["add", "."]);
    git(&repository, &["commit", "-q", "-m", "init"]);
    let worktree = r.wt.join("agents/one");
    let at = worktree.to_str().unwrap();
    git(&r.main, &["worktree", "add", "-q", "--detach", at]);
    put(&worktree.join("build/out.bin"), 10);

    let mut found = find_artifacts(&r.wt, &names());
    found.sort();

    assert_eq!(
        found,
        [r.wt.join("build"), r.wt.join("packages/a/node_modules")]
    );
    for nested in [repository.join("build"), worktree.join("build")] {
        assert!(remove_artifact(&r.wt, &nested).is_err());
        assert!(nested.exists());
    }
}

#[test]
fn an_artifact_that_is_or_holds_a_checkout_is_left_alone() {
    let r = repo();
    let itself = r.wt.join("packages/b/build");
    let holder = r.wt.join("packages/c/build");
    let inside = holder.join("deps/lib");
    for repository in [&itself, &inside] {
        put(&repository.join("tracked.c"), 10);
        git(repository, &["init", "-q"]);
    }

    let f = assess_stale(&r, &Policy::default());

    let mut paths: Vec<_> = f.into_iter().map(|f| f.path).collect();
    paths.sort();
    assert_eq!(
        paths,
        [r.wt.join("build"), r.wt.join("packages/a/node_modules")]
    );
    for artifact in [&itself, &holder] {
        assert!(remove_artifact(&r.wt, artifact).is_err());
    }
    assert!(itself.join("tracked.c").exists());
    assert!(inside.join("tracked.c").exists());
}

/// Needs a filesystem where `Build` and `build` are one directory (macOS, Windows).
#[test]
fn a_tracked_file_is_seen_when_the_index_spells_the_directory_in_another_case() {
    let r = repo();
    put(&r.wt.join("packages/b/Build/tracked.txt"), 10);
    if !r.wt.join("packages/b/build").exists() {
        return;
    }
    git(&r.wt, &["add", "-f", "packages/b/Build/tracked.txt"]);
    git(&r.wt, &["commit", "-q", "-m", "tracked"]);
    let dir = r.wt.join("packages/b");
    fs::rename(dir.join("Build"), dir.join("moved")).unwrap();
    fs::rename(dir.join("moved"), dir.join("build")).unwrap();

    let found = find_artifacts(&r.wt, &names());

    assert!(!found.contains(&dir.join("build")), "{found:?}");
    assert!(remove_artifact(&r.wt, &dir.join("build")).is_err());
    assert!(dir.join("build/tracked.txt").exists());
}

#[test]
fn brackets_in_a_path_are_not_a_glob() {
    let r = repo();
    // As a glob, `[ab]/build` would match this tracked file.
    put(&r.wt.join("a/build"), 1);
    git(&r.wt, &["add", "a/build"]);
    assert!(!tracks_anything_under(&r.wt, &r.wt.join("[ab]/build")));

    let route = r.wt.join("pages/[id]");
    put(&route.join("build/out.bin"), 10);
    remove_artifact(&r.wt, &route.join("build")).unwrap();
    assert!(!route.join("build").exists());

    put(&route.join("build/tracked.js"), 10);
    git(&r.wt, &["add", "-f", "pages"]);
    assert!(tracks_anything_under(&r.wt, &route.join("build")));
}

#[test]
fn removing_an_artifact_leaves_its_neighbours() {
    let r = repo();
    let artifact = r.wt.join("packages/a/node_modules");
    put(&r.wt.join("packages/a/index.js"), 10);

    remove_artifact(&r.wt, &artifact).unwrap();

    assert!(!artifact.exists());
    for kept in ["packages/a/index.js", "build/out.bin", "dist/keep.txt"] {
        assert!(r.wt.join(kept).exists(), "{kept}");
    }
    assert!(r.main.join("packages/a/node_modules").exists());
}

#[test]
fn nothing_is_removed_from_a_main_checkout_or_outside_the_worktree() {
    let r = repo();
    let main_build = r.main.join("build");

    assert!(remove_artifact(&r.main, &main_build).is_err());
    let outside = Err("path is outside its checkout".into());
    assert_eq!(remove_artifact(&r.wt, &main_build), outside);
    assert!(remove_artifact(&r.wt, &r.wt.join("../repo/build")).is_err());
    assert_eq!(remove_artifact(&r.wt, &r.wt), outside);

    assert!(main_build.join("out.bin").exists());
    assert!(r.wt.join("build/out.bin").exists());
}

#[test]
fn a_directory_git_no_longer_ignores_is_not_removed() {
    let r = repo();
    let artifact = r.wt.join("build");
    assert!(find_artifacts(&r.wt, &names()).contains(&artifact));

    fs::write(r.wt.join(".gitignore"), "node_modules/\n").unwrap();

    assert!(remove_artifact(&r.wt, &artifact).is_err());
    assert!(artifact.join("out.bin").exists());
}

#[test]
#[cfg(unix)]
fn an_artifact_holding_an_unreadable_directory_is_not_removed_in_part() {
    use std::os::unix::fs::PermissionsExt;
    let r = repo();
    let artifact = r.wt.join("build");
    let locked = artifact.join("locked");
    put(&locked.join("file"), 1);
    let mode = |m| fs::set_permissions(&locked, fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    let readable_anyway = fs::read_dir(&locked).is_ok(); // root

    let removed = remove_artifact(&r.wt, &artifact);

    if !readable_anyway {
        mode(0o755);
        assert!(removed.is_err());
        assert!(artifact.join("out.bin").exists());
    }
}

#[test]
fn what_git_cannot_answer_counts_as_tracked() {
    let dir = tempfile::TempDir::new().unwrap();
    let inside = dir.path().join("build");
    assert!(ghostsweep::git::tracks_anything_under(dir.path(), &inside));
}

#[test]
fn a_file_tracked_by_the_checkout_around_the_worktree_is_kept() {
    let r = repo();
    let inner = r.main.join("inner");
    put(&inner.join("build/keep"), 1);
    git(&r.main, &["add", "--force", "inner/build/keep"]); // a repository made by this test
    git(&r.main, &["commit", "-q", "-m", "before the worktree"]);
    fs::remove_dir_all(&inner).unwrap();
    // Without the file in its own index.
    git(&r.main, &["worktree", "add", "-q", "inner", "HEAD~1"]);
    put(&inner.join("build/keep"), 1);
    put(&inner.join("node_modules/x"), 1);

    assert_eq!(
        find_artifacts(&inner, &names()),
        [inner.join("node_modules")]
    );
    assert!(remove_artifact(&inner, &inner.join("build")).is_err());
}

#[test]
fn accented_names_in_either_spelling_are_cleaned_and_their_tracked_files_kept() {
    for name in ["\u{e9}", "e\u{301}", "\u{438}\u{306}"] {
        let r = repo();
        put(&r.wt.join(name).join("build/out"), 1);
        put(&r.wt.join("own").join(name).join("build/tracked"), 1);
        let own = format!("own/{name}/build/tracked");
        git(&r.wt, &["add", "--force", &own]); // a repository made by this test

        let found = find_artifacts(&r.wt, &names());

        let has = |dir: &Path| found.iter().any(|f| f.starts_with(dir));
        assert!(has(&r.wt.join(name)), "{}", name.escape_unicode());
        assert!(!has(&r.wt.join("own")), "{}", name.escape_unicode());
    }
}

#[test]
fn a_negated_pattern_does_not_count_as_ignored() {
    let r = repo();
    put(&r.wt.join("sub/build/out"), 1);
    fs::write(r.wt.join("sub/.gitignore"), "!build/\n").unwrap();

    let found = find_artifacts(&r.wt, &names());

    assert!(!found.contains(&r.wt.join("sub/build")), "{found:?}");
}

/// What a pass works from in a fake home whose only session is `record`.
fn setup_with(home: &Path, record: &serde_json::Value) -> Setup {
    let paths = ClaudePaths {
        desktop_sessions: home.join("desktop"),
        registry: home.join("claude/sessions"),
        projects: home.join("claude/projects"),
        other_projects: vec![],
    };
    for dir in [&paths.desktop_sessions, &paths.registry, &paths.projects] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(
        paths.desktop_sessions.join("local_a.json"),
        record.to_string(),
    )
    .unwrap();
    Setup {
        config: Config::default(),
        policy: Policy::default(),
        paths,
        scope: Scope::default(),
    }
}

#[test]
fn build_output_that_is_in_use_again_right_before_the_deletion_stays() {
    let r = repo();
    let due = Assessment {
        artifacts: assess_stale(&r, &Policy::default()),
        ..Default::default()
    };
    assert_eq!(due.artifacts.len(), 2);
    let deleted = |archived: bool| {
        let home = TempDir::new().unwrap();
        let record = serde_json::json!({"sessionId": "local_a", "cwd": r.wt, "isArchived": archived,
            "lastActivityAt": SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64});
        let setup = setup_with(home.path(), &record);
        let mut summary = Summary::default();
        let mut ctl = SysControl::new().unwrap();
        reap(
            &due,
            "auto",
            &Log::open(None),
            &mut ctl,
            &mut Fresh::new(&setup),
            &mut summary,
        );
        summary.dirs
    };

    assert_eq!(deleted(false), 0, "its session was reopened");
    let mut stays = Command::new(env!("CARGO_BIN_EXE_ghostsweep"))
        .args(["__sleep", "30"])
        .current_dir(r.wt.join("packages"))
        // These tests may run in an agent's shell.
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_CODE_HOST_SESSION_ID")
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let while_there = deleted(true);
    stays.kill().unwrap();
    stays.wait().unwrap();
    assert_eq!(while_there, 0, "somebody started a process there");
    assert_eq!(deleted(true), 2);
}

#[test]
fn a_checkout_inside_an_artifact_is_seen_however_its_git_dir_is_spelled() {
    let dir = TempDir::new().unwrap();
    put(&dir.path().join("deps/lib/.GIT/HEAD"), 1);
    let found = contents(dir.path()).git_entry;
    assert_eq!(found, Some(dir.path().join("deps/lib/.GIT")));
}

/// A sparse checkout of a partial clone reads an absent `.gitignore` from the
/// index, and git would fetch it with the command its config names.
#[test]
#[cfg(unix)]
fn asking_what_is_ignored_fetches_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let (source, clone) = (dir.path().join("source"), dir.path().join("clone"));
    fs::create_dir_all(source.join("sub")).unwrap();
    fs::write(source.join("sub/.gitignore"), "build/\n").unwrap();
    git(&source, &["init", "-q"]);
    git(&source, &["config", "uploadpack.allowFilter", "true"]);
    git(
        &source,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    git(&source, &["add", "."]);
    git(&source, &["commit", "-q", "-m", "init"]);
    let url = format!("file://{}", source.display());
    let to = clone.to_str().unwrap();
    let filter = "--filter=blob:none";
    git(dir.path(), &["clone", "-q", "-n", filter, &url, to]);
    git(&clone, &["sparse-checkout", "set", "--no-cone", "/none"]);
    git(&clone, &["read-tree", "-m", "-u", "HEAD"]);
    let (ran, fetch) = (dir.path().join("ran"), dir.path().join("fetch"));
    let script = format!("#!/bin/sh\ntouch '{}'\nexit 1\n", ran.display());
    fs::write(&fetch, script).unwrap();
    fs::set_permissions(&fetch, fs::Permissions::from_mode(0o755)).unwrap();
    let fetch = fetch.to_str().unwrap();
    git(&clone, &["config", "remote.origin.uploadpack", fetch]);
    put(&clone.join("sub/build/out"), 1);

    assert!(find_artifacts(&clone, &names()).is_empty());
    assert!(!ran.exists());
}
