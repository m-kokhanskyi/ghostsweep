//! SPEC §4.4 as a table: session state × resource kind → verdict and rule.
//! Expected values are written from the spec, not from the code.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ghostsweep::assess::{Marker, Policy, Proc, Verdict, assess, judge_ids};
use ghostsweep::session::{Session, SessionState, Sessions};

const H: u64 = 3600;

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_797_700_000)
}

/// The session under test is `local_t`; `local_other` keeps the sources non-empty.
fn sessions(state: Option<SessionState>, idle: Option<u64>) -> Sessions {
    let mut list = vec![Session::bare(
        Some("local_other".into()),
        vec![],
        SessionState::Running,
    )];
    if let Some(state) = state {
        let mut s = Session::bare(Some("local_t".into()), vec!["cli-t".into()], state);
        s.cwd = Some(PathBuf::from("/repo/.claude/worktrees/t"));
        s.last_activity = idle.map(|h| now() - Duration::from_secs(h * H));
        list.push(s);
    }
    Sessions {
        sessions: list,
        desktop_available: true,
        ..Default::default()
    }
}

fn marked(cmd: &str) -> Proc {
    Proc {
        pid: 100,
        ppid: Some(1),
        started: now() - Duration::from_secs(2 * H),
        name: cmd.split_whitespace().next().unwrap().into(),
        cmd: cmd.split_whitespace().map(String::from).collect(),
        cwd: Some(PathBuf::from("/repo/.claude/worktrees/t")),
        exe: None,
        marker: Marker {
            host_id: Some("local_t".into()),
            cli_id: Some("cli-t".into()),
            config_dir: None,
        },
        memory: 0,
        service: false,
    }
}

const PROCESS: &str = "node server.js";
const EMULATOR: &str = "qemu-system-aarch64-headless -avd wt_t -port 5590";

#[test]
fn every_session_state_against_every_resource_kind() {
    use SessionState::*;
    use Verdict::{Keep, Reap};
    // (state, hours idle, verdict, rule); `None` state = in no source at all.
    let table: Vec<(Option<SessionState>, Option<u64>, Verdict, &str)> = vec![
        (Some(Running), Some(48), Keep, "session-running"),
        (Some(NeedsInput), Some(48), Keep, "session-waiting"),
        (Some(Idle), Some(30), Reap, "session-idle"),
        (Some(Idle), Some(2), Keep, "session-recent"),
        (Some(Idle), None, Keep, "session-unknown"),
        (Some(Archived), Some(1), Reap, "session-archived"),
        (Some(Deleted), Some(1), Reap, "session-deleted"),
        (
            Some(Unknown("new state".into())),
            Some(48),
            Keep,
            "session-unknown",
        ),
        (None, None, Reap, "session-gone"),
    ];
    for (state, idle, verdict, rule) in table {
        let s = sessions(state.clone(), idle);
        for kind in [PROCESS, EMULATOR] {
            let f = assess(&[marked(kind)], &s, &Policy::default(), now());
            let got = f
                .first()
                .unwrap_or_else(|| panic!("{state:?}/{kind}: no finding"));
            assert_eq!(
                (got.judged.decision.verdict, got.judged.decision.rule.name()),
                (verdict, rule),
                "{state:?} × {kind}"
            );
        }
        let compose =
            judge_ids(&["local_t"], &s, &Policy::default(), now()).expect("labelled stack");
        assert_eq!(
            (compose.decision.verdict, compose.decision.rule.name()),
            (verdict, rule),
            "{state:?} × compose stack"
        );
    }
}
