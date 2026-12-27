//! Text for people: cut to a width, shortened, without secrets and without what
//! controls a terminal.

use std::borrow::Cow;

use ratatui::style::Style;
use ratatui::text::Span;

use crate::os::home_dir;

/// `text` without what would control the terminal instead of being shown:
/// escape sequences, line breaks, and characters that reverse the text after them.
pub fn printable(text: &str) -> Cow<'_, str> {
    let controls = |c: char| {
        c.is_control()
            || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if !text.contains(controls) {
        return Cow::Borrowed(text);
    }
    let shown = |c: char| match c {
        c if !controls(c) => c,
        c if c.is_whitespace() => ' ',
        _ => char::REPLACEMENT_CHARACTER,
    };
    Cow::Owned(text.chars().map(shown).collect())
}

/// How many cells of a terminal `text` takes: an emoji or a CJK letter takes two.
pub fn cells(text: &str) -> usize {
    Span::raw(text).width()
}

/// `text` cut to `width` cells, ending in `…` when it was longer.
pub fn fit(text: &str, width: usize) -> String {
    let whole = Span::raw(text);
    if whole.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut left = width.saturating_sub(1);
    for g in whole.styled_graphemes(Style::new()) {
        let cells = Span::raw(g.symbol).width();
        if cells > left {
            break;
        }
        left -= cells;
        out.push_str(g.symbol);
    }
    if width > 0 {
        out.push('…');
    }
    out
}

pub fn tilde(path: &str) -> String {
    match home_dir() {
        Some(h) => match path.strip_prefix(&*h.to_string_lossy()) {
            Some(rest) => format!("~{rest}"),
            None => path.to_string(),
        },
        None => path.to_string(),
    }
}

/// The inverse of [`format_bytes`]: `1.2 GB`, also written `1.2gb`.
pub fn parse_bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, unit) = text.split_at(text.find(|c: char| c.is_ascii_alphabetic())?);
    let power = ["B", "KB", "MB", "GB", "TB"]
        .iter()
        .position(|u| u.eq_ignore_ascii_case(unit))?;
    let number: f64 = number.trim().parse().ok()?;
    (number >= 0.0).then_some((number * 1000f64.powi(power as i32)) as u64)
}

/// `1.2 GB`, `340 MB`, `12 KB`.
pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < UNITS.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", UNITS[i])
    } else {
        format!("{v:.0} {}", UNITS[i])
    }
}

/// Shorten a command line, keeping the program name and the tail, without the
/// secrets in it: the log and the history keep it for good.
pub fn short(cmd: &str, max: usize) -> String {
    let mut cmd = tilde(&hide_secrets(cmd));
    if cmd.chars().count() <= max {
        return cmd;
    }
    // The name comes last in a path, where a long one would be cut.
    let program = cmd.split(' ').next().unwrap_or_default();
    if program.chars().count() > max / 2
        && let Some(name) = program.rfind(['/', '\\'])
    {
        cmd.replace_range(..name, "…");
        if cmd.chars().count() <= max {
            return cmd;
        }
    }
    let chars: Vec<char> = cmd.chars().collect();
    let head: String = chars[..max / 2].iter().collect();
    let tail: String = chars[chars.len() - max / 2..].iter().collect();
    format!("{head}…{tail}")
}

/// Names of options, variables, fields and headers that hold a secret end in one of these.
const SECRET_NAMES: [&str; 26] = [
    "password",
    "passwd",
    "pass",
    "passphrase",
    "passcode",
    "pwd",
    "secret",
    "secretbase",
    "secrets",
    "token",
    "credential",
    "credentials",
    "apikey",
    "accesskey",
    "secretkey",
    "secretkeybase",
    "privatekey",
    "authkey",
    "signingkey",
    "encryptionkey",
    "masterkey",
    "sessionkey",
    "accountkey",
    "signature",
    "cookie",
    "authorization",
];

/// What tokens of well-known services begin with, and how long they are at least.
const TOKENS: [(&str, usize); 24] = [
    ("ghp_", 20),
    ("gho_", 20),
    ("ghu_", 20),
    ("ghs_", 20),
    ("ghr_", 20),
    ("github_pat_", 20),
    ("glpat-", 16),
    ("sk-", 20),
    ("sk_live_", 16),
    ("sk_test_", 16),
    ("rk_live_", 16),
    ("whsec_", 16),
    ("xoxb-", 16),
    ("xoxp-", 16),
    ("xoxa-", 16),
    ("xoxs-", 16),
    ("xapp-", 16),
    ("AKIA", 20),
    ("ASIA", 20),
    ("AIza", 30),
    ("ya29.", 20),
    ("npm_", 30),
    ("hf_", 20),
    ("eyJ", 30),
];

/// Programs whose short option takes a password: `mysql -px`, `redis-cli -a x`.
/// The last column tells whether the password may be the next word: `mysql -p db`
/// asks for it.
const PASSWORD_OPTIONS: [(&str, &str, bool); 11] = [
    ("mysql", "-p", false),
    ("mysqldump", "-p", false),
    ("mysqladmin", "-p", false),
    ("mariadb", "-p", false),
    ("sshpass", "-p", true),
    ("mongosh", "-p", true),
    ("redis-cli", "-a", true),
    ("mongodump", "-p", true),
    ("mongorestore", "-p", true),
    // `docker login -p x`
    ("login", "-p", true),
    ("curl", "-b", true),
];

fn is_secret_name(name: &str) -> bool {
    let letters = name.chars().filter(|c| c.is_ascii_alphanumeric());
    let name = letters.collect::<String>().to_lowercase();
    // The working directory, not a password.
    !["pwd", "oldpwd"].contains(&name.as_str()) && SECRET_NAMES.iter().any(|s| name.ends_with(s))
}

/// A command line with `***` in place of the secrets that can be told by the
/// word before them (`--password x`, `Bearer x`, `-u user:x`), by their name
/// (`API_KEY=x`, `"token":"x"`), by their place in a URL (`scheme://user:x@host`)
/// or by how they look themselves (`ghp_…`, a long random string).
pub fn hide_secrets(cmd: &str) -> String {
    let quoted = |c| c == '"' || c == '\'';
    let mut out = String::new();
    let mut before = "";
    // After `Bearer`, or after `Basic` in a header.
    let mut is_next = false;
    let mut in_cookie = false;
    // The quote that ends a secret of several words.
    let mut until = None;
    let mut password_option = None;
    let mut rest = cmd;
    for part in cmd.split_inclusive(char::is_whitespace) {
        rest = &rest[part.len()..];
        let word = part.trim_end();
        let space = &part[word.len()..];
        if until.is_some() {
            until = until.filter(|quote| !word.contains(*quote));
            continue;
        }
        if word.is_empty() {
            out.push_str(part);
            continue;
        }
        // An apostrophe in prose opens nothing: it must be closed on its line.
        let open = |value: &str| {
            let line = rest.lines().next().unwrap_or_default();
            open_quote(value).filter(|q| !space.contains('\n') && line.contains(*q))
        };
        let bare = word.trim_matches(quoted);
        let option = before.trim_matches(quoted);
        let named = (option.starts_with('-') || option.ends_with(':')) && is_secret_name(option);
        let header = option.to_lowercase();
        in_cookie |= named && header.ends_with("cookie:");
        let is_scheme = {
            let word = bare.to_lowercase();
            ["bearer", "aws_secret_access_key"].contains(&word.as_str())
                || named && ["basic", "digest", "token"].contains(&word.as_str())
        };
        let glued = password_option
            .filter(|(o, _): &(&str, bool)| word.starts_with(*o) && word.len() > o.len());
        let hidden =
            is_next || named && !is_scheme || password_option.is_some_and(|o| o == (option, true));
        // `Cookie: a=x; b=y`, and `Authorization: ApiKey x` with a scheme that is not known.
        in_cookie &= hidden;
        let goes_on = match in_cookie {
            true => bare.ends_with(';'),
            false => {
                let next = rest.split_whitespace().next().unwrap_or_default();
                named
                    && header.ends_with("authorization:")
                    && word.ends_with(char::is_alphabetic)
                    && bare.chars().all(|c| c.is_alphabetic() || c == '-')
                    && !next.starts_with('-')
                    && !next.contains("://")
            }
        };
        let shown = if hidden {
            until = open(word);
            "***".into()
        } else if let Some((o, _)) = glued {
            until = open(&word[o.len()..]);
            format!("{o}***")
        } else {
            let mut shown = hide_url_password(word);
            // `curl -su me:x`
            let short = option.starts_with('-') && !option.starts_with("--");
            let is_curl = password_option.is_some_and(|(o, _)| o == "-b");
            let login = match word {
                _ if word.contains("://") => None,
                _ if option == "-u" || option == "--user" => Some(word),
                _ if is_curl && short && option.ends_with('u') => Some(word),
                _ if is_curl && word.starts_with("-u") => Some(word),
                _ => word.strip_prefix("--user="),
            };
            if let Some(colon) = login.and_then(|l| l.find(':').map(|at| word.len() - l.len() + at))
            {
                shown = format!("{}:***", &word[..colon]);
            }
            if let Some(at) = secret_value(&shown) {
                until = open(&shown[at..]);
                shown.replace_range(at.., "***");
            }
            hide_tokens(&shown)
        };
        // Past the password, and in the next command of a shell line.
        if glued.is_some() || hidden || word.ends_with([';', '&', '|']) {
            password_option = None;
        }
        let program = bare.rsplit(['/', '\\']).next();
        if let Some((_, o, next)) = PASSWORD_OPTIONS.iter().find(|(p, ..)| Some(*p) == program) {
            password_option = Some((*o, *next));
        }
        out.push_str(&shown);
        out.push_str(space);
        is_next = is_scheme || goes_on;
        before = word;
    }
    out
}

/// The quote that `word` opens and does not close.
fn open_quote(word: &str) -> Option<char> {
    let quote = word.chars().next().filter(|c| "\"'".contains(*c))?;
    (!word[1..].contains(quote)).then_some(quote)
}

/// Where the value begins in `NAME=x`, `?token=x` or `{"token":"x"}`.
fn secret_value(word: &str) -> Option<usize> {
    let is_key = |name: &str| {
        let start = name.rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
        let name = &name[start.map_or(0, |i| i + 1)..];
        // `STRIPE_KEY=x`
        name.ends_with("_KEY") && !name.contains(|c: char| c.is_ascii_lowercase())
    };
    word.match_indices(['=', ':'])
        .find(|(at, sign)| {
            let (name, value) = (&word[..*at], &word[at + 1..]);
            // `-v ./secrets:/run/secrets`
            let is_path = *sign == ":" && value.starts_with('/');
            !value.is_empty() && !is_path && (is_secret_name(name) || *sign == "=" && is_key(name))
        })
        .map(|(at, _)| at + 1)
}

/// `***` in place of what looks like a secret itself.
fn hide_tokens(word: &str) -> String {
    let in_token = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
    let mut out = String::new();
    for run in word.split_inclusive(|c| !in_token(c)) {
        let token = run.trim_end_matches(|c| !in_token(c));
        let has_digit = token.contains(|c: char| c.is_ascii_digit());
        // `arm64-v8a` and `sk-learn-example` are words joined by `-`.
        let is_words = |part: &str| part.split(['-', '_']).all(|w| w.len() < 12);
        let known = |(start, least): &(&str, usize)| {
            let words = *start == "sk-" && is_words(token);
            token.starts_with(start) && token.len() >= *least && has_digit && !words
        };
        let random = |part: &str| {
            let has = |is: fn(&char) -> bool| part.chars().filter(is).count();
            part.len() >= 32
                && !is_words(part)
                && has(char::is_ascii_digit) >= 4
                && has(char::is_ascii_uppercase) >= 4
                && has(char::is_ascii_lowercase) >= 4
        };
        match TOKENS.iter().any(known) || token.split('.').any(random) {
            true => out.push_str("***"),
            false => out.push_str(token),
        }
        out.push_str(&run[token.len()..]);
    }
    out
}

/// `postgres://app:x@host/db` → `postgres://app:***@host/db`.
fn hide_url_password(word: &str) -> String {
    let hidden = || {
        let (scheme, rest) = word.split_once("://")?;
        let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (login, _) = rest[..host_end].rsplit_once('@')?;
        let Some((user, _)) = login.split_once(':') else {
            // `https://token@host`; the user of `ssh://git@host` is no secret.
            let of_web = scheme.ends_with("http") || scheme.ends_with("https");
            return of_web.then(|| format!("{scheme}://***{}", &rest[login.len()..]));
        };
        Some(format!("{scheme}://{user}:***{}", &rest[login.len()..]))
    };
    hidden().unwrap_or_else(|| word.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_in_a_command_are_hidden() {
        for (command, shown) in [
            (
                "mysql --password x1 --host db",
                "mysql --password *** --host db",
            ),
            ("app --token=x1 -v", "app --token=*** -v"),
            (
                "env API_KEY=x1 GITHUB_TOKEN=x2 run",
                "env API_KEY=*** GITHUB_TOKEN=*** run",
            ),
            ("curl -u me:x1 http://h", "curl -u me:*** http://h"),
            ("curl --user me:x1:x2 h", "curl --user me:*** h"),
            (
                "psql postgres://me:x@1@h:5/db",
                "psql postgres://me:***@h:5/db",
            ),
            ("app --db=redis://:x1@h", "app --db=redis://:***@h"),
            (
                "curl https://h/a?b=1&token=x1",
                "curl https://h/a?b=1&token=***",
            ),
            (
                "curl https://me:x1@h/?token=x2",
                "curl https://me:***@h/?token=***",
            ),
            (
                "curl -H 'Authorization: Bearer x1' h",
                "curl -H 'Authorization: Bearer *** h",
            ),
            ("curl -H \"X-Api-Key: x1\"", "curl -H \"X-Api-Key: ***"),
            ("sh -c a\n--password  x1\tb", "sh -c a\n--password  ***\tb"),
            (
                "curl -H 'Authorization: Basic x1' h",
                "curl -H 'Authorization: Basic *** h",
            ),
            (
                "curl -H 'authorization: x1' h",
                "curl -H 'authorization: *** h",
            ),
            (
                "curl -d {\"password\":\"x1\",\"a\":1} h",
                "curl -d {\"password\":*** h",
            ),
            ("curl -d '{\"token\": \"x1\"}'", "curl -d '{\"token\": ***"),
            ("app --password 'x1 x2 x3' -v", "app --password *** -v"),
            ("PASSWORD=\"x1 x2\" app", "PASSWORD=*** app"),
            (
                "MYSQL_PWD=x1 SECRET_KEY_BASE=x2 app",
                "MYSQL_PWD=*** SECRET_KEY_BASE=*** app",
            ),
            (
                "/usr/bin/mysql -u me -px1 db",
                "/usr/bin/mysql -u me -p*** db",
            ),
            ("sshpass -p x1 ssh -p 22 h", "sshpass -p *** ssh -p 22 h"),
            ("redis-cli -h db -a x1 ping", "redis-cli -h db -a *** ping"),
            ("app ghp_abcdefghij0123456789", "app ***"),
            (
                "git clone https://glpat-abcdefgh01234567@h/a",
                "git clone https://***@h/a",
            ),
            ("app --id=AKIAABCDEFGH01234567", "app --id=***"),
            ("app Zk3vQ9xLm2Tt7RbW8yPd4HsJ6nFcA1eU", "app ***"),
            ("app --id Zk3vQ9xLm2Tt7RbW8yPd4HsJ6nFcA1eU", "app --id ***"),
            (
                "curl -H 'Cookie: a=x1; b=x2' http://h",
                "curl -H 'Cookie: *** *** http://h",
            ),
            (
                "curl -H Cookie: a=x1; b=x2 http://h",
                "curl -H Cookie: *** *** http://h",
            ),
            (
                "curl -H Authorization: ApiKey x1 http://h",
                "curl -H Authorization: *** *** http://h",
            ),
            (
                "curl -H Authorization: secret http://h",
                "curl -H Authorization: *** http://h",
            ),
            ("curl -ume:x1 h", "curl -ume:*** h"),
            ("curl -su me:x1 h", "curl -su me:*** h"),
            ("curl --user=me:x1 h", "curl --user=me:*** h"),
            ("curl -b sid=x1 h", "curl -b *** h"),
            ("docker login -u me -p x1 h", "docker login -u me -p *** h"),
            ("mongodump -u me -p x1", "mongodump -u me -p ***"),
            ("git clone https://x1@h/a", "git clone https://***@h/a"),
            ("env STRIPE_KEY=x1 app", "env STRIPE_KEY=*** app"),
            (
                "aws configure set aws_secret_access_key x1",
                "aws configure set aws_secret_access_key ***",
            ),
            // The word after a secret option may be a secret option itself.
            ("app --token --password x1", "app --token *** ***"),
        ] {
            assert_eq!(short(command, 200), shown);
        }
    }

    #[test]
    fn a_command_without_secrets_stays_as_it_is() {
        for command in [
            "node server.js --max-tokens 100 --tokenizer=x",
            "python -u script.py",
            "curl http://localhost:3000/@vite/client",
            "git clone ssh://git@host/a.git",
            "vite  --port 3000\t--host",
            "cat token password",
            "env PWD=/a/b OLDPWD=/a node x.js",
            "mysql -u me -p db",
            "ssh -p 22 h",
            "git show 4ca307c0f1e2d3c4b5a69788796a5b4c3d2e1f00",
            "sim 7A1C9D3E-52B4-4F60-8E9A-0B1C2D3E4F5A",
            "docker run -p 80:80 sk-learn-pipeline-example:2",
            "node /p/550e8400-e29b-41d4-a716-446655440000/a.js",
            "mysql -u me -p my_database",
            "mysql -u me -p \"база\"",
            "mysql -p 😀x",
            "sh -c brew services stop mysql && mkdir -p/tmp/a -p /tmp/b",
            "docker run -v ./secrets:/run/secrets --volume=$PWD:/app node",
            "emulator -avd Pixel_9_Pro_XL_API_36_GooglePlay_arm64-v8a",
            "sk-learn-pipeline-example-2 run",
            // One letter less than what is taken for a random string.
            "app Zk3vQ9xLm2Tt7RbW8yPd4HsJ6nFcA1e",
        ] {
            assert_eq!(short(command, 200), command);
        }
    }

    #[test]
    fn a_quote_that_is_not_closed_hides_only_the_word_after_it() {
        for (output, shown) in [
            (
                "invalid token: 'abc is open\nstopped 'db'",
                "invalid token: *** is open\nstopped 'db'",
            ),
            (
                "password=\" missing\nremoved \"net\"",
                "password=*** missing\nremoved \"net\"",
            ),
            ("password='\nremoved 'net'", "password=***\nremoved 'net'"),
        ] {
            assert_eq!(hide_secrets(output), shown);
        }
    }

    #[test]
    fn a_secret_is_hidden_before_the_command_is_cut() {
        let long = format!("app {} --password hunter2", "x".repeat(100));
        assert!(short(&long, 40).ends_with("--password ***"));
    }

    #[test]
    fn a_shortened_command_still_names_its_program() {
        let sdk = "/opt/homebrew/share/android-commandlinetools/emulator/qemu/darwin-aarch64";
        let emulator = format!("{sdk}/qemu-system-aarch64-headless -avd a -no-window -no-audio");
        for (max, shown) in [
            (
                80,
                "…/qemu-system-aarch64-headless -avd a -no-window -no-audio",
            ),
            (50, "…/qemu-system-aarch64-hea…vd a -no-window -no-audio"),
        ] {
            assert_eq!(short(&emulator, max), shown);
        }
        assert_eq!(short("node /a/b.js", 80), "node /a/b.js");
    }

    #[test]
    fn printable_text_cannot_control_the_terminal() {
        assert_eq!(
            printable("a\x1b[2J\r\n\u{202e}b\u{2066}\u{9b}"),
            "a\u{fffd}[2J  \u{fffd}b\u{fffd}\u{fffd}"
        );
        let plain = "日本語 العربية 👨‍👩‍👧 «x» …";
        assert!(matches!(printable(plain), Cow::Borrowed(p) if p == plain));
    }
}
