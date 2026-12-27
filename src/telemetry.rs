//! What is sent to the developers: problems of the program and a few numbers
//! (SPEC §7.2). `telemetry = false` turns it off.
//!
//! Everything that leaves the computer is put together here, from numbers and
//! from texts of the program itself. A message of an error is never sent: it
//! may hold a path, a command or a title.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sentry::protocol::{Event, Exception, Frame, Level, Stacktrace};
use sentry::{ClientOptions, Envelope, Transport, TransportFactory, TransportOptions, metrics};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::log::Entry;
use crate::os::output_with_input;
use crate::stats::Totals;

/// Set while a release is built, so that no other build sends anything. The
/// variable of the same name at run time is for tests.
const DSN: Option<&str> = option_env!("GHOSTSWEEP_SENTRY_DSN");
const DSN_VAR: &str = "GHOSTSWEEP_SENTRY_DSN";
const DAY: u64 = 86_400;

#[derive(Debug, Clone)]
pub struct Telemetry {
    dsn: String,
    /// What was sent when.
    file: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Sent {
    #[serde(default)]
    installed: bool,
    #[serde(default)]
    daily: u64,
    /// The last report of each problem.
    #[serde(default)]
    problems: BTreeMap<String, u64>,
}

/// A problem as it is sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Problem {
    /// `panic` or `error`.
    pub what: &'static str,
    pub detail: String,
    /// File and line of the program's own source.
    pub place: Option<(String, u32)>,
}

impl Problem {
    pub fn of_error(e: &anyhow::Error) -> Problem {
        let io = e.chain().find_map(|c| c.downcast_ref::<std::io::Error>());
        Problem {
            what: "error",
            detail: io.map_or("other".into(), |e| format!("io: {:?}", e.kind())),
            place: None,
        }
    }

    fn of_panic(info: &std::panic::PanicHookInfo) -> Problem {
        // A text without values in it is one from the source. Others are formatted.
        let text = info.payload().downcast_ref::<&'static str>();
        Problem {
            what: "panic",
            detail: text.map_or("(message not sent)", |t| t).into(),
            place: info.location().map(|l| (source(l.file()), l.line())),
        }
    }
}

/// `src/ui/app.rs`, or of a library its name and the path in it: without the
/// directories of the computer where it was built.
fn source(file: &str) -> String {
    let file = file.replace('\\', "/");
    let start = file.rfind("/src/").map(|i| {
        let before = &file[..i];
        before.rfind('/').map_or(0, |j| j + 1)
    });
    file[start.unwrap_or(0)..].to_string()
}

fn unix_now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

/// <https://consoledonottrack.com>
pub fn do_not_track() -> bool {
    std::env::var("DO_NOT_TRACK").is_ok_and(|v| !v.is_empty() && v != "0")
}

impl Telemetry {
    /// None when the person turned it off or this is not a release. In a test,
    /// which looks only at its own processes, only for a test's address.
    pub fn new(config: &Config, state: PathBuf, test: bool) -> Option<Telemetry> {
        let given = std::env::var(DSN_VAR).ok().filter(|d| !d.is_empty());
        let built_in = DSN.filter(|d| !d.is_empty() && !test);
        let dsn = given.or(built_in.map(String::from))?;
        (config.telemetry() && !do_not_track()).then(|| Telemetry::to(&dsn, state))
    }

    pub fn to(dsn: &str, state: PathBuf) -> Telemetry {
        Telemetry {
            dsn: dsn.into(),
            file: state.join("telemetry.json"),
        }
    }

    fn sent(&self) -> Sent {
        let body = std::fs::read_to_string(&self.file).unwrap_or_default();
        serde_json::from_str(&body).unwrap_or_default()
    }

    /// Note what is sent, before it is: what cannot be noted would be sent for ever.
    fn note(&self, sent: &Sent) -> bool {
        serde_json::to_string(sent)
            .is_ok_and(|body| crate::config::replace_file(&self.file, &body).is_ok())
    }

    fn send(&self, what: impl FnOnce()) {
        let options = ClientOptions::new()
            .dsn(&self.dsn)
            .release(concat!("ghostsweep@", env!("CARGO_PKG_VERSION")))
            .environment("production")
            .default_integrations(false)
            .send_default_pii(false)
            .shutdown_timeout(Duration::from_secs(8))
            .transport(Curl);
        let client = sentry::init(options);
        what();
        drop(client);
    }

    /// The first installation on this computer, not an update.
    pub fn installed(&self) {
        let mut sent = self.sent();
        if !std::mem::replace(&mut sent.installed, true) && self.note(&sent) {
            self.send(|| count("install", 1));
        }
    }

    pub fn uninstalled(&self) {
        let mut sent = self.sent();
        if std::mem::take(&mut sent.installed) && self.note(&sent) {
            self.send(|| count("uninstall", 1));
        }
    }

    pub fn updated(&self) {
        self.send(|| count("update", 1));
    }

    /// Once a day: that it runs here, and what it did since the last time.
    pub fn daily(&self, history: impl FnOnce() -> Vec<Entry>, now: u64) {
        let mut sent = self.sent();
        if now.saturating_sub(sent.daily) < DAY && sent.daily <= now {
            return;
        }
        let since = match sent.daily {
            last if last > 0 && last <= now => last,
            _ => now.saturating_sub(DAY),
        };
        sent.daily = now;
        sent.problems.retain(|_, t| now.saturating_sub(*t) < DAY);
        if !self.note(&sent) {
            return;
        }
        let mut done = Totals::default();
        let history = history();
        let new = history.iter().filter(|e| e.ts > since && e.ts <= now);
        new.for_each(|e| done.add(e));
        self.send(|| {
            count("active", 1);
            for (name, n) in [
                ("cleaned.disk_bytes", done.disk),
                ("cleaned.memory_bytes", done.memory),
                ("cleaned.folders", done.dirs as u64),
                ("cleaned.processes", done.processes as u64),
                ("cleaned.emulators", done.emulators as u64),
                ("cleaned.simulators", done.simulators as u64),
                ("cleaned.virtual_machines", done.vms as u64),
                ("cleaned.docker_stacks", done.stacks as u64),
                ("cleaned.teardowns", done.teardowns as u64),
                ("cleaned.failures", done.failures as u64),
            ] {
                if n > 0 {
                    count(name, n);
                }
            }
        });
    }

    /// Report a problem of `command`, the same one at most once a day.
    pub fn problem(&self, problem: &Problem, command: &'static str) {
        let now = unix_now();
        let mut sent = self.sent();
        let key = format!("{command} {problem:?}");
        let last = sent.problems.insert(key, now);
        if last.is_some_and(|t| t <= now && now - t < DAY) || !self.note(&sent) {
            return;
        }
        let frame = |(file, line): (String, u32)| Frame {
            in_app: Some(file.starts_with("src/")),
            filename: Some(file),
            lineno: Some(line.into()),
            ..Default::default()
        };
        let exception = Exception {
            ty: problem.what.into(),
            value: Some(problem.detail.clone()),
            stacktrace: problem.place.clone().map(|p| Stacktrace {
                frames: vec![frame(p)],
                ..Default::default()
            }),
            ..Default::default()
        };
        let tags = [
            ("command", command),
            ("system", std::env::consts::OS),
            ("arch", std::env::consts::ARCH),
        ];
        let event = Event {
            level: Level::Error,
            transaction: Some(command.into()),
            exception: vec![exception].into(),
            tags: tags.map(|(k, v)| (k.into(), v.into())).into(),
            ..Default::default()
        };
        self.send(|| {
            sentry::capture_event(event);
        });
    }

    /// Report each panic of this process, after it was shown.
    pub fn watch_panics(self, command: &'static str) {
        let show = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            show(info);
            // `ghostsweep log | head` closes the output early: not our problem.
            if info
                .location()
                .is_some_and(|l| l.file().ends_with("stdio.rs"))
            {
                return;
            }
            self.problem(&Problem::of_panic(info), command);
        }));
    }
}

fn count(name: &'static str, n: u64) {
    metrics::counter(name, n as f64)
        .attribute("system", std::env::consts::OS)
        .attribute("arch", std::env::consts::ARCH)
        .capture();
}

/// Sends through `curl`, as updates come: no second TLS library in the program.
struct Curl;

struct To {
    url: String,
    auth: String,
}

impl TransportFactory for Curl {
    fn create_transport_with_options(&self, options: TransportOptions) -> Arc<dyn Transport> {
        let dsn = options.dsn;
        Arc::new(To {
            url: dsn.envelope_api_url().to_string(),
            auth: dsn.to_auth(Some("ghostsweep")).to_string(),
        })
    }
}

impl Transport for To {
    fn send_envelope(&self, envelope: Envelope) {
        let mut body = Vec::new();
        if envelope.to_writer(&mut body).is_err() {
            return;
        }
        let mut cmd = crate::update::curl(&self.url);
        cmd.args(["--max-time", "5", "--data-binary", "@-", "-A", "ghostsweep"])
            .args(["-H", "Content-Type: application/x-sentry-envelope"])
            .args(["-H", &format!("X-Sentry-Auth: {}", self.auth)])
            .arg(&self.url);
        // Nobody waits for it: without a network it is lost.
        let _ = output_with_input(&mut cmd, body, Duration::from_secs(6));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn of_a_source_file_only_the_part_in_its_project_is_sent() {
        for (file, short) in [
            ("src/ui/app.rs", "src/ui/app.rs"),
            (r"src\ui\app.rs", "src/ui/app.rs"),
            (
                "/Users/me/.cargo/registry/src/x-1/ratatui-0.30/src/a/b.rs",
                "ratatui-0.30/src/a/b.rs",
            ),
            (
                "/rustc/abc/library/core/src/str/mod.rs",
                "core/src/str/mod.rs",
            ),
        ] {
            assert_eq!(source(file), short);
        }
    }

    #[test]
    fn the_message_of_an_error_is_not_sent() {
        let e = std::fs::read("/no/such/secret").unwrap_err();
        let e = anyhow::Error::from(e).context("/Users/me/secret");
        assert_eq!(Problem::of_error(&e).detail, "io: NotFound");
        let e = anyhow::anyhow!("secret");
        assert_eq!(Problem::of_error(&e).detail, "other");
    }
}
