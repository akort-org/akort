// SPDX-License-Identifier: AGPL-3.0-only
//! Lenient JSON whose object keys keep their duplicates and whose values stay undecoded.

use std::borrow::Cow;
use std::fmt;

use serde::Deserializer as _;
use serde::de::{DeserializeSeed, Error, IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;

use super::plain::plain;

/// `None` stands for an escaped key that is not plain, so its text was never copied.
pub(super) type Key<'a> = Option<Cow<'a, str>>;
pub(super) type Pairs<'a> = Vec<(Key<'a>, &'a RawValue)>;

/// Blanks a byte order mark, comments and trailing commas in place; an unclosed comment stays an error.
pub(super) fn lenient(bytes: &mut [u8]) {
    if bytes.starts_with(b"\xEF\xBB\xBF") {
        bytes[..3].fill(b' ');
    }
    let mut comma = None;
    let mut previous = b',';
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        match byte {
            b'"' => {
                comma = None;
                at += 1;
                while at < bytes.len() && bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
            }
            b'/' if matches!(bytes.get(at + 1), Some(b'/' | b'*')) => {
                let rest = &bytes[at..];
                let len = if rest[1] == b'/' {
                    rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len())
                } else {
                    match rest[2..].windows(2).position(|pair| pair == b"*/") {
                        Some(end) => end + 4,
                        None => return,
                    }
                };
                for byte in &mut bytes[at..at + len] {
                    if *byte != b'\n' {
                        *byte = b' ';
                    }
                }
                at += len;
                continue;
            }
            // Only a comma after a value can be a trailing one.
            b',' => comma = (!matches!(previous, b'{' | b'[' | b',' | b':')).then_some(at),
            b'}' | b']' => {
                if let Some(comma) = comma.take() {
                    bytes[comma] = b' ';
                }
            }
            _ if byte.is_ascii_whitespace() => {}
            _ => comma = None,
        }
        if !byte.is_ascii_whitespace() {
            previous = byte;
        }
        at += 1;
    }
}

/// The entries of one JSON object in order; keys outside `wanted` are skipped with their value.
pub(super) fn pairs<'a>(
    text: &'a str,
    wanted: Option<&'static [&'static str]>,
) -> Result<Pairs<'a>, serde_json::Error> {
    let mut json = serde_json::Deserializer::from_str(text);
    let pairs = json.deserialize_map(PairsVisitor(wanted))?;
    json.end()?;
    Ok(pairs)
}

struct PairsVisitor(Option<&'static [&'static str]>);

impl<'de> Visitor<'de> for PairsVisitor {
    type Value = Pairs<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        while let Some(key) = map.next_key_seed(KeySeed(self.0))? {
            match key {
                Found::Key(key) => out.push((key, map.next_value()?)),
                Found::Unwanted => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(out)
    }
}

enum Found<'a> {
    Key(Key<'a>),
    Unwanted,
}

struct KeySeed(Option<&'static [&'static str]>);

impl<'de> DeserializeSeed<'de> for KeySeed {
    type Value = Found<'de>;

    fn deserialize<D: serde::Deserializer<'de>>(self, json: D) -> Result<Self::Value, D::Error> {
        json.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for KeySeed {
    type Value = Found<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a key")
    }

    fn visit_borrowed_str<E: Error>(self, key: &'de str) -> Result<Self::Value, E> {
        match self.0 {
            None => Ok(Found::Key(Some(Cow::Borrowed(key)))),
            Some(_) => self.visit_str(key),
        }
    }

    /// Serde unescapes a key into its own buffer; it is only looked at here and copied when plain.
    fn visit_str<E: Error>(self, key: &str) -> Result<Self::Value, E> {
        Ok(match self.0 {
            None => Found::Key(plain(key).then(|| Cow::Owned(key.to_owned()))),
            Some(wanted) => match wanted.iter().find(|name| **name == key) {
                Some(name) => Found::Key(Some(Cow::Borrowed(name))),
                None => Found::Unwanted,
            },
        })
    }
}

pub(super) fn is_repeated(pairs: &Pairs<'_>, key: &str) -> bool {
    pairs
        .iter()
        .filter(|(name, _)| name.as_deref() == Some(key))
        .count()
        > 1
}

pub(super) fn is_string(raw: &RawValue) -> bool {
    raw.get().starts_with('"')
}

/// The string inside the source text; one with an escape has no such slice and is never decoded.
pub(super) fn text(raw: &RawValue) -> Option<&str> {
    let text = raw.get().strip_prefix('"')?.strip_suffix('"')?;
    (!text.contains('\\')).then_some(text)
}

pub(super) fn is_null(raw: &RawValue) -> bool {
    raw.get() == "null"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_and_trailing_commas_are_blanked_only_outside_strings() {
        let source = "\u{feff}{ // a \"quote\"\n \"u\": \"http://x/*,]*/\\\"\", /* , } */ \"l\": [1, /**/ ], }";
        let mut bytes = source.as_bytes().to_vec();
        lenient(&mut bytes);
        assert_eq!(bytes.len(), source.len());
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"u": "http://x/*,]*/\"", "l": [1]})
        );
        for broken in [
            "\"\\",
            "/*",
            "/*/",
            "/",
            "\"",
            ",",
            "[,]",
            "{ , }",
            "[1,,]",
            "{\"a\":,}",
            "{\"a\":1} /* open",
        ] {
            let mut bytes = broken.as_bytes().to_vec();
            lenient(&mut bytes);
            assert_eq!(bytes, broken.as_bytes(), "stays a syntax error");
        }
    }

    #[test]
    fn duplicate_keys_survive_and_unwanted_ones_do_not() {
        let found = pairs(r#"{"a":1,"b":{"x":[]},"\u0061":2}"#, Some(&["a"])).unwrap();
        let seen: Vec<_> = found.iter().map(|(k, v)| (k.as_deref(), v.get())).collect();
        assert_eq!(seen, [(Some("a"), "1"), (Some("a"), "2")]);
        assert!(is_repeated(&found, "a"));
        assert!(pairs("[]", None).is_err());
        assert!(pairs("{} {}", None).is_err());
    }

    #[test]
    fn strings_and_keys_are_slices_of_the_source() {
        let source = r#"{"key": "value", "sk-\u0061bcdefgh": "\u0061", "\u0062": 1}"#;
        let inside = |part: &str| source.as_bytes().as_ptr_range().contains(&part.as_ptr());
        let found = pairs(source, None).unwrap();
        assert!(matches!(&found[0].0, Some(Cow::Borrowed(key)) if inside(key)));
        assert!(text(found[0].1).is_some_and(inside));
        assert_eq!(found[1].0, None, "an escaped credential is not copied");
        assert_eq!(text(found[1].1), None, "an escaped value is not decoded");
        assert_eq!(found[2].0.as_deref(), Some("b"));
        assert_eq!(text(found[2].1), None);
    }
}
