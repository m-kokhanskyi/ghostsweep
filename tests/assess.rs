use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ghostsweep::assess::{Finding, Marker, Policy, Proc, Verdict, assess};
use ghostsweep::session::{Session, SessionState, Sessions};

const H: u64 = 3600;

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_797_700_000)
}

fn ago(secs: u64) -> SystemTime {
    now() - Duration::from_secs(secs)
}

fn session(
    host: &str,
    cli: &str,
    cwd: &str,
    state: SessionState,
    last_activity: SystemTime,
) -> Session {
    Session {
        host_id: Some(host.into()),
        cli_ids: vec![cli.into()],
        cwd: Some(PathBuf::from(cwd)),
        also_in: vec![],
        title: None,
        state,
        created_at: Some(last_activity - Duration::from_secs(48 * H)),
        last_activity: Some(last_activity),
    }
}

fn sessions(list: Vec<Session>) -> Sessions {
    Sessions {
        sessions: list,
        desktop_available: true,
        ..Default::default()
    }
}

fn proc(pid: u32, cmd: &str) -> Proc {
    Proc {
        pid,
        ppid: Some(1),
        started: ago(30 * H),
        name: cmd
            .split_whitespace()
            .next()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .into(),
        cmd: cmd.split_whitespace().map(String::from).collect(),
        cwd: Some(PathBuf::from(WT)),
        exe: None,
        marker: Marker::default(),
        memory: 0,
        service: false,
    }
}

fn marked(mut p: Proc, host: &str, cli: &str) -> Proc {
    p.marker = Marker {
        host_id: Some(host.into()),
        cli_id: Some(cli.into()),
        ..Default::default()
    };
    p
}

fn verdict_of(findings: &[Finding], pid: u32) -> Option<&Finding> {
    findings.iter().find(|f| f.pid == pid)
}

#[cfg(not(windows))]
const WT: &str = "/repo/.claude/worktrees/feat-a";
#[cfg(windows)]
const WT: &str = "C:/repo/.claude/worktrees/feat-a";

#[test]
fn marked_process_of_archived_session_is_reaped() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(H),
    )]);
    let p = marked(proc(10, "node verify/bin/google.mts"), "local_a", "cli-a");

    let f = assess(&[p], &s, &Policy::default(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.verdict,
        Verdict::Reap
    );
}

#[test]
fn marked_process_of_running_session_is_kept() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Running,
        ago(72 * H),
    )]);
    let p = marked(proc(10, "node server.js"), "local_a", "cli-a");

    let f = assess(&[p], &s, &Policy::default(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
}

#[test]
fn marked_process_of_vanished_session_is_reaped() {
    let s = sessions(vec![session(
        "local_other",
        "cli-o",
        WT,
        SessionState::Idle,
        ago(H),
    )]);
    let p = marked(proc(10, "node server.js"), "local_gone", "cli-gone");

    let f = assess(&[p], &s, &Policy::default(), now());

    let v = verdict_of(&f, 10).unwrap();
    assert_eq!(v.judged.decision.verdict, Verdict::Reap);
    assert_eq!(v.judged.decision.rule.name(), "session-gone");
}

#[test]
fn vanished_session_is_unknown_when_sources_had_problems() {
    let mut s = sessions(vec![session(
        "local_other",
        "cli-o",
        WT,
        SessionState::Idle,
        ago(H),
    )]);
    s.problems.push("local_x.json: bad json".into());
    let p = marked(proc(10, "node server.js"), "local_gone", "cli-gone");

    let f = assess(&[p], &s, &Policy::default(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
}

#[test]
fn idle_session_past_threshold_is_reaped_before_it_is_kept() {
    let s = sessions(vec![
        session("local_old", "cli-old", WT, SessionState::Idle, ago(30 * H)),
        session("local_new", "cli-new", WT, SessionState::Idle, ago(2 * H)),
    ]);
    let old = marked(proc(10, "node a.js"), "local_old", "cli-old");
    let new = marked(proc(11, "node b.js"), "local_new", "cli-new");

    let f = assess(&[old, new], &s, &Policy::default(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.verdict,
        Verdict::Reap
    );
    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.reason,
        "idle 1d6h > 1d"
    );
    assert_eq!(
        verdict_of(&f, 11).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
}

#[test]
fn live_agent_process_itself_is_never_a_finding() {
    let mut s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(H),
    )]);
    s.agent_pids.push(10);
    let claude = marked(proc(10, "claude --resume"), "local_a", "cli-a");

    let f = assess(&[claude], &s, &Policy::default(), now());

    assert!(verdict_of(&f, 10).is_none());
}

fn child_of(mut p: Proc, ppid: u32) -> Proc {
    p.ppid = Some(ppid);
    p
}

#[test]
fn child_of_live_agent_in_idle_session_is_kept_but_emulator_is_reaped() {
    let mut s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Idle,
        ago(30 * H),
    )]);
    s.agent_pids.push(10);
    let claude = marked(proc(10, "claude"), "local_a", "cli-a");
    let shell = child_of(
        marked(proc(11, "zsh -c npm run dev"), "local_a", "cli-a"),
        10,
    );
    let mcp = child_of(
        marked(proc(12, "node mcp-server.js"), "local_a", "cli-a"),
        11,
    );
    let emu = child_of(
        marked(
            proc(
                13,
                "/sdk/emulator/qemu/darwin-aarch64/qemu-system-aarch64-headless -avd wt_a -port 5580",
            ),
            "local_a",
            "cli-a",
        ),
        11,
    );

    let f = assess(&[claude, shell, mcp, emu], &s, &Policy::default(), now());

    assert_eq!(
        verdict_of(&f, 11).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
    assert_eq!(
        verdict_of(&f, 12).unwrap().judged.decision.rule.name(),
        "attached-to-live-agent"
    );
    assert_eq!(
        verdict_of(&f, 13).unwrap().judged.decision.verdict,
        Verdict::Reap
    );
}

#[test]
fn child_of_live_agent_in_archived_session_is_reaped() {
    let mut s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(H),
    )]);
    s.agent_pids.push(10);
    let claude = marked(proc(10, "claude"), "local_a", "cli-a");
    let mcp = child_of(
        marked(proc(12, "node mcp-server.js"), "local_a", "cli-a"),
        10,
    );

    let f = assess(&[claude, mcp], &s, &Policy::default(), now());

    assert_eq!(
        verdict_of(&f, 12).unwrap().judged.decision.verdict,
        Verdict::Reap
    );
}

#[test]
fn process_of_session_missing_from_sources_is_kept_while_its_agent_lives() {
    // Sources say nothing about local_x, yet its agent is running: not "gone".
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Idle,
        ago(H),
    )]);
    let claude = marked(proc(10, "claude"), "local_x", "cli-x");
    let mcp = child_of(marked(proc(12, "uv run main.py"), "local_x", "cli-x"), 10);
    let emu = child_of(
        marked(
            proc(13, "qemu-system-aarch64-headless -avd wt_x -port 5582"),
            "local_x",
            "cli-x",
        ),
        10,
    );

    let f = assess(&[claude, mcp, emu], &s, &Policy::default(), now());

    assert_eq!(
        verdict_of(&f, 12).unwrap().judged.decision.rule.name(),
        "attached-to-live-agent"
    );
    assert_eq!(
        verdict_of(&f, 13).unwrap().judged.decision.rule.name(),
        "attached-to-live-agent"
    );
}

#[test]
fn process_working_in_an_allowlisted_path_is_kept() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(H),
    )]);
    let p = marked(proc(10, "node server.js"), "local_a", "cli-a");
    let policy = Policy {
        allow_paths: vec![Path::new(WT).ancestors().nth(2).unwrap().into()],
        ..Policy::default()
    };

    let f = assess(&[p], &s, &policy, now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.rule.name(),
        "allowlist"
    );
}

#[test]
fn emulator_of_live_session_that_does_not_answer_is_reported_not_stopped() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Running,
        ago(60),
    )]);
    let emu = |pid, age| {
        let mut p = marked(
            proc(
                pid,
                &format!("qemu-system-aarch64-headless -avd wt_{pid} -port {pid}"),
            ),
            "local_a",
            "cli-a",
        );
        p.started = ago(age);
        p
    };
    let mut f = assess(
        &[emu(5580, H), emu(5582, H), emu(5584, 60)],
        &s,
        &Policy::default(),
        now(),
    );
    let mut probed = Vec::new();

    ghostsweep::assess::flag_unresponsive_emulators(
        &mut f,
        Duration::from_secs(600),
        &mut |port| {
            probed.push(port);
            port != 5580
        },
    );

    assert_eq!(
        verdict_of(&f, 5580).unwrap().judged.decision.verdict,
        Verdict::Report
    );
    assert_eq!(
        verdict_of(&f, 5580).unwrap().judged.decision.rule.name(),
        "emulator-unresponsive"
    );
    assert_eq!(
        verdict_of(&f, 5582).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
    assert_eq!(probed, [5580, 5582], "a booting emulator is not probed");
}

fn heuristic_policy() -> Policy {
    Policy {
        broad_dirs: vec![PathBuf::from("/home/me"), PathBuf::from("/")],
        ..Policy::default()
    }
}

#[test]
fn unmarked_orphan_in_dead_session_dir_is_reaped_by_heuristic() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(20 * H),
    )]);
    let mut p = proc(10, "node dev-server.js");
    p.cwd = Some(PathBuf::from(format!("{WT}/apps/web")));
    p.started = ago(25 * H);
    // The same, but launchd or systemd started it.
    let mut service = p.clone();
    service.pid = 11;
    service.service = true;

    let f = assess(&[p, service], &s, &heuristic_policy(), now());

    assert!(verdict_of(&f, 11).is_none());
    let v = verdict_of(&f, 10).expect("heuristic owner");
    assert_eq!(v.judged.decision.verdict, Verdict::Reap);
    assert_eq!(v.judged.decision.rule.name(), "session-archived");
    assert!(
        v.judged.decision.reason.contains("heuristic"),
        "{}",
        v.judged.decision.reason
    );
}

#[test]
fn unmarked_orphan_is_claimed_by_a_path_in_its_argv() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(20 * H),
    )]);
    let mut p = proc(
        10,
        &format!("/usr/local/bin/node {WT}/node_modules/.bin/vite --port 4200"),
    );
    p.cwd = Some(PathBuf::from("/"));
    p.started = ago(25 * H);
    // A path that merely shares a prefix string is not inside the dir.
    let mut q = proc(11, &format!("node {WT}-other/server.js"));
    q.cwd = Some(PathBuf::from("/"));
    q.started = ago(25 * H);

    let f = assess(&[p, q], &s, &heuristic_policy(), now());

    assert_eq!(
        verdict_of(&f, 10)
            .expect("argv owner")
            .judged
            .decision
            .verdict,
        Verdict::Reap
    );
    assert!(verdict_of(&f, 11).is_none());
}

#[test]
fn unmarked_process_not_matching_heuristic_has_no_finding() {
    let s = sessions(vec![
        session("local_a", "cli-a", WT, SessionState::Archived, ago(20 * H)),
        session(
            "local_home",
            "cli-h",
            "/home/me",
            SessionState::Archived,
            ago(20 * H),
        ),
    ]);
    let mut started_after_session = proc(10, "node a.js");
    started_after_session.started = ago(10 * H);
    let mut has_parent = proc(11, "node b.js");
    has_parent.ppid = Some(500);
    let mut too_young = proc(12, "node c.js");
    too_young.started = ago(60);
    let mut in_home = proc(13, "node d.js");
    in_home.cwd = Some(PathBuf::from("/home/me/scratch"));
    let mut elsewhere = proc(14, "node e.js");
    elsewhere.cwd = Some(PathBuf::from("/other/repo"));

    let f = assess(
        &[
            started_after_session,
            has_parent,
            too_young,
            in_home,
            elsewhere,
        ],
        &s,
        &heuristic_policy(),
        now(),
    );

    assert!(f.is_empty(), "{f:#?}");
}

#[test]
fn heuristic_keeps_process_when_any_session_sharing_the_dir_is_alive() {
    let s = sessions(vec![
        session("local_a", "cli-a", WT, SessionState::Archived, ago(20 * H)),
        session("local_b", "cli-b", WT, SessionState::Running, ago(20 * H)),
    ]);
    let p = proc(10, "node dev-server.js");

    let f = assess(&[p], &s, &heuristic_policy(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
}

#[test]
fn heuristic_prefers_the_most_specific_session_dir() {
    let s = sessions(vec![
        session(
            "local_repo",
            "cli-r",
            "/repo",
            SessionState::Running,
            ago(20 * H),
        ),
        session("local_a", "cli-a", WT, SessionState::Deleted, ago(20 * H)),
    ]);
    let p = proc(10, "node dev-server.js");

    let f = assess(&[p], &s, &heuristic_policy(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.verdict,
        Verdict::Reap
    );
}

#[test]
fn long_running_hang_pattern_in_live_session_is_reported_not_killed() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Running,
        ago(H),
    )]);
    let mut hung = marked(
        proc(10, "adb -s emulator-5580 shell am instrument -w x/y"),
        "local_a",
        "cli-a",
    );
    hung.started = ago(20 * 60);
    let mut fresh = marked(
        proc(11, "adb -s emulator-5580 shell am instrument -w x/y"),
        "local_a",
        "cli-a",
    );
    fresh.started = ago(60);

    let f = assess(&[hung, fresh], &s, &Policy::default(), now());

    let v = verdict_of(&f, 10).unwrap();
    assert_eq!(v.judged.decision.verdict, Verdict::Report);
    assert_eq!(v.judged.decision.rule.name(), "hung-in-live-session");
    assert_eq!(
        verdict_of(&f, 11).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
}

#[test]
fn allowlisted_process_and_avd_are_kept() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(H),
    )]);
    let tunnel = marked(
        proc(10, "bash infra/scripts/grafana.sh prod"),
        "local_a",
        "cli-a",
    );
    let emu = marked(
        proc(
            11,
            "qemu-system-aarch64-headless -avd shared_api34 -port 5554",
        ),
        "local_a",
        "cli-a",
    );
    let other = marked(proc(12, "node a.js"), "local_a", "cli-a");
    let policy = Policy {
        allow_process: vec!["grafana.sh".into()],
        allow_avd: vec!["shared_api34".into()],
        ..Policy::default()
    };

    let f = assess(&[tunnel, emu, other], &s, &policy, now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.rule.name(),
        "allowlist"
    );
    assert_eq!(
        verdict_of(&f, 11).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
    assert_eq!(
        verdict_of(&f, 12).unwrap().judged.decision.verdict,
        Verdict::Reap
    );
}

#[test]
fn apps_from_applications_are_protected_but_headless_browsers_are_not() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(H),
    )]);
    let firewall = marked(
        proc(10, "/Applications/LuLu.app/Contents/MacOS/LuLu"),
        "local_a",
        "cli-a",
    );
    let user_app = marked(
        proc(11, "/Users/me/Applications/Tool.app/Contents/MacOS/Tool"),
        "local_a",
        "cli-a",
    );
    let headless = marked(
        proc(
            12,
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --headless=new --remote-debugging-port=9222",
        ),
        "local_a",
        "cli-a",
    );
    let brew_python = marked(
        proc(
            13,
            "/opt/homebrew/Cellar/python@3.15/3.15.1/Frameworks/Python.framework/Versions/3.15/Resources/Python.app/Contents/MacOS/Python server.py",
        ),
        "local_a",
        "cli-a",
    );

    let f = assess(
        &[firewall, user_app, headless, brew_python],
        &s,
        &Policy::default(),
        now(),
    );

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.rule.name(),
        "protected-app"
    );
    assert_eq!(
        verdict_of(&f, 11).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
    assert_eq!(
        verdict_of(&f, 12).unwrap().judged.decision.verdict,
        Verdict::Reap
    );
    assert_eq!(
        verdict_of(&f, 13).unwrap().judged.decision.verdict,
        Verdict::Reap
    );
}

#[test]
fn no_sessions_at_all_means_unknown_not_gone() {
    let s = sessions(vec![]); // e.g. wrong HOME under launchd: every source empty
    let p = marked(proc(10, "node server.js"), "local_x", "cli-x");

    let f = assess(&[p], &s, &Policy::default(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
}

#[test]
fn host_marker_is_unknown_when_desktop_records_are_unavailable() {
    let mut s = sessions(vec![session(
        "local_other",
        "cli-o",
        WT,
        SessionState::Idle,
        ago(H),
    )]);
    s.desktop_available = false;
    let p = marked(proc(10, "node server.js"), "local_x", "cli-x");

    let f = assess(&[p], &s, &Policy::default(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
}

#[test]
fn claude_processes_are_never_findings_even_without_registry() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(H),
    )]);
    let claude = marked(
        proc(
            10,
            "/Applications/Claude.app/Contents/Helpers/claude --resume",
        ),
        "local_a",
        "cli-a",
    );
    let mut claude = claude;
    claude.name = "claude".into();
    claude.cmd = vec!["/Users/me/.local/bin/claude".into()];

    let f = assess(&[claude], &s, &Policy::default(), now());

    assert!(verdict_of(&f, 10).is_none());
}

#[test]
fn heuristic_never_ignores_a_live_session_sharing_the_dir() {
    // The live session started after the orphan; its window must not exclude it.
    let mut live = session("local_b", "cli-b", WT, SessionState::Running, ago(H));
    live.created_at = Some(ago(2 * H));
    let s = sessions(vec![
        session("local_a", "cli-a", WT, SessionState::Archived, ago(20 * H)),
        live,
    ]);
    let p = proc(10, "node dev-server.js"); // started 30h ago

    let f = assess(&[p], &s, &heuristic_policy(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
}

#[test]
fn heuristic_treats_unknown_activity_as_a_possible_owner() {
    let mut unknown = session("local_b", "cli-b", WT, SessionState::Idle, ago(H));
    unknown.last_activity = None;
    unknown.created_at = None;
    let s = sessions(vec![
        session("local_a", "cli-a", WT, SessionState::Archived, ago(20 * H)),
        unknown,
    ]);
    let p = proc(10, "node dev-server.js");

    let f = assess(&[p], &s, &heuristic_policy(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
}

#[test]
fn allow_avd_matches_even_when_avd_flag_is_unparsed() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(H),
    )]);
    let emu = marked(
        proc(11, "qemu-system-aarch64-headless @shared_api34"),
        "local_a",
        "cli-a",
    );
    let policy = Policy {
        allow_avd: vec!["shared_api34".into()],
        ..Policy::default()
    };

    let f = assess(&[emu], &s, &policy, now());

    assert_eq!(
        verdict_of(&f, 11).unwrap().judged.decision.verdict,
        Verdict::Keep
    );
}

#[test]
fn installed_app_is_protected_by_exe_path_even_if_argv0_is_rewritten() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(H),
    )]);
    let mut app = marked(proc(10, "MyTool --flag"), "local_a", "cli-a");
    app.exe = Some(PathBuf::from(
        "/Applications/MyTool.app/Contents/MacOS/MyTool",
    ));

    let f = assess(&[app], &s, &Policy::default(), now());

    assert_eq!(
        verdict_of(&f, 10).unwrap().judged.decision.rule.name(),
        "protected-app"
    );
}

#[test]
fn what_all_emulators_share_is_never_reaped_even_when_a_dead_session_started_it() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(H),
    )]);
    for command in [
        "adb -L tcp:5037 fork-server server --reply-fd 4",
        "/sdk/emulator/netsimd --host-dns=1.1.1.1",
    ] {
        let p = marked(proc(10, command), "local_a", "cli-a");
        let f = assess(&[p], &s, &Policy::default(), now());
        let v = verdict_of(&f, 10).unwrap();
        assert_eq!(v.judged.decision.verdict, Verdict::Keep, "{command}");
        assert_eq!(v.judged.decision.rule.name(), "shared-daemon");
    }
}

#[test]
fn a_virtual_machine_goes_with_its_dead_session_but_not_the_one_that_runs_docker() {
    use ghostsweep::assess::Kind;
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(2 * H),
    )]);
    let judge = |command: &str| {
        let mut p = marked(proc(10, command), "local_a", "cli-a");
        // As the OS names it, also when the path has spaces.
        if command.contains("qemu-system") {
            p.name = "qemu-system-x86_64".into();
        }
        let f = assess(&[p], &s, &Policy::default(), now());
        let f = verdict_of(&f, 10).unwrap().clone();
        (f.kind, f.judged.decision.verdict, f.judged.decision.rule)
    };
    for (command, name) in [
        (
            "/opt/homebrew/bin/qemu-system-aarch64 -name win -M virt",
            "win",
        ),
        (
            "qemu-system-x86_64 -name guest=lin,debug-threads=on -m 4G",
            "lin",
        ),
        ("qemu-system-x86_64 -hda disk.img", "qemu-system-x86_64"),
        ("tart run macos-test --no-graphics", "macos-test"),
        ("firecracker --api-sock /tmp/x", "firecracker"),
    ] {
        let (kind, verdict, _) = judge(command);
        assert_eq!(
            kind,
            Kind::VirtualMachine { name: name.into() },
            "{command}"
        );
        assert_eq!(verdict, Verdict::Reap, "{command}");
    }
    for command in [
        "/opt/homebrew/bin/qemu-system-aarch64 -name colima -drive file=/u/.colima/_lima/colima/diffdisk",
        "/opt/homebrew/bin/limactl hostagent --pidfile /u/.lima/default/ha.pid default",
        "/opt/podman/bin/vfkit --bootloader efi,variable-store=/u/.local/share/containers/podman/machine/x",
        "/usr/lib/virtualbox/VBoxSVC --auto-shutdown",
        "/usr/lib/virtualbox/VBoxHeadless --startvm 1",
    ] {
        let (_, verdict, rule) = judge(command);
        assert_eq!(verdict, Verdict::Keep, "{command}");
        assert_eq!(rule.name(), "shared-daemon", "{command}");
    }
    for command in [
        "/sdk/emulator/qemu/darwin-aarch64/qemu-system-aarch64-headless -avd x",
        "qemu-system-aarch64-headless @x",
    ] {
        let kind = judge(command).0;
        assert!(matches!(kind, Kind::AndroidEmulator { .. }), "{command}");
    }
    // Windows keeps QEMU among the installed applications.
    let mut p = marked(proc(10, "x -name win"), "local_a", "cli-a");
    p.cmd[0] = r"C:\Program Files\qemu\qemu-system-x86_64.exe".into();
    p.name = "qemu-system-x86_64.exe".into();
    p.exe = Some(p.cmd[0].clone().into());
    let f = assess(&[p], &s, &Policy::default(), now());
    assert_eq!(f[0].judged.decision.verdict, Verdict::Reap);
}

#[test]
fn hang_probe_does_not_hide_an_undecided_emulator() {
    let s = sessions(vec![]);
    let mut p = marked(
        proc(5580, "qemu-system-aarch64-headless -avd wt -port 5580"),
        "local_x",
        "cli-x",
    );
    p.started = ago(H);
    let mut f = assess(&[p], &s, &Policy::default(), now());
    assert!(f[0].judged.is_uncertain());

    ghostsweep::assess::flag_unresponsive_emulators(&mut f, Duration::from_secs(600), &mut |_| {
        false
    });

    assert!(
        f[0].judged.is_uncertain(),
        "rule became {}",
        f[0].judged.decision.rule
    );
}

#[test]
fn argv_does_not_claim_an_orphan_for_a_session_of_unknown_lifetime() {
    let mut dead = session("local_a", "cli-a", WT, SessionState::Archived, ago(20 * H));
    dead.created_at = None;
    dead.last_activity = None;
    let s = sessions(vec![dead]);
    let mut p = proc(
        10,
        &format!("node {WT}/node_modules/typescript/lib/tsserver.js"),
    );
    p.cwd = Some(PathBuf::from("/"));

    let f = assess(&[p], &s, &heuristic_policy(), now());

    assert!(verdict_of(&f, 10).is_none());
}

#[test]
fn argv_accepts_platform_absolute_paths() {
    let s = sessions(vec![session(
        "local_a",
        "cli-a",
        WT,
        SessionState::Archived,
        ago(20 * H),
    )]);
    let mut p = proc(10, &format!("node --config={WT}/vite.config.ts"));
    p.cwd = Some(PathBuf::from("/"));
    p.started = ago(25 * H);

    let f = assess(&[p], &s, &heuristic_policy(), now());

    assert_eq!(
        verdict_of(&f, 10)
            .expect("argv owner")
            .judged
            .decision
            .verdict,
        Verdict::Reap
    );
}

fn dead_there() -> Session {
    session("local_a", "cli-a", WT, SessionState::Archived, ago(H))
}

fn worktree(s: &Sessions) -> ghostsweep::assess::Judged {
    let top = PathBuf::from(WT);
    ghostsweep::assess::judge_worktree(&top, s, &Policy::default(), now()).unwrap()
}

#[test]
fn worktree_is_kept_while_it_is_not_known_who_works_there() {
    assert_eq!(
        worktree(&sessions(vec![dead_there()])).decision.verdict,
        Verdict::Reap
    );

    let mut unread = sessions(vec![dead_there()]);
    unread.problems.push("local_b.json: EOF".into());
    assert_eq!(worktree(&unread).decision.rule.name(), "sources-incomplete");

    let mut lost = session("local_b", "cli-b", WT, SessionState::Idle, ago(60));
    lost.cwd = None;
    let s = sessions(vec![dead_there(), lost]);
    assert_eq!(worktree(&s).decision.rule.name(), "sources-incomplete");

    // The same for an unmarked orphan there.
    let mut p = proc(5, "node server.js");
    p.started = ago(2 * H);
    let f = assess(&[p.clone()], &unread, &Policy::default(), now());
    assert_eq!(
        verdict_of(&f, 5).unwrap().judged.decision.rule.name(),
        "sources-incomplete"
    );
}

#[test]
fn a_session_seen_in_a_worktree_protects_it_until_it_is_dead() {
    let visitor = |idle| {
        let mut s = session(
            "local_b",
            "cli-b",
            "/elsewhere",
            SessionState::Idle,
            ago(idle),
        );
        s.also_in = vec![PathBuf::from(WT)];
        sessions(vec![dead_there(), s])
    };
    let j = worktree(&visitor(60));
    assert_eq!(
        (j.decision.rule.name(), j.ownership.owner.as_str()),
        ("session-recent", "local_b")
    );
    assert_eq!(worktree(&visitor(30 * H)).decision.verdict, Verdict::Reap);

    // Alone it owns nothing there.
    let mut only = visitor(30 * H);
    only.sessions.remove(0);
    let top = PathBuf::from(WT);
    assert!(ghostsweep::assess::judge_worktree(&top, &only, &Policy::default(), now()).is_none());
}

#[test]
fn a_shared_orphan_is_listed_under_the_session_that_keeps_it() {
    let live = session("local_b", "cli-b", WT, SessionState::Running, ago(60));
    let s = sessions(vec![dead_there(), live]);
    let mut p = proc(5, "node server.js");
    p.started = ago(2 * H);

    let f = assess(&[p], &s, &Policy::default(), now());

    let f = verdict_of(&f, 5).unwrap();
    assert_eq!(
        (
            f.judged.ownership.owner.as_str(),
            f.judged.decision.rule.name()
        ),
        ("local_b", "session-running")
    );
}

#[test]
fn a_blank_marker_names_no_session() {
    let s = sessions(vec![session(
        "local_x",
        "x",
        "/x",
        SessionState::Running,
        ago(0),
    )]);
    let f = assess(
        &[marked(proc(5, "node a.js"), "", " ")],
        &s,
        &Policy::default(),
        now(),
    );
    assert!(f.is_empty(), "{f:?}");
}

#[test]
fn a_session_of_another_claude_directory_is_not_gone() {
    let mut s = sessions(vec![session(
        "local_x",
        "x",
        "/x",
        SessionState::Running,
        ago(0),
    )]);
    s.claude_dir = Some("/home/me/.claude".into());
    let from = |dir: &str| {
        let mut p = marked(proc(5, "node a.js"), "", "cli-other");
        p.marker.config_dir = Some(dir.into());
        assess(&[p], &s, &Policy::default(), now())[0]
            .judged
            .decision
            .rule
            .name()
    };
    assert_eq!(from("/home/me/.claude"), "session-gone");
    assert_eq!(from("/home/me/.claude-work"), "sources-incomplete");
}

#[test]
fn an_idle_session_is_kept_while_a_running_agent_cannot_be_named() {
    let mut s = sessions(vec![session(
        "local_a",
        "a",
        WT,
        SessionState::Idle,
        ago(30 * H),
    )]);
    let rule = |s: &Sessions| {
        assess(
            &[marked(proc(5, "node a.js"), "local_a", "a")],
            s,
            &Policy::default(),
            now(),
        )[0]
        .judged
        .decision
        .rule
        .name()
    };
    assert_eq!(rule(&s), "session-idle");
    s.unread_agent = true;
    assert_eq!(rule(&s), "sources-incomplete");
}

#[test]
fn another_run_of_ghostsweep_is_never_a_finding() {
    let s = sessions(vec![dead_there()]);
    let run = marked(proc(5, "/bin/ghostsweep run"), "local_a", "cli-a");
    // Started under another name, for example through a symlink.
    let mut renamed = marked(proc(6, "cj run"), "local_a", "cli-a");
    renamed.exe = Some("/opt/bin/ghostsweep".into());
    assert!(assess(&[run, renamed], &s, &Policy::default(), now()).is_empty());
}

#[test]
fn every_finding_names_the_live_agent_above_it() {
    let mut s = sessions(vec![session(
        "local_a",
        "a",
        WT,
        SessionState::Idle,
        ago(60),
    )]);
    s.agent_pids.push(10);
    let mut p = marked(proc(11, "node mcp.js"), "local_a", "a");
    p.ppid = Some(10);
    let f = assess(&[p], &s, &Policy::default(), now());
    assert_eq!(
        (f[0].judged.decision.rule.name(), f[0].live_agent),
        ("session-recent", Some(10))
    );
}

#[test]
fn an_open_session_vetoes_an_orphan_whatever_its_lifetime() {
    // Named by a path in its arguments, which counts only for known lifetimes.
    let mut p = proc(5, &format!("node {WT}/server.js"));
    p.cwd = Some("/".into());
    p.started = ago(2 * H);
    let mut cli = session("x", "cli-b", WT, SessionState::Idle, ago(60));
    (cli.host_id, cli.created_at) = (None, None);
    let rule = |list| {
        assess(&[p.clone()], &sessions(list), &Policy::default(), now())[0]
            .judged
            .decision
            .rule
            .name()
    };

    assert_eq!(rule(vec![dead_there()]), "session-archived");
    assert_eq!(rule(vec![dead_there(), cli]), "session-recent");
}

#[test]
fn a_finding_says_when_several_open_sessions_share_it() {
    let mut p = proc(5, "node server.js");
    p.started = ago(2 * H);
    let open = |id: &str| session(id, id, WT, SessionState::Idle, ago(60));
    let shared = |list| {
        assess(&[p.clone()], &sessions(list), &Policy::default(), now())[0]
            .judged
            .ownership
            .shared
    };

    assert!(!shared(vec![dead_there(), open("a")]));
    assert!(shared(vec![open("a"), open("b")]));
}

#[test]
fn a_label_is_not_gone_while_sessions_of_another_directory_run() {
    let mut s = sessions(vec![dead_there()]);
    let rule = |s: &Sessions| {
        ghostsweep::assess::judge_ids(&["cli-other"], s, &Policy::default(), now())
            .unwrap()
            .decision
            .rule
            .name()
    };
    assert_eq!(rule(&s), "session-gone");
    s.others_run = true;
    assert_eq!(rule(&s), "sources-incomplete");
}

/// Runs itself again with another HOME, which only a new process can have.
#[test]
#[cfg(unix)]
fn a_home_reached_through_a_symlink_is_still_too_broad_to_own_anything() {
    const NAME: &str = "a_home_reached_through_a_symlink_is_still_too_broad_to_own_anything";
    const REAL: &str = "GHOSTSWEEP_TEST_REAL_HOME";
    if let Some(home) = std::env::var_os(REAL).map(PathBuf::from) {
        let policy = ghostsweep::config::Config::default().policy().unwrap();
        let mut orphan = proc(10, "node server.js");
        orphan.cwd = Some(home.join("project/src"));
        let found = |cwd: PathBuf| {
            let mut s = dead_there();
            s.cwd = Some(cwd);
            assess(&[orphan.clone()], &sessions(vec![s]), &policy, now()).len()
        };
        assert_eq!((found(home.join("project")), found(home)), (1, 0));
        return;
    }
    let dir = tempfile::TempDir::new().unwrap();
    let real = dir.path().canonicalize().unwrap().join("real");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([NAME, "--exact"])
        .env("HOME", dir.path().join("link"))
        .env(REAL, &real)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{said}");
}

#[test]
#[cfg(unix)]
fn one_claude_directory_reached_through_a_symlink_is_not_another() {
    let dir = tempfile::TempDir::new().unwrap();
    let (real, link) = (dir.path().join("real"), dir.path().join("link"));
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut s = sessions(vec![dead_there()]);
    s.claude_dir = Some(real);
    let from = |dir: &Path| Marker {
        config_dir: Some(dir.into()),
        ..Marker::default()
    };
    assert!(!from(&link).is_elsewhere(&s));
    assert!(from(dir.path()).is_elsewhere(&s));
}

#[test]
fn a_dead_session_of_unknown_activity_claims_no_orphan_by_its_directory() {
    let mut s = dead_there();
    let found = |s: &Session| {
        let p = proc(5, "node server.js");
        assess(&[p], &sessions(vec![s.clone()]), &Policy::default(), now()).len()
    };
    s.last_activity = Some(ago(30 * H));
    assert_eq!(found(&s), 1);
    s.last_activity = None;
    assert_eq!(found(&s), 0, "it may have ended before the process started");
}

#[test]
fn a_session_known_only_by_its_cli_id_is_kept_while_a_desktop_record_is_unread() {
    let mut cli = session("x", "cli-a", WT, SessionState::Idle, ago(30 * H));
    cli.host_id = None;
    let mut s = sessions(vec![cli]);
    let verdict = |s: &Sessions| {
        let j = ghostsweep::assess::judge_ids(&["cli-a"], s, &Policy::default(), now());
        j.unwrap().decision.verdict
    };
    assert_eq!(verdict(&s), Verdict::Reap);
    s.unread_record = true;
    assert_eq!(verdict(&s), Verdict::Keep);
}
