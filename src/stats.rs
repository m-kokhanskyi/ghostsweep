//! What ghostsweep has achieved, counted from the history of its actions.

use chrono::{Days, NaiveDate};

use crate::log::{Action, Effect, Entry, Kind, local_time};
use crate::text::{cells, fit, format_bytes, printable};

const DAY_ROWS: u64 = 14;
const PROJECT_ROWS: usize = 6;
const BAR: usize = 24;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Totals {
    pub processes: usize,
    pub emulators: usize,
    pub vms: usize,
    pub simulators: usize,
    pub stacks: usize,
    pub dirs: usize,
    pub teardowns: usize,
    pub failures: usize,
    /// Disk space of deleted build output.
    pub disk: u64,
    /// Resident memory of stopped processes at the moment they were judged.
    pub memory: u64,
}

impl Totals {
    /// Count one action.
    pub fn add(&mut self, e: &Entry) {
        let bytes = e.bytes.unwrap_or(0);
        match (e.effect, &e.action) {
            (Effect::Skipped, _) => {}
            (Effect::Failed, _) => self.failures += 1,
            (Effect::Done, Action::Stop) => {
                match e.kind {
                    Kind::Emulator => self.emulators += 1,
                    Kind::Vm => self.vms += 1,
                    _ => self.processes += 1,
                }
                self.memory += bytes;
            }
            (Effect::Done, Action::Delete) => {
                self.dirs += 1;
                self.disk += bytes;
            }
            (Effect::Done, Action::Shutdown) => self.simulators += 1,
            (Effect::Done, Action::ComposeDown) => self.stacks += 1,
            (Effect::Done, Action::Teardown) => self.teardowns += 1,
            (Effect::Done, _) => {}
        }
    }

    /// `2 emulators`, `1 process`: everything that was stopped, but teardowns.
    pub fn stopped(&self) -> Vec<String> {
        [
            count(self.emulators, "emulator", "emulators"),
            count(self.vms, "virtual machine", "virtual machines"),
            count(self.simulators, "simulator", "simulators"),
            count(self.processes, "process", "processes"),
            count(self.stacks, "docker stack", "docker stacks"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// `1 folder`, `2 folders`; nothing for none.
pub fn count(n: usize, one: &str, many: &str) -> Option<String> {
    (n > 0).then(|| format!("{n} {}", if n == 1 { one } else { many }))
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    /// Day of the first action.
    pub since: Option<NaiveDate>,
    pub today: Totals,
    /// Today and the six days before it.
    pub week: Totals,
    pub all: Totals,
    /// Every day of the last two weeks, oldest first, from the first action on.
    pub days: Vec<(NaiveDate, Totals)>,
    /// Disk freed per project, biggest first.
    pub projects: Vec<(String, u64)>,
    /// For each of `days`, the disk freed per project, in the order of `projects`.
    pub project_days: Vec<Vec<u64>>,
    /// Day of the first stop whose memory was recorded; older entries have none.
    pub memory_since: Option<NaiveDate>,
    /// What a person achieved, or tried and failed to, in the UI.
    pub by_hand: usize,
}

/// A path in `<repo>/.claude/worktrees/<name>`. The dir may be long gone, so
/// only the path can tell.
pub struct Worktree<'a> {
    /// Up to the name: other repositories may have a worktree of the same name.
    pub root: &'a str,
    /// The name of the repository's directory.
    pub project: &'a str,
    pub name: &'a str,
    /// The rest of the path.
    pub inside: &'a str,
}

impl<'a> Worktree<'a> {
    pub fn of(path: &'a str) -> Option<Self> {
        const PLACE: &str = "/.claude/worktrees/";
        // A session in a worktree makes those of its subagents inside that one.
        let (repo, _) = path.split_once(PLACE)?;
        let (_, rest) = path.rsplit_once(PLACE)?;
        let (name, inside) = rest.split_once('/').unwrap_or((rest, ""));
        Some(Worktree {
            root: &path[..path.len() - rest.len() + name.len()],
            project: repo.rsplit('/').next().unwrap_or(repo),
            name,
            inside,
        })
    }
}

impl Stats {
    pub fn new(history: &[Entry], now: u64) -> Stats {
        let mut s = Stats::default();
        let today = local_time(now).date_naive();
        let week_start = today - Days::new(6);
        let mut by_day = std::collections::BTreeMap::<NaiveDate, Totals>::new();
        let mut projects = std::collections::BTreeMap::<String, u64>::new();
        let mut project_days = std::collections::HashMap::<(NaiveDate, String), u64>::new();
        for e in history {
            let on = local_time(e.ts).date_naive();
            s.since = Some(s.since.map_or(on, |d| d.min(on)));
            if e.action == Action::Stop && e.bytes.is_some() {
                s.memory_since = Some(s.memory_since.map_or(on, |d| d.min(on)));
            }
            s.all.add(e);
            if on >= week_start {
                s.week.add(e);
            }
            if on == today {
                s.today.add(e);
            }
            by_day.entry(on).or_default().add(e);
            if e.by_hand() && e.effect != Effect::Skipped {
                s.by_hand += 1;
            }
            if let (Kind::Dir, Some(bytes @ 1..)) = (e.kind, e.bytes) {
                let project = Worktree::of(&e.name).map_or("other worktrees", |w| w.project);
                *projects.entry(project.into()).or_default() += bytes;
                *project_days.entry((on, project.into())).or_default() += bytes;
            }
        }
        if let Some(since) = s.since {
            s.days = (0..DAY_ROWS)
                .rev()
                .map(|ago| today - Days::new(ago))
                .filter(|d| *d >= since)
                .map(|d| (d, by_day.remove(&d).unwrap_or_default()))
                .collect();
        }
        s.projects = projects.into_iter().collect();
        s.projects
            .sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
        let freed = |on: NaiveDate, project: &str| {
            let key = (on, project.to_string());
            project_days.get(&key).copied().unwrap_or(0)
        };
        s.project_days = s
            .days
            .iter()
            .map(|(on, _)| s.projects.iter().map(|(p, _)| freed(*on, p)).collect())
            .collect();
        s
    }

    /// What was cleaned: a name and its amounts today, in 7 days and in all.
    pub fn table(&self) -> Vec<(&'static str, [String; 3])> {
        let periods = [&self.today, &self.week, &self.all];
        let mut rows = vec![("disk freed", periods.map(|t| format_bytes(t.disk)))];
        if self.memory_since.is_some() {
            rows.push(("memory freed", periods.map(|t| format_bytes(t.memory))));
        }
        let counts: [(&str, Count); 8] = [
            ("build dirs", |t| t.dirs),
            ("processes", |t| t.processes),
            ("emulators", |t| t.emulators),
            ("VMs", |t| t.vms),
            ("simulators", |t| t.simulators),
            ("docker stacks", |t| t.stacks),
            ("teardowns", |t| t.teardowns),
            ("failed", |t| t.failures),
        ];
        for (name, count) in counts {
            if count(&self.all) > 0 {
                rows.push((name, periods.map(|t| count(t).to_string())));
            }
        }
        rows
    }

    /// The report as text: `stats`, and the screen when it is too small for charts.
    pub fn lines(&self) -> Vec<String> {
        let Some(since) = self.since else {
            return vec!["Nothing was cleaned up yet.".into()];
        };
        let mut out = vec![
            format!("Since {since}"),
            String::new(),
            format!(
                "{:<16}{:>10}{:>10}{:>10}",
                "", "today", "7 days", "all time"
            ),
        ];
        for (name, [a, b, c]) in self.table() {
            out.push(format!("{name:<16}{a:>10}{b:>10}{c:>10}"));
        }
        if let Some(from) = self.memory_since.filter(|d| *d > since) {
            out.push(format!("\nMemory is counted since {from}"));
        }
        if self.by_hand > 0 {
            out.push(format!("\n{} of these were done by hand", self.by_hand));
        }

        out.extend([String::new(), "By day".into()]);
        let most = self.days.iter().map(|(_, t)| t.disk).max().unwrap_or(0);
        for (date, t) in &self.days {
            let stopped = t.processes + t.emulators + t.vms + t.simulators + t.stacks + t.teardowns;
            let line = format!(
                "  {}  {:<BAR$}  {:>7}  {stopped} stopped",
                date.format("%b %d"),
                bar(t.disk, most),
                format_bytes(t.disk),
            );
            out.push(line);
        }
        if !self.projects.is_empty() {
            out.extend([String::new(), "Disk freed by project".into()]);
            let most = self.projects[0].1;
            for (name, bytes) in self.projects.iter().take(PROJECT_ROWS) {
                let name = fit(&printable(name), NAME);
                out.push(format!(
                    "  {name}{}  {:<BAR$}  {:>7}",
                    " ".repeat(NAME - cells(&name)),
                    bar(*bytes, most),
                    format_bytes(*bytes)
                ));
            }
        }
        out.iter()
            .flat_map(|l| l.split('\n'))
            .map(|l| l.trim_end().to_string())
            .collect()
    }
}

/// Cells of the project column.
const NAME: usize = 20;

type Count = fn(&Totals) -> usize;

/// Up to [`BAR`] blocks; anything above zero gets at least one.
fn bar(value: u64, most: u64) -> String {
    if value == 0 || most == 0 {
        return String::new();
    }
    let blocks = (value as f64 / most as f64 * BAR as f64).round() as usize;
    "█".repeat(blocks.clamp(1, BAR))
}
