//! Build output in the worktrees of dead sessions (SPEC §4.2, §4.4).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use crate::assess::{Decision, Judged, Policy, Verdict, worktree_is_dead};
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

/// How long the sessions of a worktree must have been inactive before its build output goes.
#[derive(Debug, Clone, Copy)]
pub struct DiskThresholds {
    /// Sessions that were left idle.
    pub idle: Duration,
    /// All sessions there were archived or deleted: the person said they are done.
    pub archived: Duration,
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
    let mut candidates = Vec::new();
    let mut stack = vec![toplevel.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(t) = entry.file_type() else { continue };
            if !t.is_dir() {
                continue; // files and symlinks
            }
            let name = entry.file_name();
            if name == ".git" || name == crate::trash::BESIDE || is_checkout(&entry.path()) {
                continue;
            }
            if names.iter().any(|n| is_named(n, &name, &dir)) {
                candidates.push(entry.path());
            } else {
                stack.push(entry.path());
            }
        }
    }
    let ignored = crate::git::ignored(toplevel, &candidates);
    candidates.retain(|c| ignored.contains(c));
    if !candidates.is_empty() {
        let outer = crate::git::enclosing(toplevel);
        candidates.retain(|c| !is_tracked(toplevel, &outer, c));
    }
    candidates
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
                Ok(t) if t.is_file() => {
                    found.bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                }
                _ => {}
            }
        }
    }
    found
}

/// The artifact dirs of each checkout with their sizes, in the order given,
/// without those that hold a checkout.
/// The walk waits on the disk most of the time, so a few checkouts go at once.
fn measure_artifacts<'a>(
    tops: impl Iterator<Item = &'a Path>,
    names: &[String],
) -> Vec<Vec<(PathBuf, u64)>> {
    const WORKERS: usize = 4;
    let tops: Vec<&Path> = tops.collect();
    let next = AtomicUsize::new(0);
    let mut found: Vec<(usize, Vec<(PathBuf, u64)>)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..WORKERS.min(tops.len()))
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(top) = tops.get(i) else { break };
                        let sized = find_artifacts(top, names)
                            .into_iter()
                            .filter_map(|p| {
                                let found = contents(&p);
                                found.git_entry.is_none().then_some((p, found.bytes))
                            })
                            .collect();
                        mine.push((i, sized));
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
    found.into_iter().map(|(_, sized)| sized).collect()
}

/// Artifact dirs in linked worktrees whose sessions are all dead, reaped once
/// those sessions have been inactive for longer than the threshold that applies.
/// `in_use` are the working dirs of processes that stay: a worktree holding one
/// is kept, because another session or a person may be working there.
pub fn assess_artifacts(
    sessions: &Sessions,
    policy: &Policy,
    thresholds: DiskThresholds,
    names: &[String],
    now: SystemTime,
    in_use: &[PathBuf],
    checkout: &dyn Fn(&Path) -> Option<Checkout>,
) -> Vec<ArtifactFinding> {
    // Many sessions share a cwd; ask git once per directory.
    let cwds: BTreeSet<&PathBuf> = sessions
        .sessions
        .iter()
        .filter_map(|s| s.cwd.as_ref())
        .collect();
    let mut tops: Vec<PathBuf> = cwds
        .into_iter()
        .filter(|cwd| cwd.is_dir())
        .filter_map(|cwd| checkout(cwd))
        .filter(|c| c.is_linked_worktree)
        .map(|c| c.toplevel)
        .collect();
    tops.sort();
    tops.dedup();

    let dead: Vec<(PathBuf, Judged)> = tops
        .into_iter()
        .filter_map(|top| worktree_is_dead(&top, sessions, policy, now).map(|j| (top, j)))
        .collect();
    let found = measure_artifacts(dead.iter().map(|(top, _)| top.as_path()), names);

    let mut out = Vec::new();
    for ((top, judged), artifacts) in dead.into_iter().zip(found) {
        let inactive = judged
            .last_activity
            .and_then(|t| now.duration_since(t).ok());
        let threshold = match all_archived(&top, sessions) {
            true => thresholds.archived,
            false => thresholds.idle,
        };
        let decision = match inactive {
            _ if in_use.iter().any(|dir| dir.starts_with(&top)) => Decision::new(
                Verdict::Keep,
                Rule::WorktreeInUse,
                "a process that is not being cleaned up works in this worktree",
            ),
            Some(d) if d > threshold => Decision::new(
                Verdict::Reap,
                Rule::ArtifactsStale,
                format!(
                    "{}; inactive {} > {}",
                    judged.decision.reason,
                    format_duration(d),
                    format_duration(threshold)
                ),
            ),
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
        for (path, bytes) in artifacts {
            let decision = match policy.allowed_in_tree(&path) {
                Some(a) => Decision::new(
                    Verdict::Keep,
                    Rule::Allowlist,
                    format!("{} is in allow.paths", a.display()),
                ),
                None if policy.restored.iter().any(|r| r.starts_with(&path)) => Decision::new(
                    Verdict::Keep,
                    Rule::Restored,
                    "you brought it back; kept for 3 days or until you delete it",
                ),
                None => decision.clone(),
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
        }
    }
    out
}

/// Every session in the worktree was archived or deleted by the person.
fn all_archived(top: &Path, sessions: &Sessions) -> bool {
    sessions
        .sessions
        .iter()
        .filter(|s| s.cwd.as_ref().is_some_and(|c| c.starts_with(top)))
        .all(|s| matches!(s.state, SessionState::Archived | SessionState::Deleted))
}

/// Delete an artifact dir for good after [`may_remove`].
pub fn remove_artifact(checkout: &Path, path: &Path) -> Result<(), String> {
    may_remove(checkout, path)?;
    std::fs::remove_dir_all(path).map_err(|e| e.to_string())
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
