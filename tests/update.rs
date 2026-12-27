//! Updates from a server on this computer that answers like GitHub.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use ghostsweep::update::{Releases, Version, daily};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ghostsweep");
const NOW: u64 = 1_800_000_000;
const DAY: u64 = 86_400;

struct Place {
    dir: TempDir,
    /// What was asked for.
    seen: Arc<Mutex<Vec<String>>>,
    url: String,
    exe: PathBuf,
}

fn archive() -> String {
    let system = match std::env::consts::OS {
        "macos" => "apple-darwin.tar.gz",
        "windows" => "pc-windows-msvc.zip",
        _ => "unknown-linux-musl.tar.gz",
    };
    format!("ghostsweep-{}-{system}", std::env::consts::ARCH)
}

/// A release of the program under test, called `tag`, and an older copy.
fn place(tag: &'static str) -> Place {
    let dir = TempDir::new().unwrap();
    let release = dir.path().join("release");
    fs::create_dir_all(release.join("ghostsweep")).unwrap();
    let name = if cfg!(windows) {
        "ghostsweep.exe"
    } else {
        "ghostsweep"
    };
    fs::copy(BIN, release.join("ghostsweep").join(name)).unwrap();
    let tar = match std::env::var("SystemRoot") {
        Ok(root) => format!("{root}\\System32\\tar.exe"),
        Err(_) => "tar".into(),
    };
    let kind = if cfg!(windows) { "-acf" } else { "-czf" };
    let made = Command::new(tar)
        .current_dir(&release)
        .args([kind, &archive(), "ghostsweep"])
        .status();
    assert!(made.unwrap().success());
    let sum = sha256(&release.join(archive()));
    fs::write(
        release.join("SHA256SUMS"),
        format!("{}  other.zip\n{sum}  {}\n", "0".repeat(64), archive()),
    )
    .unwrap();

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/releases", server.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (log, base) = (Arc::clone(&seen), url.clone());
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let first = lines.next().unwrap().unwrap();
            while lines.next().is_some_and(|l| !l.unwrap().is_empty()) {}
            let path = first.split(' ').nth(1).unwrap().to_string();
            log.lock().unwrap().push(path.clone());
            let file = path.strip_prefix(&format!("/releases/download/{tag}/"));
            let body = file.and_then(|f| fs::read(release.join(f)).ok());
            let head = match (&body, path.as_str()) {
                (Some(b), _) => format!("200 OK\r\nContent-Length: {}", b.len()),
                (None, "/releases/latest") => {
                    format!("302 Found\r\nLocation: {base}/tag/{tag}\r\nContent-Length: 0")
                }
                // Such as after a rename of the repository.
                (None, "/moved/latest") => {
                    format!("301 Moved\r\nLocation: {base}/latest\r\nContent-Length: 0")
                }
                (None, p) if p.ends_with(&format!("/tag/{tag}")) => {
                    "200 OK\r\nContent-Length: 0".into()
                }
                _ => "404 Not Found\r\nContent-Length: 0".into(),
            };
            let _ = write!(stream, "HTTP/1.1 {head}\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(&body.unwrap_or_default());
        }
    });

    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let exe = bin.join(name);
    fs::copy(BIN, &exe).unwrap();
    // Not the same bytes as the release, but it still runs.
    let mut old = fs::OpenOptions::new().append(true).open(&exe).unwrap();
    old.write_all(b"old").unwrap();
    Place {
        dir,
        seen,
        url,
        exe,
    }
}

fn sha256(file: &Path) -> String {
    use sha2::{Digest, Sha256};
    let sum = Sha256::digest(fs::read(file).unwrap());
    sum.iter().map(|b| format!("{b:02x}")).collect()
}

impl Place {
    fn daily(&self, current: &str, now: u64) -> anyhow::Result<Option<Version>> {
        let current = Version::parse(current).unwrap();
        let stamp = self.dir.path().join("state/update-checked");
        daily(&Releases::at(&self.url), current, &self.exe, &stamp, now)
    }

    fn is_new(&self) -> bool {
        fs::read(&self.exe).unwrap() == fs::read(BIN).unwrap()
    }

    /// Nothing but the program is left in its directory.
    fn is_clean(&self) -> bool {
        fs::read_dir(self.exe.parent().unwrap()).unwrap().count() == 1
    }

    fn asked(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

/// The release under test has the version of Cargo.toml.
const TAG: &str = concat!("v", env!("CARGO_PKG_VERSION"));

#[test]
fn a_newer_release_replaces_the_program_once_a_day() {
    let p = place(TAG);
    assert_eq!(p.daily("0.0.1", NOW).unwrap(), Version::parse(TAG));
    assert!(p.is_new() && p.is_clean());
    let says = Command::new(&p.exe).arg("--version").output().unwrap();
    assert!(says.status.success());

    let asked = p.asked();
    assert_eq!(p.daily("0.0.1", NOW + DAY - 1).unwrap(), None);
    assert_eq!(p.asked(), asked);
    assert!(p.daily("0.0.1", NOW + DAY).unwrap().is_some());
}

#[test]
fn a_program_that_runs_is_replaced_too() {
    let p = place(TAG);
    let mut running = Command::new(&p.exe)
        .args(["__sleep", "30"])
        .spawn()
        .unwrap();
    let done = p.daily("0.0.1", NOW);
    let still_runs = running.try_wait().unwrap().is_none();
    running.kill().unwrap();
    running.wait().unwrap();
    assert!(done.unwrap().is_some() && still_runs && p.is_new());
    // Windows could not delete the old one while it ran; the next pass does.
    p.daily("0.0.1", NOW + 1).unwrap();
    assert!(p.is_clean());
}

#[test]
fn the_same_or_an_older_release_changes_nothing() {
    let p = place(TAG);
    for current in [env!("CARGO_PKG_VERSION"), "99.0.0"] {
        fs::remove_dir_all(p.dir.path().join("state")).ok();
        assert_eq!(p.daily(current, NOW).unwrap(), None);
    }
    // The latest release and its page, each time.
    assert_eq!(p.asked(), 4);
    assert!(!p.is_new());
}

#[test]
fn a_damaged_or_wrong_release_is_refused_and_not_tried_again_the_same_day() {
    let damaged = place(TAG);
    let file = damaged.dir.path().join("release").join(archive());
    fs::OpenOptions::new()
        .append(true)
        .open(file)
        .unwrap()
        .write_all(b"x")
        .unwrap();
    // A release whose program says another version than its tag.
    let wrong = place("v98.0.0");
    for (p, why) in [(damaged, "checksum"), (wrong, "calls itself")] {
        let error = p.daily("0.0.1", NOW).unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
        assert!(!p.is_new() && p.is_clean());
        let asked = p.asked();
        assert_eq!(p.daily("0.0.1", NOW + 900).unwrap(), None);
        assert_eq!(p.asked(), asked);
    }
}

#[test]
fn a_repository_that_moved_is_followed() {
    let p = place(TAG);
    let moved = Releases::at(&p.url.replace("/releases", "/moved"));
    assert_eq!(moved.latest().unwrap(), Version::parse(TAG));
}

/// It may say `auto_update = false`. Without `--only-under`, so only with a
/// config that stops the pass before it looks at anything.
#[test]
fn a_config_that_cannot_be_read_updates_nothing() {
    let p = place(TAG);
    let home = p.dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = home.join("config.toml");
    fs::write(&config, "unknown = 1\n").unwrap();
    let out = Command::new(&p.exe)
        .args(["run", "--timer", "--no-docker", "--config"])
        .arg(&config)
        .envs([("HOME", &home), ("USERPROFILE", &home), ("APPDATA", &home)])
        .envs([("LOCALAPPDATA", &home), ("XDG_STATE_HOME", &home)])
        .env("GHOSTSWEEP_UPDATE_URL", &p.url)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(p.asked(), 0, "{out:?}");
}

#[test]
fn without_an_answer_the_next_pass_asks_again() {
    let mut p = place(TAG);
    let url = std::mem::replace(&mut p.url, "http://127.0.0.1:1/releases".into());
    assert!(p.daily("0.0.1", NOW).is_err());
    p.url = url;
    assert!(p.daily("0.0.1", NOW + 900).unwrap().is_some());
}
