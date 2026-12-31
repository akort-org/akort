// SPDX-License-Identifier: AGPL-3.0-only
//! Title scrubbing and whitespace-collapsed clipping helpers for snapshot items.

use super::super::source::{clip, scrub_session_text};

pub(in crate::import) fn clip_clean(raw: &str, max_bytes: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    clip(collapsed, max_bytes)
}

pub(in crate::import) fn scrub_title(raw: &str) -> String {
    let scrubbed = scrub_session_text(raw);
    if scrubbed.fully_scrubbed {
        scrubbed.text
    } else {
        "[Redacted title]".to_owned()
    }
}
