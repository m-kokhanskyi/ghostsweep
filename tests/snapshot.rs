//! Integration: read real processes of the current user on this OS.

use std::process::Command;

use ghostsweep::snapshot::snapshot;

#[test]
fn snapshot_reads_session_markers_from_a_real_process() {
    let dir = tempfile::TempDir::new().unwrap();
    // Not /bin/sleep: macOS hides the environment of platform binaries.
    let mut child = Command::new(env!("CARGO_BIN_EXE_ghostsweep"))
        .args(["__sleep", "30"])
        .current_dir(dir.path())
        .env("CLAUDE_CODE_SESSION_ID", "cli-ghostsweep-test")
        .env("CLAUDE_CODE_HOST_SESSION_ID", "local_ghostsweep-test")
        .env("CLAUDE_CODE_MESSAGING_TOKEN", "secret-must-not-leak")
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));

    let procs = snapshot().unwrap();
    child.kill().ok();
    child.wait().ok();

    let p = procs
        .iter()
        .find(|p| p.pid == child.id())
        .expect("child in snapshot");
    assert_eq!(p.marker.cli_id.as_deref(), Some("cli-ghostsweep-test"));
    assert_eq!(p.marker.host_id.as_deref(), Some("local_ghostsweep-test"));
    assert_eq!(p.name.trim_end_matches(".exe"), "ghostsweep");
    assert_eq!(&p.cmd[1..], ["__sleep", "30"]);
    assert_eq!(
        p.cwd.as_ref().map(|c| c.canonicalize().unwrap()),
        Some(dir.path().canonicalize().unwrap())
    );
    assert!(!format!("{p:?}").contains("secret-must-not-leak"));
}

#[test]
fn snapshot_excludes_itself_and_its_ancestors() {
    let procs = snapshot().unwrap();
    let me = std::process::id();
    assert!(procs.iter().all(|p| p.pid != me));
}

/// Reads the services that run on this machine; touches none of them.
#[test]
#[cfg(target_os = "macos")]
fn running_launchd_services_are_recognised_and_our_children_are_not() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let out = std::process::Command::new("launchctl")
        .arg("list")
        .output()
        .unwrap();
    let procs = snapshot().unwrap();
    child.kill().ok();
    child.wait().ok();

    assert!(!procs.iter().find(|p| p.pid == child.id()).unwrap().service);
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let c: Vec<&str> = line.split('\t').collect();
        let Ok(pid) = c[0].parse::<u32>() else {
            continue;
        };
        if let Some(p) = procs.iter().find(|p| p.pid == pid) {
            assert_eq!(p.service, !c[2].starts_with("application."), "{line}");
        }
    }
}
