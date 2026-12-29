// SPDX-License-Identifier: AGPL-3.0-only
//! Decides whether a text is provably not a credential. A false alarm only means manual setup.

use crate::import::source::{is_sensitive_key_name, scrub_session_text};

const MAX_VALUE_BYTES: usize = 2048;
const MAX_NAME_BYTES: usize = 128;
const MAX_SLUG_BYTES: usize = 40;
/// A date such as 20250929.
const MAX_NUMBER_DIGITS: usize = 8;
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
        || !text
            .bytes()
            .all(|b| (b' '..=b'~').contains(&b) && !matches!(b, b'%' | b'\\'))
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

fn count_digits(text: &str) -> usize {
    text.bytes().filter(u8::is_ascii_digit).count()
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
        let digits = count_digits(run);
        total += switched;
        if run.len() >= 32
            || (run.len() >= 12 && has(u8::is_ascii_digit))
            || (run.len() >= 16 && mixed_case)
            || switched >= 4
            || digits > MAX_NUMBER_DIGITS
            || (digits >= 6 && digits < run.len())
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

/// The title is checked before slugging too, because a slug hides case, separators and other scripts.
pub(super) fn slug(title: &str) -> Option<String> {
    let ascii: String = title.chars().filter(char::is_ascii).collect();
    if !plain(&ascii) {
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
    let is_address = host.parse::<std::net::Ipv4Addr>().is_ok();
    host.starts_with(|c: char| c.is_ascii_alphanumeric())
        && host.bytes().all(host_chars)
        && (is_address || count_digits(host) <= 5)
        && count_digits(path) <= MAX_NUMBER_DIGITS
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
        let digits = count_digits(run);
        match (digits, run.len() - digits) {
            (0, _) => true,
            (_, 0) => short_number(run),
            (1..=3, 1..=3) if switches(run) == 1 => true,
            _ => is_prerelease(run),
        }
    };
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
        && !is_sensitive_key_name(segment)
        && runs(segment).all(known)
}

/// `v1beta1`
fn is_prerelease(run: &str) -> bool {
    let number = |text: &str| text.len() <= 2 && text.bytes().all(|b| b.is_ascii_digit());
    run.strip_prefix('v').is_some_and(|version| {
        ["alpha", "beta", "rc"].iter().any(|stage| {
            version
                .split_once(stage)
                .is_some_and(|(major, minor)| number(major) && number(minor))
        })
    })
}

pub(super) fn short_number(text: &str) -> bool {
    (1..=5).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_real_address_may_be_all_digits_in_a_host() {
        assert!(plain_url("http://192.168.100.200:8080/mcp"));
        assert!(!plain_url("https://12345.67890.12345.67890/mcp"));
    }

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
            "sk\u{200b}-live-secret",
            "/my/ｓｋ",
            "é",
            "a1234567890",
            "AB123456",
            "123456789",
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
            "zQ4x\u{200b}R7wL",
            "",
        ] {
            assert_eq!(slug(title), None, "{title:?}");
        }
    }
}
