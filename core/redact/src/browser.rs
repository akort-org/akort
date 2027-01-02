use crate::names::is_auth_scheme;
use crate::{BearerPrefixes, REDACTED_UPPERCASE, redact_bearers};

const REDACTED_QUERY_VALUE: &str = "%5BREDACTED%5D";
const URL_HEADERS: [&str; 6] = [
    "url",
    "referer",
    "referrer",
    "location",
    "href",
    "document_url",
];
const SENSITIVE_HEADER_PARTS: [&str; 12] = [
    "auth",
    "token",
    "secret",
    "cookie",
    "session",
    "apikey",
    "api-key",
    "api_key",
    "csrf",
    "xsrf",
    "credential",
    "password",
];
const SENSITIVE_QUERY_PARAMS: [&str; 17] = [
    "code",
    "id_token",
    "refresh_token",
    "client_secret",
    "jwt",
    "session_id",
    "token",
    "access_token",
    "api_key",
    "apikey",
    "key",
    "secret",
    "auth",
    "password",
    "session",
    "sig",
    "signature",
];

/// Whether a header of this name holds a secret, whatever its value looks like.
pub fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SENSITIVE_HEADER_PARTS
        .iter()
        .any(|part| lower.contains(part))
}

/// The value of header `name` as it may be shown.
pub fn redact_header(name: &str, value: &str, prefixes: BearerPrefixes<'_>) -> String {
    if is_sensitive_header(name) || is_credential_value(value, prefixes) {
        REDACTED_UPPERCASE.to_owned()
    } else if URL_HEADERS
        .iter()
        .any(|header| name.eq_ignore_ascii_case(header))
    {
        redact_url(value, prefixes)
    } else {
        redact_bearers(value, prefixes).into_owned()
    }
}

fn is_credential_value(value: &str, prefixes: BearerPrefixes<'_>) -> bool {
    let trimmed = value.trim();
    let scheme_credential = trimmed
        .split_once(char::is_whitespace)
        .is_some_and(|(scheme, rest)| is_auth_scheme(scheme) && !rest.trim().is_empty());
    scheme_credential || prefixes.0.iter().any(|prefix| trimmed.contains(prefix))
}

/// A query parameter name percent- and `+`-decoded and lowercased, so `to%6Ben` matches `token`.
fn query_key(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten()
            .and_then(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok());
        match (escaped, bytes[i]) {
            (Some(byte), _) => {
                decoded.push(byte);
                i += 3;
            }
            (None, b'+') => {
                decoded.push(b' ');
                i += 1;
            }
            (None, byte) => {
                decoded.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded)
        .trim()
        .to_ascii_lowercase()
}

/// Drops URL userinfo (also on schemeless `//user@host`) and masks sensitive query parameter values.
pub fn redact_url(raw: &str, prefixes: BearerPrefixes<'_>) -> String {
    let (before_fragment, fragment) = match raw.split_once('#') {
        Some((head, tail)) => (head, Some(tail)),
        None => (raw, None),
    };
    let (base, query) = match before_fragment.split_once('?') {
        Some((head, tail)) => (head, Some(tail)),
        None => (before_fragment, None),
    };
    let split = base
        .split_once("://")
        .map(|(scheme, rest)| (format!("{scheme}://"), rest))
        .or_else(|| base.strip_prefix("//").map(|rest| ("//".to_owned(), rest)));
    let mut out = match split {
        Some((prefix, rest)) => {
            let authority_end = rest.find(['/', '\\']).unwrap_or(rest.len());
            let (authority, path) = rest.split_at(authority_end);
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            format!("{prefix}{host}{path}")
        }
        None => base.to_owned(),
    };
    if let Some(query) = query {
        out.push('?');
        out.push_str(&redact_kv_pairs(query));
    }
    if let Some(fragment) = fragment {
        out.push('#');
        if fragment.contains('=') {
            out.push_str(&redact_kv_pairs(fragment));
        } else {
            out.push_str(fragment);
        }
    }
    redact_bearers(&out, prefixes).into_owned()
}

fn redact_kv_pairs(segment: &str) -> String {
    segment
        .split('&')
        .map(|pair| {
            let key = pair.split_once('=').map_or(pair, |(key, _)| key);
            if SENSITIVE_QUERY_PARAMS.contains(&query_key(key).as_str()) {
                format!("{key}={REDACTED_QUERY_VALUE}")
            } else {
                pair.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}
