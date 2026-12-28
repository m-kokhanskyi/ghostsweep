//! The few git facts ghostsweep needs, through the `git` CLI.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::os::{canonical, drop_inherited, output_with_input, output_with_timeout};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    /// Top of this checkout's working tree.
    pub toplevel: PathBuf,
    /// Top of the main repository (parent of the common git dir).
    pub repo_root: PathBuf,
    /// A linked worktree (`git worktree add`), not the main checkout.
    pub is_linked_worktree: bool,
}

/// Local git should answer at once; a stuck one (network filesystem, lock) must not hang the pass.
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(20);

/// `git -C dir`, for a question about whatever repository `dir` is in.
///
/// Inherited variables (a git hook sets `GIT_DIR`) would make git answer about
/// another repository or read our pathspecs differently; only those that say
/// where the user's own config is stay. And a question must not run what the
/// repository's config names: fsmonitor is a command, and fetching an object
/// that a partial clone lacks starts others. Nor may a branch pass off one of its
/// dirs as a bare repository, by committing `bin/HEAD`, `bin/objects` and `bin/refs`.
pub(crate) fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    let users_config = [
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
    ];
    drop_inherited(&mut cmd, "GIT_", &users_config);
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "safe.bareRepository=explicit", "-C"])
        .arg(dir);
    cmd
}

/// Describe the git checkout containing `dir`, if any.
pub fn checkout(dir: &Path) -> Option<Checkout> {
    let mut cmd = git(dir);
    cmd.args([
        "rev-parse",
        "--path-format=absolute",
        "--show-toplevel",
        "--git-dir",
        "--git-common-dir",
    ]);
    let out = output_with_timeout(&mut cmd, GIT_TIMEOUT)?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let mut lines = text.lines().map(PathBuf::from);
    let (toplevel, git_dir, common) = (lines.next()?, lines.next()?, lines.next()?);
    let repo_root = canonical(common.parent()?);
    Some(Checkout {
        toplevel: canonical(&toplevel),
        is_linked_worktree: canonical(&git_dir) != canonical(&common),
        repo_root,
    })
}

/// The checkout around `dir`, which may be gone itself, as `checkout` tells.
pub fn nearest(dir: &Path, checkout: &dyn Fn(&Path) -> Option<Checkout>) -> Option<Checkout> {
    checkout(dir.ancestors().find(|d| d.is_dir())?)
}

/// The checkouts `toplevel` lies in, nearest first. Their index may hold files
/// inside it, for example from before it became a worktree.
pub fn enclosing(toplevel: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut from = toplevel.parent().map(PathBuf::from);
    while let Some(co) = from.and_then(|dir| checkout(&dir)) {
        from = co.toplevel.parent().map(PathBuf::from);
        out.push(co.toplevel);
    }
    out
}

/// True if the checkout at `top` tracks any file under `path` (or cannot
/// tell). The index can spell a directory in another letter case than a
/// case-insensitive disk does.
pub fn tracks_anything_under(top: &Path, path: &Path) -> bool {
    let Ok(inside) = path.strip_prefix(top) else {
        return true;
    };
    let mut pathspec = OsString::from(":(icase,literal)");
    pathspec.push(inside);
    // An accented letter has two spellings in Unicode. Git on macOS turns its
    // arguments into the composed one if told so; ask for both.
    let spellings: &[&str] = match inside.as_os_str().is_ascii() {
        true => &["true"],
        false => &["true", "false"],
    };
    spellings.iter().any(|composed| {
        let mut cmd = git(top);
        cmd.args(["-c", &format!("core.precomposeunicode={composed}")])
            .args(["ls-files", "-z", "--"])
            .arg(&pathspec);
        match output_with_timeout(&mut cmd, GIT_TIMEOUT) {
            Some(out) if out.status.success() => !out.stdout.is_empty(),
            _ => true,
        }
    })
}

/// Which of `paths` git ignores in the checkout at `top`, in one `git check-ignore --stdin` call.
pub fn ignored(top: &Path, paths: &[PathBuf]) -> HashSet<PathBuf> {
    let mut input = Vec::new();
    for p in paths {
        let Ok(inside) = p.strip_prefix(top) else {
            return HashSet::new();
        };
        // Or a dir named `:` would stand for the top of the worktree.
        input.extend_from_slice(b"./");
        input.extend_from_slice(inside.as_os_str().as_encoded_bytes());
        input.push(0);
    }
    let answer = check_ignore(top, input).unwrap_or_default();
    // Source, line, pattern and path of each, in the order asked: git may
    // spell the path differently. An empty pattern means that none matches.
    let fields: Vec<&[u8]> = answer.split(|b| *b == 0).collect();
    if fields.len() != paths.len() * 4 + 1 {
        return HashSet::new();
    }
    paths
        .iter()
        .zip(fields.chunks(4))
        .filter(|(_, f)| !f[2].is_empty() && !f[2].starts_with(b"!"))
        .map(|(p, _)| p.clone())
        .collect()
}

fn check_ignore(top: &Path, input: Vec<u8>) -> Option<Vec<u8>> {
    if input.is_empty() {
        return None;
    }
    let mut cmd = git(top);
    cmd.args([
        "check-ignore",
        "--stdin",
        "-z",
        "--verbose",
        "--non-matching",
    ]);
    let out = output_with_input(&mut cmd, input, GIT_TIMEOUT)?;
    // Exit 1 means "nothing ignored"; anything else but 0 is an error: trust nothing.
    (out.status.code() == Some(0)).then_some(out.stdout)
}

/// The linked worktrees of the repository at `repo`, those that are gone left out.
pub fn linked_worktrees(repo: &Path) -> Vec<PathBuf> {
    let mut cmd = git(repo);
    cmd.args(["worktree", "list", "--porcelain"]);
    let out = output_with_timeout(&mut cmd, GIT_TIMEOUT).filter(|o| o.status.success());
    let text = out.and_then(|o| String::from_utf8(o.stdout).ok());
    text.unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .skip(1) // the main checkout
        .map(PathBuf::from)
        .filter(|w| w.is_dir())
        .map(|w| canonical(&w))
        .collect()
}

/// The directory in the repository that git keeps for the linked worktree at `top`.
pub fn worktree_dir(top: &Path) -> Option<PathBuf> {
    let link = std::fs::read_to_string(top.join(".git")).ok()?;
    let dir = top.join(link.strip_prefix("gitdir:")?.trim());
    (dir.parent()?.file_name()? == "worktrees").then(|| canonical(&dir))
}

/// Err when removing the linked worktree at `top` would lose commits, or when
/// it is locked by anyone but a Claude Code process that is gone.
pub fn may_forget(top: &Path, alive: &dyn Fn(u32) -> bool) -> Result<(), String> {
    let dir = worktree_dir(top).ok_or("git does not know this worktree")?;
    match std::fs::read_to_string(dir.join("locked")) {
        Ok(reason) if !is_left_behind(&reason, alive) => {
            return Err(format!("it is locked: {}", reason.trim()));
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("cannot tell whether it is locked: {e}"));
        }
        _ => {}
    }
    let asks = |args: &[&str]| {
        let mut cmd = git(top);
        cmd.args(args);
        output_with_timeout(&mut cmd, GIT_TIMEOUT)
    };
    let modules = std::fs::read_dir(dir.join("modules"));
    if modules.is_ok_and(|mut m| m.next().is_some()) {
        return Err("git keeps repositories of submodules with it".into());
    }
    let head = asks(&["symbolic-ref", "-q", "HEAD"]).ok_or("git does not answer")?;
    if head.status.success() {
        return Ok(()); // the branch stays, and its commits with it
    }
    let named = asks(&[
        "for-each-ref",
        "--count=1",
        "--contains=HEAD",
        "refs/heads",
        "refs/remotes",
        "refs/tags",
    ]);
    match named {
        Some(out) if out.status.success() && !out.stdout.is_empty() => Ok(()),
        _ => Err("its commits are on no branch".into()),
    }
}

/// The reason of our own lock.
const OUR_LOCK: &str = "in the trash of ghostsweep";

/// Claude Code locks a worktree as `claude session <name> (pid <n>)`, and the
/// lock stays when that process is killed.
fn is_left_behind(reason: &str, alive: &dyn Fn(u32) -> bool) -> bool {
    if reason.trim() == OUR_LOCK {
        return true; // of a pass that was killed: the worktree is here
    }
    let pid = reason
        .rsplit_once("(pid ")
        .map(|(_, rest)| rest.chars().take_while(char::is_ascii_digit).collect());
    let pid = pid.and_then(|digits: String| digits.parse().ok());
    reason.starts_with("claude ") && pid.is_some_and(|pid| !alive(pid))
}

fn run_on_worktree(dir: &Path, args: &[&str], path: &Path) -> Result<(), String> {
    let repo = dir.ancestors().nth(2).ok_or("not a worktree")?;
    let mut cmd = git(repo);
    cmd.arg("--git-dir").arg(repo).arg("worktree");
    cmd.args(args).arg(path);
    match output_with_timeout(&mut cmd, GIT_TIMEOUT) {
        Some(out) if out.status.success() => Ok(()),
        Some(out) => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        None => Err("git does not answer".into()),
    }
}

/// Keep `git worktree prune` from forgetting the worktree at `path` while it is
/// away. Undone by [`unlock_worktree`].
pub fn lock_worktree(path: &Path) -> Result<(), String> {
    let dir = worktree_dir(path).ok_or("git does not know this worktree")?;
    let _ = run_on_worktree(&dir, &["unlock"], path);
    run_on_worktree(&dir, &["lock", "--reason", OUR_LOCK], path)
}

pub fn unlock_worktree(path: &Path) {
    let ours = |dir: &PathBuf| {
        std::fs::read_to_string(dir.join("locked")).is_ok_and(|r| r.trim() == OUR_LOCK)
    };
    if let Some(dir) = worktree_dir(path).filter(ours) {
        let _ = run_on_worktree(&dir, &["unlock"], path);
    }
}

/// `dir` is what git keeps for a worktree at `path`, wherever that is now.
pub fn is_kept_for(dir: &Path, path: &Path) -> bool {
    let Ok(link) = std::fs::read_to_string(dir.join("gitdir")) else {
        return false;
    };
    let named = dir.join(link.trim());
    named.parent().map(canonical) == Some(canonical(path))
        && dir.parent().is_some_and(|d| d.ends_with("worktrees"))
}

/// Make git forget the worktree that was at `path`, but not its branch. Nothing
/// happens when somebody made a new one there or git has forgotten it already.
pub fn forget_worktree(dir: &Path, path: &Path) -> Result<(), String> {
    if !is_kept_for(dir, path) || worktree_dir(path).is_some_and(|d| d == canonical(dir)) {
        return Ok(());
    }
    match path.symlink_metadata() {
        Err(_) => run_on_worktree(dir, &["remove", "--force", "--force"], path),
        // Something else is there now, and git would not touch its own record.
        Ok(_) => std::fs::remove_dir_all(dir).map_err(|e| e.to_string()),
    }
}

/// When a commit, checkout or reset last moved the worktree at `top`.
pub fn last_moved(top: &Path) -> Option<SystemTime> {
    let dir = worktree_dir(top)?;
    ["HEAD", "logs/HEAD"]
        .iter()
        .filter_map(|f| std::fs::metadata(dir.join(f)).ok()?.modified().ok())
        .max()
}
