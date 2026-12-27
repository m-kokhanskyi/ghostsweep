//! The few git facts ghostsweep needs, through the `git` CLI.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
const GIT_TIMEOUT: Duration = Duration::from_secs(20);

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
