//! Build output in the worktrees of dead sessions (SPEC §4.2, §4.4).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use crate::assess::{Decision, Judged, Policy, Verdict, made_by_claude, worktree_is_free};
use crate::git::Checkout;
use crate::os::format_duration;
use crate::rule::Rule;
use crate::session::{SessionState, Sessions};

#[derive(Debug, Clone)]
pub struct ArtifactFinding {
    pub checkout: PathBuf,
    pub path: PathBuf,
    pub bytes: u64,
    pub judged: Judged,
}

impl ArtifactFinding {
    /// The whole worktree, not build output in it.
    pub fn is_worktree(&self) -> bool {
        self.path == self.checkout
    }
}

/// How long the sessions of a worktree must have been inactive before its build output goes.
#[derive(Debug, Clone, Copy)]
pub struct DiskThresholds {
    /// Sessions that were left idle.
    pub idle: Duration,
    /// All sessions there were archived or deleted: the person said they are done.
    pub archived: Duration,
    /// For the worktree itself; `None` keeps all of them.
    pub worktree: Option<Duration>,
}

/// What a decision about a worktree may ask the machine.
pub struct Places<'a> {
    /// The working dirs of processes that stay.
    pub in_use: &'a [PathBuf],
    /// The working dirs of compose stacks that stay.
    /// `None` when docker does not tell.
    pub stacks: Option<&'a [PathBuf]>,
    pub checkout: &'a dyn Fn(&Path) -> Option<Checkout>,
    /// The linked worktrees of the repository at a path.
    pub worktrees: &'a dyn Fn(&Path) -> Vec<PathBuf>,
    /// Err when git could lose something with this worktree.
    pub may_forget: &'a dyn Fn(&Path) -> Result<(), String>,
}

/// Whether a dir called `name` in `parent` is what `entry` of `artifact_dirs`
/// means: `name`, or `name (file, *.extension)` for one that counts only when
/// one of these files, seen from `parent`, is there.
fn is_named(entry: &str, name: &OsStr, parent: &Path) -> bool {
    let conditional = entry.strip_suffix(')').and_then(|e| e.split_once(" ("));
    let Some((wanted, files)) = conditional else {
        return name == entry;
    };
    name == wanted
        && files
            .split(',')
            .any(|file| match file.trim().strip_prefix("*.") {
                Some(extension) => std::fs::read_dir(parent).is_ok_and(|entries| {
                    entries
                        .flatten()
                        .any(|e| e.path().extension().is_some_and(|x| x == extension))
                }),
                None => parent.join(file.trim()).is_file(),
            })
}

/// Gitignored dirs that `names` describes inside `toplevel`, outermost only and
/// without tracked files. Nested checkouts are left out: only their own git
/// knows what they track.
pub fn find_artifacts(toplevel: &Path, names: &[String]) -> Vec<PathBuf> {
    look_through(toplevel, names, false).0
}

/// [`find_artifacts`], and what else the worktree holds. Sizes and times of
/// that are read only when `measure` is set: it costs a question for each file.
fn look_through(toplevel: &Path, names: &[String], measure: bool) -> (Vec<PathBuf>, Contents) {
    let mut rest = Contents::default();
    let mut candidates = Vec::new();
    let mut stack = vec![toplevel.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            rest.unreadable = Some(dir);
            continue;
        };
        for entry in entries.flatten() {
            let Ok(t) = entry.file_type() else { continue };
            if !t.is_dir() {
                if measure && t.is_file() {
                    rest.add(&entry);
                }
                continue; // files and symlinks
            }
            let name = entry.file_name();
            if name == ".git" || name == crate::trash::BESIDE || is_checkout(&entry.path()) {
                rest.git_entry = Some(entry.path());
                continue;
            }
            if names.iter().any(|n| is_named(n, &name, &dir)) {
                candidates.push(entry.path());
            } else {
                stack.push(entry.path());
            }
        }
    }
    let all = candidates.clone();
    let ignored = crate::git::ignored(toplevel, &candidates);
    candidates.retain(|c| ignored.contains(c));
    if !candidates.is_empty() {
        let outer = crate::git::enclosing(toplevel);
        candidates.retain(|c| !is_tracked(toplevel, &outer, c));
    }
    if measure {
        for source in all.iter().filter(|c| !candidates.contains(c)) {
            rest.join(contents(source));
        }
    }
    (candidates, rest)
}

/// Git tracks something in `path`, in its own checkout or in one around that.
fn is_tracked(checkout: &Path, outer: &[PathBuf], path: &Path) -> bool {
    use crate::git::tracks_anything_under;
    let real = crate::os::canonical(path);
    tracks_anything_under(checkout, path) || outer.iter().any(|t| tracks_anything_under(t, &real))
}

/// `dir` is the top of a repository or worktree of its own.
fn is_checkout(dir: &Path) -> bool {
    dir.join(".git").symlink_metadata().is_ok()
}

/// What a directory tree holds.
#[derive(Debug, Default)]
pub struct Contents {
    /// Size of the files; symlinks are not followed.
    pub bytes: u64,
    /// A `.git` entry somewhere inside. The walk ends there.
    pub git_entry: Option<PathBuf>,
    /// A directory that could not be read, so anything may be in it.
    pub unreadable: Option<PathBuf>,
    /// When one of the files last changed.
    pub changed: Option<SystemTime>,
}

impl Contents {
    fn add(&mut self, file: &std::fs::DirEntry) {
        let Ok(about) = file.metadata() else { return };
        self.bytes += about.len();
        self.changed = self.changed.max(about.modified().ok());
    }

    fn join(&mut self, other: Contents) {
        self.bytes += other.bytes;
        self.changed = self.changed.max(other.changed);
        self.git_entry = self.git_entry.take().or(other.git_entry);
        self.unreadable = self.unreadable.take().or(other.unreadable);
    }
}

pub fn contents(path: &Path) -> Contents {
    let mut found = Contents::default();
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            found.unreadable = Some(dir);
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_name().eq_ignore_ascii_case(".git") {
                found.git_entry = Some(entry.path());
                return found;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(t) if t.is_file() => found.add(&entry),
                _ => {}
            }
        }
    }
    found
}

/// When the worktree at `top` last changed, its build output aside.
pub fn last_change(top: &Path, names: &[String]) -> Option<SystemTime> {
    let (_, rest) = look_through(top, names, true);
    rest.changed.max(crate::git::last_moved(top))
}

/// What a worktree holds: its artifact dirs with their sizes, without those
/// that hold a checkout, and the rest.
type Held = (Vec<(PathBuf, u64)>, Contents);

/// Look through each worktree, in the order given; the flag asks for the rest too.
/// The walk waits on the disk most of the time, so a few worktrees go at once.
fn hold(tops: &[(&Path, bool)], names: &[String]) -> Vec<Held> {
    const WORKERS: usize = 4;
    let next = AtomicUsize::new(0);
    let look = |(top, measure): (&Path, bool)| {
        let (artifacts, mut rest) = look_through(top, names, measure);
        let mut sized = Vec::new();
        for path in artifacts {
            let found = contents(&path);
            rest.changed = rest.changed.max(found.changed);
            match found.git_entry {
                None => sized.push((path, found.bytes)),
                Some(git) => rest.git_entry = Some(git),
            }
        }
        (sized, rest)
    };
    let mut found: Vec<(usize, Held)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..WORKERS.min(tops.len()))
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(top) = tops.get(i) else { break };
                        mine.push((i, look(*top)));
                    }
                    mine
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().expect("walking a directory does not panic"))
            .collect()
    });
    found.sort_by_key(|(i, _)| *i);
    found.into_iter().map(|(_, held)| held).collect()
}

/// Build output in linked worktrees whose sessions are all dead, or where none
/// works, reaped once there was no activity for longer than the threshold that
/// applies; and whole worktrees that nobody needs any more. One in which
/// something still runs is kept: another session or a person may be working there.
pub fn assess_artifacts(
    sessions: &Sessions,
    policy: &Policy,
    thresholds: DiskThresholds,
    names: &[String],
    now: SystemTime,
    places: &Places,
) -> Vec<ArtifactFinding> {
    // Many sessions share a cwd; ask git once per directory.
    let cwds: BTreeSet<&PathBuf> = sessions
        .sessions
        .iter()
        .filter_map(|s| s.cwd.as_ref())
        .collect();
    let checkouts: Vec<Checkout> = cwds
        .into_iter()
        .filter(|cwd| cwd.is_dir())
        .filter_map(|cwd| (places.checkout)(cwd))
        .collect();
    let repos: BTreeSet<&PathBuf> = checkouts.iter().map(|c| &c.repo_root).collect();
    let mut tops: BTreeSet<PathBuf> = repos
        .into_iter()
        .flat_map(|repo| (places.worktrees)(repo))
        .filter(|top| made_by_claude(top))
        .collect();
    let linked = checkouts.iter().filter(|c| c.is_linked_worktree);
    tops.extend(linked.map(|c| c.toplevel.clone()));
    assess_worktrees(tops, sessions, policy, thresholds, names, now, places)
}

/// [`assess_artifacts`] of these worktrees only.
pub fn assess_worktrees(
    tops: impl IntoIterator<Item = PathBuf>,
    sessions: &Sessions,
    policy: &Policy,
    thresholds: DiskThresholds,
    names: &[String],
    now: SystemTime,
    places: &Places,
) -> Vec<ArtifactFinding> {
    let since = |t: SystemTime| now.duration_since(t).unwrap_or_default();
    // Its files have to say when it was last used: nobody owns it, or it may go as a whole.
    let ask_files = |top: &Path, judged: &Judged| {
        let long_ago = judged
            .last_activity
            .zip(thresholds.worktree)
            .is_some_and(|(t, threshold)| since(t) > threshold);
        judged.is_unowned() || long_ago && made_by_claude(top) && all_archived(top, sessions)
    };
    let dead: Vec<(PathBuf, Judged, bool)> = tops
        .into_iter()
        .filter_map(|top| {
            let judged = worktree_is_free(&top, sessions, policy, now)?;
            let ask = ask_files(&top, &judged);
            Some((top, judged, ask))
        })
        .collect();
    let asked: Vec<_> = dead.iter().map(|(t, _, a)| (t.as_path(), *a)).collect();
    let found = hold(&asked, names);

    let mut out = Vec::new();
    for ((top, mut judged, asked), (artifacts, rest)) in dead.into_iter().zip(found) {
        let unowned = judged.is_unowned();
        if asked {
            let files = match rest.unreadable {
                Some(_) => Some(now), // anything may be in there
                None => rest.changed.max(crate::git::last_moved(&top)),
            };
            judged.last_activity = judged.last_activity.max(files);
        }
        let inactive = judged.last_activity.map(since);
        let threshold = match !unowned && all_archived(&top, sessions) {
            true => thresholds.archived,
            false => thresholds.idle,
        };
        let works_here = |dirs: &[PathBuf]| dirs.iter().any(|dir| dir.starts_with(&top));
        let in_use = if works_here(places.in_use) {
            Some("a process that is not being cleaned up works in this worktree")
        } else {
            match places.stacks {
                _ if !asked => None,
                None => Some("docker does not say whether a stack runs from this worktree"),
                Some(stacks) => works_here(stacks).then_some(
                    "a docker stack that is not being cleaned up runs from this worktree",
                ),
            }
        };
        let in_use = in_use.map(|why| Decision::new(Verdict::Keep, Rule::WorktreeInUse, why));
        let due = |rule, idle, threshold| {
            let reason = format!(
                "{}; inactive {} > {}",
                judged.decision.reason,
                format_duration(idle),
                format_duration(threshold)
            );
            Decision::new(Verdict::Reap, rule, reason)
        };
        let decision = match inactive {
            _ if in_use.is_some() => in_use.clone().expect("just asked"),
            Some(d) if d > threshold => due(Rule::ArtifactsStale, d, threshold),
            Some(d) => Decision::new(
                Verdict::Keep,
                Rule::ArtifactsRecent,
                format!(
                    "inactive {} ≤ {}",
                    format_duration(d),
                    format_duration(threshold)
                ),
            ),
            None => Decision::new(Verdict::Keep, Rule::SessionUnknown, "last activity unknown"),
        };
        let mut add = |path: PathBuf, bytes: u64, decision: Decision| {
            let decision = match policy.allowed_in_tree(&path) {
                Some(a) => Decision::new(
                    Verdict::Keep,
                    Rule::Allowlist,
                    format!("{} is in allow.paths", a.display()),
                ),
                None if policy
                    .restored
                    .iter()
                    .any(|r| r.starts_with(&path) || path.starts_with(r)) =>
                {
                    Decision::new(
                        Verdict::Keep,
                        Rule::Restored,
                        "you brought it back; kept for 3 days or until you delete it",
                    )
                }
                None => decision,
            };
            let judged = Judged {
                decision,
                ..judged.clone()
            };
            out.push(ArtifactFinding {
                checkout: top.clone(),
                path,
                bytes,
                judged,
            });
        };
        for (path, bytes) in artifacts {
            add(path, bytes, decision.clone());
        }
        // After its build output, which goes to the trash by itself.
        if let Some((idle, threshold)) = inactive.zip(thresholds.worktree)
            && asked
            && idle > threshold
            && all_archived(&top, sessions)
        {
            let kept = |why| Decision::new(Verdict::Keep, Rule::WorktreeKept, why);
            let decision = if let Some(in_use) = in_use {
                in_use
            } else if let Some(git) = rest.git_entry {
                kept(format!("holds another checkout: {}", git.display()))
            } else if let Err(why) = (places.may_forget)(&top) {
                kept(why)
            } else {
                due(Rule::WorktreeStale, idle, threshold)
            };
            add(top.clone(), rest.bytes, decision);
        }
    }
    out
}

/// Check again that `top` is a linked worktree that Claude Code made and that
/// nothing is lost with it.
pub fn may_remove_worktree(top: &Path) -> Result<(), String> {
    let known = crate::git::checkout(top).filter(|c| c.is_linked_worktree);
    if known.is_none_or(|c| c.toplevel != crate::os::canonical(top)) || !made_by_claude(top) {
        return Err("not a worktree that Claude Code made".into());
    }
    let outer = crate::git::enclosing(top);
    if outer
        .iter()
        .any(|t| crate::git::tracks_anything_under(t, top))
    {
        return Err("the repository around it tracks files in it".into());
    }
    crate::git::may_forget(top, &crate::snapshot::pid_alive)
}

/// Delete a whole worktree for good after [`may_remove_worktree`]. Its branch stays.
pub fn remove_worktree(top: &Path) -> Result<(), String> {
    may_remove_worktree(top)?;
    let dir = crate::git::worktree_dir(top).ok_or("git does not know this worktree")?;
    crate::os::remove_tree(top).map_err(|e| e.to_string())?;
    crate::git::forget_worktree(&dir, top)
}

/// Every session in the worktree, if any, was archived or deleted by the person.
fn all_archived(top: &Path, sessions: &Sessions) -> bool {
    sessions
        .sessions
        .iter()
        .filter(|s| s.cwd.iter().chain(&s.also_in).any(|c| c.starts_with(top)))
        .all(|s| matches!(s.state, SessionState::Archived | SessionState::Deleted))
}

/// Delete an artifact dir for good after [`may_remove`].
pub fn remove_artifact(checkout: &Path, path: &Path) -> Result<(), String> {
    may_remove(checkout, path)?;
    crate::os::remove_tree(path).map_err(|e| e.to_string())
}

/// Check again that nothing in an artifact dir is tracked and that it is
/// build output of this linked worktree.
pub fn may_remove(checkout: &Path, path: &Path) -> Result<(), String> {
    if !path.starts_with(checkout) || path == checkout {
        return Err("path is outside its checkout".into());
    }
    // Asked from inside the artifact, so that a nested checkout answers for itself.
    let Some(owner) = crate::git::checkout(path) else {
        return Err("git does not know its checkout".into());
    };
    if owner.toplevel != crate::os::canonical(checkout) {
        return Err(format!("belongs to {}", owner.toplevel.display()));
    }
    if !owner.is_linked_worktree {
        return Err("not a linked worktree any more".into());
    }
    if !crate::git::ignored(checkout, &[path.to_path_buf()]).contains(path) {
        return Err("git no longer ignores it".into());
    }
    if is_tracked(checkout, &crate::git::enclosing(&owner.toplevel), path) {
        return Err("git tracks files inside it".into());
    }
    let found = contents(path);
    if let Some(git) = found.git_entry {
        return Err(format!("holds a git checkout: {}", git.display()));
    }
    if let Some(dir) = found.unreadable {
        return Err(format!("cannot read {}", dir.display()));
    }
    Ok(())
}
