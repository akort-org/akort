// SPDX-License-Identifier: AGPL-3.0-only
//! Linear Markdown code and boundary analysis shared by envelope stripping and ownership checks.

use std::collections::HashMap;

use super::{Quotes, is_tag_name_byte, known_tag, parse_close_tag, parse_open_tag};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Boundary {
    pub(super) outside_code: bool,
    pub(super) column_zero: bool,
    pub(super) after_close_tag: bool,
}

impl Boundary {
    pub(super) fn allows_title_strip(self) -> bool {
        self.outside_code
    }

    pub(super) fn allows_ownership_signal(self) -> bool {
        self.outside_code && (self.column_zero || self.after_close_tag)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LineState {
    in_code: bool,
    explicit_quote: bool,
    lazy_quote: bool,
}

impl LineState {
    fn in_code_or_quote(self) -> bool {
        self.in_code || self.explicit_quote || self.lazy_quote
    }

    fn in_code_or_explicit_quote(self) -> bool {
        self.in_code || self.explicit_quote
    }
}

/// The injected wrappers that are open at a line, by name; one starts a line, outside code and quotes.
#[derive(Default)]
struct OpenWrappers<'a>(HashMap<&'a str, usize>);

impl<'a> OpenWrappers<'a> {
    /// True for a line that holds only the close tag of an open wrapper. Only such a close ends a quote
    /// without a blank line; any other one is a part of the quoted text.
    fn is_closed_by(&self, line: &str) -> bool {
        parse_close_tag(line, 0).is_some_and(|(name, end)| {
            line[end..].trim().is_empty() && self.0.get(name).is_some_and(|open| *open > 0)
        })
    }

    /// Follows the tags of one line; a tag behind other text only mentions a wrapper and opens none.
    fn read_line(&mut self, line: &'a str) {
        let mut quotes = Quotes::default();
        let mut leading = 0;
        for (at, _) in line.match_indices('<') {
            if at < leading {
                continue;
            }
            if let Some((name, end)) = parse_close_tag(line, at) {
                if let Some(open) = self.0.get_mut(name)
                    && !quotes.hold(line.as_bytes(), at, end)
                {
                    *open = open.saturating_sub(1);
                }
                if line[leading..at].trim().is_empty() {
                    leading = end;
                }
            } else if line[leading..at].trim().is_empty()
                && let Some(tag) = parse_open_tag(line, at)
                && let Some(end) = tag.end
                && known_tag(tag.name).is_some()
            {
                *self.0.entry(tag.name).or_default() += usize::from(!tag.self_closing);
                leading = end;
            }
        }
    }
}

/// Per-line Markdown block state over the original message, built in one linear pass.
pub(super) struct LineMap<'a> {
    text: &'a str,
    lines: Vec<(usize, LineState)>,
}

impl<'a> LineMap<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        let mut lines = Vec::new();
        let mut fence: Option<(u8, usize)> = None;
        let mut in_quote_paragraph = false;
        let mut wrappers = OpenWrappers::default();
        let mut line_start = 0usize;
        for part in text.split('\n') {
            let line = part.strip_suffix('\r').unwrap_or(part);
            let (indent, rest) = leading_indent(line);
            let state = if let Some((ch, len)) = fence {
                if indent < 4 && is_closing_fence(rest, ch, len) {
                    fence = None;
                }
                in_quote_paragraph = false;
                LineState {
                    in_code: true,
                    explicit_quote: false,
                    lazy_quote: false,
                }
            } else if indent < 4 && rest.starts_with('>') {
                let inner = strip_quote_markers(rest);
                let (inner_indent, inner_rest) = leading_indent(inner);
                in_quote_paragraph = !inner_rest.is_empty()
                    && inner_indent < 4
                    && opening_fence(inner_rest).is_none()
                    && !is_atx_heading(inner_rest)
                    && !is_thematic_break(inner_rest);
                LineState {
                    in_code: false,
                    explicit_quote: true,
                    lazy_quote: false,
                }
            } else if rest.is_empty() {
                in_quote_paragraph = false;
                LineState {
                    in_code: false,
                    explicit_quote: false,
                    lazy_quote: false,
                }
            } else if indent >= 4 {
                LineState {
                    in_code: true,
                    explicit_quote: false,
                    lazy_quote: in_quote_paragraph,
                }
            } else if let Some(opened) = opening_fence(rest) {
                fence = Some(opened);
                in_quote_paragraph = false;
                LineState {
                    in_code: true,
                    explicit_quote: false,
                    lazy_quote: false,
                }
            } else if is_atx_heading(rest)
                || is_thematic_break(rest)
                || (in_quote_paragraph && wrappers.is_closed_by(rest))
            {
                in_quote_paragraph = false;
                LineState {
                    in_code: false,
                    explicit_quote: false,
                    lazy_quote: false,
                }
            } else if in_quote_paragraph {
                LineState {
                    in_code: false,
                    explicit_quote: false,
                    lazy_quote: true,
                }
            } else {
                LineState {
                    in_code: false,
                    explicit_quote: false,
                    lazy_quote: false,
                }
            };
            if !state.in_code_or_quote() {
                wrappers.read_line(rest);
            }
            lines.push((line_start, state));
            line_start += part.len() + 1;
        }
        Self { text, lines }
    }

    fn line_at(&self, offset: usize) -> (usize, LineState) {
        let idx = self.lines.partition_point(|&(start, _)| start <= offset);
        if idx > 0 {
            self.lines[idx - 1]
        } else {
            (
                0,
                LineState {
                    in_code: false,
                    explicit_quote: false,
                    lazy_quote: false,
                },
            )
        }
    }

    pub(super) fn in_code_or_quote(&self, offset: usize) -> bool {
        self.line_at(offset).1.in_code_or_quote()
    }

    pub(super) fn in_code_or_explicit_quote(&self, offset: usize) -> bool {
        self.line_at(offset).1.in_code_or_explicit_quote()
    }

    pub(super) fn boundary_at(&self, open_start: usize, tag_end: usize) -> Boundary {
        let (line_start, state) = self.line_at(open_start);
        let mut quotes = Quotes::default();
        let in_inline = quotes.hold(self.text.as_bytes(), open_start, tag_end);
        let line_prefix = &self.text[line_start..open_start];
        let (indent, _) = leading_indent(line_prefix);
        let trimmed_prefix = line_prefix.trim_end_matches([' ', '\t']);
        Boundary {
            outside_code: !state.in_code_or_quote() && !in_inline,
            column_zero: line_prefix.is_empty(),
            after_close_tag: indent == 0 && ends_with_close_tag(trimmed_prefix),
        }
    }
}

pub(super) fn leading_indent(line: &str) -> (usize, &str) {
    let mut cols = 0usize;
    let mut idx = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => {
                cols += 1;
                idx += 1;
            }
            b'\t' => {
                cols += 4 - (cols % 4);
                idx += 1;
            }
            _ => break,
        }
    }
    (cols, &line[idx..])
}

pub(super) fn skip_leading_blank_lines_offset(raw: &str, mut start: usize, end: usize) -> usize {
    while start < end {
        let s = &raw[start..end];
        let trimmed = s.trim_start_matches([' ', '\t']);
        let skipped = s.len() - trimmed.len();
        if trimmed.starts_with("\r\n") {
            start += skipped + 2;
        } else if trimmed.starts_with('\n') || trimmed.starts_with('\r') {
            start += skipped + 1;
        } else {
            return start;
        }
    }
    end
}

pub(super) fn skip_after_leading_block_offset(raw: &str, start: usize, end: usize) -> usize {
    let s = &raw[start..end];
    let trimmed = s.trim_start_matches([' ', '\t']);
    let skipped = s.len() - trimmed.len();
    if matches!(trimmed.as_bytes().first(), Some(b'\n' | b'\r')) {
        skip_leading_blank_lines_offset(raw, start + skipped, end)
    } else {
        start + skipped
    }
}

pub(super) fn trim_end_offset(raw: &str, start: usize, end: usize) -> usize {
    start + raw[start..end].trim_end().len()
}

pub(super) fn trim_non_code_start_offset(raw: &str, start: usize, end: usize) -> usize {
    let pos = skip_leading_blank_lines_offset(raw, start, end);
    if pos >= end {
        return end;
    }
    let at_line_start = pos == 0 || raw.as_bytes()[pos - 1] == b'\n';
    let s = &raw[pos..end];
    if at_line_start {
        let (indent, rest) = leading_indent(s);
        if indent < 4 {
            pos + (s.len() - rest.len())
        } else {
            pos
        }
    } else {
        let trimmed = s.trim_start_matches([' ', '\t']);
        pos + (s.len() - trimmed.len())
    }
}

fn strip_quote_markers(mut s: &str) -> &str {
    loop {
        let (indent, rest) = leading_indent(s);
        if indent >= 4 {
            return s;
        }
        let Some(after_gt) = rest.strip_prefix('>') else {
            return s;
        };
        s = after_gt.strip_prefix(' ').unwrap_or(after_gt);
    }
}

fn opening_fence(rest: &str) -> Option<(u8, usize)> {
    let ch = *rest.as_bytes().first()?;
    if !matches!(ch, b'`' | b'~') {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == ch).count();
    if len < 3 {
        return None;
    }
    if ch == b'`' && rest.as_bytes()[len..].contains(&b'`') {
        return None;
    }
    Some((ch, len))
}

fn is_closing_fence(rest: &str, ch: u8, open_len: usize) -> bool {
    let len = rest.bytes().take_while(|&b| b == ch).count();
    len >= open_len && rest[len..].bytes().all(|b| matches!(b, b' ' | b'\t'))
}

fn is_atx_heading(rest: &str) -> bool {
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes)
        && rest
            .as_bytes()
            .get(hashes)
            .is_none_or(|b| matches!(b, b' ' | b'\t'))
}

fn is_thematic_break(rest: &str) -> bool {
    let Some(&ch) = rest.as_bytes().first() else {
        return false;
    };
    if !matches!(ch, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0usize;
    for b in rest.bytes() {
        if b == ch {
            count += 1;
        } else if !matches!(b, b' ' | b'\t') {
            return false;
        }
    }
    count >= 3
}

fn ends_with_close_tag(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.last() != Some(&b'>') {
        return false;
    }
    let mut i = bytes.len() - 1;
    while i > 0 && bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let name_end = i;
    while i > 0 && (is_tag_name_byte(bytes[i - 1]) || bytes[i - 1] == b' ') {
        i -= 1;
    }
    i >= 2 && i < name_end && bytes[i - 1] == b'/' && bytes[i - 2] == b'<'
}
