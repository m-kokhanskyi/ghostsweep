//! End to end: the settings the real binary reads and writes, in a fake home.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};

use ghostsweep::config::{Config, Mode};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ghostsweep");

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// The binary in a fake home, limited to this test's own child processes and
/// with docker left alone: a pass must never act on the real machine.
fn command(home: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(BIN);
    c.args(args)
        .args(["--only-under", &std::process::id().to_string()])
        .arg("--no-docker")
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".state"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR");
    c
}

fn ghostsweep(home: &Path, args: &[&str]) -> Output {
    command(home, args).output().unwrap()
}

/// One archived desktop session, `local_<id>` with the CLI session `cli-<id>`.
fn archived_session(home: &Path, id: &str, cwd: &Path) {
    let dir = match cfg!(target_os = "macos") {
        true => home.join("Library/Application Support/Claude"),
        false => home.join(".config/Claude"),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let record = serde_json::json!({
        "sessionId": format!("local_{id}"), "cliSessionId": format!("cli-{id}"), "cwd": cwd,
        "isArchived": true, "createdAt": now - 7_200_000, "lastActivityAt": now - 3_600_000,
    });
    write(
        &dir.join(format!("claude-code-sessions/acct/org/local_{id}.json")),
        &record.to_string(),
    );
    fs::create_dir_all(home.join(".claude/sessions")).unwrap();
    fs::create_dir_all(home.join(".claude/projects")).unwrap();
}

fn spawn_marked(id: &str) -> Child {
    let child = Command::new(BIN)
        .args(["__sleep", "30"])
        .env("CLAUDE_CODE_HOST_SESSION_ID", format!("local_{id}"))
        .env("CLAUDE_CODE_SESSION_ID", format!("cli-{id}"))
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    child
}

/// Tests share one process, so a pass in one would see the children of another.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn default_config(home: &Path) -> PathBuf {
    home.join(".config/ghostsweep/config.toml")
}

#[test]
fn enable_refuses_a_config_with_which_every_pass_would_fail() {
    for key in [
        "idle_threshold",
        "hang_after",
        "interval",
        "disk_threshold",
        "archived_disk_threshold",
        "simulator_threshold",
        "worktree_threshold",
    ] {
        let home = TempDir::new().unwrap();
        let path = default_config(home.path());
        let body = format!("{key} = \"1w\"\n");
        write(&path, &body);

        let out = ghostsweep(home.path(), &["enable"]);

        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{key}: {err}");
        assert!(
            err.contains(key) && err.contains(path.to_str().unwrap()),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
        assert!(Config::load(&path).is_err(), "{key}");
        assert!(Config::add_allow(&path, "process", "node").is_err());
    }
}

#[test]
fn switching_the_mode_keeps_the_comment_after_it() {
    let home = TempDir::new().unwrap();
    let path = default_config(home.path());
    let body = "mode = \"dry-run\"   # \"dry-run\" | \"auto\"\nidle_threshold = \"24h\" # keep\n";
    write(&path, body);

    assert!(ghostsweep(home.path(), &["enable"]).status.success());

    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        body.replacen("\"dry-run\"", "\"auto\"", 1)
    );
}

#[test]
fn installing_turns_cleaning_on_unless_the_config_names_a_mode() {
    let dir = TempDir::new().unwrap();
    let new = dir.path().join("new/config.toml");
    assert_eq!(Config::enable_unless_set(&new).unwrap().mode, Mode::Auto);
    assert_eq!(Config::load(&new).unwrap().mode, Mode::Auto);

    let path = dir.path().join("config.toml");
    fs::write(&path, "# mine\n[allow]\navd = [\"daily\"]\n").unwrap();
    let config = Config::enable_unless_set(&path).unwrap();
    assert_eq!(config.mode, Mode::Auto);
    assert_eq!(config.allow.avd, ["daily"]);
    assert!(fs::read_to_string(&path).unwrap().contains("# mine"));

    for body in ["mode = \"dry-run\"\n", "mode=\"auto\" # mine\n"] {
        fs::write(&path, body).unwrap();
        Config::enable_unless_set(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
    }

    let broken = "interval = \"1w\"\n";
    fs::write(&path, broken).unwrap();
    assert!(Config::enable_unless_set(&path).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), broken);
}

#[test]
fn an_exception_can_be_added_to_allow_in_any_form() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.toml");
    for body in [
        "allow = { avd = [\"a\"] }\n",
        "allow.avd = [\"a\"]\n",
        "[allow]\navd = [\"a\"]\n",
    ] {
        fs::write(&path, body).unwrap();
        assert!(Config::add_allow(&path, "process", "node").unwrap());
        assert!(Config::add_allow(&path, "avd", "b").unwrap());
        let allow = Config::load(&path).unwrap().allow;
        assert_eq!(allow.process, ["node"], "{body}");
        assert_eq!(allow.avd, ["a", "b"], "{body}");
    }
    for body in ["allow = 5\n", "allow = { process = 5 }\n"] {
        fs::write(&path, body).unwrap();
        let e = Config::add_allow(&path, "process", "node").unwrap_err();
        let e = e.to_string();
        assert!(e.contains("allow") && e.contains("config.toml"), "{e}");
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
    }
}

#[test]
fn a_config_is_replaced_in_one_step_with_its_link_and_permissions_kept() {
    let dir = TempDir::new().unwrap();
    let real = dir.path().join("dotfiles/dot files é.toml");
    write(&real, "# mine\n");
    fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
    let path = dir.path().join("config.toml");
    std::os::unix::fs::symlink("dotfiles/dot files é.toml", &path).unwrap();
    // Whoever has the old file open still reads all of it.
    let mut open = fs::File::open(&real).unwrap();

    Config::set_mode(&path, Mode::Auto).unwrap();

    let mut seen = String::new();
    std::io::Read::read_to_string(&mut open, &mut seen).unwrap();
    assert_eq!(seen, "# mine\n");
    assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
    let body = fs::read_to_string(&real).unwrap();
    assert!(body.contains("auto") && body.contains("# mine"), "{body}");
    let mode = fs::metadata(&real).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let left = fs::read_dir(real.parent().unwrap()).unwrap().count();
    assert_eq!(left, 1, "no temporary file stays");

    // A link to a file that is not there yet creates that file.
    fs::remove_file(&real).unwrap();
    Config::set_mode(&path, Mode::Auto).unwrap();
    assert!(fs::symlink_metadata(&path).unwrap().is_symlink() && real.exists());

    fs::set_permissions(&real, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(Config::set_mode(&path, Mode::DryRun).is_err());
}

#[test]
fn the_hooks_background_run_uses_the_same_config() {
    let _serial = serial();
    let home = TempDir::new().unwrap();
    let h = home.path();
    archived_session(h, "hook", Path::new("/tmp"));
    write(&default_config(h), "mode = \"dry-run\"\nnotify = false\n");
    write(
        &h.join("my \"own\" $x.toml"),
        "mode = \"auto\"\nnotify = false\n",
    );
    let mut child = spawn_marked("hook");

    // A relative path, as someone would type it.
    let args = ["hook", "session-end", "--config", "my \"own\" $x.toml"];
    let mut hook = command(h, &args).stdin(Stdio::piped()).spawn().unwrap();
    let mut stdin = hook.stdin.take().unwrap();
    std::io::Write::write_all(&mut stdin, b"{\"session_id\":\"cli-hook\"}").unwrap();
    drop(stdin);
    assert!(hook.wait().unwrap().success());

    let log = h.join(".state/ghostsweep/log.jsonl");
    let mut seen = String::new();
    for _ in 0..100 {
        seen = fs::read_to_string(&log).unwrap_or_default();
        if seen.contains("\"mode\"") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    child.kill().ok();
    child.wait().ok();
    assert!(seen.contains("\"mode\":\"auto\""), "{seen}");
}

#[test]
fn a_teardown_script_that_the_main_checkout_does_not_know_is_skipped_and_logged() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, wt) = (base.path().join("repo"), base.path().join("wt"));
    let git = |args: &[&str]| {
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let mut c = Command::new("git");
        let out = c.arg("-C").arg(&main).args(who).args(args).output();
        assert!(out.unwrap().status.success(), "git {args:?}");
    };
    write(
        &main.join(".ghostsweep.toml"),
        "teardown = \"sh bin/down\"\n",
    );
    write(&main.join("bin/down"), "touch known\n");
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    git(&["worktree", "add", "-q", wt.to_str().unwrap()]);
    let home = TempDir::new().unwrap();
    let h = home.path();
    archived_session(h, "down", &wt.canonicalize().unwrap());
    write(&default_config(h), "mode = \"auto\"\nnotify = false\n");
    let trusted = ghostsweep(h, &["trust", main.to_str().unwrap()]);
    assert!(trusted.status.success());
    let pass = || {
        let mut child = spawn_marked("down");
        let out = ghostsweep(h, &["run"]);
        child.kill().ok();
        child.wait().ok();
        out.status.code()
    };

    write(&wt.join("bin/down"), "touch unknown\n");
    assert_eq!(pass(), Some(2), "a skipped teardown is reported");
    assert!(!wt.join("unknown").exists());
    let log = ghostsweep(h, &["log", "--all"]);
    let log = String::from_utf8_lossy(&log.stdout).to_string();
    assert!(
        log.contains("the teardown uses bin/down, and the main checkout never had this version"),
        "{log}"
    );

    write(&wt.join("bin/down"), "touch known\n");
    pass();
    assert!(wt.join("known").exists());
}

/// `disable` must work where only the file itself may be written.
#[test]
fn a_config_in_a_directory_that_cannot_be_written_is_still_changed() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("conf/config.toml");
    write(&path, "# mine\nmode = \"auto\"\n");
    let allow = |mode| {
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o555);
    let changed = Config::set_mode(&path, Mode::DryRun);
    allow(0o755);
    changed.unwrap();
    let body = fs::read_to_string(&path).unwrap();
    assert!(
        body.contains("dry-run") && body.contains("# mine"),
        "{body}"
    );
}

#[test]
fn the_size_of_the_trash_is_read_and_a_wrong_one_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.toml");
    let limit = |text: &str| {
        fs::write(&path, format!("trash_limit = \"{text}\"\n")).unwrap();
        Config::load(&path).and_then(|c| c.trash_limit())
    };
    assert_eq!(limit("10GB").unwrap(), 10_000_000_000);
    assert_eq!(limit("1.5 tb").unwrap(), 1_500_000_000_000);
    assert_eq!(limit("0B").unwrap(), 0);
    for wrong in ["10", "ten GB", "-1GB", "5 cats", ""] {
        assert!(limit(wrong).is_err(), "{wrong}");
    }
    fs::write(&path, "# mine\n[allow]\navd = [\"a\"]\n").unwrap();
    Config::set(&path, "trash_for", "12h").unwrap();
    assert!(Config::set(&path, "trash_for", "soon").is_err());
    let config = Config::load(&path).unwrap();
    assert_eq!(config.trash_for().unwrap().as_secs(), 12 * 3600);
    assert_eq!(config.allow.avd, ["a"]);
}

#[test]
fn a_branch_on_the_server_goes_only_when_a_person_wrote_so() {
    let home = TempDir::new().unwrap();
    let path = home.path().join("config.toml");
    let reap = |body: &str| {
        write(&path, body);
        let reap = Config::load(&path).unwrap().branches();
        (reap.local, reap.on_server)
    };
    assert_eq!(reap(""), (true, false));
    assert_eq!(reap("reap_remote_branches = true\n"), (true, true));
    let off = "reap_branches = false\nreap_remote_branches = true\n";
    assert_eq!(reap(off), (false, false));
}
