// SPDX-License-Identifier: AGPL-3.0-only
//! The exact environment variables that may be stored, each only with a value of its own kind.

use super::plain::plain;

const AREAS: [&str; 10] = [
    "Africa",
    "America",
    "Antarctica",
    "Arctic",
    "Asia",
    "Atlantic",
    "Australia",
    "Europe",
    "Indian",
    "Pacific",
];

/// Decided by name alone, so the value of any other variable is never looked at.
pub(super) fn is_listed(name: &str) -> bool {
    kind(name).is_some()
}

pub(super) fn plain_variable(name: &str, value: &str) -> bool {
    kind(name).is_some_and(|shaped| shaped(value)) && plain(value)
}

fn kind(name: &str) -> Option<fn(&str) -> bool> {
    Some(match name {
        "PATH" => |value| value.split(':').all(is_directory),
        "HOME" => is_directory,
        "NODE_ENV" => |value| {
            matches!(
                value,
                "production" | "development" | "test" | "staging" | "local"
            )
        },
        "NO_COLOR" => |value| matches!(value, "0" | "1" | "true" | "false"),
        "RUST_LOG" => |value| value.split(',').all(is_log_filter),
        "TZ" => is_time_zone,
        "LANG" | "LC_ALL" | "LC_CTYPE" | "LC_MESSAGES" | "LC_COLLATE" | "LC_NUMERIC"
        | "LC_TIME" | "LC_MONETARY" => is_locale,
        _ => return None,
    })
}

fn is_directory(value: &str) -> bool {
    value.starts_with('/')
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b'+')
        })
}

fn is_log_filter(part: &str) -> bool {
    let (target, level) = match part.split_once('=') {
        Some((target, level)) => (Some(target), level),
        None => (None, part),
    };
    let module = |name: &str| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || matches!(b, b'_' | b'-'))
    };
    matches!(level, "off" | "error" | "warn" | "info" | "debug" | "trace")
        && target.is_none_or(|target| target.split("::").all(module))
}

/// `UTC`, `Etc/GMT+3` or `America/Argentina/Buenos_Aires`.
fn is_time_zone(value: &str) -> bool {
    let name = value.strip_prefix("Etc/").unwrap_or(value);
    let offset = |hours: &str| {
        hours.strip_prefix(['+', '-']).is_some_and(|hours| {
            matches!(hours.len(), 1 | 2) && hours.bytes().all(|b| b.is_ascii_digit())
        })
    };
    let place = |part: &str| {
        part.len() <= 20
            && part.starts_with(|c: char| c.is_ascii_uppercase())
            && part
                .split(['_', '-'])
                .all(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphabetic()))
    };
    matches!(name, "UTC" | "GMT")
        || name.strip_prefix("GMT").is_some_and(offset)
        || value
            .split_once('/')
            .is_some_and(|(area, places)| AREAS.contains(&area) && places.split('/').all(place))
}

/// `C`, `POSIX`, `tr` or `en_US`, with an optional UTF-8 suffix.
fn is_locale(value: &str) -> bool {
    let place = ["UTF-8", "utf-8", "UTF8", "utf8"]
        .iter()
        .find_map(|encoding| value.strip_suffix(encoding)?.strip_suffix('.'))
        .unwrap_or(value);
    let (language, country) = match place.split_once('_') {
        Some((language, country)) => (language, Some(country)),
        None => (place, None),
    };
    matches!(place, "C" | "POSIX")
        || (matches!(language.len(), 2 | 3)
            && language.bytes().all(|b| b.is_ascii_lowercase())
            && country.is_none_or(|country| {
                country.len() == 2 && country.bytes().all(|b| b.is_ascii_uppercase())
            }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listed_name_needs_a_value_of_its_kind() {
        for (name, value) in [
            (
                "PATH",
                "/usr/local/bin:/usr/bin:/home/me/.nvm/versions/node/v20.11.0/bin",
            ),
            ("HOME", "/home/me"),
            ("NODE_ENV", "production"),
            ("NO_COLOR", "1"),
            ("RUST_LOG", "info,hyper=warn,my_crate::net=trace"),
            ("TZ", "UTC"),
            ("TZ", "Etc/GMT+3"),
            ("TZ", "Europe/Istanbul"),
            ("TZ", "America/Port-au-Prince"),
            ("LC_ALL", "C.UTF-8"),
            ("LANG", "en_US.UTF-8"),
            ("LANG", "tr"),
        ] {
            assert!(plain_variable(name, value), "{name}={value}");
        }
        for (name, value) in [
            ("LC_TOKEN", "C"),
            ("LC_", "C"),
            ("path", "/bin"),
            ("PATH", "/bin:"),
            ("PATH", "/bin:hunter2"),
            ("PATH", "/bin:/sk-abcdefgh"),
            ("PATH", "/bin:/a b"),
            ("HOME", "/a:/b"),
            ("HOME", "/a\u{200b}b"),
            ("NODE_ENV", "hunter2"),
            ("NO_COLOR", "hunter2"),
            ("RUST_LOG", "hunter2"),
            ("RUST_LOG", "hunter2=info"),
            ("RUST_LOG", "Secret=info"),
            ("RUST_LOG", "a=b=info"),
            ("RUST_LOG", "a:b=info"),
            ("RUST_LOG", "=info"),
            ("TZ", "secret"),
            ("TZ", "Etc/Secret"),
            ("TZ", "GMT+123"),
            ("TZ", "Europe"),
            ("TZ", "Europe/secret"),
            ("LC_ALL", "abcd"),
            ("LANG", "C_US"),
            ("LANG", "en_us"),
            ("LANG", "C.secret"),
            ("LANG", ""),
        ] {
            assert!(!plain_variable(name, value), "{name}={value}");
        }
    }
}
