//! A real compose project with the claude.session label, stopped by `run`.
//! Skipped when docker is not available. Confined to its own project by the
//! hidden --compose-prefix flag, so it never sees the machine's other stacks.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ghostsweep");
const IMAGE: &str = "node:24-alpine";

fn docker_ok() -> bool {
    Command::new("docker")
        .args(["info"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn running(project: &str) -> usize {
    let out = Command::new("docker")
        .args([
            "ps",
            "-q",
            "--filter",
            &format!("label=com.docker.compose.project={project}"),
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .count()
}

/// Brings the project down whatever the test outcome.
struct Down(String, std::path::PathBuf);

impl Drop for Down {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["compose", "-p", &self.0, "-f"])
            .arg(&self.1)
            .args(["down", "-t", "1", "-v"])
            .output();
    }
}

fn real_docker_config() -> std::path::PathBuf {
    std::env::var_os("DOCKER_CONFIG")
        .map(Into::into)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".docker")
        })
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

#[test]
fn labelled_stack_of_an_archived_session_is_brought_down() {
    if !docker_ok() {
        eprintln!("docker not available; skipped");
        return;
    }
    let project = format!("cjtest-{}", std::process::id());
    let dir = TempDir::new().unwrap();
    let compose = dir.path().join("compose.yaml");
    write(
        &compose,
        &format!(
            "services:\n  app:\n    image: {IMAGE}\n    command: [\"sleep\", \"300\"]\n    labels:\n      claude.session: local_dock\n    volumes: [\"data:/data\"]\nvolumes: {{data: {{}}}}\n"
        ),
    );
    let _down = Down(project.clone(), compose.clone());
    let up = Command::new("docker")
        .args(["compose", "-p", &project, "-f"])
        .arg(&compose)
        .args(["up", "-d"])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "{}",
        String::from_utf8_lossy(&up.stderr)
    );
    assert_eq!(running(&project), 1);

    let home = TempDir::new().unwrap();
    let h = home.path();
    let rec = serde_json::json!({"sessionId": "local_dock", "cliSessionId": "cli-dock", "cwd": "/tmp",
                                 "isArchived": true, "createdAt": now_ms() - 7_200_000,
                                 "lastActivityAt": now_ms() - 3_600_000});
    let desktop = if cfg!(target_os = "macos") {
        h.join("Library/Application Support/Claude/claude-code-sessions/acct/org")
    } else {
        h.join(".config/Claude/claude-code-sessions/acct/org")
    };
    write(&desktop.join("local_dock.json"), &rec.to_string());
    fs::create_dir_all(h.join(".claude/sessions")).unwrap();
    fs::create_dir_all(h.join(".claude/projects")).unwrap();
    write(
        &h.join(".config/ghostsweep/config.toml"),
        "mode = \"auto\"\nnotify = false\n",
    );

    // A pass can be started from any directory: this `.env` makes compose fail.
    write(&h.join("elsewhere/.env"), "NOT A VARIABLE '\n");
    let out = Command::new(BIN)
        .current_dir(h.join("elsewhere"))
        .args([
            "run",
            "--only-under",
            &std::process::id().to_string(),
            "--compose-prefix",
            &project,
        ])
        .env("HOME", h)
        .env("XDG_CONFIG_HOME", h.join(".config"))
        .env("XDG_STATE_HOME", h.join(".state"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        // The fake HOME hides ~/.docker, where `docker compose` (a CLI plugin) and contexts live.
        .env("DOCKER_CONFIG", real_docker_config())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&project), "{stdout}");
    assert!(stdout.contains("1 compose stacks"), "{stdout}");
    assert_eq!(
        running(&project),
        0,
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let volume = Command::new("docker")
        .args(["volume", "inspect", &format!("{project}_data")])
        .output()
        .unwrap();
    assert!(volume.status.success(), "its volume is never removed");
}
