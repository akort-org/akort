use std::borrow::Cow;
use std::ops::Range;

pub use akort_redact::is_bearer_char;

use crate::identity::{AGENT_TOKEN_PREFIX, BRIDGE_TOKEN_PREFIX};

/// The prefixes of Akort's own bearers, for every caller of `akort_redact`.
pub const BEARER_PREFIXES: akort_redact::BearerPrefixes<'static> =
    akort_redact::BearerPrefixes::new([AGENT_TOKEN_PREFIX, BRIDGE_TOKEN_PREFIX]);

/// `text` with every agent or bridge bearer replaced by `[redacted]`, for any sink that may carry child output.
pub fn redact_bearers(text: &str) -> Cow<'_, str> {
    akort_redact::redact_bearers(text, BEARER_PREFIXES)
}

/// Byte ranges of every agent or bridge bearer in `text`, prefix included, in order and non-overlapping.
pub fn bearer_spans(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    akort_redact::bearer_spans(text, BEARER_PREFIXES)
}
