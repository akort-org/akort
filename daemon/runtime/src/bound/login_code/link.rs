// SPDX-License-Identifier: AGPL-3.0-only
//! Finds the sign-in link in what a login CLI prints.

use zeroize::Zeroizing;

pub(super) const MAX_SEARCHED_BYTES: usize = 64 * 1024;
pub(super) const MAX_LINK_BYTES: usize = 4096;

pub(super) enum Searched {
    Nothing,
    Link(Zeroizing<String>),
    /// The limit was passed without a link.
    Full,
}

const ESC: u8 = 0x1b;

/// Where in a terminal control sequence the output stands.
#[derive(Clone, Copy)]
enum Sequence {
    /// After `ESC` and any intermediate bytes.
    Escape,
    /// After `ESC [`.
    Csi,
}

/// Reads word by word, so a link that is still being written is never reported.
pub(super) struct LinkSearch {
    hosts: &'static [&'static str],
    printed: Zeroizing<Vec<u8>>,
    word: usize,
    sequence: Option<Sequence>,
}

impl LinkSearch {
    pub(super) fn new(hosts: &'static [&'static str]) -> Self {
        Self {
            hosts,
            // Never grows, because that would leave copies behind.
            printed: Zeroizing::new(Vec::with_capacity(MAX_SEARCHED_BYTES)),
            word: 0,
            sequence: None,
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) -> Searched {
        for &byte in bytes {
            if self.printed.len() == MAX_SEARCHED_BYTES {
                return Searched::Full;
            }
            self.printed.push(byte);
            if self.is_control(byte) {
                self.word = self.printed.len();
                continue;
            }
            if is_link_byte(byte) {
                continue;
            }
            let end = self.printed.len();
            let word = &self.printed[self.word..end - 1];
            self.word = end;
            if let Some(link) = link_in(word, self.hosts) {
                return Searched::Link(Zeroizing::new(link.to_owned()));
            }
        }
        Searched::Nothing
    }

    /// Whether `byte` belongs to a control sequence behind its `ESC`, which itself ends a word. A byte that fits no sequence is text again,
    /// and so is what an OSC sequence holds, so an unfinished one hides nothing.
    fn is_control(&mut self, byte: u8) -> bool {
        let (next, inside) = match (self.sequence, byte) {
            (_, ESC) => (Some(Sequence::Escape), false),
            (Some(Sequence::Escape), b'[') => (Some(Sequence::Csi), true),
            (Some(Sequence::Escape), b' '..=b'/') => (Some(Sequence::Escape), true),
            (Some(Sequence::Escape), b'0'..=b'~') => (None, true),
            (Some(Sequence::Csi), b' '..=b'?') => (Some(Sequence::Csi), true),
            (Some(Sequence::Csi), b'@'..=b'~') => (None, true),
            _ => (None, false),
        };
        self.sequence = next;
        inside
    }
}

/// The characters of RFC 3986 without `'`, which encoders escape and texts quote with.
fn is_link_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&()*+,;=%".contains(&byte)
}

/// The address `word` holds, unless it is not `https` or on another host. An address inside another one does not count.
fn link_in<'a>(word: &'a [u8], hosts: &[&str]) -> Option<&'a str> {
    let word = std::str::from_utf8(word).ok()?;
    let start = word.find("://")?.checked_sub("https".len())?;
    let before = word.as_bytes()[..start].last();
    if before.is_some_and(|b| b.is_ascii_alphanumeric() || b"+-.".contains(b)) {
        return None;
    }
    let link = &word[start..];
    let rest = link.strip_prefix("https://")?;
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    // The whole authority is compared, so user info, another port and a look-alike all fail.
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    (link.len() <= MAX_LINK_BYTES && hosts.contains(&host)).then_some(link)
}

#[cfg(test)]
mod tests;
