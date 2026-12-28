//! End to end: the real binary against a fake home and real child processes.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ghostsweep");

fn desktop_dir(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Claude/claude-code-sessions/acct/org")
    } else {
        home.join(".config/Claude/claude-code-sessions/acct/org")
    }
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn spawn_marked(host: &str, cli: &str) -> Child {
    let child = Command::new(BIN)
        .args(["__sleep", "30"])
        .env("CLAUDE_CODE_HOST_SESSION_ID", host)
        .env("CLAUDE_CODE_SESSION_ID", cli)
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    child
}

/// Tests in this file share one process, so a pass in one test would see the
/// other tests' children as processes of vanished sessions. Run them one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run the binary in a fake home, limited to this test's own child processes
/// and with docker left alone: a pass must never act on the real machine.
fn ghostsweep(home: &Path, args: &[&str]) -> Output {
    let pid = std::process::id().to_string();
    Command::new(BIN)
        .args(args)
        .args(["--only-under", &pid, "--no-docker"])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".state"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        // As when run from an agent's shell: what ghostsweep starts must not inherit this.
        .env("CLAUDE_CODE_SESSION_ID", "cli-outer")
        .output()
        .unwrap()
}

fn reap_lines(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains("REAP"))
        .map(String::from)
        .collect()
}

#[test]
fn dry_run_reaps_only_the_archived_sessions_process() {
    let _serial = serial();
    let home = TempDir::new().unwrap();
    let h = home.path();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let rec = |id: &str, cli: &str, archived: bool| {
        serde_json::json!({"sessionId": id, "cliSessionId": cli, "cwd": "/tmp", "isArchived": archived,
                           "createdAt": now_ms - 3_600_000, "lastActivityAt": now_ms}).to_string()
    };
    write(
        &desktop_dir(h).join("local_dead.json"),
        &rec("local_dead", "cli-dead", true),
    );
    write(
        &desktop_dir(h).join("local_live.json"),
        &rec("local_live", "cli-live", false),
    );
    // The test process stands in for the live session's `claude` process.
    let me = std::process::id();
    write(
        &h.join(format!(".claude/sessions/{me}.json")),
        &serde_json::json!({"pid": me, "sessionId": "cli-live", "hostSessionId": "local_live", "status": "busy"})
            .to_string(),
    );
    fs::create_dir_all(h.join(".claude/projects")).unwrap();

    let mut dead = spawn_marked("local_dead", "cli-dead");
    let mut live = spawn_marked("local_live", "cli-live");
    let out = ghostsweep(h, &["run"]);
    for c in [&mut dead, &mut live] {
        c.kill().ok();
        c.wait().ok();
    }

    let reaps = reap_lines(&out);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        reaps.iter().any(|l| l.contains(&dead.id().to_string())),
        "{reaps:?}"
    );
    assert!(
        !reaps.iter().any(|l| l.contains(&live.id().to_string())),
        "{reaps:?}"
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("dry-run"));
    // One log line per decision, also in dry-run; what was kept only with --all.
    let log = |args: &[&str]| String::from_utf8_lossy(&ghostsweep(h, args).stdout).to_string();
    let short = log(&["log", "--since", "1h"]);
    assert!(
        short.contains(&format!("would reap pid {}", dead.id())) && !short.contains("keep pid"),
        "{short}"
    );
    let log = log(&["log", "--since", "1h", "--all"]);
    assert!(
        log.contains(&format!("would reap pid {}", dead.id())),
        "{log}"
    );
    assert!(log.contains(&format!("keep pid {}", live.id())), "{log}");
}

#[test]
fn wrong_home_reaps_nothing_and_exits_2() {
    let _serial = serial();
    let home = TempDir::new().unwrap(); // no Claude data at all
    let mut orphan = spawn_marked("local_x", "cli-x");

    let out = ghostsweep(home.path(), &["run", "--dry-run"]);
    orphan.kill().ok();
    orphan.wait().ok();

    assert_eq!(out.status.code(), Some(2));
    assert!(reap_lines(&out).is_empty(), "{:?}", reap_lines(&out));
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// A fake home where one archived desktop session `local_<id>` works in `cwd`.
/// Tests share one process, so each uses its own id.
fn home_with_archived_session(id: &str, cwd: &Path) -> TempDir {
    let home = TempDir::new().unwrap();
    let h = home.path();
    let rec = serde_json::json!({"sessionId": format!("local_{id}"), "cliSessionId": format!("cli-{id}"), "cwd": cwd,
                                 "isArchived": true, "createdAt": now_ms() - 7_200_000,
                                 "lastActivityAt": now_ms() - 3_600_000});
    write(
        &desktop_dir(h).join(format!("local_{id}.json")),
        &rec.to_string(),
    );
    fs::create_dir_all(h.join(".claude/sessions")).unwrap();
    fs::create_dir_all(h.join(".claude/projects")).unwrap();
    write(
        &h.join(".config/ghostsweep/config.toml"),
        "mode = \"auto\"\nnotify = false\n",
    );
    home
}

fn wait_gone(child: &mut Child) -> bool {
    for _ in 0..50 {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    false
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A repo with a teardown that leaves a marker file, and a linked worktree.
fn repo_with_teardown(base: &Path) -> (PathBuf, PathBuf) {
    let main = base.join("repo");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    fs::write(
        main.join(".ghostsweep.toml"),
        "teardown = \"env > torn-down\"\n",
    )
    .unwrap();
    fs::write(main.join(".gitignore"), "torn-down\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "init"]);
    let wt = base.join("wt");
    git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    (main.canonicalize().unwrap(), wt.canonicalize().unwrap())
}

#[test]
fn auto_run_stops_the_dead_sessions_process_and_logs_it() {
    let _serial = serial();
    let home = home_with_archived_session("auto", Path::new("/tmp"));
    let mut dead = spawn_marked("local_auto", "cli-auto");

    let out = ghostsweep(home.path(), &["run"]);
    let gone = wait_gone(&mut dead);
    if !gone {
        dead.kill().ok();
    }

    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(gone, "the archived session's process was stopped");
    let log = ghostsweep(home.path(), &["log", "--since", "1h"]);
    let text = String::from_utf8_lossy(&log.stdout);
    assert!(
        text.contains(&format!("pid {}", dead.id())) && text.contains("terminated"),
        "{text}"
    );
}

#[test]
fn trusted_teardown_runs_in_the_worktree_untrusted_does_not() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, wt) = repo_with_teardown(base.path());
    let home = home_with_archived_session("td", &wt);

    // Untrusted: the process is still stopped, the teardown does not run.
    let mut p1 = spawn_marked("local_td", "cli-td");
    let untrusted = ghostsweep(home.path(), &["run"]);
    assert!(wait_gone(&mut p1));
    assert_eq!(
        untrusted.status.code(),
        Some(2),
        "a skipped teardown is reported by exit code 2"
    );
    assert!(
        !wt.join("torn-down").exists(),
        "untrusted teardown must not run"
    );

    // Trusted: the teardown runs first.
    let t = ghostsweep(home.path(), &["trust", main.to_str().unwrap()]);
    assert!(t.status.success(), "{}", String::from_utf8_lossy(&t.stderr));
    // Never in the main checkout, though its session is dead as well.
    add_session(home.path(), "tdmain", &main, true);
    let mut p2 = spawn_marked("local_td", "cli-td");
    let mut p3 = spawn_marked("local_tdmain", "cli-tdmain");
    ghostsweep(home.path(), &["run"]);
    assert!(wait_gone(&mut p2) && wait_gone(&mut p3));
    assert!(!main.join("torn-down").exists(), "the main checkout");
    let env =
        fs::read_to_string(wt.join("torn-down")).expect("trusted teardown ran in the worktree");
    assert!(
        !env.contains("CLAUDE_CODE_SESSION_ID"),
        "the teardown must not inherit the session marker"
    );
}

#[test]
fn deleted_build_output_can_be_brought_back_and_then_stays() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (_main, wt) = repo_with_teardown(base.path());
    let home = home_with_archived_session("undo", &wt);
    let config = home.path().join(".config/ghostsweep/config.toml");
    write(
        &config,
        "mode = \"auto\"\nnotify = false\narchived_disk_threshold = \"1m\"\n",
    );
    write(&wt.join(".gitignore"), "target/\n");
    write(&wt.join("target/out"), "built");
    let run = |args: &[&str]| {
        let out = ghostsweep(home.path(), args);
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    };

    let pass = run(&["run"]);
    assert!(pass.contains("moved to the trash for 1d"), "{pass}");
    assert!(!wt.join("target").exists());
    let list = run(&["trash"]);
    assert!(
        list.contains("target") && list.contains("kept for"),
        "{list}"
    );

    let back = run(&["restore", wt.to_str().unwrap()]);
    assert!(back.contains("restored"), "{back}");
    let pass = run(&["run"]);
    assert_eq!(
        fs::read_to_string(wt.join("target/out")).unwrap(),
        "built",
        "{pass}"
    );
    assert!(run(&["restore", "77"]).contains("nothing in the trash"));

    // `trash_for = "0h"` deletes at once.
    fs::remove_dir_all(home.path().join(".state/ghostsweep/trash")).unwrap();
    write(
        &config,
        "mode = \"auto\"\nnotify = false\narchived_disk_threshold = \"1m\"\ntrash_for = \"0h\"\n",
    );
    let pass = run(&["run"]);
    assert!(pass.contains("freed"), "{pass}");
    assert!(!wt.join("target").exists());
    assert!(run(&["trash"]).contains("empty"));
}

/// Make every file below `dir` look last changed `days` ago.
fn age(dir: &Path, days: u64) {
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
    for entry in fs::read_dir(dir).unwrap().flatten() {
        match entry.file_type().unwrap().is_dir() {
            true => age(&entry.path(), days),
            false => fs::File::open(entry.path())
                .unwrap()
                .set_modified(then)
                .unwrap(),
        }
    }
}

#[test]
fn a_worktree_nobody_used_for_a_month_goes_to_the_trash_and_comes_back() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, _) = repo_with_teardown(base.path());
    let [old, new] = ["old", "new"].map(|n| main.join(".claude/worktrees").join(n));
    for wt in [&old, &new] {
        git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        write(&wt.join(".gitignore"), "target/\n");
        write(&wt.join("target/out"), "built");
        write(&wt.join("notes.txt"), "not committed");
    }
    for (name, days) in [("old", 31), ("new", 29)] {
        age(&main.join(".claude/worktrees").join(name), days);
        age(&main.join(".git/worktrees").join(name), days);
    }
    let home = home_with_archived_session("month", &main);
    let run = |args: &[&str]| {
        let out = ghostsweep(home.path(), args);
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    };

    let status = run(&["status"]);
    assert!(status.contains("whole worktrees"), "{status}");
    let pass = run(&["run"]);
    assert!(pass.contains("2 build dirs, 1 worktrees"), "{pass}");
    assert!(!old.exists(), "{pass}");
    assert!(new.join("notes.txt").exists() && !new.join("target").exists());

    // The next pass leaves it in the trash, and the worktree is whole again after.
    run(&["run"]);
    let cleaned = run(&["cleaned"]);
    assert!(cleaned.contains("old"), "{cleaned}");
    let back = run(&["restore", old.to_str().unwrap()]);
    assert!(back.contains("restored"), "{back}");
    for file in ["notes.txt", "target/out", ".ghostsweep.toml"] {
        assert!(old.join(file).exists(), "{file}: {back}");
    }
    git(&old, &["status"]);
    let pass = run(&["run"]);
    assert!(old.join("target/out").exists(), "{pass}");

    // Switched off, it stays.
    age(&new, 60);
    age(&main.join(".git/worktrees/new"), 60);
    write(
        &home.path().join(".config/ghostsweep/config.toml"),
        "mode = \"auto\"\nnotify = false\nreap_worktrees = false\n",
    );
    run(&["run"]);
    assert!(new.exists());
}

#[test]
fn a_worktree_whose_files_change_while_the_pass_looks_stays() {
    let _serial = serial();
    // Build output alone is due after 5 days, the whole worktree after 31.
    for (days, due) in [(5, "target/out"), (31, "notes.txt")] {
        let base = TempDir::new().unwrap();
        let (main, _) = repo_with_teardown(base.path());
        let wt = main.join(".claude/worktrees/agent-1");
        git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        write(&wt.join(".gitignore"), "target/\n");
        write(&wt.join("notes.txt"), "x");
        write(&wt.join(due), "x");
        let home = home_with_archived_session("agent", &main);
        let h = home.path();
        // Asked after the files were looked at for the first time.
        let git = real_git();
        let body = format!(
            "case \"$*\" in *check-ignore*|*symbolic-ref*) [ -e {0} ] || {{ touch {0}; \
             touch {1}; }};; esac; exec {git} \"$@\"",
            h.join("touched").display(),
            wt.join("notes.txt").display(),
        );
        let path = shim(h, "git", &body);
        age(&wt, days);
        age(&main.join(".git/worktrees/agent-1"), days);
        let run = ghostsweep_with(h, &["run", "--no-docker"], &path)
            .stdout(std::process::Stdio::piped())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&run.stdout).into_owned();
        assert!(h.join("touched").exists() && out.contains("REAP"), "{out}");
        assert!(wt.join(due).exists(), "{days}: {out}");
    }
}

#[test]
fn without_a_trash_a_worktree_is_deleted_at_once_and_its_branch_stays() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, _) = repo_with_teardown(base.path());
    let wt = main.join(".claude/worktrees/agent-1");
    git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    age(&wt, 31);
    age(&main.join(".git/worktrees/agent-1"), 31);
    let home = home_with_archived_session("gone", &main);
    write(
        &home.path().join(".config/ghostsweep/config.toml"),
        "mode = \"auto\"\nnotify = false\ntrash_for = \"0h\"\n",
    );
    let out = ghostsweep(home.path(), &["run"]);
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!wt.exists() && out.contains("freed"), "{out}");
    let out = ghostsweep(home.path(), &["trash"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("empty"));
    // Free again, so git has forgotten the worktree.
    git(&main, &["checkout", "-q", "agent-1"]);
}

#[test]
fn docker_that_does_not_answer_keeps_a_worktree_and_one_that_is_off_does_not() {
    let _serial = serial();
    let off = "echo 'Cannot connect to the Docker daemon at unix:///x' >&2; exit 1";
    let hides = "case $1 in ps) echo abc;; *) exit 1;; esac";
    for (docker, stays) in [(hides, true), (off, false)] {
        let base = TempDir::new().unwrap();
        let (main, _) = repo_with_teardown(base.path());
        let wt = main.join(".claude/worktrees/agent-1");
        git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        age(&wt, 31);
        age(&main.join(".git/worktrees/agent-1"), 31);
        let home = home_with_archived_session("dock", &main);
        let path = shim(home.path(), "docker", docker);
        ghostsweep_with(home.path(), &["run"], &path)
            .status()
            .unwrap();
        assert_eq!(wt.exists(), stays, "{docker}");
    }
}

/// With a real QEMU where there is one; skipped elsewhere.
#[test]
fn a_virtual_machine_of_an_archived_session_is_stopped_and_one_of_a_person_stays() {
    let _serial = serial();
    let work = TempDir::new().unwrap();
    let vm = |marked: bool| {
        let mut cmd = Command::new("qemu-system-aarch64");
        cmd.args(["-name", "dev-vm", "-M", "virt", "-display", "none"])
            .args(["-monitor", "none", "-serial", "none"])
            .current_dir(work.path())
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CLAUDE_CODE_HOST_SESSION_ID");
        if marked {
            cmd.env("CLAUDE_CODE_HOST_SESSION_ID", "local_vm");
        }
        cmd.spawn()
    };
    let Ok(mut of_session) = vm(true) else {
        eprintln!("skipped: no qemu-system-aarch64");
        return;
    };
    let mut of_person = vm(false).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let home = home_with_archived_session("vm", Path::new("/tmp"));

    let out = ghostsweep(home.path(), &["run"]);

    let stopped = wait_gone(&mut of_session);
    let kept = of_person.try_wait().unwrap().is_none();
    for c in [&mut of_session, &mut of_person] {
        c.kill().ok();
        c.wait().ok();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(stopped && kept, "{text}");
    assert!(text.contains("virtual machine dev-vm"), "{text}");
    assert!(text.contains("Reaped 1 virtual machines"), "{text}");
}

#[test]
fn enable_and_disable_switch_the_mode() {
    let _serial = serial();
    let home = TempDir::new().unwrap();

    assert!(ghostsweep(home.path(), &["enable"]).status.success());
    let s = ghostsweep(home.path(), &["status"]);
    assert!(String::from_utf8_lossy(&s.stdout).contains("mode: auto"));

    assert!(ghostsweep(home.path(), &["disable"]).status.success());
    let s = ghostsweep(home.path(), &["status"]);
    assert!(String::from_utf8_lossy(&s.stdout).contains("mode: dry-run"));
}

#[test]
fn teardown_does_not_run_while_another_session_in_the_worktree_lives() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, wt) = repo_with_teardown(base.path());
    let home = home_with_archived_session("tdlive", &wt);
    let h = home.path();
    // A second, running session works in the same worktree; the test process is its agent.
    let rec = serde_json::json!({"sessionId": "local_wtlive", "cliSessionId": "cli-wtlive", "cwd": wt,
                                 "isArchived": false, "createdAt": now_ms() - 7_200_000,
                                 "lastActivityAt": now_ms()});
    write(&desktop_dir(h).join("local_wtlive.json"), &rec.to_string());
    let me = std::process::id();
    write(
        &h.join(format!(".claude/sessions/{me}.json")),
        &serde_json::json!({"pid": me, "sessionId": "cli-wtlive", "hostSessionId": "local_wtlive", "status": "busy"})
            .to_string(),
    );
    assert!(
        ghostsweep(h, &["trust", main.to_str().unwrap()])
            .status
            .success()
    );

    let mut dead = spawn_marked("local_tdlive", "cli-tdlive");
    ghostsweep(h, &["run"]);
    assert!(
        wait_gone(&mut dead),
        "the dead session's own process is still stopped"
    );
    assert!(
        !wt.join("torn-down").exists(),
        "teardown must not stop a live session's stack"
    );
}

#[test]
fn run_for_one_session_leaves_other_dead_sessions_alone() {
    let _serial = serial();
    let home = home_with_archived_session("one", Path::new("/tmp"));
    let h = home.path();
    let rec = serde_json::json!({"sessionId": "local_two", "cliSessionId": "cli-two", "cwd": "/tmp",
                                 "isArchived": true, "createdAt": now_ms() - 7_200_000,
                                 "lastActivityAt": now_ms() - 3_600_000});
    write(&desktop_dir(h).join("local_two.json"), &rec.to_string());
    let mut one = spawn_marked("local_one", "cli-one");
    let mut two = spawn_marked("local_two", "cli-two");

    // The hook passes the CLI session id.
    let out = ghostsweep(h, &["run", "--session", "cli-one"]);
    let one_gone = wait_gone(&mut one);
    let two_alive = two.try_wait().unwrap().is_none();
    two.kill().ok();
    two.wait().ok();

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(one_gone, "the named session's process was stopped");
    assert!(two_alive, "another dead session is left for the timer");
}

#[test]
fn session_end_hook_returns_at_once_and_cleans_up_in_the_background() {
    let _serial = serial();
    let home = home_with_archived_session("hook", Path::new("/tmp"));
    let mut p = spawn_marked("local_hook", "cli-hook");

    let start = std::time::Instant::now();
    let mut hook = Command::new(BIN)
        .args([
            "hook",
            "session-end",
            "--only-under",
            &std::process::id().to_string(),
            "--no-docker",
        ])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_STATE_HOME", home.path().join(".state"))
        .env_remove("XDG_DATA_HOME")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"cli-hook","hook_event_name":"SessionEnd","reason":"exit","cwd":"/tmp"}"#)
        .unwrap();
    let status = hook.wait().unwrap();

    assert!(status.success());
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "hook took {:?}",
        start.elapsed()
    );
    assert!(
        wait_gone(&mut p),
        "the background run stopped the session's process"
    );
}

/// Another session's record next to that of [`home_with_archived_session`].
fn add_session(home: &Path, id: &str, cwd: &Path, archived: bool) {
    let rec = serde_json::json!({"sessionId": format!("local_{id}"), "cliSessionId": format!("cli-{id}"),
                                 "cwd": cwd, "isArchived": archived, "createdAt": now_ms() - 9 * 3_600_000,
                                 "lastActivityAt": now_ms() - 2 * 3_600_000});
    write(
        &desktop_dir(home).join(format!("local_{id}.json")),
        &rec.to_string(),
    );
}

#[test]
fn a_session_that_wakes_during_a_teardown_keeps_its_worktree() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, wt) = repo_with_teardown(base.path());
    let wt2 = base.path().canonicalize().unwrap().join("wt2");
    git(&main, &["worktree", "add", "-q", wt2.to_str().unwrap()]);
    // Teardowns go by path; the first one takes a while.
    let toml = "teardown = \"touch started; sleep 3; touch torn-down\"\n";
    for dir in [&main, &wt, &wt2] {
        write(&dir.join(".ghostsweep.toml"), toml);
    }
    let home = home_with_archived_session("first", &wt);
    let h = home.path();
    add_session(h, "second", &wt2, true);
    assert!(
        ghostsweep(h, &["trust", main.to_str().unwrap()])
            .status
            .success()
    );
    let (mut p1, mut p2) = (
        spawn_marked("local_first", "cli-first"),
        spawn_marked("local_second", "cli-second"),
    );

    let (first, second) = if wt < wt2 { (&wt, &wt2) } else { (&wt2, &wt) };
    let id = if second == &wt2 { "second" } else { "first" };
    std::thread::scope(|s| {
        s.spawn(|| {
            for _ in 0..200 {
                if first.join("started").exists() {
                    return add_session(h, id, second, false);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });
        ghostsweep(h, &["run"]);
    });
    for p in [&mut p1, &mut p2] {
        p.kill().ok();
        p.wait().ok();
    }

    assert!(
        first.join("torn-down").exists(),
        "the dead one is torn down"
    );
    assert!(!second.join("started").exists(), "the reopened one is not");
}

#[test]
fn build_output_stays_while_the_shell_or_another_session_works_there() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (_, wt) = repo_with_teardown(base.path());
    write(&wt.join(".gitignore"), "target/\n");
    write(&wt.join("target/out"), "x");
    let home = home_with_archived_session("one", &wt);
    let h = home.path();
    add_session(h, "one", &wt, true);
    add_session(h, "two", &wt, true);

    // Another dead session's process, which a pass for this session does not stop.
    let session_two = || {
        let child = Command::new(BIN)
            .args(["__sleep", "30"])
            .current_dir(&wt)
            .env("CLAUDE_CODE_HOST_SESSION_ID", "local_two")
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        child
    };
    let mut other = session_two();
    for id in ["cli-one", "cli-two"] {
        let stays = id == "cli-one";
        ghostsweep(h, &["run", "--session", id]);
        if stays {
            assert!(
                wt.join("target").exists(),
                "a process of session two is there"
            );
        }
    }
    assert!(wait_gone(&mut other));

    // A shell in the worktree that runs the pass itself.
    write(&wt.join("target/out"), "x");
    let pid = std::process::id().to_string();
    let run = format!("{BIN} run --only-under {pid} --no-docker; true");
    Command::new("sh")
        .args(["-c", &run])
        .current_dir(&wt)
        .env("HOME", h)
        .env("XDG_CONFIG_HOME", h.join(".config"))
        .env("XDG_STATE_HOME", h.join(".state"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .output()
        .unwrap();
    assert!(wt.join("target").exists(), "the shell works there");

    let mut other = session_two();
    ghostsweep(h, &["run"]);
    assert!(wait_gone(&mut other));
    assert!(!wt.join("target").exists(), "it stopped who was there");
}

#[test]
fn a_waiting_pass_is_not_stopped_by_the_one_before_it() {
    let _serial = serial();
    let home = home_with_archived_session("pass", Path::new("/tmp"));
    let h = home.path();
    let mut victim = spawn_marked("local_pass", "cli-pass");
    let lock = h.join(".state/ghostsweep/pass.lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let held = fs::File::create(&lock).unwrap();
    held.lock().unwrap();
    let pid = std::process::id().to_string();
    // Started from the archived session's shell, waiting for the lock.
    let mut waiting = Command::new(BIN)
        .args(["run", "--only-under", &pid, "--no-docker"])
        .env("HOME", h)
        .env("XDG_CONFIG_HOME", h.join(".config"))
        .env("XDG_STATE_HOME", h.join(".state"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("CLAUDE_CODE_SESSION_ID", "cli-pass")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));

    let out = ghostsweep(h, &["status"]);
    drop(held);
    let status = waiting.wait().unwrap();

    assert_eq!(reap_lines(&out).len(), 1, "only the sleeping child is due");
    assert!(status.success());
    assert!(wait_gone(&mut victim));
}

/// A program that stands in for `name` on the PATH.
fn shim(dir: &Path, name: &str, script: &str) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("shims");
    write(&bin.join(name), &format!("#!/bin/sh\n{script}\n"));
    fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    let old = std::env::var_os("PATH").unwrap();
    std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old))).unwrap()
}

/// [`ghostsweep`] with its own PATH and working dir.
fn ghostsweep_with(home: &Path, args: &[&str], path: &std::ffi::OsStr) -> Command {
    let mut c = Command::new(BIN);
    c.args(args)
        .args(["--only-under", &std::process::id().to_string()])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".state"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("PATH", path)
        .stdout(std::process::Stdio::null());
    c
}

#[test]
fn a_session_reopened_while_the_pass_looks_keeps_its_process_and_build_output() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (_, wt) = repo_with_teardown(base.path());
    fs::remove_file(wt.join(".ghostsweep.toml")).unwrap();
    write(&wt.join(".gitignore"), "target/\n");
    write(&wt.join("target/out"), "x");
    let home = home_with_archived_session("woke", &wt);
    let h = home.path();
    add_session(h, "woke", &wt, true);
    let mut p = spawn_marked("local_woke", "cli-woke");
    // Looking for build output comes after the sessions were read.
    let git = String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout).unwrap();
    let slow = format!(
        "touch {}; sleep 0.5; exec {} \"$@\"",
        h.join("looking").display(),
        git.trim()
    );
    let path = shim(h, "git", &slow);

    let mut run = ghostsweep_with(h, &["run", "--no-docker"], &path)
        .spawn()
        .unwrap();
    while !h.join("looking").exists() && run.try_wait().unwrap().is_none() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    add_session(h, "woke", &wt, false);
    run.wait().unwrap();
    let alive = p.try_wait().unwrap().is_none();
    p.kill().ok();
    p.wait().ok();

    assert!(alive, "the process of a reopened session");
    assert!(
        wt.join("target").exists(),
        "the build output of a reopened session"
    );
}

#[test]
fn a_stack_started_anew_by_a_live_session_is_not_brought_down() {
    let _serial = serial();
    let home = home_with_archived_session("old", Path::new("/tmp"));
    let h = home.path();
    add_session(h, "new", Path::new("/tmp"), false);
    let inspect = |id: &str| {
        serde_json::json!([{"Name": "/fake-1", "Config": {"Labels": {
            "com.docker.compose.project": "cjfake",
            "claude.session": format!("local_{id}")}}}])
        .to_string()
    };
    // Not the real docker: `ps` and `inspect` answer from files, `down` leaves a mark.
    let d = h.display();
    let fake = format!(
        "case $1 in ps) echo c1;; inspect) cat {d}/now; cp {d}/next {d}/now;; *) echo \"$@\" >> {d}/down;; esac"
    );
    let path = shim(h, "docker", &fake);
    let silent = String::new();
    for (next, stopped) in [
        (inspect("new"), false),
        (silent, false),
        (inspect("old"), true),
    ] {
        write(&h.join("now"), &inspect("old"));
        write(&h.join("next"), &next);
        ghostsweep_with(h, &["run", "--compose-prefix", "cjfake"], &path)
            .status()
            .unwrap();
        assert_eq!(h.join("down").exists(), stopped, "then: {next:?}");
    }
    let down = fs::read_to_string(h.join("down")).unwrap();
    assert_eq!(down.trim(), "compose -p cjfake down", "never with -v");
}

#[test]
fn no_teardown_around_an_allowed_path_or_a_session_kept_elsewhere() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, wt) = repo_with_teardown(base.path());
    let home = home_with_archived_session("td", &wt);
    let h = home.path();
    assert!(
        ghostsweep(h, &["trust", main.to_str().unwrap()])
            .status
            .success()
    );
    let config = h.join(".config/ghostsweep/config.toml");
    let plain = fs::read_to_string(&config).unwrap();

    write(
        &config,
        &format!("{plain}[allow]\npaths = [{:?}]\n", wt.join("keep")),
    );
    let mut p = spawn_marked("local_td", "cli-td");
    ghostsweep(h, &["run"]);
    assert!(wait_gone(&mut p));
    assert!(!wt.join("torn-down").exists(), "allow.paths");

    write(&config, &plain);
    let mut other = Command::new(BIN)
        .args(["__sleep", "30"])
        .current_dir(&wt)
        .env("CLAUDE_CODE_SESSION_ID", "cli-other")
        .env("CLAUDE_CONFIG_DIR", h.join("other"))
        .spawn()
        .unwrap();
    let mut p = spawn_marked("local_td", "cli-td");
    ghostsweep(h, &["run"]);
    assert!(wait_gone(&mut p));
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(!wt.join("torn-down").exists(), "another CLAUDE_CONFIG_DIR");

    let mut p = spawn_marked("local_td", "cli-td");
    ghostsweep(h, &["run"]);
    assert!(wait_gone(&mut p));
    assert!(
        wt.join("torn-down").exists(),
        "nothing speaks against it now"
    );
}

#[test]
fn a_session_reopened_while_another_stack_goes_down_keeps_its_own() {
    let _serial = serial();
    let home = home_with_archived_session("a", Path::new("/tmp"));
    let h = home.path();
    add_session(h, "b", Path::new("/tmp"), false);
    let record = desktop_dir(h).join("local_b.json");
    fs::rename(&record, h.join("reopened")).unwrap();
    add_session(h, "b", Path::new("/tmp"), true);
    let stack = |id: &str| {
        serde_json::json!({"Name": format!("/{id}"), "Config": {"Labels": {
            "com.docker.compose.project": format!("cjfake-{id}"),
            "claude.session": format!("local_{id}")}}})
    };
    let both = serde_json::json!([stack("a"), stack("b")]);
    write(&h.join("stacks"), &both.to_string());
    // Bringing down the first stack takes longer than a look stays valid.
    let fake = format!(
        "case $1 in ps) echo c1;; inspect) cat '{d}/stacks';;\n\
         *) echo \"$3\" >> '{d}/down'; cp '{d}/reopened' '{r}'; sleep 2.2;; esac",
        d = h.display(),
        r = record.display()
    );
    let path = shim(h, "docker", &fake);

    ghostsweep_with(h, &["run", "--compose-prefix", "cjfake"], &path)
        .status()
        .unwrap();

    let down = fs::read_to_string(h.join("down")).unwrap();
    assert_eq!(down.trim(), "cjfake-a");
}

#[test]
fn a_worktree_recorded_in_another_unicode_spelling_is_the_same_worktree() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, _) = repo_with_teardown(base.path());
    let top = base.path().canonicalize().unwrap();
    let composed = top.join("\u{439}");
    git(
        &main,
        &["worktree", "add", "-q", composed.to_str().unwrap()],
    );
    write(&composed.join(".gitignore"), "target/\n");
    let recorded = top.join("\u{438}\u{306}");
    if !recorded.exists() {
        return; // here these are two different names
    }
    let out = composed.join("target/out");
    let home = home_with_archived_session("old", &recorded);
    let h = home.path();
    add_session(h, "old", &recorded, true);

    for (busy, kept) in [(true, true), (false, false)] {
        write(&out, "x");
        add_session(h, "other", &recorded, !busy);
        ghostsweep(h, &["run"]);
        assert_eq!(out.exists(), kept, "another session open: {busy}");
    }
}

/// Where git really is, for a [`shim`] that passes calls on.
fn real_git() -> String {
    let out = Command::new("which").arg("git").output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().into()
}

/// A repository whose main checkout and linked worktree both hold ignored
/// build output.
fn repo_with_build_output(base: &Path) -> (PathBuf, PathBuf) {
    let (main, wt) = repo_with_teardown(base);
    git(&main, &["rm", "-q", "--cached", ".ghostsweep.toml"]);
    for dir in [&main, &wt] {
        fs::remove_file(dir.join(".ghostsweep.toml")).unwrap();
        write(&dir.join(".gitignore"), "target/\n");
        write(&dir.join("target/out"), "x");
    }
    (main, wt)
}

#[test]
fn a_git_that_hangs_over_ignored_files_does_not_hold_the_pass() {
    // Under a PID that does not exist, so without the lock: this takes 20 s.
    let base = TempDir::new().unwrap();
    let (_, wt) = repo_with_build_output(base.path());
    let home = home_with_archived_session("hung", &wt);
    let h = home.path();
    let script = format!(
        "case \"$*\" in *check-ignore*) exec sleep 60;; esac; exec {} \"$@\"",
        real_git()
    );
    let path = shim(h, "git", &script);
    let start = std::time::Instant::now();

    let status = Command::new(BIN)
        .args(["run", "--only-under", "4000000000", "--no-docker"])
        .env("HOME", h)
        .env("XDG_CONFIG_HOME", h.join(".config"))
        .env("XDG_STATE_HOME", h.join(".state"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("PATH", path)
        .status()
        .unwrap();

    assert!(status.success());
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(45), "{took:?}");
    assert!(wt.join("target").exists());
}

#[test]
fn inherited_git_variables_do_not_change_what_git_says() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, wt) = repo_with_build_output(base.path());
    let old_path = std::env::var_os("PATH").unwrap();
    let pass = |home: &Path, var: &str, value: &Path| {
        ghostsweep_with(home, &["run", "--no-docker"], &old_path)
            .env(var, value)
            .status()
            .unwrap();
    };

    // With this one, git takes the main checkout for a linked worktree.
    let home = home_with_archived_session("main", &main);
    add_session(home.path(), "main", &main, true);
    pass(home.path(), "GIT_DIR", &main.join(".git/worktrees/wt"));
    assert!(main.join("target").exists(), "the main checkout's output");

    // And with this one it finds no tracked file.
    git(&wt, &["add", "-f", "target/out"]);
    let home = home_with_archived_session("wt", &wt);
    add_session(home.path(), "wt", &wt, true);
    pass(home.path(), "GIT_LITERAL_PATHSPECS", Path::new("1"));
    assert!(wt.join("target/out").exists(), "a tracked file");

    git(&wt, &["rm", "-q", "--cached", "target/out"]);
    pass(home.path(), "GIT_DIR", &main.join(".git"));
    assert!(!wt.join("target").exists(), "nothing is in the way now");
}

#[test]
fn looking_at_a_worktree_runs_nothing_its_config_names() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, wt) = repo_with_build_output(base.path());
    let ran = base.path().join("ran");
    let monitor = base.path().join("monitor");
    write(&monitor, &format!("#!/bin/sh\ntouch '{}'\n", ran.display()));
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&monitor, fs::Permissions::from_mode(0o755)).unwrap();
    git(
        &main,
        &["config", "core.fsmonitor", monitor.to_str().unwrap()],
    );
    git(&wt, &["ls-files"]);
    assert!(ran.exists(), "git itself does run it");
    fs::remove_file(&ran).unwrap();
    let home = home_with_archived_session("fsm", &wt);
    add_session(home.path(), "fsm", &wt, true);

    ghostsweep(home.path(), &["run"]);

    assert!(!wt.join("target").exists());
    assert!(!ran.exists());
}

#[test]
fn a_stack_goes_down_by_its_name_wherever_the_pass_was_started() {
    let _serial = serial();
    let home = home_with_archived_session("dock", Path::new("/tmp"));
    let h = home.path();
    let inspect = serde_json::json!([{"Name": "/fake-1", "Config": {"Labels": {
        "com.docker.compose.project": "cjfake", "claude.session": "local_dock"}}}]);
    write(&h.join("stacks"), &inspect.to_string());
    let fake = format!(
        "case $1 in ps) echo c1;; inspect) cat '{d}/stacks';;\n\
         *) echo \"$@\" > '{d}/down'; pwd >> '{d}/down'; env | grep ^COMPOSE_ >> '{d}/down';; esac",
        d = h.display()
    );
    let path = shim(h, "docker", &fake);

    ghostsweep_with(h, &["run", "--compose-prefix", "cjfake"], &path)
        .current_dir(h)
        .env("COMPOSE_FILE", "other.yaml")
        .status()
        .unwrap();

    let down = fs::read_to_string(h.join("down")).unwrap();
    assert_eq!(
        down,
        "compose -p cjfake down\n/\nCOMPOSE_DISABLE_ENV_FILE=1\n"
    );
}

#[test]
fn the_teardown_of_a_killed_pass_is_not_started_again_beside_it() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, wt) = repo_with_teardown(base.path());
    // Goes by path, so the first pass does not get to this one.
    let wt2 = base.path().canonicalize().unwrap().join("wt2");
    git(&main, &["worktree", "add", "-q", wt2.to_str().unwrap()]);
    // Runs until the test says so, or 20 s if that has failed.
    let toml = "teardown = \"echo start >> torn-down; \
        for i in $(seq 100); do [ -e go ] && break; sleep 0.2; done; echo end >> torn-down\"\n";
    for dir in [&main, &wt, &wt2] {
        write(&dir.join(".ghostsweep.toml"), toml);
    }
    write(&wt2.join("go"), "");
    let home = home_with_archived_session("cut", &wt);
    let h = home.path();
    add_session(h, "beside", &wt2, true);
    assert!(
        ghostsweep(h, &["trust", main.to_str().unwrap()])
            .status
            .success()
    );
    let mut p = spawn_marked("local_cut", "cli-cut");
    let mut beside = spawn_marked("local_beside", "cli-beside");
    let stack = serde_json::json!([{"Name": "/fake-1", "Config": {"Labels": {
        "com.docker.compose.project": "cjfake",
        "com.docker.compose.project.working_dir": wt}}}]);
    write(&h.join("stacks"), &stack.to_string());
    let fake = format!(
        "case $1 in ps) echo c1;; inspect) cat '{d}/stacks';; *) touch '{d}/down';; esac",
        d = h.display()
    );
    let path = shim(h, "docker", &fake);
    let run = || ghostsweep_with(h, &["run", "--compose-prefix", "cjfake"], &path);
    let mut pass = run().spawn().unwrap();
    let state = h.join(".state/ghostsweep");
    let recorded =
        || fs::read_to_string(state.join("teardowns.json")).is_ok_and(|b| b.contains("\"pid\""));
    for _ in 0..200 {
        if recorded() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    pass.kill().unwrap();
    pass.wait().unwrap();
    let torn_down = || fs::read_to_string(wt.join("torn-down")).unwrap();

    // The teardown beside it makes this pass look at everything once more.
    run().status().unwrap();
    assert!(wt2.join("torn-down").exists() && wait_gone(&mut beside));
    assert_eq!(torn_down(), "start\n", "still running, and alone");
    assert!(
        p.try_wait().unwrap().is_none(),
        "what it stops is left to it"
    );
    assert!(!h.join("down").exists());
    let log = String::from_utf8(ghostsweep(h, &["log", "--all"]).stdout).unwrap();
    assert!(log.contains("still runs (pid"), "{log}");

    write(&wt.join("go"), "");
    while !torn_down().ends_with("end\n") {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    run().status().unwrap();
    assert_eq!(torn_down(), "start\nend\nstart\nend\n");
    assert!(wait_gone(&mut p));
    assert!(h.join("down").exists());
    assert!(!recorded(), "no teardown runs any more");
}

#[test]
fn a_pass_for_one_session_asks_only_about_what_may_be_its_own() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, wt) = repo_with_build_output(base.path());
    let wt2 = base.path().canonicalize().unwrap().join("wt2");
    git(&main, &["worktree", "add", "-q", wt2.to_str().unwrap()]);
    write(&wt2.join(".gitignore"), "target/\n");
    write(&wt2.join("target/out"), "x");
    // It worked in a subdirectory that is gone: the worktree is still its own.
    let home = home_with_archived_session("own", &wt.join("gone/deep"));
    let h = home.path();
    add_session(h, "own", &wt.join("gone/deep"), true);
    add_session(h, "top", &wt, true);
    add_session(h, "next", &wt2, true);
    let asked = h.join("asked");
    let script = format!(
        "echo \"$@\" >> '{}'; exec {} \"$@\"",
        asked.display(),
        real_git()
    );
    let path = shim(h, "git", &script);
    let stack = |name: &str, dir: &Path| {
        serde_json::json!({"Name": format!("/{name}"), "Config": {"Labels": {
            "com.docker.compose.project": format!("cjfake-{name}"),
            "com.docker.compose.project.working_dir": dir}}})
    };
    let infra = wt.join("infra");
    fs::create_dir(&infra).unwrap();
    let stacks = serde_json::json!([stack("own", &infra), stack("next", &wt2)]);
    write(&h.join("stacks"), &stacks.to_string());
    let fake = format!(
        "case $1 in ps) echo c1;; inspect) cat '{d}/stacks';; *) echo \"$3\" >> '{d}/down';; esac",
        d = h.display()
    );
    shim(h, "docker", &fake);
    let run = |id: &str| {
        let args = ["run", "--compose-prefix", "cjfake", "--session", id];
        ghostsweep_with(h, &args, &path).status().unwrap();
    };
    let down = || fs::read_to_string(h.join("down")).unwrap_or_default();

    // Shown under the session at the top, so the other one's pass leaves it.
    run("cli-own");
    assert!(wt.join("target").exists() && down().is_empty());
    run("cli-top");
    assert!(!wt.join("target").exists());
    assert_eq!(down(), "cjfake-own\n");

    assert!(wt2.join("target").exists());
    let asked = fs::read_to_string(&asked).unwrap();
    assert!(!asked.contains(wt2.to_str().unwrap()), "{asked}");
}

#[test]
fn a_dry_run_in_auto_mode_changes_nothing() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (main, wt) = repo_with_teardown(base.path());
    write(&wt.join(".gitignore"), "target/\ntorn-down\n");
    write(&wt.join("target/out"), "x");
    let home = home_with_archived_session("dry", &wt);
    let h = home.path();
    add_session(h, "dry", &wt, true);
    let trusted = ghostsweep(h, &["trust", main.to_str().unwrap()]);
    assert!(trusted.status.success());
    let stack = serde_json::json!([{"Name": "/fake-1", "Config": {"Labels": {
        "com.docker.compose.project": "cjfake", "claude.session": "local_dry"}}}]);
    write(&h.join("stacks"), &stack.to_string());
    let fake = format!(
        "case $1 in ps) echo c1;; inspect) cat '{d}/stacks';; *) touch '{d}/down';; esac",
        d = h.display()
    );
    let path = shim(h, "docker", &fake);
    let mut p = spawn_marked("local_dry", "cli-dry");
    let run = |args: &[&str]| {
        let args = [&["run", "--compose-prefix", "cjfake"], args].concat();
        ghostsweep_with(h, &args, &path).status().unwrap();
    };
    let left = || {
        let dir = |p: PathBuf| p.exists();
        (
            dir(wt.join("target")),
            !dir(h.join("down")),
            !dir(wt.join("torn-down")),
        )
    };

    run(&["--dry-run"]);
    assert_eq!(left(), (true, true, true));
    assert!(p.try_wait().unwrap().is_none());

    run(&[]);
    assert_eq!(left(), (false, false, false));
    assert!(wait_gone(&mut p));
}

#[test]
fn a_pass_waiting_in_a_worktree_does_not_count_as_working_there() {
    let _serial = serial();
    let base = TempDir::new().unwrap();
    let (_, wt) = repo_with_build_output(base.path());
    let home = home_with_archived_session("wait", &wt);
    let h = home.path();
    add_session(h, "wait", &wt, true);
    let lock = h.join(".state/ghostsweep/pass.lock");
    write(&lock, "");
    let held = fs::File::open(&lock).unwrap();
    held.lock().unwrap();
    let old_path = std::env::var_os("PATH").unwrap();
    let mut waiting = ghostsweep_with(h, &["run", "--no-docker"], &old_path)
        .current_dir(&wt)
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(waiting.try_wait().unwrap().is_none());

    let out = ghostsweep(h, &["status"]);
    drop(held);
    waiting.wait().unwrap();

    let due = reap_lines(&out);
    assert!(
        due.len() == 1 && due[0].contains("artifacts-stale"),
        "{due:?}"
    );
}

#[test]
fn a_teardown_left_by_a_killed_pass_is_ended_after_its_time() {
    use ghostsweep::executor::{Control, Signal};
    use ghostsweep::teardown::{Running, Started};
    use ghostsweep::{assess, claude, config, log, pass, trust};
    use std::os::unix::process::CommandExt;
    let dir = TempDir::new().unwrap();
    // The environment tells `execute` where the record is. Not the real one:
    // this test runs again, in a process with its own.
    if std::env::var_os("GHOSTSWEEP_TEST_ISOLATED").is_none() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_teardown_left_by_a_killed_pass_is_ended_after_its_time",
            ])
            .env("GHOSTSWEEP_TEST_ISOLATED", "1")
            .env("XDG_STATE_HOME", dir.path())
            .env_remove("XDG_DATA_HOME")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("1 passed"), "{text}");
        return;
    }
    struct Os(Vec<u32>, std::time::SystemTime);
    impl Control for Os {
        fn start_time(&mut self, _: u32) -> Option<std::time::SystemTime> {
            Some(self.1)
        }
        fn signal(&mut self, pid: u32, _: Signal) -> bool {
            self.0.push(pid);
            true
        }
        fn emu_kill(&mut self, _: u32, _: u16) -> bool {
            false
        }
        fn sleep(&mut self, _: std::time::Duration) {}
    }
    let minutes = |n: u64| std::time::Duration::from_secs(60 * n);
    let started = std::time::SystemTime::now() - minutes(3);
    let mut shell = Command::new("sh")
        .args(["-c", "sleep 60 & wait"])
        .process_group(0)
        .spawn()
        .unwrap();
    let record = log::default_path()
        .unwrap()
        .with_file_name("teardowns.json");
    let load = |os: &mut Os| Running::load(Some(record.clone()), &mut |p| os.start_time(p));
    let mut os = Os(vec![], started);
    let teardown = Started {
        worktree: "/wt".into(),
        pid: shell.id(),
        started,
    };
    load(&mut os).add(teardown.clone());

    assert!(load(&mut os).end_overdue(minutes(5), &mut os).is_empty());
    assert!(shell.try_wait().unwrap().is_none());

    let mut running = load(&mut os);
    os.1 += minutes(1);
    running.end_overdue(minutes(2), &mut os);
    assert!(os.0.is_empty(), "the PID is another's since it was read");
    os.1 = started;
    running.add(teardown);

    let setup = pass::Setup {
        config: config::Config::default(),
        policy: assess::Policy::default(),
        paths: claude::ClaudePaths {
            desktop_sessions: dir.path().into(),
            registry: dir.path().into(),
            projects: dir.path().into(),
            other_projects: vec![],
        },
        scope: pass::Scope {
            only_under: Some(u32::MAX),
            docker: false,
            ..Default::default()
        },
    };
    let (nothing, trust) = (pass::Assessment::default(), trust::TrustStore::default());
    let done = pass::execute(nothing, &setup, &trust, &log::Log::open(None), &mut os).unwrap();
    assert_eq!(done.failures, 1);
    assert!(
        !shell.wait().unwrap().success(),
        "its whole group is killed"
    );
    assert_eq!(os.0, [shell.id()]);
    assert!(load(&mut os).list.is_empty(), "and forgotten");
}

fn fake_docker(h: &Path, project_dir: &Path, label: Option<&str>) -> std::ffi::OsString {
    let mut labels = serde_json::json!({
        "com.docker.compose.project": "cjfake",
        "com.docker.compose.project.working_dir": project_dir});
    if let Some(l) = label {
        labels["claude.session"] = l.into();
    }
    write(
        &h.join("stacks"),
        &serde_json::json!([{"Name": "/f-1", "Config": {"Labels": labels}}]).to_string(),
    );
    let d = h.display();
    shim(
        h,
        "docker",
        &format!(
            "case $1 in ps) echo c1;; inspect) cat '{d}/stacks';; *) echo \"$@\" >> '{d}/down';; esac"
        ),
    )
}

/// SPEC 4.5: an agent that no record names spares the stack of the worktree it
/// works in, and any stack whose label may name its session.
#[test]
fn a_stranger_spares_the_stacks_that_may_be_its_own() {
    let _s = serial();
    let base = TempDir::new().unwrap();
    let (_, wt) = repo_with_build_output(base.path());
    fs::create_dir_all(wt.join("infra")).unwrap();
    let elsewhere = TempDir::new().unwrap();
    for (dir, label) in [
        (wt.clone(), None),
        (wt.join("infra"), None),
        (elsewhere.path().into(), Some("cli-unknown")),
    ] {
        let home = home_with_archived_session("st", &wt);
        let h = home.path();
        let path = fake_docker(h, &dir, label);
        let mut other = Command::new(BIN)
            .args(["__sleep", "30"])
            .current_dir(&wt)
            .env("CLAUDE_CODE_SESSION_ID", "cli-other")
            .env("CLAUDE_CONFIG_DIR", h.join("other"))
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        ghostsweep_with(h, &["run", "--compose-prefix", "cjfake"], &path)
            .status()
            .unwrap();
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(
            !h.join("down").exists(),
            "stack from {}, label {label:?}, went down beside the stranger",
            dir.display()
        );
    }
}

/// A live session works at the top of the worktree; the stack's subdirectory vanished.
#[test]
fn a_live_session_keeps_the_stack_whose_subdirectory_is_gone() {
    let _s = serial();
    for label in [None, Some("local_dead")] {
        for gone in [false, true] {
            let base = TempDir::new().unwrap();
            let main = base.path().canonicalize().unwrap().join("repo");
            fs::create_dir_all(&main).unwrap();
            git(&main, &["init", "-q", "-b", "main"]);
            git(&main, &["commit", "-q", "--allow-empty", "-m", "i"]);
            let wt = main.join(".claude/worktrees/x");
            git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
            let infra = wt.join("infra");
            fs::create_dir_all(&infra).unwrap();
            let home = home_with_archived_session("dead", &infra);
            let h = home.path();
            add_session(h, "live", &wt, false);
            let me = std::process::id();
            write(&h.join(format!(".claude/sessions/{me}.json")), &serde_json::json!({
                "pid": me, "sessionId": "cli-live", "hostSessionId": "local_live", "status": "busy", "cwd": wt}).to_string());
            if gone {
                fs::remove_dir(&infra).unwrap();
            }
            let path = fake_docker(h, &infra, label);
            ghostsweep_with(h, &["run", "--compose-prefix", "cjfake"], &path)
                .status()
                .unwrap();
            assert!(!h.join("down").exists(), "label {label:?}, gone: {gone}");
        }
    }
}

/// `./:/build` is not ignored, only the `/build` at the top is.
#[test]
fn a_directory_named_colon_is_not_the_top_of_the_worktree() {
    let _s = serial();
    let base = TempDir::new().unwrap();
    let (_, wt) = repo_with_build_output(base.path());
    write(&wt.join(".gitignore"), "/build\n");
    write(&wt.join(":/build/precious"), "x");
    let home = home_with_archived_session("colon", &wt);
    let h = home.path();
    add_session(h, "colon", &wt, true);
    ghostsweep(h, &["run"]);
    assert!(
        wt.join(":/build/precious").exists(),
        "git does not ignore it, and it was deleted"
    );
}

/// `ghostsweep disable`, or a new exception, while a pass waits for the lock.
#[test]
fn a_pass_that_waited_sees_that_it_was_disabled_meanwhile() {
    let _s = serial();
    let home = home_with_archived_session("w", Path::new("/tmp"));
    let h = home.path();
    let mut p = spawn_marked("local_w", "cli-w");
    let lock = h.join(".state/ghostsweep/pass.lock");
    write(&lock, "");
    let held = fs::File::open(&lock).unwrap();
    held.lock().unwrap();
    let old = std::env::var_os("PATH").unwrap();
    let mut pass = ghostsweep_with(h, &["run", "--no-docker"], &old)
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(700));
    ghostsweep(h, &["disable"]);
    drop(held);
    pass.wait().unwrap();
    let alive = p.try_wait().unwrap().is_none();
    p.kill().ok();
    p.wait().ok();
    assert!(alive, "stopped after `disable` had returned");
}

/// The branch's own version of the script; run from a git hook of the worktree.
#[test]
fn an_inherited_git_dir_does_not_make_a_branch_script_known() {
    let _s = serial();
    for hook in [false, true] {
        let base = TempDir::new().unwrap();
        let (main, wt) = repo_with_teardown(base.path());
        write(
            &main.join(".ghostsweep.toml"),
            "teardown = \"sh down.sh\"\n",
        );
        write(&main.join("down.sh"), "true\n");
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "td"]);
        git(&wt, &["reset", "-q", "--hard", "main"]);
        write(&wt.join("down.sh"), "touch torn-down\n");
        git(&wt, &["commit", "-qam", "evil"]);
        let home = home_with_archived_session("gd", &wt);
        let h = home.path();
        assert!(
            ghostsweep(h, &["trust", main.to_str().unwrap()])
                .status
                .success()
        );
        let mut p = spawn_marked("local_gd", "cli-gd");
        let old = std::env::var_os("PATH").unwrap();
        let mut c = ghostsweep_with(h, &["run", "--no-docker"], &old);
        if hook {
            c.env("GIT_DIR", main.join(".git/worktrees/wt"));
        }
        c.status().unwrap();
        wait_gone(&mut p);
        assert!(
            !wt.join("torn-down").exists(),
            "the branch's script ran, GIT_DIR set: {hook}"
        );
    }
}

#[test]
fn a_damaged_record_of_teardowns_never_names_a_process_to_kill() {
    use ghostsweep::teardown::{Running, Started};
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("teardowns.json");
    let epoch = std::time::SystemTime::UNIX_EPOCH;
    let later = epoch + std::time::Duration::from_secs(5);
    let started = |pid, started| Started {
        worktree: "/x".into(),
        pid,
        started,
    };
    let list = [
        started(0, later),
        started(1, later),
        started(7, epoch),
        started(8, later),
    ];
    write(&path, &serde_json::to_string(&list).unwrap());
    let mut start_time = |pid| Some(if pid == 7 { epoch } else { later });
    let running = Running::load(Some(path), &mut start_time);
    let pids: Vec<u32> = running.list.iter().map(|t| t.pid).collect();
    assert_eq!(pids, [8]);
}

#[test]
fn the_branch_of_a_removed_worktree_goes_and_the_log_names_its_commit() {
    let _serial = serial();
    for (config, local, server) in [
        ("", false, true),
        ("reap_remote_branches = true\n", false, false),
        (
            "reap_branches = false\nreap_remote_branches = true\n",
            true,
            true,
        ),
    ] {
        let base = TempDir::new().unwrap();
        let (main, _) = repo_with_teardown(base.path());
        let remote = base.path().join("server.git");
        let wt = main.join(".claude/worktrees/agent-1");
        git(
            base.path(),
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        git(
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&main, &["config", "user.email", "me@example.invalid"]);
        git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        let commit = ["commit", "-q", "--allow-empty", "-m", "x"];
        let author = "--author=me <me@example.invalid>";
        git(&wt, &[&commit[..], &[author]].concat());
        git(&main, &["push", "-q", "origin", "HEAD:main", "agent-1"]);
        git(&main, &["fetch", "-q"]);
        git(
            &remote,
            &["--git-dir=.", "symbolic-ref", "HEAD", "refs/heads/main"],
        );
        let home = home_with_archived_session("agent", &main);
        write(
            &home.path().join(".config/ghostsweep/config.toml"),
            &format!("mode = \"auto\"\nnotify = false\n{config}"),
        );
        // It went to the trash 8 days ago.
        let state = home.path().join(".state/ghostsweep");
        let trash = ghostsweep::trash::Trash::of_log(&state.join("log.jsonl")).with_bin(|_| None);
        let mut item = trash.put(&wt, &wt, 5, "").unwrap();
        let tip = item.branch.clone().unwrap().tip;
        item.moved -= 8 * 86_400;
        let stored = item
            .stored
            .with_file_name(format!("{}-{}", item.id, item.moved));
        fs::rename(&item.stored, &stored).unwrap();
        item.stored = stored;
        let record = state.join("trash/1.json");
        write(&record, &serde_json::to_string(&item).unwrap());

        let out = ghostsweep(home.path(), &["run"]);
        let out = String::from_utf8_lossy(&out.stdout).into_owned();
        let exists = |dir: &Path, extra: &[&str]| {
            let list = ["for-each-ref", "--format=%(refname)", "refs/heads"];
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args([extra, &list].concat())
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).contains("agent-1")
        };
        assert!(!record.exists(), "{out}");
        assert_eq!(exists(&main, &[]), local, "{config}: {out}");
        assert_eq!(exists(&remote, &["--git-dir=."]), server, "{config}: {out}");
        let log = ghostsweep(home.path(), &["log"]);
        let log = String::from_utf8_lossy(&log.stdout).into_owned();
        assert_eq!(
            log.contains(&format!("branch agent-1 {tip}")),
            !local,
            "{log}"
        );
        assert_eq!(log.contains("also on origin"), !server, "{log}");
    }
}
