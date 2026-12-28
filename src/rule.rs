//! The rules a decision can rest on.

use std::fmt;

/// Why a resource is cleaned, kept or reported. Its name is what reports, the
/// screen, the log and the history show, so it must not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rule {
    /// The state of the owning session (SPEC §4.4).
    SessionRunning,
    SessionWaiting,
    SessionRecent,
    SessionIdle,
    SessionArchived,
    SessionDeleted,
    /// No source knows the session.
    SessionGone,
    /// The state or the last activity of the session could not be told.
    SessionUnknown,
    /// Some session source could not be read, so an absent owner proves nothing.
    SourcesIncomplete,
    /// A process.
    SharedDaemon,
    ProtectedApp,
    HungInLiveSession,
    AttachedToLiveAgent,
    EmulatorUnresponsive,
    /// A compose project.
    LabelConflict,
    ComposeDirGone,
    /// Build output.
    WorktreeInUse,
    ArtifactsStale,
    ArtifactsRecent,
    /// A whole worktree that Claude Code made and nobody uses any more.
    WorktreeStale,
    /// The branch of one that was deleted for good.
    BranchStale,
    /// Removing it could lose something, or somebody locked it.
    WorktreeKept,
    /// A person brought it back from the trash.
    Restored,
    /// A simulator.
    BootTimeUnknown,
    SimulatorRecent,
    SimulatorStale,
    SessionActive,
    /// An exception in the config.
    Allowlist,
    /// A person stops it from the screen.
    Manual,
    /// It was due, and is in use at the moment of cleaning.
    InUseAgain,
    /// The project's own command for a worktree.
    Teardown,
}

impl Rule {
    pub fn name(self) -> &'static str {
        match self {
            Rule::SessionRunning => "session-running",
            Rule::SessionWaiting => "session-waiting",
            Rule::SessionRecent => "session-recent",
            Rule::SessionIdle => "session-idle",
            Rule::SessionArchived => "session-archived",
            Rule::SessionDeleted => "session-deleted",
            Rule::SessionGone => "session-gone",
            Rule::SessionUnknown => "session-unknown",
            Rule::SourcesIncomplete => "sources-incomplete",
            Rule::SharedDaemon => "shared-daemon",
            Rule::ProtectedApp => "protected-app",
            Rule::HungInLiveSession => "hung-in-live-session",
            Rule::AttachedToLiveAgent => "attached-to-live-agent",
            Rule::EmulatorUnresponsive => "emulator-unresponsive",
            Rule::LabelConflict => "label-conflict",
            Rule::ComposeDirGone => "compose-dir-gone",
            Rule::WorktreeInUse => "worktree-in-use",
            Rule::ArtifactsStale => "artifacts-stale",
            Rule::ArtifactsRecent => "artifacts-recent",
            Rule::WorktreeStale => "worktree-stale",
            Rule::BranchStale => "branch-stale",
            Rule::WorktreeKept => "worktree-kept",
            Rule::Restored => "restored",
            Rule::BootTimeUnknown => "boot-time-unknown",
            Rule::SimulatorRecent => "simulator-recent",
            Rule::SimulatorStale => "simulator-stale",
            Rule::SessionActive => "session-active",
            Rule::Allowlist => "allowlist",
            Rule::Manual => "manual",
            Rule::InUseAgain => "in-use-again",
            Rule::Teardown => "teardown",
        }
    }

    /// Keeping by this rule means "could not tell": the run exits with code 2.
    pub fn is_uncertain(self) -> bool {
        matches!(
            self,
            Rule::SessionUnknown | Rule::SourcesIncomplete | Rule::LabelConflict
        )
    }

    /// It protects from the person too, not only from the timer (SPEC §4.6).
    /// What is on the allowlist has to be taken off it first.
    pub fn is_hands_off(self) -> bool {
        matches!(
            self,
            Rule::ProtectedApp | Rule::SharedDaemon | Rule::Allowlist | Rule::WorktreeKept
        )
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.pad(self.name())
    }
}
