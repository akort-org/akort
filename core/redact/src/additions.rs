//! What the rule for imported text hides beyond `redact_session_text`, found in the output of that function.

use std::ops::Range;

use serde_json::Value;

use crate::REDACTED;
use crate::names::{is_ordinary_value, is_sensitive_field};
use crate::scan::{
    is_blank, is_ident, is_json_space, is_line_end, is_quote, line_end, line_indent, quoted_end,
    skip,
};

pub(crate) const BEGIN: &str = "-----BEGIN ";
pub(crate) const END: &str = "-----END ";
const DASHES: &str = "-----";

const WHOLE_LINE_HEADERS: [&str; 4] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
];

/// Places of a text to hide. It holds no text, so nothing that was hidden before can come back through it.
#[derive(Default)]
pub(crate) struct Additions {
    pub(crate) ranges: Vec<Range<usize>>,
    /// Nothing proves where one of the secrets ends; all behind its start is hidden then.
    pub(crate) has_open_end: bool,
}

pub(crate) fn find_additions(text: &str) -> Additions {
    let (mut found, rest) = hidden_keys(text);
    let names = Names {
        text: &text[rest..],
        bytes: &text.as_bytes()[rest..],
        found: Additions::default(),
        cutoff: text.len() - rest,
        hidden_to: 0,
        object_end: 0,
    }
    .run();
    found.has_open_end |= names.has_open_end;
    let place = |range: Range<usize>| range.start + rest..range.end + rest;
    found.ranges.extend(names.ranges.into_iter().map(place));
    found
}

/// Finds PGP keys, and closing lines without their key, which hide everything before them. What stands behind the
/// last such line is a text of its own; its start is the second answer.
fn hidden_keys(text: &str) -> (Additions, usize) {
    const PRIVATE_KEY: &str = "PRIVATE KEY";

    let mut found = Additions::default();
    let (mut from, mut rest) = (0, 0);
    while let Some(marker) = text[from..].find(PRIVATE_KEY).map(|at| from + at) {
        let line = text[from..marker].rfind('\n').map_or(from, |at| from + at);
        let before = &text[line..marker];
        from = marker + PRIVATE_KEY.len();
        let after = &text[from..];
        let after = after.strip_prefix(" BLOCK").unwrap_or(after);
        let Some(body) = after.strip_prefix(DASHES) else {
            continue;
        };
        let body_start = text.len() - body.len();
        let (begin, end) = (before.rfind(BEGIN), before.rfind(END));
        if end > begin {
            found.ranges.push(0..body_start);
            found.has_open_end = true;
            rest = body_start;
        } else if let Some(begin) = begin.map(|at| line + at) {
            let own_end = own_end(body, &text[begin + BEGIN.len()..body_start]);
            from = own_end.map_or(text.len(), |end| body_start + end);
            found.has_open_end |= own_end.is_none();
            found.ranges.push(begin..from);
        }
    }
    (found, rest)
}

/// The end of the closing line for `label` in `body`, if it stands alone on its line and before any other key.
pub(crate) fn own_end(body: &str, label: &str) -> Option<usize> {
    let end = body.find(END)?;
    let after = body[end + END.len()..].strip_prefix(label)?;
    let line = body[..end].rfind('\n')? + 1;
    let rest_of_line = after.split('\n').next().unwrap_or_default();
    let is_own = !body[..end].contains(BEGIN)
        && body[line..end].chars().all(|c| " \t>\"'`".contains(c))
        && rest_of_line.chars().all(|c| " \t\r\"'`,;)]}".contains(c));
    is_own.then_some(body.len() - after.len())
}

/// Finds the values of sensitive names in YAML, headers, assignments, command line flags and broken JSON.
struct Names<'a> {
    text: &'a str,
    bytes: &'a [u8],
    found: Additions,
    /// From here on all is hidden.
    cutoff: usize,
    /// The end of the last value that was hidden. An object that starts before it is plain text.
    hidden_to: usize,
    /// The end of the last valid object. The base may have written it anew on one line.
    object_end: usize,
}

/// A name and where its value may start.
#[derive(Clone, Copy)]
struct Key<'a> {
    name: &'a str,
    start: usize,
    after_sign: usize,
    sign: Sign,
    /// Broken JSON writes it so; its value may stand on a later line.
    is_quoted: bool,
    /// The form can also be code, prose or an id: `name:value`, or a blank before the sign.
    is_loose: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sign {
    Colon,
    Equals,
    /// The blank after `--flag`.
    Flag,
}

impl<'a> Names<'a> {
    fn run(mut self) -> Additions {
        let mut i = 0;
        while i < self.cutoff {
            let b = self.bytes[i];
            if b == b'{'
                && i >= self.hidden_to
                && let Some(end) = self.object(i)
            {
                self.object_end = end;
                i = end;
                continue;
            }
            let (key, next) = if is_quote(b) {
                (self.quoted_key(i), i + 1)
            } else if self.is_marker(i) {
                let end = i + REDACTED.len();
                (self.bare_key(i, end), end)
            } else if is_ident(b) && (i == 0 || !is_ident(self.bytes[i - 1])) {
                let end = skip(self.bytes, i, is_ident);
                (self.bare_key(i, end), end)
            } else {
                (None, i + 1)
            };
            if let Some(key) = key {
                self.value(key);
            }
            i = next;
        }
        self.found
    }

    /// Nothing proves an end behind `at`.
    fn cut(&mut self, at: usize) {
        self.found.ranges.push(at..self.bytes.len());
        self.found.has_open_end = true;
        self.cutoff = self.cutoff.min(at);
    }

    fn is_marker(&self, at: usize) -> bool {
        self.bytes[at..].starts_with(REDACTED.as_bytes())
    }

    /// Judges each string of the valid object at `start` on its own and returns the end of the object.
    ///
    /// `None` if it is no object, or if one of its names has a value that the base would have hidden: then the base
    /// did not read it as an object, so it is plain text here too.
    fn object(&mut self, start: usize) -> Option<usize> {
        const NO_SECRET: &str = r#""[redacted]" "" null true false {} []"#;
        let mut stream =
            serde_json::Deserializer::from_str(&self.text[start..]).into_iter::<Value>();
        stream.next()?.ok()?;
        let end = start + stream.byte_offset();
        let (mut found, mut at) = (Additions::default(), start);
        while let Some(quote) = self.text[at..end].find('"').map(|found| at + found) {
            at = quoted_end(self.bytes, quote);
            let (string, offsets) = decode(&self.text[quote + 1..at - 1])?;
            let colon = skip(self.bytes, at, is_json_space);
            if self.bytes[colon] == b':' && is_sensitive_field(&string) {
                let value = &self.text[skip(self.bytes, colon + 1, is_json_space)..];
                if !NO_SECRET.split(' ').any(|known| value.starts_with(known)) {
                    return None;
                }
            }
            let inner = find_additions(&string);
            found.has_open_end |= inner.has_open_end;
            let from = quote + 1;
            let place = |part: Range<usize>| from + offsets[part.start]..from + offsets[part.end];
            found.ranges.extend(inner.ranges.into_iter().map(place));
        }
        self.found.ranges.extend(found.ranges);
        self.found.has_open_end |= found.has_open_end;
        Some(end)
    }

    /// `"key": value` outside a valid JSON object, and `'key' = value`.
    fn quoted_key(&self, start: usize) -> Option<Key<'a>> {
        let close = self.closing_quote(start)?;
        let at = skip(self.bytes, close + 1, is_json_space);
        let sign = match self.bytes.get(at) {
            Some(b':') => Sign::Colon,
            Some(b'=') if !self.bytes[close..at].iter().any(|b| is_line_end(*b)) => Sign::Equals,
            _ => return None,
        };
        let name = &self.text[start + 1..close];
        let is_sensitive = if self.bytes[start] != b'"' || !name.contains('\\') {
            names_a_secret(name)
        } else {
            // A name that cannot be decoded can be any.
            serde_json::from_str::<String>(&self.text[start..=close])
                .map_or(true, |name| names_a_secret(&name))
        };
        is_sensitive.then_some(Key {
            name,
            start,
            after_sign: at + 1,
            sign,
            is_quoted: true,
            is_loose: sign == Sign::Equals,
        })
    }

    /// `KEY=value`, `key: value`, `--flag value` and the `\"key\": value` of broken JSON.
    fn bare_key(&self, start: usize, end: usize) -> Option<Key<'a>> {
        let name = &self.text[start..end];
        if !names_a_secret(name) {
            return None;
        }
        let quote = skip(self.bytes, end, |b| b == b'\\');
        let is_quoted = quote > end && self.bytes.get(quote).is_some_and(|b| is_quote(*b));
        let after_name = if is_quoted { quote + 1 } else { end };
        let at = skip(self.bytes, after_name, is_blank);
        let (sign, after_sign) = match self.bytes.get(at) {
            _ if at > end && !is_quoted && name.starts_with("--") => (Sign::Flag, end + 1),
            Some(b':') => (Sign::Colon, at + 1),
            Some(b'=') => (Sign::Equals, at + 1),
            _ => return None,
        };
        let is_tight = sign == Sign::Colon
            && !self
                .bytes
                .get(after_sign)
                .is_some_and(|b| is_json_space(*b));
        Some(Key {
            name,
            start,
            after_sign,
            sign,
            is_quoted,
            is_loose: !is_quoted && (is_tight || (sign != Sign::Flag && at > end)),
        })
    }

    /// `Cookie:read=x`: a header that holds a pair is one, whatever word its value begins with.
    fn is_header_line(&self, key: Key<'_>, value: usize) -> bool {
        let header = |name: &&str| key.name.eq_ignore_ascii_case(name);
        key.sign == Sign::Colon
            && WHOLE_LINE_HEADERS.iter().any(header)
            && self.text[value..line_end(self.bytes, value)].contains('=')
    }

    fn value(&mut self, key: Key<'_>) {
        // A name holds no sign and no line end, so nobody knows which quote opens.
        if key.name.contains([':', '=', '\n']) {
            return self.cut(key.start);
        }
        let mut value = skip(self.bytes, key.after_sign, is_blank);
        if self.ends_line(value, key.after_sign) {
            if key.sign != Sign::Colon {
                return;
            }
            let Some(below) = self.value_below(key, value) else {
                return;
            };
            value = below;
        }
        let rest = &self.text[value..];
        let first = self.bytes[value];
        if key.is_loose
            && (first == b':'
                || rest.starts_with("//")
                || (is_quote(first) && self.ends_a_quoted_text(key.start, value))
                || (is_ordinary_value(key.name, rest) && !self.is_header_line(key, value)))
        {
            return;
        }
        if is_quote(first) {
            return self.quoted_value(key, value);
        }
        if key.sign == Sign::Flag && first == b'-' {
            return;
        }
        let is_colon = key.sign == Sign::Colon;
        let is_literal = self.is_literal(value);
        let opens_bracket = matches!(first, b'{' | b'[') && !self.is_marker(value);
        if (opens_bracket && !is_literal) || (is_colon && matches!(first, b'|' | b'>')) {
            return self.cut(value);
        }
        let line_end = line_end(self.bytes, value);
        // Of `secrets={` the base hides the bracket too, so only the deeper line tells that one was there.
        if is_colon || self.text[value..line_end].trim_end() == REDACTED {
            self.hide_below(key, line_end);
        }
        if !(is_colon && is_literal) {
            self.hide_line(value);
        }
    }

    /// The value of a quoted name after line ends, as JSON writes it. What else stands there is hidden with all
    /// after it, but another name that is not indented deeper is no value.
    fn value_below(&mut self, key: Key<'_>, from: usize) -> Option<usize> {
        let (at, indent) = self.content(line_end(self.bytes, from))?;
        let is_name = self.starts_name(at, !key.is_quoted);
        if is_name && indent <= self.line(key.start).1 {
            return None;
        }
        let is_next = key.is_quoted && skip(self.bytes, from, is_json_space) == at;
        if is_next && !is_name && self.bytes[at] != b'-' {
            return Some(at);
        }
        self.cut(at);
        None
    }

    /// Hides all from the next line on if it is indented deeper than the one of `key`, so that the value goes on.
    fn hide_below(&mut self, key: Key<'_>, line_end: usize) {
        if let Some((at, indent)) = self.content(line_end)
            && indent > self.line(key.start).1
        {
            self.cut(at);
        }
    }

    /// A closing quote that proves nothing counts as none: the value is hidden with all after it.
    fn quoted_value(&mut self, key: Key<'_>, quote: usize) {
        let is_member = key.is_quoted && key.sign == Sign::Colon;
        let proof = self.closing_quote(quote).filter(|close| {
            self.quoted_key(quote).is_none() && self.ends_value(close + 1, is_member)
        });
        let Some(close) = proof else {
            return self.cut(quote);
        };
        if WHOLE_LINE_HEADERS
            .iter()
            .any(|header| key.name.eq_ignore_ascii_case(header))
        {
            self.found.ranges.push(quote..close);
            self.hide_below(key, line_end(self.bytes, close));
            self.hide_line(close);
        } else if close > quote + 1 {
            self.found.ranges.push(quote + 1..close);
            self.hidden_to = self.hidden_to.max(close + 1);
        }
    }

    /// Hides the line from `from` on. After a `\`, `Bearer` or `Basic` at its end the value goes on below.
    fn hide_line(&mut self, from: usize) {
        let end = line_end(self.bytes, from);
        self.found.ranges.push(from..end);
        self.hidden_to = self.hidden_to.max(end);
        let line = self.text[from..end].trim_end();
        let is_word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        let last_word = &line[line.trim_end_matches(is_word).len()..];
        let is_scheme = ["bearer", "basic"].contains(&last_word.to_ascii_lowercase().as_str());
        if line.ends_with('\\') || is_scheme {
            self.cut(end);
        }
    }

    fn closing_quote(&self, quote: usize) -> Option<usize> {
        let close = quoted_end(self.bytes, quote) - 1;
        let escapes = self.bytes[..close].iter().rev();
        let escapes = escapes.take_while(|b| **b == b'\\').count();
        (close > quote && self.bytes[close] == self.bytes[quote] && escapes % 2 == 0)
            .then_some(close)
    }

    /// Where the line of `pos` starts and its indent. A valid object on it may have had lines of its own, so the
    /// line starts behind it, and its indent is not known: it counts as none.
    fn line(&self, pos: usize) -> (usize, usize) {
        let start = self.text[..pos].rfind('\n').map_or(0, |at| at + 1);
        match self.object_end > start {
            true => (self.object_end, 0),
            false => (start, line_indent(self.bytes, pos)),
        }
    }

    /// The next line that is neither blank nor a comment: where its text starts, and its indent.
    fn content(&self, line_end_at: usize) -> Option<(usize, usize)> {
        let mut pos = line_end_at;
        loop {
            let start = skip(self.bytes, pos, is_line_end);
            pos = skip(self.bytes, start, is_blank);
            match self.bytes.get(pos)? {
                b if is_line_end(*b) => {}
                b'#' => pos = line_end(self.bytes, pos),
                _ => return Some((pos, pos - start)),
            }
        }
    }

    /// Whether a name, with or without quotes or already hidden, and its colon start at `at`, or a flag.
    fn starts_name(&self, at: usize, or_flag: bool) -> bool {
        let end = match self.bytes[at] {
            b if is_quote(b) => self.closing_quote(at).map_or(at, |close| close + 1),
            _ if self.is_marker(at) => at + REDACTED.len(),
            _ => skip(self.bytes, at, is_ident),
        };
        let next = skip(self.bytes, end, is_blank);
        (end > at && self.bytes.get(next) == Some(&b':'))
            || (or_flag && next > end && self.bytes[at..].starts_with(b"--"))
    }

    /// Whether nothing but a comment stands between `at` and the end of the line.
    fn ends_line(&self, at: usize, after_sign: usize) -> bool {
        let is_end = |at: usize| self.bytes.get(at).is_none_or(|b| is_line_end(*b));
        let is_comment = at > after_sign && self.bytes.get(at) == Some(&b'#');
        is_end(at) || (is_comment && (is_end(at + 1) || is_blank(self.bytes[at + 1])))
    }

    /// `null`, `true`, `false`, `{}` and `[]`, with at most a comment after them.
    fn is_literal(&self, value: usize) -> bool {
        ["null", "true", "false", "{}", "[]"].iter().any(|literal| {
            let after = value + literal.len();
            self.text[value..].starts_with(literal)
                && self.ends_line(skip(self.bytes, after, is_blank), after)
        })
    }

    /// Whether the quote after a name closes a text that ends in the name, as in `ask("password:")`.
    fn ends_a_quoted_text(&self, name: usize, quote: usize) -> bool {
        let (mut at, mut is_open) = (self.line(name).0, false);
        while at < name {
            is_open ^= self.bytes[at] == self.bytes[quote];
            at += if self.bytes[at] == b'\\' { 2 } else { 1 };
        }
        is_open && self.ends_value(quote + 1, false)
    }

    /// Whether what follows a closing quote proves that the value ends there. Behind a quoted name only what JSON
    /// writes does: a quote inside of a broken value often has a blank after it.
    fn ends_value(&self, after: usize, is_member: bool) -> bool {
        let at = match is_member {
            true => skip(self.bytes, after, is_blank),
            false => after,
        };
        self.bytes.get(at).is_none_or(|b| {
            is_line_end(*b)
                || matches!(b, b',' | b'}' | b']')
                || (!is_member && matches!(b, b' ' | b'\t' | b';' | b')'))
        })
    }
}

/// A hidden name still is one: of `tok_my_password:x` the base leaves `[redacted]:x`.
fn names_a_secret(name: &str) -> bool {
    name == REDACTED || is_sensitive_field(name)
}

/// The text of a JSON string and, for each of its bytes and for its end, the offset in `raw`.
fn decode(raw: &str) -> Option<(String, Vec<usize>)> {
    let (mut text, mut offsets, mut at) = (String::new(), Vec::new(), 0);
    while let Some(c) = raw[at..].chars().next() {
        let len = match raw.as_bytes()[at..] {
            // Two escapes that are one character.
            [
                b'\\',
                b'u',
                b'd' | b'D',
                b'8' | b'9' | b'a' | b'b' | b'A' | b'B',
                ..,
            ] => 12,
            [b'\\', b'u', ..] => 6,
            [b'\\', ..] => 2,
            _ => c.len_utf8(),
        };
        if c == '\\' {
            let escape = format!("\"{}\"", raw.get(at..at + len)?);
            text.push_str(&serde_json::from_str::<String>(&escape).ok()?);
        } else {
            text.push(c);
        }
        offsets.resize(text.len(), at);
        at += len;
    }
    offsets.push(at);
    Some((text, offsets))
}
