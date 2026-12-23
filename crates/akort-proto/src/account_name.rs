// SPDX-License-Identifier: AGPL-3.0-only

//! How the name typed for a new account becomes its label, id and home; shared by the host and the UI preview.

use crate::onboarding::{
    MAX_ACCOUNT_SLUG_LEN, provider_account_id, slug_body, validate_account_slug,
};

pub const MAX_ACCOUNT_NAME_CHARS: usize = 64;

/// The account providers whose own CLI has a sign-in the host can run.
pub const CLI_LOGIN_PROVIDERS: [&str; 3] = ["claude", "codex", "opencode"];

/// A new account as its typed name defines it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedAccount {
    /// The typed name, trimmed.
    pub label: String,
    /// The source id, and the name of its home folder.
    pub account_id: String,
    pub upstream_identity: String,
}

pub fn named_account(provider: &str, name: &str) -> Result<NamedAccount, &'static str> {
    let slug = account_slug(name)?;
    Ok(NamedAccount {
        label: name.trim().to_owned(),
        account_id: provider_account_id(provider, &slug)?,
        upstream_identity: format!("local:{provider}:{slug}"),
    })
}

/// Accents fold to ASCII; a name that loses a letter or its tail gets a stable suffix, so two such names stay apart.
pub fn account_slug(name: &str) -> Result<String, &'static str> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a name for this account.");
    }
    if name.chars().any(char::is_control) {
        return Err("The name can't contain control characters.");
    }
    if name.contains(['/', '\\']) {
        return Err("The name can't contain / or \\.");
    }
    if name.contains("..") {
        return Err("The name can't contain two dots in a row.");
    }
    if name.chars().count() > MAX_ACCOUNT_NAME_CHARS {
        return Err("The name can be at most 64 characters.");
    }
    let (folded, lost_letter) = fold_to_ascii(name);
    let body = slug_body(&folded);
    if body.is_empty() && !lost_letter {
        return Err("Use at least one letter or number in the name.");
    }
    let slug = if lost_letter || folded.len() > MAX_ACCOUNT_SLUG_LEN {
        let suffix = format!("{:08x}", fnv32(name));
        let room = MAX_ACCOUNT_SLUG_LEN - suffix.len() - 1;
        let kept = body.get(..room).unwrap_or(&body).trim_end_matches('-');
        match kept {
            "" => format!("account-{suffix}"),
            kept => format!("{kept}-{suffix}"),
        }
    } else {
        body
    };
    validate_account_slug(&slug).map_err(|_| "That name is reserved. Choose another one.")
}

/// `<accounts_root>/<provider>/<account_id>` in the separator style of the host that reported `accounts_root`.
pub fn account_home_path(accounts_root: &str, provider: &str, account_id: &str) -> String {
    let separator = match accounts_root.contains('\\') && !accounts_root.starts_with('/') {
        true => '\\',
        false => '/',
    };
    let root = accounts_root.trim_end_matches(separator);
    format!("{root}{separator}{provider}{separator}{account_id}")
}

fn fold_to_ascii(name: &str) -> (String, bool) {
    let mut out = String::with_capacity(name.len());
    let mut lost_letter = false;
    for ch in name.chars().flat_map(char::to_lowercase) {
        match (ch, latin_base(ch)) {
            (ch, _) if ch.is_ascii() => out.push(ch),
            ('\u{300}'..='\u{36f}', _) => {}
            (_, Some(base)) => out.push_str(base),
            (ch, None) => {
                lost_letter |= ch.is_alphanumeric();
                out.push('-');
            }
        }
    }
    (out, lost_letter)
}

fn latin_base(ch: char) -> Option<&'static str> {
    Some(match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' | 'ð' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŋ' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => "s",
        'ß' => "ss",
        'ţ' | 'ť' | 'ŧ' | 'ț' => "t",
        'þ' => "th",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        _ => return None,
    })
}

/// FNV-1a: stable across releases, which `std`'s hasher does not promise.
fn fnv32(text: &str) -> u32 {
    text.bytes().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_a_label_an_id_and_an_identity() {
        let account = named_account("codex", "  Client work ").unwrap();
        assert_eq!(account.label, "Client work");
        assert_eq!(account.account_id, "codex-client-work");
        assert_eq!(account.upstream_identity, "local:codex:client-work");
        assert_ne!(
            named_account("claude", "Client work").unwrap().account_id,
            account.account_id
        );
        assert!(named_account("", "Work").is_err());
    }

    #[test]
    fn hostile_names_are_refused_with_a_reason() {
        let long = "a".repeat(MAX_ACCOUNT_NAME_CHARS + 1);
        for (name, reason) in [
            ("", "Enter a name"),
            (" \t ", "Enter a name"),
            ("a/b", "/ or \\"),
            ("..\\b", "/ or \\"),
            ("/etc", "/ or \\"),
            ("..", "two dots"),
            ("work..old", "two dots"),
            ("a\0b", "control"),
            ("a\nb", "control"),
            ("a\u{7f}", "control"),
            (".", "letter or number"),
            ("---", "letter or number"),
            ("🚀", "letter or number"),
            ("CON", "reserved"),
            (long.as_str(), "at most 64"),
        ] {
            let refused = named_account("claude", name).unwrap_err();
            assert!(refused.contains(reason), "{name:?}: {refused}");
        }
    }

    #[test]
    fn unicode_names_fold_or_keep_a_stable_suffix() {
        let slug = |name| account_slug(name).unwrap();
        assert_eq!(slug("Müşteri İşi"), "musteri-isi");
        assert_eq!(slug("ISPARTA ılık"), "isparta-ilik");
        assert_eq!(slug("Mu\u{308}s\u{327}teri"), slug("Müşteri"));
        assert_eq!(slug("Straße 🚀 9"), "strasse-9");
        assert_eq!(slug("日本"), "account-9f26ee51");
        assert_ne!(slug("日本"), slug("中国"));
        assert_ne!(slug("日本 work"), slug("work"));
        assert!(slug("日本 work").starts_with("work-"));
    }

    #[test]
    fn every_accepted_name_makes_a_valid_bounded_slug() {
        let longest = "ß".repeat(MAX_ACCOUNT_NAME_CHARS);
        let other = format!("{}t", "ß".repeat(MAX_ACCOUNT_NAME_CHARS - 1));
        assert_ne!(account_slug(&longest), account_slug(&other));
        let wide = "日".repeat(MAX_ACCOUNT_NAME_CHARS);
        let plain = "x".repeat(MAX_ACCOUNT_NAME_CHARS);
        for name in [&longest, &other, &wide, &plain, "_lead", "a.b", "R&D (EU)"] {
            let slug = account_slug(name).unwrap();
            assert_eq!(validate_account_slug(&slug), Ok(slug.clone()), "{name:?}");
        }
        assert_eq!(account_slug(&plain).unwrap(), plain);
    }

    #[test]
    fn the_home_path_follows_the_hosts_separator() {
        assert_eq!(
            account_home_path("/Users/me/.akort/accounts", "codex", "codex-work"),
            "/Users/me/.akort/accounts/codex/codex-work"
        );
        assert_eq!(
            account_home_path(r"C:\akort\accounts", "codex", "codex-work"),
            r"C:\akort\accounts\codex\codex-work"
        );
    }
}
