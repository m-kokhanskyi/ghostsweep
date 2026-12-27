//! Replacing the program with the latest release (SPEC §7.1).
//!
//! `curl` and `tar` do the network and the archive: all three systems have them,
//! and `install.sh` needs them too.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, bail, ensure};

use crate::os::output_with_timeout;

const RELEASES: &str = "https://github.com/m-kokhanskyi/ghostsweep/releases";
/// How often the timer looks for a release.
const EVERY: u64 = 86_400;
const EXE: &str = if cfg!(windows) {
    "ghostsweep.exe"
} else {
    "ghostsweep"
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u64, u64, u64);

impl Version {
    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo.toml has three numbers")
    }

    /// `1.2.3` or `v1.2.3`; anything else, such as a preview, is no version.
    pub fn parse(text: &str) -> Option<Version> {
        let mut numbers = text.strip_prefix('v').unwrap_or(text).split('.');
        let mut next = || {
            let n = numbers.next()?;
            let digits = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| n.parse().ok())?
        };
        let version = Version(next()?, next()?, next()?);
        numbers.next().is_none().then_some(version)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// Where releases come from.
pub struct Releases {
    url: String,
}

impl Default for Releases {
    fn default() -> Self {
        // For tests, like GHOSTSWEEP_DOWNLOAD_URL of the installers.
        let url = std::env::var("GHOSTSWEEP_UPDATE_URL").ok();
        Releases::at(url.as_deref().unwrap_or(RELEASES))
    }
}

/// Windows has both programs, but another one of that name may come first in PATH.
fn tool(name: &str) -> Command {
    match std::env::var_os("SystemRoot").filter(|_| cfg!(windows)) {
        Some(root) => Command::new(
            Path::new(&root)
                .join("System32")
                .join(format!("{name}.exe")),
        ),
        None => Command::new(name),
    }
}

fn run(cmd: &mut Command, limit: Duration, what: &str) -> anyhow::Result<String> {
    let out = output_with_timeout(cmd, limit).with_context(|| format!("{what}: no answer"))?;
    let error = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{what}: {}", error.trim());
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `curl` for an address that starts like `url`.
pub(crate) fn curl(url: &str) -> Command {
    let mut cmd = tool("curl");
    cmd.args(["-fsS", "--connect-timeout", "10"]);
    if url.starts_with("https:") {
        // Nobody on the way may redirect it to an open connection.
        cmd.args(["--proto", "=https"]);
    }
    cmd
}

impl Releases {
    pub fn at(url: &str) -> Releases {
        Releases { url: url.into() }
    }

    /// The version of the latest release; none when nothing was released yet.
    pub fn latest(&self) -> anyhow::Result<Option<Version>> {
        // The page redirects to the tag, and first to a new address if the
        // repository moved. Unlike the API it has no hourly limit.
        let mut cmd = curl(&self.url);
        cmd.args([
            "-L",
            "-I",
            "-o",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        ])
        .args(["-w", "%{url_effective}"])
        .arg(format!("{}/latest", self.url));
        let to = run(&mut cmd, Duration::from_secs(30), "looking for a release")?;
        Ok(to
            .rsplit_once("/tag/")
            .and_then(|(_, tag)| Version::parse(tag)))
    }

    fn download(&self, version: Version, name: &str, to: &Path) -> anyhow::Result<()> {
        let mut cmd = curl(&self.url);
        cmd.args(["-L", "--retry", "2", "-o"])
            .arg(to)
            .arg(format!("{}/download/v{version}/{name}", self.url));
        run(&mut cmd, Duration::from_secs(300), name).map(drop)
    }

    /// Put `version` in the place of the program at `exe`. Until the last step,
    /// a rename, the old one stays as it is.
    pub fn install(&self, version: Version, exe: &Path) -> anyhow::Result<()> {
        let dir = exe.parent().context("the program has no directory")?;
        // On the same disk as the program, for the rename.
        let work = dir.join(format!(".ghostsweep-update-{}", std::process::id()));
        std::fs::create_dir(&work).with_context(|| format!("{}", dir.display()))?;
        let done = self
            .unpack(version, &work)
            .and_then(|new| Ok(replace(&new, exe)?));
        remove(&work);
        done
    }

    /// Download, check and try the program; returns where it is.
    fn unpack(&self, version: Version, work: &Path) -> anyhow::Result<PathBuf> {
        let archive = archive_name()?;
        let (file, sums) = (work.join(&archive), work.join("SHA256SUMS"));
        self.download(version, &archive, &file)?;
        self.download(version, "SHA256SUMS", &sums)?;
        let sums = std::fs::read_to_string(sums)?;
        let want = sums.lines().find_map(|line| {
            let (sum, name) = line.split_once(char::is_whitespace)?;
            (name.trim().trim_start_matches('*') == archive).then_some(sum)
        });
        let got = crate::trust::sha256(&std::fs::read(&file)?);
        ensure!(
            want.is_some_and(|w| w.eq_ignore_ascii_case(&got)),
            "the checksum of {archive} is wrong"
        );
        let mut tar = tool("tar");
        tar.arg("-xf").arg(&file).arg("-C").arg(work);
        run(&mut tar, Duration::from_secs(60), "unpacking")?;
        let new = work.join("ghostsweep").join(EXE);
        let says = run(
            Command::new(&new).arg("--version"),
            Duration::from_secs(30),
            "the new program",
        )?;
        ensure!(
            says == format!("ghostsweep {version}"),
            "the new program calls itself {says:?}, not {version}"
        );
        Ok(new)
    }
}

fn archive_name() -> anyhow::Result<String> {
    let system = match std::env::consts::OS {
        "macos" => "apple-darwin.tar.gz",
        "linux" => "unknown-linux-musl.tar.gz",
        "windows" => "pc-windows-msvc.zip",
        other => bail!("there are no releases for {other}"),
    };
    Ok(format!("ghostsweep-{}-{system}", std::env::consts::ARCH))
}

/// Windows does not delete or replace a program that runs, but renames it.
fn old(exe: &Path) -> PathBuf {
    exe.with_file_name("ghostsweep.old.exe")
}

fn replace(new: &Path, exe: &Path) -> std::io::Result<()> {
    if !cfg!(windows) {
        return std::fs::rename(new, exe);
    }
    let old = old(exe);
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old)?;
    std::fs::rename(new, exe).inspect_err(|_| {
        let _ = std::fs::rename(&old, exe);
    })?;
    let _ = std::fs::remove_file(&old);
    Ok(())
}

/// Windows holds a program for a moment after it ran.
fn remove(dir: &Path) {
    for _ in 0..20 {
        if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The program at `exe`, if it is a copy that this program may replace; else
/// who updates it.
pub fn own_copy(exe: &Path) -> Result<PathBuf, &'static str> {
    let exe = crate::os::canonical(exe);
    let within = |name: &str| exe.components().any(|c| c.as_os_str() == name);
    let cargo = |dir: &Path| dir.join(".crates.toml").exists();
    if within("target") {
        Err("this is a build output")
    } else if within("Cellar") {
        Err("Homebrew installed it: brew upgrade ghostsweep")
    } else if exe.starts_with("/nix") {
        Err("Nix installed it")
    } else if exe.ancestors().nth(2).is_some_and(cargo) {
        Err("cargo installed it: run the same cargo install again")
    } else {
        Ok(exe)
    }
}

/// Whether the timer looks for a release now. `stamp` has the time of the last look.
fn is_due(stamp: &Path, now: u64) -> bool {
    let last = std::fs::read_to_string(stamp).ok();
    let last: Option<u64> = last.and_then(|t| t.trim().parse().ok());
    last.is_none_or(|t| now.saturating_sub(t) >= EVERY || t > now)
}

/// Once a day, install a release newer than `current` in the place of `exe`.
/// Returns its version.
pub fn daily(
    releases: &Releases,
    current: Version,
    exe: &Path,
    stamp: &Path,
    now: u64,
) -> anyhow::Result<Option<Version>> {
    let Ok(exe) = own_copy(exe) else {
        return Ok(None);
    };
    if cfg!(windows) {
        let _ = std::fs::remove_file(old(&exe));
    }
    if !is_due(stamp, now) {
        return Ok(None);
    }
    let latest = releases.latest()?;
    // Only after an answer: without a network the next pass asks again. But a
    // release that does not install is not downloaded every 15 minutes.
    crate::config::replace_file(stamp, &now.to_string())?;
    match latest.filter(|v| *v > current) {
        None => Ok(None),
        Some(version) => releases.install(version, &exe).map(|()| Some(version)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_compared_by_number() {
        let v = |t| Version::parse(t);
        assert!(v("v0.10.0") > v("0.9.9") && v("1.0.0") > v("0.99.0"));
        for no in [
            "",
            "v1.2",
            "1.2.3.4",
            "1.2.3-beta",
            "1.2.+3",
            "1..3",
            "vv1.2.3",
        ] {
            assert_eq!(v(no), None, "{no}");
        }
        assert_eq!(v("v1.2.3").unwrap().to_string(), "1.2.3");
    }

    #[test]
    fn what_a_package_manager_installed_is_left_to_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(EXE);
        std::fs::write(&exe, "").unwrap();
        assert!(own_copy(&exe).is_ok());
        std::fs::write(dir.path().join(".crates.toml"), "").unwrap();
        assert!(own_copy(&exe).is_err());
        for path in [
            "/opt/homebrew/Cellar/ghostsweep/1/bin/x",
            "/w/target/debug/x",
        ] {
            assert!(own_copy(Path::new(path)).is_err(), "{path}");
        }
    }
}
