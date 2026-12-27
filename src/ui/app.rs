//! The screen's state and what each key does to it. Nothing here touches the
//! machine: a key may return a [`Job`], which the loop runs on a worker thread.

use std::cell::Cell;
use std::collections::HashSet;
use std::time::Duration;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::model::{Exception, Group, Item, groups, may_clean};
use crate::assess::Verdict;
use crate::cleanups::Section;
use crate::config::Mode;
use crate::os::format_duration;
use crate::pass::Assessment;
use crate::rule::Rule;
use crate::stats::Stats;
use crate::text::{fit, tilde};
use crate::trash;

/// Work for the worker thread.
#[derive(Debug, Clone)]
pub enum Job {
    /// Look at the machine again; `disk` also measures build output (slow).
    Refresh {
        disk: bool,
    },
    /// Stop these by hand. `session` is set when a whole session is stopped:
    /// the worker checks once more that nobody works in it.
    Stop {
        items: Vec<Item>,
        session: Option<String>,
    },
    /// One pass, the same as the timer runs.
    Clean,
    SetMode(Mode),
    Allow(Exception),
    /// Bring deleted build output back.
    Restore(Box<trash::Item>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Resources,
    /// What was cleaned from which session.
    Cleaned,
    /// Deleted build output that can be brought back.
    Trash,
    Stats,
}

/// A session's title in a question: long enough to know it, short enough to
/// leave the rest of the question on the screen.
const TITLE: usize = 60;

#[derive(Debug, Clone)]
pub enum Modal {
    /// `y` runs the job, anything else closes.
    Confirm { lines: Vec<String>, job: Job },
    /// Editing an `[allow]` value.
    Input {
        item: Box<Item>,
        exception: Exception,
        problem: Option<&'static str>,
    },
}

/// What the status line at the top says about the timer.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub mode: Mode,
    pub timer: Option<bool>,
    pub last_pass: Option<String>,
    pub cleaned: Vec<Section>,
    /// The latest first.
    pub trash: Vec<trash::Item>,
    pub trash_for: Duration,
    pub stats: Stats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Group(usize),
    Item(usize, usize),
}

/// A line of the cleaned tab; the indices are section, session, detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanedRow {
    Gap,
    Section(usize),
    Session(usize, usize),
    Detail(usize, usize, usize),
}

impl CleanedRow {
    /// The session a line belongs to. The cursor skips lines without one.
    fn session(self) -> Option<(usize, usize)> {
        match self {
            CleanedRow::Session(s, r) | CleanedRow::Detail(s, r, _) => Some((s, r)),
            _ => None,
        }
    }
}

pub struct App {
    pub tab: Tab,
    pub groups: Vec<Group>,
    pub expanded: HashSet<String>,
    pub selected: usize,
    /// Keys of the opened sessions in the cleaned tab.
    pub cleaned_open: HashSet<String>,
    pub cleaned_selected: usize,
    pub trash_selected: usize,
    /// First visible line of the statistics. Drawing pulls it back to the last
    /// useful one, because only then the height of the window is known.
    pub stats_scroll: Cell<usize>,
    pub facts: Facts,
    pub modal: Option<Modal>,
    /// The last result or problem.
    pub message: String,
    /// What the worker is doing.
    pub busy: Option<&'static str>,
    /// The machine has been looked at, so an empty list means there is nothing.
    pub seen: bool,
    /// Build output has been measured at least once.
    pub disk_known: bool,
    /// The last try to measure it did not work.
    pub disk_failed: bool,
    pub quit: bool,
    assessment: Assessment,
}

impl Default for App {
    fn default() -> Self {
        App {
            tab: Tab::Resources,
            groups: Vec::new(),
            expanded: HashSet::new(),
            selected: 0,
            cleaned_open: HashSet::new(),
            cleaned_selected: 0,
            trash_selected: 0,
            stats_scroll: Cell::new(0),
            facts: Facts::default(),
            modal: None,
            message: String::new(),
            busy: None,
            seen: false,
            disk_known: false,
            disk_failed: false,
            quit: false,
            assessment: Assessment::default(),
        }
    }
}

impl App {
    /// A look at the machine did not work; what is shown stays.
    pub fn look_failed(&mut self, why: String, disk: bool) {
        self.message = why;
        self.disk_failed |= disk;
    }

    /// Show a new assessment, keeping the cursor on the same resource. One
    /// made without looking at the disk keeps the build output seen before.
    pub fn show(&mut self, mut a: Assessment, disk: bool) {
        self.seen = true;
        if disk {
            self.disk_known = true;
            self.disk_failed = false;
        } else {
            a.artifacts = std::mem::take(&mut self.assessment.artifacts);
        }
        let at = self.row_key(self.selected);
        self.groups = groups(&a);
        self.assessment = a;
        let rows = self.rows();
        self.selected = at
            .and_then(|k| (0..rows.len()).find(|i| self.row_key(*i).as_ref() == Some(&k)))
            .unwrap_or(self.selected)
            .min(rows.len().saturating_sub(1));
    }

    /// Show new facts, keeping the cursor on the same cleaned session.
    pub fn show_facts(&mut self, facts: Facts) {
        let first_time = self.facts.cleaned.is_empty();
        let at = self.cleaned_at().map(|(s, r)| self.cleaned_key(s, r));
        let trashed = self.facts.trash.get(self.trash_selected).map(|i| i.id);
        self.facts = facts;
        let trash = &self.facts.trash;
        self.trash_selected = (trash.iter().position(|i| Some(i.id) == trashed))
            .unwrap_or(self.trash_selected)
            .min(trash.len().saturating_sub(1));
        // One session cleaned: that is what the notification was about.
        if first_time && let Some([only]) = self.facts.cleaned.first().map(|s| &s.rows[..]) {
            self.cleaned_open.insert(only.key.clone());
        }
        let rows = self.cleaned_rows();
        let same = |row: &CleanedRow| match (*row, &at) {
            (CleanedRow::Session(s, r), Some(key)) => self.cleaned_key(s, r) == *key,
            _ => false,
        };
        let kept = rows.get(self.cleaned_selected).and_then(|r| r.session());
        if kept.map(|(s, r)| self.cleaned_key(s, r)) != at || at.is_none() {
            self.cleaned_selected = rows
                .iter()
                .position(same)
                .or_else(|| rows.iter().position(|r| r.session().is_some()))
                .unwrap_or(0);
        }
    }

    fn cleaned_key(&self, s: usize, r: usize) -> String {
        self.facts.cleaned[s].rows[r].key.clone()
    }

    fn cleaned_at(&self) -> Option<(usize, usize)> {
        self.cleaned_rows().get(self.cleaned_selected)?.session()
    }

    /// The lines of the cleaned tab.
    pub fn cleaned_rows(&self) -> Vec<CleanedRow> {
        let mut out = Vec::new();
        for (s, section) in self.facts.cleaned.iter().enumerate() {
            if s > 0 {
                out.push(CleanedRow::Gap);
            }
            out.push(CleanedRow::Section(s));
            for (r, row) in section.rows.iter().enumerate() {
                out.push(CleanedRow::Session(s, r));
                if self.cleaned_open.contains(&row.key) {
                    out.extend((0..row.details().len()).map(|d| CleanedRow::Detail(s, r, d)));
                }
            }
        }
        out
    }

    pub fn problems(&self) -> &[String] {
        &self.assessment.sessions.problems
    }

    pub fn docker_available(&self) -> bool {
        self.assessment.docker_available
    }

    /// The visible lines: each group, then its items when it is open.
    pub fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for (g, group) in self.groups.iter().enumerate() {
            rows.push(Row::Group(g));
            if self.expanded.contains(&group.owner) {
                rows.extend((0..group.items.len()).map(|i| Row::Item(g, i)));
            }
        }
        rows
    }

    pub fn selected_row(&self) -> Option<Row> {
        self.rows().get(self.selected).copied()
    }

    fn row_key(&self, i: usize) -> Option<String> {
        Some(match *self.rows().get(i)? {
            Row::Group(g) => format!("group {}", self.groups[g].owner),
            Row::Item(g, i) => self.groups[g].items[i].key(),
        })
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Option<Job> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return None;
        }
        match self.modal.take() {
            Some(modal) => self.on_modal_key(modal, key),
            None => self.on_main_key(key),
        }
    }

    fn on_modal_key(&mut self, modal: Modal, key: KeyEvent) -> Option<Job> {
        match modal {
            Modal::Confirm { job, .. } => match key.code {
                KeyCode::Char('y') => return Some(job),
                _ => self.message = "cancelled".into(),
            },
            Modal::Input {
                item,
                mut exception,
                ..
            } => {
                let mut problem = None;
                match key.code {
                    KeyCode::Esc => {
                        self.message = "cancelled".into();
                        return None;
                    }
                    KeyCode::Enter => {
                        problem = item.exception_problem(&exception.value);
                        if problem.is_none() {
                            return Some(Job::Allow(exception));
                        }
                    }
                    KeyCode::Backspace => {
                        exception.value.pop();
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        exception.value.clear()
                    }
                    KeyCode::Char(c) => exception.value.push(c),
                    _ => {}
                }
                self.modal = Some(Modal::Input {
                    item,
                    exception,
                    problem,
                });
            }
        }
        None
    }

    fn on_main_key(&mut self, key: KeyEvent) -> Option<Job> {
        self.message.clear();
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Tab => {
                self.tab = match self.tab {
                    Tab::Resources => Tab::Cleaned,
                    Tab::Cleaned => Tab::Trash,
                    Tab::Trash => Tab::Stats,
                    Tab::Stats => Tab::Resources,
                }
            }
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::PageDown => self.step(15),
            KeyCode::PageUp => self.step(-15),
            KeyCode::Home | KeyCode::Char('g') => self.step(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.step(isize::MAX / 2),
            KeyCode::Char('r') => return Some(Job::Refresh { disk: true }),
            KeyCode::Char('m') => self.ask_mode(),
            KeyCode::Char('c') => self.ask_clean(),
            _ if self.tab == Tab::Stats => {}
            KeyCode::Enter if self.tab == Tab::Trash => self.ask_restore(),
            _ if self.tab == Tab::Trash => {}
            KeyCode::Enter | KeyCode::Char(' ') => self.toggle(),
            KeyCode::Right | KeyCode::Char('l') => self.set_open(true),
            KeyCode::Left | KeyCode::Char('h') => self.set_open(false),
            _ if self.tab != Tab::Resources => {}
            KeyCode::Char('x') => self.ask_stop(),
            KeyCode::Char('a') => self.ask_allow(),
            _ => {}
        }
        None
    }

    fn step(&mut self, by: isize) {
        let (at, len) = match self.tab {
            Tab::Resources => (self.selected, self.rows().len()),
            Tab::Cleaned => return self.step_cleaned(by),
            Tab::Trash => (self.trash_selected, self.facts.trash.len()),
            Tab::Stats => (self.stats_scroll.get(), self.facts.stats.lines().len()),
        };
        let to = (at as isize)
            .saturating_add(by)
            .clamp(0, len.saturating_sub(1) as isize) as usize;
        match self.tab {
            Tab::Resources => self.selected = to,
            Tab::Cleaned => {}
            Tab::Trash => self.trash_selected = to,
            Tab::Stats => self.stats_scroll.set(to),
        }
    }

    /// Headings and gaps are skipped in the direction of the move, or, at an
    /// end of the list, back to the last line that is not one.
    fn step_cleaned(&mut self, by: isize) {
        let rows = self.cleaned_rows();
        let last = rows.len().saturating_sub(1);
        let to = (self.cleaned_selected as isize)
            .saturating_add(by)
            .clamp(0, last as isize) as usize;
        let ok = |i: &usize| rows.get(*i).is_some_and(|r| r.session().is_some());
        let (before, after) = ((0..=to).rev().find(ok), (to..rows.len()).find(ok));
        let found = if by > 0 {
            after.or(before)
        } else {
            before.or(after)
        };
        self.cleaned_selected = found.unwrap_or(0);
    }

    fn set_cleaned_open(&mut self, open: Option<bool>) {
        let Some((s, r)) = self.cleaned_at() else {
            return;
        };
        let key = self.cleaned_key(s, r);
        if open.unwrap_or(!self.cleaned_open.contains(&key)) {
            self.cleaned_open.insert(key);
        } else {
            self.cleaned_open.remove(&key);
            let rows = self.cleaned_rows();
            let header = rows.iter().position(|x| *x == CleanedRow::Session(s, r));
            self.cleaned_selected = header.unwrap_or(0);
        }
    }

    fn toggle(&mut self) {
        if self.tab == Tab::Cleaned {
            return self.set_cleaned_open(None);
        }
        if let Some(Row::Group(g)) = self.selected_row() {
            let open = self.expanded.contains(&self.groups[g].owner);
            self.set_open(!open);
        }
    }

    /// Open or close the group under the cursor; closing from inside a group
    /// moves the cursor to its header.
    fn set_open(&mut self, open: bool) {
        if self.tab == Tab::Cleaned {
            return self.set_cleaned_open(Some(open));
        }
        let Some(Row::Group(g) | Row::Item(g, _)) = self.selected_row() else {
            return;
        };
        let owner = self.groups[g].owner.clone();
        if open {
            self.expanded.insert(owner);
        } else {
            self.expanded.remove(&owner);
            self.selected = self
                .rows()
                .iter()
                .position(|r| *r == Row::Group(g))
                .unwrap_or(0);
        }
    }

    fn ask_stop(&mut self) {
        let (lines, job) = match self.selected_row() {
            None => return,
            Some(Row::Group(g)) => {
                let group = &self.groups[g];
                let items = match group.stoppable() {
                    Ok(items) => items,
                    Err(why) => {
                        self.message = why;
                        return;
                    }
                };
                let left = group.items.len() - items.len();
                let mut lines = vec![
                    format!(
                        "Stop {} resources of «{}»?",
                        items.len(),
                        fit(&group.title, TITLE)
                    ),
                    format!("Session: {}", group.state_text),
                ];
                lines.extend(
                    items
                        .iter()
                        .take(8)
                        .map(|i| format!("  {} {}", i.kind(), i.name())),
                );
                if items.len() > 8 {
                    lines.push(format!("  … and {} more", items.len() - 8));
                }
                if left > 0 {
                    lines.push(format!(
                        "{left} left alone: protected, in use by a live agent or another session, or not due yet"
                    ));
                }
                let session = Some(group.owner.clone());
                (lines, Job::Stop { items, session })
            }
            Some(Row::Item(g, i)) => {
                let (group, item) = (&self.groups[g], &self.groups[g].items[i]);
                if let Some(why) = item.refusal() {
                    self.message = why;
                    return;
                }
                let verb = match item {
                    Item::Dir(_) => "Delete",
                    _ => "Stop",
                };
                let mut lines = vec![
                    format!("{verb} {} {}?", item.kind(), item.name()),
                    format!(
                        "Session: «{}» {}",
                        fit(&group.title, TITLE),
                        group.state_text
                    ),
                ];
                if group.state.as_ref().is_some_and(|s| s.is_live()) {
                    lines.push("! The session is using its resources right now.".into());
                } else if item.live_agent().is_some() {
                    lines.push("! A live agent holds it, for example as an MCP server.".into());
                }
                let items = vec![item.clone()];
                let session = None;
                (lines, Job::Stop { items, session })
            }
        };
        self.modal = Some(Modal::Confirm { lines, job });
    }

    fn ask_restore(&mut self) {
        let Some(item) = self.facts.trash.get(self.trash_selected) else {
            return;
        };
        self.modal = Some(Modal::Confirm {
            lines: vec![
                "Bring this back to where it was?".into(),
                format!("  {}", tilde(&item.path.display().to_string())),
                format!(
                    "Passes will leave it alone for {}.",
                    format_duration(trash::RESTORED_FOR)
                ),
            ],
            job: Job::Restore(Box::new(item.clone())),
        });
    }

    fn ask_allow(&mut self) {
        let Some(Row::Item(g, i)) = self.selected_row() else {
            self.message = "open the session and select one resource".into();
            return;
        };
        let item = &self.groups[g].items[i];
        if item.rule() == Rule::Allowlist {
            self.message = "already an exception; remove it in config.toml".into();
            return;
        }
        self.modal = Some(Modal::Input {
            exception: item.exception(),
            item: Box::new(item.clone()),
            problem: None,
        });
    }

    fn ask_clean(&mut self) {
        if let Err(why) = may_clean(self.facts.mode) {
            self.message = why.into();
            return;
        }
        let due: Vec<&Item> = self
            .groups
            .iter()
            .flat_map(|g| &g.items)
            .filter(|i| i.verdict() == Verdict::Reap)
            .collect();
        let mut lines = vec![
            "Run one cleanup pass now, the same as the timer runs?".to_string(),
            format!("Due now: {}", due.len()),
        ];
        lines.extend(
            due.iter()
                .take(8)
                .map(|i| format!("  {} {}", i.kind(), i.name())),
        );
        self.modal = Some(Modal::Confirm {
            lines,
            job: Job::Clean,
        });
    }

    fn ask_mode(&mut self) {
        let (to, what) = match self.facts.mode {
            Mode::Auto => (Mode::DryRun, "passes will only report"),
            Mode::DryRun => (Mode::Auto, "passes will stop and delete what is due"),
        };
        self.modal = Some(Modal::Confirm {
            lines: vec![format!("Switch mode to {}: {what}?", to.name())],
            job: Job::SetMode(to),
        });
    }
}
