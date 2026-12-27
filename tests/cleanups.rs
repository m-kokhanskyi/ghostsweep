use ghostsweep::cleanups::{headline, sections, text};
use ghostsweep::log::{Entry, Kind};
use ghostsweep::session::{Session, SessionState, Sessions};

const NOW: u64 = 1_798_200_000;
const WT: &str = "/u/Projects/app/.claude/worktrees";

fn entry(ago: u64, owner: &str, action: &str, resource: &str, result: &str, bytes: u64) -> Entry {
    let (rule, reason) = match action {
        "delete" => (
            "artifacts-stale",
            "in /u/Projects/app; session is archived; inactive 2h > 1h",
        ),
        "teardown" => ("teardown", "bin/down"),
        _ => ("session-archived", "session is archived"),
    };
    serde_json::from_value(serde_json::json!({
        "ts": NOW - ago, "mode": "auto", "action": action, "resource": resource, "owner": owner,
        "rule": rule, "result": result, "reason": reason, "bytes": bytes,
    }))
    .unwrap()
}

fn sessions(list: &[(&str, &str, &str)]) -> Sessions {
    let list = list.iter().map(|(id, title, cwd)| {
        let mut s = Session::bare(Some(id.to_string()), vec![], SessionState::Archived);
        s.title = Some(title.to_string());
        s.cwd = Some(cwd.into());
        s
    });
    Sessions {
        sessions: list.collect(),
        ..Default::default()
    }
}

#[test]
fn list_has_the_latest_cleanup_first_with_one_row_per_session() {
    let s = sessions(&[
        ("local_a", "Fix login", &format!("{WT}/a")),
        ("local_b", "Chat header", &format!("{WT}/b")),
    ]);
    let list = sections(
        &[
            entry(
                9000,
                "local_b",
                "delete",
                &format!("dir {WT}/b/dist"),
                "deleted 5 B",
                5,
            ),
            // Recorded without an owner, by two passes at once.
            entry(300, "", "teardown", &format!("teardown {WT}/a"), "ok", 0),
            entry(299, "", "teardown", &format!("teardown {WT}/a"), "ok", 0),
            entry(
                200,
                "local_a",
                "delete",
                &format!("dir {WT}/a/x/dist"),
                "deleted 7 B",
                7,
            ),
            entry(
                10,
                "local_a",
                "delete",
                &format!("dir {WT}/a/node_modules"),
                "deleted 90 B",
                90,
            ),
            // Nothing was achieved here, so there is nothing to show.
            entry(
                10,
                "local_b",
                "stop",
                "pid 5 git fsmonitor",
                "already gone",
                0,
            ),
        ],
        &s,
        NOW,
    );

    assert_eq!(list.len(), 2);
    assert!(
        list[0].name.starts_with("Latest cleanup: "),
        "{}",
        list[0].name
    );
    assert_eq!(list[0].summary(), "97 B, 1 session");
    let row = &list[0].rows[0];
    assert_eq!(row.title, "Fix login");
    assert_eq!(row.summary(), "app, 2 folders, 2 teardowns");
    let details = row.details();
    let details: Vec<_> = details
        .iter()
        .map(|(l, t)| (l.as_str(), t.as_str()))
        .collect();
    assert_eq!(
        details,
        [
            ("why", "Session is archived, quiet for 2h"),
            ("worktree", "a"),
            ("teardown", "bin/down"),
            ("90 B", "node_modules"),
            ("7 B", "x/dist"),
        ]
    );
    assert_eq!(list[1].rows[0].title, "Chat header");

    let text = text(&list);
    assert!(
        text.contains("97 B  Fix login  (app, 2 folders, 2 teardowns)"),
        "{text}"
    );
}

#[test]
fn a_deleted_session_keeps_the_title_from_the_history() {
    let mut e = entry(
        5,
        "local_gone",
        "stop",
        "pid 7 node server.js",
        "terminated",
        1,
    );
    e.title = Some("Old title".into());

    let list = sections(&[e], &Sessions::default(), NOW);

    let row = &list[0].rows[0];
    assert_eq!(row.title, "Old title");
    assert!(
        row.details()
            .contains(&("process".into(), "node server.js".into()))
    );
}

#[test]
fn an_empty_history_is_fine() {
    let list = sections(&[], &Sessions::default(), NOW);
    assert!(list.is_empty());
    assert_eq!(text(&list), "Nothing was cleaned up yet.\n");
}

#[test]
fn notification_says_how_much_and_which_sessions() {
    let titled = |id: &str, title: &str, bytes| {
        let dir = format!("dir {WT}/{id}/dist");
        let mut e = entry(5, id, "delete", &dir, "deleted", bytes);
        e.title = Some(title.into());
        e
    };
    let mut done = vec![titled("a", "Fix login", 3_000_000_000)];
    let text = |d: &[Entry]| headline(d).unwrap();
    assert_eq!(text(&done), ("Cleaned 3.0 GB".into(), "Fix login".into()));

    done.push(titled("b", "Chat header", 200_000_000));
    done.push(titled("c", "Payments", 100_000_000));
    let emulator = "pid 9 qemu-system-aarch64 -avd x";
    done.push(entry(5, "c", "stop", emulator, "emulator stopped", 0));
    done.push(entry(
        5,
        "",
        "teardown",
        &format!("teardown {WT}/a"),
        "failed: exit 1",
        0,
    ));
    let (title, body) = text(&done);
    assert_eq!(title, "Cleaned 3.3 GB, stopped 1 emulator");
    assert_eq!(body, "Fix login, Chat header and 1 more session · 1 failed");

    assert_eq!(headline(&[]), None);
}

#[test]
fn worktrees_with_one_name_in_two_repositories_stay_apart() {
    let list = sections(
        &[
            entry(
                9,
                "",
                "teardown",
                "teardown /p/a/.claude/worktrees/fix",
                "ok",
                0,
            ),
            entry(
                8,
                "local_b",
                "delete",
                "dir /p/b/.claude/worktrees/fix/dist",
                "deleted",
                5,
            ),
        ],
        &sessions(&[("local_c", "Other", "/p/c/.claude/worktrees/fix")]),
        NOW,
    );
    let rows: Vec<_> = list[0].rows.iter().map(|r| r.summary()).collect();
    assert_eq!(rows, ["b, 1 folder", "a, 1 teardown"]);
}

#[test]
fn a_row_keeps_its_key_while_its_cleanup_goes_on_and_when_another_follows() {
    let delete = |ago, owner| {
        let dir = format!("dir {WT}/{owner}/{ago}");
        entry(ago, owner, "delete", &dir, "deleted", 5)
    };
    let keys = |h: &[Entry]| -> Vec<String> {
        let list = sections(h, &Sessions::default(), NOW);
        let rows = list.iter().flat_map(|s| &s.rows);
        rows.map(|r| r.key.clone()).collect()
    };
    let mut h = vec![delete(9000, "a"), delete(5000, "a")];
    let latest = keys(&h)[0].clone();
    h.push(delete(4900, "a"));
    assert_eq!(keys(&h)[0], latest);
    h.push(delete(100, "b"));
    let after = keys(&h);
    assert!(after.contains(&latest), "{latest} is not in {after:?}");
    let distinct: std::collections::HashSet<_> = after.iter().collect();
    assert_eq!(distinct.len(), after.len());
}

#[test]
fn an_emulator_that_had_to_be_killed_is_listed_as_one() {
    let e = entry(
        5,
        "a",
        "stop",
        "pid 7 /sdk/emulator/emulator -avd x",
        "killed",
        1,
    );
    let row = &sections(&[e], &Sessions::default(), NOW)[0].rows[0];
    assert_eq!(row.summary(), "1 emulator");
    assert_eq!(row.items[0].kind, Kind::Emulator);
}

#[test]
fn times_out_of_range_do_not_panic() {
    let at = |ts| {
        let mut e = entry(0, "a", "delete", "dir /x", "deleted", 5);
        e.ts = ts;
        e
    };
    let h = [
        at(0),
        at(NOW),
        at(8_210_266_876_799),
        at(u64::MAX - 5000),
        at(u64::MAX),
    ];
    assert!(text(&sections(&h, &Sessions::default(), NOW)).contains("Latest cleanup"));
    // Out of order, as no caller should pass them.
    sections(&[at(NOW), at(0)], &Sessions::default(), NOW);
}

#[test]
fn a_session_title_cannot_control_the_terminal() {
    let mut e = entry(5, "a", "delete", "dir /x", "deleted", 5);
    e.title = Some("a\u{1b}[2Jb\nc\u{202e}d".into());
    let shown = text(&sections(
        std::slice::from_ref(&e),
        &Sessions::default(),
        NOW,
    ));
    assert!(shown.contains("a\u{fffd}[2Jb c\u{fffd}d"), "{shown:?}");
    assert_eq!(headline(&[e]).unwrap().1, "a\u{fffd}[2Jb c\u{fffd}d");
}
