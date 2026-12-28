//! The interactive screen: what it shows, and what a person can and cannot stop from it.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use ghostsweep::assess::{
    Decision, Finding, Judged, Kind, Ownership, Policy, Verdict, worktree_is_dead,
};
use ghostsweep::config::Mode;
use ghostsweep::disk::ArtifactFinding;
use ghostsweep::docker::{ComposeFinding, ComposeProject};
use ghostsweep::log::Entry;
use ghostsweep::pass::Assessment;
use ghostsweep::rule::Rule;
use ghostsweep::session::{Session, SessionState, Sessions};
use ghostsweep::simulator::{Simulator, SimulatorFinding};
use ghostsweep::stats::Stats;
use ghostsweep::ui::app::{App, CleanedRow, Facts, Job, Modal, Row, Tab};
use ghostsweep::ui::charts;
use ghostsweep::ui::model::{Group, Item, groups, may_clean, still_stoppable};
use ghostsweep::ui::view;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Color;

fn finding(pid: u32, owner: &str, verdict: Verdict, rule: Rule) -> Finding {
    Finding {
        pid,
        ppid: Some(1),
        started: SystemTime::UNIX_EPOCH,
        kind: Kind::Process,
        command: format!("node server-{pid}.js --port {pid}"),
        age: Duration::from_secs(3600),
        memory: 0,
        live_agent: None,
        judged: Judged {
            ownership: Ownership {
                owner: owner.into(),
                owner_title: Some(format!("Title of {owner}")),
                owner_cwd: Some(PathBuf::from("/repo")),
                owner_state: "state".into(),
                shared: false,
            },
            decision: Decision::new(verdict, rule, "because"),
            last_activity: None,
        },
    }
}

fn assessment(sessions: &[(&str, SessionState)], procs: Vec<Finding>) -> Assessment {
    Assessment {
        sessions: Sessions {
            sessions: sessions
                .iter()
                .map(|(id, st)| Session::bare(Some(id.to_string()), vec![], st.clone()))
                .collect(),
            ..Default::default()
        },
        procs,
        ..Default::default()
    }
}

fn group_of(state: SessionState, procs: Vec<Finding>) -> Group {
    groups(&assessment(&[("local_a", state)], procs)).remove(0)
}

fn press(app: &mut App, code: KeyCode) -> Option<Job> {
    app.on_key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn app_with(a: Assessment) -> App {
    let mut app = App::default();
    app.show(a, true);
    app
}

fn screen(app: &App) -> String {
    screen_at(app, 120, 30)
}

fn screen_at(app: &App, width: u16, height: u16) -> String {
    let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
    t.draw(|f| view::draw(f, app)).unwrap();
    let b = t.backend().buffer().clone();
    (0..b.area.height)
        .map(|y| {
            (0..b.area.width)
                .map(|x| b[(x, y)].symbol().to_string())
                .collect::<String>()
                + "\n"
        })
        .collect()
}

#[test]
fn sessions_with_something_to_clean_come_first() {
    let keep = |pid, o| finding(pid, o, Verdict::Keep, Rule::SessionRecent);
    let g = groups(&assessment(
        &[],
        vec![
            keep(1, "many"),
            keep(2, "many"),
            keep(3, "many"),
            finding(4, "reported", Verdict::Report, Rule::HungInLiveSession),
            keep(5, "due"),
            finding(6, "due", Verdict::Reap, Rule::SessionArchived),
        ],
    ));

    let owners: Vec<&str> = g.iter().map(|g| g.owner.as_str()).collect();
    assert_eq!(owners, ["due", "reported", "many"]);
    assert_eq!(g[0].items[0].verdict(), Verdict::Reap);
}

#[test]
fn a_working_session_cannot_be_stopped_as_a_whole() {
    // Its processes include the agent's own MCP servers (SPEC §10, the 2026-12-19 incident).
    for state in [
        SessionState::Running,
        SessionState::NeedsInput,
        SessionState::Unknown("records disagree".into()),
    ] {
        let g = group_of(
            state.clone(),
            vec![finding(1, "local_a", Verdict::Keep, Rule::SessionRunning)],
        );
        assert!(g.stoppable().is_err(), "{state:?}");
    }
}

#[test]
fn stopping_an_idle_session_leaves_what_is_protected_or_held_by_its_agent() {
    let k = |pid, rule| finding(pid, "local_a", Verdict::Keep, rule);
    let g = group_of(
        SessionState::Idle,
        vec![
            k(1, Rule::SessionRecent),
            k(2, Rule::AttachedToLiveAgent),
            k(3, Rule::ProtectedApp),
            k(4, Rule::SharedDaemon),
            k(5, Rule::Allowlist),
        ],
    );

    let keys: Vec<String> = g.stoppable().unwrap().iter().map(|i| i.key()).collect();
    assert_eq!(keys, ["pid 1"]);
}

#[test]
fn stopping_an_idle_session_spares_the_children_of_its_live_agent() {
    // Recently active, so the rule says nothing about the agent.
    let mut mcp = finding(1, "local_a", Verdict::Keep, Rule::SessionRecent);
    mcp.live_agent = Some(10);
    let orphan = finding(2, "local_a", Verdict::Keep, Rule::SessionRecent);
    let g = group_of(SessionState::Idle, vec![mcp.clone(), orphan]);
    let keys: Vec<String> = g.stoppable().unwrap().iter().map(|i| i.key()).collect();
    assert_eq!(keys, ["pid 2"]);

    // In an archived session the policy has decided already.
    (mcp.judged.decision.verdict, mcp.judged.decision.rule) =
        (Verdict::Reap, Rule::SessionArchived);
    let g = group_of(SessionState::Archived, vec![mcp]);
    assert_eq!(g.stoppable().unwrap().len(), 1);
}

#[test]
fn stopping_one_process_warns_that_a_live_agent_holds_it() {
    for (live_agent, warned) in [(Some(10), true), (None, false)] {
        let mut f = finding(1, "local_a", Verdict::Keep, Rule::SessionRecent);
        f.live_agent = live_agent;
        let mut app = app_with(assessment(&[("local_a", SessionState::Idle)], vec![f]));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('x'));
        assert_eq!(screen(&app).contains("A live agent holds it"), warned);
    }
}

#[test]
fn stopping_a_session_leaves_what_another_session_keeps() {
    let kept = |rule| finding(1, "local_a", Verdict::Keep, rule);
    for (state, due) in [
        (SessionState::Archived, Rule::SessionArchived),
        (SessionState::Deleted, Rule::SessionDeleted),
        (SessionState::Idle, Rule::SessionIdle),
    ] {
        for rule in [
            Rule::SessionRunning,
            Rule::SessionWaiting,
            Rule::SessionUnknown,
        ] {
            let own = finding(2, "local_a", Verdict::Reap, due);
            let g = group_of(state.clone(), vec![kept(rule), own]);
            let keys: Vec<String> = g.stoppable().unwrap().iter().map(|i| i.key()).collect();
            assert_eq!(keys, ["pid 2"], "{state:?} {rule}");
        }
    }
    // Recent is another session's rule when this one is archived.
    let g = group_of(SessionState::Archived, vec![kept(Rule::SessionRecent)]);
    assert!(g.stoppable().is_err());
}

#[test]
fn an_owner_no_source_knows_gives_up_only_what_ghostsweep_would_clean() {
    let g = groups(&assessment(
        &[],
        vec![
            finding(1, "ghost", Verdict::Keep, Rule::SourcesIncomplete),
            finding(2, "ghost", Verdict::Reap, Rule::SessionGone),
        ],
    ))
    .remove(0);

    let keys: Vec<String> = g.stoppable().unwrap().iter().map(|i| i.key()).collect();
    assert_eq!(keys, ["pid 2"]);
}

#[test]
fn a_session_that_came_back_while_the_question_was_open_is_left_alone() {
    let policy = Policy::default();
    let due = |rule| vec![finding(1, "local_a", Verdict::Reap, rule)];
    let chosen = group_of(SessionState::Archived, due(Rule::SessionArchived))
        .stoppable()
        .unwrap();
    let look = |state, procs| assessment(&[("local_a", state)], procs);
    let check = |a: &Assessment| still_stoppable(chosen.clone(), Some("local_a"), a, &policy);

    let same = look(SessionState::Archived, due(Rule::SessionArchived));
    assert_eq!(check(&same).unwrap().len(), 1);

    let working = look(
        SessionState::Running,
        vec![finding(1, "local_a", Verdict::Keep, Rule::SessionRunning)],
    );
    assert!(check(&working).is_err());

    // Reopened and quiet: the process now belongs to a live agent.
    let reopened = look(
        SessionState::Idle,
        vec![finding(
            1,
            "local_a",
            Verdict::Keep,
            Rule::AttachedToLiveAgent,
        )],
    );
    assert!(check(&reopened).unwrap().is_empty());
}

#[test]
fn build_output_is_not_deleted_once_a_session_works_in_its_worktree_again() {
    let policy = Policy::default();
    let session = |state| {
        let mut s = Session::bare(Some("local_a".into()), vec![], state);
        s.cwd = Some(PathBuf::from("/repo/wt"));
        s.last_activity = Some(SystemTime::now());
        Sessions {
            sessions: vec![s],
            desktop_available: true,
            ..Default::default()
        }
    };
    let dir = Item::Dir(ArtifactFinding {
        checkout: "/repo/wt".into(),
        path: "/repo/wt/build".into(),
        bytes: 1,
        judged: worktree_is_dead(
            Path::new("/repo/wt"),
            &session(SessionState::Archived),
            &policy,
            SystemTime::now(),
        )
        .expect("archived is dead"),
    });
    let check = |state| {
        let look = Assessment {
            sessions: session(state),
            ..Default::default()
        };
        still_stoppable(vec![dir.clone()], None, &look, &policy)
    };

    assert_eq!(check(SessionState::Archived).unwrap().len(), 1);
    assert!(check(SessionState::Running).is_err());
    assert!(check(SessionState::Idle).is_err());
}

#[test]
fn one_resource_is_stopped_only_as_the_fresh_look_shows_it() {
    let look = |procs| assessment(&[("local_a", SessionState::Idle)], procs);
    let chosen = finding(1, "local_a", Verdict::Keep, Rule::SessionRecent);
    let check = |procs| {
        let items = vec![Item::Process(chosen.clone())];
        still_stoppable(items, None, &look(procs), &Policy::default())
    };

    let mut fresh = chosen.clone();
    fresh.judged.decision.reason = "seen just now".into();
    let kept = check(vec![fresh]).unwrap();
    assert_eq!(kept[0].reason(), "seen just now");

    for rule in [Rule::Allowlist, Rule::ProtectedApp, Rule::SharedDaemon] {
        let mut protected = chosen.clone();
        protected.judged.decision.rule = rule;
        let why = check(vec![protected]).unwrap_err();
        assert!(why.contains(rule.name()), "{why}");
    }

    assert!(check(vec![]).unwrap().is_empty(), "gone");
    let mut reused = chosen.clone();
    reused.started += Duration::from_secs(5);
    assert!(check(vec![reused]).unwrap().is_empty(), "pid reused");
}

#[test]
fn a_stack_or_simulator_is_checked_against_the_fresh_look_too() {
    let sim = |rule| SimulatorFinding {
        simulator: Simulator {
            udid: "U1".into(),
            name: "iPhone".into(),
            booted_at: None,
        },
        judged: Judged {
            ownership: Ownership::default(),
            decision: Decision::new(Verdict::Keep, rule, "because"),
            last_activity: None,
        },
    };
    let stack = |rule| ComposeFinding {
        project: ComposeProject {
            name: "app".into(),
            containers: vec!["app-db-1".into()],
            working_dir: None,
            sessions: vec![],
            ..Default::default()
        },
        judged: Judged {
            ownership: Ownership {
                owner: "local_a".into(),
                owner_title: None,
                owner_cwd: None,
                owner_state: "idle".into(),
                shared: false,
            },
            decision: Decision::new(Verdict::Keep, rule, "because"),
            last_activity: None,
        },
    };
    let look = |rule| Assessment {
        compose: vec![stack(rule)],
        simulators: vec![sim(rule)],
        ..Default::default()
    };
    for item in [
        Item::Simulator(sim(Rule::SimulatorRecent)),
        Item::Compose(stack(Rule::SessionRecent)),
    ] {
        let check =
            |a: &Assessment| still_stoppable(vec![item.clone()], None, a, &Policy::default());
        assert_eq!(check(&look(Rule::SessionRecent)).unwrap().len(), 1);
        assert!(
            check(&look(Rule::Allowlist))
                .unwrap_err()
                .contains("allowlist")
        );
        assert!(check(&Assessment::default()).unwrap().is_empty());
    }
}

#[test]
fn build_output_allowed_while_the_question_was_open_is_not_deleted() {
    let mut s = Session::bare(Some("local_a".into()), vec![], SessionState::Archived);
    s.cwd = Some(PathBuf::from("/repo/wt"));
    let look = Assessment {
        sessions: Sessions {
            sessions: vec![s],
            desktop_available: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let dir = |path: &str| {
        Item::Dir(ArtifactFinding {
            checkout: "/repo/wt".into(),
            path: path.into(),
            bytes: 1,
            judged: worktree_is_dead(
                Path::new("/repo/wt"),
                &look.sessions,
                &Policy::default(),
                SystemTime::now(),
            )
            .expect("archived is dead"),
        })
    };
    let policy = Policy {
        // Inside the directory: deleting it would delete the exception.
        allow_paths: vec!["/repo/wt/build/keep".into()],
        ..Default::default()
    };

    let why = still_stoppable(vec![dir("/repo/wt/build")], None, &look, &policy).unwrap_err();
    assert!(why.contains("/repo/wt/build/keep"), "{why}");

    // Of a whole session, only the allowed directory is left out.
    let both = vec![dir("/repo/wt/build"), dir("/repo/wt/dist")];
    let kept = still_stoppable(both, Some("local_a"), &look, &policy).unwrap();
    let keys: Vec<String> = kept.iter().map(|i| i.key()).collect();
    assert_eq!(keys, ["dir /repo/wt/dist"]);
}

#[test]
fn stopping_needs_a_yes_and_only_y_is_a_yes() {
    let a = || {
        assessment(
            &[("local_a", SessionState::Running)],
            vec![finding(1, "local_a", Verdict::Keep, Rule::SessionRunning)],
        )
    };
    let mut app = app_with(a());
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Down);
    assert_eq!(app.selected_row(), Some(Row::Item(0, 0)));

    assert!(press(&mut app, KeyCode::Char('x')).is_none());
    assert!(
        screen(&app).contains("using its resources right now"),
        "a live session is pointed out"
    );
    assert!(press(&mut app, KeyCode::Enter).is_none());
    assert!(app.modal.is_none(), "enter cancels");

    press(&mut app, KeyCode::Char('x'));
    let Some(Job::Stop { items, session }) = press(&mut app, KeyCode::Char('y')) else {
        panic!("y stops");
    };
    assert_eq!(items[0].key(), "pid 1");
    assert_eq!(session, None);
}

#[test]
fn protected_items_are_refused_without_a_question() {
    for rule in [Rule::ProtectedApp, Rule::SharedDaemon, Rule::Allowlist] {
        let mut app = app_with(assessment(
            &[("local_a", SessionState::Archived)],
            vec![finding(1, "local_a", Verdict::Keep, rule)],
        ));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('x'));
        assert!(app.modal.is_none(), "{rule}");
        assert!(app.message.contains(rule.name()), "{}", app.message);
    }
}

#[test]
fn the_cursor_stays_on_its_resource_when_the_list_changes() {
    let k = |pid| finding(pid, "local_a", Verdict::Keep, Rule::SessionRecent);
    let state = [("local_a", SessionState::Idle)];
    let mut app = app_with(assessment(&state, vec![k(1), k(2), k(3)]));
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::End);
    assert_eq!(app.selected_row(), Some(Row::Item(0, 2)));

    // Another session appears above, and pid 1 is gone.
    let due = finding(9, "local_b", Verdict::Reap, Rule::SessionArchived);
    app.show(assessment(&state, vec![k(2), k(3), due]), false);

    let Some(Row::Item(g, i)) = app.selected_row() else {
        panic!("{:?}", app.selected_row());
    };
    assert_eq!(app.groups[g].items[i].key(), "pid 3");
}

#[test]
fn an_exception_must_match_its_process_and_not_be_trivial() {
    let mut app = app_with(assessment(
        &[("local_a", SessionState::Idle)],
        vec![finding(1, "local_a", Verdict::Keep, Rule::SessionRecent)],
    ));
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Char('a'));
    let retype = |app: &mut App, text: &str| {
        app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
        press(app, KeyCode::Enter)
    };

    assert!(retype(&mut app, "js").is_none());
    assert!(retype(&mut app, "python").is_none());
    assert!(matches!(
        app.modal,
        Some(Modal::Input {
            problem: Some(_),
            ..
        })
    ));
    // Letters that are commands elsewhere (q, x, y) are only text here.
    let Some(Job::Allow(e)) = retype(&mut app, "server-1.js") else {
        panic!("a valid entry is saved");
    };
    assert_eq!((e.key, e.value.as_str()), ("process", "server-1.js"));
    assert!(!app.quit);
}

#[test]
fn cleaning_from_the_screen_respects_dry_run() {
    let mut app = app_with(assessment(
        &[],
        vec![finding(1, "a", Verdict::Reap, Rule::SessionGone)],
    ));

    assert!(press(&mut app, KeyCode::Char('c')).is_none());

    assert!(app.modal.is_none(), "dry-run is the default mode");
    assert!(app.message.contains("dry-run"), "{}", app.message);
}

#[test]
fn a_pass_from_the_screen_is_refused_in_dry_run() {
    // The mode can change after the question was asked, so the job checks it too.
    assert!(may_clean(Mode::DryRun).unwrap_err().contains("dry-run"));
    assert!(may_clean(Mode::Auto).is_ok());
}

#[test]
fn tab_goes_through_all_three_views_and_x_only_works_on_resources() {
    let mut app = app_with(assessment(
        &[("local_a", SessionState::Idle)],
        vec![finding(1, "local_a", Verdict::Reap, Rule::SessionIdle)],
    ));
    for tab in [Tab::Cleaned, Tab::Trash, Tab::Stats] {
        press(&mut app, KeyCode::Tab);
        assert!(app.tab == tab);
        press(&mut app, KeyCode::Char('x'));
        assert!(app.modal.is_none());
    }
    assert!(screen(&app).contains("Nothing was cleaned up yet."));
    press(&mut app, KeyCode::Tab);
    assert!(app.tab == Tab::Resources);
}

/// `n` sessions cleaned, two hours apart.
fn cleaned(n: u64) -> Facts {
    let start = 1_798_200_000;
    let history: Vec<Entry> = (0..n)
        .map(|i| {
            serde_json::from_value(serde_json::json!({
                "ts": start + i * 7200, "mode": "auto", "action": "delete",
                "resource": format!("dir /p/app/.claude/worktrees/w{i}/dist"),
                "owner": format!("local_{i}"), "title": format!("Session {i}"),
                "rule": "artifacts-stale", "result": "deleted", "bytes": 1000 + i,
                "reason": "in /p; session is archived; inactive 2h > 1h",
            }))
            .unwrap()
        })
        .collect();
    Facts {
        cleaned: ghostsweep::cleanups::sections(&history, &Sessions::default(), start + n * 7200),
        ..Facts::default()
    }
}

#[test]
fn cleaned_tab_opens_a_session_and_keeps_the_cursor_on_it() {
    let mut app = App::default();
    app.tab = Tab::Cleaned;
    app.show(Assessment::default(), false);
    app.show_facts(cleaned(1));
    // What the notification was about is open at once.
    let s = screen(&app);
    assert!(
        s.contains("Latest cleanup") && s.contains("Session 0"),
        "{s}"
    );
    assert!(s.contains("Session is archived, quiet for 2h"), "{s}");
    press(&mut app, KeyCode::Enter);
    assert!(!screen(&app).contains("quiet for"));

    let at = |app: &App| app.cleaned_rows()[app.cleaned_selected];
    let title = |app: &App| match at(app) {
        CleanedRow::Session(s, r) => app.facts.cleaned[s].rows[r].title.clone(),
        other => panic!("cursor on {other:?}"),
    };
    // Three more cleanups: the cursor stays on the session, wherever it is now.
    app.show_facts(cleaned(4));
    assert_eq!(title(&app), "Session 0");
    press(&mut app, KeyCode::Home);
    assert_eq!(title(&app), "Session 3");
    // Headings between sections are skipped, both ways and at the ends.
    let mut seen = vec![title(&app)];
    for _ in 0..5 {
        press(&mut app, KeyCode::Down);
        seen.push(title(&app));
    }
    assert_eq!(seen.last().unwrap(), seen.iter().rev().nth(1).unwrap());
    press(&mut app, KeyCode::Home);
    assert_eq!(title(&app), "Session 3");
    // Leaving a detail with ← closes the session and returns to its line.
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Down);
    assert!(matches!(at(&app), CleanedRow::Detail(..)));
    press(&mut app, KeyCode::Left);
    assert_eq!(title(&app), "Session 3");
}

#[test]
fn an_empty_machine_is_not_shown_as_still_loading() {
    let mut app = App::default();
    assert!(screen(&app).contains("looking at the machine"));
    app.show(Assessment::default(), true);
    assert!(screen(&app).contains("0 to clean"));
}

#[test]
fn every_tab_draws_in_any_window_size() {
    let mut app = app_with(assessment(
        &[("local_a", SessionState::Idle)],
        vec![finding(1, "local_a", Verdict::Reap, Rule::SessionIdle)],
    ));
    press(&mut app, KeyCode::Enter);
    let s = screen(&app);
    assert!(
        s.contains("Title of local_a") && s.contains("server-1.js"),
        "{s}"
    );
    assert!(s.contains("1 to clean"), "{s}");

    app.facts.stats = charted();
    press(&mut app, KeyCode::Char('x'));
    for tab in [Tab::Resources, Tab::Cleaned, Tab::Trash, Tab::Stats] {
        app.tab = tab;
        for (w, h) in [(1, 1), (10, 4), (40, 10), (70, 23), (80, 24), (300, 80)] {
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            t.draw(|f| view::draw(f, &app)).unwrap();
        }
    }
}

/// Two projects over nine days, the second one only today.
fn charted() -> Stats {
    let now = 1_798_200_000;
    let entry = |ago: u64, project: &str, bytes: u64| -> Entry {
        serde_json::from_value(serde_json::json!({
            "ts": now - ago * 86400, "mode": "auto", "action": "delete",
            "resource": format!("dir /p/{project}/.claude/worktrees/w/dist"),
            "owner": "local_a", "rule": "artifacts-stale", "result": "deleted",
            "bytes": bytes, "reason": "",
        }))
        .unwrap()
    };
    let gb = 1_000_000_000;
    let history = [
        entry(8, "app", 4 * gb),
        entry(3, "app", 1000),
        entry(0, "app", 6 * gb),
        entry(0, "site", 2 * gb),
    ];
    Stats::new(&history, now)
}

#[test]
fn day_chart_stacks_projects_and_names_amounts_and_dates() {
    let stats = charted();
    let lines = charts::days(&stats, 90, 10);
    assert_eq!(lines.len(), 10);
    let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    // The highest column reaches the top row but one; its amount stands above.
    assert!(text[0].contains("8.0G"), "{text:#?}");
    assert!(text.join("\n").contains("4.0G"));
    // A thousand bytes beside gigabytes is still a line, not nothing.
    assert!(
        text[7].contains("1.0K") && text[8].contains('▁'),
        "{text:#?}"
    );
    assert_eq!(text[9].split_whitespace().count(), 18, "{:?}", text[9]); // nine dates
    // Today: a quarter of the height is the second project.
    let of = |line: usize, color| {
        let spans = lines[line].spans.iter();
        spans
            .filter(|s| s.style.bg == Some(color) && s.content.trim().is_empty())
            .count()
    };
    assert_eq!((of(1, Color::Magenta), of(1, Color::Blue)), (1, 0));
    assert_eq!((of(2, Color::Magenta), of(3, Color::Blue)), (1, 1));

    // Too narrow for nine days: the latest ones are shown.
    let narrow = charts::days(&stats, 20, 6);
    assert!(narrow.iter().any(|l| l.to_string().contains("8.0G")));
    assert!(narrow.iter().all(|l| l.width() <= 20));
}

#[test]
fn project_bars_have_amounts_and_shares() {
    let lines = charts::projects(&charted(), 60, 5);
    let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    assert_eq!(text.len(), 2);
    assert!(
        text[0].starts_with("app ") && text[0].ends_with("10 GB  83%"),
        "{text:?}"
    );
    assert!(
        text[1].starts_with("site") && text[1].ends_with("2.0 GB  17%"),
        "{text:?}"
    );
    assert!(lines.iter().all(|l| l.width() <= 60));

    // Too narrow for a bar beside the text: the bar gets its own line.
    let lines = charts::projects(&charted(), 24, 5);
    let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    assert_eq!(text[0], "app   10 GB  83%");
    assert_eq!(text[1], "█".repeat(24));
    assert_eq!(text[3].trim_end_matches(|c| c != '█').chars().count(), 4);
}

#[test]
fn stopping_an_idle_session_leaves_what_another_open_session_shares() {
    let mut shared = finding(1, "local_a", Verdict::Keep, Rule::SessionRecent);
    shared.judged.ownership.shared = true;
    let own = finding(2, "local_a", Verdict::Keep, Rule::SessionRecent);

    let g = group_of(SessionState::Idle, vec![shared, own]);

    let keys: Vec<String> = g.stoppable().unwrap().iter().map(|i| i.key()).collect();
    assert_eq!(keys, ["pid 2"]);
}

/// One idle session with one process, opened, with the cursor on the process.
fn on_a_process(title: &str, command: &str) -> App {
    let mut f = finding(1, "local_a", Verdict::Keep, Rule::SessionRecent);
    f.judged.ownership.owner_title = Some(title.into());
    f.command = command.into();
    let mut app = app_with(assessment(&[("local_a", SessionState::Running)], vec![f]));
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Down);
    app
}

/// One deleted directory of `project`, by a session called `title`.
fn cleaned_one(title: &str, project: &str) -> Facts {
    let ts = 1_798_200_000;
    let history: Vec<Entry> = vec![
        serde_json::from_value(serde_json::json!({
            "ts": ts, "mode": "auto", "action": "delete",
            "resource": format!("dir /p/{project}/.claude/worktrees/w/dist"),
            "owner": "local_a", "title": title, "rule": "artifacts-stale",
            "result": "deleted", "bytes": 5_000_000, "reason": "session is archived",
        }))
        .unwrap(),
    ];
    Facts {
        cleaned: ghostsweep::cleanups::sections(&history, &Sessions::default(), ts),
        stats: Stats::new(&history, ts),
        ..Facts::default()
    }
}

#[test]
fn a_long_title_leaves_what_stands_beside_it_in_view() {
    for title in [
        "Виправити дуже довгу назву сесії ".repeat(9),
        "👨‍👩‍👧‍👦🚀".repeat(60),
        "漢".repeat(100_000),
    ] {
        let mut app = on_a_process(&title, "node server-1.js");
        app.show_facts(cleaned_one(&title, "app"));
        for (w, h) in [(60, 20), (80, 24), (200, 50)] {
            app.tab = Tab::Resources;
            let s = screen_at(&app, w, h);
            assert!(s.contains("…  state  1 process"), "{w}x{h}\n{s}");
            app.tab = Tab::Cleaned;
            let s = screen_at(&app, w, h);
            assert!(s.contains("…  app, 1 folder"), "{w}x{h}\n{s}");

            app.tab = Tab::Resources;
            for row in [KeyCode::Up, KeyCode::Down] {
                press(&mut app, row);
                press(&mut app, KeyCode::Char('x'));
                if app.modal.is_some() {
                    let s = screen_at(&app, w, h);
                    assert!(s.contains("any other key cancels"), "{w}x{h}\n{s}");
                    assert!(s.contains("right now"), "{w}x{h}\n{s}");
                    press(&mut app, KeyCode::Esc);
                }
            }
        }
    }
}

#[test]
fn a_question_about_many_long_commands_keeps_its_end_in_view() {
    let procs = (1..=12)
        .map(|pid| {
            let mut f = finding(pid, "local_a", Verdict::Reap, Rule::SessionArchived);
            f.command = format!("node {}", "--an-option=value ".repeat(20));
            f
        })
        .collect();
    let mut app = app_with(assessment(&[("local_a", SessionState::Archived)], procs));
    press(&mut app, KeyCode::Char('x'));
    let s = screen_at(&app, 60, 20);
    assert!(s.contains("Stop 12 resources"), "{s}");
    assert!(s.contains("and 4 more") && s.contains("y yes"), "{s}");
}

#[test]
fn long_input_shows_its_end_the_problem_and_the_keys() {
    for part in ["-cp /a/very/long/path.jar ", "шлях/до/漢字/", "x"] {
        let mut app = on_a_process("T", &format!("java {}", part.repeat(3000)));
        press(&mut app, KeyCode::Char('a'));
        for c in "THE-END".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        for (w, h) in [(60, 20), (80, 24), (200, 50)] {
            let s = screen_at(&app, w, h);
            for shown in ["END▏", "must be a part", "esc cancel", "Never touch", "…"] {
                assert!(s.contains(shown), "{shown} at {w}x{h}\n{s}");
            }
        }
    }
}

#[test]
fn scrolling_up_from_the_end_moves_at_once() {
    let mut app = App::default();
    app.tab = Tab::Stats;
    app.facts.stats = charted();
    for end in [KeyCode::End, KeyCode::PageDown] {
        for _ in 0..5 {
            press(&mut app, end);
        }
        let bottom = screen_at(&app, 60, 12);
        press(&mut app, KeyCode::Up);
        assert_ne!(screen_at(&app, 60, 12), bottom, "{end:?}");
    }
    // Charts do not scroll, and pressing there is not saved up for later.
    press(&mut app, KeyCode::End);
    screen_at(&app, 120, 30);
    assert!(screen_at(&app, 60, 12).contains("Since"));
}

#[test]
fn an_exact_name_may_be_short_and_a_pattern_may_not() {
    let judged = || Judged {
        ownership: Ownership {
            owner: "local_a".into(),
            owner_title: None,
            owner_cwd: None,
            owner_state: "idle".into(),
            shared: false,
        },
        decision: Decision::new(Verdict::Keep, Rule::SessionRecent, "because"),
        last_activity: None,
    };
    let stack = Item::Compose(ComposeFinding {
        project: ComposeProject {
            name: "src".into(),
            ..Default::default()
        },
        judged: judged(),
    });
    let dir = Item::Dir(ArtifactFinding {
        checkout: "/repo/wt".into(),
        path: "/repo/wt/build".into(),
        bytes: 1,
        judged: judged(),
    });
    let sim = Item::Simulator(SimulatorFinding {
        simulator: Simulator {
            udid: "U1".into(),
            name: "SE".into(),
            booted_at: None,
        },
        judged: Judged {
            ownership: Ownership::default(),
            decision: Decision::new(Verdict::Keep, Rule::SimulatorRecent, "because"),
            last_activity: None,
        },
    });
    let mut f = finding(1, "local_a", Verdict::Keep, Rule::SessionRecent);
    let process = Item::Process(f.clone());
    f.kind = Kind::AndroidEmulator {
        avd: Some("api".into()),
        port: None,
    };
    let avd = Item::Process(f);

    for (item, good, bad) in [
        (&stack, vec!["src"], vec!["", "sr", "*", "sr*", "other"]),
        (&sim, vec!["SE", "U1"], vec!["", "S"]),
        (&avd, vec!["api"], vec!["", "ap", "server-1.js"]),
        (&dir, vec!["/repo"], vec!["", "/", "/r"]),
        (&process, vec!["server-1.js"], vec!["", "js", "    ", "їж"]),
    ] {
        // What the dialog offers can be saved as it is.
        assert_eq!(item.exception_problem(&item.exception().value), None);
        for value in good {
            assert_eq!(item.exception_problem(value), None, "{value:?}");
        }
        for value in bad {
            assert!(item.exception_problem(value).is_some(), "{value:?}");
        }
    }
    // A prefix is a pattern too, and long enough it is fine.
    let Item::Compose(mut long) = stack else {
        unreachable!()
    };
    long.project.name = "myapp-7".into();
    assert_eq!(Item::Compose(long).exception_problem("myapp-*"), None);
}

#[test]
fn wide_and_long_project_names_keep_the_charts_in_line() {
    let long = "日本語プロジェクト".repeat(4);
    let now = 1_798_200_000;
    let history: Vec<Entry> = [long.as_str(), "日本", "app", "проєкт", "five"]
        .iter()
        .enumerate()
        .map(|(i, project)| {
            serde_json::from_value(serde_json::json!({
                "ts": now, "mode": "auto", "action": "delete",
                "resource": format!("dir /p/{project}/.claude/worktrees/w/dist"),
                "owner": "local_a", "rule": "artifacts-stale", "result": "deleted",
                "bytes": 9_000_000 - i * 1000, "reason": "",
            }))
            .unwrap()
        })
        .collect();
    let stats = Stats::new(&history, now);

    for width in [24, 40, 60, 120] {
        let lines = charts::projects(&stats, width, 10);
        assert!(lines.iter().all(|l| l.width() <= width as usize), "{width}");
        // The bars start in one column.
        let starts: Vec<usize> = lines
            .iter()
            .filter(|l| l.spans.len() == 5)
            .map(|l| l.spans[0].width())
            .collect();
        assert!(starts.windows(2).all(|w| w[0] == w[1]), "{starts:?}");
    }
    let mut app = App::default();
    app.tab = Tab::Stats;
    app.facts.stats = stats;
    for width in [70, 90, 120] {
        let s = screen_at(&app, width, 30);
        assert!(
            s.contains("Disk freed per day") && s.matches("■ ").count() == 5,
            "{s}"
        );
    }
}

#[test]
fn control_and_direction_characters_never_reach_the_terminal() {
    let bad = |c: char| {
        c.is_control()
            || matches!(c, '\u{61c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    let evil = "a\x1b[2J\x07\u{9b}31m\n\tb\u{202e}c\u{2067}d\u{200f}";
    let mut f = finding(1, "local_a", Verdict::Reap, Rule::SessionArchived);
    f.judged.ownership.owner = format!("local_{evil}");
    f.judged.ownership.owner_title = Some(evil.into());
    f.judged.ownership.owner_state = evil.into();
    f.judged.ownership.owner_cwd = Some(evil.into());
    f.command = format!("node {evil}");
    f.judged.decision.reason = evil.into();
    let mut a = assessment(&[], vec![f]);
    a.sessions.problems = vec![evil.into()];
    let mut app = app_with(a);
    app.show_facts(cleaned_one(evil, &evil.replace('/', "")));
    app.message = evil.into();
    let check = |app: &App, what: &str| {
        for (w, h) in [(120, 40), (60, 20)] {
            let s = screen_at(app, w, h).replace('\n', "");
            assert!(!s.contains(bad), "{what} {w}x{h}: {s:?}");
        }
    };

    check(&app, "group");
    press(&mut app, KeyCode::Char('x'));
    assert!(app.modal.is_some());
    check(&app, "question about a session");
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Down);
    check(&app, "item");
    press(&mut app, KeyCode::Char('x'));
    check(&app, "question about an item");
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('a'));
    assert!(matches!(app.modal, Some(Modal::Input { .. })));
    check(&app, "input");
    press(&mut app, KeyCode::Esc);
    for tab in [Tab::Cleaned, Tab::Trash, Tab::Stats] {
        app.tab = tab;
        app.message = evil.into();
        check(&app, "tab");
    }
}

#[test]
fn a_session_whose_state_is_unknown_is_not_stopped_as_a_whole() {
    let unknown = || SessionState::Unknown("records disagree".into());
    let due = || vec![finding(1, "local_a", Verdict::Reap, Rule::SessionArchived)];

    let why = group_of(unknown(), due()).stoppable().unwrap_err();
    assert!(why.contains("could not be read"), "{why}");

    // It became unknown while the question was open.
    let chosen = group_of(SessionState::Archived, due()).stoppable().unwrap();
    let look = assessment(&[("local_a", unknown())], due());
    let why = still_stoppable(chosen, Some("local_a"), &look, &Policy::default()).unwrap_err();
    assert!(why.contains("could not be read"), "{why}");
}

#[test]
fn a_narrow_window_still_says_how_to_leave() {
    let app = app_with(Assessment::default());
    for width in [40, 60, 120] {
        let s = screen_at(&app, width, 20);
        assert!(
            s.contains("↑↓ move") && s.contains("q quit"),
            "{width}\n{s}"
        );
    }
}

#[test]
fn build_output_that_could_not_be_measured_is_not_still_being_measured() {
    let mut app = App::default();
    app.show(Assessment::default(), false);
    assert!(screen(&app).contains("measuring build output"));
    app.look_failed("cannot look: broken".into(), true);
    let s = screen(&app);
    assert!(
        !s.contains("measuring") && s.contains("not measured"),
        "{s}"
    );
    app.show(Assessment::default(), true);
    assert!(!screen(&app).contains("not measured"));
}

#[test]
fn a_secret_in_a_command_is_neither_shown_nor_proposed_as_an_exception() {
    let mut f = finding(1, "local_a", Verdict::Keep, Rule::SessionRecent);
    f.command = "node server.js --token hunter2 --port 1".into();
    let mut app = app_with(assessment(&[("local_a", SessionState::Idle)], vec![f]));
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Down);
    assert!(screen(&app).contains("--token ***"), "{}", screen(&app));
    press(&mut app, KeyCode::Char('a'));
    let s = screen(&app);
    assert!(
        !s.contains("hunter2") && s.contains("node server.js --token"),
        "{s}"
    );
}

#[test]
fn no_size_of_the_window_breaks_an_empty_screen() {
    for tab in 0..4 {
        let mut app = App::default();
        app.show(Assessment::default(), true);
        (0..tab).for_each(|_| drop(press(&mut app, KeyCode::Tab)));
        for (width, height) in (0..12).flat_map(|w| (0..8).map(move |h| (w, h))) {
            screen_at(&app, width, height);
        }
    }
}

#[test]
fn deleted_build_output_is_brought_back_from_the_trash_tab() {
    let item = |id: u64, name: &str| ghostsweep::trash::Item {
        id,
        path: format!("/u/wt/{name}").into(),
        worktree: "/u/wt".into(),
        stored: format!("/trash/{id}").into(),
        bytes: 2_000_000,
        moved: u64::MAX,
        owner: String::new(),
        git_dir: None,
        branch: None,
        deleting: false,
        restored: None,
    };
    let facts = |trash| Facts {
        trash,
        trash_for: Duration::from_secs(12 * 3600),
        ..Default::default()
    };
    let mut app = app_with(Assessment::default());
    app.tab = Tab::Trash;
    assert!(screen(&app).contains("No deleted build output"));
    assert!(press(&mut app, KeyCode::Enter).is_none() && app.modal.is_none());

    app.show_facts(facts(vec![item(2, "dist"), item(1, "target")]));
    press(&mut app, KeyCode::Down);
    // One more came: the cursor stays on the same directory.
    app.show_facts(facts(vec![
        item(3, "new"),
        item(2, "dist"),
        item(1, "target"),
    ]));
    let text = screen(&app);
    assert!(
        text.contains("2.0 MB       12h left  wt/target  in /u"),
        "{text}"
    );

    press(&mut app, KeyCode::Enter);
    assert!(screen(&app).contains("Bring this back"));
    let job = press(&mut app, KeyCode::Char('y'));
    assert!(matches!(job, Some(Job::Restore(i)) if i.id == 1));
}
