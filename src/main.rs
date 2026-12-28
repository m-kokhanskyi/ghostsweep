use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand};

use ghostsweep::claude::{ClaudePaths, load_sessions};
use ghostsweep::cleanups;
use ghostsweep::config::{Config, Mode, TRASH_FOR, TRASH_LIMIT};
use ghostsweep::executor::SysControl;
use ghostsweep::install::{self, Invocation};
use ghostsweep::log::{self, Log};
use ghostsweep::notify::notify;
use ghostsweep::os::{format_duration, parse_duration};
use ghostsweep::pass::{Scope, Setup, assess_all, execute, log_decisions};
use ghostsweep::report::{ReportOptions, render};
use ghostsweep::stats::Stats;
use ghostsweep::telemetry::{self, Problem, Telemetry};
use ghostsweep::text::printable;
use ghostsweep::trash::Trash;
use ghostsweep::trust::TrustStore;
use ghostsweep::ui::app::Tab;
use ghostsweep::update::{self, Releases, Version};

#[derive(Parser)]
#[command(
    version,
    about = "Find and clean up resources left behind by dead AI agent sessions"
)]
struct Cli {
    /// Config file (default: ~/.config/ghostsweep/config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Test isolation: only consider processes descended from this PID.
    #[arg(long, global = true, hide = true)]
    only_under: Option<u32>,
    /// Test isolation: leave docker alone.
    #[arg(long, global = true, hide = true)]
    no_docker: bool,
    /// Test isolation: only compose projects whose name starts with this.
    #[arg(long, global = true, hide = true)]
    compose_prefix: Option<String>,
    /// Without a command, the interactive screen opens (in a terminal).
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Clone, Copy)]
enum HookEvent {
    /// Claude Code SessionEnd: clean up the ending session in the background and return at once.
    SessionEnd,
}

#[derive(Subcommand)]
enum Command {
    /// Interactive screen: sessions, their resources, and what was cleaned. The default in a terminal.
    Ui,
    /// Show processes grouped by session and the other resources by kind, and why each would or would not be reaped.
    Status {
        /// Also list kept resources.
        #[arg(long)]
        all: bool,
    },
    /// One cleanup pass. In dry-run mode (until `install` or `enable`) nothing is changed.
    Run {
        /// Only print what would be reaped, whatever the mode.
        #[arg(long)]
        dry_run: bool,
        /// Only this session's resources (host or CLI session id).
        #[arg(long)]
        session: Option<String>,
        /// The timer started it: look for a release too, once a day.
        #[arg(long, hide = true)]
        timer: bool,
    },
    /// Entry point for agent hooks (reads the hook's JSON on stdin).
    Hook {
        #[command(subcommand)]
        event: HookEvent,
    },
    /// Switch to auto mode: `run` cleans up.
    Enable,
    /// Turn cleaning on and install the timer that runs `run` every `interval` (launchd / systemd
    /// / Task Scheduler). Cleaning stays off after `disable`.
    Install,
    /// Remove the timer.
    Uninstall,
    /// Switch back to dry-run mode.
    Disable,
    /// Allow the teardown declared in a repository's .ghostsweep.toml, as it is now.
    Trust { repo: PathBuf },
    /// Withdraw trust from a repository.
    Untrust { repo: PathBuf },
    /// Bring back build output that a pass deleted.
    Restore {
        /// Its number in `trash`, its path, or a directory around it (a whole worktree).
        #[arg(required = true)]
        what: Vec<String>,
    },
    /// List the deleted build output that can still be brought back.
    Trash {
        /// Delete all of it for good, now.
        #[arg(long)]
        empty: bool,
    },
    /// Install the latest release now. The timer does it by itself once a day.
    Update,
    /// Show how much was cleaned up: today, in 7 days and in all.
    Stats,
    /// What was cleaned from which session. A click on a notification opens this.
    Cleaned,
    /// Show what was done and why.
    Log {
        /// Only entries newer than this (e.g. 1h, 2d). Default: 7d.
        #[arg(long, default_value = "7d")]
        since: String,
        /// Also list every resource that was kept or reported, pass by pass.
        #[arg(long)]
        all: bool,
    },
    /// Test helper: sleep for N seconds (a non-platform binary whose env is readable).
    #[command(name = "__sleep", hide = true)]
    Sleep { secs: u64 },
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Command::Ui => "ui",
            Command::Status { .. } => "status",
            Command::Run { .. } => "run",
            Command::Hook { .. } => "hook",
            Command::Enable => "enable",
            Command::Install => "install",
            Command::Uninstall => "uninstall",
            Command::Disable => "disable",
            Command::Trust { .. } => "trust",
            Command::Untrust { .. } => "untrust",
            Command::Restore { .. } => "restore",
            Command::Trash { .. } => "trash",
            Command::Update => "update",
            Command::Stats => "stats",
            Command::Cleaned => "cleaned",
            Command::Log { .. } => "log",
            Command::Sleep { .. } => "sleep",
        }
    }
}

fn main() -> ExitCode {
    // The test helper stands for a process of a session. Windows shows others
    // the environment as it is now, not as it was at the start.
    if std::env::args_os().nth(1).is_none_or(|a| a != "__sleep") {
        for var in ghostsweep::snapshot::MARKER_VARS {
            // SAFETY: first thing in main, before any thread exists.
            unsafe { std::env::remove_var(var) };
        }
    }
    let cli = Cli::parse();
    let telemetry = telemetry(&cli);
    let name = cli.command.as_ref().map_or("ui", Command::name);
    if let Some(t) = &telemetry {
        t.clone().watch_panics(name);
    }
    let done = std::panic::catch_unwind(AssertUnwindSafe(|| real_main(&cli, telemetry.as_ref())));
    let code = match done {
        Ok(Ok(code)) => code,
        // The hook has shown it. As Rust exits after a panic.
        Err(_) => ExitCode::from(101),
        Ok(Err(e)) => {
            // By hand it is most often a mistake in what was typed.
            if let (Some(t), true) = (&telemetry, by_timer(&cli)) {
                t.problem(&Problem::of_error(&e), name);
            }
            eprintln!("ghostsweep: {}", printable(&format!("{e:#}")));
            ExitCode::from(1)
        }
    };
    // After a failed pass too: the next release may be what repairs it.
    if by_timer(&cli) && cli.only_under.is_none() {
        update_daily(&cli, telemetry.as_ref());
    }
    code
}

/// Told by a flag: the console that Windows gives the task looks like a terminal.
fn by_timer(cli: &Cli) -> bool {
    matches!(cli.command, Some(Command::Run { timer: true, .. }))
}

/// None also when the config cannot be read: it may say no.
fn telemetry(cli: &Cli) -> Option<Telemetry> {
    let config = Config::load(&config_path(&cli.config).ok()?).ok()?;
    let state = log::default_path()?.parent()?.to_path_buf();
    Telemetry::new(&config, state, cli.only_under.is_some())
}

/// A path for the terminal.
fn shown(path: &std::path::Path) -> String {
    printable(&path.display().to_string()).into_owned()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn config_path(cli: &Option<PathBuf>) -> anyhow::Result<PathBuf> {
    cli.clone()
        .or_else(Config::default_path)
        .ok_or_else(|| anyhow::anyhow!("cannot find the config directory"))
}

fn trust_store() -> anyhow::Result<TrustStore> {
    let path = TrustStore::default_path()
        .ok_or_else(|| anyhow::anyhow!("cannot find the config directory"))?;
    TrustStore::load(&path)
}

/// The main checkout of the repository that contains `dir`.
fn repo_root(dir: &std::path::Path) -> anyhow::Result<PathBuf> {
    ghostsweep::git::checkout(dir)
        .map(|c| c.repo_root)
        .ok_or_else(|| anyhow::anyhow!("{} is not inside a git repository", dir.display()))
}

/// Read the SessionEnd hook input and start `run --session <id>` detached, so
/// the hook returns within its time budget. The run applies the full policy.
fn spawn_session_run(cli: &Cli) -> anyhow::Result<()> {
    use std::io::Read;
    use std::process::Stdio;
    #[derive(serde::Deserialize)]
    struct HookInput {
        session_id: String,
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let HookInput { session_id } = serde_json::from_str(&input)?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["run", "--session", &session_id]);
    if let Some(c) = &cli.config {
        cmd.arg("--config").arg(c);
    }
    if let Some(pid) = cli.only_under {
        cmd.args(["--only-under", &pid.to_string()]);
    }
    if cli.no_docker {
        cmd.arg("--no-docker");
    }
    if let Some(prefix) = &cli.compose_prefix {
        cmd.args(["--compose-prefix", prefix]);
    }
    for var in ghostsweep::snapshot::MARKER_VARS {
        cmd.env_remove(var);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn()?;
    Ok(())
}

/// What a command may look at: the whole machine, unless a hidden test flag narrows it.
fn scope(cli: &Cli, session: Option<String>) -> Scope {
    Scope {
        session,
        only_under: cli.only_under,
        docker: !cli.no_docker,
        compose_prefix: cli.compose_prefix.clone(),
        ..Scope::default()
    }
}

fn load_setup(config_path: &std::path::Path, scope: Scope) -> anyhow::Result<Setup> {
    let config = Config::load(config_path)?;
    let mut policy = config.policy()?;
    policy.restored = trash().map(|t| t.restored()).unwrap_or_default();
    Ok(Setup {
        policy,
        paths: ClaudePaths::detect()
            .ok_or_else(|| anyhow::anyhow!("cannot find the home directory"))?,
        scope,
        config,
    })
}

/// Ask on the terminal for the limits that the config does not name yet, each
/// with its default. An agent writes these keys itself and is not asked.
fn ask_for_limits(path: &std::path::Path) -> anyhow::Result<()> {
    let config = Config::load(path)?;
    // The key, whether it is set, the question, the default, the unit of a bare number.
    let questions = [
        (
            "idle_threshold",
            config.idle_threshold.is_some(),
            "After how long without activity does an open session count as dead?",
            "24h",
            "h",
        ),
        (
            "archived_disk_threshold",
            config.archived_disk_threshold.is_some(),
            "How long to keep the build output of an archived or deleted session?",
            "1h",
            "h",
        ),
        (
            "disk_threshold",
            config.disk_threshold.is_some(),
            "And of a session that was only left idle?",
            "3d",
            "d",
        ),
        (
            "worktree_threshold",
            config.worktree_threshold.is_some(),
            "After how long to remove a worktree that nobody uses?",
            "30d",
            "d",
        ),
        (
            "simulator_threshold",
            config.simulator_threshold.is_some() || !cfg!(target_os = "macos"),
            "After how long to shut down an iOS simulator that nobody uses?",
            "24h",
            "h",
        ),
        (
            "trash_for",
            config.trash_for.is_some(),
            "How long can deleted build output be brought back from the trash?",
            TRASH_FOR,
            "h",
        ),
        (
            "trash_limit",
            config.trash_limit.is_some(),
            "How much disk space may it take there? Past that the oldest goes first.",
            TRASH_LIMIT,
            "GB",
        ),
    ];
    let open: Vec<_> = questions.into_iter().filter(|q| !q.1).collect();
    if !open.is_empty() {
        println!("A few limits. Press Enter to take the value in brackets.");
    }
    for (key, _, question, default, unit) in open {
        loop {
            print!("{question} [{default}] ");
            std::io::Write::flush(&mut std::io::stdout())?;
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            let answer = match line.trim() {
                "" => default.to_string(),
                n if n.bytes().all(|b| b.is_ascii_digit()) => format!("{n}{unit}"),
                text => text.to_string(),
            };
            match Config::set(path, key, answer.as_str()) {
                Ok(()) => break,
                // Nothing more will be typed.
                Err(e) if line.is_empty() => return Err(e),
                Err(e) => println!("{}", printable(&format!("{e:#}"))),
            }
        }
    }
    Ok(())
}

fn update(telemetry: Option<&Telemetry>) -> anyhow::Result<()> {
    let exe = update::own_copy(&std::env::current_exe()?).map_err(anyhow::Error::msg)?;
    let (releases, current) = (Releases::default(), Version::current());
    match releases.latest()? {
        Some(latest) if latest > current => {
            releases.install(latest, &exe)?;
            println!("updated {current} to {latest}");
            if let Some(t) = telemetry {
                t.updated();
            }
        }
        Some(_) => println!("{current} is the latest version"),
        None => println!("there is no release yet"),
    }
    Ok(())
}

/// What the timer does after a pass. A problem here is not one of the pass.
fn update_daily(cli: &Cli, telemetry: Option<&Telemetry>) {
    // A config that cannot be read may say no.
    let config = config_path(&cli.config).and_then(|p| Config::load(&p));
    let Some(config) = config.ok().filter(Config::auto_update) else {
        return;
    };
    let done = std::env::current_exe()
        .map_err(anyhow::Error::from)
        .and_then(|exe| {
            let log = log::default_path();
            let log = log.ok_or_else(|| anyhow::anyhow!("cannot find the state directory"))?;
            let stamp = log.with_file_name("update-checked");
            let current = Version::current();
            update::daily(&Releases::default(), current, &exe, &stamp, unix_now())
        });
    match done {
        Ok(None) => {}
        Ok(Some(version)) => {
            println!("updated to {version}");
            if let Some(t) = telemetry {
                t.updated();
            }
            if config.notify() {
                notify(&format!("Updated to {version}"), "ghostsweep is up to date");
            }
        }
        Err(e) => {
            eprintln!("ghostsweep: no update: {}", printable(&format!("{e:#}")));
            if let Some(t) = telemetry {
                t.problem(&Problem::of_error(&e), "update");
            }
        }
    }
}

fn trash() -> anyhow::Result<Trash> {
    let log = log::default_path();
    let log = log.ok_or_else(|| anyhow::anyhow!("cannot find the state directory"))?;
    Ok(Trash::of_log(&log))
}

/// Bring back every item that one of `what` names.
fn restore(what: &[String]) -> anyhow::Result<ExitCode> {
    let _lock = log::PassLock::wait(log::default_path().as_deref());
    let trash = trash()?;
    // The latest first: of two that were in one place, it is the one wanted.
    let items: Vec<_> = trash.items().into_iter().rev().collect();
    let mut code = ExitCode::SUCCESS;
    for name in what {
        let id = name.parse::<u64>().ok();
        let around = ghostsweep::os::canonical(&std::path::absolute(name)?);
        let mut back: Vec<&std::path::Path> = Vec::new();
        let mut found = false;
        for item in &items {
            let is_meant = match id {
                Some(id) => item.id == id,
                None => item.path.starts_with(&around),
            };
            if !is_meant || back.contains(&item.path.as_path()) {
                continue;
            }
            found = true;
            match trash.restore(item) {
                Ok(()) => {
                    back.push(&item.path);
                    println!("restored {}", shown(&item.path));
                }
                Err(e) => {
                    eprintln!("ghostsweep: {}: {}", item.id, printable(&e));
                    code = ExitCode::from(1);
                }
            }
        }
        if !found {
            eprintln!(
                "ghostsweep: nothing in the trash is {}; see `ghostsweep trash`",
                printable(name)
            );
            code = ExitCode::from(1);
        }
    }
    Ok(code)
}

/// Delete for good what is in the trash for longer than `keep`, and the oldest
/// past `limit` bytes. False when something could not be deleted.
fn purge(config: &Config, keep: Duration, limit: u64) -> anyhow::Result<bool> {
    let done = trash()?.with_branches(config.branches()).purge(keep, limit);
    if done.items > 0 {
        let size = ghostsweep::text::format_bytes(done.bytes);
        println!(
            "Emptied from the trash: {} folders, freed {size}",
            done.items
        );
    }
    let log = Log::open(log::default_path());
    for deleted in &done.branches {
        let (name, tip) = (&deleted.branch.name, &deleted.branch.tip);
        let also = deleted.remote.as_ref();
        let also = also.map_or(String::new(), |r| format!(", also on {r}"));
        let subject = log::Subject {
            resource: format!("{name} {tip}"),
            kind: log::Kind::Branch,
            name: format!("{name} {tip}"),
            owner: "",
            title: None,
            rule: ghostsweep::rule::Rule::BranchStale,
            reason: &format!("of the worktree {}", deleted.worktree.display()),
        };
        let result = (log::Effect::Done, format!("deleted{also}"));
        log.write(&log::Entry::new(
            config.mode.name(),
            &subject,
            log::Action::DeleteBranch,
            result,
        ));
        println!(
            "{}",
            printable(&format!("Deleted the branch {name} (was {tip}){also}"))
        );
    }
    for problem in done.waiting.iter().chain(&done.problems) {
        eprintln!("ghostsweep: {}", printable(problem));
    }
    Ok(done.problems.is_empty())
}

fn interactive() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::io::stdin().is_terminal()
}

fn open_ui(cli: &Cli, tab: Tab) -> anyhow::Result<ExitCode> {
    let path = config_path(&cli.config)?;
    let (scope, config) = (scope(cli, None), path.clone());
    let load = std::sync::Arc::new(move || load_setup(&config, scope.clone()));
    ghostsweep::ui::run(load, path, tab)?;
    Ok(ExitCode::SUCCESS)
}

fn real_main(cli: &Cli, telemetry: Option<&Telemetry>) -> anyhow::Result<ExitCode> {
    let Some(command) = &cli.command else {
        if interactive() {
            return open_ui(cli, Tab::Resources);
        }
        <Cli as clap::CommandFactory>::command().print_help()?;
        return Ok(ExitCode::from(2));
    };
    match command {
        Command::Ui => return open_ui(cli, Tab::Resources),
        Command::Sleep { secs } => {
            std::thread::sleep(Duration::from_secs(*secs));
            return Ok(ExitCode::SUCCESS);
        }
        Command::Enable | Command::Disable => {
            let mode = if matches!(command, Command::Enable) {
                Mode::Auto
            } else {
                Mode::DryRun
            };
            let path = config_path(&cli.config)?;
            Config::set_mode(&path, mode)?;
            println!("mode = \"{}\" in {}", mode.name(), shown(&path));
            return Ok(ExitCode::SUCCESS);
        }
        Command::Install => {
            let path = config_path(&cli.config)?;
            if interactive() {
                ask_for_limits(&path)?;
            }
            let config = Config::enable_unless_set(&path)?;
            if telemetry::do_not_track() && config.telemetry.is_none() {
                // The timer does not have this variable.
                Config::set(&path, "telemetry", false)?;
            }
            let state = log::default_path()
                .and_then(|p| p.parent().map(PathBuf::from))
                .ok_or_else(|| anyhow::anyhow!("cannot find the state directory"))?;
            let how = Invocation::current(cli.config.as_deref())?;
            let what = install::install(&how, config.interval()?, &state)?;
            println!(
                "installed {what}, every {}",
                format_duration(config.interval()?)
            );
            // The timer works without it; notifications then come from Script Editor.
            match install::install_app(&how) {
                Ok(Some(app)) => println!("installed {} (shows notifications)", shown(&app)),
                Ok(None) => {}
                Err(e) => eprintln!(
                    "ghostsweep: no app for notifications: {}",
                    printable(&format!("{e:#}"))
                ),
            }
            println!(
                "{}",
                match config.mode {
                    Mode::Auto => "cleaning is on; `ghostsweep disable` turns it off",
                    Mode::DryRun => "mode is dry-run: passes only report until `ghostsweep enable`",
                }
            );
            if let Some(t) = telemetry {
                println!(
                    "it sends error reports and usage numbers to its developers, never your \
                     paths, names or commands. To turn that off, write telemetry = false in {}",
                    shown(&path)
                );
                t.installed();
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Uninstall => {
            println!("{}", install::uninstall()?);
            if let Some(t) = telemetry {
                t.uninstalled();
            }
            if !trash()?.items().is_empty() {
                println!("the trash stays: `ghostsweep trash --empty` deletes it");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Trust { repo } => {
            let root = repo_root(repo)?;
            let mut store = trust_store()?;
            let hash = store.trust(&root)?;
            store.save()?;
            println!("trusted {} (sha256 {})", shown(&root), &hash[..12]);
            return Ok(ExitCode::SUCCESS);
        }
        Command::Untrust { repo } => {
            let root = repo_root(repo)?;
            let mut store = trust_store()?;
            let removed = store.untrust(&root);
            store.save()?;
            println!(
                "{} {}",
                if removed {
                    "untrusted"
                } else {
                    "was not trusted:"
                },
                shown(&root)
            );
            return Ok(ExitCode::SUCCESS);
        }
        Command::Restore { what } => return restore(what),
        Command::Trash { empty: true } => {
            let _lock = log::PassLock::wait(log::default_path().as_deref());
            let config = Config::load(&config_path(&cli.config)?)?;
            return Ok(match purge(&config, Duration::ZERO, 0)? {
                true => ExitCode::SUCCESS,
                false => ExitCode::from(1),
            });
        }
        Command::Trash { empty: false } => {
            let keep = Config::load(&config_path(&cli.config)?)?.trash_for()?;
            let items = trash()?.items();
            for item in &items {
                println!("{}", printable(&item.line(keep)));
            }
            match items.is_empty() {
                true => println!("The trash is empty."),
                false => println!("\nBring one back: ghostsweep restore <number or path>"),
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Update => {
            update(telemetry)?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Stats => {
            let path = log::default_path()
                .ok_or_else(|| anyhow::anyhow!("cannot find the state directory"))?;
            for line in Stats::new(&log::history(&path), unix_now()).lines() {
                println!("{line}");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Cleaned => {
            if interactive() {
                return open_ui(cli, Tab::Cleaned);
            }
            let path = log::default_path()
                .ok_or_else(|| anyhow::anyhow!("cannot find the state directory"))?;
            let sessions = ClaudePaths::detect()
                .map(|p| load_sessions(&p, &|_| false))
                .unwrap_or_default();
            let list = cleanups::sections(&log::history(&path), &sessions, unix_now());
            print!("{}", cleanups::text(&list));
            return Ok(ExitCode::SUCCESS);
        }
        Command::Log { since, all } => {
            let since = SystemTime::now()
                .checked_sub(parse_duration(since)?)
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let path = log::default_path()
                .ok_or_else(|| anyhow::anyhow!("cannot find the state directory"))?;
            let entries = log::read_since(&path, since);
            let mut shown = 0;
            for e in entries.iter().filter(|e| *all || e.is_action()) {
                shown += 1;
                println!("{}", e.line());
            }
            if shown == 0 {
                println!("nothing was cleaned up in this period");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Hook {
            event: HookEvent::SessionEnd,
        } => {
            spawn_session_run(cli)?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Status { .. } | Command::Run { .. } => {}
    }

    let session = match command {
        Command::Run { session, .. } => session.clone(),
        _ => None,
    };
    let load = || load_setup(&config_path(&cli.config)?, scope(cli, session.clone()));
    let mut setup = load()?;
    let will_act =
        matches!(command, Command::Run { dry_run: false, .. }) && setup.config.mode == Mode::Auto;
    // Before looking, so that this pass does not judge what another is cleaning.
    let lock = will_act.then(|| log::PassLock::wait(log::default_path().as_deref()));
    if will_act {
        // The wait may take minutes, and somebody may have disabled it meanwhile.
        setup = load()?;
    }
    let started = unix_now();
    let mut uncertain = will_act
        && setup.config.mode == Mode::Auto
        && !purge(
            &setup.config,
            setup.config.trash_for()?,
            setup.config.trash_limit()?,
        )?;
    let assessment = assess_all(&setup)?;
    uncertain |= assessment.is_uncertain();

    let mode = setup.config.mode;
    let (title, all, act) = match command {
        Command::Status { all } => (format!("status (mode: {})", mode.name()), *all, false),
        Command::Run { dry_run, .. } if *dry_run || mode == Mode::DryRun => (
            "run (dry-run): nothing is changed".to_string(),
            false,
            false,
        ),
        Command::Run { .. } => ("run (auto)".to_string(), false, true),
        _ => unreachable!(),
    };
    print!("{}", render(&assessment, &ReportOptions { all, title }));

    if matches!(command, Command::Run { .. }) {
        log_decisions(
            &assessment,
            &Log::open(log::default_path()),
            mode.name(),
            act,
        );
    }
    if act {
        let log = Log::open(log::default_path());
        let summary = execute(
            assessment,
            &setup,
            &trust_store()?,
            &log,
            &mut SysControl::new()?,
        )?;
        println!("{}", summary.line());
        uncertain |= !purge(
            &setup.config,
            setup.config.trash_for()?,
            setup.config.trash_limit()?,
        )?;
        uncertain |= summary.skipped > 0 || summary.failures > 0;
        if summary.did_something() && setup.config.notify() {
            let done: Vec<_> = log::default_path()
                .map(|p| log::history(&p))
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.ts >= started && !e.by_hand())
                .collect();
            if let Some((title, body)) = cleanups::headline(&done) {
                notify(&title, &body);
            }
        }
    }
    // The network takes a while, and other passes need not wait for it.
    drop(lock);
    if let (true, Some(t)) = (by_timer(cli), telemetry) {
        let history = || log::default_path().map_or(Vec::new(), |p| log::history(&p));
        t.daily(history, unix_now());
    }
    Ok(if uncertain {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}
