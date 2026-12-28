//! Docker compose projects started from agent sessions (SPEC §4.2, §4.3).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::os::{canonical, drop_inherited, output_with_timeout};
use crate::rule::Rule;

use crate::assess::{
    Decision, Judged, Ownership, Policy, Verdict, judge_ids, judge_worktree, made_by_claude,
};
use crate::git::Checkout;
use crate::session::Sessions;

pub const SESSION_LABEL: &str = "claude.session";
const PROJECT_LABEL: &str = "com.docker.compose.project";
const WORKDIR_LABEL: &str = "com.docker.compose.project.working_dir";
/// A wedged docker daemon must not hang the pass.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
const DOWN_TIMEOUT: Duration = Duration::from_secs(120);

/// One compose project: its running containers, grouped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComposeProject {
    pub name: String,
    pub containers: Vec<String>,
    /// The first container's; [`Self::origins`] has them all.
    pub working_dir: Option<PathBuf>,
    /// Distinct values of the `claude.session` label across its containers.
    pub sessions: Vec<String>,
    /// Distinct origins of its containers: one project can be started from several places.
    pub origins: Vec<Origin>,
}

/// Where a container was started from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub working_dir: Option<PathBuf>,
    /// The label; empty when it was filled from an unset variable, which says
    /// that a person started the container, not a session.
    pub session: Option<String>,
}

impl Origin {
    fn names_session(&self) -> bool {
        self.session.as_ref().is_some_and(|id| !id.is_empty())
    }
}

#[derive(Debug, Clone)]
pub struct ComposeFinding {
    pub project: ComposeProject,
    pub judged: Judged,
}

/// Group the output of `docker inspect <ids…>` into compose projects.
/// Containers outside compose are ignored.
pub fn parse_inspect(json: &str) -> anyhow::Result<Vec<ComposeProject>> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Container {
        name: String,
        config: Option<Config>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Config {
        labels: Option<std::collections::HashMap<String, String>>,
    }

    let containers: Vec<Container> = serde_json::from_str(json)?;
    let mut projects: Vec<ComposeProject> = Vec::new();
    for c in containers {
        let labels = c.config.and_then(|c| c.labels).unwrap_or_default();
        let Some(name) = labels.get(PROJECT_LABEL) else {
            continue;
        };
        let origin = Origin {
            working_dir: labels.get(WORKDIR_LABEL).map(PathBuf::from),
            session: labels.get(SESSION_LABEL).map(|id| id.trim().to_string()),
        };
        let idx = match projects.iter().position(|p| &p.name == name) {
            Some(i) => i,
            None => {
                projects.push(ComposeProject {
                    name: name.clone(),
                    working_dir: origin.working_dir.clone(),
                    ..Default::default()
                });
                projects.len() - 1
            }
        };
        let p = &mut projects[idx];
        p.containers
            .push(c.name.trim_start_matches('/').to_string());
        if let Some(id) = &origin.session
            && origin.names_session()
            && !p.sessions.contains(id)
        {
            p.sessions.push(id.clone());
        }
        if !p.origins.contains(&origin) {
            p.origins.push(origin);
        }
    }
    for p in &mut projects {
        p.containers.sort();
    }
    Ok(projects)
}

/// Decide about every compose project an agent session owns.
///
/// - `claude.session` label: exact owner, judged like a marked process.
/// - `working_dir` inside a linked git worktree: owned by the sessions in that dir.
/// - `working_dir` gone from disk: owned by the sessions that worked in it; without one only reported.
/// - Anything else (main checkouts, other repos) is never claimed.
///
/// `compose down` stops every container, so a project is reaped only if each
/// of its origins may be.
pub fn assess_compose(
    projects: &[ComposeProject],
    sessions: &Sessions,
    policy: &Policy,
    now: SystemTime,
    checkout: &dyn Fn(&Path) -> Option<Checkout>,
) -> Vec<ComposeFinding> {
    projects
        .iter()
        .filter_map(|p| {
            let mut judged = judge_project(p, sessions, policy, now, checkout)?;
            let allowed_dir = p
                .origins
                .iter()
                .filter_map(|o| o.working_dir.as_deref())
                .find_map(|d| policy.allowed_path(&canonical(d)));
            if let Some(a) = allowed_dir {
                judged.decision = Decision::new(
                    Verdict::Keep,
                    Rule::Allowlist,
                    format!("under {} in allow.paths", a.display()),
                );
            } else if policy.allows_compose(&p.name) {
                judged.decision = Decision::new(
                    Verdict::Keep,
                    Rule::Allowlist,
                    format!("{} is in allow.compose_project", p.name),
                );
            }
            Some(ComposeFinding {
                project: p.clone(),
                judged,
            })
        })
        .collect()
}

fn judge_project(
    p: &ComposeProject,
    sessions: &Sessions,
    policy: &Policy,
    now: SystemTime,
    checkout: &dyn Fn(&Path) -> Option<Checkout>,
) -> Option<Judged> {
    if p.sessions.len() > 1 {
        return Some(conflict(
            p.sessions.join(", "),
            p.working_dir.clone(),
            "several sessions",
            format!("containers carry different {SESSION_LABEL} labels"),
        ));
    }
    let label = p.sessions.first();
    let mut claims: Vec<Judged> = label
        .and_then(|id| judge_ids(&[id.as_str()], sessions, policy, now))
        .into_iter()
        .collect();

    // A label also speaks for the unlabelled containers started from the same
    // dir, unless the sessions of that dir have a say.
    let covered = |o: &Origin| {
        o.session.is_none()
            && o.working_dir.is_some()
            && p.origins
                .iter()
                .any(|l| l.names_session() && l.working_dir == o.working_dir)
    };
    let mut unowned = None;
    for o in &p.origins {
        let dir = o.working_dir.as_deref();
        let claim = dir.and_then(|d| judge_dir(d, sessions, policy, now, checkout));
        if o.names_session() {
            // Another session that works in the same worktree may use the stack.
            claims.extend(claim.filter(|c| c.decision.verdict == Verdict::Keep));
            continue;
        }
        match claim {
            Some(claim) if claim.decision.rule == Rule::ComposeDirGone && covered(o) => {}
            Some(claim) => claims.push(claim),
            None if covered(o) => {}
            None => unowned = Some(o),
        }
    }

    let judged = claims.into_iter().min_by_key(keep_rank)?;
    match unowned {
        Some(o) if judged.is_reap() => {
            let place = match &o.working_dir {
                Some(d) => format!("a container started from {}", d.display()),
                None => "a container without a working dir".into(),
            };
            Some(conflict(
                "(no session)".into(),
                o.working_dir.clone(),
                "no owner",
                format!(
                    "{place} belongs to no session, and `compose down` would stop it too; the rest: {}",
                    judged.decision.reason
                ),
            ))
        }
        _ => Some(judged),
    }
}

/// Of several claims the lowest decides: the strongest reason to keep first, `Reap` last.
fn keep_rank(j: &Judged) -> u8 {
    match (j.decision.verdict, j.decision.rule) {
        (Verdict::Keep, Rule::SessionRunning | Rule::SessionWaiting) => 0,
        (Verdict::Keep, _) if j.is_uncertain() => 1,
        (Verdict::Keep, _) => 2,
        (Verdict::Report, _) => 3,
        (Verdict::Reap, _) => 4,
    }
}

fn conflict(owner: String, cwd: Option<PathBuf>, state: &str, reason: String) -> Judged {
    Judged {
        ownership: Ownership {
            owner,
            owner_title: None,
            owner_cwd: cwd,
            owner_state: state.into(),
            shared: false,
        },
        decision: Decision::new(Verdict::Keep, Rule::LabelConflict, reason),
        last_activity: None,
    }
}

/// Judge what was started from `dir` without a label; `None` when nobody provably owns it.
fn judge_dir(
    dir: &Path,
    sessions: &Sessions,
    policy: &Policy,
    now: SystemTime,
    checkout: &dyn Fn(&Path) -> Option<Checkout>,
) -> Option<Judged> {
    // Gone means NotFound; a dir we may not read is not evidence of anything.
    let gone = matches!(std::fs::symlink_metadata(dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if gone {
        // Another branch may lack this dir. The worktree around it is still there.
        if let Some(judged) = crate::git::nearest(dir, checkout)
            .filter(|c| c.is_linked_worktree)
            .and_then(|c| judge_worktree(&c.toplevel, sessions, policy, now))
        {
            return Some(judged);
        }
        let judged = judge_worktree(&canonical(dir), sessions, policy, now);
        // Git cannot say any more whether it was a linked worktree. Only the
        // dirs that Claude makes for its sessions are known to be one; the
        // stack of a deleted main checkout is not a session's.
        if let Some(j) = judged.filter(|j| made_by_claude(dir) || !j.is_reap()) {
            return Some(j);
        }
        let gone = format!("compose working dir {} no longer exists", dir.display());
        let decision = if !sessions.problems.is_empty() || sessions.sessions.is_empty() {
            let why = format!("{gone}, but session sources are incomplete");
            Decision::new(Verdict::Keep, Rule::SourcesIncomplete, why)
        } else {
            let why = format!("{gone} and no session is known to have started the stack");
            Decision::new(Verdict::Report, Rule::ComposeDirGone, why)
        };
        return Some(Judged {
            ownership: Ownership {
                owner: "(no session)".into(),
                owner_title: None,
                owner_cwd: Some(dir.to_path_buf()),
                owner_state: "dir gone".into(),
                shared: false,
            },
            decision,
            last_activity: None,
        });
    }
    let co = checkout(dir).filter(|c| c.is_linked_worktree)?;
    judge_worktree(&co.toplevel, sessions, policy, now)
}

/// Stop a compose project and remove its containers and networks (never volumes).
pub fn compose_down(project: &str) -> Result<(), String> {
    let mut cmd = std::process::Command::new("docker");
    cmd.args(["compose", "-p", project, "down"]);
    // Compose looks for a compose file and `.env` in its working dir and the
    // dirs above, and for more settings in the environment. The pass may have
    // been started inside any project; only the name counts.
    drop_inherited(&mut cmd, "COMPOSE_", &[]);
    cmd.env("COMPOSE_DISABLE_ENV_FILE", "1").current_dir("/");
    let out = output_with_timeout(&mut cmd, DOWN_TIMEOUT)
        .ok_or("docker compose down did not finish in time")?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Whether containers may run although [`list_projects`] gave none: docker is
/// there, and it is not its daemon that is off.
pub fn may_hide_containers() -> bool {
    let ask = |args: &[&str]| {
        let mut cmd = std::process::Command::new("docker");
        output_with_timeout(cmd.args(args), QUERY_TIMEOUT)
    };
    match ask(&["ps", "-q"]) {
        None => ask(&["--version"]).is_some(),
        Some(out) if out.status.success() => true,
        Some(out) => {
            let why = String::from_utf8_lossy(&out.stderr).to_lowercase();
            why.contains("permission denied") || !why.contains("connect")
        }
    }
}

/// Running compose projects, or `None` when docker is not installed or not running.
pub fn list_projects() -> Option<Vec<ComposeProject>> {
    let ids = output_with_timeout(
        std::process::Command::new("docker").args(["ps", "-q"]),
        QUERY_TIMEOUT,
    )?;
    if !ids.status.success() {
        return None;
    }
    let ids: Vec<String> = String::from_utf8_lossy(&ids.stdout)
        .split_whitespace()
        .map(String::from)
        .collect();
    if ids.is_empty() {
        return Some(Vec::new());
    }
    let out = output_with_timeout(
        std::process::Command::new("docker")
            .arg("inspect")
            .args(&ids),
        QUERY_TIMEOUT,
    )?;
    // Containers can stop between `ps` and `inspect`; inspect still prints the rest.
    parse_inspect(&String::from_utf8_lossy(&out.stdout)).ok()
}
