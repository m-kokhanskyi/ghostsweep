use chrono::{Days, Local, NaiveDate, TimeZone};
use ghostsweep::log::{Action, Entry, Log, history};
use ghostsweep::stats::{Stats, Worktree};

fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 23).unwrap()
}

/// Noon, `days` days ago.
fn at(days: u64) -> u64 {
    let noon = (today() - Days::new(days)).and_hms_opt(12, 0, 0).unwrap();
    Local.from_local_datetime(&noon).unwrap().timestamp() as u64
}

fn entry(days: u64, action: &str, resource: &str, result: &str, bytes: Option<u64>) -> Entry {
    serde_json::from_value(serde_json::json!({
        "ts": at(days), "mode": "auto", "action": action, "resource": resource,
        "owner": "local_a", "rule": "r", "result": result, "reason": "", "bytes": bytes,
    }))
    .unwrap()
}

#[test]
fn counts_what_was_achieved_per_period() {
    let app = "dir /u/Projects/app/.claude/worktrees/x/build";
    let s = Stats::new(
        &[
            entry(9, "delete", app, "deleted 2.0 GB", None), // before bytes were recorded
            entry(6, "teardown", "teardown /u/app", "ok", None),
            entry(6, "teardown", "teardown /u/app", "failed: exit 1", None),
            entry(1, "stop", "pid 1 node", "terminated", Some(300)),
            entry(1, "stop", "pid 2 node", "already gone", None),
            entry(
                0,
                "stop",
                "pid 3 qemu-system-aarch64",
                "emulator stopped",
                Some(50),
            ),
            entry(0, "delete", app, "deleted 1.2 KB", Some(1234)),
        ],
        at(0),
    );

    assert_eq!(
        (s.today.disk, s.week.disk, s.all.disk),
        (1234, 1234, 2_000_001_234)
    );
    assert_eq!((s.today.memory, s.week.memory), (50, 350));
    assert_eq!((s.all.processes, s.all.emulators), (1, 1));
    assert_eq!((s.week.teardowns, s.week.failures), (1, 1));
    assert_eq!(s.projects, [("app".to_string(), 2_000_001_234)]);
    assert_eq!(s.days.len(), 10); // from the first action, quiet days included
    let text = s.lines().join("\n");
    assert!(text.contains("Since 2026-12-14"), "{text}");
    assert!(
        text.contains("Memory is counted since 2026-12-22"),
        "{text}"
    );
}

#[test]
fn unrecorded_memory_is_not_shown_as_zero_and_no_history_is_fine() {
    let old = [entry(0, "stop", "pid 1 node", "terminated", None)];
    assert!(!Stats::new(&old, at(0)).lines().join("").contains("memory"));
    assert_eq!(
        Stats::new(&[], at(0)).lines(),
        ["Nothing was cleaned up yet."]
    );
}

#[test]
fn history_starts_from_the_log_and_outlives_it() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("log.jsonl");
    let line = |e: &Entry| serde_json::to_string(e).unwrap() + "\n";
    let old = entry(3, "delete", "dir /a", "deleted 1.0 MB", None);
    let kept = entry(3, "keep", "pid 9 zsh", "kept", None);
    std::fs::write(&path, line(&old) + &line(&kept)).unwrap();
    assert_eq!(history(&path).len(), 1); // readable before anything new happens

    let log = Log::open(Some(path.clone()));
    log.write(&entry(0, "keep", "pid 9 zsh", "kept", None));
    log.write(&entry(0, "would reap", "pid 8 node", "dry-run", None));
    log.write(&entry(0, "stop", "pid 7 node", "terminated", Some(5)));
    std::fs::remove_file(&path).unwrap();

    let found: Vec<_> = history(&path).into_iter().map(|e| e.action).collect();
    assert_eq!(found, [Action::Delete, Action::Stop]);
}

#[test]
fn only_what_was_achieved_by_hand_counts_as_done_by_hand() {
    let manual = |result| {
        let mut e = entry(0, "stop", "pid 1 node", result, None);
        e.mode = "manual".into();
        e
    };
    let text = |e: &[Entry]| Stats::new(e, at(0)).lines().join("\n");
    assert!(!text(&[manual("already gone")]).contains("by hand"));
    let both = text(&[manual("already gone"), manual("terminated")]);
    assert!(both.contains("1 of these were done by hand"), "{both}");
}

#[test]
fn every_emulator_the_program_knows_is_counted_as_one() {
    let stop = |command: &str| {
        let resource = format!("pid 7 {command}");
        Stats::new(&[entry(0, "stop", &resource, "killed", None)], at(0)).all
    };
    for emulator in [
        "qemu-system-aarch64 -avd x",
        "/sdk/emulator/emulator @x",
        "/sdk/emulator/emulator",
        "C:\\Users\\J Doe\\Sdk\\emulator\\qemu\\windows-x86_64\\qemu-system-x86_64.exe -avd x",
        // Recorded before the program's name survived the shortening.
        "~/Library/Android/sdk/emulator/qemu/darw…o -no-boot-anim -no-metrics -no-snapshot",
    ] {
        let t = stop(emulator);
        assert_eq!((t.emulators, t.processes), (1, 0), "{emulator}");
    }
    // One that its command does not give away, but the way it was stopped does.
    let other = entry(0, "stop", "pid 7 /opt/start-avd", "emulator stopped", None);
    assert_eq!(Stats::new(&[other], at(0)).all.emulators, 1);
    for process in [
        "adb -s emulator-5554 shell",
        "/sdk/emulator/netsimd --host-dns=1.1.1.1",
        "node server.js --image /x/qemu-system-aarch64",
        "node --run emulator",
    ] {
        let t = stop(process);
        assert_eq!((t.emulators, t.processes), (0, 1), "{process}");
    }
}

#[test]
fn a_time_out_of_range_and_a_hostile_project_name_do_no_harm() {
    let mut far = entry(
        0,
        "delete",
        "dir /p/a\u{1b}[2J/.claude/worktrees/w/x",
        "deleted 1 KB",
        None,
    );
    for ts in [u64::MAX, i64::MAX as u64, 8_210_266_876_799] {
        far.ts = ts;
        let near = entry(0, "delete", "dir /b", "deleted 1 KB", None);
        let text = Stats::new(&[near, far.clone()], at(0)).lines().join("\n");
        assert!(!text.contains('\u{1b}'), "{text}");
    }
}

#[test]
fn wide_and_long_project_names_keep_the_bars_in_line() {
    let dir = |repo: &str| {
        let path = format!("dir /w/{repo}/.claude/worktrees/x/target");
        entry(0, "delete", &path, "deleted 1.0 MB", Some(1_000_000))
    };
    let names = [
        "short",
        "проєкт-🚀-日本語",
        "a-project-with-a-name-longer-than-its-column",
    ];
    let lines = Stats::new(&names.map(dir), at(0)).lines();
    let ends: Vec<usize> = lines
        .iter()
        .skip_while(|l| !l.contains("by project"))
        .filter_map(|l| l.split_once("1.0 MB"))
        .map(|(before, _)| ghostsweep::text::cells(before))
        .collect();
    assert_eq!(ends.len(), 3, "{lines:#?}");
    assert!(ends.iter().all(|c| *c == ends[0]), "{lines:#?}");
}

#[test]
fn a_worktree_made_in_another_one_has_its_own_name_and_the_repositorys_project() {
    let w = Worktree::of("/p/app/.claude/worktrees/a/.claude/worktrees/agent-1/target").unwrap();
    assert_eq!((w.project, w.name, w.inside), ("app", "agent-1", "target"));
    assert_eq!(
        w.root,
        "/p/app/.claude/worktrees/a/.claude/worktrees/agent-1"
    );
}
