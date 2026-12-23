#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{Ordering, compiler_fence};

use akort_client::{StoreSnapshot, v1};
use akort_proto::onboarding::{
    MAX_ACCOUNT_SLUG_LEN, normalize_account_slug_hint, provider_account_id, validate_account_slug,
};

use super::catalog::{
    BUILTIN_PROVIDERS, ISOLATED_CLI_LOGIN_HINT, NamedSubscription, ProviderEntry, base_entry,
    mk_sub, supports_local_credential_import,
};
use super::catalog_ops::validate_custom_v1_url;

const MAX_AUTH_FILE_BYTES: u64 = 1_048_576;
const MAX_JSON_DEPTH: usize = 129;
const MAX_T3_ANTIGRAVITY_PROFILES: usize = 64;

#[derive(Clone, Copy)]
enum AuthShape {
    Claude,
    Codex,
    AntigravityToken,
    NonEmptyObject,
}

struct ZeroedBuf(Vec<u8>);

impl Drop for ZeroedBuf {
    fn drop(&mut self) {
        self.0.fill(0);
        compiler_fence(Ordering::SeqCst);
        std::hint::black_box(&self.0);
    }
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

fn validate_auth_json(bytes: &[u8], shape: AuthShape) -> bool {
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

#[cfg(unix)]
fn open_auth_file_readonly(path: &Path) -> Option<std::fs::File> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .ok()?;
    Some(std::fs::File::from(fd))
}

#[cfg(not(unix))]
fn open_auth_file_readonly(path: &Path) -> Option<std::fs::File> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    OpenOptions::new().read(true).open(path).ok()
}

fn has_usable_json_auth_file(dir: &Path, filename: &str, shape: AuthShape) -> bool {
    let dir_ok =
        std::fs::symlink_metadata(dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir());
    if !dir_ok {
        return false;
    }
    let path = dir.join(filename);
    let Some(file) = open_auth_file_readonly(&path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_AUTH_FILE_BYTES {
        return false;
    }
    let cap = (meta.len() as usize).min(MAX_AUTH_FILE_BYTES as usize);
    let mut buf = ZeroedBuf(Vec::with_capacity(cap));
    let ok = file
        .take(MAX_AUTH_FILE_BYTES + 1)
        .read_to_end(&mut buf.0)
        .is_ok();
    ok && !buf.0.is_empty()
        && (buf.0.len() as u64) <= MAX_AUTH_FILE_BYTES
        && validate_auth_json(&buf.0, shape)
}

pub(super) fn normalize_ollama_host(raw: &str) -> Option<(String, String)> {
    let t = raw.trim().trim_end_matches('/');
    if t.is_empty() {
        return None;
    }
    let pre = if t.starts_with("http://") || t.starts_with("https://") {
        ""
    } else {
        "http://"
    };
    let suf = if t.ends_with("/v1") { "" } else { "/v1" };
    let v = validate_custom_v1_url(&format!("{pre}{t}{suf}")).ok()?;
    let h = v
        .strip_prefix("https://")
        .or_else(|| v.strip_prefix("http://"))
        .unwrap_or(&v);
    Some((v.clone(), h.split('/').next().unwrap_or(&v).to_owned()))
}

fn unique_hydrated_slug(subs: &[NamedSubscription], base: String) -> String {
    if !subs.iter().any(|s| s.slug == base) {
        return base;
    }
    (2..=999)
        .map(|n| {
            let suf = format!("-{n}");
            let pre = base
                .get(..MAX_ACCOUNT_SLUG_LEN.saturating_sub(suf.len()))
                .unwrap_or(&base)
                .trim_end_matches('-');
            format!("{pre}{suf}")
        })
        .find(|c| validate_account_slug(c).is_ok() && !subs.iter().any(|s| s.slug == *c))
        .unwrap_or(base)
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

fn has_usable_antigravity_auth_dir(dir: &Path) -> bool {
    const FILES: &[(&str, AuthShape)] = &[
        ("acp_token.json", AuthShape::AntigravityToken),
        ("antigravity-oauth-token", AuthShape::AntigravityToken),
        ("auth.json", AuthShape::NonEmptyObject),
        ("credentials.json", AuthShape::NonEmptyObject),
    ];
    is_real_dir(dir)
        && FILES
            .iter()
            .any(|&(file, shape)| has_usable_json_auth_file(dir, file, shape))
}

fn probe_antigravity_auth(home: &Path) -> Option<(String, Option<String>)> {
    const STATIC_DIRS: &[&[&str]] = &[
        &[".gemini", "antigravity-cli"],
        &[".gemini", "antigravity-acp"],
        &[".gemini", "antigravity"],
        &[".antigravity"],
        &[".config", "antigravity"],
    ];
    for segments in STATIC_DIRS {
        let mut dir = home.to_path_buf();
        let mut ok = true;
        for seg in *segments {
            dir.push(seg);
            if !is_real_dir(&dir) {
                ok = false;
                break;
            }
        }
        if ok && has_usable_antigravity_auth_dir(&dir) {
            return Some((ISOLATED_CLI_LOGIN_HINT.to_owned(), None));
        }
    }

    let mut t3_root = home.to_path_buf();
    for seg in [".t3", "userdata", "providers", "antigravity"] {
        t3_root.push(seg);
        if !is_real_dir(&t3_root) {
            return None;
        }
    }
    let Ok(entries) = std::fs::read_dir(&t3_root) else {
        return None;
    };
    let mut profiles = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if is_real_dir(&path) {
            profiles.push(path);
            if profiles.len() >= MAX_T3_ANTIGRAVITY_PROFILES {
                break;
            }
        }
    }
    profiles.sort();
    for profile in profiles {
        for sub in ["antigravity-acp", "antigravity-cli"] {
            if has_usable_antigravity_auth_dir(&profile.join(sub)) {
                return Some((ISOLATED_CLI_LOGIN_HINT.to_owned(), None));
            }
        }
    }
    None
}

fn probe_builtin_auth(id: &str, home: Option<&Path>) -> Option<(String, Option<String>)> {
    let h = home?;
    if id == "antigravity" {
        return probe_antigravity_auth(h);
    }
    let (rels, files): (&[&str], &[&str]) = match id {
        "claude" => (&[".claude"], &[".credentials.json"]),
        "codex" => (&[".codex"], &["auth.json"]),
        "opencode" => (
            &[".local/share/opencode", ".config/opencode"],
            &["auth.json"],
        ),
        _ => return None,
    };
    let (shape, hint, imp) = match id {
        "claude" => (AuthShape::Claude, "from ~/.claude", true),
        "codex" => (AuthShape::Codex, "from ~/.codex", true),
        _ => (AuthShape::NonEmptyObject, ISOLATED_CLI_LOGIN_HINT, false),
    };
    rels.iter().find_map(|rel| {
        let dir = h.join(rel);
        let ok = files
            .iter()
            .any(|f| has_usable_json_auth_file(&dir, f, shape));
        ok.then(|| {
            (
                hint.to_owned(),
                imp.then(|| dir.to_string_lossy().into_owned()),
            )
        })
    })
}

fn hydrate_existing(entry: &mut ProviderEntry, existing: &[&v1::AccountSource], uid: &mut u64) {
    let pkey = entry.account_provider_key;
    for src in existing {
        let aid = src
            .r#ref
            .as_ref()
            .map(|r| r.id.clone())
            .filter(|s| !s.is_empty());
        let base = pkey
            .zip(aid.as_deref())
            .and_then(|(k, id)| id.strip_prefix(&format!("{k}-")))
            .filter(|s| validate_account_slug(s).is_ok())
            .map_or_else(|| normalize_account_slug_hint(&src.label), str::to_owned);
        let idx = entry.subs.iter().position(|s| {
            (aid.is_some() && s.existing_account_id == aid)
                || (s.existing_account_id.is_none()
                    && pkey.is_some_and(|k| provider_account_id(k, &s.slug).ok() == aid))
        });
        let sub = match idx {
            Some(i) => &mut entry.subs[i],
            None => {
                let slug = unique_hydrated_slug(&entry.subs, base);
                entry
                    .subs
                    .push(mk_sub(uid, &slug, "Existing account", false));
                entry.subs.last_mut().expect("pushed")
            }
        };
        (sub.existing_account_id, sub.home_path) = (aid, src.home_path.clone());
        sub.base_url = src.base_url.clone().or_else(|| sub.base_url.clone());
        (sub.origin_tag, sub.import_from_detected) = ("Existing account".to_owned(), false);
    }
}

pub fn probe_local_providers_in(
    home: Option<&Path>,
    snap: &StoreSnapshot,
    uid: &mut u64,
) -> Vec<ProviderEntry> {
    probe_local_providers_with_env(
        home,
        std::env::var("OLLAMA_HOST").ok().as_deref(),
        snap,
        uid,
    )
}

pub(super) fn probe_local_providers_with_env(
    home: Option<&Path>,
    ollama_host: Option<&str>,
    snapshot: &StoreSnapshot,
    next_uid: &mut u64,
) -> Vec<ProviderEntry> {
    let mut entries: Vec<ProviderEntry> = BUILTIN_PROVIDERS.iter().map(base_entry).collect();
    for entry in &mut entries {
        let probe = probe_builtin_auth(&entry.id, home).or_else(|| match entry.id.as_str() {
            "local_v1" => ollama_host
                .and_then(normalize_ollama_host)
                .map(|(u, l)| {
                    (entry.base_url, entry.endpoint_label) = (Some(u), Some(l.clone()));
                    (l, None)
                })
                .or_else(|| {
                    home.is_some_and(|h| h.join(".ollama").is_dir())
                        .then(|| ("localhost:11434".to_owned(), None))
                }),
            "cursor" => home
                .is_some_and(|h| h.join(".cursor").is_dir())
                .then(|| ("Found session in ~/.cursor".to_owned(), None)),
            _ => None,
        });
        let (pkey, sup) = (entry.account_provider_key, entry.is_supported());
        let copy = supports_local_credential_import(pkey);
        let mut existing: Vec<_> = snapshot
            .account_sources
            .values()
            .filter(|s| Some(s.harness_key.as_str()) == pkey)
            .collect();
        existing.sort_by_key(|s| (s.priority, s.r#ref.as_ref().map_or("", |r| r.id.as_str())));
        let live = pkey.is_some_and(|k| {
            snapshot.harnesses.values().any(|h| {
                (h.harness_key == k || h.adapter_key == k)
                    && h.connection == Some(v1::HarnessConnection::Connected as i32)
            })
        });
        let push = |e: &mut ProviderEntry, uid: &mut u64, orig: &str, imp: bool| {
            let mut sub = mk_sub(uid, e.default_slug, orig, imp);
            sub.base_url = e.base_url.clone();
            e.subs.push(sub);
        };
        if let Some((hint, import_path)) = probe {
            (entry.detected, entry.detected_hint) = (true, Some(hint.clone()));
            entry.import_source_path = copy.then_some(import_path).flatten();
            if sup {
                entry.checked = true;
                let orig = if copy || entry.base_url.is_some() {
                    &hint
                } else {
                    ISOLATED_CLI_LOGIN_HINT
                };
                let imp = copy && entry.import_source_path.is_some();
                push(entry, next_uid, orig, imp);
            }
        } else if sup && (live || !existing.is_empty()) {
            (entry.detected, entry.checked) = (true, true);
            entry.detected_hint = Some("Connected in daemon".to_owned());
        }
        hydrate_existing(entry, &existing, next_uid);
        if sup && entry.checked && entry.subs.is_empty() {
            let orig = match (&entry.base_url, copy) {
                (Some(_), _) => entry
                    .endpoint_label
                    .clone()
                    .unwrap_or_else(|| "local endpoint".into()),
                (None, true) => "OAuth ready".into(),
                (None, false) => ISOLATED_CLI_LOGIN_HINT.into(),
            };
            push(entry, next_uid, &orig, false);
        }
    }
    entries
}
