//! What the screen shows: every resource, grouped by the session that owns it,
//! and what a person may do to it by hand.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::assess::{
    Decision, Finding, Judged, Kind, Ownership, Policy, Verdict, worktree_is_free,
};
use crate::config::Mode;
use crate::disk::ArtifactFinding;
use crate::docker::ComposeFinding;
use crate::os::format_duration;
use crate::pass::Assessment;
use crate::rule::Rule;
use crate::session::SessionState;
use crate::simulator::SimulatorFinding;
use crate::text::{format_bytes, hide_secrets, short, tilde};

#[derive(Debug, Clone)]
pub enum Item {
    Process(Finding),
    Compose(ComposeFinding),
    Dir(ArtifactFinding),
    Simulator(SimulatorFinding),
}

/// An `[allow]` entry that would make ghostsweep leave an item alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exception {
    pub key: &'static str,
    pub value: String,
}

impl Item {
    /// Identifies the resource across refreshes.
    pub fn key(&self) -> String {
        match self {
            Item::Process(f) => format!("pid {}", f.pid),
            Item::Compose(f) => format!("compose {}", f.project.name),
            Item::Dir(f) => format!("dir {}", f.path.display()),
            Item::Simulator(f) => format!("simulator {}", f.simulator.udid),
        }
    }

    /// The same resource, and not a new process that got the PID of an old one.
    fn is_same(&self, other: &Item) -> bool {
        let started = |i: &Item| match i {
            Item::Process(f) => Some(f.started),
            _ => None,
        };
        self.key() == other.key() && started(self) == started(other)
    }

    /// The live agent process above this one, if any.
    pub fn live_agent(&self) -> Option<u32> {
        match self {
            Item::Process(f) => f.live_agent,
            _ => None,
        }
    }

    /// Its owner and the decision about it.
    fn judged(&self) -> &Judged {
        match self {
            Item::Process(f) => &f.judged,
            Item::Compose(f) => &f.judged,
            Item::Dir(f) => &f.judged,
            Item::Simulator(f) => &f.judged,
        }
    }

    /// Another session that is not dead has a claim to it too.
    fn is_shared(&self) -> bool {
        self.judged().ownership.shared
    }

    pub fn verdict(&self) -> Verdict {
        self.judged().decision.verdict
    }

    pub fn rule(&self) -> Rule {
        self.judged().decision.rule
    }

    pub fn reason(&self) -> &str {
        &self.judged().decision.reason
    }

    /// One column of what it is: `process`, `emulator`, `vm`, `stack`, `build`, `worktree`, `simulator`.
    pub fn kind(&self) -> &'static str {
        match self {
            Item::Process(f) => match f.kind {
                Kind::Process => "process",
                Kind::AndroidEmulator { .. } => "emulator",
                Kind::VirtualMachine { .. } => "vm",
            },
            Item::Compose(_) => "stack",
            Item::Dir(f) if f.is_worktree() => "worktree",
            Item::Dir(_) => "build",
            Item::Simulator(_) => "simulator",
        }
    }

    /// Age, container count or size.
    pub fn measure(&self) -> String {
        match self {
            Item::Process(f) => format_duration(f.age),
            Item::Compose(f) => format!("{} cont.", f.project.containers.len()),
            Item::Dir(f) => format_bytes(f.bytes),
            Item::Simulator(_) => String::new(),
        }
    }

    pub fn name(&self) -> String {
        match self {
            Item::Process(f) => match &f.kind {
                Kind::AndroidEmulator { avd, port } => format!(
                    "{}{}",
                    avd.as_deref().unwrap_or("?"),
                    port.map(|p| format!(" :{p}")).unwrap_or_default()
                ),
                Kind::VirtualMachine { name } => name.clone(),
                Kind::Process => short(&f.command, 110),
            },
            Item::Compose(f) => f.project.name.clone(),
            Item::Dir(f) => tilde(&f.path.display().to_string()),
            Item::Simulator(f) => f.simulator.name.clone(),
        }
    }

    /// Why a person may not stop this either, if so.
    pub fn refusal(&self) -> Option<String> {
        self.rule()
            .is_hands_off()
            .then(|| format!("protected by {}: {}", self.rule(), self.reason()))
    }

    /// The exception that covers this item. For a process it is a starting
    /// point to edit: the whole command would match only this very process.
    pub fn exception(&self) -> Exception {
        let (key, value) = match self {
            Item::Process(f) => match &f.kind {
                Kind::AndroidEmulator { avd: Some(avd), .. } => ("avd", avd.clone()),
                _ => ("process", before_secrets(&f.command)),
            },
            Item::Compose(f) => ("compose_project", f.project.name.clone()),
            Item::Dir(f) => ("paths", f.path.display().to_string()),
            Item::Simulator(f) => ("simulator", f.simulator.name.clone()),
        };
        Exception { key, value }
    }

    /// Why `value` cannot be the exception for this item, if so. A name is
    /// matched exactly and may be short. A part of a command, the beginning of
    /// a path and a `prefix*` match more the shorter they are.
    pub fn exception_problem(&self, value: &str) -> Option<&'static str> {
        let short = |pattern: &str| {
            (pattern.trim().chars().count() < 4)
                .then_some("too short: it would match unrelated things")
        };
        let unless = |same: bool, why| (!same).then_some(why);
        match self {
            Item::Process(f) => match &f.kind {
                Kind::AndroidEmulator { avd: Some(avd), .. } => {
                    unless(avd == value, "must be the name of this emulator")
                }
                _ => short(value).or(unless(
                    f.command.contains(value),
                    "must be a part of this process's command",
                )),
            },
            Item::Compose(f) => match value.strip_suffix('*') {
                Some(prefix) => short(prefix).or(unless(
                    f.project.name.starts_with(prefix),
                    "must be the beginning of this project's name",
                )),
                None => unless(f.project.name == value, "must be the name of this project"),
            },
            Item::Dir(_) => short(value),
            Item::Simulator(f) => unless(
                [&f.simulator.name, &f.simulator.udid].contains(&&value.to_string()),
                "must be the name or the UDID of this simulator",
            ),
        }
    }

    fn mark_for_stop(&mut self) {
        let d = Decision::new(Verdict::Reap, Rule::Manual, "stopped by hand in the UI");
        let judged = match self {
            Item::Process(f) => &mut f.judged,
            Item::Compose(f) => &mut f.judged,
            Item::Dir(f) => &mut f.judged,
            Item::Simulator(f) => &mut f.judged,
        };
        judged.decision = d;
    }
}

/// `command` up to its first secret, which must not get into config.toml.
fn before_secrets(command: &str) -> String {
    let hidden = hide_secrets(command);
    let same = command.char_indices().zip(hidden.chars());
    let end = same.take_while(|((_, a), b)| a == b).last();
    match hidden == command {
        true => hidden,
        false => command[..end.map_or(0, |((i, c), _)| i + c.len_utf8())].to_string(),
    }
}

/// What of `items`, confirmed by a person, may still be stopped, as a look
/// taken just now shows it. The list they chose from can be old: the session
/// may have come back to life, or a resource may have become an exception.
///
/// `session` is set when a whole session was chosen: then every rule of
/// [`Group::stoppable`] must still hold. Build output has its own checks,
/// because `look` was taken without measuring the disk.
pub fn still_stoppable(
    items: Vec<Item>,
    session: Option<&str>,
    look: &Assessment,
    policy: &Policy,
) -> Result<Vec<Item>, String> {
    let groups = groups(look);
    let fresh: Vec<Item> = match session {
        None => groups.into_iter().flat_map(|g| g.items).collect(),
        Some(owner) => {
            if let Some(s) = look.sessions.find(owner) {
                may_stop_whole(Some(&s.state))?;
            }
            let group = groups.into_iter().find(|g| g.owner == owner);
            group.and_then(|g| g.stoppable().ok()).unwrap_or_default()
        }
    };
    let mut kept = Vec::new();
    for item in items {
        if let Item::Dir(f) = &item {
            if worktree_is_free(&f.checkout, &look.sessions, policy, SystemTime::now()).is_none() {
                return Err(format!(
                    "a session in {} is in use again",
                    tilde(&f.checkout.display().to_string())
                ));
            }
            match policy.allowed_in_tree(&f.path) {
                None => kept.push(item),
                Some(_) if session.is_some() => {}
                Some(a) => return Err(format!("{} is in allow.paths", a.display())),
            }
        } else if let Some(now) = fresh.iter().find(|f| f.is_same(&item)) {
            if let Some(why) = now.refusal() {
                return Err(why);
            }
            kept.push(now.clone());
        }
    }
    Ok(kept)
}

/// Whether a cleanup pass may start from the screen.
pub fn may_clean(mode: Mode) -> Result<(), &'static str> {
    match mode {
        Mode::Auto => Ok(()),
        Mode::DryRun => Err("mode is dry-run: press m to let passes clean up"),
    }
}

/// A working or waiting session, or one whose state is not known, is not stopped as a whole.
fn may_stop_whole(state: Option<&SessionState>) -> Result<(), String> {
    match state {
        Some(s) if s.is_live() => Err(format!(
            "the session is {}; stop its resources one by one",
            s.name()
        )),
        Some(SessionState::Unknown(_)) => Err("the session's state could not be read".into()),
        _ => Ok(()),
    }
}

/// An assessment holding only `items`, all marked for stopping, for [`crate::pass::reap`].
pub fn to_stop(items: Vec<Item>) -> Assessment {
    let mut a = Assessment::default();
    for mut item in items {
        item.mark_for_stop();
        match item {
            Item::Process(f) => a.procs.push(f),
            Item::Compose(f) => a.compose.push(f),
            Item::Dir(f) => a.artifacts.push(f),
            Item::Simulator(f) => a.simulators.push(f),
        }
    }
    a
}

/// A session and everything it owns.
#[derive(Debug, Clone)]
pub struct Group {
    pub owner: String,
    pub title: String,
    /// The owner's state and idle time, as reports show it.
    pub state_text: String,
    /// `None` when no source knows the owner, or there is none.
    pub state: Option<SessionState>,
    pub cwd: Option<PathBuf>,
    pub items: Vec<Item>,
}

impl Group {
    pub fn count(&self, verdict: Verdict) -> usize {
        self.items.iter().filter(|i| i.verdict() == verdict).count()
    }

    /// `12 processes, 1 emulator, 4.2 GB`.
    pub fn contents(&self) -> String {
        let mut parts = Vec::new();
        for (kind, one, many) in [
            ("emulator", "emulator", "emulators"),
            ("vm", "virtual machine", "virtual machines"),
            ("simulator", "simulator", "simulators"),
            ("stack", "stack", "stacks"),
            ("process", "process", "processes"),
            ("worktree", "worktree", "worktrees"),
        ] {
            match self.items.iter().filter(|i| i.kind() == kind).count() {
                0 => {}
                1 => parts.push(format!("1 {one}")),
                n => parts.push(format!("{n} {many}")),
            }
        }
        let bytes: u64 = self
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Dir(f) if !f.is_worktree() => Some(f.bytes),
                _ => None,
            })
            .sum();
        if bytes > 0 {
            parts.push(format!("{} build output", format_bytes(bytes)));
        }
        parts.join(", ")
    }

    /// What "stop everything of this session" covers, or why it is not offered.
    ///
    /// A working or waiting session is refused as a whole: its processes
    /// include the agent's own MCP servers. An idle one also gives up what is
    /// kept only for being recent, but no process below a live agent, only
    /// emulators and VMs there, as in a pass (SPEC §4.6). Any other
    /// owner gives up what the policy would reap: what else is listed under it
    /// is kept for another reason, such as a second session in the worktree.
    pub fn stoppable(&self) -> Result<Vec<Item>, String> {
        may_stop_whole(self.state.as_ref())?;
        let idle = self.state == Some(SessionState::Idle);
        let items: Vec<Item> = self
            .items
            .iter()
            .filter(|i| match idle {
                true => {
                    (i.live_agent().is_none() || ["emulator", "vm"].contains(&i.kind()))
                        && (i.verdict() == Verdict::Reap
                            || (i.rule() == Rule::SessionRecent && !i.is_shared()))
                }
                false => i.verdict() == Verdict::Reap,
            })
            .cloned()
            .collect();
        if items.is_empty() {
            return Err("nothing here can be stopped".into());
        }
        Ok(items)
    }
}

/// Everything found, by owner: what will be cleaned first, then what was
/// reported, then the biggest.
pub fn groups(a: &Assessment) -> Vec<Group> {
    let procs = a.procs.iter().cloned().map(Item::Process);
    let stacks = a.compose.iter().cloned().map(Item::Compose);
    let dirs = a.artifacts.iter().cloned().map(Item::Dir);
    let simulators = a.simulators.iter().cloned().map(Item::Simulator);
    let mut by_owner: BTreeMap<String, Group> = BTreeMap::new();
    for item in procs.chain(stacks).chain(dirs).chain(simulators) {
        let o = match &item {
            Item::Simulator(_) => Ownership {
                owner: "iOS simulators".into(),
                owner_state: "no owner".into(),
                ..Default::default()
            },
            Item::Dir(f) if f.judged.is_unowned() => Ownership {
                owner: tilde(&f.checkout.display().to_string()),
                ..f.judged.ownership.clone()
            },
            _ => item.judged().ownership.clone(),
        };
        let group = by_owner.entry(o.owner).or_insert_with_key(|owner| Group {
            owner: owner.clone(),
            title: o.owner_title.unwrap_or_else(|| owner.clone()),
            state_text: o.owner_state,
            state: a.sessions.find(owner).map(|s| s.state.clone()),
            cwd: o.owner_cwd,
            items: Vec::new(),
        });
        group.items.push(item);
    }
    let mut groups: Vec<Group> = by_owner.into_values().collect();
    for g in &mut groups {
        g.items.sort_by_key(|i| (rank(i.verdict()), i.kind()));
    }
    groups.sort_by_key(|g| {
        (
            g.items.iter().map(|i| rank(i.verdict())).min(),
            std::cmp::Reverse(g.items.len()),
        )
    });
    groups
}

fn rank(v: Verdict) -> u8 {
    match v {
        Verdict::Reap => 0,
        Verdict::Report => 1,
        Verdict::Keep => 2,
    }
}
