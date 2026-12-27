//! Capture the current user's processes with only the data ghostsweep needs.
//!
//! The environment of agent processes holds tokens. Only the two session-id
//! variables and the path in `CLAUDE_CONFIG_DIR` are copied out, and launchd's service name is looked at; the rest
//! is dropped right here and never stored.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System, UpdateKind};

use crate::assess::{Marker, Proc};
use crate::claude::claude_dir;
use crate::os::output_with_timeout;

const CLI_VAR: &str = "CLAUDE_CODE_SESSION_ID=";
const HOST_VAR: &str = "CLAUDE_CODE_HOST_SESSION_ID=";
const CONFIG_DIR_VAR: &str = "CLAUDE_CONFIG_DIR=";

/// The variables that tie a process to a session. Ghostsweep drops them from
/// its own environment, so what it starts (an adb server woken by a probe, a
/// teardown's children, docker) is never claimed for the session it ran in.
pub const MARKER_VARS: [&str; 2] = ["CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_HOST_SESSION_ID"];

/// Set by launchd in what it starts, and inherited from there.
const LAUNCHD_VAR: &str = "XPC_SERVICE_NAME=";

/// A launchd label of a real service. Applications opened from the Dock have
/// labels too, and what runs in no service has `0`.
fn is_service_label(label: &str) -> bool {
    !label.is_empty() && label != "0" && !label.starts_with("application.")
}

/// PIDs in the output of `launchctl list`: `<pid or -> <status> <label>`.
fn launchd_services(list: &str) -> HashSet<u32> {
    list.lines()
        .filter_map(|l| {
            let mut columns = l.split('\t');
            let pid = columns.next()?.parse().ok()?;
            is_service_label(columns.nth(1)?).then_some(pid)
        })
        .collect()
}

/// Whether `/proc/<pid>/cgroup` puts the process directly in a systemd service.
/// Terminals and login sessions are scopes.
fn in_systemd_service(cgroup: &str) -> bool {
    cgroup.lines().any(|l| l.ends_with(".service"))
}

/// Tells services apart from processes that lost their parent.
enum Services {
    Launchd(HashSet<u32>),
    Systemd,
    /// The service manager did not answer: any orphan may be a service.
    Unknown,
    /// No service has the parent that an orphan has.
    None,
}

impl Services {
    fn load() -> Services {
        if cfg!(target_os = "macos") {
            let mut cmd = std::process::Command::new("/bin/launchctl");
            cmd.arg("list");
            match output_with_timeout(&mut cmd, Duration::from_secs(5)) {
                Some(o) if o.status.success() => {
                    Services::Launchd(launchd_services(&String::from_utf8_lossy(&o.stdout)))
                }
                _ => Services::Unknown,
            }
        } else if cfg!(target_os = "linux") {
            Services::Systemd
        } else {
            Services::None
        }
    }

    /// The list alone misses services of other launchd domains, and the
    /// environment alone those run by a system binary (`/bin/bash script`),
    /// which hides it. So either is enough.
    fn contains(&self, pid: u32, launchd_label: Option<&str>) -> bool {
        match self {
            Services::Launchd(pids) => {
                pids.contains(&pid) || launchd_label.is_some_and(is_service_label)
            }
            Services::Systemd => std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
                .is_ok_and(|c| in_systemd_service(&c)),
            Services::Unknown => true,
            Services::None => false,
        }
    }
}

/// Windows starts one for each console program, with the environment of that
/// program, and it ends with it.
fn is_console_host(name: &str) -> bool {
    ["conhost.exe", "openconsole.exe"].contains(&name.to_lowercase().as_str())
}

/// `systemd --user` takes over what lost its parent in a desktop session, as
/// pid 1 does elsewhere. What it started itself is a service.
fn is_user_manager(p: &sysinfo::Process, my_uid: &sysinfo::Uid) -> bool {
    cfg!(target_os = "linux") && p.name() == "systemd" && p.user_id() == Some(my_uid)
}

/// Every process of the current user, except this process and its ancestors.
pub fn snapshot() -> anyhow::Result<Vec<Proc>> {
    Ok(snapshot_and_ancestors()?.0)
}

/// [`snapshot`], and the working dirs of this process's ancestors: they are
/// never judged, but the shell that runs ghostsweep does work somewhere.
pub fn snapshot_and_ancestors() -> anyhow::Result<(Vec<Proc>, Vec<PathBuf>)> {
    let mut sys = System::new_with_specifics(RefreshKind::nothing())?;
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_cwd(UpdateKind::Always)
            .with_environ(UpdateKind::Always)
            .with_user(UpdateKind::Always)
            .with_memory()
            .with_exe(UpdateKind::Always),
    );
    let me = sysinfo::get_current_pid().map_err(|e| anyhow::anyhow!(e))?;
    let processes = sys.processes();
    let my_uid = processes
        .get(&me)
        .and_then(|p| p.user_id())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("cannot determine the current user id"))?;

    let mut skip: HashSet<Pid> = HashSet::new();
    let mut cur = Some(me);
    while let Some(pid) = cur {
        if !skip.insert(pid) {
            break;
        }
        cur = processes.get(&pid).and_then(|p| p.parent());
    }

    let services = Services::load();
    let procs = processes
        .values()
        .filter(|p| !skip.contains(&p.pid()))
        .filter(|p| p.thread_kind().is_none())
        .filter(|p| p.pid().as_u32() > 1)
        .filter(|p| p.user_id() == Some(&my_uid))
        .filter(|p| !is_console_host(&p.name().to_string_lossy()))
        .map(|p| {
            let mut marker = Marker::default();
            let mut launchd_label = None;
            let mut config_dir = None;
            for var in p.environ() {
                let Some(var) = var.to_str() else { continue };
                if let Some(v) = var.strip_prefix(CLI_VAR) {
                    marker.cli_id = Some(v.to_string());
                } else if let Some(v) = var.strip_prefix(HOST_VAR) {
                    marker.host_id = Some(v.to_string());
                } else if let Some(v) = var.strip_prefix(LAUNCHD_VAR) {
                    launchd_label = Some(v);
                } else if let Some(v) = var.strip_prefix(CONFIG_DIR_VAR) {
                    config_dir = Some(PathBuf::from(v));
                }
            }
            marker.config_dir = claude_dir(config_dir);
            Proc {
                pid: p.pid().as_u32(),
                ppid: p.parent().map(|pp| match processes.get(&pp) {
                    Some(parent) if is_user_manager(parent, &my_uid) => 1,
                    _ => pp.as_u32(),
                }),
                started: UNIX_EPOCH + Duration::from_secs(p.start_time()),
                name: p.name().to_string_lossy().into_owned(),
                cmd: sanitize_cmd(
                    p.cmd()
                        .iter()
                        .map(|a| a.to_string_lossy().into_owned())
                        .collect(),
                ),
                cwd: p.cwd().map(|c| c.to_path_buf()),
                exe: p.exe().map(|e| e.to_path_buf()),
                marker,
                memory: p.memory(),
                service: services.contains(p.pid().as_u32(), launchd_label),
            }
        })
        .collect();
    let ancestors = skip
        .iter()
        .filter(|pid| **pid != me)
        .filter_map(|pid| processes.get(pid)?.cwd().map(PathBuf::from))
        .collect();
    Ok((procs, ancestors))
}

/// True if a process with this PID exists.
pub fn pid_alive(pid: u32) -> bool {
    let mut sys = match System::new_with_specifics(RefreshKind::nothing()) {
        Ok(s) => s,
        Err(_) => return true, // cannot tell: assume alive, which is the safe side
    };
    let pid = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    sys.process(pid).is_some()
}

/// Drop everything from the first `UPPER_CASE=value` argument on, and the
/// variables right before it whose names say that they are some
/// (`npm_config_x=…`, `__CFBundleIdentifier=…`). `make profile=mine CC=clang` keeps
/// its `profile`: an exception in the config may name it.
///
/// Processes that rewrite their title (node's `process.title`) can expose their
/// environment through argv on macOS, and the environment holds tokens.
pub fn sanitize_cmd(mut cmd: Vec<String>) -> Vec<String> {
    let name = |a: &String| {
        let (k, _) = a.split_once('=')?;
        let first = k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
        let rest = k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        (first && rest).then(|| k.to_string())
    };
    let upper = |a: &String| name(a).is_some_and(|k| !k.contains(|c: char| c.is_ascii_lowercase()));
    let known = |a: &String| name(a).is_some_and(|k| k.starts_with("npm_") || k.starts_with('_'));
    if let Some(i) = cmd.iter().position(upper) {
        let before = cmd[..i].iter().rev().take_while(|a| known(a));
        cmd.truncate(i - before.count());
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::{in_systemd_service, launchd_services, sanitize_cmd};

    #[test]
    fn running_services_are_told_from_applications_and_stopped_jobs() {
        let list = "PID\tStatus\tLabel\n811\t-15\tcom.example.bridge\n\
                    -\t0\tcom.example.stopped\n900\t0\tapplication.com.example.app.1.2\n";
        assert_eq!(launchd_services(list), [811].into());
    }

    #[test]
    fn systemd_services_are_told_from_terminals() {
        let user = "0::/user.slice/user-1000.slice/user@1000.service/app.slice";
        assert!(in_systemd_service(&format!("{user}/bridge.service\n")));
        assert!(!in_systemd_service(&format!("{user}/vte-spawn-1.scope\n")));
        assert!(!in_systemd_service(
            "0::/user.slice/user-1000.slice/session-3.scope\n"
        ));
    }

    #[test]
    fn env_leaked_into_argv_is_cut_off() {
        // `ng serve` rewrites its title; on macOS the environment then shows up in argv.
        let raw = [
            "ng",
            "serve",
            "--port",
            "28286",
            "(web)",
            "SHELL=/bin/zsh",
            "CLAUDE_CODE_MESSAGING_TOKEN=abc",
        ];
        let cmd = sanitize_cmd(raw.iter().map(|s| s.to_string()).collect());
        assert_eq!(cmd, ["ng", "serve", "--port", "28286", "(web)"]);
    }

    #[test]
    fn a_leaked_environment_is_dropped_with_the_lower_case_names_it_begins_with() {
        let raw = [
            "node",
            "a.js",
            "npm_config_x=1",
            "__CFBundleIdentifier=y",
            "TOKEN=z",
        ];
        let cmd = sanitize_cmd(raw.iter().map(|s| s.to_string()).collect());
        assert_eq!(cmd, ["node", "a.js"]);

        let raw = ["make", "dev", "profile=mine", "CC=clang"];
        let cmd = sanitize_cmd(raw.iter().map(|s| s.to_string()).collect());
        assert_eq!(
            cmd,
            ["make", "dev", "profile=mine"],
            "an argument, not a leak"
        );
    }

    #[test]
    fn ordinary_arguments_with_equals_are_kept() {
        let raw = [
            "node",
            "--max-old-space-size=4096",
            "server.js",
            "--port=3000",
        ];
        let cmd = sanitize_cmd(raw.iter().map(|s| s.to_string()).collect());
        assert_eq!(cmd, raw);
    }
}
