use std::borrow::Cow;
use std::ops::Range;

use crate::{REDACTED, spans};

/// The prefixes of agent and bridge bearers; the caller passes them, and both are made only of bearer chars.
#[derive(Debug, Clone, Copy)]
pub struct BearerPrefixes<'a>(pub(crate) [&'a str; 2]);

impl<'a> BearerPrefixes<'a> {
    /// Panics on an empty prefix, which would match everywhere; in a `const` that fails the build.
    pub const fn new(prefixes: [&'a str; 2]) -> Self {
        assert!(
            !prefixes[0].is_empty() && !prefixes[1].is_empty(),
            "a bearer prefix is empty"
        );
        Self(prefixes)
    }
}

/// `text` with every agent or bridge bearer replaced by `[redacted]`, for any sink that may carry child output.
pub fn redact_bearers<'a>(text: &'a str, prefixes: BearerPrefixes<'_>) -> Cow<'a, str> {
    spans::replace(text, bearer_spans(text, prefixes).collect(), REDACTED)
}

/// Whether `c` can continue an agent or bridge bearer.
pub fn is_bearer_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == ':'
}

/// Byte ranges of every agent or bridge bearer in `text`, prefix included, in order and non-overlapping.
pub fn bearer_spans<'a>(
    text: &'a str,
    prefixes: BearerPrefixes<'a>,
) -> impl Iterator<Item = Range<usize>> + 'a {
    let BearerPrefixes(prefixes) = prefixes;
    let mut from = 0;
    // Next match per prefix; `None` once a prefix is exhausted, so each prefix is scanned once overall.
    let mut next = prefixes.map(|prefix| text.find(prefix));
    std::iter::from_fn(move || {
        for (slot, prefix) in next.iter_mut().zip(prefixes) {
            if let Some(at) = *slot
                && at < from
            {
                *slot = text[from..].find(prefix).map(|found| from + found);
            }
        }
        let (start, prefix_len) = next
            .iter()
            .zip(prefixes)
            .filter_map(|(at, prefix)| at.map(|at| (at, prefix.len())))
            .min_by_key(|(at, _)| *at)?;
        let token = start + prefix_len;
        let end = text[token..]
            .find(|c: char| !is_bearer_char(c))
            .map_or(text.len(), |end| token + end);
        from = end;
        Some(start..end)
    })
}
