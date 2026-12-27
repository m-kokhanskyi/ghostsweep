//! The decision log under concurrent passes (timer and SessionEnd hook), rotation
//! and passes killed halfway.

use std::path::Path;
use std::time::Duration;

use ghostsweep::log::{
    Action, Effect, Entry, Kind, Log, PassLock, ROTATE_AT, Subject, history, last_pass, read_since,
};
use ghostsweep::rule::Rule;
use tempfile::TempDir;

fn entry(resource: &str) -> Entry {
    let subject = Subject {
        resource: format!("dir {resource}"),
        kind: Kind::Dir,
        name: resource.into(),
        owner: "local_a",
        title: None,
        rule: Rule::SessionRecent,
        reason: "idle 1m",
    };
    Entry::new("auto", &subject, Action::Keep, (Effect::Skipped, "-"))
}

#[test]
fn passes_writing_at_the_same_time_never_mix_lines() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("log.jsonl");
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                let log = Log::open(Some(path.clone()));
                for _ in 0..500 {
                    log.write(&entry("pid 1 node server.js"));
                }
            });
        }
    });

    assert_eq!(read_since(&path, 0).len(), 8 * 500);
}

#[test]
fn entries_moved_by_rotation_are_still_read_oldest_first() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("log.jsonl");
    let log = Log::open(Some(path.clone()));
    log.write(&entry("before"));
    // Pad past the limit: the next write rotates.
    let mut body = std::fs::read_to_string(&path).unwrap();
    body.push_str(&"\n".repeat(ROTATE_AT as usize));
    std::fs::write(&path, body).unwrap();
    log.write(&entry("after"));

    assert_eq!(resources(read_since(&path, 0)), ["before", "after"]);
}

fn change(resource: &str) -> Entry {
    let mut e = entry(resource);
    e.action = Action::Delete;
    e
}

fn line(resource: &str) -> String {
    serde_json::to_string(&change(resource)).unwrap() + "\n"
}

/// What a pass killed in the middle of a write leaves, cut inside a character.
const CUT: &[u8] = b"{\"ts\":1,\"title\":\"\xd0";

fn resources(entries: Vec<Entry>) -> Vec<String> {
    entries.into_iter().map(|e| e.name).collect()
}

fn write(path: &Path, parts: &[&[u8]]) {
    std::fs::write(path, parts.concat()).unwrap();
}

#[test]
fn an_unreadable_line_hides_no_other_line() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    let body = [line("a").as_bytes(), b"\xff\n", line("b").as_bytes(), CUT].concat();
    write(&log, &[&body]);
    write(&dir.path().join("history.jsonl"), &[&body]);

    assert_eq!(resources(read_since(&log, 0)), ["a", "b"]);
    assert_eq!(resources(history(&log)), ["a", "b"]);
    assert!(last_pass(&log).is_some());
}

#[test]
fn a_line_cut_by_a_killed_pass_does_not_swallow_the_next_one() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    write(&log, &[CUT]);
    write(&dir.path().join("history.jsonl"), &[CUT]);
    let writer = Log::open(Some(log.clone()));
    writer.write(&change("a"));
    writer.write(&change("b"));

    assert_eq!(resources(read_since(&log, 0)), ["a", "b"]);
    assert_eq!(resources(history(&log)), ["a", "b"]);
}

#[test]
fn a_cut_line_at_the_end_of_the_rotated_log_does_not_swallow_the_next_one() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    write(
        &dir.path().join("log.jsonl.1"),
        &[line("a").as_bytes(), CUT],
    );
    write(&log, &[line("b").as_bytes()]);

    assert_eq!(resources(read_since(&log, 0)), ["a", "b"]);
}

#[test]
fn a_history_that_a_killed_pass_left_unfinished_is_completed_from_the_log() {
    let (a, b) = (line("a"), line("b"));
    for left in [&b""[..], &[a.as_bytes(), CUT].concat()] {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("log.jsonl");
        write(&log, &[a.as_bytes(), b.as_bytes()]);
        write(&dir.path().join("history.jsonl"), &[left]);
        assert_eq!(resources(history(&log)), ["a", "b"]);

        Log::open(Some(log.clone())).write(&change("c"));
        std::fs::remove_file(&log).unwrap();
        assert_eq!(resources(history(&log)), ["a", "b", "c"]);
    }
}

#[test]
fn passes_that_create_the_history_together_lose_and_double_nothing() {
    for _ in 0..20 {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("log.jsonl");
        write(&log, &[line("old").as_bytes()]);
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for i in 0..8 {
                let (log, start) = (log.clone(), &start);
                s.spawn(move || {
                    start.wait();
                    Log::open(Some(log)).write(&change(&format!("new {i}")));
                });
            }
        });
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["history.jsonl", "log.jsonl"]);
        std::fs::remove_file(&log).unwrap();
        let mut found = resources(history(&log));
        found.sort();
        let new = (0..8).map(|i| format!("new {i}"));
        assert_eq!(found, new.chain(["old".into()]).collect::<Vec<_>>());
    }
}

#[test]
fn a_log_without_changes_is_not_searched_again_on_every_write() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    Log::open(Some(log.clone())).write(&entry("kept"));
    // Only a history that counts as unfinished would take this from the log.
    write(&log, &[line("a").as_bytes()]);
    assert!(history(&log).is_empty());
}

#[test]
fn rotation_drops_old_lines_from_the_log_and_none_from_the_history() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("log.jsonl");
    let log = Log::open(Some(path.clone()));
    let pad = || {
        let mut body = std::fs::read_to_string(&path).unwrap();
        body.push_str(&"\n".repeat(ROTATE_AT as usize));
        std::fs::write(&path, body).unwrap();
    };
    log.write(&change("first"));
    pad();
    log.write(&change("second"));
    pad();
    log.write(&change("third"));

    assert_eq!(resources(read_since(&path, 0)), ["second", "third"]);
    assert_eq!(resources(history(&path)), ["first", "second", "third"]);
}

#[test]
fn a_time_out_of_range_is_shown_without_a_panic() {
    let mut e = entry("pid 1");
    for ts in [u64::MAX, i64::MAX as u64, 8_210_266_876_799] {
        e.ts = ts;
        assert_eq!(e.ago(), "0s ago");
    }
}

#[test]
fn a_pass_waits_for_the_one_that_runs() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("state/log.jsonl");
    let first = PassLock::wait(Some(&log));
    let second = waiting_pass(&log);
    assert!(second.recv_timeout(Duration::from_millis(200)).is_err());
    drop(first);
    second.recv_timeout(Duration::from_secs(5)).unwrap();
}

/// Hears from a second pass once it has the lock.
fn waiting_pass(log: &Path) -> std::sync::mpsc::Receiver<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let log = log.to_path_buf();
    std::thread::spawn(move || {
        let _lock = PassLock::wait(Some(&log));
        let _ = tx.send(());
    });
    rx
}

const HOLD: &str = "GHOSTSWEEP_TEST_HOLD_LOCK";

/// Not a test of its own: the process that the next test starts and kills.
#[test]
fn lock_holder() {
    if let Some(log) = std::env::var_os(HOLD) {
        let log = Path::new(&log);
        let _lock = PassLock::wait(Some(log));
        std::fs::write(log.with_file_name("held"), "").unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }
}

#[test]
fn the_lock_of_a_killed_pass_is_free() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "lock_holder"])
        .env(HOLD, &log)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let held = (0..500).any(|_| {
        std::thread::sleep(Duration::from_millis(20));
        dir.path().join("held").exists()
    });
    let second = waiting_pass(&log);
    let waited = second.recv_timeout(Duration::from_millis(300)).is_err();
    holder.kill().unwrap();
    holder.wait().unwrap();

    assert!(held && waited, "held {held}, waited {waited}");
    second.recv_timeout(Duration::from_secs(5)).unwrap();
}

/// Everything a person is shown about `history`. Its times count as this machine's own.
fn shown(mut history: Vec<Entry>) -> String {
    use chrono::{DateTime, Local, TimeZone};
    use ghostsweep::{cleanups, session::Sessions, stats::Stats};
    let here = |ts: u64| {
        let clock = DateTime::from_timestamp(ts as i64, 0).unwrap().naive_utc();
        Local.from_local_datetime(&clock).unwrap().timestamp() as u64
    };
    let now = here(1_798_135_200); // Dec 24, 18:00
    history.iter_mut().for_each(|e| e.ts = here(e.ts));
    let mut out = Vec::new();
    for e in &history {
        let line = e.line();
        out.push(line.split_once(" ago  ").unwrap().1.to_string());
        let one = cleanups::headline(std::slice::from_ref(e));
        out.push(format!("  {} {} {one:?}", e.is_action(), e.is_change()));
    }
    history.retain(|e| e.is_change());
    out.push(format!("{:?}\n", cleanups::headline(&history)));
    out.extend(Stats::new(&history, now).lines());
    let sections = cleanups::sections(&history, &Sessions::default(), now);
    out.push("\n".to_string() + &cleanups::text(&sections));
    for row in sections.iter().flat_map(|s| &s.rows) {
        out.push(format!("{}: {:?}", row.title, row.details()));
    }
    out.join("\n") + "\n"
}

/// The same events as lines from before `kind`, `name` and `effect`, and with them.
const UNTYPED: &str = include_str!("fixtures/history-untyped.jsonl");
const TYPED: &str = include_str!("fixtures/history-typed.jsonl");
/// Written by the last version without the typed fields, from the untyped lines.
const SHOWN: &str = include_str!("fixtures/history-shown.txt");

fn lines<T: serde::de::DeserializeOwned>(body: &str) -> Vec<T> {
    let parsed = body.lines().map(|l| serde_json::from_str(l).unwrap());
    parsed.collect()
}

#[test]
fn old_and_new_lines_show_what_the_program_has_always_shown() {
    let plain = |s: &str| s.replace("\r\n", "\n");
    assert_eq!(shown(lines(UNTYPED)), plain(SHOWN));
    assert_eq!(shown(lines(TYPED)), plain(SHOWN));
}

#[test]
fn an_old_line_reads_as_the_new_line_of_the_same_event() {
    let (old, new) = (lines::<Entry>(UNTYPED), lines::<Entry>(TYPED));
    assert_eq!(old.len(), new.len());
    for (old, new) in old.iter().zip(&new) {
        assert_eq!(old, new);
    }
}

#[test]
fn a_line_is_written_with_everything_an_older_version_reads() {
    let written = lines::<Entry>(TYPED)
        .into_iter()
        .map(|e| serde_json::to_value(e).unwrap());
    let untyped = lines::<serde_json::Value>(UNTYPED);
    for ((written, typed), untyped) in written.zip(lines::<serde_json::Value>(TYPED)).zip(untyped) {
        assert_eq!(written, typed);
        for (field, value) in untyped.as_object().unwrap() {
            assert_eq!(&written[field], value, "{field}");
        }
    }
}

#[test]
fn a_line_that_an_older_version_copied_counts_once() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    // An emulator that its command does not give away.
    let typed = TYPED.lines().find(|l| l.contains("emulator @x")).unwrap();
    let typed = typed.replace("/sdk/emulator/emulator @x", "/opt/start-avd");
    let mut copied: serde_json::Value = serde_json::from_str(&typed).unwrap();
    copied.as_object_mut().unwrap().remove("kind");
    copied.as_object_mut().unwrap().remove("name");
    copied.as_object_mut().unwrap().remove("effect");
    write(&log, &[typed.as_bytes(), b"\n", CUT]);
    let history_file = dir.path().join("history.jsonl");
    write(&history_file, &[copied.to_string().as_bytes(), b"\n", CUT]);

    assert_eq!(history(&log).len(), 1);
}

#[test]
fn a_line_of_a_later_version_is_read_as_far_as_it_is_known() {
    let mut line: serde_json::Value = lines(TYPED).remove(0);
    line["kind"] = "volume".into();
    line["resource"] = "volume 7".into();
    line["action"] = "prune".into();
    let e: Entry = serde_json::from_value(line).unwrap();
    assert_eq!(e.kind, Kind::Unknown);
    assert!(e.line().contains("prune volume 7 → ok"), "{}", e.line());
}

#[test]
fn the_pass_records_an_emulator_as_the_kind_it_found() {
    use ghostsweep::assess::{self, Decision, Finding, Judged, Ownership, Verdict};
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    let finding = |kind| Finding {
        pid: 7,
        ppid: None,
        started: std::time::SystemTime::UNIX_EPOCH,
        kind,
        command: "/opt/start-avd".into(),
        age: Duration::ZERO,
        memory: 0,
        live_agent: None,
        judged: Judged {
            ownership: Ownership {
                owner: "local_a".into(),
                owner_title: None,
                owner_cwd: None,
                owner_state: String::new(),
                shared: false,
            },
            decision: Decision::new(Verdict::Reap, Rule::SessionRecent, "because"),
            last_activity: None,
        },
    };
    let emulator = assess::Kind::AndroidEmulator {
        avd: None,
        port: None,
    };
    let a = ghostsweep::pass::Assessment {
        procs: vec![finding(assess::Kind::Process), finding(emulator)],
        ..Default::default()
    };
    ghostsweep::pass::log_decisions(&a, &Log::open(Some(log.clone())), "dry-run", false);

    let kinds: Vec<_> = read_since(&log, 0).iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [Kind::Process, Kind::Emulator]);
}

#[test]
fn a_kept_resource_takes_no_more_room_than_before() {
    let subject = ghostsweep::log::Subject {
        resource: "pid 7 node server.js".into(),
        kind: Kind::Process,
        name: "node server.js".into(),
        owner: "local_a",
        title: None,
        rule: Rule::SessionRecent,
        reason: "idle 1h",
    };
    let e = Entry::new("auto", &subject, Action::Keep, (Effect::Skipped, "-"));
    let line = serde_json::to_string(&e).unwrap();
    assert!(!line.contains("kind") && !line.contains("name"), "{line}");
    let read: Entry = serde_json::from_str(&line).unwrap();
    assert_eq!(
        (read.kind, read.name.as_str()),
        (Kind::Process, "node server.js")
    );
}

#[test]
fn a_secret_in_a_teardown_or_its_output_is_not_written() {
    let subject = ghostsweep::log::Subject {
        resource: "teardown /wt".into(),
        kind: Kind::Teardown,
        name: "/wt".into(),
        owner: "local_a",
        title: None,
        rule: Rule::Teardown,
        reason: "./down --token hunter2",
    };
    let result = (Effect::Failed, "failed (exit 1): API_KEY=hunter3\nbye");
    let line = serde_json::to_string(&Entry::new("auto", &subject, Action::Teardown, result));
    let line = line.unwrap();
    assert!(!line.contains("hunter"), "{line}");
    assert!(line.contains("exit 1") && line.contains("bye"), "{line}");
}

/// An older version shows what the file holds, twice if it is there twice.
#[test]
fn completing_a_cut_history_adds_only_what_is_missing() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    write(&log, &[line("a").as_bytes(), line("b").as_bytes()]);
    let path = dir.path().join("history.jsonl");
    write(&path, &[line("a").as_bytes(), CUT]);

    Log::open(Some(log)).write(&change("c"));

    let whole = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned());
    let entries = whole
        .lines()
        .filter(|l| serde_json::from_str::<Entry>(l).is_ok());
    assert_eq!(entries.count(), 3, "{whole}");
}

#[test]
fn an_effect_of_a_later_version_does_not_cost_the_line() {
    let mut line: serde_json::Value = lines(TYPED).remove(0);
    line["effect"] = "postponed".into();
    let e: Entry = serde_json::from_value(line).unwrap();
    assert_eq!(e.effect, Effect::Skipped);
}
