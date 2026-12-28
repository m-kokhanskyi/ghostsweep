//! Small OS and formatting helpers shared by every module.

use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// `path` as the OS spells it: symlinks resolved, also when its last parts no
/// longer exist. Paths from Claude's records, the config and git are compared
/// with each other, and one directory can be written in several ways.
pub fn canonical(path: &Path) -> PathBuf {
    for existing in path.ancestors() {
        let Ok(real) = existing.canonicalize() else {
            continue;
        };
        let rest = path.strip_prefix(existing).expect("an ancestor");
        let real = names_on_disk(plain_spelling(real));
        // Joining an empty rest would add a trailing separator.
        return match rest.as_os_str().is_empty() {
            true => real,
            false => real.join(rest),
        };
    }
    path.to_path_buf()
}

/// Windows spells canonical paths `\\?\C:\x`; process and session dirs come without the prefix.
/// macOS shows the data volume both at `/` and at `/System/Volumes/Data`.
fn plain_spelling(path: PathBuf) -> PathBuf {
    if cfg!(target_os = "macos")
        && let Ok(rest) = path.strip_prefix("/System/Volumes/Data")
    {
        let short = Path::new("/").join(rest);
        if !rest.as_os_str().is_empty() && short.exists() {
            return short;
        }
    }
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(plain) if plain.as_bytes().get(1) == Some(&b':') => PathBuf::from(plain),
        _ => path,
    }
}

/// macOS opens a name with an accented letter in either of its Unicode
/// spellings, and resolving a path does not tell which one the disk has.
#[cfg(target_os = "macos")]
fn names_on_disk(path: PathBuf) -> PathBuf {
    use std::os::unix::fs::{DirEntryExt, MetadataExt};
    if path.as_os_str().is_ascii() {
        return path;
    }
    let mut out = PathBuf::new();
    for name in path.iter() {
        let given = out.join(name);
        let stored = || {
            let ino = std::fs::symlink_metadata(&given).ok()?.ino();
            let entries: Vec<_> = std::fs::read_dir(&out).ok()?.flatten().collect();
            let same = entries.iter().find(|e| e.ino() == ino)?;
            let as_given = entries.iter().any(|e| e.file_name() == name);
            (!as_given).then(|| same.path())
        };
        let stored = if name.is_ascii() { None } else { stored() };
        out = stored.unwrap_or(given);
    }
    out
}

#[cfg(not(target_os = "macos"))]
fn names_on_disk(path: PathBuf) -> PathBuf {
    path
}

/// The last `max` bytes of a file, or all of a shorter one.
pub fn read_tail(path: &std::path::Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(max)))?;
    let mut out = Vec::new();
    f.read_to_end(&mut out)?;
    Ok(out)
}

/// `90s`, `15m`, `24h`, `3d`.
pub fn parse_duration(s: &str) -> anyhow::Result<Duration> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: u64 = num
        .parse()
        .map_err(|_| anyhow::anyhow!("bad duration {s:?}"))?;
    let unit_secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => anyhow::bail!("bad duration {s:?}: use s, m, h or d"),
    };
    // A wrapped product would turn a very long threshold into a short one.
    n.checked_mul(unit_secs)
        .map(Duration::from_secs)
        .ok_or_else(|| anyhow::anyhow!("bad duration {s:?}: too long"))
}

/// `90061s` → `1d1h`, `5400s` → `1h30m`, `59s` → `59s`.
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    let (days, hours, mins) = (s / 86_400, s % 86_400 / 3600, s % 3600 / 60);
    match (days, hours, mins) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h{m}m"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d{h}h"),
    }
}

/// Start `cmd` without the inherited variables whose name begins with `prefix`,
/// except `keep`.
pub fn drop_inherited(cmd: &mut std::process::Command, prefix: &str, keep: &[&str]) {
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase(); // Windows ignores case
        if upper.starts_with(prefix) && !keep.contains(&upper.as_str()) {
            cmd.env_remove(name);
        }
    }
}

/// Delete `dir` with all that is in it, also from directories that their maker
/// left without write permission, as the module cache of Go.
pub fn remove_tree(dir: &Path) -> std::io::Result<()> {
    let result = std::fs::remove_dir_all(dir);
    #[cfg(unix)]
    if let Err(e) = &result
        && e.kind() == std::io::ErrorKind::PermissionDenied
    {
        use std::os::unix::fs::PermissionsExt;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if let Ok(about) = dir.symlink_metadata() {
                let mode = about.permissions().mode() | 0o700;
                let _ = std::fs::set_permissions(&dir, PermissionsExt::from_mode(mode));
            }
            let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
            let dirs = entries.filter(|e| e.file_type().is_ok_and(|t| t.is_dir()));
            stack.extend(dirs.map(|e| e.path()));
        }
        return std::fs::remove_dir_all(dir);
    }
    result
}

/// Run `cmd` and collect its output, or kill it and give `None` after `timeout`.
/// For external tools (adb, docker, git) that can hang on a wedged daemon or device.
/// Output is drained while waiting, so a large output cannot block the command.
pub fn output_with_timeout(
    cmd: &mut std::process::Command,
    timeout: Duration,
) -> Option<std::process::Output> {
    output_with_input(cmd, Vec::new(), timeout)
}

/// [`output_with_timeout`] for a command that reads `input` from its stdin.
pub fn output_with_input(
    cmd: &mut std::process::Command,
    input: Vec<u8>,
    timeout: Duration,
) -> Option<std::process::Output> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex, mpsc};
    /// How long to wait for the pipes to close once the command has exited.
    /// A descendant that inherited them (adb's server, a daemon) may hold them
    /// open forever; whatever was read by then is the output.
    const DRAIN_GRACE: Duration = Duration::from_secs(2);
    let stdin = match input.is_empty() {
        true => Stdio::null(),
        false => Stdio::piped(),
    };
    let mut child = cmd
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    // From a thread of its own: a command that answers while it reads would
    // block on a full output pipe, and this one on a full input pipe.
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let drain = |r: Option<Box<dyn Read + Send>>| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let (sink, done) = (Arc::clone(&buf), done_tx.clone());
        std::thread::spawn(move || {
            if let Some(mut r) = r {
                let mut chunk = [0u8; 8192];
                while let Ok(n @ 1..) = r.read(&mut chunk) {
                    sink.lock()
                        .expect("not poisoned")
                        .extend_from_slice(&chunk[..n]);
                }
            }
            let _ = done.send(());
        });
        buf
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    );
    drop(done_tx);
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            // Most commands (git) finish in a few ms and a pass runs hundreds:
            // poll fast at first, then back off.
            Ok(None) if started.elapsed() < timeout => std::thread::sleep(
                (started.elapsed() / 4).clamp(Duration::from_millis(1), Duration::from_millis(50)),
            ),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let deadline = std::time::Instant::now() + DRAIN_GRACE;
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            break;
        }
    }
    let take = |b: &Arc<Mutex<Vec<u8>>>| std::mem::take(&mut *b.lock().expect("not poisoned"));
    Some(std::process::Output {
        status,
        stdout: take(&stdout),
        stderr: take(&stderr),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn a_background_child_holding_the_pipe_does_not_hang_the_caller() {
        // Like adb waking its server: the command exits, a descendant keeps stdout open.
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 30 & echo hi"]);
        let started = std::time::Instant::now();

        let out = output_with_timeout(&mut cmd, Duration::from_secs(20)).expect("finished");

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    }

    #[test]
    #[cfg(unix)]
    fn a_command_past_its_time_limit_is_killed() {
        let start = std::time::Instant::now();
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        assert!(output_with_timeout(&mut cmd, Duration::from_millis(300)).is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
        let mut echo = std::process::Command::new("echo");
        echo.arg("hi");
        let out = output_with_timeout(&mut echo, Duration::from_secs(5)).unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n");
        // More output than a pipe buffer holds.
        let mut big = std::process::Command::new("sh");
        big.args(["-c", "head -c 1000000 /dev/zero"]);
        let out =
            output_with_timeout(&mut big, Duration::from_secs(5)).expect("not blocked on the pipe");
        assert_eq!(out.stdout.len(), 1_000_000);
    }

    #[test]
    #[cfg(unix)]
    fn a_large_input_blocks_neither_side_nor_outlasts_the_limit() {
        use std::process::Command;
        let input = vec![b'x'; 1_000_000];
        // It answers while it reads.
        let out = output_with_input(
            &mut Command::new("cat"),
            input.clone(),
            Duration::from_secs(10),
        );
        assert_eq!(out.expect("not blocked on a pipe").stdout, input);
        // It never reads.
        let start = std::time::Instant::now();
        let mut deaf = Command::new("sleep");
        let out = output_with_input(deaf.arg("30"), input, Duration::from_millis(300));
        assert!(out.is_none() && start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_duration("3d").unwrap(), Duration::from_secs(259_200));
        assert!(parse_duration("3w").is_err());
        assert!(parse_duration("h").is_err());
        // Wraps to 16h59m when multiplied without a check.
        assert!(parse_duration("213503982334602d").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn a_path_through_a_symlink_is_resolved_even_when_its_end_is_gone() {
        let dir = tempfile::TempDir::new().unwrap();
        let real = dir.path().canonicalize().unwrap().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(canonical(&link), real);
        assert_eq!(canonical(&link.join("gone/deep")), real.join("gone/deep"));
        assert_eq!(canonical(Path::new("relative")), Path::new("relative"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_data_volume_is_spelled_as_everyone_spells_it() {
        let long = Path::new("/System/Volumes/Data/Users");
        assert_eq!(canonical(long), Path::new("/Users"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn accented_names_are_spelled_as_on_disk() {
        let dir = tempfile::TempDir::new().unwrap();
        let top = dir.path().canonicalize().unwrap();
        for (disk, other) in [("\u{e9}", "e\u{301}"), ("\u{438}\u{306}", "\u{439}")] {
            std::fs::create_dir_all(top.join(disk).join("sub")).unwrap();
            let expected = top.join(disk).join("sub");
            assert_eq!(canonical(&top.join(other).join("sub")), expected);
            assert_eq!(canonical(&expected), expected);
        }
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(Duration::from_secs(90_061)), "1d1h");
        assert_eq!(format_duration(Duration::from_secs(5_400)), "1h30m");
        assert_eq!(format_duration(Duration::from_secs(59)), "59s");
    }
}
