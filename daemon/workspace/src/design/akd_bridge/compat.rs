// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;

use tonic::Status;

use super::exec::SubprocessOutput;
use super::workspace::MAX_DEP_DEPTH;

const AKD_EXT: &str = ".akd";
const AKDESIGN_EXT: &str = ".akdesign";
const FIG_ENVELOPE_SIDECAR_SUFFIX: &str = ".fig-envelope.json";
const MAX_COLLISION_ATTEMPTS: u32 = 10_000;

struct AliasTarget {
    target_rel: String,
    orig_stem: String,
    target_stem: String,
}

struct AliasMap {
    exact: HashMap<String, AliasTarget>,
    lower: HashMap<String, String>,
}

impl AliasMap {
    fn new() -> Self {
        Self {
            exact: HashMap::new(),
            lower: HashMap::new(),
        }
    }

    fn insert(&mut self, orig_rel: String, target: AliasTarget) {
        let key_lower = orig_rel.to_ascii_lowercase();
        self.lower
            .entry(key_lower)
            .or_insert_with(|| orig_rel.clone());
        self.exact.insert(orig_rel, target);
    }

    fn lookup(&self, module_path: &str) -> Option<&AliasTarget> {
        let norm = normalize_module_path(module_path);
        if let Some(target) = self.exact.get(norm) {
            return Some(target);
        }
        let lower_key = self.lower.get(&norm.to_ascii_lowercase())?;
        self.exact.get(lower_key)
    }

    fn target_rel_for(&self, orig_rel: &str) -> Option<&str> {
        self.exact.get(orig_rel).map(|t| t.target_rel.as_str())
    }
}

fn strip_leaf_ascii_ext<'a>(rel: &'a str, ext: &str) -> Option<(&'a str, &'a str)> {
    let leaf = rel.rsplit('/').next().unwrap_or(rel);
    let bytes = leaf.as_bytes();
    let ext_bytes = ext.as_bytes();
    if bytes.len() <= ext_bytes.len()
        || !bytes[bytes.len() - ext_bytes.len()..].eq_ignore_ascii_case(ext_bytes)
    {
        return None;
    }
    let stem_len = rel.len() - ext_bytes.len();
    let stem_path = std::str::from_utf8(&rel.as_bytes()[..stem_len]).ok()?;
    let stem = std::str::from_utf8(&bytes[..bytes.len() - ext_bytes.len()]).ok()?;
    Some((stem_path, stem))
}

pub(super) fn is_akd_path(rel: &str) -> bool {
    strip_leaf_ascii_ext(rel, AKD_EXT).is_some()
}

fn is_akdesign_path(rel: &str) -> bool {
    strip_leaf_ascii_ext(rel, AKDESIGN_EXT).is_some()
}

fn normalize_module_path(raw: &str) -> &str {
    let mut s = raw;
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s
}

#[doc(hidden)]
pub fn should_retry_legacy_compat(
    jailed_root: &Path,
    rel_file: &str,
    out: &SubprocessOutput,
) -> bool {
    if out.status.success() {
        return false;
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .to_ascii_lowercase();
    if !combined.contains("must end with") || !combined.contains(AKDESIGN_EXT) {
        return false;
    }
    is_akd_path(rel_file) || snapshot_has_akd(jailed_root)
}

fn snapshot_has_akd(jailed_root: &Path) -> bool {
    let mut stack = vec![(jailed_root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for item in entries.flatten() {
            let path = item.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if depth + 1 < MAX_DEP_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file()
                && let Ok(name) = item.file_name().into_string()
                && is_akd_path(&name)
            {
                return true;
            }
        }
    }
    false
}

struct SnapshotScan {
    akd_files: Vec<String>,
    akdesign_files: Vec<String>,
    existing_lower: HashSet<String>,
}

fn scan_snapshot_entries(jailed_root: &Path) -> Result<SnapshotScan, Status> {
    let mut akd_files = Vec::new();
    let mut akdesign_files = Vec::new();
    let mut existing_lower = HashSet::new();
    let mut stack = vec![(jailed_root.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, prefix, depth)) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| Status::internal(format!("scan snapshot for design files: {e}")))?;
        let mut names = Vec::new();
        for item in entries {
            let entry =
                item.map_err(|e| Status::internal(format!("read snapshot dir entry: {e}")))?;
            if let Ok(name) = entry.file_name().into_string() {
                names.push(name);
            }
        }
        names.sort();
        for name in names {
            let path = dir.join(&name);
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| Status::internal(format!("stat snapshot entry: {e}")))?;
            let ft = meta.file_type();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            existing_lower.insert(rel.to_ascii_lowercase());
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if depth + 1 < MAX_DEP_DEPTH {
                    stack.push((path, rel, depth + 1));
                }
            } else if ft.is_file() {
                if is_akd_path(&name) {
                    akd_files.push(rel);
                } else if is_akdesign_path(&name) {
                    akdesign_files.push(rel);
                }
            }
        }
    }
    akd_files.sort();
    akdesign_files.sort();
    Ok(SnapshotScan {
        akd_files,
        akdesign_files,
        existing_lower,
    })
}

fn ensure_target_absent(target_path: &Path) -> Result<(), Status> {
    match std::fs::symlink_metadata(target_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(Status::internal("compat alias target already exists")),
        Err(e) => Err(Status::internal(format!("stat compat alias target: {e}"))),
    }
}

fn write_new_no_follow(path: &Path, bytes: &[u8], label: &str) -> Result<(), Status> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut opts,
            rustix::fs::OFlags::NOFOLLOW.bits() as i32,
        );
    }
    let mut file = opts
        .open(path)
        .map_err(|e| Status::internal(format!("create {label}: {e}")))?;
    file.write_all(bytes)
        .map_err(|e| Status::internal(format!("write {label}: {e}")))
}

fn read_regular_no_follow(path: &Path, max_bytes: usize, label: &str) -> Result<Vec<u8>, Status> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut opts,
        rustix::fs::OFlags::NOFOLLOW.bits() as i32,
    );
    let file = opts
        .open(path)
        .map_err(|e| Status::internal(format!("open {label}: {e}")))?;
    let meta = file
        .metadata()
        .map_err(|e| Status::internal(format!("stat {label}: {e}")))?;
    if !meta.file_type().is_file() {
        return Err(Status::internal(format!("{label} is not a regular file")));
    }
    let mut data =
        Vec::with_capacity(usize::try_from(meta.len().min(max_bytes as u64)).unwrap_or(0));
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| Status::internal(format!("read {label}: {e}")))?;
    Ok(data)
}

fn write_existing_no_follow(path: &Path, bytes: &[u8], label: &str) -> Result<(), Status> {
    let mut opts = OpenOptions::new();
    opts.write(true).truncate(true);
    #[cfg(unix)]
    {
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut opts,
            rustix::fs::OFlags::NOFOLLOW.bits() as i32,
        );
    }
    let mut file = opts
        .open(path)
        .map_err(|e| Status::internal(format!("open {label} for write: {e}")))?;
    file.write_all(bytes)
        .map_err(|e| Status::internal(format!("write {label}: {e}")))
}

fn allocate_alias_target(
    existing_lower: &mut HashSet<String>,
    rel: &str,
) -> Result<AliasTarget, Status> {
    let (stem_path, orig_stem) = strip_leaf_ascii_ext(rel, AKD_EXT)
        .ok_or_else(|| Status::internal("invalid .akd snapshot entry"))?;
    let orig_stem = orig_stem.to_owned();
    let direct_rel = format!("{stem_path}{AKDESIGN_EXT}");
    if existing_lower.insert(direct_rel.to_ascii_lowercase()) {
        let target_stem = strip_leaf_ascii_ext(&direct_rel, AKDESIGN_EXT)
            .map(|(_, s)| s.to_owned())
            .unwrap_or_default();
        return Ok(AliasTarget {
            target_rel: direct_rel,
            orig_stem,
            target_stem,
        });
    }
    for n in 1..=MAX_COLLISION_ATTEMPTS {
        let cand_rel = format!("{stem_path}-akd-compat-{n}{AKDESIGN_EXT}");
        if existing_lower.insert(cand_rel.to_ascii_lowercase()) {
            let target_stem = strip_leaf_ascii_ext(&cand_rel, AKDESIGN_EXT)
                .map(|(_, s)| s.to_owned())
                .unwrap_or_default();
            return Ok(AliasTarget {
                target_rel: cand_rel,
                orig_stem,
                target_stem,
            });
        }
    }
    Err(Status::internal("exhausted compat alias names"))
}

fn remap_fig_envelope_sidecar(
    jailed_root: &Path,
    orig_rel: &str,
    target_rel: &str,
    existing_lower: &mut HashSet<String>,
) -> Result<(), Status> {
    let orig_sidecar_rel = format!("{orig_rel}{FIG_ENVELOPE_SIDECAR_SUFFIX}");
    let orig_sidecar_path = jailed_root.join(&orig_sidecar_rel);
    let meta = match std::fs::symlink_metadata(&orig_sidecar_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Status::internal(format!("stat compat sidecar: {e}"))),
    };
    if !meta.file_type().is_file() {
        return Ok(());
    }
    let target_sidecar_rel = format!("{target_rel}{FIG_ENVELOPE_SIDECAR_SUFFIX}");
    let target_lower = target_sidecar_rel.to_ascii_lowercase();
    if existing_lower.contains(&target_lower) {
        return Ok(());
    }
    let target_sidecar_path = jailed_root.join(&target_sidecar_rel);
    match std::fs::symlink_metadata(&target_sidecar_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => return Ok(()),
        Err(e) => return Err(Status::internal(format!("stat compat sidecar target: {e}"))),
    }
    std::fs::rename(&orig_sidecar_path, &target_sidecar_path)
        .map_err(|e| Status::internal(format!("rename compat sidecar: {e}")))?;
    existing_lower.insert(target_lower);
    Ok(())
}

fn charge_rewrite_budget(
    current_bytes: usize,
    orig_len: usize,
    new_len: usize,
    max_bytes: usize,
    rel: &str,
) -> Result<usize, String> {
    let next = current_bytes
        .saturating_sub(orig_len)
        .checked_add(new_len)
        .filter(|&total| total <= max_bytes);
    next.ok_or_else(|| {
        format!(
            "workspace design snapshot exceeds snapshot budget ({max_bytes} bytes) after legacy compat rewrite at `{rel}`"
        )
    })
}

#[doc(hidden)]
pub fn stage_akdesign_compat_aliases(
    jailed_root: &Path,
    entry_rel: &str,
    snapshot_files: usize,
    snapshot_bytes: usize,
    max_files: usize,
    max_bytes: usize,
) -> Result<Result<String, String>, Status> {
    if snapshot_files > max_files {
        return Ok(Err(format!(
            "workspace design snapshot exceeds snapshot budget ({max_files} files) during legacy compat rewrite"
        )));
    }
    if snapshot_bytes > max_bytes {
        return Ok(Err(format!(
            "workspace design snapshot exceeds snapshot budget ({max_bytes} bytes) during legacy compat rewrite"
        )));
    }
    let mut scan = scan_snapshot_entries(jailed_root)?;
    if scan.akd_files.is_empty() {
        return Ok(Ok(entry_rel.to_owned()));
    }

    let mut alias_map = AliasMap::new();
    for rel in &scan.akd_files {
        let target = allocate_alias_target(&mut scan.existing_lower, rel)?;
        alias_map.insert(rel.clone(), target);
    }

    let mut current_bytes = snapshot_bytes;
    for orig_rel in &scan.akd_files {
        let target_rel = alias_map
            .target_rel_for(orig_rel)
            .ok_or_else(|| Status::internal("missing planned compat alias"))?;
        let orig_path = jailed_root.join(orig_rel);
        let target_path = jailed_root.join(target_rel);
        let orig_bytes = read_regular_no_follow(&orig_path, max_bytes, "snapshot .akd file")?;
        if orig_bytes.len() > max_bytes {
            return Ok(Err(format!(
                "workspace design snapshot exceeds snapshot budget ({max_bytes} bytes) during legacy compat rewrite at `{orig_rel}`"
            )));
        }
        let rewritten = std::str::from_utf8(&orig_bytes)
            .ok()
            .and_then(|s| rewrite_use_imports(s, &alias_map));
        match rewritten {
            None => {
                ensure_target_absent(&target_path)?;
                std::fs::rename(&orig_path, &target_path)
                    .map_err(|e| Status::internal(format!("rename snapshot .akd file: {e}")))?;
            }
            Some(rewritten_str) => {
                let next_bytes = match charge_rewrite_budget(
                    current_bytes,
                    orig_bytes.len(),
                    rewritten_str.len(),
                    max_bytes,
                    orig_rel,
                ) {
                    Ok(v) => v,
                    Err(reason) => return Ok(Err(reason)),
                };
                ensure_target_absent(&target_path)?;
                std::fs::remove_file(&orig_path).map_err(|e| {
                    Status::internal(format!("remove original snapshot .akd file: {e}"))
                })?;
                write_new_no_follow(
                    &target_path,
                    rewritten_str.as_bytes(),
                    "compat .akdesign alias",
                )?;
                current_bytes = next_bytes;
            }
        }
        remap_fig_envelope_sidecar(jailed_root, orig_rel, target_rel, &mut scan.existing_lower)?;
    }

    for rel in &scan.akdesign_files {
        let path = jailed_root.join(rel);
        let orig_bytes = read_regular_no_follow(&path, max_bytes, "snapshot .akdesign file")?;
        if orig_bytes.len() > max_bytes {
            return Ok(Err(format!(
                "workspace design snapshot exceeds snapshot budget ({max_bytes} bytes) during legacy compat rewrite at `{rel}`"
            )));
        }
        let Some(rewritten) = std::str::from_utf8(&orig_bytes)
            .ok()
            .and_then(|s| rewrite_use_imports(s, &alias_map))
        else {
            continue;
        };
        let next_bytes = match charge_rewrite_budget(
            current_bytes,
            orig_bytes.len(),
            rewritten.len(),
            max_bytes,
            rel,
        ) {
            Ok(v) => v,
            Err(reason) => return Ok(Err(reason)),
        };
        write_existing_no_follow(&path, rewritten.as_bytes(), "rewritten snapshot .akdesign")?;
        current_bytes = next_bytes;
    }

    let effective = alias_map.target_rel_for(entry_rel).unwrap_or(entry_rel);
    Ok(Ok(effective.to_owned()))
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut pos = start + 2;
    while pos + 1 < bytes.len() {
        if bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
            return pos + 2;
        }
        pos += 1;
    }
    bytes.len()
}

fn skip_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() {
        while pos < bytes.len() && is_ws(bytes[pos]) {
            pos += 1;
        }
        if bytes.get(pos) == Some(&b'/') {
            match bytes.get(pos + 1) {
                Some(&b'/') => {
                    pos += 2;
                    while pos < bytes.len() && bytes[pos] != b'\n' {
                        pos += 1;
                    }
                    continue;
                }
                Some(&b'*') => {
                    pos = skip_block_comment(bytes, pos);
                    continue;
                }
                _ => break,
            }
        }
        break;
    }
    pos
}

fn skip_string_literal(src: &str, start: usize) -> usize {
    let bytes = src.as_bytes();
    let mut pos = start + 1;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => {
                pos += 1;
                if let Some(ch) = src[pos..].chars().next() {
                    pos += ch.len_utf8();
                }
            }
            b'"' => return pos + 1,
            _ => {
                pos += src[pos..].chars().next().map_or(1, char::len_utf8);
            }
        }
    }
    bytes.len()
}

fn decode_string_literal(src: &str, start: usize) -> Option<(String, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut pos = start + 1;
    let mut out = String::new();
    while pos < bytes.len() {
        let ch = src[pos..].chars().next()?;
        match ch {
            '"' => return Some((out, pos + 1)),
            '\\' => {
                pos += 1;
                let esc = src[pos..].chars().next()?;
                pos += esc.len_utf8();
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '0' => out.push('\0'),
                    'x' => {
                        let hex = src.get(pos..pos + 2)?;
                        let val = u8::from_str_radix(hex, 16).ok()?;
                        out.push(val as char);
                        pos += 2;
                    }
                    'u' => {
                        let (val, used) = decode_unicode_escape(&src[pos..])?;
                        out.push(val);
                        pos += used;
                    }
                    _ => return None,
                }
            }
            other => {
                out.push(other);
                pos += other.len_utf8();
            }
        }
    }
    None
}

fn decode_unicode_escape(rest: &str) -> Option<(char, usize)> {
    if let Some(after_brace) = rest.strip_prefix('{') {
        let close = after_brace.find('}')?;
        let digits = &after_brace[..close];
        if digits.is_empty() || digits.len() > 6 {
            return None;
        }
        let code = u32::from_str_radix(digits, 16).ok()?;
        return Some((char::from_u32(code)?, close + 2));
    }
    let digits = rest.get(..4)?;
    let code = u32::from_str_radix(digits, 16).ok()?;
    Some((char::from_u32(code)?, 4))
}

fn escape_string_literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            other => out.push(other),
        }
    }
    out
}

fn has_as_clause(bytes: &[u8], after_str: usize) -> bool {
    let pos = skip_ws_and_comments(bytes, after_str);
    if !bytes.get(pos).is_some_and(|&b| is_ident_start(b)) {
        return false;
    }
    let mut end = pos;
    while end < bytes.len() && is_ident_continue(bytes[end]) {
        end += 1;
    }
    &bytes[pos..end] == b"as"
}

fn rewrite_use_imports(src: &str, aliases: &AliasMap) -> Option<String> {
    let bytes = src.as_bytes();
    let mut pos = 0usize;
    let mut brace_depth = 0usize;
    let mut out: Option<String> = None;
    let mut last_copied = 0usize;

    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'/' && bytes.get(pos + 1) == Some(&b'/') {
            pos += 2;
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(pos + 1) == Some(&b'*') {
            pos = skip_block_comment(bytes, pos);
            continue;
        }
        if b == b'"' {
            pos = skip_string_literal(src, pos);
            continue;
        }
        if b == b'{' {
            brace_depth += 1;
            pos += 1;
            continue;
        }
        if b == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
            pos += 1;
            continue;
        }
        if b == b'$' || b == b'@' {
            pos += 1;
            while pos < bytes.len() && is_ident_continue(bytes[pos]) {
                pos += 1;
            }
            continue;
        }
        if is_ident_start(b) {
            let ident_start = pos;
            while pos < bytes.len() && is_ident_continue(bytes[pos]) {
                pos += 1;
            }
            if brace_depth == 0 && &bytes[ident_start..pos] == b"use" {
                let str_start = skip_ws_and_comments(bytes, pos);
                if let Some((module_path, str_end)) = decode_string_literal(src, str_start) {
                    if let Some(target) = aliases.lookup(&module_path) {
                        let buf = out.get_or_insert_with(|| String::with_capacity(src.len() + 64));
                        buf.push_str(&src[last_copied..str_start]);
                        buf.push('"');
                        buf.push_str(&escape_string_literal(&target.target_rel));
                        buf.push('"');
                        if !has_as_clause(bytes, str_end) && target.target_stem != target.orig_stem
                        {
                            buf.push_str(" as \"");
                            buf.push_str(&escape_string_literal(&target.orig_stem));
                            buf.push('"');
                        }
                        last_copied = str_end;
                    }
                    pos = str_end;
                }
            }
            continue;
        }
        pos += src[pos..].chars().next().map_or(1, char::len_utf8);
    }

    out.map(|mut buf| {
        buf.push_str(&src[last_copied..]);
        buf
    })
}
