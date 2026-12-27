use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ghostsweep::assess::{Policy, Verdict};
use ghostsweep::docker::{ComposeFinding, ComposeProject, assess_compose, parse_inspect};
use ghostsweep::git::Checkout;
use ghostsweep::os::canonical;
use ghostsweep::session::{Session, SessionState, Sessions};
use tempfile::TempDir;

const H: u64 = 3600;

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_797_700_000)
}

fn session(host: &str, cwd: &Path, state: SessionState) -> Session {
    let mut s = Session::bare(Some(host.into()), vec![format!("cli-{host}")], state);
    s.cwd = Some(cwd.to_path_buf());
    s.last_activity = Some(now() - Duration::from_secs(30 * H));
    s
}

fn sessions(list: Vec<Session>) -> Sessions {
    Sessions {
        sessions: list,
        desktop_available: true,
        ..Default::default()
    }
}

/// A compose project with one container per (working dir, `claude.session` label).
fn stack(name: &str, containers: &[(Option<&Path>, Option<&str>)]) -> ComposeProject {
    let inspect: Vec<serde_json::Value> = containers
        .iter()
        .enumerate()
        .map(|(i, (dir, session))| {
            let mut labels = serde_json::json!({ "com.docker.compose.project": name });
            if let Some(dir) = dir {
                labels["com.docker.compose.project.working_dir"] = serde_json::json!(dir);
            }
            if let Some(session) = session {
                labels["claude.session"] = serde_json::json!(session);
            }
            serde_json::json!({ "Name": format!("/{name}-{i}"), "Config": { "Labels": labels } })
        })
        .collect();
    let json = serde_json::to_string(&inspect).unwrap();
    parse_inspect(&json).unwrap().remove(0)
}

fn project(name: &str, working_dir: &Path) -> ComposeProject {
    stack(name, &[(Some(working_dir), None)])
}

/// Dirs that exist: a main checkout and a linked worktree under it.
struct Dirs {
    _tmp: TempDir,
    main: PathBuf,
    wt: PathBuf,
}

fn dirs() -> Dirs {
    let tmp = TempDir::new().unwrap();
    let main = canonical(tmp.path()).join("repo");
    let wt = main.join(".claude/worktrees/feat");
    std::fs::create_dir_all(&wt).unwrap();
    Dirs {
        main,
        wt,
        _tmp: tmp,
    }
}

fn checkout_fn(d: &Dirs) -> impl Fn(&Path) -> Option<Checkout> + '_ {
    move |p: &Path| {
        if p.starts_with(&d.wt) {
            Some(Checkout {
                toplevel: d.wt.clone(),
                repo_root: d.main.clone(),
                is_linked_worktree: true,
            })
        } else if p.starts_with(&d.main) {
            Some(Checkout {
                toplevel: d.main.clone(),
                repo_root: d.main.clone(),
                is_linked_worktree: false,
            })
        } else {
            None
        }
    }
}

fn verdict(f: &[ComposeFinding], name: &str) -> Option<Verdict> {
    f.iter()
        .find(|c| c.project.name == name)
        .map(|c| c.judged.decision.verdict)
}

#[test]
fn parses_compose_projects_from_docker_inspect() {
    let json = r#"[
      {"Name": "/app-wt-emqx-1", "State": {"StartedAt": "2026-12-18T10:45:50.708435672Z"},
       "Config": {"Labels": {"com.docker.compose.project": "app-wt",
                             "com.docker.compose.project.working_dir": "/repo/.claude/worktrees/feat",
                             "claude.session": "local_a"}}},
      {"Name": "/app-wt-redis-1", "State": {"StartedAt": "2026-12-18T10:40:00Z"},
       "Config": {"Labels": {"com.docker.compose.project": "app-wt",
                             "com.docker.compose.project.working_dir": "/repo/.claude/worktrees/feat"}}},
      {"Name": "/standalone", "State": {"StartedAt": "2026-12-18T10:40:00Z"}, "Config": {"Labels": null}}
    ]"#;

    let p = parse_inspect(json).unwrap();

    assert_eq!(p.len(), 1);
    assert_eq!(p[0].name, "app-wt");
    assert_eq!(p[0].containers, ["app-wt-emqx-1", "app-wt-redis-1"]);
    assert_eq!(
        p[0].working_dir.as_deref(),
        Some(Path::new("/repo/.claude/worktrees/feat"))
    );
    assert_eq!(p[0].sessions, ["local_a"]);
}

#[test]
fn session_label_gives_an_exact_owner() {
    let d = dirs();
    let s = sessions(vec![session("local_a", &d.main, SessionState::Archived)]);
    let elsewhere = Path::new("/somewhere/else");
    let p = stack("labelled", &[(Some(elsewhere), Some("local_a"))]);

    let f = assess_compose(&[p], &s, &Policy::default(), now(), &checkout_fn(&d));

    assert_eq!(verdict(&f, "labelled"), Some(Verdict::Reap));
}

#[test]
fn worktree_stack_of_dead_session_is_reaped_unless_a_live_session_shares_it() {
    let d = dirs();
    let dead_only = sessions(vec![session("local_a", &d.wt, SessionState::Archived)]);
    let shared = sessions(vec![
        session("local_a", &d.wt, SessionState::Archived),
        session("local_b", &d.wt, SessionState::Running),
    ]);
    let p = project("wt-stack", &d.wt);

    let f1 = assess_compose(
        std::slice::from_ref(&p),
        &dead_only,
        &Policy::default(),
        now(),
        &checkout_fn(&d),
    );
    let f2 = assess_compose(&[p], &shared, &Policy::default(), now(), &checkout_fn(&d));

    assert_eq!(verdict(&f1, "wt-stack"), Some(Verdict::Reap));
    assert_eq!(verdict(&f2, "wt-stack"), Some(Verdict::Keep));
}

#[test]
fn main_checkout_stack_is_never_claimed_by_heuristic() {
    let d = dirs();
    let s = sessions(vec![session("local_a", &d.main, SessionState::Archived)]);

    let f = assess_compose(
        &[project("shared-db", &d.main)],
        &s,
        &Policy::default(),
        now(),
        &checkout_fn(&d),
    );

    assert_eq!(verdict(&f, "shared-db"), None);
}

#[test]
fn stack_whose_dir_is_gone_is_reported_unless_a_live_session_is_there() {
    let d = dirs();
    let gone = d.main.join(".claude/worktrees/deleted");
    let nobody = sessions(vec![session("local_x", &d.wt, SessionState::Idle)]);
    let live_there = sessions(vec![session("local_b", &gone, SessionState::Running)]);

    let f1 = assess_compose(
        &[project("orphan", &gone)],
        &nobody,
        &Policy::default(),
        now(),
        &checkout_fn(&d),
    );
    let f2 = assess_compose(
        &[project("orphan", &gone)],
        &live_there,
        &Policy::default(),
        now(),
        &checkout_fn(&d),
    );

    // No owner is proven, so it is only reported.
    assert_eq!(verdict(&f1, "orphan"), Some(Verdict::Report));
    assert_eq!(f1[0].judged.decision.rule.name(), "compose-dir-gone");
    assert_eq!(verdict(&f2, "orphan"), Some(Verdict::Keep));
}

/// Below a file, the OS answers with another error than "not found".
#[test]
#[cfg(unix)]
fn a_dir_that_cannot_be_looked_at_is_not_taken_for_gone() {
    let d = dirs();
    std::fs::write(d.main.join("file"), "").unwrap();
    let dir = d.main.join("file/deploy");
    let s = sessions(vec![session("local_x", &d.wt, SessionState::Idle)]);
    assert!(judge(&d, &s, &[(Some(&dir), None)]).is_none());
}

#[test]
fn allowlisted_project_is_kept() {
    let d = dirs();
    let s = sessions(vec![session("local_a", &d.wt, SessionState::Archived)]);
    let policy = Policy {
        allow_compose: vec!["wt-*".into()],
        ..Policy::default()
    };

    let f = assess_compose(
        &[project("wt-stack", &d.wt)],
        &s,
        &policy,
        now(),
        &checkout_fn(&d),
    );

    assert_eq!(f[0].judged.decision.rule.name(), "allowlist");
}

#[test]
fn stack_whose_dir_is_gone_is_kept_when_session_sources_are_incomplete() {
    let d = dirs();
    let gone = d.main.join(".claude/worktrees/deleted");
    let mut broken = sessions(vec![session("local_x", &d.wt, SessionState::Idle)]);
    broken.problems.push("~/.claude/sessions is missing".into());
    let empty = sessions(vec![]);

    let f1 = assess_compose(
        &[project("orphan", &gone)],
        &broken,
        &Policy::default(),
        now(),
        &checkout_fn(&d),
    );
    let f2 = assess_compose(
        &[project("orphan", &gone)],
        &empty,
        &Policy::default(),
        now(),
        &checkout_fn(&d),
    );

    assert_eq!(f1[0].judged.decision.rule.name(), "sources-incomplete");
    assert_eq!(f2[0].judged.decision.rule.name(), "sources-incomplete");
}

#[test]
fn worktree_stack_is_not_owned_by_a_session_in_a_parent_dir() {
    let d = dirs();
    // Only the main checkout's session is known; nobody worked in the worktree itself.
    let s = sessions(vec![session("local_main", &d.main, SessionState::Archived)]);

    let f = assess_compose(
        &[project("wt-stack", &d.wt)],
        &s,
        &Policy::default(),
        now(),
        &checkout_fn(&d),
    );

    assert_eq!(verdict(&f, "wt-stack"), None);
}

#[test]
fn live_session_in_a_subdir_of_the_worktree_keeps_its_stack() {
    let d = dirs();
    let sub = d.wt.join("backend");
    std::fs::create_dir_all(&sub).unwrap();
    let s = sessions(vec![
        session("local_a", &d.wt, SessionState::Archived),
        session("local_b", &sub, SessionState::Running),
    ]);

    let f = assess_compose(
        &[project("wt-stack", &d.wt)],
        &s,
        &Policy::default(),
        now(),
        &checkout_fn(&d),
    );

    assert_eq!(verdict(&f, "wt-stack"), Some(Verdict::Keep));
}

#[test]
fn stack_in_an_allowlisted_path_is_kept() {
    let d = dirs();
    let s = sessions(vec![session("local_a", &d.wt, SessionState::Archived)]);
    let policy = Policy {
        allow_paths: vec![d.wt.clone()],
        ..Policy::default()
    };

    let f = assess_compose(
        &[project("wt-stack", &d.wt)],
        &s,
        &policy,
        now(),
        &checkout_fn(&d),
    );

    assert_eq!(f[0].judged.decision.rule.name(), "allowlist");
}

#[test]
fn gone_dir_is_not_owned_by_a_session_in_a_parent_dir() {
    let d = dirs();
    let gone = d.main.join(".claude/worktrees/deleted");
    let s = sessions(vec![session("local_main", &d.main, SessionState::Idle)]);

    let f = assess_compose(
        &[project("orphan", &gone)],
        &s,
        &Policy::default(),
        now(),
        &checkout_fn(&d),
    );

    assert_eq!(f[0].judged.decision.rule.name(), "compose-dir-gone");
}

#[test]
fn containers_labelled_with_different_sessions_are_kept_as_uncertain() {
    let json = r#"[
      {"Name": "/x-a-1", "Config": {"Labels": {"com.docker.compose.project": "x", "claude.session": "local_a"}}},
      {"Name": "/x-b-1", "Config": {"Labels": {"com.docker.compose.project": "x", "claude.session": "local_b"}}}
    ]"#;
    let d = dirs();
    let s = sessions(vec![session("local_a", &d.wt, SessionState::Archived)]);

    let p = parse_inspect(json).unwrap();
    let f = assess_compose(&p, &s, &Policy::default(), now(), &checkout_fn(&d));

    assert_eq!(f[0].judged.decision.rule.name(), "label-conflict");
    assert!(f[0].judged.is_uncertain());
}

/// Judge one project; `None` when nothing claims it.
fn judge(
    d: &Dirs,
    s: &Sessions,
    containers: &[(Option<&Path>, Option<&str>)],
) -> Option<ComposeFinding> {
    let p = stack("x", containers);
    assess_compose(&[p], s, &Policy::default(), now(), &checkout_fn(d)).pop()
}

#[test]
fn blank_session_label_is_no_label() {
    let d = dirs();
    let s = sessions(vec![session("local_b", &d.wt, SessionState::Running)]);

    for blank in ["", "  "] {
        // Nobody owns a main checkout's stack; a worktree's belongs to its sessions.
        assert!(judge(&d, &s, &[(Some(&d.main), Some(blank))]).is_none());
        let f = judge(&d, &s, &[(Some(&d.wt), Some(blank))]).unwrap();
        assert_eq!(f.judged.decision.rule.name(), "session-running");
    }
}

#[test]
fn blank_label_beside_a_real_one_is_not_a_conflict() {
    let d = dirs();
    let s = sessions(vec![session("local_a", &d.wt, SessionState::Archived)]);
    let dir = Some(d.wt.as_path());

    let f = judge(&d, &s, &[(dir, Some("")), (dir, Some("local_a"))]).unwrap();

    assert_eq!(f.judged.decision.rule.name(), "session-archived");
}

#[test]
fn project_is_reaped_only_when_the_owners_of_all_its_containers_are_dead() {
    let d = dirs();
    let gone = d.main.join(".claude/worktrees/other");
    let containers = [(Some(d.wt.as_path()), None), (Some(gone.as_path()), None)];
    let with = |other| {
        sessions(vec![
            session("local_a", &d.wt, SessionState::Archived),
            session("local_b", &gone, other),
        ])
    };

    let live = judge(&d, &with(SessionState::Running), &containers).unwrap();
    let dead = judge(&d, &with(SessionState::Archived), &containers).unwrap();

    assert_eq!(live.judged.decision.rule.name(), "session-running");
    assert_eq!(live.judged.ownership.owner, "local_b");
    assert_eq!(dead.judged.decision.verdict, Verdict::Reap);
}

#[test]
fn dead_label_does_not_cover_a_container_of_another_dir() {
    let d = dirs();
    let elsewhere = Path::new("/somewhere/else");
    let s = sessions(vec![
        session("local_a", elsewhere, SessionState::Archived),
        session("local_b", &d.wt, SessionState::Running),
    ]);

    let f = judge(
        &d,
        &s,
        &[(Some(elsewhere), Some("local_a")), (Some(&d.wt), None)],
    )
    .unwrap();

    assert_eq!(f.judged.decision.rule.name(), "session-running");
    assert_eq!(f.judged.ownership.owner, "local_b");
}

#[test]
fn label_covers_unlabelled_containers_of_the_same_dir() {
    let d = dirs();
    let s = sessions(vec![session("local_a", &d.main, SessionState::Archived)]);
    let dir = Some(d.main.as_path());

    let f = judge(&d, &s, &[(dir, None), (dir, Some("local_a"))]).unwrap();

    assert_eq!(f.judged.decision.verdict, Verdict::Reap);
}

#[test]
fn container_nobody_owns_keeps_a_project_with_a_dead_session() {
    let d = dirs();
    let s = sessions(vec![session("local_a", &d.wt, SessionState::Archived)]);
    let main = Some(d.main.as_path());

    for unowned in [main, None] {
        for claimed in [
            (Some(d.wt.as_path()), None),
            (Some(d.wt.as_path()), Some("local_a")),
        ] {
            let f = judge(&d, &s, &[claimed, (unowned, None)]).unwrap();
            assert_eq!(f.judged.decision.verdict, Verdict::Keep);
            assert_eq!(f.judged.decision.rule.name(), "label-conflict");
        }
    }
}

#[test]
fn running_owner_is_shown_before_a_recent_one() {
    let d = dirs();
    let gone = d.main.join(".claude/worktrees/other");
    let mut recent = session("local_a", &d.wt, SessionState::Idle);
    recent.last_activity = Some(now() - Duration::from_secs(H));
    let s = sessions(vec![
        recent,
        session("local_b", &gone, SessionState::Running),
    ]);

    let f = judge(&d, &s, &[(Some(&d.wt), None), (Some(&gone), None)]).unwrap();

    assert_eq!(f.judged.ownership.owner, "local_b");
}

#[test]
fn allowlisted_path_of_any_container_keeps_the_project() {
    let d = dirs();
    let elsewhere = Path::new("/somewhere/else");
    let s = sessions(vec![session("local_a", &d.wt, SessionState::Archived)]);
    let policy = Policy {
        allow_paths: vec![canonical(elsewhere)],
        ..Policy::default()
    };
    let label = Some("local_a");
    let p = stack("x", &[(Some(&d.wt), label), (Some(elsewhere), label)]);

    let f = assess_compose(&[p], &s, &policy, now(), &checkout_fn(&d));

    assert_eq!(f[0].judged.decision.rule.name(), "allowlist");
}

#[test]
#[cfg(unix)]
fn allowlisted_path_covers_a_stack_started_through_a_symlink() {
    let d = dirs();
    let link = d.main.join("link");
    std::os::unix::fs::symlink(&d.wt, &link).unwrap();
    let s = sessions(vec![session("local_a", &d.wt, SessionState::Archived)]);
    let policy = Policy {
        allow_paths: vec![d.wt.clone()],
        ..Policy::default()
    };
    let p = stack("x", &[(Some(&link), Some("local_a"))]);

    let f = assess_compose(&[p], &s, &policy, now(), &checkout_fn(&d));

    assert_eq!(f[0].judged.decision.rule.name(), "allowlist");
}

#[test]
fn a_label_does_not_silence_a_live_session_in_the_same_dir() {
    let d = dirs();
    let live = session("live", &d.wt, SessionState::Running);
    let dead = session("dead", &d.main, SessionState::Archived);
    let container = |name: &str, label: &str| {
        serde_json::json!({"Name": name, "Config": {"Labels": {
            "com.docker.compose.project": "app",
            "com.docker.compose.project.working_dir": d.wt,
            "claude.session": label,
        }}})
    };
    let list = serde_json::json!([container("/api", "dead"), container("/db", "")]);
    let projects = parse_inspect(&list.to_string()).unwrap();

    let f = assess_compose(
        &projects,
        &sessions(vec![dead, live]),
        &Policy::default(),
        now(),
        &checkout_fn(&d),
    );

    assert_eq!(f[0].judged.decision.rule.name(), "session-running");
}

/// A project whose containers have these `claude.session` labels, all started from `dir`.
fn labelled(dir: &Path, labels: &[Option<&str>]) -> Vec<ComposeProject> {
    let list: Vec<_> = labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let mut l = serde_json::json!({
                "com.docker.compose.project": "app",
                "com.docker.compose.project.working_dir": dir,
            });
            if let Some(id) = label {
                l["claude.session"] = (*id).into();
            }
            serde_json::json!({"Name": format!("/c{i}"), "Config": {"Labels": l}})
        })
        .collect();
    parse_inspect(&serde_json::Value::from(list).to_string()).unwrap()
}

#[test]
fn a_blank_label_marks_what_a_person_started_beside_a_dead_session() {
    let d = dirs();
    let s = sessions(vec![session("dead", &d.main, SessionState::Archived)]);
    let rule = |labels: &[Option<&str>]| {
        let p = labelled(&d.main, labels);
        assess_compose(&p, &s, &Policy::default(), now(), &checkout_fn(&d))[0]
            .judged
            .decision
            .rule
            .name()
    };
    assert_eq!(rule(&[Some("dead"), Some("")]), "label-conflict");
    assert_eq!(rule(&[Some("dead"), None]), "session-archived");
}

#[test]
fn a_label_covers_its_neighbours_after_their_dir_is_gone() {
    let d = dirs();
    let s = sessions(vec![session("dead", &d.main, SessionState::Archived)]);
    let p = labelled(&d.main.join("gone"), &[Some("dead"), None]);
    let f = assess_compose(&p, &s, &Policy::default(), now(), &checkout_fn(&d));
    assert_eq!(f[0].judged.decision.rule.name(), "session-archived");
}

#[test]
fn a_dead_label_yields_to_another_session_in_the_same_worktree() {
    let d = dirs();
    let p = labelled(&d.wt, &[Some("dead")]);
    let rule = |other: SessionState| {
        let s = sessions(vec![
            session("dead", &d.wt, SessionState::Archived),
            session("other", &d.wt, other),
        ]);
        assess_compose(&p, &s, &Policy::default(), now(), &checkout_fn(&d))[0]
            .judged
            .decision
            .rule
            .name()
    };
    assert_eq!(rule(SessionState::Running), "session-running");
    assert_eq!(rule(SessionState::Archived), "session-archived");
}

#[test]
fn the_stack_of_a_deleted_main_checkout_is_never_brought_down() {
    let d = dirs();
    let archived = |dir: &Path| {
        let s = sessions(vec![session("local_a", dir, SessionState::Archived)]);
        let stack = [project("x", dir)];
        let f = assess_compose(&stack, &s, &Policy::default(), now(), &checkout_fn(&d));
        f[0].judged.decision.verdict
    };
    assert_eq!(archived(&d.main.join("deleted")), Verdict::Report);
    // It holds the worktrees and is none itself.
    let around = d.main.join("deleted/.claude/worktrees");
    assert_eq!(archived(&around), Verdict::Report);
    let worktree = d.main.join(".claude/worktrees/deleted");
    assert_eq!(archived(&worktree), Verdict::Reap);
    assert_eq!(archived(&worktree.join("web")), Verdict::Reap);
}
