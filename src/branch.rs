//! The branch of a worktree that was deleted for good (SPEC §4.9).
//!
//! What cannot be told keeps the branch: here nothing has a trash.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::git::{GIT_TIMEOUT, git};
use crate::os::output_with_timeout;

/// Names that people share, whoever committed last.
const SHARED: [&str; 10] = [
    "main",
    "master",
    "trunk",
    "dev",
    "develop",
    "development",
    "staging",
    "production",
    "prod",
    "gh-pages",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    pub name: String,
    /// The commit it pointed to.
    pub tip: String,
}

/// Which branches go, by the config.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reap {
    pub local: bool,
    /// Also the copy on the server.
    pub on_server: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Kept,
    /// With the remote on which it was deleted too.
    Deleted {
        remote: Option<String>,
    },
    /// The server did not do it; nothing was changed here.
    ServerFailed(String),
}

/// The branch checked out in the worktree at `top`.
pub fn of(top: &Path) -> Option<Branch> {
    let ask = |args: &[&str]| ask(git(top), args);
    let name = ask(&["symbolic-ref", "-q", "HEAD"])?;
    Some(Branch {
        name: name.strip_prefix("refs/heads/")?.into(),
        tip: ask(&["rev-parse", "-q", "--verify", "HEAD^{commit}"])?,
    })
}

fn ask(mut cmd: std::process::Command, args: &[&str]) -> Option<String> {
    let out = output_with_timeout(cmd.args(args), GIT_TIMEOUT)?;
    let text = String::from_utf8(out.stdout).ok()?;
    out.status.success().then(|| text.trim().to_string())
}

/// The repository with the git directory `dir`.
struct Repo<'a>(&'a Path);

impl Repo<'_> {
    fn ask(&self, args: &[&str]) -> Option<String> {
        let mut cmd = git(self.0);
        cmd.arg("--git-dir").arg(self.0);
        ask(cmd, args)
    }

    /// For what talks to the server.
    fn talk(&self, args: &[&str]) -> Result<String, String> {
        let mut cmd = git(self.0);
        cmd.env("GCM_INTERACTIVE", "never")
            .arg("--git-dir")
            .arg(self.0)
            .args(args);
        match output_with_timeout(&mut cmd, GIT_TIMEOUT) {
            None => Err("the server does not answer".into()),
            Some(out) if out.status.success() => {
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            }
            Some(out) => {
                let text = String::from_utf8_lossy(&out.stderr);
                Err(text.lines().next().unwrap_or("git failed").to_string())
            }
        }
    }

    /// The user of this repository wrote every commit that `range` lists.
    fn all_mine(&self, range: &[&str]) -> bool {
        let args = [&["log", "--no-show-signature", "--format=%ae"], range].concat();
        let Some(authors) = self.ask(&args) else {
            return false;
        };
        let me = self.ask(&["config", "--get-all", "user.email"]);
        let me = me.unwrap_or_default();
        authors.lines().all(|author| {
            let mine = |m: &str| !m.is_empty() && m.eq_ignore_ascii_case(author);
            me.lines().any(mine)
        })
    }

    fn is_shared(&self, name: &str) -> bool {
        let heads = self.ask(&["for-each-ref", "--format=%(symref)", "refs/remotes"]);
        let is_default = |heads: String| {
            heads.lines().any(|head| {
                let rest = head.strip_prefix("refs/remotes/").unwrap_or(head);
                rest.split_once('/').is_some_and(|(_, n)| n == name)
            })
        };
        SHARED.contains(&name) || name.starts_with("release") || heads.is_none_or(is_default)
    }

    /// Nobody moved or uses it, and only commits of the user go with it.
    fn may_delete(&self, branch: &Branch) -> bool {
        let name = &branch.name;
        let full = format!("refs/heads/{name}");
        let worktrees = self.ask(&["worktree", "list", "--porcelain"]);
        let used = |list: String| list.lines().any(|l| l == format!("branch {full}"));
        self.ask(&["rev-parse", "-q", "--verify", &full]).as_ref() == Some(&branch.tip)
            && !worktrees.is_none_or(used)
            && !self.is_shared(name)
            // The commits that no other branch or tag has.
            && self.all_mine(&[
                &branch.tip,
                "--not",
                &format!("--exclude={full}"),
                "--glob=refs/heads",
                &format!("--exclude=refs/remotes/*/{name}"),
                "--glob=refs/remotes",
                "--tags",
            ])
    }

    /// Where the branch was pushed under its own name. Its upstream may be the
    /// `main` it began from, so that alone says nothing.
    fn remote(&self, name: &str) -> Option<String> {
        let configured = [
            format!("branch.{name}.pushRemote"),
            "remote.pushDefault".into(),
            format!("branch.{name}.remote"),
        ];
        configured
            .iter()
            .filter_map(|key| self.ask(&["config", "--get", key]))
            .chain(["origin".into()])
            .find(|remote| {
                let copy = format!("refs/remotes/{remote}/{name}");
                self.ask(&["rev-parse", "-q", "--verify", &copy]).is_some()
            })
    }

    /// Delete the copy on the server when it holds nothing but the user's
    /// commits, all of which are in `branch`. True if it was deleted.
    fn delete_on(&self, remote: &str, branch: &Branch) -> Result<bool, String> {
        let full = format!("refs/heads/{}", branch.name);
        let list = self.talk(&["ls-remote", "--symref", "--", remote, "HEAD", &full])?;
        let default = list
            .lines()
            .find_map(|l| l.strip_prefix("ref: refs/heads/")?.strip_suffix("\tHEAD"));
        let there = list
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .find(|(_, name)| *name == full);
        let (Some(default), Some((tip, _))) = (default, there) else {
            return Ok(false); // gone already, or a server that does not say
        };
        let base = format!("refs/remotes/{remote}/{default}");
        let only_mine = default != branch.name
            && self
                .ask(&["merge-base", "--is-ancestor", tip, &branch.tip])
                .is_some()
            && self.all_mine(&["-1", tip])
            && self.all_mine(&[tip, "--not", &base]);
        if !only_mine {
            return Ok(false);
        }
        // Only while it is what was looked at: somebody may push meanwhile.
        self.talk(&[
            "-c",
            "push.followTags=false",
            "-c",
            "push.recurseSubmodules=no",
            "push",
            "--no-verify",
            &format!("--force-with-lease={full}:{tip}"),
            "--",
            remote,
            &format!(":{full}"),
        ])?;
        Ok(true)
    }
}

/// Delete `branch` of the repository that kept `worktree_dir` for a worktree.
pub fn delete(worktree_dir: &Path, branch: &Branch, on_server: bool) -> Outcome {
    let Some(repo) = worktree_dir.ancestors().nth(2).map(Repo) else {
        return Outcome::Kept;
    };
    if !repo.may_delete(branch) {
        return Outcome::Kept;
    }
    let mut remote = repo.remote(&branch.name).filter(|_| on_server);
    // The server first: without the branch here nothing would try again.
    if let Some(name) = &remote {
        match repo.delete_on(name, branch) {
            Ok(true) => {}
            Ok(false) => remote = None,
            Err(e) => return Outcome::ServerFailed(e),
        }
    }
    match repo.ask(&["branch", "-D", "--", &branch.name]) {
        Some(_) => Outcome::Deleted { remote },
        None => Outcome::Kept,
    }
}
