//! Daemon-side `read_network_requests` redaction, mirroring `apps/browser-extension/src/core/tools.ts`.

use serde_json::Value;

use akort_daemon_kernel::redact::redact_bearers;

pub const REDACTED_VALUE: &str = "[REDACTED]";
const REDACTED_QUERY_VALUE: &str = "%5BREDACTED%5D";
const HEADER_CONTAINERS: [&str; 3] = ["request_headers", "response_headers", "headers"];
const URL_KEYS: [&str; 6] = [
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
const CREDENTIAL_SCHEMES: [&str; 4] = ["bearer", "basic", "digest", "token"];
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

/// True when the caller explicitly opted out of redaction for this call.
pub fn include_sensitive(arguments: &serde_json::Map<String, Value>) -> bool {
    ["include_sensitive", "include_auth_headers"]
        .iter()
        .any(|key| arguments.get(*key) == Some(&Value::Bool(true)))
}

/// Redacts sensitive headers, URL credentials, sensitive query parameters and Akort bearers in place.
pub fn redact_network_result(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, field) in fields.iter_mut() {
                let key = key.to_ascii_lowercase();
                if HEADER_CONTAINERS.contains(&key.as_str()) {
                    redact_headers(field);
                } else if let (true, Value::String(text)) =
                    (URL_KEYS.contains(&key.as_str()), &mut *field)
                {
                    *text = redact_url(text);
                } else {
                    redact_network_result(field);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_network_result),
        Value::String(text) => *text = redact_bearers(text).into_owned(),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn redact_headers(headers: &mut Value) {
    match headers {
        Value::Object(map) => {
            for (name, value) in map.iter_mut() {
                redact_header(name, value);
            }
        }
        Value::Array(entries) => {
            for entry in entries {
                let Value::Object(pair) = entry else {
                    redact_network_result(entry);
                    continue;
                };
                let name = pair
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                match pair.get_mut("value") {
                    Some(value) => redact_header(&name, value),
                    None => redact_network_result(entry),
                }
            }
        }
        other => redact_network_result(other),
    }
}

fn redact_header(name: &str, value: &mut Value) {
    let lower = name.to_ascii_lowercase();
    let Value::String(text) = value else {
        if SENSITIVE_HEADER_PARTS
            .iter()
            .any(|part| lower.contains(part))
        {
            *value = Value::String(REDACTED_VALUE.into());
        } else {
            redact_network_result(value);
        }
        return;
    };
    if SENSITIVE_HEADER_PARTS
        .iter()
        .any(|part| lower.contains(part))
        || is_credential_value(text)
    {
        *text = REDACTED_VALUE.into();
    } else if URL_KEYS.contains(&lower.as_str()) {
        *text = redact_url(text);
    } else {
        *text = redact_bearers(text).into_owned();
    }
}

fn is_credential_value(value: &str) -> bool {
    let trimmed = value.trim();
    let scheme_credential =
        trimmed
            .split_once(char::is_whitespace)
            .is_some_and(|(scheme, rest)| {
                CREDENTIAL_SCHEMES
                    .iter()
                    .any(|s| scheme.eq_ignore_ascii_case(s))
                    && !rest.trim().is_empty()
            });
    scheme_credential
        || trimmed.contains(akort_daemon_authz::authz::AGENT_TOKEN_PREFIX)
        || trimmed.contains(akort_daemon_authz::authz::BRIDGE_TOKEN_PREFIX)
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
pub fn redact_url(raw: &str) -> String {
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
    redact_bearers(&out).into_owned()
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn redacts_headers_urls_and_bearers() {
        let mut result = json!({
            "requests": [{
                "url": "https://user:pw@api.test/v1?token=abc&page=2&SIG=zz#top",
                "request_headers": {
                    "Authorization": "Bearer abc",
                    "Proxy-Authorization": "Basic Zm9v",
                    "Cookie": "sid=1",
                    "X-Akort-Credential": "akort-bridge:tok:00ff",
                    "Accept": "text/html",
                    "Referer": "https://u@site.test/?access_token=q",
                    "X-Trace": "akort-agent:tok-1:abcdef tail"
                },
                "response_headers": [
                    {"name": "Set-Cookie", "value": "sid=2"},
                    {"name": "Content-Type", "value": "application/json"}
                ],
                "note": "leaked akort-agent:tok-9:0123 here"
            }]
        });
        redact_network_result(&mut result);
        let request = &result["requests"][0];
        assert_eq!(
            request["url"],
            "https://api.test/v1?token=%5BREDACTED%5D&page=2&SIG=%5BREDACTED%5D#top"
        );
        let headers = &request["request_headers"];
        for name in [
            "Authorization",
            "Proxy-Authorization",
            "Cookie",
            "X-Akort-Credential",
        ] {
            assert_eq!(headers[name], REDACTED_VALUE, "{name}");
        }
        assert_eq!(headers["Accept"], "text/html");
        assert_eq!(
            headers["Referer"],
            "https://site.test/?access_token=%5BREDACTED%5D"
        );
        assert_eq!(headers["X-Trace"], REDACTED_VALUE);
        assert_eq!(request["response_headers"][0]["value"], REDACTED_VALUE);
        assert_eq!(request["response_headers"][1]["value"], "application/json");
        assert_eq!(request["note"], "leaked [redacted] here");
    }

    #[test]
    fn encoded_query_names_and_schemeless_userinfo_are_redacted() {
        assert_eq!(
            redact_url("https://api.test/v1?to%6Ben=secret&ACCESS%5Ftoken=a&api+key=k&page=2"),
            "https://api.test/v1?to%6Ben=%5BREDACTED%5D&ACCESS%5Ftoken=%5BREDACTED%5D&api+key=k&page=2"
        );
        assert_eq!(
            redact_url("https://api.test/?%20Token%20=x"),
            "https://api.test/?%20Token%20=%5BREDACTED%5D"
        );
        assert_eq!(
            redact_url("//user:pass@cdn.test/p?sig=1"),
            "//cdn.test/p?sig=%5BREDACTED%5D"
        );
        assert_eq!(redact_url("https://u:p@h.test\\x"), "https://h.test\\x");
        assert_eq!(
            redact_url("https://api.test/cb#access_token=secret_frag&section=top"),
            "https://api.test/cb#access_token=%5BREDACTED%5D&section=top"
        );
        let mut result = json!({ "requests": [{ "url": "//u:pw@h.test/?to%6Ben=s3cr3t" }] });
        redact_network_result(&mut result);
        let text = result.to_string();
        assert!(!text.contains("pw@") && !text.contains("s3cr3t"), "{text}");
    }

    #[test]
    fn opt_out_requires_literal_true() {
        let args = |value: Value| {
            json!({ "include_sensitive": value })
                .as_object()
                .cloned()
                .unwrap()
        };
        assert!(include_sensitive(&args(json!(true))));
        assert!(!include_sensitive(&args(json!("true"))));
        assert!(!include_sensitive(&args(json!(1))));
        assert!(!include_sensitive(&serde_json::Map::new()));
    }
}
