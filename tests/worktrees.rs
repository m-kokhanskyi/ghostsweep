//! Worktrees that Claude Code made and nobody uses any more (SPEC §4.8).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use ghostsweep::assess::{Policy, Verdict};
use ghostsweep::branch::Reap;
use ghostsweep::disk::{
    ArtifactFinding, DiskThresholds, Places, assess_artifacts, may_remove_worktree, remove_worktree,
};
use ghostsweep::git::{checkout, linked_worktrees, may_forget};
use ghostsweep::os::canonical;
use ghostsweep::session::{Session, SessionState, Sessions};
use ghostsweep::trash::{Item, Purged, Trash};
use tempfile::TempDir;

const DAY: u64 = 86_400;
const DEAD: u32 = 1;
const ALIVE: u32 = 2;

fn try_git(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    (out.status.success(), text)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let (ok, text) = try_git(dir, args);
    assert!(ok, "git {args:?}: {text}");
    text
}

/// A repository whose main checkout a running session works in, and a worktree
/// `.claude/worktrees/agent-1` that no session names. It has a commit that is
/// nowhere else, a changed file, a new file, an ignored `.env` and build output.
struct Place {
    dir: TempDir,
    main: PathBuf,
    wt: PathBuf,
    sessions: Vec<Session>,
    in_use: Vec<PathBuf>,
    stacks: Vec<PathBuf>,
    docker_tells: bool,
    policy: Policy,
    worktree: Option<Duration>,
    now: SystemTime,
}

fn place() -> Place {
    let dir = TempDir::new().unwrap();
    let main = dir.path().join("repo");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    fs::write(main.join(".gitignore"), "build/\n.env\n.claude/\n").unwrap();
    fs::write(main.join("a.txt"), "one").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "init"]);
    let main = canonical(&main);
    let wt = main.join(".claude/worktrees/agent-1");
    git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    fs::write(wt.join("b.txt"), "two").unwrap();
    git(&wt, &["add", "."]);
    git(&wt, &["commit", "-q", "-m", "only here"]);
    fs::write(wt.join("a.txt"), "changed").unwrap();
    fs::write(wt.join("new.txt"), "new").unwrap();
    fs::write(wt.join(".env"), "KEY=1").unwrap();
    fs::create_dir_all(wt.join("build")).unwrap();
    fs::write(wt.join("build/out"), "built").unwrap();
    let mut p = Place {
        dir,
        sessions: Vec::new(),
        in_use: Vec::new(),
        stacks: Vec::new(),
        docker_tells: true,
        policy: Policy::default(),
        worktree: Some(Duration::from_secs(30 * DAY)),
        now: SystemTime::now(),
        main,
        wt,
    };
    let main = p.main.clone();
    p.add_session("local_main", &main, SessionState::Running, 0);
    p
}

impl Place {
    fn add_session(&mut self, id: &str, cwd: &Path, state: SessionState, quiet_days: u64) {
        let mut s = Session::bare(Some(id.into()), vec![], state);
        s.cwd = Some(cwd.into());
        s.last_activity = Some(self.now - Duration::from_secs(quiet_days * DAY));
        self.sessions.push(s);
    }

    /// `days` go by in which nothing happens but what the sessions say.
    fn wait(&mut self, days: u64) {
        self.now = SystemTime::now() + Duration::from_secs(days * DAY);
    }

    fn sessions(&self) -> Sessions {
        Sessions {
            sessions: self.sessions.clone(),
            desktop_available: true,
            ..Default::default()
        }
    }

    fn find_among(&self, sessions: &Sessions) -> Vec<ArtifactFinding> {
        assess_artifacts(
            sessions,
            &self.policy,
            DiskThresholds {
                idle: Duration::from_secs(3 * DAY),
                archived: Duration::from_secs(3600),
                worktree: self.worktree,
            },
            &["build".to_string()],
            self.now,
            &Places {
                in_use: &self.in_use,
                stacks: self.docker_tells.then_some(&self.stacks),
                checkout: &|d| checkout(d),
                worktrees: &|d| linked_worktrees(d),
                may_forget: &|top| may_forget(top, &|pid| pid == ALIVE),
            },
        )
    }

    /// The rule for the build output, and for the whole worktree.
    fn rules(&self) -> (Option<&'static str>, Option<&'static str>) {
        rules(&self.find_among(&self.sessions()))
    }

    fn whole(&self) -> &'static str {
        self.rules().1.expect("a finding for the worktree")
    }

    fn trash(&self) -> Trash {
        // Never the real one of this computer.
        Trash::of_log(&self.dir.path().join("state/log.jsonl")).with_bin(|_| None)
    }
}

fn rules(found: &[ArtifactFinding]) -> (Option<&'static str>, Option<&'static str>) {
    let rule = |whole: bool| {
        let f = found.iter().find(|f| f.is_worktree() == whole)?;
        let d = &f.judged.decision;
        assert_eq!(
            d.verdict == Verdict::Reap,
            d.rule.name().ends_with("-stale"),
            "{d:?}"
        );
        Some(d.rule.name())
    };
    (rule(false), rule(true))
}

#[test]
fn a_worktree_without_a_session_loses_its_build_output_first_and_goes_after_30_days() {
    let mut p = place();
    assert_eq!(p.rules(), (Some("artifacts-recent"), None));
    p.wait(2);
    assert_eq!(p.rules(), (Some("artifacts-recent"), None));
    p.wait(4);
    assert_eq!(p.rules(), (Some("artifacts-stale"), None));
    p.wait(29);
    assert_eq!(p.rules(), (Some("artifacts-stale"), None));
    p.wait(31);
    assert_eq!(p.rules(), (Some("artifacts-stale"), Some("worktree-stale")));

    // `reap_worktrees = false`
    p.worktree = None;
    assert_eq!(p.rules(), (Some("artifacts-stale"), None));
}

#[test]
fn a_file_changed_lately_keeps_a_worktree_without_a_session() {
    for file in ["a.txt", "new.txt", ".env", "build/out"] {
        let mut p = place();
        p.wait(31);
        let changed = p.now - Duration::from_secs(DAY);
        let f = fs::File::options().append(true).open(p.wt.join(file));
        f.unwrap().set_modified(changed).unwrap();
        assert_eq!(p.rules(), (Some("artifacts-recent"), None), "{file}");
    }
}

#[test]
fn only_a_worktree_that_claude_made_goes() {
    let mut p = place();
    let own = canonical(p.dir.path()).join("own");
    git(&p.main, &["worktree", "add", "-q", own.to_str().unwrap()]);
    fs::create_dir_all(own.join("build")).unwrap();
    fs::write(own.join("build/out"), "built").unwrap();
    p.wait(400);
    let sessions = p.sessions();
    let found = p.find_among(&sessions);
    assert!(found.iter().all(|f| f.checkout == p.wt), "{found:#?}");

    // The build output of an archived session goes there, the worktree stays.
    p.add_session("local_own", &own, SessionState::Archived, 400);
    let found = p.find_among(&p.sessions());
    let there: Vec<_> = found.into_iter().filter(|f| f.checkout == own).collect();
    assert_eq!(rules(&there), (Some("artifacts-stale"), None));
    assert!(may_remove_worktree(&own).is_err());
    assert!(may_remove_worktree(&p.main).is_err());
}

#[test]
fn the_worktree_of_a_session_goes_once_it_was_archived_not_when_it_was_only_left() {
    let mut p = place();
    let wt = p.wt.clone();
    p.wait(31);
    p.add_session("local_a", &wt, SessionState::Archived, 31);
    assert_eq!(p.whole(), "worktree-stale");
    p.add_session("local_b", &wt, SessionState::Idle, 31);
    assert_eq!(p.rules(), (Some("artifacts-stale"), None));

    // Archived long ago, but its files changed since.
    let mut p = place();
    let wt = p.wt.clone();
    p.add_session("local_a", &wt, SessionState::Archived, 31);
    assert_eq!(p.rules().1, None);
}

#[test]
fn a_live_session_in_it_keeps_the_worktree() {
    let mut p = place();
    let wt = p.wt.clone();
    p.wait(31);
    p.add_session("local_live", &wt.join("sub"), SessionState::Running, 31);
    assert_eq!(p.rules(), (None, None));
    p.sessions.pop();
    p.sessions[0].also_in.push(wt);
    assert_eq!(p.rules(), (None, None));
}

#[test]
fn nothing_without_a_session_goes_while_some_session_cannot_be_placed() {
    let mut p = place();
    p.wait(31);
    let mut sessions = p.sessions();
    sessions.problems.push("a record could not be read".into());
    assert_eq!(rules(&p.find_among(&sessions)), (None, None));

    let mut sessions = p.sessions();
    let lost = Session::bare(Some("local_x".into()), vec![], SessionState::Running);
    sessions.sessions.push(lost);
    assert_eq!(rules(&p.find_among(&sessions)), (None, None));

    // Another Claude directory has transcripts of a session there.
    let slug = |path: &Path| {
        let path = path.to_string_lossy().into_owned();
        path.replace(|c: char| !c.is_ascii_alphanumeric(), "-")
    };
    let mut sessions = p.sessions();
    sessions.elsewhere_dirs.insert(slug(&p.wt.join("sub")));
    assert_eq!(rules(&p.find_among(&sessions)), (None, None));
    sessions.elsewhere_dirs = [slug(&p.main)].into();
    assert_eq!(rules(&p.find_among(&sessions)).1, Some("worktree-stale"));
}

#[test]
fn what_runs_there_and_what_a_person_named_or_brought_back_stays() {
    let mut p = place();
    p.wait(31);
    p.in_use = vec![p.wt.join("sub")];
    let in_use = Some("worktree-in-use");
    assert_eq!(p.rules(), (in_use, in_use));
    p.in_use.clear();
    p.stacks = vec![p.wt.clone()];
    assert_eq!(p.rules(), (in_use, in_use));
    p.stacks.clear();
    p.docker_tells = false;
    assert_eq!(p.rules(), (in_use, in_use));
    p.docker_tells = true;

    p.policy.allow_paths = vec![p.wt.join("b.txt")];
    assert_eq!(p.rules(), (Some("artifacts-stale"), Some("allowlist")));
    p.policy.allow_paths.clear();

    p.policy.restored = vec![p.wt.clone()];
    assert_eq!(p.rules(), (Some("restored"), Some("restored")));
}

#[test]
fn what_git_would_lose_stays() {
    // Its commits are on no branch.
    let mut p = place();
    p.wait(31);
    git(&p.wt, &["checkout", "-q", "--detach"]);
    assert_eq!(p.whole(), "worktree-stale");
    git(&p.wt, &["commit", "-q", "--allow-empty", "-m", "detached"]);
    assert_eq!(p.whole(), "worktree-kept");
    assert!(may_remove_worktree(&p.wt).is_err());

    // A repository in it.
    let mut p = place();
    p.wait(31);
    let nested = p.wt.join("lib");
    fs::create_dir_all(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    assert_eq!(p.whole(), "worktree-kept");
}

#[test]
fn a_lock_keeps_the_worktree_unless_claude_left_it_behind() {
    let mut p = place();
    p.wait(31);
    let wt = p.wt.to_str().unwrap().to_string();
    for (reason, rule) in [
        ("on a USB stick", "worktree-kept"),
        ("", "worktree-kept"),
        (&format!("mine (pid {DEAD})"), "worktree-kept"),
        (&format!("claude session x (pid {ALIVE})"), "worktree-kept"),
        (&format!("claude session x (pid {DEAD})"), "worktree-stale"),
        ("claude session x", "worktree-kept"),
    ] {
        git(&p.main, &["worktree", "lock", "--reason", reason, &wt]);
        assert_eq!(p.whole(), rule, "{reason:?}");
        git(&p.main, &["worktree", "unlock", &wt]);
    }
}

#[test]
fn a_worktree_comes_back_from_the_trash_with_all_that_was_in_it() {
    let p = place();
    let status = git(&p.wt, &["status", "--porcelain"]);
    let trash = p.trash();

    let item = trash.put(&p.wt, &p.wt, 5, "").unwrap();
    assert!(item.is_worktree() && !p.wt.exists());
    // Neither git's own cleanup nor a full trash takes it.
    git(&p.main, &["worktree", "prune", "--expire=now"]);
    let day = Duration::from_secs(DAY);
    assert_eq!(trash.purge(day, 1).items, 0);
    assert!(item.time_left(day) > 6 * day);

    trash.restore(&item).unwrap();
    assert_eq!(git(&p.wt, &["status", "--porcelain"]), status);
    assert_eq!(fs::read_to_string(p.wt.join(".env")).unwrap(), "KEY=1");
    assert_eq!(fs::read_to_string(p.wt.join("a.txt")).unwrap(), "changed");
    assert!(git(&p.wt, &["log", "--oneline"]).contains("only here"));
    let list = git(&p.main, &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("locked"), "{list}");
    // The record of what is back goes one day, the worktree does not.
    trash.purge(Duration::ZERO, 0);
    assert!(p.wt.join("a.txt").exists());
}

#[test]
fn deleted_for_good_a_worktree_leaves_its_branch() {
    let gone = |p: &Place| {
        assert!(!p.wt.exists());
        let list = git(&p.main, &["worktree", "list", "--porcelain"]);
        assert!(!list.contains("agent-1"), "{list}");
        assert!(git(&p.main, &["log", "--oneline", "agent-1"]).contains("only here"));
        // The branch is free again.
        git(&p.main, &["checkout", "-q", "agent-1"]);
    };
    let p = place();
    let trash = p.trash();
    let item = trash.put(&p.wt, &p.wt, 5, "").unwrap();
    let done = trash.purge(Duration::ZERO, 0);
    assert_eq!((done.items, done.problems), (1, vec![]));
    assert!(!item.stored.exists());
    gone(&p);

    let p = place();
    remove_worktree(&p.wt).unwrap();
    gone(&p);
}

#[test]
fn a_new_worktree_in_the_old_place_survives_the_end_of_the_old_one() {
    let p = place();
    let trash = p.trash();
    trash.put(&p.wt, &p.wt, 5, "").unwrap();
    let wt = p.wt.to_str().unwrap();
    git(
        &p.main,
        &["worktree", "add", "-f", "-f", "-q", wt, "agent-1"],
    );
    trash.purge(Duration::ZERO, 0);
    assert!(p.wt.join("b.txt").exists());
    git(&p.wt, &["status"]);
}

#[test]
fn an_open_session_that_was_only_seen_there_keeps_the_worktree() {
    // As one from a terminal, which only its transcript names.
    let mut p = place();
    let (main, wt) = (p.main.clone(), p.wt.clone());
    p.wait(40);
    p.add_session("local_moved", &main, SessionState::Idle, 35);
    p.sessions[1].also_in = vec![wt];
    assert_eq!(p.rules(), (Some("artifacts-stale"), None));
    p.sessions[1].state = SessionState::Archived;
    assert_eq!(p.whole(), "worktree-stale");
}

#[test]
fn another_claude_directory_is_recognised_by_a_long_or_odd_path_too() {
    for name in ["\u{1F680}ship".to_string(), "x".repeat(150)] {
        let mut p = place();
        let wt = p.main.join(".claude/worktrees").join(&name);
        // Long enough to be cut, short enough for Windows.
        if git_can_add(&p.main, &wt) {
            p.wait(31);
            let units = wt.to_str().unwrap().encode_utf16().map(|u| {
                let c = char::from_u32(u.into()).filter(char::is_ascii_alphanumeric);
                c.unwrap_or('-')
            });
            let mut slug: String = units.collect();
            if slug.len() > 200 {
                slug.truncate(200);
                slug.push_str("-abc123");
            }
            let mut sessions = p.sessions();
            sessions.elsewhere_dirs.insert(slug);
            let found = p.find_among(&sessions);
            assert!(found.iter().all(|f| f.checkout != wt), "{name}");
        }
    }
}

fn git_can_add(main: &Path, wt: &Path) -> bool {
    let at = wt.to_str().unwrap();
    try_git(main, &["worktree", "add", "-q", "-b", "odd", at]).0
}

#[test]
fn commits_of_a_submodule_that_is_switched_off_keep_the_worktree() {
    let mut p = place();
    let sub = p.dir.path().join("sub");
    fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "-q", "-b", "main"]);
    git(&sub, &["commit", "-q", "--allow-empty", "-m", "s"]);
    let from = sub.to_str().unwrap();
    let allow = "protocol.file.allow=always";
    git(&p.wt, &["-c", allow, "submodule", "add", "-q", from, "lib"]);
    git(&p.wt, &["commit", "-q", "-m", "sub"]);
    p.wait(31);
    assert_eq!(p.whole(), "worktree-kept");
    git(&p.wt, &["submodule", "deinit", "-q", "-f", "lib"]);
    p.wait(31);
    assert_eq!(p.whole(), "worktree-kept");
}

#[test]
fn a_commit_or_checkout_counts_as_activity_and_an_unreadable_directory_as_now() {
    let mut p = place();
    p.wait(31);
    let head = p.main.join(".git/worktrees/agent-1/HEAD");
    let f = fs::File::options().append(true).open(head).unwrap();
    f.set_modified(p.now - Duration::from_secs(DAY)).unwrap();
    assert_eq!(p.rules(), (Some("artifacts-recent"), None));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = place();
        let closed = p.wt.join("closed");
        fs::create_dir(&closed).unwrap();
        p.wait(31);
        assert_eq!(p.whole(), "worktree-stale");
        fs::set_permissions(&closed, PermissionsExt::from_mode(0o000)).unwrap();
        let rules = p.rules();
        fs::set_permissions(&closed, PermissionsExt::from_mode(0o755)).unwrap();
        assert_eq!(rules, (Some("artifacts-recent"), None));
    }
}

#[test]
fn no_space_for_build_output_does_not_take_a_worktree() {
    let p = place();
    let trash = p.trash();
    trash.put(&p.wt, &p.wt, 5, "").unwrap();
    assert_eq!(trash.purge(Duration::from_secs(DAY), 0).items, 0);
    assert_eq!(trash.items().len(), 1);
}

#[test]
fn the_lock_of_a_move_that_failed_or_was_killed_does_not_stay() {
    // The record cannot be written: a directory has its name.
    let mut p = place();
    let trash = p.trash();
    fs::create_dir_all(p.dir.path().join("state")).unwrap();
    fs::write(p.dir.path().join("state/trash"), "a file").unwrap();
    assert!(trash.put(&p.wt, &p.wt, 5, "").is_err());
    assert!(!git(&p.main, &["worktree", "list", "--porcelain"]).contains("locked"));

    ghostsweep::git::lock_worktree(&p.wt).unwrap();
    p.wait(31);
    assert_eq!(p.whole(), "worktree-stale");
}

/// A record that cannot be written although the directory is there.
#[cfg(unix)]
#[test]
fn a_record_that_cannot_be_written_leaves_the_worktree_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let p = place();
    let dir = p.dir.path().join("state/trash");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, PermissionsExt::from_mode(0o555)).unwrap();
    let put = p.trash().put(&p.wt, &p.wt, 5, "");
    fs::set_permissions(&dir, PermissionsExt::from_mode(0o755)).unwrap();
    assert!(put.is_err() && p.wt.join("a.txt").exists());
    assert!(!git(&p.main, &["worktree", "list", "--porcelain"]).contains("locked"));
}

#[test]
fn a_stray_directory_in_the_old_place_does_not_block_the_branch() {
    let p = place();
    let trash = p.trash();
    trash.put(&p.wt, &p.wt, 5, "").unwrap();
    fs::create_dir_all(p.wt.join("build")).unwrap();
    let done = trash.purge(Duration::ZERO, 0);
    assert_eq!((done.items, done.problems), (1, vec![]));
    assert!(p.wt.join("build").exists());
    git(&p.main, &["checkout", "-q", "agent-1"]);
}

#[test]
fn a_worktree_in_another_one_comes_back_after_it() {
    let p = place();
    let trash = p.trash();
    let inner = p.wt.join(".claude/worktrees/in");
    git(&p.wt, &["worktree", "add", "-q", inner.to_str().unwrap()]);
    let inside = trash.put(&inner, &inner, 5, "").unwrap();
    let outer = trash.put(&p.wt, &p.wt, 5, "").unwrap();
    let refused = trash.restore(&inside).unwrap_err();
    assert!(refused.contains("first") && !p.wt.exists(), "{refused}");
    trash.restore(&outer).unwrap();
    trash.restore(&inside).unwrap();
    git(&p.wt, &["status"]);
    git(&inner, &["status"]);
}

#[cfg(unix)]
#[test]
fn a_directory_without_write_permission_goes_too() {
    use std::os::unix::fs::PermissionsExt;
    for for_good in [false, true] {
        let p = place();
        let closed = p.wt.join("gopath/mod");
        fs::create_dir_all(&closed).unwrap();
        fs::write(closed.join("x"), "x").unwrap();
        fs::set_permissions(&closed, PermissionsExt::from_mode(0o555)).unwrap();
        match for_good {
            true => remove_worktree(&p.wt).unwrap(),
            false => {
                let item = p.trash().put(&p.wt, &p.wt, 5, "").unwrap();
                let done = p.trash().purge(Duration::ZERO, 0);
                assert_eq!((done.items, done.problems), (1, vec![]));
                assert!(!item.stored.exists());
            }
        }
        assert!(!p.wt.exists());
    }
}

#[test]
fn a_worktree_that_would_not_work_is_not_brought_back() {
    // Git has forgotten it.
    let p = place();
    let trash = p.trash();
    let item = trash.put(&p.wt, &p.wt, 5, "").unwrap();
    let wt = p.wt.to_str().unwrap();
    git(&p.main, &["worktree", "remove", "-f", "-f", wt]);
    let refused = trash.restore(&item).unwrap_err();
    assert!(refused.contains(item.stored.to_str().unwrap()), "{refused}");
    // Another one has its name in git now.
    let other = canonical(p.dir.path()).join("agent-1");
    let at = other.to_str().unwrap();
    git(&p.main, &["worktree", "add", "-q", "-b", "fresh", at]);
    assert!(trash.restore(&item).is_err());
    trash.purge(Duration::ZERO, 0);
    git(&other, &["status"]);

    // The repository was moved.
    let p = place();
    let trash = p.trash();
    let item = trash.put(&p.wt, &p.wt, 5, "").unwrap();
    fs::rename(&p.main, p.dir.path().join("moved")).unwrap();
    assert!(trash.restore(&item).is_err());
    assert!(!p.main.exists() && item.stored.join("a.txt").exists());
}

#[test]
fn a_disk_that_is_away_for_a_while_loses_nothing() {
    let p = place();
    // A trash on the disk of the repository, as that of an external one.
    let trash = p.trash().with_bin(|path| {
        let bin = path.parent()?.join(match cfg!(windows) {
            true => "$Recycle.Bin/S-1-5-21-1",
            false => ".Trash",
        });
        fs::create_dir_all(&bin).ok()?;
        Some(bin)
    });
    let item = trash.put(&p.wt, &p.wt, 5, "").unwrap();
    assert!(item.stored.starts_with(&p.main), "{item:?}");
    let away = p.dir.path().join("away");
    fs::rename(&p.main, &away).unwrap();
    trash.purge(Duration::ZERO, 0);
    fs::rename(&away, &p.main).unwrap();
    assert_eq!(trash.items().len(), 1);
    trash.restore(&item).unwrap();
    git(&p.wt, &["status"]);
}

#[test]
fn a_worktree_that_a_person_took_out_of_the_trash_is_theirs_again() {
    let mut p = place();
    let trash = p.trash();
    let mut item = trash.put(&p.wt, &p.wt, 5, "").unwrap();
    fs::rename(&item.stored, &p.wt).unwrap();
    assert_eq!(trash.restored(), std::slice::from_ref(&p.wt));
    // Some days later the record goes, and the lock with it.
    let name = item.stored.file_name().unwrap().to_str().unwrap();
    let older = item.moved - 4 * DAY;
    let name = name.replace(&item.moved.to_string(), &older.to_string());
    item.stored = item.stored.with_file_name(name);
    item.moved = older;
    let record = p.dir.path().join("state/trash/1.json");
    fs::write(record, serde_json::to_string(&item).unwrap()).unwrap();
    trash.purge(Duration::from_secs(DAY), 1);
    assert!(!git(&p.main, &["worktree", "list", "--porcelain"]).contains("locked"));
    assert!(p.wt.join("a.txt").exists());
    p.wait(29);
    assert_eq!(p.rules().1, None);
}

#[test]
fn what_is_half_deleted_is_not_offered() {
    let p = place();
    let trash = p.trash();
    let mut item = trash.put(&p.wt, &p.wt, 5, "").unwrap();
    item.deleting = true;
    let record = p.dir.path().join("state/trash/1.json");
    fs::write(record, serde_json::to_string(&item).unwrap()).unwrap();
    assert!(trash.items().is_empty());
    assert_eq!(trash.purge(Duration::from_secs(DAY), 1).items, 1);
    assert!(!item.stored.exists());
}

const LOCAL: Reap = Reap {
    local: true,
    on_server: false,
};
const EVERYWHERE: Reap = Reap {
    local: true,
    on_server: true,
};

impl Place {
    /// The worktree in the trash for `days`.
    fn in_trash_for(&self, days: u64) -> Item {
        let mut item = self.trash().put(&self.wt, &self.wt, 5, "").unwrap();
        let older = item.moved - days * DAY;
        let name = item.stored.file_name().unwrap().to_str().unwrap();
        let stored = item
            .stored
            .with_file_name(name.replace(&item.moved.to_string(), &older.to_string()));
        fs::rename(&item.stored, &stored).unwrap();
        (item.stored, item.moved) = (stored, older);
        fs::write(self.record(), serde_json::to_string(&item).unwrap()).unwrap();
        item
    }

    fn record(&self) -> PathBuf {
        self.dir.path().join("state/trash/1.json")
    }

    fn purge(&self, reap: Reap) -> Purged {
        let trash = self.trash().with_branches(reap);
        trash.purge(Duration::from_secs(DAY), 1 << 30)
    }

    /// Who the user is in this repository.
    fn i_am(&self, email: &str) {
        git(&self.main, &["config", "user.email", email]);
    }

    fn has_branch(&self, name: &str) -> bool {
        let full = format!("refs/heads/{name}");
        try_git(&self.main, &["rev-parse", "-q", "--verify", &full]).0
    }

    /// A server with `main` and the branch of the worktree.
    fn push(&self) -> PathBuf {
        let server = self.dir.path().join("server.git");
        let path = server.to_str().unwrap();
        git(
            self.dir.path(),
            &["init", "-q", "--bare", "-b", "main", path],
        );
        git(&self.main, &["remote", "add", "origin", path]);
        git(&self.main, &["push", "-q", "-u", "origin", "main"]);
        git(&self.main, &["push", "-q", "-u", "origin", "agent-1"]);
        server
    }
}

const ME: &str = "t@example.invalid";

fn on_server(server: &Path) -> String {
    let dir = format!("--git-dir={}", server.display());
    git(server, &[&dir, "for-each-ref", "--format=%(refname:short)"])
}

#[test]
fn the_branch_goes_when_its_worktree_is_deleted_for_good() {
    let p = place();
    p.i_am(ME);
    let tip = git(&p.wt, &["rev-parse", "HEAD"]);
    p.in_trash_for(6);
    assert!(p.purge(LOCAL).branches.is_empty() && p.has_branch("agent-1"));

    let p = place();
    p.i_am(ME);
    p.in_trash_for(8);
    let done = p.purge(LOCAL);
    assert_eq!((done.items, done.problems), (1, vec![]));
    assert_eq!(done.branches.len(), 1);
    assert_eq!(done.branches[0].branch.name, "agent-1");
    assert_eq!(done.branches[0].branch.tip.len(), tip.trim().len());
    assert!(!p.has_branch("agent-1") && p.has_branch("main"));
    assert!(!p.record().exists());
}

#[test]
fn a_branch_stays_when_the_config_says_so_or_its_worktree_came_back() {
    let p = place();
    p.i_am(ME);
    p.in_trash_for(8);
    assert!(p.purge(Reap::default()).branches.is_empty());
    assert!(p.has_branch("agent-1") && !p.record().exists());

    let p = place();
    p.i_am(ME);
    let mut item = p.in_trash_for(8);
    p.trash().restore(&item).unwrap();
    item.restored = Some(item.moved);
    fs::write(p.record(), serde_json::to_string(&item).unwrap()).unwrap();
    assert!(p.purge(LOCAL).branches.is_empty() && !p.record().exists());
    assert!(p.has_branch("agent-1") && p.wt.join("a.txt").exists());
}

#[test]
fn a_trash_emptied_early_gives_the_branch_its_seven_days() {
    let p = place();
    p.i_am(ME);
    let item = p.in_trash_for(2);
    let trash = p.trash().with_branches(LOCAL);
    assert_eq!(trash.purge(Duration::ZERO, 0).items, 1);
    assert!(!item.stored.exists() && p.has_branch("agent-1"));
    assert!(trash.items().is_empty() && p.record().exists());
    // Git let go of it at once, so a person can use the branch.
    git(&p.main, &["branch", "-m", "agent-1", "x"]);
    git(&p.main, &["branch", "-m", "x", "agent-1"]);

    let old = Item {
        moved: item.moved - 6 * DAY,
        deleting: true,
        ..item.clone()
    };
    let name = format!("{}-{}", old.id, old.moved);
    let old = Item {
        stored: item.stored.with_file_name(name),
        ..old
    };
    fs::write(p.record(), serde_json::to_string(&old).unwrap()).unwrap();
    let done = trash.purge(Duration::ZERO, 0);
    assert_eq!((done.items, done.branches.len()), (0, 1));
    assert!(!p.has_branch("agent-1") && !p.record().exists());
}

#[test]
fn only_an_unused_branch_with_nothing_but_my_commits_goes() {
    let kept = |what: &str, change: &dyn Fn(&Place)| {
        let p = place();
        p.i_am(ME);
        change(&p);
        let name = git(&p.wt, &["branch", "--show-current"]);
        p.in_trash_for(8);
        if what == "moved" {
            git(&p.main, &["update-ref", "refs/heads/agent-1", "main"]);
        }
        if what == "used" {
            git(
                &p.main,
                &["worktree", "add", "-q", "-f", "../other", "agent-1"],
            );
        }
        let done = p.purge(EVERYWHERE);
        assert!(done.branches.is_empty(), "{what}");
        assert!(p.has_branch(name.trim()), "{what}");
    };
    kept("moved", &|_| {});
    kept("used", &|_| {});
    kept("of somebody else", &|p| p.i_am("me@example.invalid"));
    kept("one commit of somebody else", &|p| {
        let author = "--author=o <o@example.invalid>";
        git(
            &p.wt,
            &["commit", "-q", "--allow-empty", "-m", "theirs", author],
        );
        git(&p.wt, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    });
    for shared in ["dev", "release/2.0"] {
        kept(shared, &|p| {
            git(&p.wt, &["checkout", "-q", "-b", shared]);
        });
    }
    kept("the default of the server", &|p| {
        p.push();
        git(&p.main, &["remote", "set-head", "origin", "agent-1"]);
    });
}

#[test]
fn a_merged_branch_goes_whoever_wrote_the_commits() {
    let p = place();
    p.i_am("me@example.invalid");
    git(&p.main, &["merge", "-q", "agent-1"]);
    p.in_trash_for(8);
    assert_eq!(p.purge(LOCAL).branches.len(), 1);
    assert!(git(&p.main, &["log", "--oneline"]).contains("only here"));
}

#[test]
fn the_server_loses_the_branch_only_when_the_config_says_so() {
    for (reap, left) in [(LOCAL, "agent-1\nmain\n"), (EVERYWHERE, "main\n")] {
        let p = place();
        p.i_am(ME);
        let server = p.push();
        p.in_trash_for(8);
        let done = p.purge(reap);
        assert_eq!((done.waiting, done.problems), (vec![], vec![]));
        let remote = reap.on_server.then(|| "origin".to_string());
        assert_eq!(done.branches[0].remote, remote);
        assert!(!p.has_branch("agent-1"));
        assert_eq!(on_server(&server), left);
    }
}

#[test]
fn the_server_keeps_what_is_not_only_mine() {
    let kept = |what: &str, change: &dyn Fn(&Place, &Path)| {
        let p = place();
        p.i_am(ME);
        let server = p.push();
        change(&p, &server);
        let before = on_server(&server);
        p.in_trash_for(8);
        let done = p.purge(EVERYWHERE);
        assert_eq!(done.waiting, Vec::<String>::new(), "{what}");
        assert_eq!(done.branches[0].remote, None, "{what}");
        assert_eq!(on_server(&server), before, "{what}");
    };
    // Its upstream is `main`, and it was never pushed under its own name.
    kept("main", &|p, _| {
        git(&p.main, &["push", "-q", "origin", ":agent-1"]);
        git(&p.main, &["branch", "-q", "-u", "origin/main", "agent-1"]);
    });
    kept("somebody pushed more", &|p, server| {
        let clone = p.dir.path().join("clone");
        let (from, to) = (server.to_str().unwrap(), clone.to_str().unwrap());
        git(p.dir.path(), &["clone", "-q", "-b", "agent-1", from, to]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "more"]);
        git(&clone, &["push", "-q", "origin", "agent-1"]);
    });
    kept("the default there", &|_, server| {
        let dir = format!("--git-dir={}", server.display());
        git(
            server,
            &[&dir, "symbolic-ref", "HEAD", "refs/heads/agent-1"],
        );
    });
    kept("theirs, and merged", &|p, _| {
        git(&p.main, &["merge", "-q", "agent-1"]);
        git(&p.main, &["push", "-q", "origin", "main"]);
        p.i_am("me@example.invalid");
    });
}

#[test]
fn a_server_that_is_away_is_asked_again_for_some_days() {
    let p = place();
    p.i_am(ME);
    let server = p.push();
    let away = p.dir.path().join("away.git");
    fs::rename(&server, &away).unwrap();
    p.in_trash_for(8);
    let done = p.purge(EVERYWHERE);
    assert_eq!((done.waiting.len(), done.branches.len()), (1, 0));
    assert!(p.has_branch("agent-1") && p.record().exists());
    assert!(p.trash().items().is_empty());

    fs::rename(&away, &server).unwrap();
    let done = p.purge(EVERYWHERE);
    assert_eq!(done.branches[0].remote.as_deref(), Some("origin"));
    assert_eq!(on_server(&server), "main\n");

    let p = place();
    p.i_am(ME);
    fs::rename(p.push(), p.dir.path().join("away.git")).unwrap();
    p.in_trash_for(15);
    assert_eq!(p.purge(EVERYWHERE).waiting.len(), 1);
    assert!(p.has_branch("agent-1") && !p.record().exists());
}
