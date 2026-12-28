//! User configuration (`config.toml`).
//!
//! The keys are those of SPEC §5.1. Unknown ones are rejected to catch typos.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::assess::Policy;
use crate::branch::Reap;
use crate::disk::DiskThresholds;
use crate::os::{canonical, home_dir, parse_duration};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    DryRun,
    Auto,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::DryRun => "dry-run",
            Mode::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub mode: Mode,
    pub idle_threshold: Option<String>,
    pub hang_after: Option<String>,
    pub hang_patterns: Option<Vec<String>>,
    #[serde(default)]
    pub allow: Allow,
    pub interval: Option<String>,
    pub disk_threshold: Option<String>,
    /// The same for worktrees whose sessions were all archived or deleted.
    pub archived_disk_threshold: Option<String>,
    pub simulator_threshold: Option<String>,
    pub reap_disk: Option<bool>,
    /// Inactivity after which a whole worktree goes.
    pub worktree_threshold: Option<String>,
    pub reap_worktrees: Option<bool>,
    /// Whether the branch of such a worktree goes with it.
    pub reap_branches: Option<bool>,
    /// And its copy on the server, which closes a pull request. Never asked by
    /// `install`, so that nobody turns it on by accident.
    pub reap_remote_branches: Option<bool>,
    /// How long deleted build output can be brought back.
    pub trash_for: Option<String>,
    /// How much space it may take meanwhile.
    pub trash_limit: Option<String>,
    pub artifact_dirs: Option<Vec<String>>,
    pub notify: Option<bool>,
    /// The timer installs new releases.
    pub auto_update: Option<bool>,
    /// Problems and a few numbers are sent to the developers.
    pub telemetry: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Allow {
    #[serde(default)]
    pub process: Vec<String>,
    #[serde(default)]
    pub avd: Vec<String>,
    #[serde(default)]
    pub compose_project: Vec<String>,
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    /// iOS simulator UDIDs or names.
    #[serde(default)]
    pub simulator: Vec<String>,
}

/// What `install` proposes, and what holds without an answer.
pub const TRASH_FOR: &str = "24h";
pub const TRASH_LIMIT: &str = "20GB";

/// What builds and package managers write and can write again (SPEC §4.2). A name
/// that also means something else counts only beside a file in the parentheses.
/// Left out: `__pycache__`, tiny and in every directory.
const ARTIFACT_DIRS: [&str; 45] = [
    // Several languages: Gradle, CMake, Flutter, setuptools; Cargo, Maven, sbt.
    "build",
    "target",
    "dist",
    // JavaScript, TypeScript
    "node_modules",
    "bower_components",
    ".next",
    ".nuxt",
    ".output",
    ".svelte-kit",
    ".angular",
    ".astro",
    ".docusaurus",
    ".parcel-cache",
    ".turbo",
    "storybook-static",
    // PHP, Go
    "vendor (composer.json, go.mod)",
    // Python
    ".venv (.venv/pyvenv.cfg)",
    "venv (venv/pyvenv.cfg)",
    ".tox",
    ".nox",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    // Java, Kotlin, Scala, Android
    ".gradle",
    ".kotlin",
    ".cxx",
    ".externalNativeBuild",
    ".bloop",
    // Swift, Objective-C
    ".build (Package.swift)",
    "DerivedData",
    "Pods (Podfile)",
    "Carthage (Cartfile)",
    // C#, F#, Visual Basic
    "bin (*.csproj, *.fsproj, *.vbproj)",
    "obj (*.csproj, *.fsproj, *.vbproj)",
    // C, C++, Zig
    "cmake-build-debug",
    "cmake-build-release",
    ".zig-cache",
    "zig-out",
    // Ruby
    "bundle (../Gemfile)",
    // Dart
    ".dart_tool",
    // Elixir, Erlang, OCaml
    "_build (mix.exs, rebar.config, dune-project)",
    "deps (mix.exs)",
    // Haskell, Elm
    "dist-newstyle",
    ".stack-work",
    "elm-stuff",
];

impl Config {
    /// `$XDG_CONFIG_HOME/ghostsweep/config.toml`, `~/.config/…` or `%APPDATA%\ghostsweep\…`.
    pub fn default_path() -> Option<PathBuf> {
        if cfg!(windows) {
            return std::env::var_os("APPDATA")
                .map(|a| PathBuf::from(a).join("ghostsweep/config.toml"));
        }
        Some(xdg_config_home()?.join("ghostsweep/config.toml"))
    }

    /// Load from `path`; a missing file gives the defaults.
    pub fn load(path: &Path) -> anyhow::Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(body) => Self::parse(&body, path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => anyhow::bail!("{}: {e}", path.display()),
        }
    }

    /// Everything a pass needs is checked here, so that `enable` cannot accept
    /// a config with which every pass then fails. `path` is for the message.
    fn parse(body: &str, path: &Path) -> anyhow::Result<Config> {
        let config: Config =
            toml::from_str(body).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        for (key, value) in [
            ("idle_threshold", &config.idle_threshold),
            ("hang_after", &config.hang_after),
            ("interval", &config.interval),
            ("disk_threshold", &config.disk_threshold),
            ("archived_disk_threshold", &config.archived_disk_threshold),
            ("simulator_threshold", &config.simulator_threshold),
            ("worktree_threshold", &config.worktree_threshold),
            ("trash_for", &config.trash_for),
        ] {
            if let Some(v) = value {
                parse_duration(v).map_err(|e| anyhow::anyhow!("{}: {key}: {e}", path.display()))?;
            }
        }
        config
            .trash_limit()
            .map_err(|e| anyhow::anyhow!("{}: trash_limit: {e}", path.display()))?;
        Ok(config)
    }

    /// How often the timer runs a pass (default 15 min).
    pub fn interval(&self) -> anyhow::Result<std::time::Duration> {
        parse_duration(self.interval.as_deref().unwrap_or("15m"))
    }

    pub fn disk_thresholds(&self) -> anyhow::Result<DiskThresholds> {
        let archived = self.archived_disk_threshold.as_deref();
        let worktree = self.worktree_threshold.as_deref();
        Ok(DiskThresholds {
            idle: parse_duration(self.disk_threshold.as_deref().unwrap_or("3d"))?,
            archived: parse_duration(archived.unwrap_or("1h"))?,
            worktree: match self.reap_worktrees.unwrap_or(true) {
                true => Some(parse_duration(worktree.unwrap_or("30d"))?),
                false => None,
            },
        })
    }

    pub fn branches(&self) -> Reap {
        let local = self.reap_branches.unwrap_or(true);
        Reap {
            local,
            on_server: local && self.reap_remote_branches.unwrap_or(false),
        }
    }

    pub fn reap_disk(&self) -> bool {
        self.reap_disk.unwrap_or(true)
    }

    /// How long deleted build output stays in the trash (default 24 h). Zero: it
    /// is deleted at once.
    pub fn trash_for(&self) -> anyhow::Result<std::time::Duration> {
        parse_duration(self.trash_for.as_deref().unwrap_or(TRASH_FOR))
    }

    /// How many bytes the trash may hold; past that the oldest goes first.
    pub fn trash_limit(&self) -> anyhow::Result<u64> {
        let text = self.trash_limit.as_deref().unwrap_or(TRASH_LIMIT);
        crate::text::parse_bytes(text)
            .ok_or_else(|| anyhow::anyhow!("bad size {text:?}: write it as 500MB or 20GB"))
    }

    /// Set `key` in the config file at `path`, keeping everything else.
    pub fn set(path: &Path, key: &str, value: impl Into<toml_edit::Value>) -> anyhow::Result<()> {
        Self::edit(path, |doc| {
            doc[key] = toml_edit::value(value);
            Ok(())
        })
    }

    pub fn notify(&self) -> bool {
        self.notify.unwrap_or(true)
    }

    pub fn auto_update(&self) -> bool {
        self.auto_update.unwrap_or(true)
    }

    pub fn telemetry(&self) -> bool {
        self.telemetry.unwrap_or(true)
    }

    pub fn artifact_dirs(&self) -> Vec<String> {
        self.artifact_dirs
            .clone()
            .unwrap_or_else(|| ARTIFACT_DIRS.map(String::from).to_vec())
    }

    /// Set `mode` in the config file at `path`, keeping everything else as written.
    pub fn set_mode(path: &Path, mode: Mode) -> anyhow::Result<()> {
        Self::edit(path, |doc| {
            let mut value = toml_edit::Value::from(mode.name());
            // The spaces and the comment around the old value.
            if let Some(old) = doc.get("mode").and_then(|m| m.as_value()) {
                *value.decor_mut() = old.decor().clone();
            }
            doc["mode"] = toml_edit::Item::Value(value);
            Ok(())
        })
    }

    /// Set `mode = "auto"` unless the file at `path` names a mode, and load it:
    /// installing the timer turns cleaning on, but never against a `disable`.
    pub fn enable_unless_set(path: &Path) -> anyhow::Result<Config> {
        let config = Self::load(path)?;
        let body = std::fs::read_to_string(path).unwrap_or_default();
        if body.parse::<toml::Table>()?.contains_key("mode") {
            return Ok(config);
        }
        Self::set_mode(path, Mode::Auto)?;
        Self::load(path)
    }

    /// Change the config file; nothing is written unless the result is valid.
    fn edit<T>(
        path: &Path,
        change: impl FnOnce(&mut toml_edit::DocumentMut) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let body = match std::fs::read_to_string(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => anyhow::bail!("{}: {e}", path.display()),
        };
        let mut doc: toml_edit::DocumentMut = body
            .parse()
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        let result = change(&mut doc)?;
        let body = doc.to_string();
        Self::parse(&body, path)?;
        replace_file(path, &body).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        Ok(result)
    }

    /// Add `value` to the `[allow]` list `key`, keeping everything else as written.
    /// Returns false when it was already there.
    pub fn add_allow(path: &Path, key: &str, value: &str) -> anyhow::Result<bool> {
        Self::edit(path, |doc| {
            // `[allow]`, or `allow = { ... }` on one line.
            let allow = doc["allow"]
                .or_insert(toml_edit::table())
                .as_table_like_mut()
                .ok_or_else(|| anyhow::anyhow!("{}: allow is not a table", path.display()))?;
            let list = allow
                .entry(key)
                .or_insert(toml_edit::value(toml_edit::Array::new()))
                .as_array_mut()
                .ok_or_else(|| anyhow::anyhow!("{}: allow.{key} is not a list", path.display()))?;
            if list.iter().any(|v| v.as_str() == Some(value)) {
                return Ok(false);
            }
            list.push(value);
            Ok(true)
        })
    }

    pub fn policy(&self) -> anyhow::Result<Policy> {
        let mut p = Policy::default();
        if let Some(v) = &self.idle_threshold {
            p.idle_threshold = parse_duration(v)?;
        }
        if let Some(v) = &self.hang_after {
            p.hang_after = parse_duration(v)?;
        }
        if let Some(v) = &self.hang_patterns {
            p.hang_patterns = v.clone();
        }
        p.allow_process = self.allow.process.clone();
        p.allow_avd = self.allow.avd.clone();
        p.allow_compose = self.allow.compose_project.clone();
        p.allow_paths = self
            .allow
            .paths
            .iter()
            .flat_map(|a| spellings(expand_tilde(a)))
            .collect();
        p.allow_simulator = self.allow.simulator.clone();
        if let Some(t) = &self.simulator_threshold {
            p.simulator_threshold = parse_duration(t)?;
        }
        p.broad_dirs = home_dir()
            .map(|h| canonical(&h))
            .into_iter()
            .chain([PathBuf::from("/")])
            .collect();
        Ok(p)
    }
}

/// `$XDG_CONFIG_HOME`, or `~/.config` when it is unset or empty.
pub(crate) fn xdg_config_home() -> Option<PathBuf> {
    xdg_dir("XDG_CONFIG_HOME", ".config")
}

/// The dir that the variable `name` gives, or `fallback` in the home when it is
/// unset or empty.
pub(crate) fn xdg_dir(name: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(fallback)))
}

/// Write a settings file in one step, so that a pass which reads it meanwhile,
/// or a crash, never meets half of it. A symlink stays and its target is
/// replaced: people keep their dotfiles in a repository. Permissions stay too.
pub(crate) fn replace_file(path: &Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut target = path.to_path_buf();
    while let Ok(next) = std::fs::read_link(&target) {
        target = target.with_file_name("").join(next);
    }
    let permissions = match std::fs::OpenOptions::new().write(true).open(&target) {
        Ok(old) => Some(old.metadata()?.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        // Read-only on purpose; a rename would get past that.
        Err(e) => return Err(e),
    };
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = target.with_file_name(name);
    let exists = permissions.is_some();
    let written = std::fs::File::create(&temporary).and_then(|mut f| {
        if let Some(p) = permissions {
            f.set_permissions(p)?;
        }
        f.write_all(body.as_bytes())?;
        f.sync_all()
    });
    let done = match written {
        // Only the file itself may be written, not its directory.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && exists => {
            return std::fs::write(&target, body);
        }
        written => written.and_then(|()| std::fs::rename(&temporary, &target)),
    };
    if done.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    done
}

/// An allowed path as it resolves and, when it is itself a symlink, the link too.
fn spellings(path: PathBuf) -> Vec<PathBuf> {
    let link = match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => canonical(dir).join(name),
        _ => path.clone(),
    };
    let mut both = vec![canonical(&path), link];
    both.dedup();
    both
}

/// `~/x` → `$HOME/x`; anything else unchanged.
fn expand_tilde(p: &Path) -> PathBuf {
    match (p.strip_prefix("~"), home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => p.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<Config>("idle_treshold = \"1h\"").is_err());
        let c: Config = toml::from_str("mode = \"auto\"\n[allow]\navd = [\"x\"]").unwrap();
        assert_eq!(c.mode, Mode::Auto);
        assert_eq!(c.allow.avd, vec!["x"]);
    }

    #[test]
    fn set_mode_keeps_the_rest_of_the_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("c/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "# mine\nidle_threshold = \"12h\"\n").unwrap();

        Config::set_mode(&path, Mode::Auto).unwrap();

        let body = std::fs::read_to_string(&path).unwrap();
        assert!(
            body.contains("# mine") && body.contains("idle_threshold = \"12h\""),
            "{body}"
        );
        assert_eq!(Config::load(&path).unwrap().mode, Mode::Auto);
    }

    #[test]
    fn add_allow_appends_once_and_keeps_the_rest() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# mine\n[allow]\nprocess = [\"grafana.sh\"]\n").unwrap();

        assert!(Config::add_allow(&path, "process", "ng serve").unwrap());
        assert!(!Config::add_allow(&path, "process", "ng serve").unwrap());
        assert!(Config::add_allow(&path, "avd", "daily").unwrap());

        let c = Config::load(&path).unwrap();
        assert_eq!(c.allow.process, ["grafana.sh", "ng serve"]);
        assert_eq!(c.allow.avd, ["daily"]);
        assert!(std::fs::read_to_string(&path).unwrap().contains("# mine"));
        // A config that does not exist yet is created.
        let new = dir.path().join("new/config.toml");
        assert!(Config::add_allow(&new, "paths", "/x").unwrap());
        assert_eq!(
            Config::load(&new).unwrap().allow.paths,
            [PathBuf::from("/x")]
        );
    }

    #[test]
    #[cfg(unix)]
    fn allowed_path_written_through_a_symlink_covers_the_real_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        let real = dir.path().canonicalize().unwrap().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut c = Config::default();
        c.allow.paths = vec![link];

        let p = c.policy().unwrap();

        assert!(p.allowed_path(&real.join("sub")).is_some());
        assert!(p.allowed_path(real.parent().unwrap()).is_none());
        // Deleting what holds the link would delete the allowed entry itself.
        let holder = dir.path().canonicalize().unwrap().join("link");
        assert!(p.allowed_path(&holder).is_some());
        assert!(p.broad_dirs.contains(&PathBuf::from("/")));
    }

    #[test]
    fn the_spec_example_config_loads() {
        let spec = include_str!("../SPEC.md");
        let start = spec.find("```toml\nmode = ").expect("spec §5.1 example");
        let body = &spec[start + 8..];
        let body = &body[..body.find("```").unwrap()];
        let c: Config = toml::from_str(body).expect("spec example parses");
        assert_eq!(c.mode, Mode::Auto);
    }
}
