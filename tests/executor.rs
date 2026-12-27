use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ghostsweep::executor::{Control, Outcome, Signal, Target, Timing, reap_processes};

#[derive(Clone, Copy, PartialEq)]
enum Behaviour {
    ExitsOnTerm,
    IgnoresTerm,
    ExitsOnEmuKill,
}

struct Fake {
    procs: HashMap<u32, (SystemTime, Behaviour)>,
    calls: Vec<String>,
    emu_ok: bool,
    slept: Duration,
    /// Another process gets this PID while the executor waits.
    reused: Option<u32>,
}

impl Fake {
    fn new(procs: &[(u32, u64, Behaviour)]) -> Self {
        Fake {
            procs: procs.iter().map(|&(pid, t, b)| (pid, (at(t), b))).collect(),
            calls: Vec::new(),
            emu_ok: true,
            slept: Duration::ZERO,
            reused: None,
        }
    }
}

impl Control for Fake {
    fn start_time(&mut self, pid: u32) -> Option<SystemTime> {
        self.procs.get(&pid).map(|p| p.0)
    }
    fn signal(&mut self, pid: u32, sig: Signal) -> bool {
        self.calls.push(format!("{sig:?} {pid}"));
        let Some(&(_, b)) = self.procs.get(&pid) else {
            return false;
        };
        if sig == Signal::Kill || b == Behaviour::ExitsOnTerm {
            self.procs.remove(&pid);
        }
        true
    }
    fn emu_kill(&mut self, _pid: u32, port: u16) -> bool {
        self.calls.push(format!("emu-kill {port}"));
        if self.emu_ok {
            self.procs.retain(|_, p| p.1 != Behaviour::ExitsOnEmuKill);
        }
        self.emu_ok
    }
    fn sleep(&mut self, d: Duration) {
        self.slept += d;
        if let Some(p) = self.reused.and_then(|pid| self.procs.get_mut(&pid)) {
            p.0 = at(999);
        }
    }
}

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

fn target(pid: u32, started: u64) -> Target {
    Target {
        pid,
        started: at(started),
        emulator_port: None,
    }
}

fn outcome(r: &[(u32, Outcome)], pid: u32) -> Outcome {
    r.iter().find(|(p, _)| *p == pid).unwrap().1.clone()
}

#[test]
fn polite_process_gets_term_only() {
    let mut ctl = Fake::new(&[(10, 100, Behaviour::ExitsOnTerm)]);

    let r = reap_processes(&[target(10, 100)], &mut ctl, &Timing::default());

    assert_eq!(outcome(&r, 10), Outcome::Terminated);
    assert_eq!(ctl.calls, ["Term 10"]);
}

#[test]
fn stubborn_process_gets_kill_after_grace() {
    let mut ctl = Fake::new(&[(10, 100, Behaviour::IgnoresTerm)]);

    let r = reap_processes(&[target(10, 100)], &mut ctl, &Timing::default());

    assert_eq!(outcome(&r, 10), Outcome::Killed);
    assert_eq!(ctl.calls, ["Term 10", "Kill 10"]);
    assert!(
        ctl.slept >= Duration::from_secs(10),
        "waited the grace period: {:?}",
        ctl.slept
    );
}

#[test]
fn reused_pid_receives_no_signal() {
    let mut ctl = Fake::new(&[(10, 999, Behaviour::ExitsOnTerm)]);

    let r = reap_processes(&[target(10, 100)], &mut ctl, &Timing::default());

    assert_eq!(outcome(&r, 10), Outcome::PidReused);
    assert!(ctl.calls.is_empty());
}

#[test]
fn already_gone_process_receives_no_signal() {
    let mut ctl = Fake::new(&[]);

    let r = reap_processes(&[target(10, 100)], &mut ctl, &Timing::default());

    assert_eq!(outcome(&r, 10), Outcome::AlreadyGone);
    assert!(ctl.calls.is_empty());
}

#[test]
fn emulator_is_stopped_through_adb_first() {
    let mut ctl = Fake::new(&[(20, 100, Behaviour::ExitsOnEmuKill)]);
    let t = Target {
        emulator_port: Some(5580),
        ..target(20, 100)
    };

    let r = reap_processes(&[t], &mut ctl, &Timing::default());

    assert_eq!(outcome(&r, 20), Outcome::EmulatorStopped);
    assert_eq!(ctl.calls, ["emu-kill 5580"]);
}

#[test]
fn emulator_falls_back_to_signals_when_adb_fails() {
    let mut ctl = Fake::new(&[(20, 100, Behaviour::ExitsOnTerm)]);
    ctl.emu_ok = false;
    let t = Target {
        emulator_port: Some(5580),
        ..target(20, 100)
    };

    let r = reap_processes(&[t], &mut ctl, &Timing::default());

    assert_eq!(outcome(&r, 20), Outcome::Terminated);
    assert_eq!(ctl.calls, ["emu-kill 5580", "Term 20"]);
}

#[test]
fn a_pid_reused_while_waiting_receives_no_further_signal() {
    // Taken over while the emulator is given time to shut down.
    let mut ctl = Fake::new(&[
        (20, 100, Behaviour::ExitsOnTerm),
        (10, 100, Behaviour::ExitsOnTerm),
    ]);
    ctl.reused = Some(10);
    let emulator = Target {
        emulator_port: Some(5580),
        ..target(20, 100)
    };
    let r = reap_processes(&[emulator, target(10, 100)], &mut ctl, &Timing::default());
    assert_eq!(outcome(&r, 10), Outcome::AlreadyGone);
    assert_eq!(ctl.calls, ["emu-kill 5580", "Term 20"]);

    // Taken over in the grace period after SIGTERM.
    let mut ctl = Fake::new(&[(10, 100, Behaviour::IgnoresTerm)]);
    ctl.reused = Some(10);
    let r = reap_processes(&[target(10, 100)], &mut ctl, &Timing::default());
    assert_eq!(outcome(&r, 10), Outcome::Terminated);
    assert_eq!(ctl.calls, ["Term 10"]);
}
