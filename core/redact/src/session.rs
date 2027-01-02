use serde_json::Value;

use crate::matcher::Offsets;
use crate::names::is_sensitive_field;
use crate::{BearerPrefixes, REDACTED, fields, redact_bearers, shapes, spans};

/// Redacted text, and whether nothing in it was cut off or malformed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Scrubbed {
    pub text: String,
    /// `false` if a secret may still be visible; such text must stay private.
    pub complete: bool,
}

/// Hides private keys, bearers, URL logins, sensitive fields and credential shapes in text from another program.
pub fn redact_session_text(text: &str, prefixes: BearerPrefixes<'_>) -> Scrubbed {
    let keys = redact_private_keys(text);
    let without_bearers = redact_bearers(&keys.text, prefixes);
    let without_logins = redact_url_logins(&without_bearers);
    let fields = fields::redact_fields(&without_logins, prefixes);
    let shaped = shapes::credential_spans(&fields.text, &Offsets::default(), false);
    Scrubbed {
        text: spans::replace(&fields.text, shaped, REDACTED).into_owned(),
        complete: keys.complete && fields.complete,
    }
}

/// Hides PEM private keys; one without its closing line is hidden to the end and reported as incomplete.
fn redact_private_keys(text: &str) -> Scrubbed {
    const BEGIN: &str = "-----BEGIN ";
    const PRIVATE_KEY: &str = "PRIVATE KEY-----";
    const END: &str = "-----END ";

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(begin) = rest.find(BEGIN) {
        let block = &rest[begin..];
        let (header, body) = block.split_at(block.find('\n').unwrap_or(block.len()));
        if !header.contains(PRIVATE_KEY) {
            let (kept, after) = rest.split_at(begin + BEGIN.len());
            out.push_str(kept);
            rest = after;
            continue;
        }
        out.push_str(&rest[..begin]);
        out.push_str(REDACTED);
        let after_key = body.find(END).and_then(|end| {
            let footer = &body[end..];
            let marker = footer.find(PRIVATE_KEY)?;
            Some(&footer[marker + PRIVATE_KEY.len()..])
        });
        let Some(after_key) = after_key else {
            return Scrubbed {
                text: out,
                complete: false,
            };
        };
        rest = after_key;
    }
    out.push_str(rest);
    Scrubbed {
        text: out,
        complete: true,
    }
}

fn redact_url_logins(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme) = rest.find("://") {
        let (kept, after) = rest.split_at(scheme + "://".len());
        out.push_str(kept);
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | ')'))
            .unwrap_or(after.len());
        let (authority, tail) = after.split_at(end);
        match authority.rfind('@') {
            Some(at) => {
                out.push_str(REDACTED);
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// Hides every value under a sensitive key and redacts the other strings as text; `false` if one was incomplete.
pub(crate) fn redact_json(value: &mut Value, prefixes: BearerPrefixes<'_>) -> bool {
    match value {
        Value::Object(map) => {
            let mut complete = true;
            for (key, field) in map.iter_mut() {
                if !is_sensitive_field(key) {
                    complete &= redact_json(field, prefixes);
                } else if holds_something(field) {
                    *field = Value::from(REDACTED);
                }
            }
            complete
        }
        Value::Array(items) => {
            let mut complete = true;
            for item in items {
                complete &= redact_json(item, prefixes);
            }
            complete
        }
        Value::String(text) => {
            let scrubbed = redact_session_text(text, prefixes);
            *text = scrubbed.text;
            scrubbed.complete
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
    }
}

fn holds_something(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(_) => false,
        Value::Number(_) => true,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}
