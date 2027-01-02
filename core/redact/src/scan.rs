//! Where keys, values and lines end in free text that may be YAML, JSON, a header or a command.

use crate::REDACTED;

pub(crate) const fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

pub(crate) const fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

pub(crate) const fn is_line_end(b: u8) -> bool {
    matches!(b, b'\r' | b'\n')
}

pub(crate) const fn is_json_space(b: u8) -> bool {
    is_blank(b) || is_line_end(b)
}

pub(crate) const fn is_quote(b: u8) -> bool {
    matches!(b, b'"' | b'\'')
}

/// The first offset at or after `from` whose byte does not match, or the end of the text.
pub(crate) fn skip(bytes: &[u8], from: usize, matches: impl Fn(u8) -> bool) -> usize {
    bytes[from..]
        .iter()
        .position(|b| !matches(*b))
        .map_or(bytes.len(), |len| from + len)
}

/// The offset after the quote that closes the one at `start`, or the end of the text.
pub(crate) fn quoted_end(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

/// The end of the value of an assignment or a command line flag.
pub(crate) fn word_end(bytes: &[u8], start: usize) -> usize {
    skip(bytes, start, |b| {
        !b.is_ascii_whitespace()
            && !matches!(b, b'&' | b';' | b',' | b')' | b']' | b'}' | b'"' | b'\'')
    })
}

pub(crate) fn line_end(bytes: &[u8], from: usize) -> usize {
    skip(bytes, from, |b| !is_line_end(b))
}

/// The indent of the line that holds `pos`.
pub(crate) fn line_indent(bytes: &[u8], pos: usize) -> usize {
    let line_start = bytes[..pos]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |newline| newline + 1);
    skip(&bytes[..pos], line_start, is_blank) - line_start
}

/// Whether the next line that is neither blank nor a comment is indented deeper than `key_indent`.
pub(crate) fn has_indented_child(bytes: &[u8], after_line: usize, key_indent: usize) -> bool {
    let mut pos = after_line;
    loop {
        let line_start = skip(bytes, pos, is_line_end);
        pos = skip(bytes, line_start, is_blank);
        match bytes.get(pos) {
            None => return false,
            Some(b) if is_line_end(*b) => {}
            Some(b'#') => pos = line_end(bytes, pos),
            Some(_) => return pos - line_start > key_indent,
        }
    }
}

/// The end of a plain YAML value: its line's end or a ` #` comment, without trailing blanks.
pub(crate) fn yaml_plain_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && !is_line_end(bytes[end]) {
        if bytes[end] == b'#' && end > start && is_blank(bytes[end - 1]) {
            break;
        }
        end += 1;
    }
    while end > start && is_blank(bytes[end - 1]) {
        end -= 1;
    }
    end
}

/// Whether an unquoted YAML key and its colon start at `pos`.
pub(crate) fn starts_bare_key(bytes: &[u8], pos: usize) -> bool {
    let key_end = skip(bytes, pos, is_ident);
    key_end > pos && bytes.get(skip(bytes, key_end, is_blank)) == Some(&b':')
}

/// Whether the value at `start` is exactly `[redacted]`, with only a comment after it and no indented line below it.
pub(crate) fn is_only_marker(bytes: &[u8], start: usize, key_indent: usize) -> bool {
    if !bytes[start..].starts_with(REDACTED.as_bytes()) {
        return false;
    }
    let after = start + REDACTED.len();
    let next = skip(bytes, after, is_blank);
    let line_end = match bytes.get(next) {
        None => return true,
        Some(b'#') if next > after => line_end(bytes, next),
        Some(b) if is_line_end(*b) => next,
        Some(_) => return false,
    };
    !has_indented_child(bytes, line_end, key_indent)
}
