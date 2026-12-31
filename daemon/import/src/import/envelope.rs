// SPDX-License-Identifier: AGPL-3.0-only
//! Pure stripping and ownership-signal classification for injected prompt envelopes.

#[cfg(test)]
mod tests;

use super::snapshots::{MAX_TITLE_BYTES, clip_clean, scrub_title};

const MAX_UNWRAP_DEPTH: usize = 64;
/// Blocks looked at in one text; each may cost one pass over it.
const MAX_BLOCKS: usize = 256;

/// Ownership signal from the leading injected envelope chain of a session message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::import) enum Signal {
    None,
    Weak,
    Strong,
}

#[derive(Clone, Copy)]
enum TagKind {
    Drop,
    Unwrap,
}

struct OpenTag<'a> {
    name: &'a str,
    attrs: &'a str,
    end: Option<usize>,
    self_closing: bool,
}

struct BlockSpan {
    body_start: usize,
    body_end: usize,
    end: usize,
}

/// Returns the user's own text without leading/trailing injected envelopes, or `None`.
pub(in crate::import) fn title_text(raw: &str) -> Option<&str> {
    let mut s = raw.trim();
    let mut unwraps = 0usize;
    for _ in 0..MAX_BLOCKS {
        if s.is_empty() {
            return None;
        }
        if let Some(rest) = strip_leading_line(s) {
            s = rest.trim();
            continue;
        }
        let known = parse_open_tag(s, 0).and_then(|open| Some((known_tag(open.name)?, open)));
        let Some((kind, open)) = known else {
            let Some(rest) = strip_trailing_block(s) else {
                return Some(s);
            };
            s = rest;
            continue;
        };
        let span = find_close(s, &open).0?;
        match kind {
            TagKind::Drop => {
                s = s[span.end..].trim();
            }
            TagKind::Unwrap => {
                unwraps += 1;
                if unwraps > MAX_UNWRAP_DEPTH {
                    return None;
                }
                let inner = s[span.body_start..span.body_end].trim();
                let after = s[span.end..].trim();
                s = if !inner.is_empty() || after.is_empty() {
                    inner
                } else {
                    after
                };
            }
        }
    }
    None
}

/// Strips envelopes, scrubs secrets, and clips to `MAX_TITLE_BYTES`; `None` when empty.
pub(in crate::import) fn thread_title(raw: &str) -> Option<String> {
    thread_title_bounded(raw, MAX_TITLE_BYTES)
}

/// Like `thread_title`, clipped to `max_bytes`; scrubs before clipping so secrets are never split.
pub(in crate::import) fn thread_title_bounded(raw: &str, max_bytes: usize) -> Option<String> {
    let text = title_text(raw)?;
    let scrubbed = scrub_title(text);
    let clipped = clip_clean(&scrubbed, max_bytes);
    (!clipped.is_empty()).then_some(clipped)
}

/// Classifies Umcode ownership from the leading injected block chain; `cut` means read limit hit.
pub(in crate::import) fn managed_signal(raw: &str, cut: bool) -> Signal {
    let mut s = raw.trim_start();
    let mut best = Signal::None;
    let mut saw_t3_instructions = false;
    let mut unwraps = 0usize;
    for _ in 0..MAX_BLOCKS {
        if let Some(rest) = strip_leading_line(s) {
            s = rest.trim_start();
            continue;
        }
        let Some(open) = parse_open_tag(s, 0) else {
            return best;
        };
        let Some(kind) = known_tag(open.name) else {
            return best;
        };
        let (balanced, first) = find_close(s, &open);
        let span = balanced.or(first);
        // An empty or self-closing tag is an example, never what Umcode injects.
        let has_body = match &span {
            Some(span) => !s[span.body_start..span.body_end].trim().is_empty(),
            None => cut,
        };
        if has_body {
            if saw_t3_instructions && open.name == "user_request" {
                return Signal::Strong;
            }
            if is_strong_block(&open) {
                return Signal::Strong;
            }
            if is_weak_block(open.name) {
                best = Signal::Weak;
            }
        }
        let Some(span) = span else {
            if cut
                && matches!(kind, TagKind::Unwrap)
                && let Some(body_start) = open.end
                && unwraps < MAX_UNWRAP_DEPTH
            {
                unwraps += 1;
                s = s[body_start..].trim_start();
                continue;
            }
            return best;
        };
        if has_body
            && matches!(
                open.name,
                "t3_code_instructions" | "t3_code_orchestration_instructions"
            )
        {
            saw_t3_instructions = true;
        }
        match kind {
            TagKind::Drop => {
                s = s[span.end..].trim_start();
            }
            TagKind::Unwrap => {
                unwraps += 1;
                if unwraps > MAX_UNWRAP_DEPTH {
                    return best;
                }
                let inner = s[span.body_start..span.body_end].trim_start();
                let after = s[span.end..].trim_start();
                s = if !inner.is_empty() || after.is_empty() {
                    inner
                } else {
                    after
                };
            }
        }
    }
    best
}

fn known_tag(name: &str) -> Option<TagKind> {
    match name {
        "user_request" | "wake" => Some(TagKind::Unwrap),
        "system-reminder"
        | "ide_opened_file"
        | "ide_selection"
        | "local-command-caveat"
        | "local-command-stdout"
        | "local-command-stderr"
        | "command-name"
        | "command-message"
        | "command-args"
        | "t3_code_instructions"
        | "t3_code_orchestration_instructions"
        | "role_guidelines"
        | "t3_context"
        | "runtime_info"
        | "ADDITIONAL_METADATA"
        | "environment_context"
        | "user_instructions"
        | "INSTRUCTIONS"
        | "recommended_plugins"
        | "in-app-browser-context"
        | "task-notification"
        | "bash-input"
        | "bash-stdout"
        | "bash-stderr" => Some(TagKind::Drop),
        _ if is_external_tag(name) => Some(TagKind::Drop),
        _ => None,
    }
}

fn is_external_tag(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix("external_") else {
        return false;
    };
    !suffix.is_empty() && suffix.bytes().all(is_tag_name_byte)
}

fn is_tag_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_strong_block(open: &OpenTag<'_>) -> bool {
    match open.name {
        "external_umcode_orchestration"
        | "external_umcode_orchestration_roles"
        | "external_umcode_orchestration_status"
        | "external_umcode_orchestration_promotion" => true,
        "role_guidelines" => {
            open.end.is_some() && has_attr(open.attrs, "role") && has_attr(open.attrs, "bytes")
        }
        "t3_context" => open.end.is_some() && has_attr(open.attrs, "version"),
        _ => false,
    }
}

fn is_weak_block(name: &str) -> bool {
    name == "runtime_info" || is_external_tag(name)
}

fn has_attr(attrs: &str, key: &str) -> bool {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && (is_tag_name_byte(bytes[i]) || bytes[i] == b':') {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let attr_name = &attrs[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if let Some(&q @ (b'"' | b'\'')) = bytes.get(i) {
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
        } else {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        }
        if attr_name == key {
            return true;
        }
    }
    false
}

fn strip_leading_line(s: &str) -> Option<&str> {
    if let Some(rest) = s.strip_prefix("# AGENTS.md instructions")
        && rest
            .as_bytes()
            .first()
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b':')
    {
        return Some(match rest.find('\n') {
            Some(nl) => &rest[nl + 1..],
            None => "",
        });
    }
    if let Some(rest) = s.strip_prefix("## My request for Codex:") {
        return Some(rest);
    }
    let (first_line, tail) = match s.find('\n') {
        Some(nl) => (&s[..nl], &s[nl + 1..]),
        None => (s, ""),
    };
    if matches!(
        first_line.trim_end(),
        "[Request interrupted by user]" | "[Request interrupted by user for tool use]"
    ) {
        return Some(tail);
    }
    None
}

fn parse_open_tag(s: &str, start: usize) -> Option<OpenTag<'_>> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let name_start = start + 1;
    let mut i = name_start;
    while i < bytes.len() && is_tag_name_byte(bytes[i]) {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let next = *bytes.get(i)?;
    if next != b'>' && !next.is_ascii_whitespace() {
        return None;
    }
    let name = &s[name_start..i];
    let attrs_start = i;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        // No injected attribute holds `<`; stopping there keeps repeated parsing linear.
        if b == b'<' {
            break;
        }
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            let self_closing = i > attrs_start && bytes[i - 1] == b'/';
            let attrs_end = if self_closing { i - 1 } else { i };
            return Some(OpenTag {
                name,
                attrs: &s[attrs_start..attrs_end],
                end: Some(i + 1),
                self_closing,
            });
        }
        i += 1;
    }
    Some(OpenTag {
        name,
        attrs: &s[attrs_start..],
        end: None,
        self_closing: false,
    })
}

fn parse_close_tag(s: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'<') || bytes.get(start + 1) != Some(&b'/') {
        return None;
    }
    let name_start = start + 2;
    let mut i = name_start;
    while i < bytes.len() && is_tag_name_byte(bytes[i]) {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let name = &s[name_start..i];
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) == Some(&b'>') {
        Some((name, i + 1))
    } else {
        None
    }
}

/// True for a tag that follows a quote or backtick: the text mentions it and does not open it.
fn is_quoted(bytes: &[u8], start: usize) -> bool {
    start > 0 && matches!(bytes[start - 1], b'`' | b'\'' | b'"')
}

/// A close can follow a quotation that ends the block, so it needs the same mark on both sides.
fn is_quoted_close(bytes: &[u8], start: usize, end: usize) -> bool {
    is_quoted(bytes, start) && bytes.get(end) == Some(&bytes[start - 1])
}

/// The balanced end of a block, and its first close, which may belong to a block inside a cut one.
fn find_close(s: &str, open: &OpenTag<'_>) -> (Option<BlockSpan>, Option<BlockSpan>) {
    let Some(body_start) = open.end else {
        return (None, None);
    };
    if open.self_closing {
        let empty = BlockSpan {
            body_start,
            body_end: body_start,
            end: body_start,
        };
        return (Some(empty), None);
    }
    let bytes = s.as_bytes();
    let mut depth: usize = 1;
    let mut first: Option<BlockSpan> = None;
    let mut i = body_start;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if let Some((name, close_end)) = parse_close_tag(s, i)
            && name == open.name
            && !is_quoted_close(bytes, i, close_end)
        {
            depth -= 1;
            let span = BlockSpan {
                body_start,
                body_end: i,
                end: close_end,
            };
            if depth == 0 {
                return (Some(span), first);
            }
            first.get_or_insert(span);
            i = close_end;
            continue;
        }
        if let Some(nested) = parse_open_tag(s, i)
            && nested.name == open.name
            && !is_quoted(bytes, i)
            && let Some(nested_end) = nested.end
        {
            if !nested.self_closing {
                depth += 1;
            }
            i = nested_end;
            continue;
        }
        i += 1;
    }
    (None, first)
}

fn strip_trailing_block(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.last() != Some(&b'>') {
        return None;
    }
    let mut i = bytes.len() - 1;
    while i > 0 && bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let name_end = i;
    while i > 0 && is_tag_name_byte(bytes[i - 1]) {
        i -= 1;
    }
    if i < 2 || i == name_end || bytes[i - 1] != b'/' || bytes[i - 2] != b'<' {
        return None;
    }
    let name = &s[i..name_end];
    if !matches!(known_tag(name), Some(TagKind::Drop)) {
        return None;
    }
    let close_start = i - 2;
    let mut depth: usize = 1;
    let mut pos = close_start;
    while pos > 0 {
        pos -= 1;
        if bytes[pos] != b'<' {
            continue;
        }
        if let Some((close_name, close_end)) = parse_close_tag(s, pos)
            && close_name == name
            && !is_quoted_close(bytes, pos, close_end)
        {
            depth += 1;
            continue;
        }
        if let Some(open) = parse_open_tag(s, pos)
            && open.name == name
            && !is_quoted(bytes, pos)
            && !open.self_closing
            && open.end.is_some_and(|end| end <= close_start)
        {
            depth -= 1;
            if depth == 0 {
                return Some(s[..pos].trim_end());
            }
        }
    }
    None
}
