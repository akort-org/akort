//! Strict RFC 8259 JSON for the handoff files `akortd` and the desktop exchange.

use std::path::PathBuf;

const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    /// The number's exact source text, so integers are converted without float rounding.
    Number(String),
    String(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

pub fn parse(text: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(text).map_err(|_| "JSON is not UTF-8".to_owned())?;
    if text.starts_with('\u{feff}') {
        return Err("JSON starts with a byte order mark".to_owned());
    }
    let mut parser = Parser {
        bytes: text.as_bytes(),
        at: 0,
    };
    parser.skip_ws();
    let value = parser.value(0)?;
    parser.skip_ws();
    if parser.at != parser.bytes.len() {
        return Err(format!("trailing data at byte {}", parser.at));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn err(&self, what: &str) -> String {
        format!("{what} at byte {}", self.at)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn literal(&mut self, word: &str, value: Value) -> Result<Value, String> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(value)
        } else {
            Err(self.err("invalid literal"))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err(self.err("nesting too deep"));
        }
        match self.peek() {
            Some(b'n') => self.literal("null", Value::Null),
            Some(b't') => self.literal("true", Value::Bool(true)),
            Some(b'f') => self.literal("false", Value::Bool(false)),
            Some(b'"') => self.string().map(Value::String),
            Some(b'[') => self.array(depth),
            Some(b'{') => self.object(depth),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.err("expected a value")),
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, String> {
        self.at += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.skip_ws();
            items.push(self.value(depth + 1)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.err("expected `,` or `]`")),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, String> {
        self.at += 1;
        let mut fields: Vec<(String, Value)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(Value::Object(fields));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected an object key"));
            }
            let key = self.string()?;
            if fields.iter().any(|(existing, _)| *existing == key) {
                return Err(self.err(&format!("duplicate key `{key}`")));
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err("expected `:`"));
            }
            self.at += 1;
            self.skip_ws();
            let value = self.value(depth + 1)?;
            fields.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Ok(Value::Object(fields));
                }
                _ => return Err(self.err("expected `,` or `}`")),
            }
        }
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.at += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(self.err("leading zero in number"));
                }
            }
            Some(b'1'..=b'9') => self.digits(),
            _ => return Err(self.err("invalid number")),
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("invalid fraction"));
            }
            self.digits();
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("invalid exponent"));
            }
            self.digits();
        }
        let text = std::str::from_utf8(&self.bytes[start..self.at]).expect("ASCII number");
        Ok(Value::Number(text.to_owned()))
    }

    fn digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let hex = self
            .bytes
            .get(self.at..self.at + 4)
            .and_then(|h| std::str::from_utf8(h).ok())
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| self.err("invalid \\u escape"))?;
        self.at += 4;
        Ok(u32::from_str_radix(hex, 16).expect("hex digits"))
    }

    fn string(&mut self) -> Result<String, String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let start = self.at;
            while let Some(b) = self.peek() {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.at += 1;
            }
            out.push_str(std::str::from_utf8(&self.bytes[start..self.at]).expect("UTF-8 input"));
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    let escape = self.peek().ok_or_else(|| self.err("unterminated escape"))?;
                    self.at += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => out.push(self.unicode_escape()?),
                        _ => return Err(self.err("invalid escape")),
                    }
                }
                Some(_) => return Err(self.err("unescaped control character in string")),
                None => return Err(self.err("unterminated string")),
            }
        }
    }

    fn unicode_escape(&mut self) -> Result<char, String> {
        let high = self.hex4()?;
        let code = match high {
            0xD800..=0xDBFF => {
                if !self.bytes[self.at..].starts_with(b"\\u") {
                    return Err(self.err("unpaired high surrogate"));
                }
                self.at += 2;
                let low = self.hex4()?;
                if !(0xDC00..=0xDFFF).contains(&low) {
                    return Err(self.err("invalid low surrogate"));
                }
                0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
            }
            0xDC00..=0xDFFF => return Err(self.err("unpaired low surrogate")),
            other => other,
        };
        char::from_u32(code).ok_or_else(|| self.err("invalid code point"))
    }
}

pub fn escape_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Fields of `akort_daemon_updater::updater::control::DesktopHandoffRecord`; unknown keys are ignored like serde does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopHandoffRecord {
    pub schema_version: u32,
    pub update_id: String,
    pub version: String,
    pub source_sha: String,
    pub min_schema_version: u32,
    pub target: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub artifact_path: PathBuf,
    pub requested_at_ms: i64,
    pub daemon_disruption: bool,
    pub signed_manifest_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopHandoffFailure {
    pub update_id: String,
    pub error: String,
}

struct Fields(Vec<(String, Value)>);

impl Fields {
    fn take(&mut self, key: &str) -> Result<Value, String> {
        let at = self
            .0
            .iter()
            .position(|(k, _)| k == key)
            .ok_or_else(|| format!("missing field `{key}`"))?;
        Ok(self.0.remove(at).1)
    }

    fn string(&mut self, key: &str) -> Result<String, String> {
        match self.take(key)? {
            Value::String(s) => Ok(s),
            _ => Err(format!("field `{key}` is not a string")),
        }
    }

    fn bool(&mut self, key: &str) -> Result<bool, String> {
        match self.take(key)? {
            Value::Bool(b) => Ok(b),
            _ => Err(format!("field `{key}` is not a boolean")),
        }
    }

    fn integer<T: std::str::FromStr>(&mut self, key: &str) -> Result<T, String> {
        match self.take(key)? {
            Value::Number(n) if !n.contains(['.', 'e', 'E']) => n
                .parse()
                .map_err(|_| format!("field `{key}` is out of range")),
            _ => Err(format!("field `{key}` is not an integer")),
        }
    }
}

fn object(value: Value, what: &str) -> Result<Fields, String> {
    match value {
        Value::Object(fields) => Ok(Fields(fields)),
        _ => Err(format!("{what} is not a JSON object")),
    }
}

impl DesktopHandoffRecord {
    pub fn parse(raw: &[u8]) -> Result<Self, String> {
        let mut f = object(parse(raw)?, "desktop handoff record")?;
        Ok(Self {
            schema_version: f.integer("schema_version")?,
            update_id: f.string("update_id")?,
            version: f.string("version")?,
            source_sha: f.string("source_sha")?,
            min_schema_version: f.integer("min_schema_version")?,
            target: f.string("target")?,
            sha256: f.string("sha256")?,
            size_bytes: f.integer("size_bytes")?,
            artifact_path: PathBuf::from(f.string("artifact_path")?),
            requested_at_ms: f.integer("requested_at_ms")?,
            daemon_disruption: f.bool("daemon_disruption")?,
            signed_manifest_json: f.string("signed_manifest_json")?,
        })
    }

    #[cfg(test)]
    pub fn to_json(&self) -> String {
        format!(
            "{{\"schema_version\":{},\"update_id\":{},\"version\":{},\"source_sha\":{},\"min_schema_version\":{},\"target\":{},\"sha256\":{},\"size_bytes\":{},\"artifact_path\":{},\"requested_at_ms\":{},\"daemon_disruption\":{},\"signed_manifest_json\":{}}}",
            self.schema_version,
            escape_string(&self.update_id),
            escape_string(&self.version),
            escape_string(&self.source_sha),
            self.min_schema_version,
            escape_string(&self.target),
            escape_string(&self.sha256),
            self.size_bytes,
            escape_string(&self.artifact_path.to_string_lossy()),
            self.requested_at_ms,
            self.daemon_disruption,
            escape_string(&self.signed_manifest_json),
        )
    }
}

impl DesktopHandoffFailure {
    pub fn to_json(&self) -> String {
        format!(
            "{{\"update_id\":{},\"error\":{}}}",
            escape_string(&self.update_id),
            escape_string(&self.error)
        )
    }

    #[cfg(test)]
    pub fn parse(raw: &[u8]) -> Result<Self, String> {
        let mut f = object(parse(raw)?, "desktop handoff failure")?;
        Ok(Self {
            update_id: f.string("update_id")?,
            error: f.string("error")?,
        })
    }
}

pub fn parse_string_list(raw: &[u8]) -> Result<Vec<String>, String> {
    match parse(raw)? {
        Value::Array(items) => items
            .into_iter()
            .map(|item| match item {
                Value::String(s) => Ok(s),
                _ => Err("consumed handoff list holds a non-string".to_owned()),
            })
            .collect(),
        _ => Err("consumed handoff list is not a JSON array".to_owned()),
    }
}

pub fn string_list_to_json(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| escape_string(s)).collect();
    format!("[{}]", inner.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> DesktopHandoffRecord {
        DesktopHandoffRecord {
            schema_version: 1,
            update_id: "upd-1".into(),
            version: "1.2.3".into(),
            source_sha: "abc".into(),
            min_schema_version: 4,
            target: "x86_64-unknown-linux-gnu".into(),
            sha256: "00".repeat(32),
            size_bytes: 1 << 40,
            artifact_path: PathBuf::from("/s/updates/1.2.3/artifact.bin"),
            requested_at_ms: -5,
            daemon_disruption: false,
            signed_manifest_json: "{\"a\":\"\\u00e9 \\\" \\n\"}".into(),
        }
    }

    #[test]
    fn record_round_trips_and_ignores_unknown_fields() {
        let r = record();
        assert_eq!(
            DesktopHandoffRecord::parse(r.to_json().as_bytes()),
            Ok(r.clone())
        );
        let pretty = r
            .to_json()
            .replacen('{', "{\n  \"extra\": [1, {\"x\": null}],\n  ", 1);
        assert_eq!(DesktopHandoffRecord::parse(pretty.as_bytes()), Ok(r));
    }

    #[test]
    fn record_rejects_type_and_range_errors() {
        let json = record().to_json();
        for (from, to) in [
            ("\"schema_version\":1", "\"schema_version\":1.0"),
            ("\"schema_version\":1", "\"schema_version\":-1"),
            ("\"schema_version\":1", "\"schema_version\":\"1\""),
            ("\"daemon_disruption\":false", "\"daemon_disruption\":0"),
            ("\"update_id\":\"upd-1\",", ""),
            (
                "\"update_id\":\"upd-1\"",
                "\"update_id\":\"upd-1\",\"update_id\":\"x\"",
            ),
        ] {
            let bad = json.replacen(from, to, 1);
            assert!(DesktopHandoffRecord::parse(bad.as_bytes()).is_err(), "{to}");
        }
    }

    #[test]
    fn strict_grammar() {
        for bad in [
            "",
            "[1,]",
            "{\"a\":1,}",
            "01",
            "1.",
            ".5",
            "-",
            "1e",
            "+1",
            "[1 2]",
            "\"\t\"",
            "\"\\x\"",
            "\"\\ud800\"",
            "\"\\udc00\"",
            "nul",
            "{'a':1}",
            "[1]x",
            "\u{feff}[]",
            "NaN",
        ] {
            assert!(parse(bad.as_bytes()).is_err(), "accepted {bad:?}");
        }
        assert!(parse(&[b'"', 0xff, b'"']).is_err());
        assert!(parse("[".repeat(100).as_bytes()).is_err());
        assert_eq!(
            parse(b" [0, -0.5e+3, true, null, \"\\ud83d\\ude00\\/\"] ").unwrap(),
            Value::Array(vec![
                Value::Number("0".into()),
                Value::Number("-0.5e+3".into()),
                Value::Bool(true),
                Value::Null,
                Value::String("\u{1f600}/".into()),
            ])
        );
    }

    #[test]
    fn consumed_list_and_failure_round_trip() {
        let ids = vec!["a".to_owned(), "quote\"d".to_owned(), "\u{1}".to_owned()];
        assert_eq!(
            parse_string_list(string_list_to_json(&ids).as_bytes()),
            Ok(ids)
        );
        assert_eq!(parse_string_list(b"[]"), Ok(vec![]));
        assert!(parse_string_list(b"[1]").is_err());
        assert!(parse_string_list(b"{}").is_err());
        let failure = DesktopHandoffFailure {
            update_id: "upd".into(),
            error: "bad \\ thing\n".into(),
        };
        assert_eq!(
            DesktopHandoffFailure::parse(failure.to_json().as_bytes()),
            Ok(failure)
        );
    }
}
