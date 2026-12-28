//! The interactive screen: `ghostsweep` with no arguments, or `ghostsweep ui`.
//!
//! [`app`] holds the state and the keys, [`view`] draws it, and the loop here
//! runs the jobs on worker threads so the screen never freezes.

pub mod app;
pub mod charts;
pub mod model;
pub mod view;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratatui::crossterm::event::{self, Event, KeyEventKind};

use app::{App, Facts, Job, Tab};

use crate::cleanups;
use crate::config::Config;
use crate::executor::SysControl;
use crate::log::{self, Log};
use crate::os::format_duration;
use crate::pass::{Assessment, Fresh, Setup, Summary, assess_all, execute, log_decisions, reap};
use crate::session::Sessions;
use crate::stats::Stats;
use crate::text::tilde;
use crate::trash::Trash;
use crate::trust::TrustStore;

/// How often the list refreshes by itself (without build output).
const REFRESH_EVERY: Duration = Duration::from_secs(15);

/// Reads the config anew, so that a job sees edits made since the last one.
pub type LoadSetup = Arc<dyn Fn() -> anyhow::Result<Setup> + Send + Sync>;

enum Update {
    /// `generation` is that of the last action when the look began: one that
    /// began before an action ended may show what the action has stopped.
    Seen {
        assessment: anyhow::Result<Box<Assessment>>,
        facts: anyhow::Result<Box<Facts>>,
        disk: bool,
        generation: u64,
    },
    Done(anyhow::Result<String>),
}

struct Worker {
    load: LoadSetup,
    config_path: PathBuf,
    tx: Sender<Update>,
    generation: u64,
    /// Refreshes under way: (light, with disk). One of each at most.
    looking: (bool, bool),
    acting: bool,
}

pub fn run(load: LoadSetup, config_path: PathBuf, tab: Tab) -> anyhow::Result<()> {
    let (tx, rx) = channel();
    let mut worker = Worker {
        load,
        config_path,
        tx,
        generation: 0,
        looking: (false, false),
        acting: false,
    };
    let mut app = App::default();
    app.tab = tab;
    let mut terminal = ratatui::init();
    only_this_thread_restores_the_terminal();
    // Processes first (about a second), then the slow walk through the worktrees.
    worker.start(Job::Refresh { disk: false }, &mut app);
    worker.start(Job::Refresh { disk: true }, &mut app);

    let result = event_loop(&mut terminal, &mut app, &mut worker, &rx);
    ratatui::restore();
    result
}

/// `ratatui::init` makes every panic restore the terminal. For this thread that
/// is right. A panic of a worker is caught and shown on the screen, which has
/// to stay, with the keys working.
fn only_this_thread_restores_the_terminal() {
    let screen = std::thread::current().id();
    let restore = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == screen {
            restore(info);
        }
    }));
}

/// Do a worker's `work`. A panic is an error like any other: without an answer
/// the screen would wait for it for ever, and not even close.
fn guarded<T>(work: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|panic| {
        let text = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied());
        Err(anyhow::anyhow!("internal error: {}", text.unwrap_or("?")))
    })
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    worker: &mut Worker,
    rx: &Receiver<Update>,
) -> anyhow::Result<()> {
    let mut last_look = Instant::now();
    loop {
        while let Ok(update) = rx.try_recv() {
            worker.take(update, app);
        }
        terminal.draw(|f| view::draw(f, app))?;
        // An action under way is finished first: a stop is TERM, a wait, then KILL.
        if app.quit && !worker.acting {
            return Ok(());
        }
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
            && let Some(job) = app.on_key(key)
        {
            worker.start(job, app);
        }
        if app.quit && worker.acting {
            app.message = "finishing the current action, then closing".into();
        }
        if last_look.elapsed() > REFRESH_EVERY {
            last_look = Instant::now();
            worker.start(Job::Refresh { disk: false }, app);
        }
    }
}

impl Worker {
    fn start(&mut self, job: Job, app: &mut App) {
        if let Job::Refresh { disk } = job {
            let looking = match disk {
                true => &mut self.looking.1,
                false => &mut self.looking.0,
            };
            if !std::mem::replace(looking, true) {
                self.look(disk);
            }
        } else if self.acting {
            app.message = "still working on the previous action".into();
        } else {
            self.acting = true;
            app.busy = Some(match job {
                Job::Clean => "cleaning up",
                Job::Stop { .. } => "stopping",
                Job::Restore(_) => "restoring",
                _ => "saving",
            });
            let (load, path, tx) = (
                Arc::clone(&self.load),
                self.config_path.clone(),
                self.tx.clone(),
            );
            std::thread::spawn(move || {
                let _ = tx.send(Update::Done(guarded(|| act(job, &load, &path))));
            });
        }
    }

    fn look(&self, disk: bool) {
        let (load, tx, generation) = (Arc::clone(&self.load), self.tx.clone(), self.generation);
        std::thread::spawn(move || {
            let assessment = guarded(|| {
                let mut setup = load()?;
                setup.scope.disk = disk;
                assess_all(&setup).map(Box::new)
            });
            let sessions = assessment.as_ref().ok().map(|a| &a.sessions);
            let facts = guarded(|| Ok(Box::new(facts(&load, sessions))));
            let _ = tx.send(Update::Seen {
                assessment,
                facts,
                disk,
                generation,
            });
        });
    }

    fn take(&mut self, update: Update, app: &mut App) {
        match update {
            Update::Seen {
                assessment,
                facts,
                disk,
                generation,
            } => {
                match disk {
                    true => self.looking.1 = false,
                    false => self.looking.0 = false,
                }
                if generation != self.generation {
                    self.start(Job::Refresh { disk }, app);
                    return;
                }
                match facts {
                    Ok(f) => app.show_facts(*f),
                    Err(e) => app.message = format!("cannot read the history: {e:#}"),
                }
                match assessment {
                    Ok(a) => app.show(*a, disk),
                    Err(e) => app.look_failed(format!("cannot look: {e:#}"), disk),
                }
            }
            Update::Done(result) => {
                self.acting = false;
                self.generation += 1;
                app.busy = None;
                app.message = match result {
                    Ok(done) => done,
                    Err(e) => format!("failed: {e:#}"),
                };
                self.start(Job::Refresh { disk: false }, app);
                self.start(Job::Refresh { disk: true }, app);
            }
        }
    }
}

/// Carry out a job and say what came of it.
fn act(job: Job, load: &LoadSetup, config_path: &std::path::Path) -> anyhow::Result<String> {
    match job {
        Job::Refresh { .. } => Ok(String::new()),
        Job::SetMode(mode) => {
            Config::set_mode(config_path, mode)?;
            Ok(format!("mode is now {}", mode.name()))
        }
        Job::Allow(e) => Ok(match Config::add_allow(config_path, e.key, &e.value)? {
            true => format!("allow.{} now has {:?}", e.key, e.value),
            false => format!("allow.{} already had {:?}", e.key, e.value),
        }),
        Job::Stop { items, session } => {
            let mut setup = load()?;
            setup.scope.disk = false;
            let look = assess_all(&setup)?;
            let items = model::still_stoppable(items, session.as_deref(), &look, &setup.policy)
                .map_err(|why| anyhow::anyhow!("nothing was stopped: {why}"))?;
            let mut summary = Summary::default();
            reap(
                &model::to_stop(items),
                "manual",
                &Log::open(log::default_path()),
                &mut SysControl::new()?,
                &mut Fresh::new(&setup),
                &mut summary,
            );
            Ok(match summary.did_something() || summary.failures > 0 {
                true => summary.line(),
                false => "already gone".into(),
            })
        }
        Job::Restore(item) => {
            // Not while a pass moves or deletes things there.
            let path = log::default_path();
            let _lock = log::PassLock::wait(path.as_deref());
            let trash = path.as_deref().map(Trash::of_log);
            match trash.filter(|t| t.items().contains(&item)) {
                None => anyhow::bail!("it is not in the trash any more"),
                Some(trash) => trash.restore(&item).map_err(anyhow::Error::msg)?,
            }
            Ok(format!(
                "restored {}",
                tilde(&item.path.display().to_string())
            ))
        }
        Job::Clean => {
            let _lock = log::PassLock::wait(log::default_path().as_deref());
            let setup = load()?;
            // The mode may have changed while the question was open, or another pass ran.
            model::may_clean(setup.config.mode).map_err(anyhow::Error::msg)?;
            let trust = TrustStore::default_path()
                .ok_or_else(|| anyhow::anyhow!("cannot find the config directory"))
                .and_then(|p| TrustStore::load(&p))?;
            let log = Log::open(log::default_path());
            let a = assess_all(&setup)?;
            log_decisions(&a, &log, setup.config.mode.name(), true);
            Ok(execute(a, &setup, &trust, &log, &mut SysControl::new()?)?.line())
        }
    }
}

fn facts(load: &LoadSetup, sessions: Option<&Sessions>) -> Facts {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let path = log::default_path();
    let history = path.as_deref().map(log::history).unwrap_or_default();
    let stats = Stats::new(&history, now);
    let cleaned = cleanups::sections(&history, sessions.unwrap_or(&Sessions::default()), now);
    let last_pass = path
        .as_deref()
        .and_then(log::last_pass)
        .map(|ts| format_duration(Duration::from_secs(now.saturating_sub(ts))));
    let config = load().map(|s| s.config).unwrap_or_default();
    let mut trash = path
        .as_deref()
        .map(|p| Trash::of_log(p).items())
        .unwrap_or_default();
    trash.reverse();
    Facts {
        mode: config.mode,
        trash,
        trash_for: config.trash_for().unwrap_or_default(),
        timer: crate::install::is_installed(),
        last_pass,
        cleaned,
        stats,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assess::{Decision, Judged, Ownership, Policy, Verdict};
    use crate::claude::ClaudePaths;
    use crate::config::Mode;
    use crate::disk::ArtifactFinding;
    use crate::pass::Scope;
    use crate::rule::Rule;

    /// A machine without sessions, and none of the real one's processes.
    fn nothing_in(dir: &std::path::Path) -> LoadSetup {
        let paths = ClaudePaths {
            desktop_sessions: dir.join("desktop"),
            registry: dir.join("registry"),
            projects: dir.join("projects"),
            other_projects: vec![],
        };
        Arc::new(move || {
            Ok(Setup {
                config: Config::default(),
                policy: Policy::default(),
                paths: paths.clone(),
                scope: Scope {
                    only_under: Some(u32::MAX),
                    docker: false,
                    disk: false,
                    ..Default::default()
                },
            })
        })
    }

    fn worker(load: LoadSetup) -> (Worker, Receiver<Update>) {
        let (tx, rx) = channel();
        let worker = Worker {
            load,
            config_path: PathBuf::new(),
            tx,
            generation: 0,
            looking: (false, false),
            acting: false,
        };
        (worker, rx)
    }

    fn next(rx: &Receiver<Update>) -> Update {
        rx.recv_timeout(Duration::from_secs(60))
            .expect("a worker always answers")
    }

    fn seen(generation: u64) -> Update {
        Update::Seen {
            assessment: Ok(Box::default()),
            facts: Ok(Box::default()),
            disk: false,
            generation,
        }
    }

    #[test]
    fn a_look_that_panics_is_shown_and_the_next_one_starts() {
        let (mut worker, rx) = worker(Arc::new(|| panic!("broken record")));
        let mut app = App::default();
        for _ in 0..2 {
            worker.start(Job::Refresh { disk: false }, &mut app);
            assert!(worker.looking.0);
            worker.take(next(&rx), &mut app);
            assert!(!worker.looking.0);
            assert!(app.message.contains("broken record"), "{}", app.message);
            app.message.clear();
        }
    }

    /// The environment says where the lock is, and the real one may be held by a
    /// pass on this computer. So the test `name` runs again, in a process with a
    /// state directory of its own: there this gives that directory.
    fn with_own_lock(name: &str) -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("GHOSTSWEEP_TEST_ISOLATED") {
            return Some(dir.into());
        }
        let dir = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("ui::tests::{name}")])
            .env("GHOSTSWEEP_TEST_ISOLATED", dir.path())
            .env("XDG_STATE_HOME", dir.path())
            .env("LOCALAPPDATA", dir.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("1 passed"), "{text}");
        None
    }

    #[test]
    fn an_action_that_panics_is_shown_and_does_not_keep_the_screen_open() {
        let name = "an_action_that_panics_is_shown_and_does_not_keep_the_screen_open";
        if with_own_lock(name).is_none() {
            return;
        }
        let (mut worker, rx) = worker(Arc::new(|| panic!("broken config")));
        let mut app = App::default();
        worker.start(Job::Clean, &mut app);
        assert!(worker.acting && app.busy.is_some());
        worker.take(next(&rx), &mut app);
        // The loop closes on `q` once nothing is acting.
        assert!(!worker.acting && app.busy.is_none());
        assert!(app.message.contains("broken config"), "{}", app.message);
    }

    #[test]
    fn a_look_that_began_before_an_action_ended_is_not_shown() {
        let (mut worker, _rx) = worker(Arc::new(|| anyhow::bail!("not needed")));
        let mut app = App::default();
        worker.generation = 1;
        worker.looking.0 = true;
        worker.take(seen(0), &mut app);
        assert!(!app.seen, "it may show what the action has stopped");
        assert!(worker.looking.0, "another look began instead");

        worker.take(seen(1), &mut app);
        assert!(app.seen);
    }

    #[test]
    fn a_pass_waits_its_turn_and_does_not_run_in_dry_run_mode() {
        let Some(dir) = with_own_lock("a_pass_waits_its_turn_and_does_not_run_in_dry_run_mode")
        else {
            return;
        };
        let load = nothing_in(&dir);
        assert_eq!(load().unwrap().config.mode, Mode::DryRun);
        let (mut worker, rx) = worker(load);
        let before = log::PassLock::wait(log::default_path().as_deref());

        worker.start(Job::Clean, &mut App::default());
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(before);
        let Update::Done(Err(why)) = next(&rx) else {
            panic!("a pass ran in dry-run mode");
        };
        assert!(why.to_string().contains("dry-run"), "{why}");
    }

    #[test]
    fn only_a_panic_of_the_screens_own_thread_restores_the_terminal() {
        let restored = Arc::new(std::sync::Mutex::new(Vec::new()));
        let by = Arc::clone(&restored);
        let old = std::panic::take_hook();
        // Tests beside this one may panic too, so it notes whose panic it was.
        std::panic::set_hook(Box::new(move |_| {
            by.lock().unwrap().push(std::thread::current().id());
        }));
        only_this_thread_restores_the_terminal();

        let worker = std::thread::spawn(|| {
            let _ = guarded::<()>(|| panic!("a worker"));
            std::thread::current().id()
        });
        let worker = worker.join().unwrap();
        let _ = guarded::<()>(|| panic!("the screen"));

        std::panic::set_hook(old);
        let restored = restored.lock().unwrap();
        assert!(restored.contains(&std::thread::current().id()));
        assert!(!restored.contains(&worker));
    }

    #[test]
    fn a_stop_that_is_refused_by_the_fresh_look_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let item = model::Item::Dir(ArtifactFinding {
            checkout: dir.path().into(),
            path: dir.path().join("build"),
            bytes: 1,
            judged: Judged {
                ownership: Ownership {
                    owner: "local_a".into(),
                    owner_title: None,
                    owner_cwd: None,
                    owner_state: "archived".into(),
                    shared: false,
                },
                decision: Decision::new(Verdict::Reap, Rule::ArtifactsStale, "because"),
                last_activity: None,
            },
        });
        let job = Job::Stop {
            items: vec![item],
            session: None,
        };
        // No session is known to have ended in this checkout.
        let why = act(job, &nothing_in(dir.path()), dir.path()).unwrap_err();
        let why = why.to_string();
        assert!(why.contains("nothing was stopped"), "{why}");
        assert!(why.contains("in use again"), "{why}");
    }
}
