//! Agent sessions as seen by session providers.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::SystemTime;

/// What a session is doing right now, as far as the providers can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    /// A turn is in progress.
    Running,
    /// The session waits for the person's answer.
    NeedsInput,
    /// Open but quiet.
    Idle,
    /// Archived by the person.
    Archived,
    /// Deleted by the person.
    Deleted,
    /// Sources disagree or could not be read; never treated as dead.
    Unknown(String),
}

impl SessionState {
    /// A turn runs or the session waits for the person: its resources are in use.
    pub fn is_live(&self) -> bool {
        matches!(self, SessionState::Running | SessionState::NeedsInput)
    }

    pub fn name(&self) -> &'static str {
        match self {
            SessionState::Running => "running",
            SessionState::NeedsInput => "waiting",
            SessionState::Idle => "idle",
            SessionState::Archived => "archived",
            SessionState::Deleted => "deleted",
            SessionState::Unknown(_) => "unknown",
        }
    }
}

/// One agent session, merged from every source that knows about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    /// Stable host id (Claude desktop `local_…`), if the session lives in a host app.
    pub host_id: Option<String>,
    /// CLI session ids that belong to this session (a host session can have several).
    pub cli_ids: Vec<String>,
    /// Working directory (worktree or checkout); unknown for transcript-only sessions.
    pub cwd: Option<PathBuf>,
    /// Other directories it was seen working in (its transcript, its live
    /// process). They protect what is there while the session is not dead,
    /// but never make it the owner of anything.
    pub also_in: Vec<PathBuf>,
    pub title: Option<String>,
    pub state: SessionState,
    pub created_at: Option<SystemTime>,
    pub last_activity: Option<SystemTime>,
}

impl Session {
    /// A session known only by its ids, with nothing else known yet.
    pub fn bare(host_id: Option<String>, cli_ids: Vec<String>, state: SessionState) -> Self {
        Session {
            host_id,
            cli_ids,
            cwd: None,
            also_in: Vec::new(),
            title: None,
            state,
            created_at: None,
            last_activity: None,
        }
    }

    /// Note that the session works in `dir`.
    pub fn seen_in(&mut self, dir: PathBuf) {
        if self.cwd.as_ref() != Some(&dir) && !self.also_in.contains(&dir) {
            self.also_in.push(dir);
        }
    }

    /// Record activity at `t`, keeping the latest.
    pub fn touch(&mut self, t: SystemTime) {
        self.last_activity = Some(self.last_activity.map_or(t, |l| l.max(t)));
    }

    /// True if `id` (host or CLI) names this session.
    pub fn has_id(&self, id: &str) -> bool {
        self.host_id.as_deref() == Some(id) || self.cli_ids.iter().any(|c| c == id)
    }

    /// Short label for reports.
    pub fn label(&self) -> String {
        self.host_id
            .clone()
            .or_else(|| self.cli_ids.first().cloned())
            .unwrap_or_else(|| "?".into())
    }
}

/// Everything the providers found, plus whether the sources were complete.
#[derive(Debug, Clone, Default)]
pub struct Sessions {
    pub sessions: Vec<Session>,
    /// Problems reading sources. When non-empty, an id found in no source is
    /// "unknown", not "gone": the unreadable source may have held it.
    pub problems: Vec<String>,
    /// PIDs of live agent processes (`claude` itself). Never reaped; their
    /// descendants are "attached" to a live agent.
    pub agent_pids: Vec<u32>,
    /// A live agent's registry entry could not be read, so any idle session
    /// may be the one it is working in.
    pub unread_agent: bool,
    /// A desktop record could not be read: a session known only by its CLI id
    /// may be the one it describes.
    pub unread_record: bool,
    /// Where these sessions were read from (`~/.claude`). A process started
    /// under another directory belongs to sessions that were not looked at.
    pub claude_dir: Option<PathBuf>,
    /// Processes of sessions kept in another such directory are running, so an
    /// id that came without its directory (a docker label) may be one of theirs.
    pub others_run: bool,
    /// Ids of sessions kept in other such directories of this user.
    pub elsewhere: HashSet<String>,
    /// The names of their transcript directories, which tell where they worked.
    pub elsewhere_dirs: HashSet<String>,
    /// Whether the desktop app's session records were found. Without them a
    /// host (`local_…`) id can never be proven gone.
    pub desktop_available: bool,
}

impl Sessions {
    pub fn find(&self, id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.has_id(id))
    }
}
