//! Checks that a login file is a JSON object holding usable secrets, without copying any of them out.

use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// Where a login file keeps its secrets; usable when `keys` or `nested` holds one, a repeated key counting as its last value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginShape {
    /// Top-level keys; one non-blank string is enough.
    pub keys: &'static [&'static str],
    pub nested: Option<NestedShape>,
    /// The refusal when no secret is found.
    pub missing: &'static str,
}

/// An object under the top-level key `key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NestedShape {
    pub key: &'static str,
    pub keys: &'static [&'static str],
    /// Every key needs a non-blank string, not just one; without keys nothing is usable.
    pub all: bool,
}

impl LoginShape {
    /// The reason never quotes file bytes.
    pub fn check(&self, bytes: &[u8]) -> Result<(), &'static str> {
        let mut json = serde_json::Deserializer::from_slice(bytes);
        let usable = ObjectCheck {
            keys: self.keys,
            nested: self.nested,
            all: false,
        }
        .run(&mut json)
        .map_err(|_| "credential file must be a valid JSON object")?;
        json.end()
            .map_err(|_| "credential file contains trailing data")?;
        if usable { Ok(()) } else { Err(self.missing) }
    }
}

enum Slot {
    Nested(NestedShape),
    Own(usize),
    Other,
}

struct KeyMatch<'a>(&'a ObjectCheck);

impl Visitor<'_> for KeyMatch<'_> {
    type Value = Slot;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object key")
    }

    fn visit_str<E: Error>(self, key: &str) -> Result<Slot, E> {
        if let Some(nested) = self.0.nested.filter(|nested| nested.key == key) {
            return Ok(Slot::Nested(nested));
        }
        let own = self.0.keys.iter().position(|&own| own == key);
        Ok(own.map_or(Slot::Other, Slot::Own))
    }
}

impl<'de> DeserializeSeed<'de> for KeyMatch<'_> {
    type Value = Slot;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Slot, D::Error> {
        d.deserialize_str(self)
    }
}

struct ObjectCheck {
    keys: &'static [&'static str],
    nested: Option<NestedShape>,
    all: bool,
}

impl ObjectCheck {
    /// Refuses anything but an object, where the seed below answers `false`.
    fn run<'de, D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
        d.deserialize_map(ValueCheck::Object(self))
    }
}

enum ValueCheck {
    NonBlankText,
    Object(ObjectCheck),
}

impl<'de> DeserializeSeed<'de> for ValueCheck {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
        d.deserialize_any(self)
    }
}

macro_rules! unusable {
    ($($visit:ident($($value:ty)?)),* $(,)?) => {
        $(fn $visit<E>(self $(, _: $value)?) -> Result<bool, E> { Ok(false) })*
    };
}

impl<'de> Visitor<'de> for ValueCheck {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a credential JSON value")
    }

    fn visit_str<E: Error>(self, text: &str) -> Result<bool, E> {
        Ok(matches!(self, Self::NonBlankText) && !text.trim().is_empty())
    }

    unusable!(
        visit_bool(bool),
        visit_i64(i64),
        visit_u64(u64),
        visit_f64(f64),
        visit_unit(),
        visit_none(),
    );

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(false)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        let Self::Object(object) = self else {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            return Ok(false);
        };
        let (mut found, mut nested_usable) = (vec![false; object.keys.len()], false);
        while let Some(slot) = map.next_key_seed(KeyMatch(&object))? {
            match slot {
                Slot::Nested(NestedShape { keys, all, .. }) => {
                    nested_usable = map.next_value_seed(Self::Object(ObjectCheck {
                        keys,
                        nested: None,
                        all,
                    }))?;
                }
                Slot::Own(index) => found[index] = map.next_value_seed(Self::NonBlankText)?,
                Slot::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let own_usable = if object.all {
            !found.is_empty() && found.iter().all(|&usable| usable)
        } else {
            found.contains(&true)
        };
        Ok(nested_usable || own_usable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANY: LoginShape = LoginShape {
        keys: &["access", "api_key"],
        nested: Some(NestedShape {
            key: "oauth",
            keys: &["access", "refresh"],
            all: false,
        }),
        missing: "no secret",
    };
    const ALL: LoginShape = LoginShape {
        nested: Some(NestedShape {
            key: "oauth",
            keys: &["access", "refresh"],
            all: true,
        }),
        ..ANY
    };

    #[test]
    fn one_non_blank_secret_is_enough() {
        for body in [
            r#"{"access":"a"}"#,
            r#"{"x":[1,{"y":null}],"api_key":"k"}"#,
            r#"{"oauth":{"refresh":"r","access":null}}"#,
            r#"{"oauth":"text","api_key":"k"}"#,
            r#"{"access":"","access":"a"}"#,
        ] {
            assert_eq!(ANY.check(body.as_bytes()), Ok(()), "{body}");
        }
    }

    #[test]
    fn a_file_without_a_usable_secret_is_refused() {
        for body in [
            "{}",
            r#"{"access":"  "}"#,
            r#"{"access":1,"api_key":true}"#,
            r#"{"access":["a"],"api_key":{"access":"a"}}"#,
            r#"{"oauth":"a"}"#,
            r#"{"oauth":["a"]}"#,
            r#"{"oauth":{"other":"a"}}"#,
            r#"{"access":"a","access":""}"#,
            r#"{"oauth":{"access":"a"},"oauth":{}}"#,
        ] {
            assert_eq!(ANY.check(body.as_bytes()), Err("no secret"), "{body}");
        }
    }

    #[test]
    fn a_strict_nested_object_needs_every_key() {
        let check = |body: &str| ALL.check(body.as_bytes());
        assert_eq!(check(r#"{"oauth":{"access":"a","refresh":"r"}}"#), Ok(()));
        assert_eq!(check(r#"{"oauth":{},"api_key":"k"}"#), Ok(()));
        assert_eq!(check(r#"{"oauth":{"access":"a"}}"#), Err("no secret"));
        let blanked = r#"{"oauth":{"access":"a","refresh":"r","access":""}}"#;
        assert_eq!(check(blanked), Err("no secret"));
    }

    fn strict(keys: &'static [&'static str]) -> LoginShape {
        LoginShape {
            keys: &[],
            nested: Some(NestedShape {
                key: "oauth",
                keys,
                all: true,
            }),
            missing: "no secret",
        }
    }

    #[test]
    fn a_strict_object_without_keys_accepts_nothing() {
        for body in ["{}", r#"{"oauth":{}}"#, r#"{"oauth":{"access":"a"}}"#] {
            let verdict = strict(&[]).check(body.as_bytes());
            assert_eq!(verdict, Err("no secret"), "{body}");
        }
    }

    #[test]
    fn more_than_64_keys_are_each_counted() {
        let names = (0..70).map(|n| &*format!("k{n}").leak());
        let names: &'static [&'static str] = names.collect::<Vec<_>>().leak();
        let body = |names: &[&str]| {
            let fields: Vec<_> = names
                .iter()
                .map(|name| format!(r#""{name}":"v""#))
                .collect();
            format!(r#"{{"oauth":{{{}}}}}"#, fields.join(","))
        };
        let shape = strict(names);
        assert_eq!(shape.check(body(names).as_bytes()), Ok(()));
        for missing in [&names[1..], &names[..69], &names[..64]] {
            let verdict = shape.check(body(missing).as_bytes());
            assert_eq!(verdict, Err("no secret"));
        }
    }

    #[test]
    fn anything_but_one_json_object_is_refused() {
        for body in ["", "[]", "null", r#""a""#, r#"{"access":"a""#, "{'a':1}"] {
            let refused = Err("credential file must be a valid JSON object");
            assert_eq!(ANY.check(body.as_bytes()), refused, "{body}");
        }
        assert_eq!(
            ANY.check(br#"{"access":"a"} more"#),
            Err("credential file contains trailing data")
        );
    }
}
