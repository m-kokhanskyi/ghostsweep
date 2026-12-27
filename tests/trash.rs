use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ghostsweep::trash::{BESIDE, Item, Trash};
use tempfile::TempDir;

const DAY: Duration = Duration::from_secs(86_400);

struct Place {
    _dir: TempDir,
    state: PathBuf,
    wt: PathBuf,
    trash: Trash,
}

/// A worktree with `target/a/out` and an empty trash.
fn place() -> Place {
    let dir = TempDir::new().unwrap();
    let state = dir.path().join("state");
    let wt = dir.path().join("repo/wt");
    fs::create_dir_all(wt.join("target/a")).unwrap();
    fs::write(wt.join("target/a/out"), "built").unwrap();
    Place {
        // Never the real one of this computer.
        trash: Trash::of_log(&state.join("log.jsonl")).with_bin(|_| None),
        state,
        wt,
        _dir: dir,
    }
}

impl Place {
    fn put(&self, name: &str) -> Item {
        let path = self.wt.join(name);
        self.trash.put(&self.wt, &path, 5, "local_a").unwrap()
    }

    /// Change the record of `item`, as time or damage would.
    fn rewrite(&self, item: &Item) {
        let record = self.state.join(format!("trash/{}.json", item.id));
        fs::write(record, serde_json::to_string(item).unwrap()).unwrap();
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn what_is_put_away_comes_back_as_it_was() {
    let p = place();
    let item = p.put("target");
    assert!(!p.wt.join("target").exists());
    assert_eq!(p.trash.items(), std::slice::from_ref(&item));

    p.trash.restore(&item).unwrap();

    assert_eq!(read(&p.wt.join("target/a/out")), "built");
    assert!(p.trash.items().is_empty());
    assert_eq!(p.trash.restored(), [p.wt.join("target")]);
    // Not even an emptied trash takes away what is back.
    p.trash.purge(Duration::ZERO, u64::MAX);
    assert_eq!(read(&p.wt.join("target/a/out")), "built");
}

/// A trash of the system, faked beside the worktree as each system has it.
fn fake_bin(path: &Path) -> Option<PathBuf> {
    let root = path.ancestors().find(|d| d.ends_with("repo"))?;
    let bin = root.join(if cfg!(windows) {
        "$Recycle.Bin/S-1-5-21-1"
    } else if cfg!(target_os = "macos") {
        ".Trash"
    } else {
        "Trash/files"
    });
    fs::create_dir_all(&bin).unwrap();
    if bin.ends_with("Trash/files") {
        fs::create_dir_all(bin.with_file_name("info")).unwrap();
    }
    Some(bin)
}

#[test]
fn the_systems_trash_is_used_and_left_clean() {
    let mut p = place();
    p.trash = p.trash.with_bin(fake_bin);
    let bin = fake_bin(&p.wt).unwrap();
    let files = |dir: &Path| -> usize {
        let count = |d: &Path| fs::read_dir(d).map_or(0, |d| d.count());
        count(dir) + count(&dir.with_file_name("info"))
    };
    let expected = if cfg!(target_os = "macos") { 1 } else { 2 };

    let item = p.put("target");
    assert!(item.stored.starts_with(&bin), "{item:?}");
    assert_eq!(files(&bin), expected);
    p.trash.restore(&item).unwrap();
    assert_eq!(read(&p.wt.join("target/a/out")), "built");
    assert_eq!(files(&bin), 0);

    p.put("target");
    assert_eq!(p.trash.purge(DAY, u64::MAX).items, 0);
    assert_eq!(p.trash.purge(Duration::ZERO, u64::MAX).items, 1);
    assert_eq!(files(&bin), 0);
}

#[test]
fn what_a_person_took_out_of_the_systems_trash_is_not_taken_again() {
    let mut p = place();
    p.trash = p.trash.with_bin(fake_bin);
    let item = p.put("target");
    assert!(p.trash.restored().is_empty());

    fs::rename(&item.stored, &item.path).unwrap();

    assert_eq!(p.trash.restored(), std::slice::from_ref(&item.path));
    p.trash.purge(Duration::ZERO, u64::MAX);
    assert_eq!(p.trash.restored(), [item.path]);
    assert!(p.trash.items().is_empty());
}

#[test]
fn the_trash_is_emptied_only_of_what_is_old() {
    let p = place();
    fs::create_dir_all(p.wt.join("dist")).unwrap();
    let mut old = p.put("target");
    let new = p.put("dist");
    assert_ne!(old.id, new.id);
    // The name in the trash has the time in it.
    let stored = old.stored.clone();
    old.moved -= 25 * 3600;
    old.stored = stored.with_file_name(format!("{}-{}", old.id, old.moved));
    fs::rename(&stored, &old.stored).unwrap();
    p.rewrite(&old);

    let done = p.trash.purge(DAY, u64::MAX);

    assert_eq!((done.items, done.bytes), (1, 5));
    assert!(!old.stored.exists());
    assert_eq!(p.trash.items(), [new]);
}

#[test]
fn past_the_limit_the_oldest_goes_first() {
    let p = place();
    for name in ["dist", "build"] {
        fs::create_dir_all(p.wt.join(name)).unwrap();
    }
    p.put("target");
    let rest = [p.put("dist"), p.put("build")];

    assert_eq!(p.trash.purge(DAY, 15).items, 0);
    assert_eq!(p.trash.purge(DAY, 14).items, 1);
    assert_eq!(p.trash.items(), rest);
    // The newest can still be brought back, however big it is.
    assert_eq!(p.trash.purge(DAY, 4).items, 1);
    assert_eq!(p.trash.items(), rest[1..]);
    assert_eq!(p.trash.purge(DAY, 0).items, 1);
}

#[test]
fn nothing_is_overwritten_and_nothing_put_back_into_a_worktree_that_is_gone() {
    let p = place();
    let item = p.put("target");
    fs::create_dir_all(p.wt.join("target")).unwrap();
    fs::write(p.wt.join("target/new"), "newer").unwrap();
    let e = p.trash.restore(&item).unwrap_err();
    assert!(e.contains("exists again"), "{e}");
    assert_eq!(read(&p.wt.join("target/new")), "newer");

    fs::remove_dir_all(&p.wt).unwrap();
    let e = p.trash.restore(&item).unwrap_err();
    assert!(e.contains("is gone"), "{e}");
    assert_eq!(read(&item.stored.join("a/out")), "built");
}

#[test]
fn a_damaged_record_leads_no_deletion_outside_the_trash() {
    let p = place();
    let item = p.put("target");
    let precious = p.wt.join("src");
    fs::create_dir_all(&precious).unwrap();
    let name = item.stored.file_name().unwrap();
    for stored in [
        precious.clone(),
        p.wt.join(name),
        p.state.join("trash/x/..").join(name),
        p.wt.join(BESIDE).join("other"),
    ] {
        fs::create_dir_all(&stored).unwrap();
        p.rewrite(&Item {
            stored: stored.clone(),
            ..item.clone()
        });
        assert_eq!(p.trash.purge(Duration::ZERO, u64::MAX).items, 0);
        assert!(stored.exists(), "{}", stored.display());
    }
    fs::write(p.state.join("trash/9.json"), "not json").unwrap();
    assert!(p.trash.items().is_empty());
}

#[test]
fn a_directory_that_cannot_be_moved_stays_and_leaves_no_record() {
    let p = place();
    let missing = p.wt.join("missing");
    assert!(p.trash.put(&p.wt, &missing, 1, "").is_err());
    assert!(p.trash.items().is_empty());
    assert_eq!(fs::read_dir(p.state.join("trash")).unwrap().count(), 0);
}

/// With the real Recycle Bin, asked through the same interface as Explorer.
#[test]
#[cfg(windows)]
fn explorer_shows_where_a_directory_was() {
    let shell = |script: &str| {
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", script])
            .output()
            .unwrap();
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    };
    let mut p = place();
    // Windows makes the user's directory in the bin at the first use.
    let first = p.wt.join("first.txt");
    fs::write(&first, "x").unwrap();
    let made = shell(&format!(
        "Add-Type -AssemblyName Microsoft.VisualBasic; \
         [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile('{}', 'OnlyErrorDialogs', 'SendToRecycleBin')",
        first.display()
    ));
    p.trash = Trash::of_log(&p.state.join("log.jsonl"));

    let item = p.put("target");

    let bin = shell(
        "(New-Object -ComObject Shell.Application).Namespace(10).Items() | \
         % { $_.Path + '|' + $_.Name + '|' + $_.ExtendedProperty('System.Recycle.DeletedFrom') }",
    );
    println!("{made}\n{item:?}\n{bin}");
    assert!(item.stored.to_string_lossy().contains("$Recycle.Bin"));
    let stored = item.stored.to_string_lossy().to_lowercase();
    let line = bin.lines().find(|l| l.to_lowercase().starts_with(&stored));
    let line = line.expect("Explorer lists it");
    assert!(line.contains("|target|") && line.ends_with("wt"), "{line}");
    p.trash.restore(&item).unwrap();
    assert_eq!(read(&p.wt.join("target/a/out")), "built");
}

/// Linux has a second file system everywhere: the one in memory.
#[test]
#[cfg(target_os = "linux")]
fn a_worktree_on_another_disk_has_its_trash_beside_it() {
    use std::os::unix::fs::MetadataExt;
    let p = place();
    let Ok(other) = TempDir::new_in("/dev/shm") else {
        return;
    };
    fs::create_dir_all(&p.state).unwrap();
    let device = |d: &Path| fs::metadata(d).unwrap().dev();
    if device(other.path()) == device(&p.state) {
        return;
    }
    let wt = other.path().join("wt");
    let built = wt.join("target");
    fs::create_dir_all(&built).unwrap();
    fs::write(built.join("out"), "built").unwrap();
    let home = other.path().join(BESIDE);

    let item = p.trash.put(&wt, &built, 5, "").unwrap();
    assert_eq!(item.stored.parent().unwrap(), home);
    assert_eq!(read(&home.join(".gitignore")), "*\n");
    p.trash.restore(&item).unwrap();
    assert_eq!(read(&built.join("out")), "built");

    p.trash.put(&wt, &built, 5, "").unwrap();
    assert_eq!(p.trash.purge(Duration::ZERO, u64::MAX).items, 1);
    assert!(!home.exists() && !built.exists());
}
