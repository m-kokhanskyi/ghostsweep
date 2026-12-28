//! Claude Code session provider: desktop records, the live-process registry and transcripts.
//!
//! All three formats are internal to Claude Code and undocumented, so every read is
//! defensive: a file that cannot be parsed is recorded in `Sessions::problems`, and
//! unknown fields are ignored.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::os::{canonical, home_dir, read_tail};
use crate::session::{Session, SessionState, Sessions};

/// Where Claude Code keeps session state. Overridable for tests.
#[derive(Debug, Clone)]
pub struct ClaudePaths {
    /// `~/Library/Application Support/Claude/claude-code-sessions` (desktop app records).
    pub desktop_sessions: PathBuf,
    /// `~/.claude/sessions` (one `<pid>.json` per running `claude` process).
    pub registry: PathBuf,
    /// `~/.claude/projects` (transcripts `<cwd-slug>/<cli-id>.jsonl`).
    pub projects: PathBuf,
    /// The transcript directories of other Claude directories of this user.
    pub other_projects: Vec<PathBuf>,
}

impl ClaudePaths {
    /// Default locations for the current user.
    pub fn detect() -> Option<Self> {
        let home = home_dir()?;
        let desktop_root = if cfg!(target_os = "macos") {
            home.join("Library/Application Support/Claude")
        } else if cfg!(windows) {
            PathBuf::from(std::env::var_os("APPDATA")?).join("Claude")
        } else {
            crate::config::xdg_config_home()?.join("Claude")
        };
        let claude_dir = claude_dir(std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))?;
        Some(ClaudePaths {
            desktop_sessions: desktop_root.join("claude-code-sessions"),
            registry: claude_dir.join("sessions"),
            projects: claude_dir.join("projects"),
            other_projects: other_projects(&home, &claude_dir),
        })
    }
}

/// Transcripts of every `~/.claude*` but `ours`. People who set
/// `CLAUDE_CONFIG_DIR` mostly keep them side by side there.
fn other_projects(home: &Path, ours: &Path) -> Vec<PathBuf> {
    let ours = canonical(ours);
    fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".claude"))
        .filter(|e| canonical(&e.path()) != ours)
        .map(|e| e.path().join("projects"))
        .filter(|p| p.is_dir())
        .collect()
}

/// The directory Claude Code works from, given the value of `CLAUDE_CONFIG_DIR`.
pub fn claude_dir(config_dir: Option<PathBuf>) -> Option<PathBuf> {
    config_dir
        .filter(|d| !d.as_os_str().is_empty())
        .or_else(|| home_dir().map(|h| h.join(".claude")))
}

/// A desktop app session record (`local_<uuid>.json`). Only the fields we use.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DesktopRecord {
    session_id: String,
    #[serde(default)]
    cli_session_id: Option<String>,
    #[serde(default, deserialize_with = "rooted")]
    cwd: Option<PathBuf>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    created_at: Option<u64>,
    #[serde(default)]
    last_activity_at: Option<u64>,
    #[serde(default)]
    is_archived: Option<bool>,
    #[serde(default)]
    interrupted_awaiting_person: Option<serde_json::Value>,
}

/// A live-process registry entry (`~/.claude/sessions/<pid>.json`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryEntry {
    pid: u32,
    session_id: String,
    #[serde(default)]
    host_session_id: Option<String>,
    #[serde(default, deserialize_with = "rooted")]
    cwd: Option<PathBuf>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    updated_at: Option<u64>,
}

/// Load and merge every Claude Code session. `alive(pid)` tells whether a process exists.
pub fn load_sessions(paths: &ClaudePaths, alive: &dyn Fn(u32) -> bool) -> Sessions {
    let mut out = Sessions {
        desktop_available: paths.desktop_sessions.is_dir(),
        claude_dir: paths.registry.parent().map(PathBuf::from),
        ..Sessions::default()
    };
    for (dir, what) in [
        (&paths.registry, "live-process registry"),
        (&paths.projects, "transcripts"),
    ] {
        if !dir.is_dir() {
            out.problems
                .push(format!("{}: {what} directory not found", dir.display()));
        }
    }

    let mut deleted = Vec::new();
    for file in walk_files(&paths.desktop_sessions, &mut out.problems) {
        let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(host_id) = name.strip_prefix("local_").and(name.strip_suffix(".json")) {
            // A record that names another session than its file tells nothing about either.
            let record =
                read_json::<DesktopRecord>(&file).and_then(|r| match r.session_id == host_id {
                    true => Ok(r),
                    false => Err(format!("holds the record of {}", r.session_id)),
                });
            match record {
                Ok(r) => add_desktop(&mut out, from_desktop(r)),
                Err(e) => {
                    out.problems.push(format!("{}: {e}", file.display()));
                    out.unread_record = true;
                    let why = SessionState::Unknown("desktop record could not be parsed".into());
                    let s = Session::bare(Some(host_id.to_string()), Vec::new(), why);
                    add_desktop(&mut out, s);
                }
            }
        } else if let Some(uuid) = name.strip_prefix("deleted_") {
            deleted.push(format!("local_{uuid}"));
        }
    }
    for host_id in deleted {
        match out.sessions.iter_mut().find(|s| s.has_id(&host_id)) {
            Some(s) if s.state == SessionState::Archived => s.state = SessionState::Deleted,
            Some(s) => {
                let why = "marked as deleted, but it still has an open record";
                s.state = SessionState::Unknown(why.into());
            }
            None => out.sessions.push(Session::bare(
                Some(host_id),
                Vec::new(),
                SessionState::Deleted,
            )),
        }
    }

    for (path, cli_id, mtime) in transcripts(&paths.projects, &mut out.problems) {
        let known = out.sessions.iter().position(|s| s.has_id(&cli_id));
        let i = match known.or_else(|| continued_by(&out.sessions, &path)) {
            Some(i) => {
                if !out.sessions[i].cli_ids.contains(&cli_id) {
                    out.sessions[i].cli_ids.push(cli_id);
                }
                i
            }
            None => {
                let s = Session::bare(None, vec![cli_id], SessionState::Idle);
                out.sessions.push(s);
                out.sessions.len() - 1
            }
        };
        let s = &mut out.sessions[i];
        // A file no newer than what is known cannot hold a newer message, but
        // for an open session it also tells where it works.
        let newer = s.last_activity.is_none_or(|known| mtime > known);
        let open = !matches!(s.state, SessionState::Archived | SessionState::Deleted);
        if newer || open {
            let last = last_message(&path).unwrap_or_else(|e| {
                if e.kind() != std::io::ErrorKind::NotFound {
                    out.problems.push(format!("{}: {e}", path.display()));
                }
                None
            });
            let (at, cwd) = last.map_or((mtime, None), |m| (m.at, m.cwd));
            if newer {
                s.touch(at);
            }
            if let Some(cwd) = cwd {
                s.seen_in(cwd);
            }
        }
    }

    for dir in &paths.other_projects {
        let theirs = transcripts(dir, &mut out.problems);
        for (path, id, _) in theirs {
            out.elsewhere.insert(id);
            let slug = path.parent().and_then(Path::file_name);
            out.elsewhere_dirs
                .extend(slug.map(|n| n.to_string_lossy().into_owned()));
        }
    }

    for file in walk_files(&paths.registry, &mut out.problems) {
        if file.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match read_json::<RegistryEntry>(&file) {
            Ok(e) if alive(e.pid) => {
                out.agent_pids.push(e.pid);
                merge_registry(&mut out, e);
            }
            Ok(_) => {} // stale entry of a dead process
            Err(e) => {
                // The file is named after the process, which is all that is left to go by.
                let pid = file.file_stem().and_then(|s| s.to_str()?.parse().ok());
                if pid.is_some_and(|p| !alive(p)) {
                    continue; // left behind by a crash
                }
                out.problems.push(format!("{}: {e}", file.display()));
                out.agent_pids.extend(pid);
                out.unread_agent = true;
            }
        }
    }
    out.agent_pids.sort_unstable();
    for s in &mut out.sessions {
        s.cwd = s.cwd.take().map(|d| canonical(&d));
        for dir in std::mem::take(&mut s.also_in) {
            s.seen_in(canonical(&dir));
        }
    }
    out
}

/// Add a desktop record. The same session can have one under each account;
/// when those disagree, neither is believed.
fn add_desktop(out: &mut Sessions, new: Session) {
    let same = |s: &&mut Session| s.host_id == new.host_id;
    let Some(old) = out.sessions.iter_mut().find(same) else {
        out.sessions.push(new);
        return;
    };
    if old.state != new.state {
        old.state = SessionState::Unknown("records of this session disagree".into());
    }
    old.cli_ids.extend(new.cli_ids);
    if let Some(dir) = new.cwd {
        old.seen_in(dir);
    }
    if let Some(t) = new.last_activity {
        old.touch(t);
    }
}

fn merge_registry(out: &mut Sessions, e: RegistryEntry) {
    let with_id = |id: &str| out.sessions.iter().position(|s| s.has_id(id));
    let host = e.host_session_id.as_deref().and_then(with_id);
    let idx = host.or_else(|| with_id(&e.session_id));
    let idx = idx.unwrap_or_else(|| {
        let s = Session::bare(e.host_session_id.clone(), Vec::new(), SessionState::Idle);
        out.sessions.push(s);
        out.sessions.len() - 1
    });
    let s = &mut out.sessions[idx];
    match (&s.cwd, e.cwd) {
        (Some(_), Some(dir)) => s.seen_in(dir),
        (None, dir) => s.cwd = dir,
        (Some(_), None) => {}
    }
    if s.cwd.is_none() && s.also_in.is_empty() {
        out.problems.push(format!(
            "registry entry of process {} names no working directory",
            e.pid
        ));
    }
    let s = &mut out.sessions[idx];
    if !s.cli_ids.contains(&e.session_id) {
        s.cli_ids.push(e.session_id);
    }
    match e.status.as_deref() {
        Some("busy") => s.state = SessionState::Running,
        Some("waiting") if s.state != SessionState::Running => s.state = SessionState::NeedsInput,
        Some("idle") => {}
        None if s.state == SessionState::Idle => {
            s.state = SessionState::Unknown("its registry entry has no status".into());
        }
        None => {}
        Some(other) if !s.state.is_live() => {
            s.state = SessionState::Unknown(format!("unrecognised registry status {other:?}"));
        }
        Some(_) => {}
    }
    if let Some(t) = e.updated_at.and_then(from_ms) {
        s.touch(t);
    }
}

#[derive(Deserialize)]
struct TranscriptLine {
    #[serde(rename = "type")]
    kind: String,
    timestamp: Option<String>,
    #[serde(default, deserialize_with = "rooted")]
    cwd: Option<PathBuf>,
    entrypoint: Option<String>,
}

struct LastMessage {
    at: SystemTime,
    cwd: Option<PathBuf>,
    from_desktop: bool,
}

/// A desktop session starts a new transcript now and then, and its record names
/// only the latest. An earlier one belongs to the only desktop session that has
/// the same working dir; with several of them nobody can tell.
fn continued_by(sessions: &[Session], transcript: &Path) -> Option<usize> {
    let last = last_message(transcript).ok()??;
    if !last.from_desktop {
        return None;
    }
    let cwd = canonical(&last.cwd?);
    let mut there = sessions.iter().enumerate().filter(|(_, s)| {
        s.host_id.is_some() && s.cwd.as_ref().is_some_and(|c| canonical(c) == cwd)
    });
    let (i, _) = there.next()?;
    there.next().is_none().then_some(i)
}

/// Time of the last message in a transcript, and where it was written. The file's mtime is not that:
/// renaming a session, for one, appends a line to it. `None` when no message
/// is found near the end; the caller then trusts the mtime, which is never
/// earlier.
fn last_message(path: &Path) -> std::io::Result<Option<LastMessage>> {
    // Mostly the small tail is enough; a message with an image can be megabytes.
    for tail in [256 * 1024, 8 * 1024 * 1024, u64::MAX] {
        let body = read_tail(path, tail)?;
        let found = String::from_utf8_lossy(&body)
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<TranscriptLine>(l).ok())
            .filter(|l| l.kind == "user" || l.kind == "assistant")
            .find_map(|l| {
                let at = chrono::DateTime::parse_from_rfc3339(&l.timestamp?).ok()?;
                Some(LastMessage {
                    at: at.into(),
                    cwd: l.cwd,
                    from_desktop: l.entrypoint.as_deref() == Some("claude-desktop"),
                })
            });
        if found.is_some() || (body.len() as u64) < tail {
            return Ok(found);
        }
    }
    Ok(None)
}

/// `(path, cli id, mtime)` of every top-level transcript `<projects>/<slug>/<cli-id>.jsonl`.
/// What cannot be read is a problem: a session known only from there would
/// otherwise look gone.
fn transcripts(projects: &Path, problems: &mut Vec<String>) -> Vec<(PathBuf, String, SystemTime)> {
    let mut out = Vec::new();
    if !projects.is_dir() {
        return out; // reported by the caller
    }
    for slug in entries(projects, problems) {
        if !slug.path().is_dir() {
            continue;
        }
        for f in entries(&slug.path(), problems) {
            let path = f.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let (Some(stem), Ok(meta)) = (
                path.file_stem().and_then(|s| s.to_str()),
                fs::metadata(&path),
            ) else {
                continue;
            };
            if let Ok(mtime) = meta.modified() {
                let id = stem.to_string();
                out.push((path, id, mtime));
            }
        }
    }
    out
}

fn from_desktop(r: DesktopRecord) -> Session {
    let state = if r.is_archived == Some(true) {
        SessionState::Archived
    } else if r
        .interrupted_awaiting_person
        .as_ref()
        .is_some_and(|v| !v.is_null() && *v != false)
    {
        SessionState::NeedsInput
    } else {
        SessionState::Idle
    };
    Session {
        host_id: Some(r.session_id),
        cli_ids: r.cli_session_id.into_iter().collect(),
        cwd: r.cwd,
        also_in: Vec::new(),
        title: r.title,
        state,
        created_at: r.created_at.and_then(from_ms),
        last_activity: r.last_activity_at.and_then(from_ms),
    }
}

/// A relative or empty path says nothing about where a session works; every path
/// begins with the empty one.
fn rooted<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<PathBuf>, D::Error> {
    let dir = Option::<PathBuf>::deserialize(d)?;
    Ok(dir.filter(|d| d.has_root()))
}

/// Zero is a field nobody filled in, not a session idle since 1970.
fn from_ms(ms: u64) -> Option<SystemTime> {
    (ms > 0).then(|| UNIX_EPOCH + Duration::from_millis(ms))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let body = fs::read(path).map_err(|e| e.to_string())?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

/// The entries of `dir`; what cannot be read is recorded as a problem.
fn entries(dir: &Path, problems: &mut Vec<String>) -> Vec<fs::DirEntry> {
    let mut failed = |e: std::io::Error| problems.push(format!("{}: {e}", dir.display()));
    match fs::read_dir(dir) {
        Ok(list) => list.filter_map(|e| e.map_err(&mut failed).ok()).collect(),
        Err(e) => {
            failed(e);
            Vec::new()
        }
    }
}

/// All files under `root`, recursively and through symlinks. A missing root
/// yields nothing; anything unreadable is recorded as a problem.
fn walk_files(root: &Path, problems: &mut Vec<String>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !root.is_dir() {
        return out;
    }
    let mut seen = HashSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        // A symlink can lead back up.
        if !seen.insert(canonical(&dir)) {
            continue;
        }
        for entry in entries(&dir, problems) {
            let path = entry.path();
            match fs::metadata(&path) {
                Ok(m) if m.is_dir() => stack.push(path),
                Ok(m) if m.is_file() => out.push(path),
                Ok(_) => {}
                // Deleted since the listing, or a dangling symlink.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => problems.push(format!("{}: {e}", path.display())),
            }
        }
    }
    out
}
