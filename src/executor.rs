//! Stop processes safely: exact PIDs only, start time re-checked before every signal.

use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
}

/// The OS operations the executor needs. Real and fake implementations.
pub trait Control {
    /// Start time of a live process, or `None` if it no longer exists.
    fn start_time(&mut self, pid: u32) -> Option<SystemTime>;
    fn signal(&mut self, pid: u32, sig: Signal) -> bool;
    /// Ask the Android emulator `pid` to shut down (`adb -s emulator-<port> emu
    /// kill`). False when it was not asked, also because the port is not its own.
    fn emu_kill(&mut self, pid: u32, port: u16) -> bool;
    fn sleep(&mut self, d: Duration);
}

/// A process to stop, as it was when it was assessed.
#[derive(Debug, Clone)]
pub struct Target {
    pub pid: u32,
    pub started: SystemTime,
    pub emulator_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Gone before any signal (exited on its own, or with its parent).
    AlreadyGone,
    /// The PID now belongs to another process; nothing was sent.
    PidReused,
    EmulatorStopped,
    Terminated,
    Killed,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct Timing {
    pub emulator_wait: Duration,
    pub grace: Duration,
    pub poll: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            emulator_wait: Duration::from_secs(15),
            grace: Duration::from_secs(10),
            poll: Duration::from_millis(250),
        }
    }
}

/// Stop every target: emulators through adb first, then SIGTERM, then SIGKILL
/// after the grace period. A signal goes only to a PID whose start time still
/// matches the assessed one.
pub fn reap_processes(
    targets: &[Target],
    ctl: &mut dyn Control,
    timing: &Timing,
) -> Vec<(u32, Outcome)> {
    let mut outcome: Vec<Option<Outcome>> = vec![None; targets.len()];
    let same = |ctl: &mut dyn Control, t: &Target| ctl.start_time(t.pid) == Some(t.started);

    // Settle what cannot or must not be signalled.
    for (i, t) in targets.iter().enumerate() {
        match ctl.start_time(t.pid) {
            None => outcome[i] = Some(Outcome::AlreadyGone),
            Some(st) if st != t.started => outcome[i] = Some(Outcome::PidReused),
            Some(_) => {}
        }
    }

    // Emulators: ask them to shut down cleanly.
    let mut asked = Vec::new();
    for (i, t) in targets.iter().enumerate() {
        if outcome[i].is_none()
            && let Some(port) = t.emulator_port
            && ctl.emu_kill(t.pid, port)
        {
            asked.push(i);
        }
    }
    if !asked.is_empty() {
        wait_until(ctl, timing.emulator_wait, timing.poll, |ctl| {
            asked.iter().all(|&i| !same(ctl, &targets[i]))
        });
        for i in asked {
            if !same(ctl, &targets[i]) {
                outcome[i] = Some(Outcome::EmulatorStopped);
            }
        }
    }

    // SIGTERM everything still pending.
    let mut termed = Vec::new();
    for (i, t) in targets.iter().enumerate() {
        if outcome[i].is_none() {
            if same(ctl, t) {
                if ctl.signal(t.pid, Signal::Term) {
                    termed.push(i);
                } else {
                    outcome[i] = Some(Outcome::Failed("SIGTERM was refused".into()));
                }
            } else {
                outcome[i] = Some(Outcome::AlreadyGone);
            }
        }
    }
    if termed.is_empty() {
        return finish(targets, outcome);
    }
    wait_until(ctl, timing.grace, timing.poll, |ctl| {
        termed.iter().all(|&i| !same(ctl, &targets[i]))
    });

    // SIGKILL what ignored SIGTERM.
    let mut killed = Vec::new();
    for i in termed {
        let t = &targets[i];
        if !same(ctl, t) {
            outcome[i] = Some(Outcome::Terminated);
        } else if ctl.signal(t.pid, Signal::Kill) {
            killed.push(i);
        } else {
            outcome[i] = Some(Outcome::Failed("SIGKILL was refused".into()));
        }
    }
    if !killed.is_empty() {
        wait_until(ctl, timing.grace, timing.poll, |ctl| {
            killed.iter().all(|&i| !same(ctl, &targets[i]))
        });
    }
    for i in killed {
        outcome[i] = Some(if same(ctl, &targets[i]) {
            Outcome::Failed("still alive after SIGKILL".into())
        } else {
            Outcome::Killed
        });
    }
    finish(targets, outcome)
}

fn wait_until(
    ctl: &mut dyn Control,
    max: Duration,
    poll: Duration,
    mut done: impl FnMut(&mut dyn Control) -> bool,
) {
    let mut waited = Duration::ZERO;
    while !done(ctl) && waited < max {
        ctl.sleep(poll);
        waited += poll;
    }
}

fn finish(targets: &[Target], outcome: Vec<Option<Outcome>>) -> Vec<(u32, Outcome)> {
    targets
        .iter()
        .zip(outcome)
        .map(|(t, o)| {
            (
                t.pid,
                o.unwrap_or_else(|| Outcome::Failed("not handled".into())),
            )
        })
        .collect()
}

/// The real OS, through sysinfo (signals on Unix, TerminateProcess on Windows).
pub struct SysControl {
    sys: sysinfo::System,
    adb: Option<std::path::PathBuf>,
}

impl SysControl {
    pub fn new() -> anyhow::Result<Self> {
        Ok(SysControl {
            sys: sysinfo::System::new_with_specifics(sysinfo::RefreshKind::nothing())?,
            adb: find_adb(),
        })
    }

    fn refresh(&mut self, pid: u32) -> Option<&sysinfo::Process> {
        let pid = sysinfo::Pid::from_u32(pid);
        self.sys.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[pid]),
            true,
            sysinfo::ProcessRefreshKind::nothing(),
        );
        self.sys.process(pid)
    }
}

impl Control for SysControl {
    fn start_time(&mut self, pid: u32) -> Option<SystemTime> {
        // A zombie has exited; it only waits for its parent to reap it.
        let p = self.refresh(pid)?;
        if p.status() == sysinfo::ProcessStatus::Zombie {
            return None;
        }
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(p.start_time()))
    }

    fn signal(&mut self, pid: u32, sig: Signal) -> bool {
        let Some(p) = self.refresh(pid) else {
            return false;
        };
        let s = match sig {
            Signal::Term => sysinfo::Signal::Term,
            Signal::Kill => sysinfo::Signal::Kill,
        };
        // Windows has no SIGTERM: fall back to a forced stop.
        p.kill_with(s).unwrap_or_else(|| p.kill())
    }

    fn emu_kill(&mut self, pid: u32, port: u16) -> bool {
        let Some(adb) = &self.adb else { return false };
        // The port is what the command line asked for. If it was taken, the
        // emulator that has it is another one.
        if !listens_on(pid, port) {
            return false;
        }
        let mut cmd = std::process::Command::new(adb);
        cmd.args(["-s", &format!("emulator-{port}"), "emu", "kill"]);
        crate::os::output_with_timeout(&mut cmd, ADB_TIMEOUT).is_some_and(|o| o.status.success())
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// Whether process `pid` listens on TCP `port`; false when `lsof` cannot tell
/// (Windows has none).
fn listens_on(pid: u32, port: u16) -> bool {
    let mut cmd = std::process::Command::new("lsof");
    cmd.args(["-nP", "-a", "-t", "-sTCP:LISTEN", "-p", &pid.to_string()])
        .arg(format!("-iTCP:{port}"));
    crate::os::output_with_timeout(&mut cmd, ADB_TIMEOUT)
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == pid.to_string())
}

/// A hung emulator can leave adb waiting forever.
pub const ADB_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether the emulator on `port` answers `getprop sys.boot_completed` with 1 in time.
pub fn emulator_responds(adb: &std::path::Path, port: u16) -> bool {
    let mut cmd = std::process::Command::new(adb);
    cmd.args([
        "-s",
        &format!("emulator-{port}"),
        "shell",
        "getprop",
        "sys.boot_completed",
    ]);
    crate::os::output_with_timeout(&mut cmd, ADB_TIMEOUT)
        .is_some_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "1")
}

/// `adb` from PATH, `$ANDROID_HOME`/`$ANDROID_SDK_ROOT`, or the default SDK location.
pub fn find_adb() -> Option<std::path::PathBuf> {
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    let from_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(exe));
    let from_sdk = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|d| std::path::PathBuf::from(d).join("platform-tools").join(exe));
    let default = crate::os::home_dir().map(|h| {
        let sdk = if cfg!(target_os = "macos") {
            "Library/Android/sdk"
        } else {
            "Android/Sdk"
        };
        h.join(sdk).join("platform-tools").join(exe)
    });
    from_path
        .chain(from_sdk)
        .chain(default)
        .find(|p| p.is_file())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_the_emulator_that_has_the_port_is_asked_to_shut_down() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let (adb, asked) = (dir.path().join("adb"), dir.path().join("asked"));
        std::fs::write(
            &adb,
            format!("#!/bin/sh\necho $@ >> '{}'\n", asked.display()),
        )
        .unwrap();
        std::fs::set_permissions(&adb, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut ctl = SysControl::new().unwrap();
        ctl.adb = Some(adb);
        // This process has the port; the other one only names it.
        let console = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = console.local_addr().unwrap().port();
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();

        let refused = !ctl.emu_kill(other.id(), port);
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(refused && !asked.exists());

        assert!(ctl.emu_kill(std::process::id(), port));
        let sent = std::fs::read_to_string(&asked).unwrap();
        assert_eq!(sent.trim(), format!("-s emulator-{port} emu kill"));
    }
}
