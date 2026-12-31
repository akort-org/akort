// SPDX-License-Identifier: AGPL-3.0-only
//! Pure stripping and ownership-signal classification for injected prompt envelopes.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::ops::Range;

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
        let span = find_close(s, &open)?;
        match kind {
            TagKind::Drop => {
                s = s[end_of_injected(s, span.end, open.name)..].trim();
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
        let span = find_close(s, &open);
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

/// The quotations of the line last asked about. A scan in either direction asks line by line, so each
/// line is read once.
#[derive(Default)]
struct Quotes {
    line: Range<usize>,
    /// In order and apart, from the opening mark to the closing one.
    spans: Vec<(usize, usize)>,
}

impl Quotes {
    /// True for a tag inside a quotation or code span: the text mentions it, and it is no markup.
    fn hold(&mut self, bytes: &[u8], start: usize, end: usize) -> bool {
        if !self.line.contains(&start) {
            let is_break = |byte: &u8| *byte == b'\n';
            let from = bytes[..start].iter().rposition(is_break);
            let to = bytes[start..].iter().position(is_break);
            self.line = from.map_or(0, |at| at + 1)..to.map_or(bytes.len(), |at| start + at);
            self.spans = quotations(bytes, self.line.clone());
        }
        let after = self.spans.partition_point(|span| span.0 < start);
        after > 0 && self.spans[after - 1].1 >= end
    }
}

/// Pairs each mark with the next equal one, as Markdown does with runs of backticks; a mark without a
/// partner is plain text.
fn quotations(bytes: &[u8], line: Range<usize>) -> Vec<(usize, usize)> {
    let mut marks: Vec<(usize, usize)> = Vec::new();
    let mut at = line.start;
    while at < line.end {
        let length = match bytes[at] {
            b'`' => bytes[at..line.end]
                .iter()
                .take_while(|byte| **byte == b'`')
                .count(),
            b'"' => 1,
            _ => {
                at += 1;
                continue;
            }
        };
        marks.push((at, length));
        at += length;
    }
    let mut partners = vec![None; marks.len()];
    let mut later = HashMap::new();
    for (index, &(at, length)) in marks.iter().enumerate().rev() {
        partners[index] = later.insert((bytes[at], length), index);
    }
    let mut spans = Vec::new();
    let mut index = 0;
    while index < marks.len() {
        index = match partners[index] {
            Some(partner) => {
                spans.push((marks[index].0, marks[partner].0));
                partner + 1
            }
            None => index + 1,
        };
    }
    spans
}

/// Every opening (true) and closing tag of `name` in a part of `s` that is no mention, with its place.
fn tags_of(s: &str, part: Range<usize>, name: &str) -> Vec<(bool, usize, usize)> {
    let bytes = s.as_bytes();
    let mut quotes = Quotes::default();
    let mut tags = Vec::new();
    for at in part.clone().filter(|at| bytes[*at] == b'<') {
        let tag = match parse_close_tag(s, at) {
            Some((found, end)) => Some((false, found, end)),
            None => parse_open_tag(s, at)
                .filter(|open| !open.self_closing)
                .and_then(|open| Some((true, open.name, open.end?))),
        };
        if let Some((is_open, found, end)) = tag
            && found == name
            && end <= part.end
            && !quotes.hold(bytes, at, end)
        {
            tags.push((is_open, at, end));
        }
    }
    tags
}

/// Where the text after a block really begins. No reading of quotations is perfect: a close that nothing
/// opened tells that the block ended too early, and what lies before it is still injected.
fn end_of_injected(s: &str, end: usize, name: &str) -> usize {
    let mut depth = 0usize;
    let mut really = end;
    for (is_open, _, tag_end) in tags_of(s, end..s.len(), name) {
        if is_open {
            depth += 1;
        } else if depth == 0 {
            really = tag_end;
        } else {
            depth -= 1;
        }
    }
    really
}

/// The same for a block at the end: an opening that nothing closed before it is where it really begins.
fn start_of_injected(s: &str, start: usize, name: &str) -> usize {
    let mut depth = 0usize;
    let mut really = start;
    for (is_open, tag_start, _) in tags_of(s, 0..start, name).into_iter().rev() {
        if !is_open {
            depth += 1;
        } else if depth == 0 {
            really = tag_start;
        } else {
            depth -= 1;
        }
    }
    really
}

/// The balanced end of a block. A first close alone may belong to a block inside a cut one.
fn find_close(s: &str, open: &OpenTag<'_>) -> Option<BlockSpan> {
    let body_start = open.end?;
    if open.self_closing {
        return Some(BlockSpan {
            body_start,
            body_end: body_start,
            end: body_start,
        });
    }
    let bytes = s.as_bytes();
    let mut depth: usize = 1;
    let mut quotes = Quotes::default();
    let mut i = body_start;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if let Some((name, close_end)) = parse_close_tag(s, i)
            && name == open.name
            && !quotes.hold(bytes, i, close_end)
        {
            depth -= 1;
            if depth == 0 {
                return Some(BlockSpan {
                    body_start,
                    body_end: i,
                    end: close_end,
                });
            }
            i = close_end;
            continue;
        }
        if let Some(nested) = parse_open_tag(s, i)
            && nested.name == open.name
            && let Some(nested_end) = nested.end
            && !quotes.hold(bytes, i, nested_end)
        {
            if !nested.self_closing {
                depth += 1;
            }
            i = nested_end;
            continue;
        }
        i += 1;
    }
    None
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
    let mut quotes = Quotes::default();
    let mut pos = close_start;
    while pos > 0 {
        pos -= 1;
        if bytes[pos] != b'<' {
            continue;
        }
        if let Some((close_name, close_end)) = parse_close_tag(s, pos)
            && close_name == name
            && !quotes.hold(bytes, pos, close_end)
        {
            depth += 1;
            continue;
        }
        if let Some(open) = parse_open_tag(s, pos)
            && open.name == name
            && !open.self_closing
            && open
                .end
                .is_some_and(|end| end <= close_start && !quotes.hold(bytes, pos, end))
        {
            depth -= 1;
            if depth == 0 {
                return Some(s[..start_of_injected(s, pos, name)].trim_end());
            }
        }
    }
    None
}
