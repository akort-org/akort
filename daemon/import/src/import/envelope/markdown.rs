// SPDX-License-Identifier: AGPL-3.0-only
//! Linear Markdown code and boundary analysis shared by envelope stripping and ownership checks.

use super::{Quotes, is_tag_name_byte};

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

/// Per-line Markdown block state over a text, built in one linear pass.
pub(super) struct LineMap<'a> {
    text: &'a str,
    lines: Vec<(usize, bool)>,
}

impl<'a> LineMap<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        let mut lines = Vec::new();
        let mut fence: Option<(u8, usize)> = None;
        let mut line_start = 0usize;
        for part in text.split('\n') {
            let line = part.strip_suffix('\r').unwrap_or(part);
            let (indent, rest) = leading_indent(line);
            let in_block_code = if let Some((ch, len)) = fence {
                if indent < 4 && is_closing_fence(rest, ch, len) {
                    fence = None;
                }
                true
            } else if indent >= 4 || rest.starts_with('>') {
                true
            } else if let Some(opened) = opening_fence(rest) {
                fence = Some(opened);
                true
            } else {
                false
            };
            lines.push((line_start, in_block_code));
            line_start += part.len() + 1;
        }
        Self { text, lines }
    }

    pub(super) fn in_block_code(&self, offset: usize) -> bool {
        let idx = self.lines.partition_point(|&(start, _)| start <= offset);
        idx > 0 && self.lines[idx - 1].1
    }

    pub(super) fn boundary_at(&self, open_start: usize, tag_end: usize) -> Boundary {
        let idx = self
            .lines
            .partition_point(|&(start, _)| start <= open_start);
        let (line_start, in_block_code) = if idx > 0 {
            self.lines[idx - 1]
        } else {
            (0, false)
        };
        let mut quotes = Quotes::default();
        let in_inline = quotes.hold(self.text.as_bytes(), open_start, tag_end);
        let line_prefix = &self.text[line_start..open_start];
        let (indent, _) = leading_indent(line_prefix);
        let trimmed_prefix = line_prefix.trim_end_matches([' ', '\t']);
        Boundary {
            outside_code: !in_block_code && !in_inline,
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

pub(super) fn skip_leading_blank_lines(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_start_matches([' ', '\t']);
        if let Some(rest) = trimmed.strip_prefix('\n') {
            s = rest;
        } else if let Some(rest) = trimmed.strip_prefix("\r\n") {
            s = rest;
        } else if let Some(rest) = trimmed.strip_prefix('\r') {
            s = rest;
        } else {
            return s;
        }
    }
}

pub(super) fn skip_after_leading_block(s: &str) -> &str {
    let trimmed = s.trim_start_matches([' ', '\t']);
    if matches!(trimmed.as_bytes().first(), Some(b'\n' | b'\r')) {
        skip_leading_blank_lines(trimmed)
    } else {
        trimmed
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
