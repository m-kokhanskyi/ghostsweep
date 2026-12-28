//! The timer that runs `ghostsweep run` every `interval` (SPEC §7):
//! a launchd user agent on macOS, a systemd user timer on Linux, a Task
//! Scheduler task on Windows.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::xdg_config_home;
use crate::os::{home_dir, output_with_timeout};

pub const LAUNCHD_LABEL: &str = "dev.ghostsweep.run";
pub const APP_ID: &str = "dev.ghostsweep.app";
/// Runs the program and the arguments that follow.
const LAUNCHD_SHELL: [&str; 3] = ["/bin/sh", "-c", r#"exec "$0" "$@""#];
pub const UNIT_NAME: &str = "ghostsweep";
pub const TASK_NAME: &str = "ghostsweep";
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// How ghostsweep was started by the person who installs it. The timer and the
/// app start without that shell and must find the same config, state and sessions.
pub struct Invocation {
    exe: String,
    /// The value of `--config`.
    config: Option<String>,
    env: Vec<(&'static str, String)>,
}

impl Invocation {
    pub fn current(config: Option<&Path>) -> anyhow::Result<Invocation> {
        Self::new(&installed_exe()?, config, &|var| std::env::var_os(var))
    }

    fn new(
        exe: &Path,
        config: Option<&Path>,
        var: &dyn Fn(&str) -> Option<OsString>,
    ) -> anyhow::Result<Invocation> {
        // The timer starts in another directory.
        let absolute = |p: &Path| -> anyhow::Result<String> {
            let p = std::path::absolute(p)?;
            let text = p.to_str().map(String::from);
            text.ok_or_else(|| anyhow::anyhow!("{} is not valid Unicode", p.display()))
        };
        let mut env = Vec::new();
        for name in ["CLAUDE_CONFIG_DIR", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
            if let Some(dir) = var(name).filter(|d| !d.is_empty()) {
                env.push((name, absolute(Path::new(&dir))?));
            }
        }
        Ok(Invocation {
            exe: absolute(exe)?,
            config: config.map(absolute).transpose()?,
            env,
        })
    }

    /// The arguments that make ghostsweep run `command`.
    fn args<'a>(&'a self, command: &'a str) -> Vec<&'a str> {
        let config = self.config.iter().flat_map(|c| ["--config", c]);
        let timer = (command == "run").then_some("--timer");
        std::iter::once(command)
            .chain(timer)
            .chain(config)
            .collect()
    }
}

/// The launchd agent: runs a pass every `interval`, at low priority, with the
/// installer's PATH (launchd's own lacks Homebrew, where docker lives).
///
/// The pass is started through `sh`: for an agent that was loaded at login
/// launchd pins the exact hash of an ad-hoc signed program, and refuses to run
/// a newer version of the binary. Apple's own programs it pins by name.
fn launchd_plist(how: &Invocation, interval: Duration, path_env: &str, log_dir: &Path) -> String {
    let string = |s: &str| format!("<string>{}</string>", xml_escape(s));
    let command: String = LAUNCHD_SHELL
        .into_iter()
        .chain([how.exe.as_str()])
        .chain(how.args("run"))
        .map(string)
        .collect();
    let env: String = std::iter::once(("PATH", path_env))
        .chain(how.env.iter().map(|(k, v)| (*k, v.as_str())))
        .map(|(k, v)| format!("<key>{k}</key>{}", string(v)))
        .collect();
    let out = string(&log_dir.join("timer.log").to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array>{command}</array>
  <key>StartInterval</key><integer>{secs}</integer>
  <key>RunAtLoad</key><false/>
  <key>ProcessType</key><string>Background</string>
  <key>LowPriorityIO</key><true/>
  <key>Nice</key><integer>10</integer>
  <key>EnvironmentVariables</key>
  <dict>{env}</dict>
  <key>StandardOutPath</key>{out}
  <key>StandardErrorPath</key>{out}
</dict>
</plist>
"#,
        secs = interval.as_secs().max(60),
    )
}

/// A quoted word of a unit file, where `%` starts a specifier.
fn systemd_quote(s: &str) -> String {
    let s = s.replace('\\', r"\\").replace('"', r#"\""#);
    format!("\"{}\"", s.replace('%', "%%"))
}

/// The systemd user service and timer.
fn systemd_units(how: &Invocation, interval: Duration, path_env: &str) -> (String, String) {
    // `$` starts a variable in the arguments, but not in the program or in `Environment=`.
    let command: String = std::iter::once(systemd_quote(&how.exe))
        .chain(how.args("run").iter().map(|a| match *a {
            "run" | "--timer" | "--config" => a.to_string(),
            path => systemd_quote(&path.replace('$', "$$")),
        }))
        .collect::<Vec<_>>()
        .join(" ");
    let env: String = std::iter::once(("PATH", path_env))
        .chain(how.env.iter().map(|(k, v)| (*k, v.as_str())))
        .map(|(k, v)| format!("Environment={}\n", systemd_quote(&format!("{k}={v}"))))
        .collect();
    let service = format!(
        "[Unit]\nDescription=Clean up resources left by dead agent sessions\n\n\
         [Service]\nType=oneshot\nExecStart={command}\n{env}Nice=10\nIOSchedulingClass=idle\n"
    );
    let secs = interval.as_secs().max(60);
    // Counted from the start of the timer, at each login and each `install`. One
    // counted from the boot is over when that was longer ago: with only such a
    // time, a timer that starts later never runs.
    let timer = format!(
        "[Unit]\nDescription=Run ghostsweep every {secs}s\n\n\
         [Timer]\nOnActiveSec=5min\nOnUnitActiveSec={secs}s\n\n\
         [Install]\nWantedBy=timers.target\n"
    );
    (service, timer)
}

/// The Windows task. As XML, because the options of `schtasks` make a task that
/// does not run on battery. The console host keeps the window away that Windows
/// would open for each run. A task has the user's own environment, never this
/// shell's, and replaces `%NAME%` in its command by a variable without a way to
/// escape it.
fn windows_task(how: &Invocation, interval: Duration, user: &str) -> String {
    let mut arguments = format!("--headless \"{}\" run --timer", how.exe);
    if let Some(c) = &how.config {
        arguments.push_str(&format!(" --config \"{c}\""));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <TimeTrigger>
      <Repetition><Interval>PT{minutes}M</Interval></Repetition>
      <StartBoundary>2026-01-01T00:00:00</StartBoundary>
    </TimeTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>conhost.exe</Command>
      <Arguments>{arguments}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        minutes = (interval.as_secs() / 60).clamp(1, 1439),
        user = xml_escape(user),
        arguments = xml_escape(&arguments),
    )
}

/// Task Scheduler reads UTF-16.
fn utf16(text: &str) -> Vec<u8> {
    let units = std::iter::once(0xfeff).chain(text.encode_utf16());
    units.flat_map(u16::to_le_bytes).collect()
}

/// The PATH the timer runs with: the installer's, without directories that
/// belong to one shell or agent session (they vanish, and a session's command
/// wrappers must not outlive it), without missing ones and duplicates.
pub fn timer_path(path_env: &str) -> String {
    let sep = if cfg!(windows) { ';' } else { ':' };
    let session_scoped = |d: &str| d.contains("/.claude/") || d.contains("fnm_multishells");
    let mut seen = std::collections::HashSet::new();
    path_env
        .split(sep)
        .filter(|d| !d.is_empty())
        .filter(|d| Path::new(d).is_dir())
        // fnm's per-shell dir is a link to a node version that stays: a teardown
        // script may need that node, so keep the target instead.
        .filter_map(|d| match session_scoped(d) {
            false => Some(d.to_string()),
            true => Path::new(d)
                .canonicalize()
                .ok()
                .map(|t| t.to_string_lossy().into_owned())
                .filter(|t| !session_scoped(t)),
        })
        .filter(|d| seen.insert(d.clone()))
        .collect::<Vec<_>>()
        .join(&sep.to_string())
}

/// The installed binary's path. A binary inside a cargo `target/` dir would
/// vanish with `cargo clean`, so it is refused.
///
/// Kept as invoked where the system tells that (macOS): a symlink such as
/// Homebrew's `/opt/homebrew/bin/ghostsweep` survives upgrades. Linux tells
/// only the file behind it, see [`lasting`].
fn installed_exe() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    if exe
        .canonicalize()?
        .components()
        .any(|c| c.as_os_str() == "target")
    {
        anyhow::bail!(
            "{} is a build output; install the binary first (cargo install --path .) and run `install` from it",
            exe.display()
        );
    }
    Ok(lasting(exe))
}

/// Homebrew's link to `exe` when it is a file in the Cellar: `brew upgrade`
/// removes `<prefix>/Cellar/<name>/<version>` and points the link at the new one.
fn lasting(exe: PathBuf) -> PathBuf {
    let link = || {
        let version = exe.parent()?.parent()?;
        let name = version.parent()?;
        let cellar = name.parent()?;
        if cellar.file_name()? != "Cellar" {
            return None;
        }
        let inside = exe.strip_prefix(version).ok()?;
        let opt = cellar.parent()?.join("opt").join(name.file_name()?);
        let link = opt.join(inside);
        (link.canonicalize().ok()? == exe.canonicalize().ok()?).then_some(link)
    };
    link().unwrap_or(exe)
}

fn run(program: &str, args: &[&str]) -> anyhow::Result<()> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    let out = output_with_timeout(&mut cmd, TOOL_TIMEOUT)
        .ok_or_else(|| anyhow::anyhow!("{program} did not finish in time"))?;
    if !out.status.success() {
        anyhow::bail!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn uid() -> anyhow::Result<String> {
    let mut cmd = std::process::Command::new("id");
    cmd.arg("-u");
    let out = output_with_timeout(&mut cmd, TOOL_TIMEOUT)
        .ok_or_else(|| anyhow::anyhow!("id -u failed"))?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn home() -> anyhow::Result<PathBuf> {
    home_dir().ok_or_else(|| anyhow::anyhow!("cannot find the home directory"))
}

pub fn launchd_plist_path() -> anyhow::Result<PathBuf> {
    Ok(home()?
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist")))
}

fn systemd_dir() -> anyhow::Result<PathBuf> {
    let base =
        xdg_config_home().ok_or_else(|| anyhow::anyhow!("cannot find the home directory"))?;
    Ok(base.join("systemd/user"))
}

/// Whether the timer is installed; `None` where only the OS scheduler knows (Windows).
pub fn is_installed() -> Option<bool> {
    if cfg!(windows) {
        return None;
    }
    let file = if cfg!(target_os = "macos") {
        launchd_plist_path().ok()?
    } else {
        systemd_dir().ok()?.join(format!("{UNIT_NAME}.timer"))
    };
    Some(file.exists())
}

/// The app that shows our notifications on macOS and opens the list of what was
/// cleaned, in a terminal, when one is clicked. In `~/Applications`, so Spotlight finds it too.
pub fn app_path() -> Option<PathBuf> {
    home_dir().map(|h| h.join("Applications/Ghostsweep.app"))
}

/// The app's script. macOS starts the app again when its notification is
/// clicked, then without the text that [`crate::notify::notify`] passes.
fn app_script() -> String {
    use crate::notify::{BODY_VAR, TITLE_VAR};
    format!(
        r#"on run
	set theTitle to do shell script "/usr/bin/printenv {TITLE_VAR} || true"
	if theTitle is "" then
		openList()
	else
		set theBody to do shell script "/usr/bin/printenv {BODY_VAR} || true"
		display notification theBody with title theTitle
		delay 2
	end if
end run

on reopen
	openList()
end reopen

on openList()
	do shell script "/usr/bin/open " & quoted form of POSIX path of (path to resource "{COMMAND_FILE}")
end openList
"#
    )
}

/// Opened by the user's terminal, whichever it is, and unlike a script that
/// drives Terminal.app it needs no permission to control another app.
const COMMAND_FILE: &str = "Ghostsweep.command";

fn command_file(how: &Invocation) -> String {
    let quote = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let env: String = how
        .env
        .iter()
        .map(|(k, v)| format!("export {k}={}\n", quote(v)))
        .collect();
    let command: Vec<String> = std::iter::once(how.exe.as_str())
        .chain(how.args("cleaned"))
        .map(quote)
        .collect();
    format!("#!/bin/sh\nclear\n{env}exec {}\n", command.join(" "))
}

/// Build the app with the tools every Mac has. `None` on other systems.
pub fn install_app(how: &Invocation) -> anyhow::Result<Option<PathBuf>> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let target = app_path().ok_or_else(|| anyhow::anyhow!("cannot find the home directory"))?;
    let dir = target.parent().expect("has a parent");
    std::fs::create_dir_all(dir)?;
    // Built beside its place, then moved there in one step.
    let build = dir.join(format!(".ghostsweep-{}", std::process::id()));
    let result = build_app(&build, how).and_then(|app| {
        if target.exists() {
            std::fs::remove_dir_all(&target)?;
        }
        Ok(std::fs::rename(app, &target)?)
    });
    let _ = std::fs::remove_dir_all(&build);
    result.map(|()| Some(target))
}

fn build_app(dir: &Path, how: &Invocation) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let script = dir.join("app.applescript");
    std::fs::write(&script, app_script())?;
    let app = dir.join("Ghostsweep.app");
    let app_arg = app.to_string_lossy().into_owned();
    run("osacompile", &["-o", &app_arg, &script.to_string_lossy()])?;

    let plist = app.join("Contents/Info.plist");
    let plist = plist.to_string_lossy();
    for (key, kind, value) in [
        ("CFBundleIdentifier", "-string", APP_ID),
        ("CFBundleName", "-string", "Ghostsweep"),
        (
            "CFBundleShortVersionString",
            "-string",
            env!("CARGO_PKG_VERSION"),
        ),
        // No Dock icon for the moment it runs.
        ("LSUIElement", "-bool", "true"),
    ] {
        run("plutil", &["-replace", key, kind, value, &plist])?;
    }
    // The asset catalog holds the script icon and wins over the icon file.
    let resources = app.join("Contents/Resources");
    let _ = run("plutil", &["-remove", "CFBundleIconName", &plist]);
    let _ = std::fs::remove_file(resources.join("Assets.car"));
    std::fs::write(
        resources.join("applet.icns"),
        include_bytes!("../assets/icon.icns"),
    )?;
    let command = resources.join(COMMAND_FILE);
    std::fs::write(&command, command_file(how))?;
    run("chmod", &["755", &command.to_string_lossy()])?;
    // Changing the bundle broke the signature it was made with.
    run("codesign", &["--force", "--sign", "-", &app_arg])?;
    Ok(app)
}

fn uninstall_app() -> anyhow::Result<()> {
    match app_path().filter(|a| cfg!(target_os = "macos") && a.exists()) {
        Some(app) => Ok(std::fs::remove_dir_all(app)?),
        None => Ok(()),
    }
}

/// Install (or replace) the timer. Returns a line describing what was done.
pub fn install(how: &Invocation, interval: Duration, log_dir: &Path) -> anyhow::Result<String> {
    let path_env = timer_path(&std::env::var("PATH").unwrap_or_default());
    let log_dir = &std::path::absolute(log_dir)?;
    std::fs::create_dir_all(log_dir)?;
    if cfg!(target_os = "macos") {
        let plist = launchd_plist_path()?;
        std::fs::create_dir_all(plist.parent().expect("has a parent"))?;
        std::fs::write(&plist, launchd_plist(how, interval, &path_env, log_dir))?;
        let domain = format!("gui/{}", uid()?);
        let _ = run(
            "launchctl",
            &["bootout", &format!("{domain}/{LAUNCHD_LABEL}")],
        );
        // bootout returns before the old agent is gone; bootstrap fails (EIO) until it is.
        let plist_arg = plist.to_string_lossy();
        let mut attempt = 0;
        while let Err(e) = run("launchctl", &["bootstrap", &domain, &plist_arg]) {
            attempt += 1;
            if attempt == 10 {
                return Err(e);
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok(format!(
            "launchd agent {LAUNCHD_LABEL} ({})",
            plist.display()
        ))
    } else if cfg!(windows) {
        let var = |name| std::env::var(name).unwrap_or_default();
        let user = format!("{}\\{}", var("USERDOMAIN"), var("USERNAME"));
        let file = std::env::temp_dir().join(format!("{TASK_NAME}-{}.xml", std::process::id()));
        std::fs::write(&file, utf16(&windows_task(how, interval, &user)))?;
        let xml = file.to_string_lossy();
        let created = run(
            "schtasks",
            &["/Create", "/F", "/TN", TASK_NAME, "/XML", &xml],
        );
        let _ = std::fs::remove_file(&file);
        created?;
        Ok(format!("scheduled task {TASK_NAME}"))
    } else {
        let dir = systemd_dir()?;
        std::fs::create_dir_all(&dir)?;
        let (service, timer) = systemd_units(how, interval, &path_env);
        std::fs::write(dir.join(format!("{UNIT_NAME}.service")), service)?;
        std::fs::write(dir.join(format!("{UNIT_NAME}.timer")), timer)?;
        run("systemctl", &["--user", "daemon-reload"])?;
        let timer = format!("{UNIT_NAME}.timer");
        run("systemctl", &["--user", "enable", &timer])?;
        // One that runs already takes the new times only so.
        run("systemctl", &["--user", "restart", &timer])?;
        Ok(format!(
            "systemd user timer {UNIT_NAME}.timer ({})",
            dir.display()
        ))
    }
}

/// Remove the timer and the app, if installed.
pub fn uninstall() -> anyhow::Result<String> {
    uninstall_app()?;
    if cfg!(target_os = "macos") {
        let plist = launchd_plist_path()?;
        let _ = run(
            "launchctl",
            &["bootout", &format!("gui/{}/{LAUNCHD_LABEL}", uid()?)],
        );
        if plist.exists() {
            std::fs::remove_file(&plist)?;
        }
        Ok(format!("removed launchd agent {LAUNCHD_LABEL}"))
    } else if cfg!(windows) {
        run("schtasks", &["/Delete", "/F", "/TN", TASK_NAME])?;
        Ok(format!("removed scheduled task {TASK_NAME}"))
    } else {
        let dir = systemd_dir()?;
        let _ = run(
            "systemctl",
            &["--user", "disable", "--now", &format!("{UNIT_NAME}.timer")],
        );
        for ext in ["service", "timer"] {
            let f = dir.join(format!("{UNIT_NAME}.{ext}"));
            if f.exists() {
                std::fs::remove_file(f)?;
            }
        }
        let _ = run("systemctl", &["--user", "daemon-reload"]);
        Ok(format!("removed systemd user timer {UNIT_NAME}.timer"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn timer_path_of_a_homebrew_copy_survives_an_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let version = |v: &str| dir.path().join("Cellar/ghostsweep").join(v);
        let exe = |v: &str| version(v).join("bin/ghostsweep");
        for v in ["1", "2"] {
            std::fs::create_dir_all(version(v).join("bin")).unwrap();
            std::fs::write(exe(v), v).unwrap();
        }
        let opt = dir.path().join("opt/ghostsweep");
        std::fs::create_dir(dir.path().join("opt")).unwrap();

        assert_eq!(lasting(exe("1")), exe("1"), "no link");
        std::os::unix::fs::symlink(version("2"), &opt).unwrap();
        assert_eq!(lasting(exe("1")), exe("1"), "a link to another version");
        assert_eq!(lasting(exe("2")), opt.join("bin/ghostsweep"));

        let own = dir.path().join("own");
        std::fs::write(&own, "").unwrap();
        assert_eq!(lasting(own.clone()), own, "not from Homebrew");
    }

    #[test]
    #[cfg(unix)]
    fn timer_path_keeps_the_node_behind_a_per_shell_fnm_link() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let version = root.join("node-versions/v24/installation");
        std::fs::create_dir_all(version.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("fnm_multishells")).unwrap();
        let shell = root.join("fnm_multishells/123");
        std::os::unix::fs::symlink(&version, &shell).unwrap();

        assert_eq!(
            timer_path(&shell.join("bin").to_string_lossy()),
            version.join("bin").to_string_lossy()
        );
    }

    #[test]
    #[cfg(unix)]
    fn timer_path_drops_session_scoped_and_missing_dirs() {
        let dir = tempfile::TempDir::new().unwrap();
        let real = dir.path().join("bin");
        std::fs::create_dir_all(&real).unwrap();
        let guard = dir.path().join(".claude/rm-guard/abc");
        std::fs::create_dir_all(&guard).unwrap();
        let shell = dir.path().join("fnm_multishells/123/bin");
        std::fs::create_dir_all(&shell).unwrap();
        let joined = [
            real.clone(),
            guard,
            shell,
            dir.path().join("gone"),
            real.clone(),
        ]
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");

        assert_eq!(timer_path(&joined), real.to_string_lossy());
    }

    /// Every character that a plist, a unit file or a shell gives a meaning.
    #[cfg(unix)]
    const ODD: &str = "/it's 50%h $HOME/\"a\" <b>&c\\d";

    fn plain() -> Invocation {
        Invocation::new(Path::new("/bin/echo"), None, &|_| None).unwrap()
    }

    #[cfg(unix)]
    fn odd(exe: &Path) -> Invocation {
        Invocation::new(exe, Some(Path::new(ODD)), &|_| Some(ODD.into())).unwrap()
    }

    const EVERY: Duration = Duration::from_secs(900);

    #[test]
    #[cfg(unix)]
    fn the_shells_settings_are_kept_as_absolute_paths() {
        let here = std::env::current_dir().unwrap();
        let var = |name: &str| match name {
            "XDG_STATE_HOME" => Some("state".into()),
            "XDG_CONFIG_HOME" => Some("".into()),
            _ => None,
        };
        let how = Invocation::new(Path::new("/bin/echo"), Some(Path::new("c.toml")), &var).unwrap();
        assert_eq!(how.config.as_deref(), here.join("c.toml").to_str());
        // Empty means unset.
        let state = here.join("state").to_str().unwrap().to_string();
        assert_eq!(how.env, [("XDG_STATE_HOME", state)]);
    }

    #[test]
    #[cfg(unix)]
    fn command_file_runs_a_binary_with_any_name() {
        let dir = tempfile::TempDir::new().unwrap();
        let exe = dir.path().join("it's $a \"b\"");
        std::fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' \"$*\"\n").unwrap();
        let may_run = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&exe, may_run).unwrap();
        let how = odd(&exe);
        let script = command_file(&how).replace("clear\n", "").replace(
            "exec",
            "printf '%s\\n' \"$XDG_CONFIG_HOME\" \"$XDG_STATE_HOME\"\nexec",
        );
        let out = std::process::Command::new("sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{ODD}\n{ODD}\ncleaned --config {ODD}\n")
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn app_is_built_signed_and_has_its_own_identity() {
        let dir = tempfile::TempDir::new().unwrap();
        let app = build_app(dir.path(), &plain()).unwrap();
        run(
            "codesign",
            &["--verify", "--strict", &app.to_string_lossy()],
        )
        .unwrap();
        let plist = std::fs::read_to_string(app.join("Contents/Info.plist"));
        let plist = plist.unwrap_or_default();
        assert!(
            plist.contains(APP_ID) && plist.contains("LSUIElement"),
            "{plist}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn launchd_agent_runs_the_binary_every_interval_with_the_given_path() {
        let how = Invocation::new(Path::new("/Users/me/.cargo/bin/ghostsweep"), None, &|_| {
            None
        })
        .unwrap();
        let state = Path::new("/Users/me/.local/state/ghostsweep");
        let p = launchd_plist(&how, EVERY, "/opt/homebrew/bin:/usr/bin", state);
        assert!(p.contains(
            "<string>/Users/me/.cargo/bin/ghostsweep</string><string>run</string><string>--timer</string></array>"
        ));
        assert!(p.contains("<key>StartInterval</key><integer>900</integer>"));
        // Nothing but PATH when the shell set nothing else.
        assert!(
            p.contains("<dict><key>PATH</key><string>/opt/homebrew/bin:/usr/bin</string></dict>")
        );
        assert!(p.contains("/Users/me/.local/state/ghostsweep/timer.log"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn launchd_reads_back_every_path_as_it_was() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("a.plist");
        let p = launchd_plist(&odd(Path::new(ODD)), EVERY, ODD, Path::new(ODD));
        std::fs::write(&file, p).unwrap();
        let out = std::process::Command::new("plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(&file)
            .output()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            v["ProgramArguments"],
            serde_json::json!([
                LAUNCHD_SHELL[0],
                LAUNCHD_SHELL[1],
                LAUNCHD_SHELL[2],
                ODD,
                "run",
                "--timer",
                "--config",
                ODD
            ])
        );
        assert_eq!(
            v["EnvironmentVariables"],
            serde_json::json!({"PATH": ODD, "CLAUDE_CONFIG_DIR": ODD, "XDG_CONFIG_HOME": ODD, "XDG_STATE_HOME": ODD})
        );
        assert_eq!(v["StandardOutPath"], format!("{ODD}/timer.log"));
    }

    #[test]
    #[cfg(unix)]
    fn systemd_timer_repeats_every_interval() {
        let (service, timer) = systemd_units(&plain(), EVERY, "/usr/bin");
        assert!(
            service.contains(
                "\nExecStart=\"/bin/echo\" run --timer\nEnvironment=\"PATH=/usr/bin\"\nNice="
            ),
            "{service}"
        );
        assert!(timer.contains("OnActiveSec=5min\nOnUnitActiveSec=900s\n"));
        assert!(timer.contains("WantedBy=timers.target"));
    }

    #[test]
    #[cfg(unix)]
    fn systemd_gets_the_shells_settings_escaped() {
        let (service, _) = systemd_units(&odd(Path::new("/opt/5% $x/j")), EVERY, "/a%b");
        let value = r#"/it's 50%%h $HOME/\"a\" <b>&c\\d""#;
        let argument = value.replace('$', "$$");
        for line in [
            format!("ExecStart=\"/opt/5%% $x/j\" run --timer --config \"{argument}\n"),
            "Environment=\"PATH=/a%%b\"\n".into(),
            format!("Environment=\"CLAUDE_CONFIG_DIR={value}\n"),
            format!("Environment=\"XDG_CONFIG_HOME={value}\n"),
            format!("Environment=\"XDG_STATE_HOME={value}\n"),
        ] {
            assert!(service.contains(&line), "{line}\n{service}");
        }
    }

    #[test]
    fn windows_task_runs_every_n_minutes() {
        let mut how = plain();
        how.exe = r"C:\my bin\ghostsweep.exe".into();
        how.config = Some(r"D:\a & b\c.toml".into());
        let task = windows_task(&how, EVERY, r"PC\me");
        for line in [
            "<Interval>PT15M</Interval>",
            r"<UserId>PC\me</UserId>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            r#"<Arguments>--headless "C:\my bin\ghostsweep.exe" run --timer --config "D:\a &amp; b\c.toml"</Arguments>"#,
        ] {
            let line = line.replace('"', &xml_escape("\""));
            assert!(task.contains(&line), "{line}\n{task}");
        }
        assert_eq!(utf16("<é"), [0xff, 0xfe, b'<', 0, 0xe9, 0]);
    }
}
