//! Which files of a worktree a teardown command uses (SPEC §5.2). This is no
//! shell: it reads what commands and scripts say, and errs towards more files.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use crate::os::canonical;

/// The words of the commands that lead to a file. They tell which target of a
/// Makefile and which script of a `package.json` run.
pub type Words = BTreeSet<String>;

/// More directories than a teardown works in. Links to `.` that a branch may
/// have would double them with every name.
const MOST_DIRS: usize = 64;

/// A larger script is generated, and names thousands of modules.
const MOST_BYTES: u64 = 1_000_000;

/// Asks `known` about every file in the worktree at `top` that `command` uses:
/// those it names, those that a tool in it reads by itself, and the scripts that
/// the scripts among them run or load. What else a script names is left out: one
/// with many commands names half of its repository, and most branches change
/// some of that. A file is read only after `known` accepted it.
pub fn check_files(
    command: &str,
    top: &Path,
    known: impl Fn(&Path, &Words) -> Result<(), String>,
) -> Result<(), String> {
    let mut said: Words = words(command).collect();
    let mut dirs = vec![top.to_path_buf()];
    // A search through the history takes a while. What counts in a `package.json`
    // depends on what was said, so that is asked about again.
    let accepted = RefCell::new(BTreeSet::new());
    let known = |file: &Path, said: &Words| {
        if !accepted.borrow().contains(file) {
            known(file, said)?;
            if !file.ends_with("package.json") {
                accepted.borrow_mut().insert(file.to_path_buf());
            }
        }
        Ok(())
    };
    // A file read late may ask for a target of one that was read before it.
    loop {
        let before = (said.len(), dirs.len());
        walk(command, top, &mut said, &mut dirs, &known)?;
        if before == (said.len(), dirs.len()) {
            return Ok(());
        }
    }
}

fn walk(
    command: &str,
    top: &Path,
    said: &mut Words,
    dirs: &mut Vec<PathBuf>,
    known: &impl Fn(&Path, &Words) -> Result<(), String>,
) -> Result<(), String> {
    let mut files = named_files(command, top, dirs);
    let mut next = 0;
    while let Some(file) = files.get(next).cloned().filter(|_| dirs.len() <= MOST_DIRS) {
        next += 1;
        known(&file, said)?;
        for file in files_of(&file, top, said, dirs) {
            if !files.contains(&file) {
                files.push(file);
            }
        }
    }
    match dirs.len() > MOST_DIRS {
        true => Err("the teardown uses too many directories to check".into()),
        false => Ok(()),
    }
}

/// The files that `file` runs or loads.
fn files_of(file: &Path, top: &Path, said: &mut Words, dirs: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let real = canonical(file);
    let small = std::fs::metadata(&real).is_ok_and(|m| m.is_file() && m.len() <= MOST_BYTES);
    // The code of a package is its own matter, and there is a lot of it.
    let of_package = real.components().any(|c| c.as_os_str() == "node_modules");
    let Some(body) = std::fs::read(&real).ok().filter(|_| small && !of_package) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&body);
    let parent = file.parent().unwrap_or(top).to_path_buf();
    let name = file_name(&real);
    if name == "package.json" {
        let scripts = scripts_run(&body, said).unwrap_or_default();
        let scripts = scripts.into_values().collect::<Vec<_>>().join("\n");
        said.extend(words(&scripts));
        return named_files(&scripts, top, dirs);
    }
    if COMPOSE_FILES.contains(&name.as_str()) {
        // What `include` and `extends` in it bring in.
        let mut named = named_files(&text.replace(['[', ']', ','], " "), top, &mut vec![parent]);
        named.retain(|f| f.extension().is_some_and(|e| e == "yml" || e == "yaml"));
        return named;
    }
    if !is_script(&real) {
        return Vec::new();
    }
    let ending = Path::new(&name).extension().and_then(|e| e.to_str());
    let is_recipe = ["mk", "just"].contains(&ending.unwrap_or_default())
        || ["gnumakefile", "makefile", "justfile", ".justfile"].contains(&name.as_str());
    let text = match is_recipe {
        true => recipes_run(&text, said),
        false => text.into_owned(),
    };
    // A line may go on in the next one.
    let text = text.replace("\\\n", " ");
    let mut files = scripts_in(&text, &parent, dirs, top);
    match ending {
        Some("py") => files.extend(python_modules(&text, &parent, dirs)),
        Some("js" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "rb" | "pl" | "php") => {}
        _ => {
            for call in tool_calls(&text) {
                said.extend(words(call));
                files.extend(named_files(call, top, &mut dirs.clone()));
            }
        }
    }
    files
}

fn file_name(file: &Path) -> String {
    let name = file.file_name().unwrap_or_default();
    name.to_string_lossy().to_lowercase()
}

fn is_script(file: &Path) -> bool {
    let name = file_name(file);
    let ending = Path::new(&name).extension();
    let begins_like_one = || {
        let mut start = [0; 2];
        std::fs::File::open(file)
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut start))
            .is_ok_and(|()| start == *b"#!")
    };
    ending.is_some_and(|e| SCRIPT_ENDINGS.iter().any(|s| e == *s))
        || RECIPES.contains(&name.as_str())
        // A shell runs an executable text without `#!` too.
        || may_run(file)
        || begins_like_one()
}

#[cfg(unix)]
fn may_run(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(file).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn may_run(_: &Path) -> bool {
    false
}

fn words(text: &str) -> impl Iterator<Item = String> {
    text.split(|c: char| c.is_whitespace() || "\"'`;|&()=,{}[]".contains(c))
        .map(|w| w.trim_start_matches('@').trim_end_matches(':').to_string())
        .filter(|w| !w.is_empty())
}

/// The scripts of a `package.json` that `said` asks for, with those that they
/// call. The rest of the file says nothing of what runs.
pub fn scripts_run(body: &[u8], said: &Words) -> Option<BTreeMap<String, String>> {
    const INSTALLS: [&str; 4] = ["install", "i", "ci", "add"];
    const ON_INSTALL: [&str; 4] = ["preinstall", "install", "postinstall", "prepare"];
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    let all = json.get("scripts").and_then(|s| s.as_object());
    let mut said = said.clone();
    if INSTALLS.iter().any(|w| said.contains(*w)) {
        said.extend(ON_INSTALL.map(String::from));
    }
    let mut run = BTreeMap::new();
    loop {
        // `run-s stop:*`
        let asked = |name: &str| {
            let fits = |w: &String| w.split_once('*').is_some_and(|(b, _)| name.starts_with(b));
            said.contains(name) || said.iter().any(fits)
        };
        let scripts = all.into_iter().flatten();
        let next = scripts
            .filter_map(|(name, command)| Some((name, command.as_str()?)))
            .find(|(name, _)| !run.contains_key(*name) && asked(name));
        let Some((name, command)) = next else {
            return Some(run);
        };
        said.extend(words(command));
        said.extend([format!("pre{name}"), format!("post{name}")]);
        run.insert(name.clone(), command.to_string());
    }
}

/// What a Makefile or a justfile runs for `said`: the targets it asks for, those
/// that they need, the first one, which runs when none is named, and all that
/// belongs to no target. The words of it join `said`.
fn recipes_run(text: &str, said: &mut Words) -> String {
    let mut shared = String::new();
    let mut recipes: Vec<(Vec<String>, String)> = Vec::new();
    let mut in_recipe = false;
    for line in text.lines() {
        if !line.starts_with([' ', '\t']) && !line.trim().is_empty() {
            let line = line.split('#').next().unwrap_or_default();
            // `down: stop`, not `X := y`.
            let targets = line
                .split_once(':')
                .filter(|(names, rest)| !names.contains('=') && !rest.starts_with(['=', ':']))
                .or_else(|| line.split_once("::").filter(|(_, r)| !r.starts_with('=')))
                .map(|(names, _)| words(names).collect::<Vec<_>>());
            in_recipe = targets.is_some();
            // `.PHONY: up down` runs nothing.
            recipes.extend(targets.map(|names| (names, String::new())));
        }
        let text = match recipes.last_mut() {
            Some((_, text)) if in_recipe => text,
            _ => &mut shared,
        };
        text.push_str(line);
        text.push('\n');
    }
    recipes.retain(|(names, _)| !names.iter().all(|n| n.starts_with('.')));
    said.extend(words(&shared));
    let mut run = shared;
    let mut is_first = true;
    loop {
        let asked = |names: &[String]| {
            let is = |n: &String| said.contains(n) || n.contains(['%', '$']);
            names.iter().any(is)
        };
        let next = recipes.iter().position(|(n, _)| is_first || asked(n));
        is_first = false;
        let Some(next) = next else {
            return run;
        };
        let (_, text) = recipes.remove(next);
        said.extend(words(&text));
        run.push_str(&text);
    }
}

/// The commands in a shell script that start a tool which reads a file by itself.
fn tool_calls(text: &str) -> impl Iterator<Item = &str> {
    const BEFORE: [&str; 17] = [
        "then", "do", "else", "if", "elif", "while", "until", "!", "exec", "sudo", "env", "time",
        "command", "nohup", "timeout", "{", "eval",
    ];
    text.split(['\n', ';', '&', '|', '(', ')', '`'])
        .filter(|call| {
            let mut words = call.split_whitespace().map(|w| {
                w.trim_matches(['"', '\''])
                    .trim_start_matches(['@', '-', '+'])
            });
            let program = words.find(|w| {
                let is_number = w.starts_with(|c: char| c.is_ascii_digit());
                !(w.is_empty() || w.contains('=') || is_number || BEFORE.contains(w))
            });
            let program = program.unwrap_or_default();
            // Other commands of docker read nothing.
            let reads = !["docker", "podman"].contains(&program) || words.any(|w| w == "compose");
            reads && tool(program).is_some()
        })
}

/// Where a module of Python is: `lib.stop` is `lib/stop`.
fn module(name: &str) -> String {
    name.trim_start_matches('.').replace('.', "/")
}

/// The modules that `import a, b.c` and `from a import b` load.
fn python_modules(text: &str, parent: &Path, dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut names = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(modules) = line.strip_prefix("import ") {
            let first = |m: &str| m.split_whitespace().next().map(module);
            names.extend(modules.split([',', ';']).filter_map(first));
        } else if let Some((from, loads)) = line
            .strip_prefix("from ")
            .and_then(|l| l.split_once(" import "))
        {
            let from = module(from.trim());
            let loads = loads.split([',', '(', ')', ' ']).filter(|l| !l.is_empty());
            names.extend(loads.map(|l| format!("{from}/{l}")));
            names.push(from);
        }
    }
    let mut files = Vec::new();
    for dir in std::iter::once(parent).chain(dirs.iter().map(PathBuf::as_path)) {
        for name in &names {
            let name = name.trim_matches('/');
            files.push(normal(&dir.join(format!("{name}.py"))));
            files.push(normal(&dir.join(name).join("__init__.py")));
        }
    }
    files.retain(|f| f.is_file());
    files
}

/// The scripts below `top` that the text of a script names, relative to `parent`
/// or one of `dirs`, and whatever file it loads: `. env`, `import './x'`. The
/// directories it changes to join `dirs`.
fn scripts_in(text: &str, parent: &Path, dirs: &mut Vec<PathBuf>, top: &Path) -> Vec<PathBuf> {
    const LOADERS: [&str; 16] = [
        "source",
        ".",
        "sh",
        "bash",
        "zsh",
        "node",
        "python",
        "python3",
        "ruby",
        "include",
        "import",
        "from",
        "load",
        "require",
        "require_relative",
        "-m",
    ];
    const MOVES: [&str; 6] = ["cd", "pushd", "-C", "--cwd", "--dir", "--prefix"];
    // `require('./stop')` and `import stop` leave the ending out.
    const IMPORTS: [&str; 10] = [
        ".js",
        ".mjs",
        ".cjs",
        ".ts",
        ".mts",
        ".rb",
        "/index.js",
        "/index.ts",
        ".py",
        "/__init__.py",
    ];
    let mut names: Vec<(String, bool)> = Vec::new();
    let mut before = "";
    let mut moves = false;
    for word in text.split(|c: char| c.is_whitespace() || "\"'`;|&()<>={},[]".contains(c)) {
        // `@./stop.sh` and `-./stop.sh` in a recipe.
        let plain = word.trim_start_matches(['@', '-', '+']);
        let word = match word.starts_with('@') || plain.contains('/') {
            true => plain,
            false => word,
        };
        if word.is_empty() {
            continue;
        }
        let loaded = LOADERS.contains(&before) || word.starts_with("./") || word.starts_with("../");
        // `. "$(dirname "$0")/lib"` loads `lib`.
        let place = word.starts_with('$') && !word.contains('/')
            || ["dirname", "cd", "pwd", "--"].contains(&word);
        // `bash -e stop`
        let option = word.starts_with('-') && word != "-m" && LOADERS.contains(&before);
        // What a variable or `$(...)` stands for is unknown.
        let name = match word.starts_with(['$', '/']) {
            true => word.split_once('/').map_or("", |(_, rest)| rest),
            false => word,
        };
        if moves && !place && !name.is_empty() {
            let from = std::iter::once(parent).chain(dirs.iter().map(PathBuf::as_path));
            let to: Vec<PathBuf> = from.map(|d| normal(&d.join(name))).collect();
            for dir in to {
                if dir.starts_with(top) && dir.is_dir() && !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
        moves = MOVES.contains(&word) || moves && place;
        if !place && !option {
            before = word;
        }
        if !name.is_empty() && (loaded || word.contains(['/', '.'])) {
            names.push((name.to_string(), loaded));
            if loaded && !name.contains('/') {
                names.push((module(name), true));
            }
        }
    }
    names.sort();
    names.dedup();
    let mut files = Vec::new();
    for dir in std::iter::once(parent).chain(dirs.iter().map(PathBuf::as_path)) {
        for (name, loaded) in &names {
            let file = normal(&dir.join(name));
            let below = |f: &PathBuf| f.starts_with(top) && f.is_file();
            if below(&file) {
                if *loaded || is_script(&file) {
                    files.push(file);
                }
            } else if *loaded {
                let imported = IMPORTS.map(|e| normal(&dir.join(format!("{name}{e}"))));
                files.extend(imported.into_iter().filter(below));
            }
        }
    }
    files
}

const SCRIPT_ENDINGS: [&str; 20] = [
    "sh", "bash", "zsh", "ksh", "fish", "py", "rb", "pl", "php", "js", "mjs", "cjs", "ts", "mts",
    "cts", "mk", "just", "cmd", "bat", "ps1",
];

/// Scripts without `#!` and an ending of their own.
const RECIPES: [&str; 7] = [
    "gnumakefile",
    "makefile",
    "justfile",
    ".justfile",
    "taskfile.yml",
    "taskfile.yaml",
    "rakefile",
];

const COMPOSE_FILES: [&str; 8] = [
    "compose.yaml",
    "compose.yml",
    "compose.override.yaml",
    "compose.override.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
    "docker-compose.override.yaml",
    "docker-compose.override.yml",
];

/// What a tool reads in its directory without being told.
const TOOLS: [(&str, &[&str]); 14] = [
    ("make", &["GNUmakefile", "makefile", "Makefile"]),
    ("gmake", &["GNUmakefile", "makefile", "Makefile"]),
    ("just", &["justfile", "Justfile", ".justfile"]),
    (
        "task",
        &[
            "Taskfile.yml",
            "Taskfile.yaml",
            "taskfile.yml",
            "taskfile.yaml",
        ],
    ),
    ("rake", &["Rakefile", "rakefile", "Rakefile.rb"]),
    ("npm", &["package.json", ".npmrc"]),
    ("npx", &["package.json", ".npmrc"]),
    (
        "pnpm",
        &[
            "package.json",
            ".npmrc",
            ".pnpmfile.cjs",
            "pnpm-workspace.yaml",
        ],
    ),
    ("yarn", &["package.json", ".yarnrc", ".yarnrc.yml"]),
    ("bun", &["package.json", "bunfig.toml"]),
    ("deno", &["deno.json", "deno.jsonc", "package.json"]),
    ("docker", &[".env"]),
    ("docker-compose", &[".env"]),
    ("podman", &[".env"]),
];

/// What `program` reads, if it is one of these tools.
fn tool(program: &str) -> Option<&'static [&'static str]> {
    let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = name.trim_end_matches(".exe").trim_end_matches(".cmd");
    TOOLS
        .iter()
        .find(|(t, _)| *t == name)
        .map(|(_, reads)| *reads)
}

/// The files below `top` that the words of `command` name, relative to one of
/// `dirs`; directories it names join them. This is no shell: it looks for more
/// than would run, and a file too many is only one more that has to be known.
fn named_files(command: &str, top: &Path, dirs: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    const SPACE: char = '\0';
    let command = command.replace("\\ ", "\0");
    let quotes = ['"', '\''];
    let words = command
        .split(|c: char| c.is_whitespace() || "\"'`;|&()<>=".contains(c))
        // A quoted path may hold any of these.
        .chain(command.split(quotes));
    // `'down'.sh` and `do\wn.sh` are `down.sh` too, and `{a,b}` is both.
    let plain: String = command.chars().filter(|c| !"\"'\\".contains(*c)).collect();
    let words = words.chain(plain.split(|c: char| c.is_whitespace() || "`;|&()<>=".contains(c)));
    let words = words.chain(plain.split(|c: char| c.is_whitespace() || "{},;|&".contains(c)));
    let mut names: Vec<String> = Vec::new();
    for word in words {
        let word = word.replace(SPACE, " ");
        // What `$X` or `$(...)` stands for is unknown, mostly the top directory;
        // the `/bin/down` behind an unquoted `$(...)` is a word by itself.
        let cuts = match word.contains('$') {
            true => usize::MAX,
            false => usize::from(word.starts_with('/')),
        };
        let slashes = word.match_indices('/').take(cuts);
        names.extend(slashes.map(|(i, _)| word[i + 1..].to_string()));
        // `-fcompose.yml`, `make -Cinfra`
        if word.starts_with('-') {
            names.extend(
                word.char_indices()
                    .nth(2)
                    .map(|(i, _)| word[i..].to_string()),
            );
        }
        names.push(word);
    }
    for i in 0..names.len() {
        let Some(reads) = tool(&names[i]) else {
            continue;
        };
        let compose = COMPOSE_FILES.iter().filter(|_| reads.contains(&".env"));
        let reads: Vec<String> = reads.iter().chain(compose).map(|f| f.to_string()).collect();
        names.extend(reads);
    }
    // `python3 -m ops.down`
    let mut pairs = command
        .split_whitespace()
        .zip(command.split_whitespace().skip(1));
    names.extend(
        pairs
            .find(|(o, _)| *o == "-m")
            .map(|(_, m)| module(m) + ".py"),
    );
    names.retain(|n| !n.is_empty());
    names.sort();
    names.dedup();

    let inside = |p: &Path| p.starts_with(top) || canonical(p).starts_with(top);
    // `cd infra && ./down`, `make -C infra`: relative to a directory named before.
    for name in &names {
        if dirs.len() > MOST_DIRS {
            break;
        }
        for i in 0..dirs.len() {
            let dir = normal(&dirs[i].join(name));
            if dir.is_dir() && inside(&dir) && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    // Windows runs `down.cmd` for `down`, and `node down` finds `down.js`.
    let endings: &[&str] = match cfg!(windows) {
        true => &["", ".js", ".mjs", ".cjs", ".com", ".exe", ".bat", ".cmd"],
        false => &["", ".js", ".mjs", ".cjs"],
    };
    let mut files: Vec<PathBuf> = dirs
        .iter()
        .flat_map(|d| names.iter().map(move |n| (d, n)))
        .flat_map(|(d, n)| {
            endings
                .iter()
                .map(move |e| normal(&d.join(format!("{n}{e}"))))
        })
        .filter(|f| f.is_file() && inside(f))
        .collect();
    let patterns = names
        .iter()
        .filter(|n| n.contains(PATTERN))
        .flat_map(|n| dirs.iter().flat_map(move |d| matching(d, n)));
    files.extend(patterns.filter(|f| f.is_file() && inside(f)));
    files.sort();
    files.dedup();
    files
}

const PATTERN: [char; 4] = ['*', '?', '[', '{'];

/// What the shell may put for `name`, a pattern relative to `dir`: everything
/// that begins and ends like it. A pattern for a directory is not followed.
fn matching(dir: &Path, name: &str) -> Vec<PathBuf> {
    let (parent, last) = name.rsplit_once('/').unwrap_or(("", name));
    let (Some(first), false) = (last.find(PATTERN), parent.contains(PATTERN)) else {
        return Vec::new();
    };
    let end = last
        .rfind(['*', '?', ']', '}'])
        .map_or(last.len(), |i| i + 1);
    let (begins, ends) = (&last[..first], &last[end.max(first)..]);
    let entries = std::fs::read_dir(normal(&dir.join(parent)));
    entries
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| normal(&e.path()))
        .filter(|p| {
            let file = p.file_name().unwrap_or_default().to_string_lossy();
            file.starts_with(begins) && file.ends_with(ends)
        })
        .collect()
}

/// `path` without `.` and `..`, links left as they are.
fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            _ => out.push(part),
        }
    }
    out
}
