use serde_json::Value;

use crate::names::is_sensitive_field;
use crate::scan::{
    has_indented_child, is_blank, is_ident, is_json_space, is_line_end, is_only_marker, is_quote,
    line_end, line_indent, quoted_end, skip, starts_bare_key, word_end, yaml_plain_end,
};
use crate::session::{Scrubbed, redact_json};
use crate::{BearerPrefixes, REDACTED};

const WHOLE_LINE_HEADERS: [&str; 4] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
];

/// Hides the values of sensitive names in JSON objects, YAML, headers, assignments and command line flags.
pub(crate) fn redact_fields(text: &str, prefixes: BearerPrefixes<'_>) -> Scrubbed {
    Fields {
        text,
        bytes: text.as_bytes(),
        prefixes,
        out: String::with_capacity(text.len()),
        complete: true,
        in_broken_json: false,
    }
    .run()
}

/// Every method that returns an offset has written the text before it to `out`.
struct Fields<'a> {
    text: &'a str,
    bytes: &'a [u8],
    prefixes: BearerPrefixes<'a>,
    out: String,
    complete: bool,
    in_broken_json: bool,
}

impl Fields<'_> {
    fn run(mut self) -> Scrubbed {
        let mut in_indent = true;
        let mut comment_line = false;
        let mut i = 0;
        while let Some(&b) = self.bytes.get(i) {
            if b == b'\n' {
                in_indent = true;
                comment_line = false;
            } else if in_indent && !matches!(b, b' ' | b'\t' | b'\r') {
                comment_line = b == b'#';
                in_indent = false;
            }

            if b == b'{' {
                if let Some(end) = self.json_object(i) {
                    i = end;
                    in_indent = false;
                    comment_line = false;
                    continue;
                }
                self.in_broken_json |= !comment_line;
            }
            i = if is_quote(b) {
                match self.quoted_key(i) {
                    Some(next) => next,
                    None => self.keep(i, i + 1),
                }
            } else if is_ident(b) && (i == 0 || !is_ident(self.bytes[i - 1])) {
                let key_end = skip(self.bytes, i, is_ident);
                match self.bare_key(i, key_end) {
                    Some(next) => next,
                    None => self.keep(i, key_end),
                }
            } else {
                let len = self.text[i..].chars().next().map_or(1, char::len_utf8);
                self.keep(i, i + len)
            };
        }
        Scrubbed {
            text: self.out,
            complete: self.complete,
        }
    }

    fn keep(&mut self, from: usize, to: usize) -> usize {
        self.out.push_str(&self.text[from..to]);
        to
    }

    fn hide(&mut self, from: usize, value: usize, end: usize) -> usize {
        self.keep(from, value);
        self.out.push_str(REDACTED);
        end
    }

    /// A value on deeper lines below its key stays as it is, so the text counts as incomplete.
    fn check_child(&mut self, after_line: usize, key_indent: usize) {
        self.complete &= !has_indented_child(self.bytes, after_line, key_indent);
    }

    fn json_object(&mut self, start: usize) -> Option<usize> {
        let mut stream =
            serde_json::Deserializer::from_str(&self.text[start..]).into_iter::<Value>();
        let mut value = stream.next()?.ok()?;
        let end = start + stream.byte_offset();
        self.complete &= redact_json(&mut value, self.prefixes);
        self.out.push_str(&value.to_string());
        Some(end)
    }

    /// `"key": value` outside a valid JSON object, so it is read as YAML.
    fn quoted_key(&mut self, start: usize) -> Option<usize> {
        let end = quoted_end(self.bytes, start);
        if end <= start + 2 || self.bytes[end - 1] != self.bytes[start] {
            return None;
        }
        let colon = skip(self.bytes, end, is_json_space);
        if self.bytes.get(colon) != Some(&b':') || !self.is_sensitive_quoted_key(start, end) {
            return None;
        }
        self.complete &= !self.in_broken_json;

        let indent = line_indent(self.bytes, start);
        let after_colon = colon + 1;
        let same_line = skip(self.bytes, after_colon, is_blank);
        let value = skip(self.bytes, same_line, is_json_space);
        let Some(&first) = self.bytes.get(value) else {
            self.complete = false;
            return Some(self.keep(start, value));
        };
        if first == b'#' && value == same_line && same_line > after_colon {
            self.check_child(line_end(self.bytes, value), indent);
            return Some(self.keep(start, after_colon));
        }
        if value > same_line {
            if first == b'#' || self.starts_key(value) {
                self.check_child(same_line, indent);
                return Some(self.keep(start, after_colon));
            }
            if first == b'-' && self.bytes.get(value + 1).is_none_or(|b| is_json_space(*b)) {
                self.complete = false;
                return Some(self.keep(start, after_colon));
            }
        }
        let end = yaml_plain_end(self.bytes, value);
        Some(self.mapping_value(start, after_colon, value, end, indent))
    }

    fn is_sensitive_quoted_key(&mut self, start: usize, end: usize) -> bool {
        let raw = &self.text[start + 1..end - 1];
        if self.bytes[start] != b'"' || !raw.contains('\\') {
            return is_sensitive_field(raw);
        }
        match serde_json::from_str::<String>(&self.text[start..end]) {
            Ok(decoded) => is_sensitive_field(&decoded),
            Err(_) => {
                self.complete = false;
                is_sensitive_field(raw)
            }
        }
    }

    fn starts_key(&self, pos: usize) -> bool {
        if !is_quote(self.bytes[pos]) {
            return starts_bare_key(self.bytes, pos);
        }
        let end = quoted_end(self.bytes, pos);
        end > pos + 1
            && self.bytes[end - 1] == self.bytes[pos]
            && self.bytes.get(skip(self.bytes, end, is_blank)) == Some(&b':')
    }

    /// `KEY=value`, `key: value`, `Header: value` and `--flag value`.
    fn bare_key(&mut self, start: usize, key_end: usize) -> Option<usize> {
        let key = &self.text[start..key_end];
        if !is_sensitive_field(key) {
            return None;
        }
        let next = *self.bytes.get(key_end)?;
        let is_flag = key.starts_with("--") && is_blank(next);
        if !is_flag && !matches!(next, b'=' | b':') {
            return None;
        }
        self.complete &= !self.in_broken_json;
        if next == b'=' {
            return self.word_value(start, key_end + 1);
        }
        if is_flag {
            let value = skip(self.bytes, key_end, is_blank);
            return match self.bytes.get(value) {
                Some(b'-') => None,
                _ => self.word_value(start, value),
            };
        }

        let indent = line_indent(self.bytes, start);
        let after_colon = key_end + 1;
        let value = skip(self.bytes, after_colon, is_blank);
        let first = self.bytes.get(value).copied();
        if first.is_none_or(is_line_end) {
            self.check_child(value, indent);
            return Some(self.keep(start, after_colon));
        }
        if value == after_colon {
            return None;
        }
        if first == Some(b'#') {
            self.check_child(line_end(self.bytes, value), indent);
            return Some(self.keep(start, after_colon));
        }
        let whole_line = WHOLE_LINE_HEADERS
            .iter()
            .any(|header| key.eq_ignore_ascii_case(header));
        let end = match whole_line {
            true => line_end(self.bytes, value),
            false => yaml_plain_end(self.bytes, value),
        };
        Some(self.mapping_value(start, after_colon, value, end, indent))
    }

    /// The value at `value` of the key at `from`; `plain_end` is its end if it has no quotes or brackets.
    fn mapping_value(
        &mut self,
        from: usize,
        after_colon: usize,
        value: usize,
        plain_end: usize,
        key_indent: usize,
    ) -> usize {
        if is_only_marker(self.bytes, value, key_indent) {
            return self.keep(from, value + REDACTED.len());
        }
        match self.bytes[value] {
            b'"' | b'\'' => self.quoted_value(from, value),
            b'|' | b'>' => {
                self.complete = false;
                self.keep(from, after_colon)
            }
            open @ (b'{' | b'[') => {
                let close = if open == b'{' { b'}' } else { b']' };
                let inner = skip(self.bytes, value + 1, is_json_space);
                self.complete &= self.bytes.get(inner) == Some(&close);
                self.keep(from, value + 1)
            }
            _ => {
                self.check_child(line_end(self.bytes, plain_end), key_indent);
                let plain = self.text[value..plain_end].trim_end_matches([' ', '\t']);
                match plain {
                    "null" | "true" | "false" => self.keep(from, plain_end),
                    _ => self.hide(from, value, plain_end),
                }
            }
        }
    }

    fn quoted_value(&mut self, from: usize, value: usize) -> usize {
        let end = quoted_end(self.bytes, value);
        let closed = end > value + 1 && self.bytes[end - 1] == self.bytes[value];
        if !closed {
            self.complete = false;
            return self.hide(from, value + 1, end);
        }
        if end == value + 2 {
            return self.keep(from, end);
        }
        self.hide(from, value + 1, end - 1);
        self.keep(end - 1, end)
    }

    fn word_value(&mut self, from: usize, value: usize) -> Option<usize> {
        let first = *self.bytes.get(value)?;
        if is_quote(first) {
            return Some(self.quoted_value(from, value));
        }
        if self.text[value..].starts_with(REDACTED) {
            let after = value + REDACTED.len();
            let ends_here = self
                .bytes
                .get(after)
                .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b';' | b'&' | b')' | b','));
            if ends_here {
                return Some(self.keep(from, after));
            }
        }
        let end = word_end(self.bytes, value);
        (end > value).then(|| self.hide(from, value, end))
    }
}
