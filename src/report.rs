//! Human-readable report of findings, grouped by owning session.

use std::collections::{BTreeMap, HashSet};

use crate::assess::{Decision, Finding, Kind, Verdict};
use crate::disk::ArtifactFinding;
use crate::os::format_duration;
use crate::pass::Assessment;
use crate::text::{format_bytes, printable, short, tilde};

pub struct ReportOptions {
    /// Also list kept processes.
    pub all: bool,
    /// Header line, e.g. "status" or "run (dry-run)".
    pub title: String,
}

pub fn render(a: &Assessment, opts: &ReportOptions) -> String {
    let mut out = String::new();
    line(
        &mut out,
        format!(
            "ghostsweep {} · {} sessions read",
            opts.title,
            a.sessions.sessions.len()
        ),
    );
    for p in &a.sessions.problems {
        line(&mut out, format!("  ! source problem: {p}"));
    }
    render_processes(&mut out, &a.procs, opts);
    render_simulators(&mut out, a, opts);
    render_compose(&mut out, a, opts);
    render_artifacts(&mut out, a, opts);
    heading(
        &mut out,
        format!(
            "{}{}",
            summary(a),
            if opts.all {
                ""
            } else {
                " (use --all to list kept)"
            }
        ),
    );
    out
}

/// Every line goes through here: titles, commands and paths come from outside.
fn line(out: &mut String, text: String) {
    out.push_str(&printable(&text));
    out.push('\n');
}

/// A line with an empty one above it.
fn heading(out: &mut String, text: String) {
    out.push('\n');
    line(out, text);
}

fn tag(v: Verdict) -> &'static str {
    match v {
        Verdict::Reap => "REAP  ",
        Verdict::Keep => "keep  ",
        Verdict::Report => "REPORT",
    }
}

fn decision_text(d: &Decision) -> String {
    format!("[{}] {}", d.rule, d.reason)
}

fn render_simulators(out: &mut String, a: &Assessment, opts: &ReportOptions) {
    let shown: Vec<_> = a
        .simulators
        .iter()
        .filter(|f| opts.all || f.judged.decision.verdict != Verdict::Keep)
        .collect();
    if shown.is_empty() {
        return;
    }
    heading(out, "● iOS simulators".into());
    for f in shown {
        line(
            out,
            format!(
                "  {} {} ({})  {}",
                tag(f.judged.decision.verdict),
                f.simulator.name,
                f.simulator.udid,
                decision_text(&f.judged.decision)
            ),
        );
    }
}

fn render_compose(out: &mut String, a: &Assessment, opts: &ReportOptions) {
    let shown: Vec<_> = a
        .compose
        .iter()
        .filter(|f| opts.all || f.judged.decision.verdict != Verdict::Keep)
        .collect();
    if shown.is_empty() {
        return;
    }
    heading(out, "● docker compose".into());
    for f in shown {
        let o = &f.judged.ownership;
        line(
            out,
            format!(
                "  {} {}  ({} containers)  {} · owner {} [{}]",
                tag(f.judged.decision.verdict),
                f.project.name,
                f.project.containers.len(),
                decision_text(&f.judged.decision),
                o.owner,
                o.owner_state
            ),
        );
    }
}

fn render_artifacts(out: &mut String, a: &Assessment, opts: &ReportOptions) {
    for (title, worktrees) in [("● build output", false), ("● whole worktrees", true)] {
        let shown = a
            .artifacts
            .iter()
            .filter(|f| f.is_worktree() == worktrees)
            .filter(|f| opts.all || f.judged.decision.verdict != Verdict::Keep);
        render_dirs(out, title, shown.collect());
    }
}

fn render_dirs(out: &mut String, title: &str, shown: Vec<&ArtifactFinding>) {
    if shown.is_empty() {
        return;
    }
    heading(out, title.into());
    for f in shown {
        line(
            out,
            format!(
                "  {} {:>9}  {}  {} · owner {}",
                tag(f.judged.decision.verdict),
                format_bytes(f.bytes),
                tilde(&f.path.display().to_string()),
                decision_text(&f.judged.decision),
                match f.judged.is_unowned() {
                    true => "none",
                    false => &f.judged.ownership.owner,
                }
            ),
        );
    }
}

fn summary(a: &Assessment) -> String {
    let decisions = a.decisions();
    let total = |v: Verdict| {
        decisions
            .iter()
            .filter(|(verdict, _)| *verdict == v)
            .count()
    };
    let reap_procs: Vec<_> = a.procs.iter().filter(|f| f.judged.is_reap()).collect();
    let count = |is: fn(&Kind) -> bool| reap_procs.iter().filter(|f| is(&f.kind)).count();
    let emulators = count(|k| matches!(k, Kind::AndroidEmulator { .. }));
    let vms = match count(|k| matches!(k, Kind::VirtualMachine { .. })) {
        0 => String::new(),
        n => format!(", {n} virtual machines"),
    };
    let sims = a.simulators.iter().filter(|f| f.judged.is_reap()).count();
    let compose = a.compose.iter().filter(|f| f.judged.is_reap()).count();
    let reaped = a.artifacts.iter().filter(|f| f.judged.is_reap());
    let (worktrees, dirs): (Vec<_>, Vec<_>) = reaped.partition(|f| f.is_worktree());
    let worktrees = match worktrees.len() {
        0 => String::new(),
        n => format!(", {n} whole worktrees"),
    };
    let mut s = format!(
        "Summary: {} processes to reap ({emulators} emulators{vms}), {sims} simulators, {compose} compose stacks, {} build dirs ({}){worktrees}, {} reported, {} kept",
        reap_procs.len(),
        dirs.len(),
        format_bytes(dirs.iter().map(|f| f.bytes).sum()),
        total(Verdict::Report),
        total(Verdict::Keep),
    );
    if !a.docker_available {
        s.push_str("; docker not available");
    }
    s
}

fn render_processes(out: &mut String, findings: &[Finding], opts: &ReportOptions) {
    let shown: Vec<&Finding> = findings
        .iter()
        .filter(|f| opts.all || f.judged.decision.verdict != Verdict::Keep)
        .collect();
    let reap_pids: HashSet<u32> = findings
        .iter()
        .filter(|f| f.judged.is_reap())
        .map(|f| f.pid)
        .collect();

    let mut groups: BTreeMap<&str, Vec<&Finding>> = BTreeMap::new();
    for f in &shown {
        groups
            .entry(f.judged.ownership.owner.as_str())
            .or_default()
            .push(f);
    }
    for (owner, mut list) in groups {
        list.sort_by_key(|f| f.pid);
        let head = list[0];
        let title = head
            .judged
            .ownership
            .owner_title
            .as_deref()
            .map(|t| format!(" «{t}»"))
            .unwrap_or_default();
        let cwd = head
            .judged
            .ownership
            .owner_cwd
            .as_ref()
            .map(|c| format!(" · {}", tilde(&c.display().to_string())))
            .unwrap_or_default();
        heading(
            out,
            format!(
                "● {owner}{title} [{}]{cwd}",
                head.judged.ownership.owner_state
            ),
        );
        for f in list {
            // A process under another reaped process goes with it; show it indented.
            let nested = f.ppid.is_some_and(|pp| reap_pids.contains(&pp)) && f.judged.is_reap();
            let indent = if nested { "    └ " } else { "  " };
            let tag = tag(f.judged.decision.verdict);
            let what = match &f.kind {
                Kind::AndroidEmulator { avd, port } => format!(
                    "emulator {}{}",
                    avd.as_deref().unwrap_or("?"),
                    port.map(|p| format!(" :{p}")).unwrap_or_default()
                ),
                Kind::VirtualMachine { name } => format!("virtual machine {name}"),
                Kind::Process => short(&f.command, 70),
            };
            line(
                out,
                format!(
                    "{indent}{tag} {:>6}  {what}  [{}] {} · age {}",
                    f.pid,
                    f.judged.decision.rule,
                    f.judged.decision.reason,
                    format_duration(f.age)
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assess::{Judged, Ownership};
    use crate::rule::Rule;
    use crate::simulator::{Simulator, SimulatorFinding};

    #[test]
    fn the_report_has_no_control_characters_from_outside() {
        let bad = "a\x1b[31m\nb\u{202e}";
        let mut a = Assessment::default();
        a.sessions.problems.push(bad.into());
        a.simulators.push(SimulatorFinding {
            simulator: Simulator {
                udid: "U".into(),
                name: bad.into(),
                booted_at: None,
            },
            judged: Judged {
                ownership: Ownership::default(),
                decision: Decision::new(Verdict::Reap, Rule::SimulatorStale, bad),
                last_activity: None,
            },
        });
        let text = render(
            &a,
            &ReportOptions {
                all: true,
                title: "status".into(),
            },
        );
        assert!(!text.contains(['\x1b', '\u{202e}']), "{text:?}");
        // Title, problem, blank, heading, simulator, blank, summary.
        assert_eq!(text.lines().count(), 7, "{text:?}");
    }
}
