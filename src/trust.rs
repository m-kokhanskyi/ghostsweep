//! Project teardown commands and the person's explicit trust in them (SPEC §5.2).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::git::tracks_anything_under;
use crate::os::{canonical, output_with_timeout};
use crate::used::{Words, check_files, scripts_run};

/// A search through the whole history of a large repository takes seconds.
const GIT_TIMEOUT: Duration = Duration::from_secs(20);

/// The file a repository uses to declare its teardown command.
pub const PROJECT_FILE: &str = ".ghostsweep.toml";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeardownCheck {
    /// The checkout has no project file, or it declares no teardown.
    NotDeclared,
    /// The repository was never trusted.
    Untrusted,
    /// The file differs from the trusted one.
    Changed,
    Trusted(String),
    Invalid(String),
}

#[derive(Debug, Clone, Default)]
pub struct TrustStore {
    pub path: PathBuf,
    pub repos: Vec<TrustedRepo>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrustedRepo {
    pub path: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct StoreFile {
    #[serde(default)]
    repo: Vec<TrustedRepo>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectFile {
    teardown: Option<String>,
}

impl TrustStore {
    /// `~/.config/ghostsweep/trust.toml` (next to the config file).
    pub fn default_path() -> Option<PathBuf> {
        crate::config::Config::default_path().map(|c| c.with_file_name("trust.toml"))
    }

    pub fn load(path: &Path) -> anyhow::Result<TrustStore> {
        let repos = match std::fs::read_to_string(path) {
            Ok(body) => {
                toml::from_str::<StoreFile>(&body)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?
                    .repo
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => anyhow::bail!("{}: {e}", path.display()),
        };
        Ok(TrustStore {
            path: path.to_path_buf(),
            repos,
        })
    }

    /// Trust the project file currently in `repo_root`. Returns its hash.
    pub fn trust(&mut self, repo_root: &Path) -> anyhow::Result<String> {
        let file = repo_root.join(PROJECT_FILE);
        let body = std::fs::read(&file).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
        parse_project(&body).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
        let sha256 = hash(&body);
        self.untrust(repo_root);
        self.repos.push(TrustedRepo {
            path: repo_root.to_path_buf(),
            sha256: sha256.clone(),
        });
        Ok(sha256)
    }

    pub fn untrust(&mut self, repo_root: &Path) -> bool {
        let before = self.repos.len();
        self.repos.retain(|r| r.path != repo_root);
        self.repos.len() != before
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let body = toml::to_string(&StoreFile {
            repo: self.repos.clone(),
        })?;
        crate::config::replace_file(&self.path, &body)
            .map_err(|e| anyhow::anyhow!("{}: {e}", self.path.display()))
    }

    /// May the teardown declared in `checkout` (belonging to `repo_root`) run?
    pub fn check(&self, checkout: &Path, repo_root: &Path) -> TeardownCheck {
        // The checkout's own file, else the main checkout's: a teardown can be
        // declared locally without committing it to every branch.
        let read = |dir: &Path| std::fs::read(dir.join(PROJECT_FILE));
        let body = match read(checkout).or_else(|e| match e.kind() {
            std::io::ErrorKind::NotFound => read(repo_root),
            _ => Err(e),
        }) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return TeardownCheck::NotDeclared;
            }
            Err(e) => return TeardownCheck::Invalid(e.to_string()),
        };
        let teardown = match parse_project(&body) {
            Ok(Some(t)) => t,
            Ok(None) => return TeardownCheck::NotDeclared,
            Err(e) => return TeardownCheck::Invalid(e),
        };
        match self.repos.iter().find(|r| r.path == repo_root) {
            None => TeardownCheck::Untrusted,
            Some(r) if r.sha256 != hash(&body) => TeardownCheck::Changed,
            Some(_) => {
                let known = |f: &Path, said: &Words| known_to_main(f, said, checkout, repo_root);
                match check_files(&teardown, checkout, known) {
                    Ok(()) => TeardownCheck::Trusted(teardown),
                    Err(why) => TeardownCheck::Invalid(why),
                }
            }
        }
    }
}

/// Trust covers the text of the command, but a file it names comes from the
/// worktree's branch, which somebody else may have written. So the main checkout
/// must have the same file now, or have had it at that path.
fn known_to_main(file: &Path, said: &Words, top: &Path, repo_root: &Path) -> Result<(), String> {
    let real = canonical(file);
    let Some(inside) = [file, &real].iter().find_map(|f| f.strip_prefix(top).ok()) else {
        return Ok(());
    };
    let name = inside.display();
    let body = std::fs::read(&real).map_err(|e| format!("{name}: {e}"))?;
    let ours = canonical(&repo_root.join(inside));
    let same = |b: Vec<u8>| {
        // Neither a new version of a dependency nor another command changes what
        // `npm run down` runs.
        let scripts = || scripts_run(&body, said).filter(|_| file.ends_with("package.json"));
        b == body || scripts().is_some_and(|s| scripts_run(&b, said) == Some(s))
    };
    // Asked first: it needs no git, and most files are as in the main checkout.
    if std::fs::read(&ours).is_ok_and(same) {
        return Ok(());
    }
    // What git does not track, such as a pid file or a package, did not come with
    // the branch, unless a link that did leads there. Asked in the worktree, and
    // where the file is, which may be a submodule.
    let tracked = |f: &Path| {
        let there = f.parent().filter(|dir| dir.starts_with(top));
        tracks_anything_under(top, f) || there.is_some_and(|dir| tracks_anything_under(dir, f))
    };
    let path = || file.ancestors().take_while(|f| *f != top);
    let mut links = path().filter(|f| f.is_symlink());
    if !tracked(file) && !(real.starts_with(top) && tracked(&real)) && !links.any(tracked) {
        return Ok(());
    }
    // A link is part of the branch too: it must lead where the main checkout's does.
    let old = match real.strip_prefix(top) {
        Ok(at) if real == file || ours == repo_root.join(at) => {
            was_in_history(repo_root, at, &real).ok_or_else(|| {
                format!("cannot tell whether the main checkout ever had this {name}")
            })?
        }
        _ => false,
    };
    match old {
        true => Ok(()),
        false => Err(format!(
            "the teardown uses {name}, and the main checkout never had this version of it"
        )),
    }
}

/// Whether a commit reachable from the HEAD of `repo_root` has the content of
/// `file` at the path `at`. `None` when git fails or takes too long.
fn was_in_history(repo_root: &Path, at: &Path, file: &Path) -> Option<bool> {
    let git = |args: &[&OsStr]| {
        let mut cmd = crate::git::git(repo_root);
        cmd.arg("--literal-pathspecs");
        // The person's own settings must not change the answer.
        for setting in [
            "log.showRoot=true",
            "log.showSignature=false",
            "log.follow=false",
        ] {
            cmd.args(["-c", setting]);
        }
        let out = output_with_timeout(cmd.args(args), GIT_TIMEOUT)?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        out.status.success().then_some(text)
    };
    // Hashed in the main checkout, so that its own line-ending rules apply.
    let mut path = OsString::from("--path=");
    path.push(at);
    let blob = git(&["hash-object".as_ref(), &path, "--".as_ref(), file.as_ref()])?;
    let blob = format!("--find-object={blob}");
    // With `-m`, a version that only a merge commit has is found too.
    let search = ["log", "-1", "--format=%H", "-m", &blob, "HEAD", "--"];
    let mut search: Vec<&OsStr> = search.iter().map(OsStr::new).collect();
    search.push(at.as_ref());
    let commit = git(&search)?;
    Some(!commit.is_empty())
}

fn parse_project(body: &[u8]) -> Result<Option<String>, String> {
    let text = std::str::from_utf8(body).map_err(|e| e.to_string())?;
    let p: ProjectFile = toml::from_str(text).map_err(|e| e.to_string())?;
    Ok(p.teardown.filter(|t| !t.trim().is_empty()))
}

/// Without the `\r` that Git for Windows puts before line ends when it checks a
/// file out: the main checkout may still have it as it was written.
fn hash(body: &[u8]) -> String {
    let mut text = body.to_vec();
    let mut next = body.iter().skip(1).chain([&0]);
    text.retain(|b| !(next.next() == Some(&b'\n') && *b == b'\r'));
    sha256(&text)
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
