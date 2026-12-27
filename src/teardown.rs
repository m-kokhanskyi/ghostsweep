//! Run a trusted project teardown command in a checkout, with a time limit.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::executor::{Control, Signal};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeardownResult {
    Ok,
    Failed { code: Option<i32>, output: String },
    TimedOut,
    CouldNotStart(String),
}

/// A teardown that was started and whose end no pass has seen.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Started {
    pub worktree: PathBuf,
    pub pid: u32,
    pub started: SystemTime,
}

/// The teardowns that run now, kept in a file: a pass that is killed leaves
/// its teardown running, and the next one must not start it again beside it.
/// Passes that act hold the pass lock, so there is one writer.
pub struct Running {
    path: Option<PathBuf>,
    pub list: Vec<Started>,
}

impl Running {
    /// What `path` records, without the teardowns that have ended.
    /// `start_time` tells when a live process started.
    pub fn load(
        path: Option<PathBuf>,
        start_time: &mut dyn FnMut(u32) -> Option<SystemTime>,
    ) -> Running {
        let mut list: Vec<Started> = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|body| serde_json::from_slice(&body).ok())
            .unwrap_or_default();
        // Signals to 0 and 1 go to many processes, and a damaged file may name
        // them; both count as started in 1970 where the OS does not tell.
        list.retain(|t| {
            t.pid > 1 && t.started > SystemTime::UNIX_EPOCH && start_time(t.pid) == Some(t.started)
        });
        Running { path, list }
    }

    /// End the teardowns that run longer than `limit`: the pass that would have
    /// done it is gone. Returns them.
    pub fn end_overdue(&mut self, limit: Duration, ctl: &mut dyn Control) -> Vec<Started> {
        let overdue = |t: &Started| t.started.elapsed().is_ok_and(|age| age > limit);
        let (ended, list) = self.list.drain(..).partition(overdue);
        self.list = list;
        for t in &ended {
            // Still the same process: its PID may be another's since `load`.
            if ctl.start_time(t.pid) == Some(t.started) {
                // What it started is found through it, so before it ends.
                #[cfg(windows)]
                let _ = std::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &t.pid.to_string()])
                    .output();
                ctl.signal(t.pid, Signal::Kill);
                #[cfg(unix)]
                kill_group(t.pid);
            }
        }
        if !ended.is_empty() {
            self.save();
        }
        ended
    }

    pub fn add(&mut self, t: Started) {
        self.list.push(t);
        self.save();
    }

    pub fn remove(&mut self, worktree: &Path) {
        self.list.retain(|t| t.worktree != worktree);
        self.save();
    }

    fn save(&self) {
        if let Some(path) = &self.path
            && let Ok(body) = serde_json::to_string(&self.list)
        {
            let _ = crate::config::replace_file(path, &body);
        }
    }
}

#[cfg(unix)]
fn shell(command: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", command]);
    cmd
}

/// `cmd` takes what is between the outer quotes as it is. An ordinary argument
/// would get a `\` before every quote in it.
#[cfg(not(unix))]
fn shell(command: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new("cmd");
    #[cfg(windows)]
    std::os::windows::process::CommandExt::raw_arg(&mut cmd, format!("/S /C \"{command}\""));
    cmd
}

/// Run `command` through the shell in `cwd`; `started` is told its PID. When it
/// exits or times out the whole group is killed, so the command's
/// children do not outlive it.
pub fn run_teardown(
    command: &str,
    cwd: &Path,
    timeout: Duration,
    started: &mut dyn FnMut(u32),
) -> TeardownResult {
    use std::io::Read;
    use std::process::Stdio;

    let mut cmd = shell(command);
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return TeardownResult::CouldNotStart(e.to_string()),
    };
    let group = Group::of(&child);
    started(child.id());
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let readers = [
        child
            .stdout
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    .map(|mut r| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = r.read_to_string(&mut buf);
            let _ = tx.send(buf);
        });
    })
    .count();
    drop(tx);

    let begun = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if begun.elapsed() >= timeout => break None,
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                return TeardownResult::Failed {
                    code: None,
                    output: e.to_string(),
                };
            }
        }
    };
    let Some(status) = status else {
        group.kill();
        let _ = child.kill();
        let _ = child.wait();
        return TeardownResult::TimedOut;
    };
    // Whatever the command left running in its group goes too, so it cannot
    // hold the pipes open; output from anything that escaped is not awaited.
    group.kill();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let output: String = (0..readers)
        .map_while(|_| {
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .ok()
        })
        .collect();
    if status.success() {
        TeardownResult::Ok
    } else {
        TeardownResult::Failed {
            code: status.code(),
            output: tail(&output, 20),
        }
    }
}

/// A teardown command with everything it starts.
#[cfg(unix)]
struct Group(u32);

#[cfg(unix)]
impl Group {
    fn of(shell: &std::process::Child) -> Group {
        Group(shell.id())
    }

    fn kill(&self) {
        kill_group(self.0);
    }
}

/// SIGKILL the command's process group (its id is the shell's PID). Once the
/// shell is reaped the id could in theory be reused, but PIDs are handed out
/// in sequence, so that would need a full wrap-around within milliseconds.
#[cfg(unix)]
fn kill_group(shell: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-KILL", &format!("-{shell}")])
        .stderr(std::process::Stdio::null()) // the group is usually gone already
        .status();
}

#[cfg(windows)]
use job::Group;

/// Windows has no process groups that can be ended, but it has jobs: whatever a
/// process of a job starts belongs to it too.
#[cfg(windows)]
mod job {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
    }

    /// A teardown command with everything it starts; `None` if Windows refused.
    /// The job ends nothing when it is closed: a pass that is killed leaves its
    /// teardown running, as on other systems.
    pub struct Group(Option<OwnedHandle>);

    impl Group {
        pub fn of(shell: &std::process::Child) -> Group {
            // SAFETY: no attributes and no name; the handle is owned from here on.
            let job = unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                (!job.is_null()).then(|| OwnedHandle::from_raw_handle(job))
            };
            // SAFETY: both handles are open.
            Group(job.filter(|job| unsafe {
                AssignProcessToJobObject(job.as_raw_handle(), shell.as_raw_handle()) != 0
            }))
        }

        pub fn kill(&self) {
            if let Some(job) = &self.0 {
                // SAFETY: the handle is open. Only the teardown was put in this job.
                unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
            }
        }
    }
}

/// The last `n` non-empty lines, trimmed.
fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn run(command: &str, dir: &tempfile::TempDir, timeout: Duration) -> TeardownResult {
        run_teardown(command, dir.path(), timeout, &mut |_| {})
    }

    #[test]
    fn a_teardown_counts_as_running_while_exactly_its_process_lives() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("teardowns.json");
        let at = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let load = |start: Option<SystemTime>| {
            Running::load(Some(file.clone()), &mut |pid| start.filter(|_| pid == 7)).list
        };
        assert!(load(Some(at(5))).is_empty(), "no file yet");
        let one = Started {
            worktree: "/wt".into(),
            pid: 7,
            started: at(5),
        };
        let mut running = Running::load(Some(file.clone()), &mut |_| None);
        running.add(one.clone());

        assert_eq!(load(Some(at(5))), [one]);
        assert!(load(None).is_empty(), "it has ended");
        assert!(load(Some(at(6))).is_empty(), "the PID was reused");

        running.remove(Path::new("/wt"));
        assert!(load(Some(at(5))).is_empty());
    }

    #[test]
    fn runs_in_the_checkout() {
        let dir = tempfile::TempDir::new().unwrap();
        let r = run("touch torn-down", &dir, Duration::from_secs(10));
        assert_eq!(r, TeardownResult::Ok);
        assert!(dir.path().join("torn-down").exists());
    }

    #[test]
    fn reports_failure_with_output_tail() {
        let dir = tempfile::TempDir::new().unwrap();
        let r = run("echo boom >&2; exit 3", &dir, Duration::from_secs(10));
        assert_eq!(
            r,
            TeardownResult::Failed {
                code: Some(3),
                output: "boom".into()
            }
        );
    }

    #[test]
    fn a_background_child_holding_the_output_does_not_hang_the_pass() {
        let dir = tempfile::TempDir::new().unwrap();
        let start = std::time::Instant::now();
        let r = run("sleep 30 & echo done", &dir, Duration::from_secs(10));
        assert_eq!(r, TeardownResult::Ok);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn is_stopped_at_the_time_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let start = std::time::Instant::now();
        let r = run("sleep 30", &dir, Duration::from_millis(500));
        assert_eq!(r, TeardownResult::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn quotes_in_the_command_reach_the_shell_as_they_are() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("a b")).unwrap();
        std::fs::write(dir.path().join("a b/stop.cmd"), "@echo %~1> out\r\n@exit 3").unwrap();
        let command = r#""a b\stop.cmd" "c d""#;
        let result = run_teardown(command, dir.path(), Duration::from_secs(20), &mut |_| {});
        let TeardownResult::Failed { code, output } = result else {
            panic!("exit code lost");
        };
        assert_eq!(code, Some(3), "{output}");
        let out = std::fs::read_to_string(dir.path().join("out")).unwrap();
        assert_eq!(out.trim(), "c d");
    }

    #[test]
    fn what_a_teardown_started_ends_with_it_when_its_time_is_up() {
        let dir = tempfile::TempDir::new().unwrap();
        // Writes a line about every second (`ping` waits that long) for a minute.
        let script = "@for /L %%i in (1,1,60) do @(echo x>> beats & ping -n 2 127.0.0.1 >nul)";
        std::fs::write(dir.path().join("slow.cmd"), script).unwrap();
        let command = "cmd /C slow.cmd";
        let result = run_teardown(command, dir.path(), Duration::from_secs(5), &mut |_| {});
        assert!(matches!(result, TeardownResult::TimedOut));
        let beats = || std::fs::read(dir.path().join("beats")).unwrap().len();
        std::thread::sleep(Duration::from_secs(1));
        let then = beats();
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(beats(), then, "it still runs");
    }

    #[test]
    fn what_a_finished_teardown_left_running_ends_too() {
        let dir = tempfile::TempDir::new().unwrap();
        let script = "@for /L %%i in (1,1,60) do @(echo x>> beats & ping -n 2 127.0.0.1 >nul)";
        std::fs::write(dir.path().join("server.cmd"), script).unwrap();
        // Ends after about two seconds; the server would go on.
        let command = "start /B cmd /C server.cmd & ping -n 3 127.0.0.1 >nul";
        let result = run_teardown(command, dir.path(), Duration::from_secs(60), &mut |_| {});
        assert_eq!(result, TeardownResult::Ok);
        let beats = || std::fs::read(dir.path().join("beats")).unwrap().len();
        std::thread::sleep(Duration::from_secs(1));
        let then = beats();
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(beats(), then, "the server still runs");
    }
}
