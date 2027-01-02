// SPDX-License-Identifier: AGPL-3.0-only

use akort_redact::{BearerPrefixes, redact_session_text};

const MAX_LEN: usize = 512;

/// An id, a provider's name or a place inside a source, stored and shown as it is; no secret was found in it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Opaque(String);

/// A value that may not become an [`Opaque`]; it does not hold the value, so no log or answer can show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused;

impl Refused {
    /// Why a chat with such an id is left out.
    pub const REASON: &'static str = "its id cannot be shown";
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(Self::REASON)
    }
}

impl std::error::Error for Refused {}

impl Opaque {
    /// The only way to make one: 1 to 512 letters, digits and `._:/%-`, no `..` part, and nothing the secret detector finds.
    pub fn new(raw: &str, prefixes: BearerPrefixes<'_>) -> Result<Self, Refused> {
        if has_the_form(raw) && !holds_a_secret(raw, prefixes) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(Refused)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn has_the_form(raw: &str) -> bool {
    (1..=MAX_LEN).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/%-".contains(&b))
        && raw.split('/').all(|part| part != "..")
}

/// Asks the detector about `raw` and about every form that percent-decoding it again and again gives.
fn holds_a_secret(raw: &str, prefixes: BearerPrefixes<'_>) -> bool {
    let mut form = raw.as_bytes().to_vec();
    loop {
        let text = String::from_utf8_lossy(&form);
        let scrubbed = redact_session_text(&text, prefixes);
        if !scrubbed.complete || scrubbed.text != text {
            return true;
        }
        // Needs no limit of its own: every pass but the last makes at most 512 bytes shorter.
        let next = percent_decoded(&form);
        if next.len() == form.len() {
            return false;
        }
        form = next;
    }
}

/// Decodes every valid escape once; a stray `%` stays.
fn percent_decoded(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some((&first, tail)) = rest.split_first() {
        let escaped = match tail {
            [high, low, ..] if first == b'%' => hex_byte(*high, *low),
            _ => None,
        };
        out.push(escaped.unwrap_or(first));
        rest = if escaped.is_some() { &tail[2..] } else { tail };
    }
    out
}

fn hex_byte(high: u8, low: u8) -> Option<u8> {
    let digit = |b: u8| char::from(b).to_digit(16);
    u8::try_from(digit(high)? * 16 + digit(low)?).ok()
}
