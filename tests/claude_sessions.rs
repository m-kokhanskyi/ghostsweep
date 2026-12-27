use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use ghostsweep::claude::{ClaudePaths, claude_dir, load_sessions};
use ghostsweep::session::SessionState;
use tempfile::TempDir;

/// A path of the records as the OS spells it: Windows adds a drive.
fn at(path: &str) -> std::path::PathBuf {
    ghostsweep::os::canonical(Path::new(path))
}

struct Fixture {
    _dir: TempDir,
    paths: ClaudePaths,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let paths = ClaudePaths {
            desktop_sessions: dir.path().join("claude-code-sessions"),
            registry: dir.path().join("sessions"),
            projects: dir.path().join("projects"),
            other_projects: vec![dir.path().join("other/projects")],
        };
        fs::create_dir_all(&paths.registry).unwrap();
        fs::create_dir_all(&paths.projects).unwrap();
        Fixture { _dir: dir, paths }
    }

    fn desktop_dir(&self) -> std::path::PathBuf {
        let d = self.paths.desktop_sessions.join("acct").join("org");
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn desktop_record(&self, host_id: &str, json: serde_json::Value) {
        write(
            &self.desktop_dir().join(format!("{host_id}.json")),
            &json.to_string(),
        );
    }
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

const HOUR_MS: u64 = 3_600_000;
const NOW_MS: u64 = 1_797_700_000_000;

fn record(host_id: &str, cli_id: &str, archived: bool, last_activity_ms: u64) -> serde_json::Value {
    serde_json::json!({
        "recordKind": "ccd",
        "sessionId": host_id,
        "cliSessionId": cli_id,
        "cwd": "/repo/.claude/worktrees/feat-a",
        "title": "Feature A",
        "createdAt": last_activity_ms - HOUR_MS,
        "lastActivityAt": last_activity_ms,
        "isArchived": archived,
        "interruptedAwaitingPerson": null,
        "someFutureField": {"nested": true}
    })
}

#[test]
fn archived_desktop_record_is_archived() {
    let f = Fixture::new();
    f.desktop_record(
        "local_a",
        record("local_a", "cli-a", true, NOW_MS - 2 * HOUR_MS),
    );

    let s = load_sessions(&f.paths, &|_| false);

    let a = s.find("local_a").expect("session by host id");
    assert_eq!(a.state, SessionState::Archived);
    assert!(s.find("cli-a").is_some(), "found by cli id too");
    assert_eq!(
        a.cwd.as_deref(),
        Some(&*at("/repo/.claude/worktrees/feat-a"))
    );
    assert!(s.problems.is_empty());
}

impl Fixture {
    fn registry_entry(&self, pid: u32, json: serde_json::Value) {
        write(
            &self.paths.registry.join(format!("{pid}.json")),
            &json.to_string(),
        );
    }
}

fn reg(pid: u32, cli_id: &str, host_id: &str, status: &str) -> serde_json::Value {
    serde_json::json!({
        "pid": pid, "sessionId": cli_id, "hostSessionId": host_id,
        "cwd": "/repo/.claude/worktrees/feat-a", "status": status, "kind": "interactive"
    })
}

#[test]
fn busy_live_process_makes_session_running() {
    let f = Fixture::new();
    f.desktop_record(
        "local_a",
        record("local_a", "cli-a", false, NOW_MS - 30 * HOUR_MS),
    );
    f.registry_entry(100, reg(100, "cli-a", "local_a", "busy"));

    let s = load_sessions(&f.paths, &|pid| pid == 100);

    assert_eq!(s.find("local_a").unwrap().state, SessionState::Running);
}

#[test]
fn waiting_live_process_makes_session_need_input() {
    let f = Fixture::new();
    f.desktop_record(
        "local_a",
        record("local_a", "cli-a", false, NOW_MS - 30 * HOUR_MS),
    );
    f.registry_entry(100, reg(100, "cli-a", "local_a", "waiting"));

    let s = load_sessions(&f.paths, &|pid| pid == 100);

    assert_eq!(s.find("local_a").unwrap().state, SessionState::NeedsInput);
}

#[test]
fn registry_entry_of_dead_process_is_ignored() {
    let f = Fixture::new();
    f.desktop_record(
        "local_a",
        record("local_a", "cli-a", false, NOW_MS - 30 * HOUR_MS),
    );
    f.registry_entry(100, reg(100, "cli-a", "local_a", "busy"));

    let s = load_sessions(&f.paths, &|_| false);

    assert_eq!(s.find("local_a").unwrap().state, SessionState::Idle);
}

#[test]
fn cli_session_without_desktop_record_comes_from_registry() {
    let f = Fixture::new();
    f.registry_entry(
        200,
        serde_json::json!({
            "pid": 200, "sessionId": "cli-b", "cwd": "/repo", "status": "idle"
        }),
    );

    let s = load_sessions(&f.paths, &|pid| pid == 200);

    let b = s.find("cli-b").expect("cli session");
    assert_eq!(b.state, SessionState::Idle);
    assert_eq!(b.host_id, None);
    assert_eq!(b.cwd.as_deref(), Some(&*at("/repo")));
}

#[test]
fn deleted_marker_makes_session_deleted() {
    let f = Fixture::new();
    write(&f.desktop_dir().join("deleted_1234-abcd"), "1796552713925");

    let s = load_sessions(&f.paths, &|_| false);

    let d = s.find("local_1234-abcd").expect("deleted session is known");
    assert_eq!(d.state, SessionState::Deleted);
}

#[test]
fn unparseable_record_is_a_problem_not_silence() {
    let f = Fixture::new();
    write(&f.desktop_dir().join("local_broken.json"), "{ not json");
    f.desktop_record("local_a", serde_json::json!({"cwd": "/x"})); // no sessionId

    let s = load_sessions(&f.paths, &|_| false);

    assert_eq!(
        s.problems.iter().filter(|p| p.contains("local_")).count(),
        2,
        "{:?}",
        s.problems
    );
}

#[test]
fn transcript_only_session_is_idle_since_its_mtime() {
    let f = Fixture::new();
    let t = f.paths.projects.join("-repo").join("cli-c.jsonl");
    write(&t, "{}\n");
    let mtime = fs::metadata(&t).unwrap().modified().unwrap();

    let s = load_sessions(&f.paths, &|_| false);

    let c = s.find("cli-c").expect("transcript session");
    assert_eq!(c.state, SessionState::Idle);
    assert_eq!(c.last_activity, Some(mtime));
    assert_eq!(c.cwd, None, "slug is lossy, cwd stays unknown");
}

#[test]
fn transcript_of_known_session_only_refreshes_activity() {
    let f = Fixture::new();
    f.desktop_record(
        "local_a",
        record("local_a", "cli-a", false, NOW_MS - 30 * HOUR_MS),
    );
    let t = f.paths.projects.join("-repo").join("cli-a.jsonl");
    write(&t, "{}\n");
    let mtime = fs::metadata(&t).unwrap().modified().unwrap();

    let s = load_sessions(&f.paths, &|_| false);

    assert_eq!(s.sessions.len(), 1);
    assert_eq!(s.find("local_a").unwrap().last_activity, Some(mtime));
}

#[test]
fn live_registry_pids_are_agent_pids() {
    let f = Fixture::new();
    f.registry_entry(100, reg(100, "cli-a", "local_a", "idle"));
    f.registry_entry(101, reg(101, "cli-b", "local_b", "idle"));

    let s = load_sessions(&f.paths, &|pid| pid == 100);

    assert_eq!(s.agent_pids, vec![100]);
}

#[test]
fn missing_registry_or_transcripts_dir_is_a_problem() {
    let dir = TempDir::new().unwrap(); // nothing on disk at all, e.g. a wrong HOME
    let paths = ClaudePaths {
        desktop_sessions: dir.path().join("claude-code-sessions"),
        registry: dir.path().join("sessions"),
        projects: dir.path().join("projects"),
        other_projects: vec![dir.path().join("other/projects")],
    };

    let s = load_sessions(&paths, &|_| false);

    assert!(
        s.problems.iter().any(|p| p.contains("sessions")),
        "{:?}",
        s.problems
    );
    assert!(
        s.problems.iter().any(|p| p.contains("projects")),
        "{:?}",
        s.problems
    );
}

#[test]
fn unparseable_record_still_yields_an_unknown_session_by_file_name() {
    let f = Fixture::new();
    write(&f.desktop_dir().join("local_broken.json"), "{ not json");

    let s = load_sessions(&f.paths, &|_| false);

    let b = s.find("local_broken").expect("known by file name");
    assert!(matches!(b.state, SessionState::Unknown(_)), "{:?}", b.state);
}

#[test]
fn unknown_registry_status_makes_session_unknown() {
    let f = Fixture::new();
    f.desktop_record(
        "local_a",
        record("local_a", "cli-a", false, NOW_MS - 30 * HOUR_MS),
    );
    f.registry_entry(100, reg(100, "cli-a", "local_a", "compacting"));

    let s = load_sessions(&f.paths, &|pid| pid == 100);

    assert!(matches!(
        s.find("local_a").unwrap().state,
        SessionState::Unknown(_)
    ));
}

#[test]
fn renaming_a_session_is_not_activity_but_a_new_message_is() {
    let message = |kind: &str, at: &str| {
        format!(r#"{{"type":"{kind}","timestamp":"{at}","message":{{}}}}"#) + "\n"
    };
    let rename = r#"{"type":"custom-title","customTitle":"New","sessionId":"cli-x"}"#;
    let f = Fixture::new();
    let dir = f.paths.projects.join("-repo");
    fs::create_dir_all(&dir).unwrap();
    let said = "2026-01-02T03:04:05.000Z";
    let activity = |name: &str, body: String| {
        fs::write(dir.join(format!("{name}.jsonl")), body).unwrap();
        let s = load_sessions(&f.paths, &|_| false);
        s.find(name).unwrap().last_activity.unwrap()
    };
    let expected = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_767_323_045);

    // The files are written now, long after the messages in them.
    let renamed = message("user", "2026-01-02T03:00:00Z") + &message("assistant", said) + rename;
    assert_eq!(activity("cli-x", renamed), expected);
    // The last message may be far from the end.
    let long = message("user", said) + &format!("{rename}\n").repeat(10_000);
    assert_eq!(activity("cli-y", long), expected);
    // No message to be found: the file's own time, never an earlier one.
    assert!(
        activity("cli-z", rename.into())
            .elapsed()
            .unwrap()
            .as_secs()
            < 60
    );
}

#[test]
fn live_cli_session_with_a_transcript_keeps_its_working_dir() {
    let f = Fixture::new();
    write(
        &f.paths.projects.join("-repo/cli-b.jsonl"),
        "{\"type\":\"user\"}\n",
    );
    let mut entry = reg(77, "cli-b", "", "busy");
    entry["hostSessionId"] = serde_json::Value::Null;
    entry["cwd"] = "/repo/wt".into();
    write(&f.paths.registry.join("77.json"), &entry.to_string());

    let s = load_sessions(&f.paths, &|_| true);

    let b = s.find("cli-b").unwrap();
    assert_eq!(b.state, SessionState::Running);
    assert_eq!(b.cwd.as_deref(), Some(&*at("/repo/wt")));
}

#[test]
fn transcript_says_where_a_session_works_without_making_it_an_owner() {
    let f = Fixture::new();
    write(
        &f.paths.projects.join("-repo/cli-t.jsonl"),
        "{\"type\":\"user\",\"timestamp\":\"2026-12-20T10:00:00Z\",\"cwd\":\"/repo/wt\"}\n",
    );

    let s = load_sessions(&f.paths, &|_| false);

    let t = s.find("cli-t").unwrap();
    assert_eq!(t.cwd, None);
    assert_eq!(t.also_in, [at("/repo/wt")]);
}

#[test]
fn records_of_one_session_that_disagree_make_it_unknown() {
    let f = Fixture::new();
    for (account, archived) in [("one", true), ("two", false)] {
        let path = f
            .paths
            .desktop_sessions
            .join(account)
            .join("o/local_a.json");
        let r = record("local_a", "cli-a", archived, NOW_MS);
        write(&path, &r.to_string());
    }

    let s = load_sessions(&f.paths, &|_| false);

    assert_eq!(s.sessions.len(), 1);
    assert!(matches!(s.sessions[0].state, SessionState::Unknown(_)));
}

#[test]
fn half_written_registry_entry_of_a_live_agent_still_names_its_process() {
    let f = Fixture::new();
    write(&f.paths.registry.join("77.json"), "{\"pid\":77,\"sess");
    write(&f.paths.registry.join("78.json"), "{\"pid\":78,\"sess");

    let s = load_sessions(&f.paths, &|pid| pid == 77);

    assert_eq!(s.agent_pids, [77]);
    assert!(s.unread_agent);
    assert_eq!(s.problems.len(), 1, "78 is what a crash left behind");
}

#[test]
#[cfg(unix)]
fn unreadable_transcripts_are_a_problem() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let slug = f.paths.projects.join("-repo");
    write(&slug.join("cli-t.jsonl"), "{}");
    fs::set_permissions(&slug, fs::Permissions::from_mode(0o0)).unwrap();
    let root = fs::read_dir(&slug).is_ok();

    let s = load_sessions(&f.paths, &|_| false);

    fs::set_permissions(&slug, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(root || s.problems.len() == 1, "{:?}", s.problems);
}

#[test]
#[cfg(unix)]
fn records_and_working_dirs_are_found_through_symlinks() {
    let f = Fixture::new();
    let real = f._dir.path().canonicalize().unwrap().join("wt");
    fs::create_dir(&real).unwrap();
    let link = f._dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut r = record("local_a", "cli-a", false, NOW_MS);
    r["cwd"] = link.to_str().into();
    let moved = f._dir.path().join("moved");
    write(&moved.join("org/local_a.json"), &r.to_string());
    fs::create_dir_all(&f.paths.desktop_sessions).unwrap();
    std::os::unix::fs::symlink(&moved, f.paths.desktop_sessions.join("acct")).unwrap();
    // A loop must not hang the walk.
    std::os::unix::fs::symlink(&f.paths.desktop_sessions, moved.join("up")).unwrap();

    let s = load_sessions(&f.paths, &|_| false);

    assert_eq!(s.find("local_a").unwrap().cwd, Some(real));
}

#[test]
fn an_open_session_is_seen_where_its_transcript_ends_however_new_its_record() {
    let f = Fixture::new();
    let far_ahead = NOW_MS + 1_000 * 24 * HOUR_MS;
    f.desktop_record("local_a", record("local_a", "cli-a", false, far_ahead));
    write(
        &f.paths.projects.join("-repo/cli-a.jsonl"),
        "{\"type\":\"user\",\"timestamp\":\"2026-12-20T10:00:00Z\",\"cwd\":\"/repo/other\"}\n",
    );

    let s = load_sessions(&f.paths, &|_| false);

    assert_eq!(s.sessions[0].also_in, [at("/repo/other")]);
}

#[test]
fn a_deletion_marker_does_not_outweigh_an_open_record() {
    for (archived, deleted) in [(false, false), (true, true)] {
        let f = Fixture::new();
        f.desktop_record("local_a", record("local_a", "cli-a", archived, NOW_MS));
        write(&f.desktop_dir().join("deleted_a"), "1");

        let s = load_sessions(&f.paths, &|_| false);

        assert_eq!(s.sessions[0].state == SessionState::Deleted, deleted);
    }
}

#[test]
fn a_live_process_tells_where_its_session_works() {
    let f = Fixture::new();
    f.desktop_record("local_a", record("local_a", "cli-a", false, NOW_MS));
    let mut elsewhere = reg(77, "cli-a", "local_a", "idle");
    elsewhere["cwd"] = "/repo/other".into();
    write(&f.paths.registry.join("77.json"), &elsewhere.to_string());
    let mut nowhere = reg(78, "cli-b", "", "idle");
    nowhere["hostSessionId"] = serde_json::Value::Null;
    nowhere["cwd"] = serde_json::Value::Null;
    write(&f.paths.registry.join("78.json"), &nowhere.to_string());

    let s = load_sessions(&f.paths, &|_| true);

    assert_eq!(s.find("cli-a").unwrap().also_in, [at("/repo/other")]);
    assert_eq!(
        s.problems.len(),
        1,
        "78 may work anywhere: {:?}",
        s.problems
    );
}

#[test]
fn an_earlier_transcript_belongs_to_the_only_desktop_session_there() {
    let line = |entry: &str, cwd: &str| {
        let l = serde_json::json!({"type": "user", "timestamp": "2026-12-20T10:00:00Z",
                                   "cwd": cwd, "entrypoint": entry});
        format!("{l}\n")
    };
    let f = Fixture::new();
    for (id, cwd) in [
        ("local_a", "/repo/a"),
        ("local_b", "/repo/b"),
        ("local_c", "/repo/b"),
    ] {
        let mut r = record(id, &format!("{id}-now"), true, HOUR_MS);
        r["cwd"] = cwd.into();
        f.desktop_record(id, r);
    }
    let project = f.paths.projects.join("-repo");
    write(
        &project.join("old-a.jsonl"),
        &line("claude-desktop", "/repo/a"),
    );
    write(
        &project.join("old-b.jsonl"),
        &line("claude-desktop", "/repo/b"),
    );
    write(&project.join("terminal.jsonl"), &line("cli", "/repo/a"));

    let s = load_sessions(&f.paths, &|_| false);

    let a = s.find("old-a").unwrap();
    assert_eq!(a.host_id.as_deref(), Some("local_a"));
    assert_eq!(a.state, SessionState::Archived);
    assert!(a.last_activity.unwrap() > SystemTime::UNIX_EPOCH + Duration::from_millis(HOUR_MS));
    assert_eq!(
        s.find("old-b").unwrap().host_id,
        None,
        "b or c, nobody knows"
    );
    assert_eq!(s.find("terminal").unwrap().host_id, None);
}

#[test]
fn sessions_of_another_claude_dir_are_known_to_exist() {
    let f = Fixture::new();
    f.desktop_record("local_a", record("local_a", "cli-a", true, NOW_MS));
    write(&f.paths.other_projects[0].join("-repo/theirs.jsonl"), "");

    let s = load_sessions(&f.paths, &|_| false);

    let rule = |id| {
        ghostsweep::assess::judge_ids(&[id], &s, &Default::default(), SystemTime::now())
            .unwrap()
            .decision
            .rule
            .name()
    };
    assert_eq!(rule("theirs"), "sources-incomplete");
    assert_eq!(rule("nobodys"), "session-gone");
}

#[test]
fn a_flag_that_is_off_and_a_time_nobody_filled_in_say_nothing() {
    let f = Fixture::new();
    let mut r = record("local_a", "cli-a", false, NOW_MS);
    for (value, state) in [
        (serde_json::Value::Null, SessionState::Idle),
        (false.into(), SessionState::Idle),
        (true.into(), SessionState::NeedsInput),
        (serde_json::json!({"since": 1}), SessionState::NeedsInput),
    ] {
        r["interruptedAwaitingPerson"] = value;
        f.desktop_record("local_a", r.clone());
        assert_eq!(load_sessions(&f.paths, &|_| false).sessions[0].state, state);
    }
    r["lastActivityAt"] = 0.into();
    f.desktop_record("local_a", r);
    let s = load_sessions(&f.paths, &|_| false);
    assert_eq!(s.sessions[0].last_activity, None, "not idle since 1970");
}

#[test]
fn a_record_in_the_file_of_another_session_makes_neither_look_gone() {
    let f = Fixture::new();
    f.desktop_record("local_a", record("local_b", "cli-b", true, NOW_MS));
    let s = load_sessions(&f.paths, &|_| false);
    assert!(matches!(
        s.find("local_a").unwrap().state,
        SessionState::Unknown(_)
    ));
    assert!(s.find("local_b").is_none() && !s.problems.is_empty());
}

#[test]
#[cfg(unix)]
fn a_symlink_that_leads_back_up_is_walked_once_and_a_broken_one_is_a_problem() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    f.desktop_record("local_a", record("local_a", "cli-a", false, NOW_MS));
    symlink(&f.paths.desktop_sessions, f.desktop_dir().join("up")).unwrap();
    symlink("gone", f.desktop_dir().join("dangling")).unwrap();
    let s = load_sessions(&f.paths, &|_| false);
    assert_eq!(s.problems, [""; 0]);

    symlink("itself", f.desktop_dir().join("itself")).unwrap();
    let s = load_sessions(&f.paths, &|_| false);
    assert_eq!(s.problems.len(), 1, "{:?}", s.problems);
}

#[test]
fn two_records_of_one_session_add_up_whichever_is_read_first() {
    for (first, second) in [("one", "two"), ("two", "one")] {
        let f = Fixture::new();
        for (account, n) in [(first, 1), (second, 2)] {
            let mut r = record("local_a", &format!("cli-{n}"), false, NOW_MS + n);
            r["cwd"] = format!("/repo/{n}").into();
            let dir = f.paths.desktop_sessions.join(account).join("org");
            write(&dir.join("local_a.json"), &r.to_string());
        }

        let s = load_sessions(&f.paths, &|_| false);

        let [a] = &s.sessions[..] else {
            panic!("{:?}", s.sessions)
        };
        assert_eq!(a.state, SessionState::Idle);
        assert!(a.has_id("cli-1") && a.has_id("cli-2"));
        for dir in ["/repo/1", "/repo/2"] {
            assert!(a.cwd.iter().chain(&a.also_in).any(|d| *d == at(dir)));
        }
        let latest = SystemTime::UNIX_EPOCH + Duration::from_millis(NOW_MS + 2);
        assert_eq!(a.last_activity, Some(latest));
    }
}

#[test]
fn a_live_agent_without_a_status_makes_its_idle_session_unknown() {
    let f = Fixture::new();
    f.desktop_record("local_a", record("local_a", "cli-a", false, NOW_MS));
    let mut entry = reg(7, "cli-a", "local_a", "idle");
    entry.as_object_mut().unwrap().remove("status");
    f.registry_entry(7, entry);

    let s = load_sessions(&f.paths, &|_| true);

    assert!(matches!(s.sessions[0].state, SessionState::Unknown(_)));
}

#[test]
fn a_blank_config_dir_is_the_default_one() {
    assert!(claude_dir(None).is_some_and(|d| d.ends_with(".claude")));
    assert_eq!(claude_dir(Some("".into())), claude_dir(None));
    assert_eq!(claude_dir(Some("/other".into())), Some("/other".into()));
}

/// Every path begins with the empty one, so such a session would own everything.
#[test]
fn a_directory_that_is_not_absolute_is_not_one() {
    let f = Fixture::new();
    for (id, dir) in [("a", ""), ("b", "repo"), ("c", "/repo")] {
        let mut r = record(&format!("local_{id}"), id, true, NOW_MS);
        r["cwd"] = dir.into();
        let path = f
            .paths
            .desktop_sessions
            .join(format!("x/y/local_{id}.json"));
        write(&path, &r.to_string());
    }
    let s = load_sessions(&f.paths, &|_| false);
    let has_dir = |id| s.find(id).unwrap().cwd.is_some();
    assert!(!has_dir("a") && !has_dir("b"));
    assert!(has_dir("c"));
}
