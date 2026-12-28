//! One pass: assess every resource, then (in auto mode) clean up.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::assess::{
    Finding, Judged, Kind, Policy, Proc, Verdict, assess, flag_unresponsive_emulators,
    is_agent_binary, is_ghostsweep, worktree_is_dead, worktree_is_free,
};
use crate::claude::{ClaudePaths, load_sessions};
use crate::config::Config;
use crate::disk::{
    ArtifactFinding, Places, assess_artifacts, assess_worktrees, last_change, may_remove,
    may_remove_worktree, remove_artifact, remove_worktree,
};
use crate::docker::{
    ComposeFinding, ComposeProject, Origin, assess_compose, compose_down, list_projects,
    may_hide_containers,
};
use crate::executor::{Control, Outcome, Target, Timing, reap_processes};
use crate::git::Checkout;
use crate::log::{self, Action, Effect, Entry, Log, Subject};
use crate::rule::Rule;
use crate::session::{Session, Sessions};
use crate::simulator::{SimulatorFinding, assess_simulators, list_booted, shutdown};
use crate::snapshot::{pid_alive, snapshot_and_ancestors};
use crate::teardown::{Running, Started, TeardownResult, run_teardown};
use crate::trust::{TeardownCheck, TrustStore};

pub const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(120);

/// Everything one assessment found.
#[derive(Default)]
pub struct Assessment {
    pub sessions: Sessions,
    pub procs: Vec<Finding>,
    pub compose: Vec<ComposeFinding>,
    pub artifacts: Vec<ArtifactFinding>,
    pub simulators: Vec<SimulatorFinding>,
    /// False when docker is not installed or not running (true when docker was left out of scope).
    pub docker_available: bool,
}

impl Assessment {
    pub fn is_uncertain(&self) -> bool {
        !self.sessions.problems.is_empty()
            || self.procs.iter().any(|f| f.judged.is_uncertain())
            || self.compose.iter().any(|f| f.judged.is_uncertain())
            || self.artifacts.iter().any(|f| f.judged.is_uncertain())
            || self.simulators.iter().any(|f| f.judged.is_uncertain())
    }
}

/// Limits a pass to part of the machine. Used by tests, so that a pass in a
/// fake home never touches the real processes and containers around it.
#[derive(Debug, Clone)]
pub struct Scope {
    /// Only processes descended from this one.
    pub only_under: Option<u32>,
    pub docker: bool,
    /// Look for build output. The slow part of a pass; the UI refreshes without it.
    pub disk: bool,
    /// Only resources of this session (host or CLI id): what the SessionEnd hook asks for.
    pub session: Option<String>,
    /// Test isolation: only compose projects whose name starts with this.
    pub compose_prefix: Option<String>,
}

impl Default for Scope {
    fn default() -> Self {
        Scope {
            only_under: None,
            docker: true,
            disk: true,
            session: None,
            compose_prefix: None,
        }
    }
}

/// What a pass works from: settings, where the agent's state lives, and its scope.
pub struct Setup {
    pub config: Config,
    pub policy: Policy,
    pub paths: ClaudePaths,
    pub scope: Scope,
}

/// Where processes work that this pass leaves alone, the shell it was started
/// from included. Other runs of ghostsweep only wait for their turn.
fn in_use(procs: &[Proc], ancestors: Vec<PathBuf>, reaped: &HashSet<u32>) -> Vec<PathBuf> {
    procs
        .iter()
        .filter(|p| !reaped.contains(&p.pid) && !is_ghostsweep(p))
        .filter_map(|p| p.cwd.clone())
        .chain(ancestors)
        .collect()
}

/// Where the containers of these stacks were started.
fn work_dirs<'a>(projects: impl Iterator<Item = &'a ComposeProject>) -> Vec<PathBuf> {
    projects
        .flat_map(|p| &p.origins)
        .filter_map(|o| o.working_dir.as_deref())
        .map(crate::os::canonical)
        .collect()
}

/// Whether `s` may count as working in the checkout that holds `dir`. Asks the
/// disk alone and errs towards yes: it only saves the pass for one session the
/// questions to git about every other worktree.
fn may_share_checkout(s: &Session, dir: &Path) -> bool {
    let works_in = |top: &Path| s.cwd.iter().chain(&s.also_in).any(|d| d.starts_with(top));
    dir.ancestors()
        .any(|top| works_in(top) && (top == dir || top.join(".git").exists()))
}

/// Whether `p` may turn out to belong to the session `id` that a pass is for.
fn may_own_stack(id: &str, session: Option<&Session>, p: &ComposeProject) -> bool {
    let labelled = |l: &String| l == id || session.is_some_and(|s| s.has_id(l));
    let started_here = |o: &Origin| {
        let dir = o.working_dir.as_deref().map(crate::os::canonical);
        dir.zip(session)
            .is_some_and(|(d, s)| may_share_checkout(s, &d))
    };
    p.sessions.iter().any(labelled) || p.origins.iter().any(started_here)
}

pub fn assess_all(setup: &Setup) -> anyhow::Result<Assessment> {
    let Setup {
        config,
        policy,
        paths,
        scope,
    } = setup;
    let now = SystemTime::now();
    let Seen {
        sessions,
        procs,
        ancestors,
        ..
    } = Seen::take(paths)?;
    let mut findings = assess(&procs, &sessions, policy, now);
    if let Some(root) = scope.only_under {
        let parent: std::collections::HashMap<u32, u32> = procs
            .iter()
            .filter_map(|p| p.ppid.map(|pp| (p.pid, pp)))
            .collect();
        let under = |mut pid: u32| {
            for _ in 0..64 {
                match parent.get(&pid) {
                    Some(&pp) if pp == root => return true,
                    Some(&pp) if pp > 1 => pid = pp,
                    _ => return false,
                }
            }
            false
        };
        findings.retain(|f| under(f.pid));
    }
    let only_owner = scope
        .session
        .as_ref()
        .map(|id| sessions.find(id).map_or_else(|| id.clone(), |s| s.label()));
    if let Some(label) = &only_owner {
        findings.retain(|f| f.judged.ownership.owner == *label);
    }
    // After narrowing, like every question below: a probe can take seconds.
    if let Some(adb) = crate::executor::find_adb() {
        flag_unresponsive_emulators(&mut findings, policy.hang_after, &mut |port| {
            crate::executor::emulator_responds(&adb, port)
        });
    }
    // After narrowing: what this pass does not stop stays, dead or not.
    let reaped: HashSet<u32> = findings
        .iter()
        .filter(|f| f.judged.is_reap())
        .map(|f| f.pid)
        .collect();
    let in_use = in_use(&procs, ancestors, &reaped);
    // Tests confine a pass to their own children; simulators are never theirs.
    let simulators = if scope.only_under.is_none() && scope.session.is_none() {
        let launchd_sims: Vec<(String, String, SystemTime)> = procs
            .iter()
            .filter(|p| p.name == "launchd_sim")
            .map(|p| (p.name.clone(), p.cmd.join(" "), p.started))
            .collect();
        list_booted(&launchd_sims)
            .map(|sims| assess_simulators(&sims, &sessions, policy, now))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let listed = if scope.docker { list_projects() } else { None };
    // Of all projects, before the scope narrows them.
    let hidden = scope.docker && listed.is_none() && may_hide_containers();
    let projects = listed.map(|mut ps| {
        if let Some(prefix) = &scope.compose_prefix {
            ps.retain(|p| p.name.starts_with(prefix.as_str()));
        }
        if let Some(id) = &scope.session {
            ps.retain(|p| may_own_stack(id, sessions.find(id), p));
        }
        ps
    });
    let compose = projects
        .as_ref()
        .map(|p| assess_compose(p, &sessions, policy, now, &|d| crate::git::checkout(d)))
        .unwrap_or_default();
    let artifacts = if config.reap_disk() && scope.disk {
        let going: HashSet<&str> = compose
            .iter()
            .filter(|f| f.judged.is_reap())
            .map(|f| f.project.name.as_str())
            .collect();
        let staying = projects.iter().flatten();
        let stacks = work_dirs(staying.filter(|p| !going.contains(p.name.as_str())));
        let places = Places {
            in_use: &in_use,
            stacks: (!hidden).then_some(&stacks),
            checkout: &|d| match &scope.session {
                Some(id) if !sessions.find(id).is_some_and(|s| may_share_checkout(s, d)) => None,
                _ => crate::git::checkout(d),
            },
            // One without a session is not of the session that a pass is for.
            worktrees: &|repo| match scope.session {
                Some(_) => Vec::new(),
                None => crate::git::linked_worktrees(repo),
            },
            may_forget: &|top| crate::git::may_forget(top, &pid_alive),
        };
        let (thresholds, names) = (config.disk_thresholds()?, config.artifact_dirs());
        assess_artifacts(&sessions, policy, thresholds, &names, now, &places)
    } else {
        Vec::new()
    };
    let (mut compose, mut artifacts) = (compose, artifacts);
    if let Some(label) = &only_owner {
        compose.retain(|f| f.judged.ownership.owner == *label);
        artifacts.retain(|f| f.judged.ownership.owner == *label);
    }
    Ok(Assessment {
        sessions,
        procs: findings,
        compose,
        artifacts,
        simulators,
        docker_available: projects.is_some() || !scope.docker,
    })
}

/// What a pass did, for the summary line and the notification.
#[derive(Debug, Default)]
pub struct Summary {
    pub teardowns: usize,
    pub processes: usize,
    pub emulators: usize,
    pub vms: usize,
    pub simulators: usize,
    pub compose: usize,
    pub dirs: usize,
    pub worktrees: usize,
    pub bytes: u64,
    /// The deleted build output is in the trash for this long.
    pub trashed: Option<Duration>,
    pub failures: usize,
    /// Teardowns that were declared but not run (untrusted, changed, invalid).
    pub skipped: usize,
}

impl Summary {
    pub fn did_something(&self) -> bool {
        self.teardowns
            + self.processes
            + self.emulators
            + self.vms
            + self.simulators
            + self.compose
            + self.dirs
            + self.worktrees
            > 0
    }

    pub fn line(&self) -> String {
        let mut parts = Vec::new();
        let mut add = |n: usize, what: &str| {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        };
        add(self.teardowns, "teardowns");
        add(self.emulators, "emulators");
        add(self.vms, "virtual machines");
        add(self.simulators, "simulators");
        add(self.processes, "processes");
        add(self.compose, "compose stacks");
        add(self.dirs, "build dirs");
        add(self.worktrees, "worktrees");
        let mut line = if parts.is_empty() {
            "nothing to clean".to_string()
        } else {
            format!("Reaped {}", parts.join(", "))
        };
        if self.bytes > 0 {
            let bytes = crate::text::format_bytes(self.bytes);
            line.push_str(&match self.trashed {
                Some(keep) => {
                    let keep = crate::os::format_duration(keep);
                    let longer = match self.worktrees {
                        0 => String::new(),
                        _ => {
                            let keep = crate::os::format_duration(crate::trash::WORKTREE_FOR);
                            format!(" (worktrees at least {keep})")
                        }
                    };
                    format!(", {bytes} moved to the trash for {keep}{longer}")
                }
                None => format!(", freed {bytes}"),
            });
        }
        if self.skipped > 0 {
            line.push_str(&format!("; {} teardowns skipped (see log)", self.skipped));
        }
        if self.failures > 0 {
            line.push_str(&format!("; {} failed (see log)", self.failures));
        }
        line
    }
}

impl Finding {
    fn subject(&self) -> Subject<'_> {
        let command = crate::text::short(&self.command, 80);
        Subject {
            resource: format!("pid {} {command}", self.pid),
            kind: match self.kind {
                Kind::AndroidEmulator { .. } => log::Kind::Emulator,
                Kind::VirtualMachine { .. } => log::Kind::Vm,
                Kind::Process => log::Kind::Process,
            },
            name: command,
            owner: &self.judged.ownership.owner,
            title: self.judged.ownership.owner_title.as_deref(),
            rule: self.judged.decision.rule,
            reason: &self.judged.decision.reason,
        }
    }
}

impl ComposeFinding {
    fn subject(&self) -> Subject<'_> {
        Subject {
            resource: format!("compose {}", self.project.name),
            kind: log::Kind::Stack,
            name: self.project.name.clone(),
            owner: &self.judged.ownership.owner,
            title: self.judged.ownership.owner_title.as_deref(),
            rule: self.judged.decision.rule,
            reason: &self.judged.decision.reason,
        }
    }
}

impl ArtifactFinding {
    fn subject(&self) -> Subject<'_> {
        Subject {
            resource: format!("dir {}", self.path.display()),
            kind: log::Kind::Dir,
            name: self.path.display().to_string(),
            owner: &self.judged.ownership.owner,
            title: self.judged.ownership.owner_title.as_deref(),
            rule: self.judged.decision.rule,
            reason: &self.judged.decision.reason,
        }
    }
}

impl SimulatorFinding {
    fn subject(&self) -> Subject<'_> {
        Subject {
            resource: format!("simulator {} {}", self.simulator.name, self.simulator.udid),
            kind: log::Kind::Simulator,
            name: format!("{} {}", self.simulator.name, self.simulator.udid),
            owner: "",
            title: None,
            rule: self.judged.decision.rule,
            reason: &self.judged.decision.reason,
        }
    }
}

impl Assessment {
    /// Every decision of this pass, of every resource kind.
    pub fn decisions(&self) -> Vec<(Verdict, Subject<'_>)> {
        let procs = self
            .procs
            .iter()
            .map(|f| (f.judged.decision.verdict, f.subject()));
        let compose = self
            .compose
            .iter()
            .map(|f| (f.judged.decision.verdict, f.subject()));
        let dirs = self
            .artifacts
            .iter()
            .map(|f| (f.judged.decision.verdict, f.subject()));
        let sims = self
            .simulators
            .iter()
            .map(|f| (f.judged.decision.verdict, f.subject()));
        procs.chain(sims).chain(compose).chain(dirs).collect()
    }
}

/// Log one line per decision of a `run`. In auto mode the reaped resources are
/// logged by [`execute`] with what happened to them, so they are left out here.
pub fn log_decisions(a: &Assessment, log: &Log, mode: &str, acting: bool) {
    for (verdict, subject) in a.decisions() {
        let action = match verdict {
            Verdict::Keep => Action::Keep,
            Verdict::Report => Action::Report,
            Verdict::Reap if acting => continue,
            Verdict::Reap => Action::WouldReap,
        };
        log.write(&Entry::new(mode, &subject, action, (Effect::Skipped, "-")));
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::AlreadyGone => write!(f, "already gone"),
            Outcome::PidReused => write!(f, "pid reused, skipped"),
            Outcome::EmulatorStopped => write!(f, "emulator stopped"),
            Outcome::Terminated => write!(f, "terminated"),
            Outcome::Killed => write!(f, "killed"),
            Outcome::Failed(e) => write!(f, "failed: {e}"),
        }
    }
}

impl std::fmt::Display for TeardownResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TeardownResult::Ok => write!(f, "ok"),
            TeardownResult::Failed { code, output } => write!(f, "failed ({code:?}): {output}"),
            TeardownResult::TimedOut => write!(f, "timed out"),
            TeardownResult::CouldNotStart(e) => write!(f, "could not start: {e}"),
        }
    }
}

/// Count an action's result in the summary and turn it into a log result.
fn tally(summary: &mut Summary, result: Result<String, String>) -> (Effect, String) {
    match result {
        Ok(done) => (Effect::Done, done),
        Err(e) => {
            summary.failures += 1;
            (Effect::Failed, format!("failed: {e}"))
        }
    }
}

/// What the machine looks like at the moment of an action. A pass takes
/// minutes (teardowns, grace periods), and meanwhile a person may reopen a
/// session whose stack or build output is next.
pub struct Fresh<'a> {
    setup: &'a Setup,
    seen: Option<Seen>,
}

struct Seen {
    at: Instant,
    sessions: Sessions,
    procs: Vec<Proc>,
    ancestors: Vec<PathBuf>,
}

impl Seen {
    fn take(paths: &ClaudePaths) -> anyhow::Result<Seen> {
        let (procs, ancestors) = snapshot_and_ancestors()?;
        let mut sessions = load_sessions(paths, &pid_alive);
        let marked = |p: &&Proc| p.marker.cli_id.is_some() || p.marker.host_id.is_some();
        sessions.others_run = procs
            .iter()
            .filter(marked)
            .any(|p| p.marker.is_elsewhere(&sessions));
        Ok(Seen {
            at: Instant::now(),
            sessions,
            procs,
            ancestors,
        })
    }

    /// Err when an agent or a process of another Claude directory works in
    /// `dir`: these session records cannot tell whether it is in use.
    fn no_strangers_in(&self, dir: &Path) -> Result<(), String> {
        let stranger = |p: &Proc| {
            p.marker.is_elsewhere(&self.sessions)
                && (p.marker.cli_id.is_some() || p.marker.host_id.is_some())
                || is_agent_binary(p) && !self.sessions.agent_pids.contains(&p.pid)
        };
        let here = |p: &Proc| p.cwd.as_ref().is_some_and(|c| c.starts_with(dir));
        match self.procs.iter().any(|p| here(p) && stranger(p)) {
            true => Err("a session that no record here names works there".into()),
            false => Ok(()),
        }
    }
}

impl<'a> Fresh<'a> {
    /// Actions that follow each other at once share one look.
    const VALID_FOR: Duration = Duration::from_secs(2);

    pub fn new(setup: &'a Setup) -> Self {
        Fresh { setup, seen: None }
    }

    fn look(&mut self) -> Result<&Seen, String> {
        if !matches!(&self.seen, Some(s) if s.at.elapsed() < Self::VALID_FOR) {
            self.seen = Some(Seen::take(&self.setup.paths).map_err(|e| e.to_string())?);
        }
        Ok(self.seen.as_ref().expect("just taken"))
    }

    /// The processes to stop, split into those still due and those that are not.
    fn still_due<'f>(&mut self, due: Vec<&'f Finding>) -> (Vec<&'f Finding>, Vec<&'f Finding>) {
        if due.iter().all(|f| f.judged.decision.rule == Rule::Manual) {
            return (due, Vec::new());
        }
        let policy = &self.setup.policy;
        let Ok(seen) = self.look() else {
            return (Vec::new(), due);
        };
        let still: HashSet<(u32, SystemTime)> =
            assess(&seen.procs, &seen.sessions, policy, SystemTime::now())
                .iter()
                .filter(|f| f.judged.is_reap())
                .map(|f| (f.pid, f.started))
                .collect();
        // One that has ended meanwhile goes on, to be recorded as gone.
        let running: HashSet<u32> = seen.procs.iter().map(|p| p.pid).collect();
        due.into_iter()
            .partition(|f| still.contains(&(f.pid, f.started)) || !running.contains(&f.pid))
    }

    fn worktree_still_dead(&mut self, top: &Path) -> Result<(), String> {
        let policy = &self.setup.policy;
        let seen = self.look()?;
        seen.no_strangers_in(top)?;
        worktree_is_dead(top, &seen.sessions, policy, SystemTime::now())
            .map(drop)
            .ok_or_else(|| "a session in this worktree is in use again".into())
    }

    fn dir_still_due(&mut self, f: &ArtifactFinding) -> Result<(), String> {
        let setup = self.setup;
        let seen = self.look()?;
        seen.no_strangers_in(&f.checkout)?;
        let now = SystemTime::now();
        let judged = worktree_is_free(&f.checkout, &seen.sessions, &setup.policy, now)
            .ok_or("a session in this worktree is in use again")?;
        if f.is_worktree() {
            return self.worktree_still_due(&f.checkout);
        }
        // Stopping by hand overrides these, as it does when the person chooses.
        let by_hand = f.judged.decision.rule == Rule::Manual;
        if judged.is_unowned() && !by_hand {
            let thresholds = setup.config.disk_thresholds().map_err(|e| e.to_string())?;
            let changed = last_change(&f.checkout, &setup.config.artifact_dirs());
            let quiet = changed.and_then(|t| now.duration_since(t).ok());
            if quiet.is_none_or(|q| q <= thresholds.idle) {
                return Err("its files changed again".into());
            }
        }
        let seen = self.look()?;
        // Its own processes are stopped by now, so whoever is there stays.
        let in_use = in_use(&seen.procs, seen.ancestors.clone(), &HashSet::new());
        match !by_hand && in_use.iter().any(|d| d.starts_with(&f.checkout)) {
            true => Err("a process works in this worktree".into()),
            false => Ok(()),
        }
    }

    /// The whole decision once more, however it was chosen: files may have
    /// changed, and what still runs there now stays.
    fn worktree_still_due(&mut self, top: &Path) -> Result<(), String> {
        let setup = self.setup;
        let projects = if setup.scope.docker {
            list_projects()
        } else {
            None
        };
        let hidden = setup.scope.docker && projects.is_none() && may_hide_containers();
        let stacks = work_dirs(projects.iter().flatten());
        let config = &setup.config;
        let thresholds = config.disk_thresholds().map_err(|e| e.to_string())?;
        let seen = self.look()?;
        let places = Places {
            in_use: &in_use(&seen.procs, seen.ancestors.clone(), &HashSet::new()),
            stacks: (!hidden).then_some(&stacks),
            checkout: &|d| crate::git::checkout(d),
            worktrees: &|_| Vec::new(),
            may_forget: &|top| crate::git::may_forget(top, &pid_alive),
        };
        let now = assess_worktrees(
            [top.to_path_buf()],
            &seen.sessions,
            &setup.policy,
            thresholds,
            &config.artifact_dirs(),
            SystemTime::now(),
            &places,
        );
        match now.iter().find(|f| f.is_worktree()) {
            Some(f) if f.judged.is_reap() => Ok(()),
            Some(f) => Err(f.judged.decision.reason.clone()),
            None => Err("it was used again".into()),
        }
    }

    fn stack_still_due(&mut self, f: &ComposeFinding) -> Result<(), String> {
        if f.judged.decision.rule == Rule::Manual {
            return Ok(());
        }
        // Its containers may have been started anew, by another session.
        let projects = list_projects().ok_or("docker does not answer")?;
        let project: Vec<_> = projects
            .into_iter()
            .filter(|p| p.name == f.project.name)
            .collect();
        let policy = &self.setup.policy;
        let seen = self.look()?;
        let checkout = |d: &Path| crate::git::checkout(d);
        for dir in project.iter().flat_map(|p| &p.origins) {
            if let Some(dir) = &dir.working_dir {
                let worktree = crate::git::nearest(dir, &checkout).filter(|c| c.is_linked_worktree);
                let place = worktree.map_or_else(|| crate::os::canonical(dir), |c| c.toplevel);
                seen.no_strangers_in(&place)?;
            }
        }
        match assess_compose(
            &project,
            &seen.sessions,
            policy,
            SystemTime::now(),
            &checkout,
        )
        .first()
        {
            Some(now) if now.judged.is_reap() => Ok(()),
            Some(now) => Err(now.judged.decision.reason.clone()),
            None => Err("no session owns it any more".into()),
        }
    }

    fn simulator_still_due(&mut self, f: &SimulatorFinding) -> Result<(), String> {
        if f.judged.decision.rule == Rule::Manual {
            return Ok(());
        }
        let policy = &self.setup.policy;
        let sessions = &self.look()?.sessions;
        let sim = std::slice::from_ref(&f.simulator);
        let now = &assess_simulators(sim, sessions, policy, SystemTime::now())[0]
            .judged
            .decision;
        match now.verdict {
            Verdict::Reap => Ok(()),
            _ => Err(now.reason.clone()),
        }
    }
}

/// Log a resource that was due when the pass looked and no longer is.
fn log_spared(log: &Log, mode: &str, subject: Subject, why: &str) {
    let subject = Subject {
        rule: Rule::InUseAgain,
        reason: why,
        ..subject
    };
    log.write(&Entry::new(
        mode,
        &subject,
        Action::Keep,
        (Effect::Skipped, "-"),
    ));
}

/// Clean up everything `a` marked Reap. Teardowns first; then the world is
/// assessed again, because a teardown may have stopped part of it.
pub fn execute(
    a: Assessment,
    setup: &Setup,
    trust: &TrustStore,
    log: &Log,
    ctl: &mut dyn Control,
) -> anyhow::Result<Summary> {
    let mut summary = Summary::default();
    let mode = setup.config.mode.name();

    let record = crate::log::default_path().map(|p| p.with_file_name("teardowns.json"));
    let mut running = Running::load(record, &mut |pid| ctl.start_time(pid));
    for t in running.end_overdue(TEARDOWN_TIMEOUT, ctl) {
        summary.failures += 1;
        let why = "left running by a pass that was stopped";
        let subject = teardown_subject(&t.worktree, None, why);
        let result = (Effect::Failed, TeardownResult::TimedOut.to_string());
        log.write(&Entry::new(mode, &subject, Action::Teardown, result));
    }
    let left = running.list.clone();
    for t in &left {
        let subject = teardown_subject(&t.worktree, None, "");
        let why = format!(
            "the teardown of a pass that was stopped still runs (pid {})",
            t.pid
        );
        log_spared(log, mode, subject, &why);
    }
    let a = leave_worktrees(a, &left);
    let changed = run_teardowns(&a, setup, trust, log, ctl, &mut running, &mut summary);
    let a = if changed {
        leave_worktrees(assess_all(setup)?, &left)
    } else {
        a
    };
    reap(&a, mode, log, ctl, &mut Fresh::new(setup), &mut summary);
    Ok(summary)
}

/// `a` without what lies in the worktrees where a teardown still runs: it
/// comes first, and cleaning beside it would take things from under it.
fn leave_worktrees(mut a: Assessment, left: &[Started]) -> Assessment {
    let torn_down = |dir: &Path| left.iter().any(|t| dir.starts_with(&t.worktree));
    // One that hangs may itself be due.
    a.procs.retain(|f| {
        !f.judged
            .ownership
            .owner_cwd
            .as_deref()
            .is_some_and(torn_down)
            || left.iter().any(|t| t.pid == f.pid)
    });
    a.compose.retain(|f| {
        let owners = f.judged.ownership.owner_cwd.iter().cloned();
        let origins = f
            .project
            .origins
            .iter()
            .filter_map(|o| o.working_dir.as_ref());
        !owners
            .chain(origins.map(|d| crate::os::canonical(d)))
            .any(|d| torn_down(&d))
    });
    a.artifacts.retain(|f| !torn_down(&f.checkout));
    a
}

/// Stop or delete every resource `a` marks Reap, and log what happened to each.
/// No teardowns: [`execute`] runs those first.
pub fn reap(
    a: &Assessment,
    mode: &str,
    log: &Log,
    ctl: &mut dyn Control,
    fresh: &mut Fresh,
    summary: &mut Summary,
) {
    let due = a.procs.iter().filter(|f| f.judged.is_reap());
    let (reap, spared) = fresh.still_due(due.collect());
    for f in spared {
        log_spared(
            log,
            mode,
            f.subject(),
            "its session is in use again, or that could not be checked",
        );
    }
    let targets: Vec<Target> = reap
        .iter()
        .map(|f| Target {
            pid: f.pid,
            started: f.started,
            emulator_port: match &f.kind {
                Kind::AndroidEmulator { port, .. } => *port,
                Kind::VirtualMachine { .. } | Kind::Process => None,
            },
        })
        .collect();
    let outcomes = reap_processes(&targets, ctl, &Timing::default());
    fresh.seen = None; // it shows what has just been stopped
    for (f, (_, outcome)) in reap.iter().zip(outcomes) {
        let effect = match outcome {
            Outcome::EmulatorStopped | Outcome::Terminated | Outcome::Killed => Effect::Done,
            Outcome::Failed(_) => Effect::Failed,
            Outcome::AlreadyGone | Outcome::PidReused => Effect::Skipped,
        };
        match (effect, &f.kind) {
            (Effect::Done, Kind::AndroidEmulator { .. }) => summary.emulators += 1,
            (Effect::Done, Kind::VirtualMachine { .. }) => summary.vms += 1,
            (Effect::Done, Kind::Process) => summary.processes += 1,
            (Effect::Failed, _) => summary.failures += 1,
            (Effect::Skipped, _) => {}
        }
        let result = (effect, outcome.to_string());
        let entry = Entry::new(mode, &f.subject(), Action::Stop, result);
        log.write(&match effect {
            Effect::Done => entry.with_bytes(f.memory),
            _ => entry,
        });
    }

    // SPEC §4.5 order: processes and emulators, then simulators, compose, build output.
    for f in a.simulators.iter().filter(|f| f.judged.is_reap()) {
        if let Err(why) = fresh.simulator_still_due(f) {
            log_spared(log, mode, f.subject(), &why);
            continue;
        }
        let done = shutdown(&f.simulator.udid).map(|()| {
            summary.simulators += 1;
            "shut down".to_string()
        });
        let result = tally(summary, done);
        log.write(&Entry::new(mode, &f.subject(), Action::Shutdown, result));
    }

    for f in a.compose.iter().filter(|f| f.judged.is_reap()) {
        if let Err(why) = fresh.stack_still_due(f) {
            log_spared(log, mode, f.subject(), &why);
            continue;
        }
        let done = compose_down(&f.project.name).map(|()| {
            summary.compose += 1;
            "down".to_string()
        });
        let result = tally(summary, done);
        log.write(&Entry::new(mode, &f.subject(), Action::ComposeDown, result));
    }

    // Checked when the config was loaded.
    let keep = fresh.setup.config.trash_for().unwrap_or(DEFAULT_TRASH_FOR);
    let place = log.trash();
    let trash = place.as_ref().filter(|_| !keep.is_zero());
    summary.trashed = trash.is_some().then_some(keep);
    for f in a.artifacts.iter().filter(|f| f.judged.is_reap()) {
        if let Err(why) = fresh.dir_still_due(f) {
            log_spared(log, mode, f.subject(), &why);
            continue;
        }
        let size = crate::text::format_bytes(f.bytes);
        let checked = || match f.is_worktree() {
            true => may_remove_worktree(&f.checkout),
            false => may_remove(&f.checkout, &f.path),
        };
        let done = match trash {
            Some(t) => checked()
                .and_then(|()| t.put(&f.checkout, &f.path, f.bytes, &f.judged.ownership.owner))
                .map(|item| {
                    format!(
                        "moved to the trash {size}, `ghostsweep restore {}`",
                        item.id
                    )
                }),
            // Through the trash too: what git knows must not outlive half of the files.
            // The pass empties it at its end.
            None if f.is_worktree() => match &place {
                Some(t) => checked().and_then(|()| {
                    t.put(&f.checkout, &f.path, f.bytes, &f.judged.ownership.owner)
                        .map(drop)
                }),
                None => remove_worktree(&f.checkout),
            }
            .map(|()| format!("deleted {size}")),
            None => remove_artifact(&f.checkout, &f.path).map(|()| format!("deleted {size}")),
        };
        if done.is_ok() {
            match f.is_worktree() {
                true => summary.worktrees += 1,
                false => summary.dirs += 1,
            }
            summary.bytes += f.bytes;
        }
        let deleted = done.is_ok();
        let result = tally(summary, done);
        let entry = Entry::new(mode, &f.subject(), Action::Delete, result);
        log.write(&match deleted {
            true => entry.with_bytes(f.bytes),
            false => entry,
        });
    }
}

const DEFAULT_TRASH_FOR: Duration = Duration::from_secs(86_400);

fn teardown_subject<'a>(worktree: &Path, dead: Option<&'a Judged>, reason: &'a str) -> Subject<'a> {
    Subject {
        resource: format!("teardown {}", worktree.display()),
        kind: log::Kind::Teardown,
        name: worktree.display().to_string(),
        owner: dead.map_or("", |j| &j.ownership.owner),
        title: dead.and_then(|j| j.ownership.owner_title.as_deref()),
        rule: Rule::Teardown,
        reason,
    }
}

/// Run the trusted teardown of every worktree that is about to be cleaned
/// and in which nobody is alive. Returns whether the machine may have changed
/// since `a`: a teardown ran, or a session came back.
fn run_teardowns(
    a: &Assessment,
    setup: &Setup,
    trust: &TrustStore,
    log: &Log,
    ctl: &mut dyn Control,
    running: &mut Running,
    summary: &mut Summary,
) -> bool {
    let mode = setup.config.mode.name();
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    dirs.extend(
        a.procs
            .iter()
            .filter(|f| f.judged.is_reap())
            .filter_map(|f| f.judged.ownership.owner_cwd.clone()),
    );
    dirs.extend(
        a.compose
            .iter()
            .filter(|f| f.judged.is_reap())
            .filter_map(|f| f.judged.ownership.owner_cwd.clone()),
    );
    // One teardown per worktree, and only when nobody there is alive: a
    // teardown stops the whole worktree's stack, not just the dead session's.
    let mut worktrees: Vec<(Checkout, Judged)> = dirs
        .iter()
        .filter_map(|d| crate::git::checkout(d))
        .filter(|c| c.is_linked_worktree && setup.policy.allowed_in_tree(&c.toplevel).is_none())
        .filter_map(|c| {
            let dead =
                worktree_is_dead(&c.toplevel, &a.sessions, &setup.policy, SystemTime::now())?;
            Some((c, dead))
        })
        .collect();
    worktrees.sort_by(|(x, _), (y, _)| x.toplevel.cmp(&y.toplevel));
    worktrees.dedup_by(|(x, _), (y, _)| x.toplevel == y.toplevel);

    let mut changed = false;
    for (co, judged) in worktrees {
        let skip = |why: String, summary: &mut Summary| {
            summary.skipped += 1;
            let subject = teardown_subject(&co.toplevel, Some(&judged), &why);
            log.write(&Entry::new(
                mode,
                &subject,
                Action::Skip,
                (Effect::Skipped, "skipped"),
            ));
        };
        match trust.check(&co.toplevel, &co.repo_root) {
            TeardownCheck::NotDeclared => {}
            TeardownCheck::Trusted(cmd) => {
                changed = true;
                // An earlier teardown may have taken minutes.
                if let Err(why) = Fresh::new(setup).worktree_still_dead(&co.toplevel) {
                    let subject = teardown_subject(&co.toplevel, Some(&judged), &cmd);
                    log_spared(log, mode, subject, &why);
                    continue;
                }
                let result = run_teardown(&cmd, &co.toplevel, TEARDOWN_TIMEOUT, &mut |pid| {
                    if let Some(started) = ctl.start_time(pid) {
                        running.add(Started {
                            worktree: co.toplevel.clone(),
                            pid,
                            started,
                        });
                    }
                });
                running.remove(&co.toplevel);
                let effect = if result == TeardownResult::Ok {
                    summary.teardowns += 1;
                    Effect::Done
                } else {
                    summary.failures += 1;
                    Effect::Failed
                };
                let subject = teardown_subject(&co.toplevel, Some(&judged), &cmd);
                let result = (effect, result.to_string());
                log.write(&Entry::new(mode, &subject, Action::Teardown, result));
            }
            TeardownCheck::Untrusted => skip(
                "repository not trusted (ghostsweep trust <repo>)".into(),
                summary,
            ),
            TeardownCheck::Changed => {
                skip("project file changed since it was trusted".into(), summary)
            }
            TeardownCheck::Invalid(e) => skip(format!("teardown not run: {e}"), summary),
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assess::Marker;
    use crate::session::SessionState;

    fn orphan(pid: u32, cwd: &Path) -> Proc {
        Proc {
            pid,
            ppid: Some(1),
            started: SystemTime::now() - Duration::from_secs(3600),
            name: "sh".into(),
            cmd: vec!["sh".into()],
            cwd: Some(cwd.into()),
            exe: None,
            marker: Marker::default(),
            memory: 0,
            service: false,
        }
    }

    /// One archived session that worked in `wt`.
    fn archived_in(wt: &Path) -> Sessions {
        let mut dead = Session::bare(Some("local_a".into()), vec![], SessionState::Archived);
        dead.cwd = Some(wt.into());
        dead.last_activity = Some(SystemTime::now());
        Sessions {
            sessions: vec![dead],
            desktop_available: true,
            ..Default::default()
        }
    }

    fn seen(sessions: Sessions, procs: Vec<Proc>) -> Seen {
        Seen {
            at: Instant::now(),
            sessions,
            procs,
            ancestors: vec![],
        }
    }

    #[test]
    fn an_agent_that_no_record_names_is_a_stranger_where_it_works() {
        let wt = std::env::temp_dir().join("wt");
        let look = |agent_pids| {
            let mut agent = orphan(5, &wt);
            agent.name = "claude".into();
            let sessions = Sessions {
                agent_pids,
                ..Default::default()
            };
            seen(sessions, vec![agent]).no_strangers_in(&wt)
        };
        assert!(look(vec![]).is_err());
        assert!(look(vec![5]).is_ok());
    }

    #[test]
    fn a_process_that_ended_meanwhile_is_not_taken_for_one_in_use_again() {
        let wt = std::env::temp_dir().join("wt");
        let setup = Setup {
            config: Config::default(),
            policy: Policy::default(),
            paths: ClaudePaths {
                desktop_sessions: wt.clone(),
                registry: wt.clone(),
                projects: wt.clone(),
                other_projects: vec![],
            },
            scope: Scope::default(),
        };
        let sessions = archived_in(&wt);
        let now = SystemTime::now();
        let due = assess(&[orphan(5, &wt)], &sessions, &setup.policy, now);
        assert!(due[0].judged.is_reap());
        let mut fresh = Fresh::new(&setup);
        fresh.seen = Some(seen(sessions, vec![]));

        let (still, spared) = fresh.still_due(due.iter().collect());

        // Stopping it finds it gone, and that is what the log then says.
        assert_eq!((still.len(), spared.len()), (1, 0));
    }

    #[test]
    fn beside_a_teardown_that_still_runs_only_itself_may_be_due() {
        let now = SystemTime::now();
        let wt = std::env::temp_dir().join("wt");
        let sessions = archived_in(&wt);
        let left = |started: &[Started]| -> Vec<u32> {
            let procs = [orphan(5, &wt), orphan(6, &wt)];
            let procs = assess(&procs, &sessions, &Policy::default(), now);
            let a = Assessment {
                procs,
                ..Default::default()
            };
            let a = leave_worktrees(a, started);
            a.procs.iter().map(|f| f.pid).collect()
        };
        let teardown = Started {
            worktree: wt.clone(),
            pid: 5,
            started: now,
        };
        assert_eq!(left(&[]), [5, 6]);
        assert_eq!(left(&[teardown]), [5]);
    }
}
