//! JSONL log of every decision and why, and the history of the changes (SPEC §8).

use std::collections::HashSet;
use std::fmt::{self, Display, Formatter};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::os::read_tail;
use crate::rule::Rule;
use crate::text::hide_secrets;

/// `$XDG_STATE_HOME/ghostsweep/log.jsonl`, `~/.local/state/…` or `%LOCALAPPDATA%\…`.
pub fn default_path() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?
    } else {
        crate::config::xdg_dir("XDG_STATE_HOME", ".local/state")?
    };
    Some(base.join("ghostsweep/log.jsonl"))
}

/// What a log line is about, and in `Entry::name`:
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// the command,
    Process,
    Emulator,
    Vm,
    /// the name and the UDID,
    Simulator,
    Stack,
    /// the path,
    Dir,
    /// the path of the worktree.
    Teardown,
    /// the name and the commit it pointed to.
    Branch,
    /// Not recorded, or only another version knows it.
    #[default]
    #[serde(other)]
    Unknown,
}

impl Kind {
    fn is_unknown(&self) -> bool {
        *self == Kind::Unknown
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Keep,
    Report,
    #[serde(rename = "would reap")]
    WouldReap,
    Stop,
    Shutdown,
    #[serde(rename = "compose down")]
    ComposeDown,
    Delete,
    #[serde(rename = "delete branch")]
    DeleteBranch,
    Teardown,
    Skip,
    /// Of another version: still shown by `log`.
    #[serde(untagged)]
    Other(String),
}

// As in the log: serde writes a plain string to a formatter.
impl Display for Kind {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        self.serialize(f)
    }
}

impl Display for Action {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        self.serialize(f)
    }
}

/// What came of an action.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    Done,
    Failed,
    /// Nothing was changed: kept, not trusted, already gone. Also what only a
    /// later version knows.
    #[default]
    #[serde(other)]
    Skipped,
}

/// `resource` and `result` are for people and for older versions of the program;
/// the code goes by `kind`, `name` and `effect`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self")] // so that `deserialize` below can complete old lines
pub struct Entry {
    /// Unix seconds.
    pub ts: u64,
    pub mode: String,
    /// In words: `pid 123 node`, `compose app-wt`, `dir /path`, `teardown /path`.
    pub resource: String,
    /// Not written for what was kept: those are most lines, and it follows from
    /// `resource`.
    #[serde(default, skip_serializing_if = "Kind::is_unknown")]
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub owner: String,
    /// The session's title at that time: the session may be deleted later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub rule: String,
    pub action: Action,
    pub result: String,
    #[serde(default)]
    pub effect: Effect,
    pub reason: String,
    /// What the action freed: disk for a deleted dir, memory for a stopped process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

impl Serialize for Entry {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Entry::serialize(self, s)
    }
}

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut e = Entry::deserialize(d)?;
        if e.kind == Kind::Unknown {
            e.complete();
        }
        Ok(e)
    }
}

/// What one log line is about: a resource and the decision taken on it.
pub struct Subject<'a> {
    pub resource: String,
    pub kind: Kind,
    pub name: String,
    pub owner: &'a str,
    pub title: Option<&'a str>,
    pub rule: Rule,
    pub reason: &'a str,
}

impl Entry {
    /// A line recording `action` on `subject` and what came of it, stamped now.
    pub fn new(
        mode: &str,
        subject: &Subject,
        action: Action,
        (effect, result): (Effect, impl Into<String>),
    ) -> Self {
        let kept = matches!(action, Action::Keep | Action::Report);
        let (kind, name) = match kept {
            true => Default::default(),
            false => (subject.kind, subject.name.clone()),
        };
        Entry {
            ts: unix_now(),
            mode: mode.into(),
            resource: subject.resource.clone(),
            kind,
            name,
            owner: subject.owner.into(),
            title: subject.title.map(String::from),
            rule: subject.rule.name().into(),
            action,
            // Output of a teardown or of docker, and the command of a teardown.
            result: hide_secrets(&result.into()),
            effect,
            reason: hide_secrets(subject.reason),
            bytes: None,
        }
    }

    pub fn with_bytes(mut self, bytes: u64) -> Self {
        self.bytes = Some(bytes);
        self
    }

    /// Fill in what lines lack that were written before `kind`, `name` and
    /// `effect` existed. The only place that reads the words back.
    fn complete(&mut self) {
        let result = self.result.as_str();
        let (word, rest) = self.resource.split_once(' ').unwrap_or_default();
        let command = rest.split_once(' ').unwrap_or_default().1;
        let (kind, name) = match word {
            "pid" if result == "emulator stopped" || is_emulator(command) => {
                (Kind::Emulator, command)
            }
            "pid" => (Kind::Process, command),
            "simulator" => (Kind::Simulator, rest),
            "compose" => (Kind::Stack, rest),
            "dir" => (Kind::Dir, rest),
            "teardown" => (Kind::Teardown, rest),
            _ => (Kind::Unknown, ""),
        };
        (self.kind, self.name) = (kind, name.into());
        let failed = ["failed", "timed out", "could not start"];
        self.effect = match (&self.action, result) {
            (Action::Stop, "terminated" | "killed" | "emulator stopped")
            | (Action::Shutdown, "shut down")
            | (Action::ComposeDown, "down")
            | (Action::Teardown, "ok") => Effect::Done,
            (Action::Delete, r) if r.starts_with("deleted") => Effect::Done,
            (_, r) if failed.iter().any(|f| r.starts_with(f)) => Effect::Failed,
            _ => Effect::Skipped,
        };
        // Only the rounded size, `deleted 1.2 GB`, from before `bytes` existed.
        let size = result
            .strip_prefix("deleted ")
            .and_then(crate::text::parse_bytes);
        self.bytes = self.bytes.or(size);
    }

    /// Something was done, refused, or would be done outside dry-run, as
    /// opposed to a resource that was looked at and left.
    pub fn is_action(&self) -> bool {
        !matches!(self.action, Action::Keep | Action::Report)
    }

    /// Something was changed on the machine, or that was tried.
    pub fn is_change(&self) -> bool {
        self.is_action() && self.action != Action::WouldReap
    }

    /// The path the entry is about, when it is about one.
    pub fn path(&self) -> Option<&str> {
        matches!(self.kind, Kind::Dir | Kind::Teardown).then_some(&self.name)
    }

    pub fn by_hand(&self) -> bool {
        self.mode == "manual"
    }

    /// The entry as `ghostsweep log` prints it.
    pub fn line(&self) -> String {
        let text = format!(
            "{:>9}  {} {} → {} [{}] {} · {}",
            self.ago(),
            self.action,
            self.resource,
            self.result,
            self.rule,
            self.owner,
            self.reason
        );
        crate::text::printable(&text).into_owned()
    }

    /// `3h12m ago`.
    pub fn ago(&self) -> String {
        let age = Duration::from_secs(unix_now().saturating_sub(self.ts));
        format!("{} ago", crate::os::format_duration(age))
    }
}

/// The command is an Android emulator's, as [`crate::assess::Kind`] tells them.
fn is_emulator(command: &str) -> bool {
    let name = |path: &str| path.rsplit(['/', '\\']).next().unwrap_or(path).to_string();
    // Up to the first option, because the path may contain spaces.
    let program = command.split(" -").next().unwrap_or(command);
    name(program).starts_with("qemu-system")
        || name(command.split(' ').next().unwrap_or(command)) == "emulator"
        // `~/Library/Android/sdk/emulator/qemu/darw…`: older entries lost the name.
        || program.replace('\\', "/").contains("/emulator/qemu/")
}

fn unix_now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

/// `ts` on the user's clock. A time past the year 9999 can only be damage and
/// becomes that year: chrono panics near the end of its range.
pub fn local_time(ts: u64) -> DateTime<Local> {
    const YEAR_9999: u64 = 253_370_764_800;
    DateTime::from_timestamp(ts.min(YEAR_9999) as i64, 0)
        .expect("in range")
        .with_timezone(&Local)
}

/// Size at which the log is rotated.
pub const ROTATE_AT: u64 = 10 * 1024 * 1024;

/// Held during a pass that changes something, so that passes go one after
/// another: archiving several sessions at once starts one for each, and they
/// would run the same teardown at the same time. Released when dropped, also
/// when the process dies.
pub struct PassLock(#[allow(dead_code)] Option<std::fs::File>);

impl PassLock {
    /// Waits for a running pass. Without a state directory there is no lock.
    pub fn wait(log: Option<&Path>) -> PassLock {
        let file = log.and_then(|log| {
            std::fs::create_dir_all(log.parent()?).ok()?;
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(log.with_file_name("pass.lock"))
                .ok()?;
            f.lock().ok()?;
            Some(f)
        });
        PassLock(file)
    }
}

pub struct Log {
    path: Option<PathBuf>,
}

impl Log {
    /// Where deleted build output goes; none without a state directory.
    pub fn trash(&self) -> Option<crate::trash::Trash> {
        self.path.as_deref().map(crate::trash::Trash::of_log)
    }

    pub fn open(path: Option<PathBuf>) -> Log {
        Log { path }
    }

    /// Append one entry; a log that cannot be written never stops a pass.
    /// Past [`ROTATE_AT`] the file moves to `log.jsonl.1` (one old file is kept).
    ///
    /// Changes also go to the history, which is small and never rotated: the
    /// log holds every kept resource of every pass and only reaches back days.
    pub fn write(&self, e: &Entry) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Before rotating, which may drop changes the history does not have yet.
        let has_history = start_history(path);
        if std::fs::metadata(path).is_ok_and(|m| m.len() > ROTATE_AT) {
            let _ = std::fs::rename(path, path.with_extension("jsonl.1"));
        }
        // Without one, readers take the changes from the log. A history with only
        // this entry would hide the older ones.
        if has_history && e.is_change() {
            append(&history_path(path), std::slice::from_ref(e));
        }
        append(path, std::slice::from_ref(e));
    }
}

/// Add entries in one write call: the timer and the hook append at the same
/// time, and separate writes would mix their lines. A line that a killed pass
/// left unfinished is closed first, or it would take the next one with it.
fn append(path: &Path, entries: &[Entry]) {
    let close = match read_tail(path, 1).as_deref() {
        Ok([]) | Ok(b"\n") | Err(_) => "",
        Ok(_) => "\n",
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all((close.to_string() + &to_lines(entries)).as_bytes());
    }
}

fn to_lines(entries: &[Entry]) -> String {
    entries
        .iter()
        .filter_map(|e| serde_json::to_string(e).ok())
        .map(|l| l + "\n")
        .collect()
}

fn history_path(log: &Path) -> PathBuf {
    log.with_file_name("history.jsonl")
}

/// A history that was written to its end. A pass that was killed could leave an
/// empty one, or one that stops in the middle of a line.
fn is_whole(history: &Path) -> bool {
    read_tail(history, 1).is_ok_and(|last| last == b"\n")
}

/// Make sure that the history has everything the log still holds. Returns
/// whether there is one now.
fn start_history(log: &Path) -> bool {
    let path = history_path(log);
    if is_whole(&path) {
        return true;
    }
    if path.exists() {
        // Only what is missing: an older version counts what is there twice.
        let there = std::fs::read(&path).unwrap_or_default();
        let there: HashSet<Entry> = parse(&there).into_iter().map(without_kind).collect();
        let mut missing = history(log);
        missing.retain(|e| !there.contains(&without_kind(e.clone())));
        let file = std::fs::OpenOptions::new().append(true).open(&path);
        let body = format!("\n{}", to_lines(&missing));
        return file.and_then(|mut f| f.write_all(body.as_bytes())).is_ok();
    }
    // Never empty, so that a history without changes is a whole one too.
    let body = match to_lines(&history(log)) {
        lines if lines.is_empty() => "\n".into(),
        lines => lines,
    };
    // Under its name only when complete. A link, unlike a rename, never
    // replaces the history that another pass made in the meantime.
    let thread = std::thread::current().id();
    let new = path.with_extension(format!("{}-{thread:?}.tmp", std::process::id()));
    let linked = std::fs::write(&new, &body).and_then(|()| std::fs::hard_link(&new, &path));
    let _ = std::fs::remove_file(&new);
    if linked.is_err() {
        // A disk without links. A history cut here is completed by the next pass.
        let file = std::fs::File::create_new(&path);
        let _ = file.and_then(|mut f| f.write_all(body.as_bytes()));
    }
    path.exists()
}

/// To compare entries: an older version drops the kind when it copies a line,
/// and some emulators cannot be told by their command.
fn without_kind(mut e: Entry) -> Entry {
    e.kind = Kind::Unknown;
    e
}

/// Every change ever made, oldest first.
pub fn history(log: &Path) -> Vec<Entry> {
    let path = history_path(log);
    let mut entries = parse(&std::fs::read(&path).unwrap_or_default());
    if !is_whole(&path) {
        entries.extend(read_since(log, 0));
    }
    let mut seen = HashSet::new();
    entries.retain(|e| e.is_change() && seen.insert(without_kind(e.clone())));
    entries.sort_by_key(|e| e.ts);
    entries
}

/// When the last pass ran, from the end of the log.
pub fn last_pass(log: &Path) -> Option<u64> {
    let tail = read_tail(log, 64 * 1024).ok()?;
    parse(&tail)
        .iter()
        .rev()
        .find(|e| !e.by_hand())
        .map(|e| e.ts)
}

/// The lines that are entries. Bytes, because one that is not valid UTF-8 must
/// cost only its own line.
fn parse(body: &[u8]) -> Vec<Entry> {
    body.split(|b| *b == b'\n')
        .filter_map(|l| serde_json::from_slice(l).ok())
        .collect()
}

/// Entries newer than `since_ts`, oldest first, the rotated file included.
/// Unparseable lines are skipped.
pub fn read_since(path: &Path, since_ts: u64) -> Vec<Entry> {
    let mut entries: Vec<Entry> = [path.with_extension("jsonl.1"), path.to_path_buf()]
        .iter()
        .filter_map(|p| std::fs::read(p).ok())
        .flat_map(|body| parse(&body))
        .collect();
    entries.retain(|e| e.ts >= since_ts);
    entries
}
