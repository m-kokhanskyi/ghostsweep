//! Deleted build output, kept for a while so that a person can bring it back
//! (SPEC §4.7).
//!
//! It goes to the trash of the system, where a person looks for it. A directory
//! is moved, never copied, so it stays on its disk: where the system's trash is
//! on another one or missing, it goes to `trash/` next to the log or to
//! [`BESIDE`] next to the worktree. `trash/<id>.json` says what it was.

use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::os::{format_duration, home_dir, output_with_timeout};
use crate::text::format_bytes;

/// The trash of worktrees on another disk than the other two.
pub const BESIDE: &str = ".ghostsweep-trash";

/// How long a pass leaves alone what a person brought back.
pub const RESTORED_FOR: Duration = Duration::from_secs(3 * 86_400);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// What `restore` calls it.
    pub id: u64,
    /// Where it was.
    pub path: PathBuf,
    pub worktree: PathBuf,
    /// Where it is.
    pub stored: PathBuf,
    pub bytes: u64,
    /// Unix seconds.
    pub moved: u64,
    /// The session it belonged to.
    #[serde(default)]
    pub owner: String,
    /// When a person brought it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored: Option<u64>,
}

impl Item {
    /// The name of its directory in a trash of our own.
    fn dir_name(&self) -> String {
        format!("{}-{}", self.id, self.moved)
    }

    /// Its name in the trash of the system. People see it on macOS; Linux and
    /// Windows show the name from [`Item::info`].
    fn name_in_bin(&self) -> String {
        if cfg!(windows) {
            const DIGITS: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
            let mut n = self.moved.wrapping_mul(1009).wrapping_add(self.id);
            let mut name = String::from("$R");
            for _ in 0..6 {
                name.push(DIGITS[(n % 36) as usize].into());
                n /= 36;
            }
            return name;
        }
        let part = |p: &Path| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.chars().take(40).collect::<String>()
        };
        let (worktree, name) = (part(&self.worktree), part(&self.path));
        format!("{worktree} {name} {}", self.dir_name())
    }

    /// The file from which the trash of Linux or Windows knows where this was.
    fn info(&self) -> Option<PathBuf> {
        let name = self.stored.file_name()?.to_str()?;
        let home = self.stored.parent()?;
        if home.ends_with("Trash/files") {
            return Some(
                home.with_file_name("info")
                    .join(format!("{name}.trashinfo")),
            );
        }
        let rest = name.strip_prefix("$R").filter(|_| cfg!(windows))?;
        Some(home.join(format!("$I{rest}")))
    }

    fn info_body(&self) -> Vec<u8> {
        if cfg!(windows) {
            windows_info(&self.path, self.bytes, self.moved)
        } else {
            linux_info(&self.path, self.moved)
        }
    }

    /// A person took it out of the system's trash without this program.
    fn was_taken_out(&self) -> bool {
        !self.stored.exists() && self.path.exists()
    }

    /// Until it is deleted for good.
    pub fn time_left(&self, keep: Duration) -> Duration {
        keep.saturating_sub(self.age())
    }

    fn age(&self) -> Duration {
        Duration::from_secs(now().saturating_sub(self.moved))
    }

    /// `3  1.2 GB  /repo/wt/target  · 5h ago, kept for 19h more`.
    pub fn line(&self, keep: Duration) -> String {
        format!(
            "{:>4}  {:>8}  {}  · {} ago, kept for {} more",
            self.id,
            format_bytes(self.bytes),
            self.path.display(),
            format_duration(self.age()),
            format_duration(self.time_left(keep)),
        )
    }
}

pub struct Trash {
    dir: PathBuf,
    /// The system's, for a directory at the given path. Tests have their own.
    bin: fn(&Path) -> Option<PathBuf>,
}

/// What [`Trash::purge`] did.
#[derive(Debug, Default)]
pub struct Purged {
    pub bytes: u64,
    pub items: usize,
    pub problems: Vec<String>,
}

impl Trash {
    /// The trash that belongs to the log at `log`.
    pub fn of_log(log: &Path) -> Trash {
        Trash {
            dir: log.with_file_name("trash"),
            bin: system_bin,
        }
    }

    pub fn with_bin(self, bin: fn(&Path) -> Option<PathBuf>) -> Trash {
        Trash { bin, ..self }
    }

    fn record(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn save(&self, item: &Item) -> Result<(), String> {
        let body = serde_json::to_string(item).map_err(|e| e.to_string())?;
        crate::config::replace_file(&self.record(item.id), &body).map_err(|e| e.to_string())
    }

    fn records(&self) -> Vec<Item> {
        let mut items: Vec<Item> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let id: u64 = e
                    .file_name()
                    .to_str()?
                    .strip_suffix(".json")?
                    .parse()
                    .ok()?;
                let item: Item =
                    serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok()?;
                (item.id == id && self.is_own(&item)).then_some(item)
            })
            .collect();
        items.sort_by_key(|i| i.id);
        items
    }

    /// `stored` is a place that [`Trash::put`] chooses. A damaged record must
    /// not lead a deletion anywhere else.
    fn is_own(&self, item: &Item) -> bool {
        let (Some(home), Some(name)) = (item.stored.parent(), item.stored.file_name()) else {
            return false;
        };
        let named = |dir: &Path, n: &str| dir.file_name().is_some_and(|d| d == n);
        let is_bin = named(home, ".Trash")
            || home.ends_with("Trash/files")
            || home.parent().is_some_and(|p| named(p, "$Recycle.Bin"));
        let expected = match is_bin {
            true => item.name_in_bin(),
            false => item.dir_name(),
        };
        name == expected.as_str()
            && (is_bin || home == self.dir || named(home, BESIDE))
            && !item.stored.components().any(|c| c == Component::ParentDir)
    }

    /// What can be brought back, the oldest first.
    pub fn items(&self) -> Vec<Item> {
        let mut items = self.records();
        items.retain(|i| i.restored.is_none() && i.stored.is_dir());
        items
    }

    /// What a person brought back lately: the next pass must not take it again.
    pub fn restored(&self) -> Vec<PathBuf> {
        let recent = |t: u64| now().saturating_sub(t) < RESTORED_FOR.as_secs();
        self.records()
            .into_iter()
            .filter(|i| i.restored.is_some_and(recent) || recent(i.moved) && i.was_taken_out())
            .map(|i| i.path)
            .collect()
    }

    /// Move `path` here. Call it only with [`crate::log::PassLock`] held.
    pub fn put(
        &self,
        worktree: &Path,
        path: &Path,
        bytes: u64,
        owner: &str,
    ) -> Result<Item, String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let mut item = Item {
            id: self.records().last().map_or(1, |i| i.id + 1),
            path: path.into(),
            worktree: worktree.into(),
            stored: PathBuf::new(),
            bytes,
            moved: now(),
            owner: owner.into(),
            restored: None,
        };
        while self.record(item.id).exists() {
            item.id += 1; // one that could not be read
        }
        let places = [
            (self.bin)(path).map(|home| home.join(item.name_in_bin())),
            Some(self.dir.join(item.dir_name())),
            worktree
                .parent()
                .map(|p| p.join(BESIDE).join(item.dir_name())),
        ];
        let mut problem =
            "no place for the trash on its disk; `trash_for = \"0h\"` deletes at once".to_string();
        for stored in places.into_iter().flatten() {
            item.stored = stored;
            // Before the move: what is not on record would stay for ever.
            self.save(&item)?;
            match move_in(&item) {
                Ok(()) => return Ok(item),
                Err(e) => {
                    let _ = std::fs::remove_file(self.record(item.id));
                    if e.kind() != std::io::ErrorKind::CrossesDevices {
                        problem = e.to_string();
                    }
                }
            }
        }
        Err(problem)
    }

    /// Bring `item` back to where it was.
    pub fn restore(&self, item: &Item) -> Result<(), String> {
        let stored = item.stored.display();
        if item.path.symlink_metadata().is_ok() {
            return Err(format!(
                "{} exists again; the old one is {stored}",
                item.path.display()
            ));
        }
        if !item.worktree.is_dir() {
            return Err(format!(
                "its worktree {} is gone; the directory is {stored}",
                item.worktree.display()
            ));
        }
        if let Some(parent) = item.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // On record first: a pass that runs next must know.
        let back = Item {
            restored: Some(now()),
            ..item.clone()
        };
        self.save(&back)?;
        if let Err(e) = std::fs::rename(&item.stored, &item.path) {
            let _ = self.save(item);
            return Err(e.to_string());
        }
        if let Some(info) = item.info() {
            let _ = std::fs::remove_file(info);
        }
        Ok(())
    }

    /// Delete for good what is here for longer than `keep`, and the oldest of
    /// the rest while all of it takes more than `limit` bytes.
    pub fn purge(&self, keep: Duration, limit: u64) -> Purged {
        let mut done = Purged::default();
        let items = self.items();
        let mut held: u64 = items.iter().map(|i| i.bytes).sum();
        // One that alone is over the limit would be gone right after it was put there.
        let newest = items.last().map(|i| i.id).filter(|_| limit > 0);
        for item in self.records() {
            let since = |t: u64| Duration::from_secs(now().saturating_sub(t));
            let over = match item.restored {
                Some(t) => since(t) >= RESTORED_FOR,
                None if item.was_taken_out() => since(item.moved) >= RESTORED_FOR,
                None => {
                    since(item.moved) >= keep
                        || (held > limit && newest != Some(item.id))
                        || !item.stored.exists()
                }
            };
            if !over {
                continue;
            }
            if item.restored.is_none() && item.stored.is_dir() {
                if let Err(e) = std::fs::remove_dir_all(&item.stored) {
                    done.problems
                        .push(format!("{}: {e}", item.stored.display()));
                    continue;
                }
                held = held.saturating_sub(item.bytes);
                done.items += 1;
                done.bytes += item.bytes;
            }
            if let Some(info) = item.info() {
                let _ = std::fs::remove_file(info);
            }
            let _ = std::fs::remove_file(self.record(item.id));
            // The one beside a worktree goes with its last item.
            if let Some(home) = item.stored.parent().filter(|h| h.ends_with(BESIDE)) {
                let only_gitignore = std::fs::read_dir(home)
                    .is_ok_and(|mut d| d.all(|e| e.is_ok_and(|e| e.file_name() == ".gitignore")));
                if only_gitignore {
                    let _ = std::fs::remove_file(home.join(".gitignore"));
                    let _ = std::fs::remove_dir(home);
                }
            }
        }
        done
    }
}

fn move_in(item: &Item) -> std::io::Result<()> {
    let home = item.stored.parent().expect("a place in a directory");
    if home.ends_with(BESIDE) {
        std::fs::create_dir_all(home)?;
        // It may be inside a repository.
        std::fs::write(home.join(".gitignore"), "*\n")?;
    }
    if item.stored.symlink_metadata().is_ok() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    let info = item.info();
    if let Some(info) = &info {
        use std::io::Write;
        std::fs::File::create_new(info)?.write_all(&item.info_body())?;
    }
    std::fs::rename(&item.path, &item.stored).inspect_err(|_| {
        if let Some(info) = &info {
            let _ = std::fs::remove_file(info);
        }
    })
}

/// The directory of the system's trash that takes what is at `path`. A rename
/// from another disk fails, and then the next place is tried.
fn system_bin(path: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        // One on each drive, with a directory for each user that Explorer makes.
        let drive = path.ancestors().last()?;
        return Some(drive.join("$Recycle.Bin").join(user_sid()?)).filter(|d| d.is_dir());
    }
    if cfg!(target_os = "macos") {
        // A program may move things in and handle what it put there, but not look around.
        return Some(home_dir()?.join(".Trash")).filter(|d| d.is_dir());
    }
    // https://specifications.freedesktop.org/trash-spec
    let trash = crate::config::xdg_dir("XDG_DATA_HOME", ".local/share")?.join("Trash");
    for dir in ["files", "info"] {
        std::fs::create_dir_all(trash.join(dir)).ok()?;
    }
    Some(trash.join("files"))
}

/// `"pc\\user","S-1-5-21-…"`
fn user_sid() -> Option<&'static str> {
    static SID: OnceLock<Option<String>> = OnceLock::new();
    SID.get_or_init(|| {
        let mut cmd = std::process::Command::new("whoami");
        cmd.args(["/user", "/fo", "csv", "/nh"]);
        let out = output_with_timeout(&mut cmd, Duration::from_secs(10))?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let sid = text
            .trim()
            .rsplit(',')
            .next()?
            .trim_matches('"')
            .to_string();
        sid.starts_with("S-1-").then_some(sid)
    })
    .as_deref()
}

fn linux_info(path: &Path, moved: u64) -> Vec<u8> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"/-_.~".contains(&b);
    let path: String = path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|&b| match plain(b) {
            true => char::from(b).to_string(),
            false => format!("%{b:02X}"),
        })
        .collect();
    let when = crate::log::local_time(moved).format("%Y-%m-%dT%H:%M:%S");
    format!("[Trash Info]\nPath={path}\nDeletionDate={when}\n").into_bytes()
}

/// `$I…` of Windows 10 and later: version, size, time in 100 ns since 1601,
/// length of the path, the path in UTF-16.
fn windows_info(path: &Path, bytes: u64, moved: u64) -> Vec<u8> {
    let name: Vec<u16> = path.to_string_lossy().encode_utf16().chain([0]).collect();
    let time = (moved + 11_644_473_600) * 10_000_000;
    let mut body = Vec::new();
    for number in [2, bytes, time] {
        body.extend(number.to_le_bytes());
    }
    body.extend((name.len() as u32).to_le_bytes());
    body.extend(name.iter().flat_map(|u| u.to_le_bytes()));
    body
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_systems_trash_is_told_where_a_directory_was() {
        let text = String::from_utf8(linux_info(Path::new("/p/a b/é%"), 0)).unwrap();
        assert!(text.starts_with("[Trash Info]\nPath=/p/a%20b/%C3%A9%25\nDeletionDate=19"));

        let body = windows_info(Path::new(r"C:\x"), 7, 1);
        assert_eq!(body[..16], [2, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(body[16..24], 116_444_736_010_000_000u64.to_le_bytes());
        assert_eq!(
            body[24..],
            [5, 0, 0, 0, b'C', 0, b':', 0, b'\\', 0, b'x', 0, 0, 0]
        );
    }
}
