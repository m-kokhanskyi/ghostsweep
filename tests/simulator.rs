use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ghostsweep::assess::{Policy, Verdict};
use ghostsweep::session::{Session, SessionState, Sessions};
use ghostsweep::simulator::{Simulator, assess_simulators, boot_times, parse_booted};

const H: u64 = 3600;

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_797_700_000)
}

fn sessions(states: &[SessionState]) -> Sessions {
    let list = states
        .iter()
        .enumerate()
        .map(|(i, st)| Session::bare(Some(format!("local_{i}")), vec![], st.clone()))
        .collect();
    Sessions {
        sessions: list,
        desktop_available: true,
        ..Default::default()
    }
}

fn sim(name: &str, booted_hours: Option<u64>) -> Simulator {
    Simulator {
        udid: format!("UDID-{name}"),
        name: name.into(),
        booted_at: booted_hours.map(|h| now() - Duration::from_secs(h * H)),
    }
}

#[test]
fn parses_booted_devices_from_simctl_json() {
    let json = r#"{"devices": {
        "com.apple.CoreSimulator.SimRuntime.iOS-18-0": [
            {"udid": "A1", "name": "iPhone 16", "state": "Booted", "isAvailable": true},
            {"udid": "A2", "name": "iPhone SE", "state": "Shutdown", "isAvailable": true}
        ],
        "com.apple.CoreSimulator.SimRuntime.watchOS-11-0": [
            {"udid": "W1", "name": "Watch", "state": "Booted"}
        ]}}"#;

    let mut got = parse_booted(json).unwrap();
    got.sort();

    assert_eq!(
        got,
        [
            ("A1".to_string(), "iPhone 16".to_string()),
            ("W1".into(), "Watch".into())
        ]
    );
}

#[test]
fn boot_time_comes_from_the_devices_launchd_sim_process() {
    let t = now() - Duration::from_secs(30 * H);
    let procs = vec![(
        "launchd_sim".to_string(),
        "/Library/Developer/PrivateFrameworks/CoreSimulator.framework/Resources/bin/launchd_sim \
         /Users/me/Library/Developer/CoreSimulator/Devices/A1/data/var/run/launchd_bootstrap.plist"
            .to_string(),
        t,
    )];

    let times = boot_times(&["A1".to_string(), "B2".to_string()], &procs);

    assert_eq!(times.get("A1"), Some(&t));
    assert_eq!(times.get("B2"), None);
}

#[test]
fn simulator_rule_follows_the_spec() {
    let policy = Policy::default(); // simulator_threshold 24 h
    let idle = sessions(&[SessionState::Idle, SessionState::Archived]);
    let busy = sessions(&[SessionState::Idle, SessionState::Running]);
    let waiting = sessions(&[SessionState::NeedsInput]);
    let old = sim("old", Some(30));
    let young = sim("young", Some(2));
    let unknown = sim("unknown", None);

    let verdict = |s: &Sim, ss: &Sessions| {
        assess_simulators(std::slice::from_ref(s), ss, &policy, now())[0]
            .judged
            .decision
            .verdict
    };
    type Sim = Simulator;

    assert_eq!(verdict(&old, &idle), Verdict::Reap);
    assert_eq!(
        verdict(&old, &busy),
        Verdict::Keep,
        "a running session may be using it"
    );
    assert_eq!(verdict(&old, &waiting), Verdict::Keep);
    assert_eq!(verdict(&young, &idle), Verdict::Keep);
    assert_eq!(
        verdict(&unknown, &idle),
        Verdict::Keep,
        "unknown boot time is never old"
    );
}

#[test]
fn allowlisted_simulator_is_kept_by_udid_or_name() {
    let policy = Policy {
        allow_simulator: vec!["UDID-old".into(), "Mine".into()],
        ..Policy::default()
    };
    let s = sessions(&[SessionState::Archived]);

    let f = assess_simulators(
        &[sim("old", Some(30)), sim("Mine", Some(30))],
        &s,
        &policy,
        now(),
    );

    assert!(
        f.iter()
            .all(|f| f.judged.decision.rule.name() == "allowlist"),
        "{f:?}"
    );
}

#[test]
fn simulator_is_kept_when_a_session_state_cannot_be_read() {
    let policy = Policy::default();
    let mut unreadable = sessions(&[SessionState::Archived]);
    unreadable
        .problems
        .push("cannot read ~/.claude/sessions".into());
    let unknown = sessions(&[SessionState::Unknown("records disagree".into())]);

    for ss in [&unreadable, &unknown] {
        let f = &assess_simulators(&[sim("old", Some(30))], ss, &policy, now())[0];
        assert_eq!(f.judged.decision.verdict, Verdict::Keep, "{f:?}");
        assert_eq!(f.judged.decision.rule.name(), "sources-incomplete", "{f:?}");
    }
}

#[cfg(target_os = "macos")]
mod right_before_the_shutdown {
    use super::*;
    use ghostsweep::claude::ClaudePaths;
    use ghostsweep::config::Config;
    use ghostsweep::executor::SysControl;
    use ghostsweep::log::Log;
    use ghostsweep::pass::{Assessment, Fresh, Scope, Setup, Summary, reap};
    use std::path::Path;

    /// What a pass works from in a fake home whose only session is `record`.
    fn setup_with(home: &Path, record: &serde_json::Value) -> Setup {
        let paths = ClaudePaths {
            desktop_sessions: home.join("desktop"),
            registry: home.join("claude/sessions"),
            projects: home.join("claude/projects"),
            other_projects: vec![],
        };
        for dir in [&paths.desktop_sessions, &paths.registry, &paths.projects] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(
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

    /// The device does not exist, so a shutdown that is tried fails.
    #[test]
    fn a_simulator_stays_when_a_session_became_active_since_it_was_judged() {
        let due = Assessment {
            simulators: assess_simulators(
                &[Simulator {
                    udid: "no-such-device".into(),
                    name: "none".into(),
                    booted_at: Some(SystemTime::now() - Duration::from_secs(48 * 3600)),
                }],
                &sessions(&[SessionState::Archived]),
                &Policy::default(),
                SystemTime::now(),
            ),
            ..Default::default()
        };
        assert_eq!(due.simulators[0].judged.decision.verdict, Verdict::Reap);
        let tried = |waiting: bool| {
            let home = tempfile::TempDir::new().unwrap();
            let record = serde_json::json!({"sessionId": "local_a", "isArchived": !waiting,
            "interruptedAwaitingPerson": waiting});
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
            summary.failures + summary.simulators
        };
        assert_eq!((tried(true), tried(false)), (0, 1));
    }
}
