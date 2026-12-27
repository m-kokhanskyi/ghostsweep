//! What leaves the computer, seen by a server on this computer.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use ghostsweep::telemetry::{Problem, Telemetry};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ghostsweep");
const NOW: u64 = 1_800_000_000;
const DAY: u64 = 86_400;

/// Its address as a DSN, and the bodies it gets.
fn server() -> (String, Receiver<String>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let dsn = format!("http://key@{}/1", server.local_addr().unwrap());
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut head, mut length) = (String::new(), 0);
            while !head.ends_with("\r\n\r\n") {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                head += &line;
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            assert!(head.starts_with("POST /api/1/envelope/") && head.contains("sentry_key=key"));
            let _ = tx.send(String::from_utf8(body).unwrap());
        }
    });
    (dsn, rx)
}

fn all(rx: &Receiver<String>) -> Vec<String> {
    std::iter::from_fn(|| rx.recv_timeout(Duration::from_millis(300)).ok()).collect()
}

#[test]
fn installing_counts_once_until_it_is_uninstalled() {
    let (dsn, rx) = server();
    let dir = TempDir::new().unwrap();
    let t = Telemetry::to(&dsn, dir.path().into());
    t.uninstalled();
    t.installed();
    t.installed();
    t.uninstalled();
    t.installed();
    let got = all(&rx);
    assert_eq!(got.len(), 3, "{got:?}");
    for (body, name) in got.iter().zip(["install", "uninstall", "install"]) {
        assert!(body.contains(&format!("\"name\":\"{name}\"")), "{body}");
    }
}

#[test]
fn numbers_go_once_a_day_and_count_what_is_new() {
    let (dsn, rx) = server();
    let dir = TempDir::new().unwrap();
    let t = Telemetry::to(&dsn, dir.path().into());
    let line = |ts: u64, bytes: u64| {
        format!(
            r#"{{"ts":{ts},"mode":"auto","resource":"dir /secret/wt/target","owner":"local_secret","rule":"artifacts-stale","action":"delete","result":"deleted","reason":"secret","bytes":{bytes},"kind":"dir","name":"/secret/wt/target","effect":"done"}}"#
        )
    };
    let log = dir.path().join("log.jsonl");
    let lines = [
        line(NOW - 2 * DAY, 100),
        line(NOW - 60, 7),
        line(NOW + 60, 30),
    ];
    fs::write(&log, lines.join("\n") + "\n").unwrap();
    let history = || ghostsweep::log::history(&log);

    t.daily(history, NOW);
    t.daily(|| panic!("not due"), NOW + DAY - 1);
    t.daily(history, NOW + DAY);

    let got = all(&rx);
    assert_eq!(got.len(), 2, "{got:?}");
    for (body, bytes) in got.iter().zip(["7", "30"]) {
        assert!(body.contains("\"name\":\"active\""), "{body}");
        let disk = body.split("cleaned.disk_bytes").nth(1).unwrap();
        assert!(disk.contains(&format!("\"value\":{bytes}.0")), "{body}");
        assert!(!body.contains("secret"), "{body}");
    }
}

#[test]
fn a_panic_is_reported_once_a_day_with_its_place_and_without_values() {
    let (dsn, rx) = server();
    let dir = TempDir::new().unwrap();
    Telemetry::to(&dsn, dir.path().into()).watch_panics("ui");
    let fall = |secret: Option<&'static str>| {
        let fallen = std::thread::spawn(move || match secret {
            Some(s) => panic!("cannot read {s}"),
            None => panic!("a plain text"),
        });
        assert!(fallen.join().is_err());
    };
    fall(None);
    fall(None);
    fall(Some("/Users/me/secret"));
    let _ = std::panic::take_hook();

    let got = all(&rx);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].contains("a plain text") && got[0].contains("\"command\":\"ui\""));
    assert!(got[1].contains("(message not sent)") && !got[1].contains("secret"));
    for body in &got {
        assert!(body.contains("tests/telemetry.rs") && body.contains("\"lineno\":"));
        assert!(!body.contains("server_name"), "{body}");
    }
}

#[test]
fn a_problem_without_a_network_costs_little_time() {
    let dir = TempDir::new().unwrap();
    let t = Telemetry::to("http://key@127.0.0.1:1/1", dir.path().into());
    let started = std::time::Instant::now();
    t.problem(&Problem::default(), "run");
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// One pass as the timer starts it, on a computer without sessions.
fn pass(home: &Path, dsn: &str, more: &[(&str, &str)]) {
    let config = home.join("config.toml");
    let out = Command::new(BIN)
        .args([
            "run",
            "--timer",
            "--no-docker",
            "--only-under",
            "4294967295",
            "--config",
        ])
        .arg(&config)
        .envs([
            ("HOME", home),
            ("USERPROFILE", home),
            ("LOCALAPPDATA", home),
        ])
        .envs([("APPDATA", home), ("XDG_STATE_HOME", home)])
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("DO_NOT_TRACK")
        .env("GHOSTSWEEP_SENTRY_DSN", dsn)
        .envs(more.iter().copied())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains("Summary"),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_pass_sends_nothing_when_the_person_said_no() {
    let (dsn, rx) = server();
    let home = TempDir::new().unwrap();
    let config = home.path().join("config.toml");

    fs::write(&config, "telemetry = false\n").unwrap();
    pass(home.path(), &dsn, &[]);
    fs::write(&config, "").unwrap();
    pass(home.path(), &dsn, &[("DO_NOT_TRACK", "1")]);
    pass(home.path(), "", &[]);
    assert_eq!(all(&rx), [""; 0]);

    pass(home.path(), &dsn, &[]);
    pass(home.path(), &dsn, &[]);
    let got = all(&rx);
    assert_eq!(got.len(), 1, "{got:?}");
    let name = home.path().file_name().unwrap().to_str().unwrap();
    assert!(
        got[0].contains("active") && !got[0].contains(name),
        "{got:?}"
    );
    println!("{}", got[0]);
}
