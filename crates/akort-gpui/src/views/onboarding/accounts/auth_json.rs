//! Tells whether a login file holds usable credentials, without copying a secret out of the buffer it was read into.

const MAX_JSON_DEPTH: usize = 129;

#[derive(Clone, Copy)]
pub(super) enum AuthShape {
    Claude,
    Codex,
    AntigravityToken,
    NonEmptyObject,
}

struct JsonScanner<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
}

impl<'a> JsonScanner<'a> {
    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, b: u8) -> Option<()> {
        (self.peek() == Some(b)).then(|| self.pos += 1)
    }

    fn string(&mut self, mut f: impl FnMut(char)) -> Option<()> {
        self.eat(b'"')?;
        while let Some(b) = self.peek() {
            if b == b'"' {
                self.pos += 1;
                return Some(());
            }
            if b < 0x20 {
                return None;
            }
            let ch = if b == b'\\' {
                let esc = *self.src.as_bytes().get(self.pos + 1)?;
                self.pos += 2;
                match esc {
                    b'"' | b'\\' | b'/' => esc as char,
                    b'b' | b'f' | b'n' | b'r' | b't' => {
                        let i = b"bfnrt".iter().position(|&c| c == esc)?;
                        ['\u{0008}', '\u{000C}', '\n', '\r', '\t'][i]
                    }
                    b'u' => {
                        let hex4 = |s: &mut Self| -> Option<u16> {
                            let v = u16::from_str_radix(s.src.get(s.pos..s.pos + 4)?, 16).ok()?;
                            s.pos += 4;
                            Some(v)
                        };
                        let hi = hex4(self)?;
                        let cp = if (0xD800..=0xDBFF).contains(&hi) {
                            self.eat(b'\\')?;
                            self.eat(b'u')?;
                            let lo = hex4(self)?;
                            (0xDC00..=0xDFFF).contains(&lo).then_some(())?;
                            0x10000 + (((u32::from(hi) - 0xD800) << 10) | (u32::from(lo) - 0xDC00))
                        } else {
                            (!(0xDC00..=0xDFFF).contains(&hi)).then_some(())?;
                            u32::from(hi)
                        };
                        char::from_u32(cp)?
                    }
                    _ => return None,
                }
            } else {
                let ch = self.src[self.pos..].chars().next()?;
                self.pos += ch.len_utf8();
                ch
            };
            f(ch);
        }
        None
    }

    fn non_empty_str(&mut self) -> Option<bool> {
        self.ws();
        if self.peek() != Some(b'"') {
            self.skip()?;
            return Some(false);
        }
        let mut ok = false;
        self.string(|ch| ok |= !ch.is_whitespace())?;
        Some(ok)
    }

    fn number(&mut self) -> Option<()> {
        let _ = self.eat(b'-');
        let digits = |s: &mut Self| {
            let start = s.pos;
            while matches!(s.peek(), Some(b'0'..=b'9')) {
                s.pos += 1;
            }
            (s.pos > start).then_some(())
        };
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => digits(self)?,
            _ => return None,
        }
        if self.eat(b'.').is_some() {
            digits(self)?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            let _ = self.eat(b'+').or_else(|| self.eat(b'-'));
            digits(self)?;
        }
        Some(())
    }

    fn list(
        &mut self,
        open: u8,
        close: u8,
        mut item: impl FnMut(&mut Self) -> Option<()>,
    ) -> Option<()> {
        self.ws();
        self.eat(open)?;
        self.depth += 1;
        (self.depth <= MAX_JSON_DEPTH).then_some(())?;
        self.ws();
        if self.eat(close).is_none() {
            loop {
                item(self)?;
                self.ws();
                if self.eat(b',').is_none() {
                    self.eat(close)?;
                    break;
                }
            }
        }
        self.depth -= 1;
        Some(())
    }

    fn object(&mut self, mut f: impl FnMut(&mut Self, Option<&str>) -> Option<()>) -> Option<()> {
        self.list(b'{', b'}', |s| {
            s.ws();
            let (mut buf, mut len) = ([0u8; 24], Some(0usize));
            s.string(|ch| {
                let mut tmp = [0u8; 4];
                let enc = ch.encode_utf8(&mut tmp).as_bytes();
                len = len.filter(|&l| l + enc.len() <= buf.len()).map(|l| {
                    buf[l..l + enc.len()].copy_from_slice(enc);
                    l + enc.len()
                });
            })?;
            let key = len.and_then(|l| std::str::from_utf8(&buf[..l]).ok());
            s.ws();
            s.eat(b':')?;
            f(s, key)
        })
    }

    fn skip(&mut self) -> Option<()> {
        self.ws();
        match self.peek()? {
            b'"' => self.string(|_| ()),
            b'{' => self.object(|s, _| s.skip()),
            b'[' => self.list(b'[', b']', Self::skip),
            b't' | b'f' | b'n' => ["true", "false", "null"]
                .iter()
                .find(|l| self.src[self.pos..].starts_with(**l))
                .map(|l| self.pos += l.len()),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }
}

pub(super) fn holds_credentials(bytes: &[u8], shape: AuthShape) -> bool {
    let Ok(src) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut s = JsonScanner {
        src,
        pos: 0,
        depth: 0,
    };
    let (mut top_mask, mut nested_ok, mut any_key) = (0u8, false, false);
    let ok = s.object(|s, key| {
        any_key = true;
        let nested: Option<(&[&str], bool)> = match (shape, key) {
            (AuthShape::Claude, Some("claudeAiOauth")) => {
                Some((&["accessToken", "refreshToken"], false))
            }
            (AuthShape::Codex, Some("tokens")) => {
                Some((&["access_token", "refresh_token", "id_token"], true))
            }
            (AuthShape::AntigravityToken, Some("token")) => {
                Some((&["access_token", "refresh_token"], false))
            }
            _ => None,
        };
        if let Some((keys, require_all)) = nested {
            s.ws();
            if s.peek() == Some(b'{') {
                let mut sub_mask = 0u8;
                s.object(|s, k| {
                    if let Some(idx) = k.and_then(|n| keys.iter().position(|want| want == &n)) {
                        if s.non_empty_str()? {
                            sub_mask |= 1 << idx;
                        } else {
                            sub_mask &= !(1 << idx);
                        }
                    } else {
                        s.skip()?;
                    }
                    Some(())
                })?;
                nested_ok = if require_all {
                    sub_mask == (1u8 << keys.len()) - 1
                } else {
                    sub_mask != 0
                };
            } else {
                nested_ok = false;
                s.skip()?;
            }
        } else if let Some(slot) = match (shape, key) {
            (AuthShape::Claude, Some("accessToken")) => Some(0u8),
            (AuthShape::Claude, Some("apiKey")) => Some(1u8),
            (AuthShape::Codex, Some("OPENAI_API_KEY")) => Some(0u8),
            (AuthShape::AntigravityToken, Some("refresh_token")) => Some(0u8),
            (AuthShape::AntigravityToken, Some("access_token")) => Some(1u8),
            _ => None,
        } {
            if s.non_empty_str()? {
                top_mask |= 1 << slot;
            } else {
                top_mask &= !(1 << slot);
            }
        } else {
            s.skip()?;
        }
        Some(())
    });
    s.ws();
    let valid = match shape {
        AuthShape::NonEmptyObject => any_key,
        AuthShape::Claude | AuthShape::Codex | AuthShape::AntigravityToken => {
            nested_ok || top_mask != 0
        }
    };
    ok.is_some() && valid && s.pos == s.src.len()
}
