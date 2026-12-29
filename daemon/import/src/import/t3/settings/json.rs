// SPDX-License-Identifier: AGPL-3.0-only
//! Lenient JSON whose object keys keep their duplicates and whose values stay undecoded.

use std::fmt;

use serde::Deserializer as _;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;

pub(super) type Pairs<'a> = Vec<(String, &'a RawValue)>;

/// Blanks a byte order mark, comments and trailing commas in place; line and column stay right.
pub(super) fn lenient(bytes: &mut [u8]) {
    if bytes.starts_with(b"\xEF\xBB\xBF") {
        bytes[..3].fill(b' ');
    }
    let mut comma = None;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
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
                    rest.iter().position(|b| *b == b'\n')
                } else {
                    rest[2..]
                        .windows(2)
                        .position(|pair| pair == b"*/")
                        .map(|end| end + 4)
                }
                .unwrap_or(rest.len());
                for byte in &mut bytes[at..at + len] {
                    if *byte != b'\n' {
                        *byte = b' ';
                    }
                }
                at += len;
                continue;
            }
            b',' => comma = Some(at),
            b'}' | b']' => {
                if let Some(comma) = comma.take() {
                    bytes[comma] = b' ';
                }
            }
            byte if byte.is_ascii_whitespace() => {}
            _ => comma = None,
        }
        at += 1;
    }
}

/// The entries of one JSON object in order; keys outside `wanted` are skipped without a copy of the value.
pub(super) fn pairs<'a>(
    text: &'a str,
    wanted: Option<&[&str]>,
) -> Result<Pairs<'a>, serde_json::Error> {
    let mut json = serde_json::Deserializer::from_str(text);
    let pairs = json.deserialize_map(PairsVisitor { wanted })?;
    json.end()?;
    Ok(pairs)
}

struct PairsVisitor<'w> {
    wanted: Option<&'w [&'w str]>,
}

impl<'de> Visitor<'de> for PairsVisitor<'_> {
    type Value = Pairs<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            if self
                .wanted
                .is_none_or(|wanted| wanted.contains(&key.as_str()))
            {
                out.push((key, map.next_value()?));
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(out)
    }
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
        for broken in ["\"\\", "/*", "/", "\"", ",", "{\"a\":1} /* open"] {
            lenient(&mut broken.as_bytes().to_vec());
        }
    }

    #[test]
    fn duplicate_keys_survive_and_unwanted_ones_do_not() {
        let found = pairs(r#"{"a":1,"b":{"x":[]},"\u0061":2}"#, Some(&["a"])).unwrap();
        let seen: Vec<_> = found.iter().map(|(k, v)| (k.as_str(), v.get())).collect();
        assert_eq!(seen, [("a", "1"), ("a", "2")]);
        assert!(pairs("[]", None).is_err());
        assert!(pairs("{} {}", None).is_err());
    }
}
