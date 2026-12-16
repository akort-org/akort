// SPDX-License-Identifier: AGPL-3.0-only
//! Secret scrubbing for everything the eval harness writes or surfaces.

pub const REDACTED: &str = "[REDACTED]";

const SECRET_NAME_PARTS: [&str; 6] = ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL", "AUTH"];
const MIN_SECRET_LEN: usize = 8;
const TOKEN_PREFIXES: [&str; 11] = [
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AIza",
    "AKIA",
    "tok_",
];

/// Replaces known secret values and well-known credential shapes with a marker.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Redacts `value` raw and in its JSON-escaped forms (with and without `\/`), as stream-json carries it.
    #[must_use]
    pub fn with_secret(mut self, value: &str) -> Self {
        if value.len() < MIN_SECRET_LEN {
            return self;
        }
        let quoted = serde_json::to_string(value).unwrap_or_default();
        let escaped = quoted.trim_matches('"').to_owned();
        let slashed = escaped.replace('/', "\\/");
        for form in [value.to_owned(), escaped, slashed] {
            if !self.secrets.contains(&form) {
                self.secrets.push(form);
            }
        }
        self.secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        self
    }

    /// Values of variables whose names look like credentials.
    pub fn from_vars(vars: impl IntoIterator<Item = (String, String)>) -> Self {
        vars.into_iter()
            .filter(|(name, _)| {
                let upper = name.to_ascii_uppercase();
                SECRET_NAME_PARTS.iter().any(|part| upper.contains(part))
            })
            .fold(Self::new(), |redactor, (_, value)| {
                redactor.with_secret(&value)
            })
    }

    pub fn from_env() -> Self {
        Self::from_vars(std::env::vars())
    }

    pub fn scrub(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in &self.secrets {
            out = out.replace(secret.as_str(), REDACTED);
        }
        scrub_shapes(&out)
    }
}

const fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
}

fn looks_secret(token: &str) -> bool {
    if token.len() < MIN_SECRET_LEN {
        return false;
    }
    TOKEN_PREFIXES.iter().any(|p| token.starts_with(p))
        || (token.starts_with("eyJ") && token.matches('.').count() >= 2)
}

fn scrub_shapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut token = String::new();
    let mut after_bearer = false;
    let flush = |token: &mut String, out: &mut String, after_bearer: &mut bool| {
        if token.is_empty() {
            return;
        }
        if *after_bearer || looks_secret(token) {
            out.push_str(REDACTED);
        } else {
            out.push_str(token);
        }
        *after_bearer = token.eq_ignore_ascii_case("bearer");
        token.clear();
    };
    for c in text.chars() {
        if is_token_char(c) {
            token.push(c);
        } else {
            flush(&mut token, &mut out, &mut after_bearer);
            if !c.is_whitespace() {
                after_bearer = false;
            }
            out.push(c);
        }
    }
    flush(&mut token, &mut out, &mut after_bearer);
    out
}
