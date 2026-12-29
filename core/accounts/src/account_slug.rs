// SPDX-License-Identifier: AGPL-3.0-only

//! Account slugs and the provider account ids built from them.

pub const MAX_ACCOUNT_SLUG_LEN: usize = 64;

const WINDOWS_RESERVED_DEVICES: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

fn is_slug_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
}

pub fn validate_account_slug(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() {
        Err("account slug must not be empty")
    } else if raw.contains('\0') {
        Err("account slug must not contain NUL bytes")
    } else if raw.trim() != raw {
        Err("account slug must not have leading or trailing whitespace")
    } else if raw.len() > MAX_ACCOUNT_SLUG_LEN {
        Err("account slug exceeds 64 characters")
    } else if raw.contains(['/', '\\']) || matches!(raw, "." | "..") {
        Err("account slug must not contain path separators or traversal segments")
    } else if raw.bytes().any(|b| b.is_ascii_uppercase()) {
        Err("account slug must be lowercase")
    } else if raw.starts_with(['-', '_']) {
        Err("account slug must start with a lowercase letter or digit")
    } else if !raw.bytes().all(is_slug_byte) {
        Err("account slug must contain only lowercase ASCII letters, digits, '-' or '_'")
    } else if WINDOWS_RESERVED_DEVICES.contains(&raw) {
        Err("account slug is a reserved Windows device name")
    } else {
        Ok(raw.to_owned())
    }
}

/// Lowercase ASCII letters, digits and `_`, every other run as one `-`, trimmed and cut to the longest slug.
pub(crate) fn slug_body(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_ACCOUNT_SLUG_LEN));
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == '_' {
            out.push('_');
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_start_matches(['-', '_']).trim_end_matches('-');
    trimmed
        .get(..MAX_ACCOUNT_SLUG_LEN)
        .unwrap_or(trimmed)
        .trim_end_matches('-')
        .to_owned()
}

pub fn normalize_account_slug_hint(raw: &str) -> String {
    validate_account_slug(&slug_body(raw)).unwrap_or_else(|_| "primary".to_owned())
}

pub fn provider_account_id(provider: &str, slug: &str) -> Result<String, &'static str> {
    if provider.is_empty() || !provider.bytes().all(is_slug_byte) {
        return Err("provider must be non-empty lowercase [a-z0-9_-]+");
    }
    let validated = validate_account_slug(slug)?;
    if provider.len() + 1 + validated.len() > akort_proto::MAX_PROVIDER_ACCOUNT_ID_BYTES {
        return Err("provider account id exceeds maximum length");
    }
    Ok(format!("{provider}-{validated}"))
}

pub fn isolated_account_display_path(provider: &str, slug: &str) -> String {
    format!("~/.akort/accounts/{provider}/{slug}")
}

#[cfg(test)]
mod tests {
    use akort_proto::v1;

    use super::*;

    #[test]
    fn slug_validation_hints_and_provider_ids() {
        let max_s = "a".repeat(MAX_ACCOUNT_SLUG_LEN);
        let long_s = format!("{max_s}a");
        for ok in ["primary", "0_work-1", "console", "com0", max_s.as_str()] {
            assert_eq!(validate_account_slug(ok).unwrap(), ok);
        }
        let bad = ", , work,work ,Work,-w,_w,.,..,a/b,a\\b,a\0b,a.b,café,con,prn,aux,nul,com1,com9,lpt1,lpt9";
        for s in bad.split(',').chain([long_s.as_str()]) {
            assert!(validate_account_slug(s).is_err(), "expected reject: {s:?}");
        }
        let hint = normalize_account_slug_hint;
        assert_eq!(hint("My Work (Prod)"), "my-work-prod");
        assert_eq!(hint("___---"), "primary");
        assert_eq!(hint("CON"), "primary");
        assert_eq!(hint(&"X".repeat(80)).len(), MAX_ACCOUNT_SLUG_LEN);
        for raw in ["", "  ", "../bad", "CON", "LPT9", "_lead", "Team #1!"] {
            assert!(validate_account_slug(&hint(raw)).is_ok());
        }
        let id = provider_account_id;
        assert_eq!(id("claude", "work").unwrap(), "claude-work");
        assert_ne!(id("claude", "work").unwrap(), id("codex", "work").unwrap());
        assert_eq!(id("local_v1", "primary").unwrap(), "local_v1-primary");
        for (p, s) in [("", "w"), ("Claude", "w"), ("../c", "w"), ("claude", "Bad")] {
            assert!(id(p, s).is_err());
        }
        let p = isolated_account_display_path("claude", "work");
        assert_eq!(p, "~/.akort/accounts/claude/work");
        let ts = Some(akort_proto::utc_to_timestamp(chrono::DateTime::UNIX_EPOCH));
        let req = v1::AddAccountSourceRequest {
            import_source_path: Some("/u/.claude".into()),
            ..Default::default()
        };
        let item = v1::ImportItem {
            workspace_root: Some("/w/ak".into()),
            updated_at: ts,
            ..Default::default()
        };
        assert_eq!(req.import_source_path.as_deref(), Some("/u/.claude"));
        assert_eq!(item.workspace_root.as_deref(), Some("/w/ak"));
        assert_eq!(item.updated_at.unwrap().seconds, 0);
    }
}
