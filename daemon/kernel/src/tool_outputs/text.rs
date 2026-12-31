//! The form in which a tool output is kept: bearers redacted, and a long one cut to its two ends.

use crate::redact::redact_bearers;

/// The schema refuses a longer body.
const MAX_BYTES: usize = 16 * 1024;
const HEAD_BYTES: usize = 4 * 1024;

/// `output` as it is stored, at most 16 KiB; what this returns comes back unchanged from a second pass.
pub fn stored_output(output: &str) -> String {
    let text = redact_bearers(output);
    if text.len() <= MAX_BYTES {
        return text.into_owned();
    }
    let head = &text[..text.floor_char_boundary(HEAD_BYTES)];
    // Fewer bytes are left out than `text` has, so the final marker is never longer than this one.
    let tail_bytes = MAX_BYTES - HEAD_BYTES - marker(text.len()).len();
    let tail = &text[text.ceil_char_boundary(text.len() - tail_bytes)..];
    let left_out = text.len() - head.len() - tail.len();
    format!("{head}{}{tail}", marker(left_out))
}

fn marker(left_out: usize) -> String {
    format!("\n[… {left_out} bytes left out …]\n")
}

#[cfg(test)]
mod tests;
