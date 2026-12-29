// SPDX-License-Identifier: AGPL-3.0-only
//! Decides whether a text is provably not a credential. A false alarm only means manual setup.

use crate::import::source::{is_sensitive_key_name, scrub_session_text};

const MAX_VALUE_BYTES: usize = 2048;
const MAX_NAME_BYTES: usize = 128;
const MAX_SLUG_BYTES: usize = 40;
const REDACTED: &str = "[redacted]";
/// Compared without case.
const TOKEN_PREFIXES: [&str; 23] = [
    "sk-",
    "sk_",
    "pk_",
    "rk_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "xapp-",
    "tok_",
    "npm_",
    "pypi-",
    "hf_",
    "whsec_",
    "shpat_",
    "lin_api_",
];
/// Compared with case.
const CASED_TOKEN_PREFIXES: [&str; 6] = ["AKIA", "ASIA", "AIza", "eyJ", "SG.", "ya29."];
const MIN_AFTER_PREFIX: usize = 4;

pub(super) fn plain(text: &str) -> bool {
    if text.is_empty()
        || text.len() > MAX_VALUE_BYTES
        || text.contains(|c: char| c.is_control() || matches!(c, '%' | '\\'))
        || text.contains(REDACTED)
        || has_token_prefix(text)
        || token_like(text)
    {
        return false;
    }
    let scrubbed = scrub_session_text(text);
    scrubbed.fully_scrubbed && scrubbed.text == text
}

/// The shared scrub compares prefixes only at the start of a run that includes `/`, `.` and `-`.
fn has_token_prefix(text: &str) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len())
        .filter(|at| *at == 0 || !bytes[at - 1].is_ascii_alphanumeric())
        .any(|at| {
            let rest = &bytes[at..];
            let long_enough = |prefix: &str| rest.len() >= prefix.len() + MIN_AFTER_PREFIX;
            TOKEN_PREFIXES.iter().any(|prefix| {
                long_enough(prefix) && rest[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
            }) || CASED_TOKEN_PREFIXES
                .iter()
                .any(|prefix| long_enough(prefix) && rest.starts_with(prefix.as_bytes()))
        })
}

/// Changes inside a run that words rarely have: lower to upper case, and letter next to digit.
fn switches(run: &str) -> usize {
    run.as_bytes()
        .windows(2)
        .filter(|pair| {
            (pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase())
                || pair[0].is_ascii_digit() != pair[1].is_ascii_digit()
        })
        .count()
}

fn runs(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|run| !run.is_empty())
}

fn token_like(text: &str) -> bool {
    let mut total = 0;
    for run in runs(text) {
        let has = |test: fn(&u8) -> bool| run.as_bytes().iter().any(test);
        let mixed_case = has(u8::is_ascii_lowercase) && has(u8::is_ascii_uppercase);
        let switched = switches(run);
        total += switched;
        if run.len() >= 32
            || (run.len() >= 12 && has(u8::is_ascii_digit))
            || (run.len() >= 16 && mixed_case)
            || switched >= 4
        {
            return true;
        }
    }
    total >= 6
}

/// A server name or key in the characters Akort stores unchanged.
pub(super) fn plain_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && plain(name)
}

/// The title is checked before slugging too, because a slug hides case and separators.
pub(super) fn slug(title: &str) -> Option<String> {
    if !plain(title) {
        return None;
    }
    let dashed: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let mut slug = String::new();
    for word in dashed.split('-').filter(|word| !word.is_empty()) {
        if slug.len() + word.len() >= MAX_SLUG_BYTES {
            break;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(word);
    }
    plain(&slug).then_some(slug)
}

pub(super) fn plain_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let host_chars = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.');
    host.starts_with(|c: char| c.is_ascii_alphanumeric())
        && host.bytes().all(host_chars)
        && port.is_none_or(short_number)
        && (path.is_empty()
            || path
                .strip_suffix('/')
                .unwrap_or(path)
                .split('/')
                .all(plain_segment))
        && plain(host)
        && plain(url)
}

/// Unlike a file path, a URL path often is the credential, so mixed words and long numbers refuse.
fn plain_segment(segment: &str) -> bool {
    let known = |run: &str| {
        let digits = run.bytes().filter(u8::is_ascii_digit).count();
        let letters = run.len() - digits;
        match (digits, letters) {
            (0, _) => true,
            (_, 0) => short_number(run),
            _ => {
                (switches(run) == 1 && letters <= 3)
                    || (run.starts_with('v')
                        && digits <= 3
                        && run.len() <= 8
                        && run.as_bytes()[1].is_ascii_digit())
            }
        }
    };
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
        && !is_sensitive_key_name(segment)
        && runs(segment).all(known)
}

pub(super) fn short_number(text: &str) -> bool {
    (1..=5).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

/// The exact variables that may be stored, each only with a value of its own kind.
pub(super) fn plain_variable(name: &str, value: &str) -> bool {
    let word = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphabetic());
    let shaped = match name {
        "PATH" | "HOME" => value.split(':').all(|dir| dir.starts_with('/')),
        "NODE_ENV" => matches!(
            value,
            "production" | "development" | "test" | "staging" | "local"
        ),
        "NO_COLOR" => matches!(value, "0" | "1" | "true" | "false"),
        "RUST_LOG" => value.split(',').all(|part| {
            let level = part.rsplit_once('=').map_or(part, |(_, level)| level);
            matches!(level, "off" | "error" | "warn" | "info" | "debug" | "trace")
        }),
        "TZ" => value.split('/').all(|part| {
            let (area, offset) = part.split_once(['+', '-']).unwrap_or((part, "0"));
            area.split('_').all(word) && (short_number(offset) || word(offset))
        }),
        "LANG" | "LC_ALL" | "LC_CTYPE" | "LC_MESSAGES" | "LC_COLLATE" | "LC_NUMERIC"
        | "LC_TIME" | "LC_MONETARY" => {
            let (place, encoding) = value.split_once('.').unwrap_or((value, "UTF-8"));
            let (language, country) = place.split_once('_').unwrap_or((place, "US"));
            let known =
                matches!(language, "C" | "POSIX") || (word(language) && language.len() <= 3);
            known
                && word(country)
                && country.len() == 2
                && matches!(encoding, "UTF-8" | "utf8" | "utf-8" | "UTF8")
        }
        _ => false,
    };
    shaped && plain(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_not_plain_wherever_they_start() {
        for text in [
            "acme/sk-abcdefgh",
            "acme/sk-live-secret",
            "a:ghp_abcdefgh",
            "x-GHP_abcdefgh",
            "x.AKIAABCDEFGH",
            "9f86d081884c7d659a2feaa0c55ad015",
            "123e4567-e89b-12d3-a456-426614174000",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCY",
            "a1b2-c3d4-e5f6",
            "ABCDEFGHijklmnop",
            "sk%2Dabcdefgh",
            "\\x73\\x6b",
            "a\nb",
            "x [redacted]",
            "password=hunter2",
            "",
        ] {
            assert!(!plain(text), "{text:?}");
        }
        assert!(!plain(&"ab-".repeat(1000)));
    }

    #[test]
    fn ordinary_texts_are_plain() {
        for text in [
            "@modelcontextprotocol/server-filesystem",
            "@playwright/mcp@0.0.41",
            "/home/me/Projects/myTool/dist/index.js",
            "chrome-devtools-mcp@latest",
            "claude-opus-4-6",
            "gpt-4o-mini-2024-07-18",
            "ghcr.io/github/github-mcp-server",
        ] {
            assert!(plain(text), "{text}");
        }
    }

    #[test]
    fn urls_hold_only_a_plain_host_port_and_path() {
        for url in [
            "https://mcp.linear.app/sse",
            "http://localhost:3000/mcp",
            "http://127.0.0.1:8080",
            "https://mcp.example.com/api/v1beta1/mcp/",
        ] {
            assert!(plain_url(url), "{url}");
        }
        for url in [
            "https://user:pw@mcp.example.com/",
            "https://token@mcp.example.com/",
            "https://mcp.example.com/mcp?x=y",
            "https://mcp.example.com/mcp#x",
            "https://mcp.example.com/%73%6b",
            "https://mcp.example.com/s/hunter2",
            "https://mcp.example.com/s/123456789",
            "https://mcp.example.com/token/abc",
            "https://mcp.example.com/a;b=c",
            "https://mcp.example.com:x/",
            "https://mcp.example.com//a",
            "https://sk-abcdefgh.example.com/",
            "https:///mcp",
            "HTTPS://mcp.example.com",
            "ftp://mcp.example.com",
            "mcp.example.com",
        ] {
            assert!(!plain_url(url), "{url}");
        }
    }

    #[test]
    fn slugs_never_hide_a_credential() {
        assert_eq!(slug("Acme Web (v2)").as_deref(), Some("acme-web-v2"));
        assert_eq!(slug("Ürün").as_deref(), Some("r-n"));
        for title in [
            "Sk-AbCdEfGhIj",
            "sk\u{200b}-abcdefgh",
            "AKIAABCDEFGH",
            "日本",
            "",
        ] {
            assert_eq!(slug(title), None, "{title:?}");
        }
    }

    #[test]
    fn variables_need_a_listed_name_and_a_value_of_its_kind() {
        for (name, value) in [
            ("PATH", "/usr/bin:/bin"),
            ("NODE_ENV", "production"),
            ("RUST_LOG", "info,hyper=warn"),
            ("TZ", "Europe/Istanbul"),
            ("TZ", "Etc/GMT+3"),
            ("LC_ALL", "C.UTF-8"),
            ("LANG", "en_US.UTF-8"),
        ] {
            assert!(plain_variable(name, value), "{name}={value}");
        }
        for (name, value) in [
            ("LC_TOKEN", "C"),
            ("LC_", "C"),
            ("path", "/bin"),
            ("PATH", "/bin:sk-abcdefgh"),
            ("NODE_ENV", "hunter2"),
            ("LC_ALL", "hunter2"),
            ("RUST_LOG", "hunter2"),
            ("TZ", "hunter2"),
            ("NO_COLOR", "hunter2"),
            ("LANG", ""),
        ] {
            assert!(!plain_variable(name, value), "{name}={value}");
        }
    }
}
