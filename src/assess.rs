//! Ownership resolution and policy: decide what to do with every process.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::os::{canonical, format_duration, home_dir};
use crate::rule::Rule;
use crate::session::{Session, SessionState, Sessions};

/// The session markers a process inherited from an agent tool shell.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marker {
    /// `CLAUDE_CODE_HOST_SESSION_ID`
    pub host_id: Option<String>,
    /// `CLAUDE_CODE_SESSION_ID`
    pub cli_id: Option<String>,
    /// The Claude directory of the process that set the marker
    /// (`CLAUDE_CONFIG_DIR` or `~/.claude`); unknown for docker labels.
    pub config_dir: Option<PathBuf>,
}

impl Marker {
    /// Set by a session that is kept in another Claude directory than `sessions`.
    pub fn is_elsewhere(&self, sessions: &Sessions) -> bool {
        match (&self.config_dir, &sessions.claude_dir) {
            (Some(its), Some(ours)) => canonical(its) != canonical(ours),
            _ => false,
        }
    }
}

/// One process of the current user, as captured by a snapshot.
#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub started: SystemTime,
    pub name: String,
    pub cmd: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Executable path from the OS (argv[0] can be rewritten by the process).
    pub exe: Option<PathBuf>,
    pub marker: Marker,
    /// Resident memory in bytes.
    pub memory: u64,
    /// Started by the service manager (launchd, systemd), not by a session.
    pub service: bool,
}

/// Minimum age of an unmarked process before the cwd heuristic may claim it (SPEC §4.3).
pub const HEURISTIC_MIN_AGE: Duration = Duration::from_secs(600);
/// Slack around a session's lifetime when matching an unmarked process to it.
const BEFORE_CREATED: Duration = Duration::from_secs(60);
const AFTER_ACTIVITY: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct Policy {
    pub idle_threshold: Duration,
    /// Session dirs too broad to anchor the cwd heuristic (home, filesystem root).
    pub broad_dirs: Vec<PathBuf>,
    /// Command-line substrings that are never touched.
    pub allow_process: Vec<String>,
    /// AVD names whose emulators are never touched.
    pub allow_avd: Vec<String>,
    /// Compose project names that are never touched.
    pub allow_compose: Vec<String>,
    /// Simulator UDIDs or names that are never shut down.
    pub allow_simulator: Vec<String>,
    /// A booted iOS simulator older than this may be shut down (SPEC §4.4).
    pub simulator_threshold: Duration,
    /// Nothing at or under these paths is touched (process cwd or executable,
    /// compose working dir, build output).
    pub allow_paths: Vec<PathBuf>,
    /// Build output that a person brought back from the trash lately.
    pub restored: Vec<PathBuf>,
    /// Command-line substrings of commands known to hang (reported in live sessions).
    pub hang_patterns: Vec<String>,
    /// How long a hang-pattern command may run in a live session before it is reported.
    pub hang_after: Duration,
}

impl Policy {
    /// Whether a compose project name is in allow.compose_project
    /// (an entry ending in `*` matches by prefix).
    pub fn allows_compose(&self, name: &str) -> bool {
        self.allow_compose
            .iter()
            .any(|a| match a.strip_suffix('*') {
                Some(prefix) => name.starts_with(prefix),
                None => a == name,
            })
    }

    /// The allow.paths entry covering `path`, if any.
    pub fn allowed_path(&self, path: &Path) -> Option<&Path> {
        self.allow_paths
            .iter()
            .find(|a| path.starts_with(a))
            .map(PathBuf::as_path)
    }

    /// The allow.paths entry that covers `dir` or lies inside it, if any:
    /// deleting `dir` would delete what is allowed there.
    pub fn allowed_in_tree(&self, dir: &Path) -> Option<&Path> {
        self.allow_paths
            .iter()
            .find(|a| dir.starts_with(a) || a.starts_with(dir))
            .map(PathBuf::as_path)
    }
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            idle_threshold: Duration::from_secs(24 * 3600),
            broad_dirs: Vec::new(),
            allow_process: Vec::new(),
            allow_avd: Vec::new(),
            allow_compose: Vec::new(),
            allow_paths: Vec::new(),
            restored: Vec::new(),
            allow_simulator: Vec::new(),
            simulator_threshold: Duration::from_secs(24 * 3600),
            hang_patterns: vec!["am instrument".into()],
            hang_after: Duration::from_secs(600),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Reap,
    Keep,
    Report,
}

/// What kind of resource a process is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Process,
    AndroidEmulator {
        avd: Option<String>,
        port: Option<u16>,
    },
    /// By the name it was given, else by its program.
    VirtualMachine {
        name: String,
    },
}

/// Programs that run one virtual machine as a process of whoever started them.
/// VMs of UTM, Parallels, Hyper-V and the like are started by a service, so
/// nothing says which session asked for them.
const VM_PROGRAMS: [&str; 5] = [
    "tart",
    "vfkit",
    "krunkit",
    "firecracker",
    "cloud-hypervisor",
];

/// The file name of the program as it was called, without `.exe`.
fn program(p: &Proc) -> &str {
    let called = p.cmd.first().map_or(p.name.as_str(), String::as_str);
    let name = called.rsplit(['/', '\\']).next().unwrap_or(called);
    name.strip_suffix(".exe").unwrap_or(name)
}

impl Kind {
    pub fn of(p: &Proc) -> Kind {
        let arg = |flag: &str| {
            p.cmd
                .iter()
                .position(|a| a == flag)
                .and_then(|i| p.cmd.get(i + 1))
                .cloned()
        };
        let qemu = p.name.starts_with("qemu-system");
        // The Android emulator is a QEMU of its own.
        let android = p.cmd.iter().any(|a| a == "-avd" || a.starts_with('@'))
            || p.cmd
                .first()
                .is_some_and(|a| a.replace('\\', "/").contains("/emulator/"));
        let program = program(p);
        if (qemu && !android) || VM_PROGRAMS.contains(&program) {
            // QEMU: `-name dev` or `-name guest=dev,debug-threads=on`; `tart run dev`.
            let name = arg("-name").or_else(|| arg("run").filter(|a| !a.starts_with('-')));
            let name = name.as_deref().map(|n| {
                let first = n.split(',').next().unwrap_or(n);
                first.strip_prefix("guest=").unwrap_or(first)
            });
            Kind::VirtualMachine {
                name: name.unwrap_or(program).to_string(),
            }
        } else if qemu || p.name == "emulator" {
            Kind::AndroidEmulator {
                avd: arg("-avd"),
                port: arg("-port").and_then(|v| v.parse().ok()),
            }
        } else {
            Kind::Process
        }
    }
}

/// The decision about one process.
#[derive(Debug, Clone)]
pub struct Finding {
    pub pid: u32,
    pub ppid: Option<u32>,
    /// Start time at assessment; the executor re-checks it before every signal.
    pub started: SystemTime,
    pub kind: Kind,
    /// Command line (never the environment).
    pub command: String,
    pub age: Duration,
    /// Resident memory in bytes.
    pub memory: u64,
    /// The live agent process above this one, whatever the verdict: it may be
    /// an MCP server or a background task of that agent.
    pub live_agent: Option<u32>,
    pub judged: Judged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub verdict: Verdict,
    pub rule: Rule,
    pub reason: String,
}

impl Decision {
    pub fn new(verdict: Verdict, rule: Rule, reason: impl Into<String>) -> Self {
        Decision {
            verdict,
            rule,
            reason: reason.into(),
        }
    }
}

/// Who owns a resource. Empty for a simulator, which no session owns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ownership {
    /// Label of the owning session (host id, CLI id, or the id named by the marker).
    pub owner: String,
    pub owner_title: Option<String>,
    pub owner_cwd: Option<PathBuf>,
    /// The owning session's state and idle time, for reports.
    pub owner_state: String,
    /// More than one session that is not dead has a claim to it.
    pub shared: bool,
}

/// Owner of any resource and the decision about it.
#[derive(Debug, Clone)]
pub struct Judged {
    pub ownership: Ownership,
    pub decision: Decision,
    /// The latest activity of the owning sessions, `None` when that of one is unknown.
    pub last_activity: Option<SystemTime>,
}

impl Judged {
    pub fn is_reap(&self) -> bool {
        self.decision.verdict == Verdict::Reap
    }

    /// No session works there, see [`worktree_is_free`].
    pub fn is_unowned(&self) -> bool {
        self.ownership.owner.is_empty()
    }

    /// Kept only because its owner or the state of that could not be established.
    pub fn is_uncertain(&self) -> bool {
        self.decision.verdict == Verdict::Keep && self.decision.rule.is_uncertain()
    }
}

/// Judge a resource labelled with a session id (host or CLI): same rules as a marked process.
pub fn judge_ids(
    ids: &[&str],
    sessions: &Sessions,
    policy: &Policy,
    now: SystemTime,
) -> Option<Judged> {
    let cx = Context::bare(sessions, policy, now);
    let host = ids.iter().find(|i| i.starts_with("local_")).copied();
    let marker = Marker {
        host_id: host.map(String::from),
        cli_id: ids
            .iter()
            .find(|i| Some(**i) != host)
            .map(|s| s.to_string()),
        config_dir: None,
    };
    let owner = owner_by_marker(&marker, &cx)?;
    Some(judged(&owner, decide(&owner, &cx), &cx))
}

/// Judge a whole worktree by the sessions that worked inside it (at its top
/// or in a subdirectory); sessions in a parent dir do not count. It is
/// reapable only if every one of them is. `None` when nobody worked there.
pub fn judge_worktree(
    top: &Path,
    sessions: &Sessions,
    policy: &Policy,
    now: SystemTime,
) -> Option<Judged> {
    let cx = Context::bare(sessions, policy, now);
    let inside: Vec<&Session> = sessions
        .sessions
        .iter()
        .filter(|s| {
            s.cwd.as_ref().is_some_and(|c| c.starts_with(top))
                || (s.also_in.iter().any(|d| d.starts_with(top)) && !is_dead(s, &cx))
        })
        .collect();
    if inside.is_empty() {
        return None;
    }
    let inside = keeper_first(inside, &cx);
    let owner = Owner::Dir(top.to_path_buf(), inside);
    Some(judged(&owner, decide(&owner, &cx), &cx))
}

/// [`judge_worktree`], only when the worktree may be cleaned.
pub fn worktree_is_dead(
    top: &Path,
    sessions: &Sessions,
    policy: &Policy,
    now: SystemTime,
) -> Option<Judged> {
    judge_worktree(top, sessions, policy, now).filter(Judged::is_reap)
}

/// [`worktree_is_dead`], or one that Claude Code made and where no session
/// works, such as a subagent's. Its last activity is then unknown here: only its
/// files tell, so this is not enough to stop what runs there.
pub fn worktree_is_free(
    top: &Path,
    sessions: &Sessions,
    policy: &Policy,
    now: SystemTime,
) -> Option<Judged> {
    match judge_worktree(top, sessions, policy, now) {
        Some(judged) => Some(judged).filter(Judged::is_reap),
        None => judge_unowned(top, sessions, policy, now),
    }
}

fn judge_unowned(
    top: &Path,
    sessions: &Sessions,
    policy: &Policy,
    now: SystemTime,
) -> Option<Judged> {
    let cx = Context::bare(sessions, policy, now);
    let nobody_can_tell = sessions.sessions.is_empty() || unplaced(&cx).is_some();
    // Transcripts lie in a directory named after the path, `/a/b.c` as `-a-b-c`,
    // a dash for each UTF-16 unit. A long name is cut and ends in a hash.
    let dash = |unit: u16| {
        let c = char::from_u32(unit.into()).filter(char::is_ascii_alphanumeric);
        c.unwrap_or('-')
    };
    let path = top.to_string_lossy();
    let slug: String = path.encode_utf16().take(200).map(dash).collect();
    let elsewhere = sessions.elsewhere_dirs.iter().any(|d| d.starts_with(&slug));
    if !made_by_claude(top) || nobody_can_tell || elsewhere {
        return None;
    }
    let reason = format!("in {}; no session works there", top.display());
    Some(Judged {
        ownership: Ownership {
            owner_title: top.file_name().map(|n| n.to_string_lossy().into_owned()),
            owner_cwd: Some(top.into()),
            owner_state: "no session".into(),
            ..Default::default()
        },
        decision: Decision::new(Verdict::Reap, Rule::SessionGone, reason),
        last_activity: None,
    })
}

/// `dir` lies where Claude Code makes the worktrees of its sessions and
/// subagents. Any other worktree may be one that a person made.
pub fn made_by_claude(dir: &Path) -> bool {
    dir.ancestors()
        .skip(1)
        .any(|d| d.ends_with(".claude/worktrees"))
}

fn judged(owner: &Owner, decision: Decision, cx: &Context) -> Judged {
    let first = owner.sessions().first().copied();
    let last_activity = owner
        .sessions()
        .iter()
        .map(|s| s.last_activity)
        .try_fold(None::<SystemTime>, |acc, t| {
            t.map(|t| Some(acc.map_or(t, |a| a.max(t))))
        })
        .flatten();
    Judged {
        ownership: Ownership {
            owner: owner.label(),
            owner_title: first.and_then(|s| s.title.clone()),
            owner_cwd: first.and_then(|s| s.cwd.clone()),
            owner_state: owner.state_label(cx.now),
            shared: owner.is_shared(cx),
        },
        decision,
        last_activity,
    }
}

/// Everything a decision may look at, built once per pass.
struct Context<'a> {
    sessions: &'a Sessions,
    policy: &'a Policy,
    now: SystemTime,
    by_pid: HashMap<u32, &'a Proc>,
    /// Live agent processes: registry PIDs plus every process named `claude`.
    agents: HashSet<u32>,
}

impl<'a> Context<'a> {
    fn bare(sessions: &'a Sessions, policy: &'a Policy, now: SystemTime) -> Self {
        Context {
            sessions,
            policy,
            now,
            by_pid: HashMap::new(),
            agents: HashSet::new(),
        }
    }
}

/// Decide about every process that belongs to an agent session.
/// Processes with no provable owner produce no finding.
pub fn assess(
    procs: &[Proc],
    sessions: &Sessions,
    policy: &Policy,
    now: SystemTime,
) -> Vec<Finding> {
    let agents = sessions
        .agent_pids
        .iter()
        .copied()
        .chain(procs.iter().filter(|p| is_agent_binary(p)).map(|p| p.pid))
        .collect();
    let cx = Context {
        sessions,
        policy,
        now,
        by_pid: procs.iter().map(|p| (p.pid, p)).collect(),
        agents,
    };
    procs
        .iter()
        .filter(|p| !cx.agents.contains(&p.pid) && !is_ghostsweep(p))
        .filter_map(|p| {
            let owner = resolve(p, &cx).or_else(|| heuristic(p, &cx))?;
            let kind = Kind::of(p);
            let age = now.duration_since(p.started).unwrap_or_default();
            let decision = judge(p, &kind, age, &owner, &cx);
            Some(Finding {
                pid: p.pid,
                ppid: p.ppid,
                started: p.started,
                kind,
                command: p.cmd.join(" "),
                age,
                memory: p.memory,
                live_agent: live_agent_ancestor(p, &cx),
                judged: judged(&owner, decision, &cx),
            })
        })
        .collect()
}

pub fn is_agent_binary(p: &Proc) -> bool {
    let is_claude = |n: &std::ffi::OsStr| n == "claude" || n == "claude.exe";
    is_claude(p.name.as_ref())
        || p.exe
            .as_deref()
            .and_then(Path::file_name)
            .is_some_and(is_claude)
}

/// Another run of this program, perhaps waiting for its turn. `__sleep` is
/// what the tests let it clean up.
pub fn is_ghostsweep(p: &Proc) -> bool {
    let named = |path: &Path| path.file_stem().is_some_and(|n| n == "ghostsweep");
    (p.exe.as_deref().is_some_and(named) || p.cmd.first().is_some_and(|a| named(Path::new(a))))
        && p.cmd.get(1).is_none_or(|a| a != "__sleep")
}

/// What serves every session, whoever happened to start it: the adb server
/// (stopping it is the same as `adb kill-server`, which SPEC §4.6 forbids), and
/// `netsimd`, through which all emulators have their Wi-Fi. It ends by itself
/// after the last one. Also the virtual machine in which docker or podman runs
/// for everybody, with its helpers, and VirtualBox: one server starts all its
/// VMs, so each carries the marker of the session that started that server.
fn is_shared_daemon(p: &Proc) -> bool {
    let program = program(p);
    match program {
        "adb" => p.cmd.iter().any(|a| a == "fork-server"),
        "netsimd" | "VBoxSVC" | "VBoxXPCOMIPCD" | "VBoxHeadless" | "VirtualBoxVM" => true,
        "limactl" | "colima" | "gvproxy" | "ssh" | "ssh:" => serves_containers(p),
        _ => matches!(Kind::of(p), Kind::VirtualMachine { .. }) && serves_containers(p),
    }
}

/// Its command names a file of Lima, Colima, Podman, minikube or Rancher Desktop.
fn serves_containers(p: &Proc) -> bool {
    p.cmd.iter().any(|a| {
        let a = a.replace('\\', "/");
        [
            "/.lima/",
            "/_lima/",
            "/.colima/",
            "/podman/machine",
            "/.minikube/",
            "/rancher-desktop/",
        ]
        .iter()
        .any(|dir| a.contains(dir))
    })
}

fn judge(p: &Proc, kind: &Kind, age: Duration, owner: &Owner, cx: &Context) -> Decision {
    let policy = cx.policy;
    let cmdline = p.cmd.join(" ");
    if is_shared_daemon(p) {
        return Decision::new(
            Verdict::Keep,
            Rule::SharedDaemon,
            "machine-wide daemon that other sessions and devices use",
        );
    }
    // QEMU on Windows is in `Program Files`, but its window is one VM, not an application.
    let is_qemu = matches!(kind, Kind::VirtualMachine { .. }) && p.name.starts_with("qemu-system");
    if is_installed_app(p) && !cmdline.contains("--headless") && !is_qemu {
        return Decision::new(
            Verdict::Keep,
            Rule::ProtectedApp,
            "installed application, not a dev process",
        );
    }
    if let Some(a) = [p.cwd.as_deref(), p.exe.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|path| policy.allowed_path(path))
    {
        return Decision::new(
            Verdict::Keep,
            Rule::Allowlist,
            format!("under {} in allow.paths", a.display()),
        );
    }
    if let Some(pat) = policy
        .allow_process
        .iter()
        .find(|a| cmdline.contains(a.as_str()))
    {
        return Decision::new(
            Verdict::Keep,
            Rule::Allowlist,
            format!("command matches allow.process {pat:?}"),
        );
    }
    if let Kind::AndroidEmulator { avd, .. } = kind
        && let Some(name) = policy.allow_avd.iter().find(|a| {
            avd.as_ref() == Some(*a)
                || p.cmd
                    .iter()
                    .any(|arg| arg == *a || arg.strip_prefix('@') == Some(a.as_str()))
        })
    {
        return Decision::new(
            Verdict::Keep,
            Rule::Allowlist,
            format!("AVD {name} is in allow.avd"),
        );
    }
    let decision = decide(owner, cx);
    let owners = owner.sessions();
    if owners.iter().any(|s| s.state.is_live())
        && age > policy.hang_after
        && let Some(pat) = policy
            .hang_patterns
            .iter()
            .find(|h| cmdline.contains(h.as_str()))
    {
        let reason = format!(
            "{pat:?} running for {} in a live session",
            format_duration(age)
        );
        return Decision::new(Verdict::Report, Rule::HungInLiveSession, reason);
    }
    // A live agent above the process means its session is not over: always so
    // when no source knows the session, and for an idle one except emulators and VMs.
    let session_unknown_to_sources = owners.is_empty();
    let idle_session_process =
        *kind == Kind::Process && owners.iter().any(|s| s.state == SessionState::Idle);
    if decision.verdict == Verdict::Reap
        && (session_unknown_to_sources || idle_session_process)
        && let Some(agent) = live_agent_ancestor(p, cx)
    {
        let reason = format!("descendant of live agent pid {agent}; {}", decision.reason);
        return Decision::new(Verdict::Keep, Rule::AttachedToLiveAgent, reason);
    }
    decision
}

/// Report kept emulators that run longer than `hang_after` and do not answer
/// `responds(port)` (`getprop sys.boot_completed`). They are never stopped
/// for it: a live session may be using them (SPEC §4.4).
pub fn flag_unresponsive_emulators(
    findings: &mut [Finding],
    hang_after: Duration,
    responds: &mut dyn FnMut(u16) -> bool,
) {
    for f in findings.iter_mut() {
        let Kind::AndroidEmulator {
            port: Some(port), ..
        } = f.kind
        else {
            continue;
        };
        // An allowlisted or undecided emulator keeps its rule: overwriting an
        // undecided one would turn exit code 2 into 0.
        let d = &mut f.judged.decision;
        let protected = d.rule.is_hands_off() || d.rule.is_uncertain();
        if d.verdict != Verdict::Keep || protected || f.age <= hang_after || responds(port) {
            continue;
        }
        let reason = format!(
            "does not answer getprop sys.boot_completed after {}; {}",
            format_duration(f.age),
            d.reason
        );
        *d = Decision::new(Verdict::Report, Rule::EmulatorUnresponsive, reason);
    }
}

/// Installed applications (GUI apps, menu-bar tools, security software) are the
/// person's, even when an agent launched them. Headless browsers are not exempt.
/// Both the OS-reported executable and argv[0] are checked; either one protects.
fn is_installed_app(p: &Proc) -> bool {
    let home_apps = home_dir().map(|h| h.join("Applications"));
    let check = |exe: &str| {
        exe.starts_with("/Applications/")
            || exe.starts_with("/System/")
            || (exe.starts_with("/Users/") && exe.split('/').nth(3) == Some("Applications"))
            || home_apps
                .as_ref()
                .is_some_and(|h| Path::new(exe).starts_with(h))
            || exe.contains(r"\Program Files\")
            || exe.contains(r"\Program Files (x86)\")
    };
    p.exe.as_deref().and_then(Path::to_str).is_some_and(check)
        || p.cmd.first().is_some_and(|a| check(a))
}

/// The nearest ancestor of `p` that is a live agent process, if any.
fn live_agent_ancestor(p: &Proc, cx: &Context) -> Option<u32> {
    let mut cur = p.ppid;
    for _ in 0..64 {
        let pid = cur?;
        if cx.agents.contains(&pid) {
            return Some(pid);
        }
        cur = cx.by_pid.get(&pid)?.ppid;
    }
    None
}

/// Who a process belongs to.
enum Owner<'a> {
    Session(&'a Session),
    /// The marker names a session no source knows, and every source was read cleanly.
    Gone(String),
    /// The marker names a session no source knows, but that cannot be trusted.
    Unknown(String, &'static str),
    /// No marker: an orphan inside the dir shared by these sessions, the one
    /// that keeps it first ([`keeper_first`]).
    Heuristic(PathBuf, Vec<&'a Session>),
    /// A non-process resource inside the dir shared by these sessions, in the same order.
    Dir(PathBuf, Vec<&'a Session>),
}

impl<'a> Owner<'a> {
    fn label(&self) -> String {
        match self {
            Owner::Session(s) => s.label(),
            Owner::Heuristic(_, list) | Owner::Dir(_, list) => {
                list.first().map(|s| s.label()).unwrap_or_default()
            }
            Owner::Gone(id) | Owner::Unknown(id, _) => id.clone(),
        }
    }

    fn sessions(&self) -> Vec<&'a Session> {
        match self {
            Owner::Session(s) => vec![*s],
            Owner::Heuristic(_, list) | Owner::Dir(_, list) => list.clone(),
            _ => Vec::new(),
        }
    }

    fn is_shared(&self, cx: &Context) -> bool {
        let open = self.sessions().iter().filter(|s| !is_dead(s, cx)).count();
        open > 1
    }

    fn state_label(&self, now: SystemTime) -> String {
        match self {
            Owner::Gone(_) => "gone".into(),
            Owner::Unknown(..) => "unknown".into(),
            _ => {
                let s = self.sessions()[0];
                let idle = s
                    .last_activity
                    .and_then(|t| now.duration_since(t).ok())
                    .map(|d| format!(", idle {}", format_duration(d)))
                    .unwrap_or_default();
                format!("{}{idle}", s.state.name())
            }
        }
    }
}

fn resolve<'a>(p: &Proc, cx: &Context<'a>) -> Option<Owner<'a>> {
    owner_by_marker(&p.marker, cx)
}

/// The session named by a marker, or Gone/Unknown when no source knows it.
fn owner_by_marker<'a>(m: &Marker, cx: &Context<'a>) -> Option<Owner<'a>> {
    let ids: Vec<&str> = m
        .host_id
        .iter()
        .chain(m.cli_id.iter())
        .map(String::as_str)
        // `claude.session: "${VAR}"` with the variable unset, or a cleared
        // variable: that names no session, which is not the same as a gone one.
        .filter(|id| !id.trim().is_empty())
        .collect();
    let first = ids.first()?.to_string();
    if let Some(s) = ids.iter().find_map(|id| cx.sessions.find(id)) {
        return Some(Owner::Session(s));
    }
    let s = cx.sessions;
    let elsewhere = m.is_elsewhere(s)
        || ids.iter().any(|id| s.elsewhere.contains(*id))
        || (m.config_dir.is_none() && s.others_run);
    let why = if elsewhere {
        Some("it may belong to another Claude directory (CLAUDE_CONFIG_DIR)")
    } else if !s.problems.is_empty() {
        Some("some session sources could not be read")
    } else if s.sessions.is_empty() {
        Some("no sessions found in any source")
    } else if m.host_id.is_some() && !s.desktop_available {
        Some("desktop session records are not available")
    } else {
        None
    };
    Some(match why {
        Some(why) => Owner::Unknown(first, why),
        None => Owner::Gone(first),
    })
}

/// Several sessions share a directory. The one that keeps its contents comes
/// first and is shown as the owner: working or waiting, then of unknown state,
/// then merely recent, then the dead. Among equals, the one nearest the top,
/// then the latest active.
fn keeper_first<'a>(mut list: Vec<&'a Session>, cx: &Context) -> Vec<&'a Session> {
    list.sort_by_key(|s| {
        let rank = match &s.state {
            state if state.is_live() => 0,
            SessionState::Unknown(_) => 1,
            _ if !is_dead(s, cx) => 2,
            _ => 3,
        };
        let depth = s.cwd.as_ref().map_or(0, |c| c.components().count());
        (rank, depth, std::cmp::Reverse(s.last_activity))
    });
    list
}

/// Why it cannot be said which sessions work in a directory, if so: one that
/// is not known to be dead may be working there.
fn unplaced(cx: &Context) -> Option<String> {
    if !cx.sessions.problems.is_empty() {
        return Some("some session sources could not be read".into());
    }
    let lost = cx.sessions.sessions.iter().find(|s| {
        // A transcript that names no directory is no more than an old id.
        let matters = s.host_id.is_some() || !matches!(s.state, SessionState::Idle);
        s.cwd.is_none() && s.also_in.is_empty() && matters && !is_dead(s, cx)
    })?;
    Some(format!("where session {} works is not known", lost.label()))
}

/// The deepest sessions whose dir contains `path` and that pass `keep`, with
/// that dir. Broad dirs (home, root) never own anything.
fn owners_of_dir<'a>(
    path: &Path,
    cx: &Context<'a>,
    keep: impl Fn(&Session) -> bool,
) -> Option<(PathBuf, Vec<&'a Session>)> {
    let candidates: Vec<&Session> = cx
        .sessions
        .sessions
        .iter()
        .filter(|s| {
            s.cwd
                .as_ref()
                .is_some_and(|dir| path.starts_with(dir) && !cx.policy.broad_dirs.contains(dir))
                && keep(s)
        })
        .collect();
    let depth = |s: &&Session| s.cwd.as_ref().map_or(0, |d| d.components().count());
    let deepest = candidates.iter().map(depth).max()?;
    let mut owners: Vec<&Session> = candidates
        .into_iter()
        .filter(|s| depth(s) == deepest)
        .collect();
    let dir = owners[0].cwd.clone()?;
    // Whatever `keep` thinks of its lifetime, a session that is not dead and
    // works here has a say.
    let present = |s: &&Session| {
        let here = |d: &PathBuf| path.starts_with(d) && d.starts_with(&dir);
        s.cwd.iter().chain(&s.also_in).any(here) && !is_dead(s, cx)
    };
    for s in cx.sessions.sessions.iter().filter(present) {
        if !owners.iter().any(|o| std::ptr::eq(*o, s)) {
            owners.push(s);
        }
    }
    Some((dir, keeper_first(owners, cx)))
}

/// Absolute paths among the arguments (also `--flag=/path`), program excluded.
fn argv_paths(cmd: &[String]) -> impl Iterator<Item = &Path> {
    cmd.iter()
        .skip(1)
        .map(|arg| arg.split_once('=').map_or(arg.as_str(), |(_, v)| v))
        .map(Path::new)
        .filter(|a| a.is_absolute())
}

/// Claim an unmarked orphan for the sessions whose dir contains its cwd or a path in its argv.
/// A session is excluded only when its known lifetime provably misses the
/// process start; live sessions and open ones with unknown times always count.
/// A service also has pid 1 as its parent, but nobody left it behind: it is
/// never claimed, however well its path and start time fit a session.
fn heuristic<'a>(p: &Proc, cx: &Context<'a>) -> Option<Owner<'a>> {
    if p.service || p.ppid != Some(1) || cx.now.duration_since(p.started).ok()? < HEURISTIC_MIN_AGE
    {
        return None;
    }
    let in_lifetime = |s: &Session| {
        if s.state.is_live() || matches!(s.state, SessionState::Unknown(_)) {
            return true;
        }
        // Nobody can tell whether it had ended before the process started.
        let ended = matches!(s.state, SessionState::Archived | SessionState::Deleted);
        if ended && s.last_activity.is_none() {
            return false;
        }
        let started_before_session = s.created_at.is_some_and(|c| p.started + BEFORE_CREATED < c);
        let started_after_session = s
            .last_activity
            .is_some_and(|l| p.started > l + AFTER_ACTIVITY);
        !started_before_session && !started_after_session
    };
    // An argument path is weaker evidence than the cwd (a human's editor or
    // language server names files in any repo), so it only counts for sessions
    // whose lifetime is known to contain the process start.
    let known_lifetime = |s: &Session| {
        s.state.is_live() || (s.created_at.is_some() && s.last_activity.is_some() && in_lifetime(s))
    };
    // The cwd first; failing that, the first absolute path in argv that a session owns.
    let (dir, owners) = p
        .cwd
        .as_deref()
        .and_then(|cwd| owners_of_dir(cwd, cx, in_lifetime))
        .or_else(|| argv_paths(&p.cmd).find_map(|path| owners_of_dir(path, cx, known_lifetime)))?;
    Some(Owner::Heuristic(dir, owners))
}

fn decide(owner: &Owner, cx: &Context) -> Decision {
    match owner {
        Owner::Heuristic(dir, list) | Owner::Dir(dir, list) => {
            // The first is dead only when all of them are.
            let mut pick = decide_session(list[0], cx);
            if pick.verdict == Verdict::Reap
                && let Some(why) = unplaced(cx)
            {
                pick = Decision::new(Verdict::Keep, Rule::SourcesIncomplete, why);
            }
            let how = if matches!(owner, Owner::Heuristic(..)) {
                "heuristic: orphan in"
            } else {
                "in"
            };
            let reason = format!("{how} {}; {}", dir.display(), pick.reason);
            Decision::new(pick.verdict, pick.rule, reason)
        }
        Owner::Gone(id) => Decision::new(
            Verdict::Reap,
            Rule::SessionGone,
            format!("session {id} is in no source"),
        ),
        Owner::Unknown(id, why) => Decision::new(
            Verdict::Keep,
            Rule::SourcesIncomplete,
            format!("session {id} not found; {why}"),
        ),
        Owner::Session(s) => decide_session(s, cx),
    }
}

fn is_dead(s: &Session, cx: &Context) -> bool {
    decide_session(s, cx).verdict == Verdict::Reap
}

fn decide_session(s: &Session, cx: &Context) -> Decision {
    let threshold = cx.policy.idle_threshold;
    match &s.state {
        SessionState::Running => {
            Decision::new(Verdict::Keep, Rule::SessionRunning, "a turn is in progress")
        }
        SessionState::NeedsInput => {
            Decision::new(Verdict::Keep, Rule::SessionWaiting, "waits for the person")
        }
        SessionState::Archived => {
            Decision::new(Verdict::Reap, Rule::SessionArchived, "session is archived")
        }
        SessionState::Deleted => {
            Decision::new(Verdict::Reap, Rule::SessionDeleted, "session was deleted")
        }
        SessionState::Unknown(why) => {
            Decision::new(Verdict::Keep, Rule::SessionUnknown, why.clone())
        }
        SessionState::Idle => match s.last_activity.and_then(|t| cx.now.duration_since(t).ok()) {
            Some(idle) if idle > threshold && cx.sessions.unread_agent => Decision::new(
                Verdict::Keep,
                Rule::SourcesIncomplete,
                "a running agent's registry entry could not be read; it may be this session",
            ),
            Some(idle) if idle > threshold && s.host_id.is_none() && cx.sessions.unread_record => {
                let why = "a desktop record could not be read; it may be this session's";
                Decision::new(Verdict::Keep, Rule::SourcesIncomplete, why)
            }
            Some(idle) if idle > threshold => Decision::new(
                Verdict::Reap,
                Rule::SessionIdle,
                format!(
                    "idle {} > {}",
                    format_duration(idle),
                    format_duration(threshold)
                ),
            ),
            Some(idle) => Decision::new(
                Verdict::Keep,
                Rule::SessionRecent,
                format!("idle {}", format_duration(idle)),
            ),
            None => Decision::new(Verdict::Keep, Rule::SessionUnknown, "last activity unknown"),
        },
    }
}
