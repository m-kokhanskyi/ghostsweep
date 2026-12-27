//! Booted iOS simulators (macOS). They carry no session marker, so a coarse
//! rule applies: booted longer than `simulator_threshold` while no session is
//! working or waiting (SPEC §4.4).

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use crate::assess::{Decision, Judged, Ownership, Policy, Verdict};
use crate::os::{format_duration, output_with_timeout};
use crate::rule::Rule;
use crate::session::{SessionState, Sessions};

const SIMCTL_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simulator {
    pub udid: String,
    pub name: String,
    /// Start of the device's `launchd_sim`; `None` when it could not be found.
    pub booted_at: Option<SystemTime>,
}

#[derive(Debug, Clone)]
pub struct SimulatorFinding {
    pub simulator: Simulator,
    pub judged: Judged,
}

/// `(udid, name)` of every booted device in `xcrun simctl list -j devices`.
pub fn parse_booted(json: &str) -> anyhow::Result<Vec<(String, String)>> {
    #[derive(serde::Deserialize)]
    struct List {
        devices: HashMap<String, Vec<Device>>,
    }
    #[derive(serde::Deserialize)]
    struct Device {
        udid: String,
        name: String,
        state: String,
    }
    let list: List = serde_json::from_str(json)?;
    Ok(list
        .devices
        .into_values()
        .flatten()
        .filter(|d| d.state == "Booted")
        .map(|d| (d.udid, d.name))
        .collect())
}

/// Boot time per UDID: the start of the `launchd_sim` whose command line
/// names the device's directory. `procs` is `(name, command line, started)`.
pub fn boot_times(
    udids: &[String],
    procs: &[(String, String, SystemTime)],
) -> HashMap<String, SystemTime> {
    udids
        .iter()
        .filter_map(|udid| {
            let needle = format!("/Devices/{udid}/");
            procs
                .iter()
                .find(|(name, cmd, _)| name == "launchd_sim" && cmd.contains(&needle))
                .map(|(_, _, started)| (udid.clone(), *started))
        })
        .collect()
}

pub fn assess_simulators(
    sims: &[Simulator],
    sessions: &Sessions,
    policy: &Policy,
    now: SystemTime,
) -> Vec<SimulatorFinding> {
    let busy = sessions
        .sessions
        .iter()
        .any(|s| matches!(s.state, SessionState::Running | SessionState::NeedsInput));
    // A session whose state is unreadable may be the one using the simulator.
    let incomplete = !sessions.problems.is_empty()
        || sessions
            .sessions
            .iter()
            .any(|s| matches!(s.state, SessionState::Unknown(_)));
    sims.iter()
        .map(|sim| {
            let allowed = policy
                .allow_simulator
                .iter()
                .any(|a| *a == sim.udid || *a == sim.name);
            let age = sim.booted_at.and_then(|t| now.duration_since(t).ok());
            let threshold = policy.simulator_threshold;
            let decision = match age {
                _ if allowed => Decision::new(Verdict::Keep, Rule::Allowlist, "in allow.simulator"),
                None => Decision::new(Verdict::Keep, Rule::BootTimeUnknown, "boot time unknown"),
                Some(a) if a <= threshold => Decision::new(
                    Verdict::Keep,
                    Rule::SimulatorRecent,
                    format!(
                        "booted {} ≤ {}",
                        format_duration(a),
                        format_duration(threshold)
                    ),
                ),
                Some(_) if incomplete => Decision::new(
                    Verdict::Keep,
                    Rule::SourcesIncomplete,
                    "a session's state could not be read; it may be using the simulator",
                ),
                Some(_) if busy => Decision::new(
                    Verdict::Keep,
                    Rule::SessionActive,
                    "a session is working or waiting and may be using it",
                ),
                Some(a) => Decision::new(
                    Verdict::Reap,
                    Rule::SimulatorStale,
                    format!(
                        "booted {} > {} and no session is active",
                        format_duration(a),
                        format_duration(threshold)
                    ),
                ),
            };
            SimulatorFinding {
                simulator: sim.clone(),
                judged: Judged {
                    ownership: Ownership::default(),
                    decision,
                    last_activity: None,
                },
            }
        })
        .collect()
}

/// Booted simulators with their boot times, or `None` when `simctl` is not
/// available (not macOS, or no Xcode).
pub fn list_booted(procs: &[(String, String, SystemTime)]) -> Option<Vec<Simulator>> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let mut cmd = std::process::Command::new("xcrun");
    cmd.args(["simctl", "list", "-j", "devices"]);
    let out = output_with_timeout(&mut cmd, SIMCTL_TIMEOUT).filter(|o| o.status.success())?;
    let booted = parse_booted(&String::from_utf8_lossy(&out.stdout)).ok()?;
    let udids: Vec<String> = booted.iter().map(|(u, _)| u.clone()).collect();
    let times = boot_times(&udids, procs);
    Some(
        booted
            .into_iter()
            .map(|(udid, name)| Simulator {
                booted_at: times.get(&udid).copied(),
                udid,
                name,
            })
            .collect(),
    )
}

pub fn shutdown(udid: &str) -> Result<(), String> {
    let mut cmd = std::process::Command::new("xcrun");
    cmd.args(["simctl", "shutdown", udid]);
    match output_with_timeout(&mut cmd, SIMCTL_TIMEOUT) {
        Some(o) if o.status.success() => Ok(()),
        Some(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        None => Err("simctl shutdown did not finish in time".into()),
    }
}
