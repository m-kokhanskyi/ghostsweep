//! What was cleaned, session by session, for people: the list that a click on a
//! notification opens, and the text of the notification itself.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use chrono::NaiveDate;

use crate::log::{Action, Effect, Entry, Kind, local_time};
use crate::rule::Rule;
use crate::session::Sessions;
use crate::stats::{Totals, Worktree, count};
use crate::text::{format_bytes, printable};

/// Cleanups less than this apart are one: archiving several sessions in a row
/// starts a pass for each.
const SAME_CLEANUP: u64 = 10 * 60;
/// How far back sessions are listed.
const LISTED: u64 = 30 * 86400;
/// Named things per session; the rest is one "and N more" line.
const ITEMS: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub kind: Kind,
    pub name: String,
    pub bytes: u64,
}

/// One session (or worktree, when no session is known) in one cleanup or day.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Row {
    /// The same for this row in every later look at the history.
    pub key: String,
    pub title: String,
    pub project: Option<String>,
    pub worktree: Option<String>,
    /// Unix seconds of the last action.
    pub at: u64,
    pub totals: Totals,
    pub why: String,
    pub by_hand: bool,
    pub items: Vec<Item>,
    pub more: usize,
    pub failures: Vec<String>,
}

/// The latest cleanup, or the rest of one day.
#[derive(Debug, Clone)]
pub struct Section {
    pub name: String,
    pub disk: u64,
    pub rows: Vec<Row>,
}

fn day(ts: u64) -> NaiveDate {
    local_time(ts).date_naive()
}

/// `Today`, `Yesterday`, `Wed, 23 Dec`.
fn day_name(date: NaiveDate, today: NaiveDate) -> String {
    match (today - date).num_days() {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        _ => date.format("%a, %-d %b").to_string(),
    }
}

impl Row {
    pub fn time(&self) -> String {
        local_time(self.at).format("%H:%M").to_string()
    }

    /// Disk space, or memory when only processes were stopped.
    pub fn size(&self) -> String {
        match (self.totals.disk, self.totals.memory) {
            (0, 0) => String::new(),
            (0, memory) => format_bytes(memory),
            (disk, _) => format_bytes(disk),
        }
    }

    /// `app, 55 folders, 1 teardown`.
    pub fn summary(&self) -> String {
        let t = &self.totals;
        let mut parts = Vec::from_iter(self.project.clone());
        parts.extend(t.stopped());
        parts.extend(count(t.dirs, "folder", "folders"));
        parts.extend(count(t.teardowns, "teardown", "teardowns"));
        parts.extend(self.by_hand.then(|| "by hand".into()));
        parts.join(", ")
    }

    /// What the row opens into, as `(label, text)`.
    pub fn details(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut add = |label: &str, text: &str| out.push((label.into(), text.into()));
        for f in &self.failures {
            add(FAILED, f);
        }
        if !self.why.is_empty() {
            add("why", &self.why);
        }
        if let Some(w) = &self.worktree {
            add("worktree", w);
        }
        for i in &self.items {
            match i.kind {
                Kind::Dir => add(&format_bytes(i.bytes), &i.name),
                kind => add(&kind.to_string(), &i.name),
            }
        }
        if self.more > 0 {
            add("", &format!("and {} more", self.more));
        }
        out
    }
}

/// The label of a detail line about something that did not work.
pub const FAILED: &str = "failed";

impl Section {
    /// `3.3 GB, 3 sessions`.
    pub fn summary(&self) -> String {
        let sessions = count(self.rows.len(), "session", "sessions").unwrap_or_default();
        match self.disk {
            0 => sessions,
            n => format!("{}, {sessions}", format_bytes(n)),
        }
    }
}

/// Finds the session and the cleanup of an entry. Teardowns used to be recorded
/// without a session.
struct Owners<'a> {
    sessions: &'a Sessions,
    /// By the path of the worktree.
    by_worktree: HashMap<String, String>,
    /// When each cleanup started, oldest first.
    cleanups: Vec<u64>,
}

impl<'a> Owners<'a> {
    fn new(history: &[Entry], sessions: &'a Sessions) -> Self {
        let mut by_worktree = HashMap::new();
        for e in history.iter().filter(|e| !e.owner.is_empty()) {
            if let Some(w) = e.path().and_then(Worktree::of) {
                by_worktree.insert(w.root.to_string(), e.owner.clone());
            }
        }
        // For a worktree that only had teardowns: whoever worked there last.
        let mut found: Vec<_> = sessions
            .sessions
            .iter()
            .filter_map(|s| {
                let cwd = s.cwd.as_ref()?.to_string_lossy().into_owned();
                Some((
                    s.last_activity,
                    Worktree::of(&cwd)?.root.to_string(),
                    s.label(),
                ))
            })
            .collect();
        found.sort_by_key(|f| std::cmp::Reverse(f.0));
        for (_, worktree, owner) in found {
            by_worktree.entry(worktree).or_insert(owner);
        }
        let mut cleanups = Vec::new();
        let mut last = None;
        for e in history {
            if last.is_none_or(|l| e.ts.saturating_sub(l) > SAME_CLEANUP) {
                cleanups.push(e.ts);
            }
            last = Some(e.ts);
        }
        Owners {
            sessions,
            by_worktree,
            cleanups,
        }
    }

    /// Names a row by its last entry: the day, and when the cleanup started. Both
    /// stay while the cleanup goes on and when its row joins the others of the day.
    fn key(&self, owner: &str, last: &Entry) -> String {
        let started = self.cleanups.iter().rev().find(|start| **start <= last.ts);
        format!("{owner} {} {}", started.unwrap_or(&last.ts), day(last.ts))
    }

    fn owner(&self, e: &Entry) -> String {
        if !e.owner.is_empty() {
            return e.owner.clone();
        }
        let path = e.path();
        path.and_then(Worktree::of)
            .map(|w| match self.by_worktree.get(w.root) {
                Some(owner) => owner.clone(),
                None => w.root.to_string(),
            })
            .unwrap_or_else(|| path.unwrap_or(&e.resource).to_string())
    }
}

/// `in /repo/wt; session is archived; inactive 1d5h > 1h` in plain words.
fn why(e: &Entry) -> String {
    if e.rule == Rule::Manual.name() {
        return "Stopped by hand".into();
    }
    if e.rule == Rule::Teardown.name() {
        return String::new();
    }
    let parts: Vec<String> = e
        .reason
        .split("; ")
        .filter(|p| !p.starts_with("in /") && !p.starts_with("heuristic: "))
        .map(|p| match p.strip_prefix("inactive ") {
            Some(rest) => format!(
                "quiet for {}",
                rest.split(" > ").next().unwrap_or(rest).trim()
            ),
            None => p.to_string(),
        })
        .collect();
    let text = parts.join(", ");
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => text,
    }
}

fn item(e: &Entry) -> Option<Item> {
    let name = match e.kind {
        Kind::Unknown => return None,
        Kind::Dir => match Worktree::of(&e.name) {
            Some(w) if w.inside.is_empty() => w.name,
            Some(w) => w.inside,
            None => &e.name,
        },
        // The command it runs.
        Kind::Teardown => &e.reason,
        _ => &e.name,
    };
    Some(Item {
        kind: e.kind,
        name: name.into(),
        bytes: e.bytes.unwrap_or(0),
    })
}

fn row(owner: &str, entries: &[&Entry], owners: &Owners) -> Row {
    let session = owners.sessions.find(owner);
    let cwd = session
        .and_then(|s| s.cwd.as_ref())
        .map(|c| c.to_string_lossy().into_owned());
    let place = entries
        .iter()
        .filter_map(|e| e.path())
        .chain(cwd.as_deref())
        .find_map(Worktree::of);
    let worktree = place.as_ref().map(|w| w.name.to_string());
    let project = place.map(|w| w.project.to_string()).or_else(|| {
        let dir = Path::new(cwd.as_deref()?).file_name()?;
        Some(dir.to_string_lossy().into_owned())
    });

    let mut totals = Totals::default();
    let mut items: Vec<Item> = Vec::new();
    let mut failures = Vec::new();
    for e in entries {
        totals.add(e);
        match (e.effect, item(e)) {
            (Effect::Failed, i) => {
                let what = i.map_or(e.resource.clone(), |i| i.name);
                failures.push(format!("{} {what}: {}", e.action, e.result));
            }
            // The same teardown several times in one cleanup is one line.
            (Effect::Done, Some(i)) if i.kind != Kind::Teardown || !items.contains(&i) => {
                items.push(i)
            }
            _ => {}
        }
    }
    items.sort_by_key(|i| (i.kind == Kind::Dir, std::cmp::Reverse(i.bytes)));
    let more = items.len().saturating_sub(ITEMS);
    items.truncate(ITEMS);
    Row {
        key: owners.key(owner, entries[entries.len() - 1]),
        title: session
            .and_then(|s| s.title.clone())
            .or_else(|| entries.iter().rev().find_map(|e| e.title.clone()))
            .or_else(|| worktree.clone())
            .unwrap_or_else(|| match entries[0].action {
                Action::Shutdown => "iOS simulators".into(),
                _ => owner.to_string(),
            }),
        project,
        worktree,
        at: entries.iter().map(|e| e.ts).max().unwrap_or(0),
        totals,
        why: entries
            .iter()
            .map(|e| why(e))
            .find(|w| !w.is_empty())
            .unwrap_or_default(),
        by_hand: entries.iter().any(|e| e.by_hand()),
        items,
        more,
        failures,
    }
}

/// One row per session, the biggest first. Sessions for which nothing was
/// achieved and nothing failed (the process was already gone) are left out.
fn rows(entries: &[Entry], owners: &Owners) -> Vec<Row> {
    let mut by_owner: BTreeMap<String, Vec<&Entry>> = BTreeMap::new();
    for e in entries {
        by_owner.entry(owners.owner(e)).or_default().push(e);
    }
    let mut rows: Vec<Row> = by_owner
        .iter()
        .map(|(owner, entries)| row(owner, entries, owners))
        .filter(|r| r.totals != Totals::default())
        .collect();
    rows.sort_by_key(|r| {
        (
            r.failures.is_empty(),
            std::cmp::Reverse(r.totals.disk),
            std::cmp::Reverse(r.at),
        )
    });
    rows
}

/// The latest cleanup first, then the last 30 days, day by day. `history` is
/// oldest first, as [`crate::log::history`] returns it.
pub fn sections(history: &[Entry], sessions: &Sessions, now: u64) -> Vec<Section> {
    let owners = Owners::new(history, sessions);
    let today = day(now);
    // The latest cleanup is the tail without a long pause in it.
    let started = owners.cleanups.last().copied().unwrap_or(0);
    let start = history.partition_point(|e| e.ts < started);
    let (older, latest) = history.split_at(start);
    let mut out = Vec::new();
    let mut add = |name: String, entries: &[Entry]| {
        let rows = rows(entries, &owners);
        if !rows.is_empty() {
            out.push(Section {
                name,
                disk: rows.iter().map(|r| r.totals.disk).sum(),
                rows,
            });
        }
    };
    let latest_day = latest.last().map(|e| day(e.ts));
    if let (Some(e), Some(date)) = (latest.last(), latest_day) {
        let at = local_time(e.ts).format("%H:%M");
        let name = format!("Latest cleanup: {} at {at}", day_name(date, today));
        add(name, latest);
    }
    let mut by_day: BTreeMap<NaiveDate, Vec<Entry>> = BTreeMap::new();
    for e in older.iter().filter(|e| e.ts.saturating_add(LISTED) >= now) {
        by_day.entry(day(e.ts)).or_default().push(e.clone());
    }
    for (date, entries) in by_day.iter().rev() {
        let name = day_name(*date, today);
        let earlier = Some(*date) == latest_day;
        add(
            if earlier {
                format!("{name}, earlier")
            } else {
                name
            },
            entries,
        );
    }
    out
}

/// The list as text, for a pipe or a terminal without the screen.
pub fn text(sections: &[Section]) -> String {
    let mut out = String::new();
    for s in sections {
        out.push_str(&format!("{}  ({})\n", s.name, s.summary()));
        for r in &s.rows {
            let failed = if r.failures.is_empty() { "" } else { "! " };
            out.push_str(&format!(
                "  {}  {:>7}  {failed}{}  ({})\n",
                r.time(),
                r.size(),
                printable(&r.title),
                printable(&r.summary())
            ));
        }
        out.push('\n');
    }
    match out.is_empty() {
        true => "Nothing was cleaned up yet.\n".into(),
        false => out.trim_end().to_string() + "\n",
    }
}

/// Title and body of the notification about a pass that wrote `done`:
/// `Cleaned 3.3 GB` / `Fix the login, Chat header and 2 more sessions`.
pub fn headline(done: &[Entry]) -> Option<(String, String)> {
    let mut t = Totals::default();
    done.iter().for_each(|e| t.add(e));
    let stopped = t.stopped();
    let mut achieved = Vec::new();
    if t.disk > 0 {
        achieved.push(format!("cleaned {}", format_bytes(t.disk)));
    }
    if !stopped.is_empty() {
        achieved.push(format!("stopped {}", stopped.join(", ")));
    }
    if achieved.is_empty() {
        if t.teardowns > 0 {
            achieved.push("shut down leftover services".into());
        } else if t.dirs > 0 {
            achieved.push(count(
                t.dirs,
                "empty folder removed",
                "empty folders removed",
            )?);
        } else {
            return None;
        }
    }
    let title = achieved.join(", ");
    let title = title[..1].to_uppercase() + &title[1..];

    let nobody = Sessions::default();
    let owners = Owners::new(done, &nobody);
    let names: Vec<String> = rows(done, &owners).into_iter().map(|r| r.title).collect();
    let mut body = match names.len() {
        0..=2 => names.join(", "),
        n => format!(
            "{}, {} and {}",
            names[0],
            names[1],
            count(n - 2, "more session", "more sessions")?
        ),
    };
    if t.failures > 0 {
        body.push_str(&format!(" · {} failed", t.failures));
    }
    Some((title, printable(&body).into_owned()))
}
