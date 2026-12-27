//! Desktop notifications.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// How the text reaches the app that `install` puts in `~/Applications`
/// (see [`crate::install::install_app`]). Without them it was clicked.
pub const TITLE_VAR: &str = "GHOSTSWEEP_TITLE";
pub const BODY_VAR: &str = "GHOSTSWEEP_BODY";

/// Show a notification. On macOS our own app does it, because a click goes to
/// the app that showed it: from `osascript`, that would be Script Editor.
pub fn notify(title: &str, body: &str) {
    let mut cmd = if cfg!(target_os = "macos") {
        match crate::install::app_path().filter(|a| a.exists()) {
            Some(app) => through_app(&app, title, body),
            None => through_osascript(title, body),
        }
    } else if cfg!(windows) {
        through_powershell(title, body)
    } else {
        let mut c = Command::new("notify-send");
        c.args(["--app-name=Ghostsweep", "--", title, body]);
        c
    };
    let _ = crate::os::output_with_timeout(&mut cmd, Duration::from_secs(10));
}

/// A new instance every time (`-n`): one that is still running would take this for a click.
fn through_app(app: &Path, title: &str, body: &str) -> Command {
    let mut c = Command::new("/usr/bin/open");
    c.args(["-n", "-g", "--env"])
        .arg(format!("{TITLE_VAR}={title}"))
        .arg("--env")
        .arg(format!("{BODY_VAR}={body}"))
        .arg(app);
    c
}

fn through_osascript(title: &str, body: &str) -> Command {
    let mut c = Command::new("osascript");
    // As arguments, so that a session title cannot become part of the script.
    c.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        "--",
        title,
        body,
    ]);
    c
}

/// A toast through the Windows Runtime, attributed to PowerShell (no AppID of our own).
fn through_powershell(title: &str, body: &str) -> Command {
    let script = format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
         $x = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
         $t = $x.GetElementsByTagName('text'); \
         $t.Item(0).AppendChild($x.CreateTextNode($env:{TITLE_VAR})) > $null; \
         $t.Item(1).AppendChild($x.CreateTextNode($env:{BODY_VAR})) > $null; \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}\\WindowsPowerShell\\v1.0\\powershell.exe').Show([Windows.UI.Notifications.ToastNotification]::new($x))"
    );
    let mut c = Command::new("powershell");
    c.args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .env(TITLE_VAR, title)
        .env(BODY_VAR, body);
    c
}
