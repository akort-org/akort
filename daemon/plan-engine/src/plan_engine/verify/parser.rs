//! Streaming unified-diff parser: added-line scanning over `git diff -p -U0` with bounded memory.
#![allow(dead_code)]

use std::io::{BufRead, ErrorKind};
use std::ops::Range;

use akort_proto::v1;

use super::DiffCounts;

type Status = v1::VerificationEntryStatus;

const SCRATCH_BYTES: usize = 64 * 1024;
const MAX_OVERLAP_BYTES: usize = SCRATCH_BYTES / 2;
const PRIVATE_KEY_LABEL_MAX: usize = 32;
/// Longest literal rule match (`-----BEGIN ` + 32-byte label + `PRIVATE KEY`).
const LONGEST_RULE_BYTES: usize = 11 + PRIVATE_KEY_LABEL_MAX + 11;
const NO_NEWLINE: &[u8] = b"\\ No newline at end of file";
const GITLINK_MODE: u32 = 0o160000;
const SYMLINK_MODE: u32 = 0o120000;

/// Non-text change class shared by the parser and the raw-record pairing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetadataKind {
    Submodule,
    Symlink,
    Mode,
}

impl MetadataKind {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Submodule => "submodule",
            Self::Symlink => "symlink",
            Self::Mode => "mode",
        }
    }
}

/// Classifies a mode pair (`0` = absent side): submodule > symlink > mode change.
pub(crate) fn classify_modes(old: u32, new: u32) -> Option<MetadataKind> {
    let has = |mode| old == mode || new == mode;
    if has(GITLINK_MODE) {
        Some(MetadataKind::Submodule)
    } else if has(SYMLINK_MODE) {
        Some(MetadataKind::Symlink)
    } else if old != 0 && new != 0 && old != new {
        Some(MetadataKind::Mode)
    } else {
        None
    }
}

/// One section's extended headers, surfaced before any of its hunk bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SectionHeader<'a> {
    /// Unquoted `a/` path, prefix stripped.
    pub src: &'a str,
    /// Unquoted `b/` path, prefix stripped.
    pub dst: &'a str,
    /// `None` when the stream never states it; `Some(0)` for the absent side of an add/delete.
    pub old_mode: Option<u32>,
    pub new_mode: Option<u32>,
    /// Abbreviated oids from the `index` line; `""` when absent.
    pub old_oid: &'a str,
    pub new_oid: &'a str,
    /// `A`, `D`, `M`, `R` or `C`.
    pub kind: u8,
    pub binary: bool,
    /// No `---`/`+++` lines follow, so `on_added` gets nothing for this section.
    pub hunkless: bool,
}

/// Parses one `git diff -p` stream (`a/`/`b/` prefixes pinned) with heap bounded by two 64 KiB buffers.
///
/// Contract for callers:
/// - `on_header` fires once per `diff --git` section after its extended headers and before any of its
///   hunk bytes reach `on_added`. `on_entry(src, entry)` fires once per section at its end; both in stream
///   order. A raw `T` record yields two sections (D then A on the same path).
/// - `entry`: `path` is the `b/` path, `change_kind` is the header `kind`, modes are 6-digit octal (`""`
///   when unstated). Status is `FAILED` with `secret:<rule>`/`conflict_marker` on a scanner hit, else
///   `METADATA_CHANGED` with `binary`/`submodule`/`symlink`/`mode`, else `PASSED`.
/// - `on_added(dst, bytes)` receives added hunk lines only, without the leading `+` and with the line's
///   `\n` as streamed (the exact `\ No newline at end of file` marker is not forwarded), possibly in
///   several chunks per line. Concatenating all calls for a path yields its added lines, `\n`-terminated.
/// - Garbage, truncated lines/hunks, counts that disagree with the hunk header, inconsistent paths,
///   non-UTF-8 paths, or more than 64 KiB in one header line or one section's metadata return
///   `Err(DiffUnavailable)`. An `Err` from `on_header`/`on_entry` stops parsing and is returned as is.
///   Any `Err` invalidates everything already emitted.
/// - `max_rule_match_bytes` is clamped to `[54, 32 KiB]` so the scratch buffer bounds the overlap.
pub(crate) fn scan_patch<R: BufRead>(
    mut reader: R,
    max_rule_match_bytes: usize,
    on_header: &mut dyn FnMut(&SectionHeader<'_>) -> Result<(), Status>,
    on_added: &mut dyn FnMut(&str, &[u8]),
    on_entry: &mut dyn FnMut(&str, v1::VerificationEntry) -> Result<(), Status>,
) -> Result<DiffCounts, Status> {
    let mut parser = Parser {
        scratch: Vec::with_capacity(SCRATCH_BYTES),
        scanner: Scanner::new(max_rule_match_bytes.clamp(LONGEST_RULE_BYTES, MAX_OVERLAP_BYTES)),
        counts: DiffCounts::default(),
        section: Section::new(),
        state: State::Start,
        after_hunk_line: false,
        added_path: String::new(),
    };
    let mut callbacks = Callbacks {
        on_header,
        on_added,
        on_entry,
    };
    parser.run(&mut reader, &mut callbacks)?;
    Ok(parser.counts)
}

fn unavailable() -> Status {
    Status::DiffUnavailable
}

struct Callbacks<'c> {
    on_header: &'c mut dyn FnMut(&SectionHeader<'_>) -> Result<(), Status>,
    on_added: &'c mut dyn FnMut(&str, &[u8]),
    on_entry: &'c mut dyn FnMut(&str, v1::VerificationEntry) -> Result<(), Status>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    FileHeader,
    MinusSeen,
    HunkHeader,
    InHunk {
        old_remaining: u64,
        new_remaining: u64,
    },
    AfterHunk,
}

struct Parser {
    scratch: Vec<u8>,
    scanner: Scanner,
    counts: DiffCounts,
    section: Section,
    state: State,
    after_hunk_line: bool,
    /// The section's `b/` path, validated once at its header, borrowed per added line, then moved into the entry.
    added_path: String,
}

impl Parser {
    fn run<R: BufRead>(
        &mut self,
        reader: &mut R,
        callbacks: &mut Callbacks<'_>,
    ) -> Result<(), Status> {
        loop {
            if let State::InHunk {
                old_remaining,
                new_remaining,
            } = self.state
            {
                let Some(first) = fill(reader)?.first().copied() else {
                    return Err(unavailable());
                };
                if first == b'\\' && self.after_hunk_line {
                    if !read_line(reader, &mut self.scratch)? || self.scratch != NO_NEWLINE {
                        return Err(unavailable());
                    }
                    self.after_hunk_line = false;
                    continue;
                }
                let (old_remaining, new_remaining) = match first {
                    b'+' if new_remaining > 0 => (old_remaining, new_remaining - 1),
                    b'-' if old_remaining > 0 => (old_remaining - 1, new_remaining),
                    b' ' if old_remaining > 0 && new_remaining > 0 => {
                        (old_remaining - 1, new_remaining - 1)
                    }
                    _ => return Err(unavailable()),
                };
                reader.consume(1);
                if first == b'+' {
                    self.counts.added += 1;
                    self.stream_added(reader, callbacks.on_added)?;
                } else {
                    if first == b'-' {
                        self.counts.removed += 1;
                    }
                    stream_line(reader, |_| {})?;
                }
                self.after_hunk_line = true;
                self.state = if old_remaining == 0 && new_remaining == 0 {
                    State::AfterHunk
                } else {
                    State::InHunk {
                        old_remaining,
                        new_remaining,
                    }
                };
                continue;
            }
            if !read_line(reader, &mut self.scratch)? {
                return match self.state {
                    State::Start => Ok(()),
                    State::FileHeader | State::AfterHunk => self.finish_section(callbacks),
                    _ => Err(unavailable()),
                };
            }
            self.header_line(callbacks)?;
        }
    }

    fn stream_added<R: BufRead>(
        &mut self,
        reader: &mut R,
        on_added: &mut dyn FnMut(&str, &[u8]),
    ) -> Result<(), Status> {
        let path = self.added_path.as_str();
        let scanner = &mut self.scanner;
        let carry = &mut self.scratch;
        scanner.begin_line(carry);
        stream_line(reader, |chunk| {
            on_added(path, chunk);
            scanner.feed(carry, chunk);
        })?;
        scanner.end_line();
        Ok(())
    }

    fn header_line(&mut self, callbacks: &mut Callbacks<'_>) -> Result<(), Status> {
        const DIFF_GIT: &[u8] = b"diff --git ";
        if self.scratch.starts_with(DIFF_GIT) {
            match self.state {
                State::Start => {}
                State::FileHeader | State::AfterHunk => self.finish_section(callbacks)?,
                _ => return Err(unavailable()),
            }
            self.section.start(&self.scratch[DIFF_GIT.len()..])?;
            self.scanner.finding = None;
            self.counts.files += 1;
            self.state = State::FileHeader;
            self.after_hunk_line = false;
            return Ok(());
        }
        let line = self.scratch.as_slice();
        let section = &mut self.section;
        match self.state {
            State::FileHeader => {
                if let Some(rest) = line.strip_prefix(b"--- ") {
                    section.side_line(rest, Side::Old)?;
                    self.state = State::MinusSeen;
                    Ok(())
                } else {
                    section.extended_header(line)
                }
            }
            State::MinusSeen => {
                let rest = line.strip_prefix(b"+++ ").ok_or_else(unavailable)?;
                section.side_line(rest, Side::New)?;
                let header = section.header(false)?;
                self.added_path.clear();
                self.added_path.push_str(header.dst);
                (callbacks.on_header)(&header)?;
                self.state = State::HunkHeader;
                Ok(())
            }
            State::HunkHeader | State::AfterHunk => {
                if self.state == State::AfterHunk && self.after_hunk_line && line == NO_NEWLINE {
                    self.after_hunk_line = false;
                    return Ok(());
                }
                let (old_remaining, new_remaining) = parse_hunk_header(line)?;
                self.after_hunk_line = false;
                self.state = State::InHunk {
                    old_remaining,
                    new_remaining,
                };
                Ok(())
            }
            State::Start | State::InHunk { .. } => Err(unavailable()),
        }
    }

    fn finish_section(&mut self, callbacks: &mut Callbacks<'_>) -> Result<(), Status> {
        if self.state == State::FileHeader {
            (callbacks.on_header)(&self.section.header(true)?)?;
        }
        let finding = self.scanner.finding.take();
        let hunkless = self.state == State::FileHeader;
        let header = self.section.header(hunkless)?;
        let path = if hunkless {
            header.dst.to_owned()
        } else {
            std::mem::take(&mut self.added_path)
        };
        let entry = self.section.entry(&header, path, finding);
        (callbacks.on_entry)(header.src, entry)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Old,
    New,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolution {
    Unresolved,
    /// `a/P b/P` split of a raw header; a `rename/copy from` line may still re-split it.
    Symmetric,
    Exact,
}

/// Per-section metadata; every path and oid is a range into one reused, bounded `meta` buffer.
struct Section {
    meta: Vec<u8>,
    raw_header: Option<Range<usize>>,
    src: Range<usize>,
    dst: Range<usize>,
    resolution: Resolution,
    old_oid: Range<usize>,
    new_oid: Range<usize>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    moved: Option<u8>,
    moved_to_seen: bool,
    new_file: bool,
    deleted: bool,
    binary: bool,
    submodule: bool,
}

impl Section {
    fn new() -> Self {
        Self {
            meta: Vec::with_capacity(SCRATCH_BYTES),
            ..Self::blank()
        }
    }

    fn blank() -> Self {
        Self {
            meta: Vec::new(),
            raw_header: None,
            src: 0..0,
            dst: 0..0,
            resolution: Resolution::Unresolved,
            old_oid: 0..0,
            new_oid: 0..0,
            old_mode: None,
            new_mode: None,
            moved: None,
            moved_to_seen: false,
            new_file: false,
            deleted: false,
            binary: false,
            submodule: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<Range<usize>, Status> {
        let start = self.meta.len();
        if start + bytes.len() > SCRATCH_BYTES {
            return Err(unavailable());
        }
        self.meta.extend_from_slice(bytes);
        Ok(start..self.meta.len())
    }

    fn push_unquoted(&mut self, input: &[u8]) -> Result<(Range<usize>, usize), Status> {
        let start = self.meta.len();
        let meta = &mut self.meta;
        let used = unquote_with(input, |byte| {
            if meta.len() >= SCRATCH_BYTES {
                return Err(unavailable());
            }
            meta.push(byte);
            Ok(())
        })?;
        Ok((start..self.meta.len(), used))
    }

    fn start(&mut self, rest: &[u8]) -> Result<(), Status> {
        let mut meta = std::mem::take(&mut self.meta);
        meta.clear();
        *self = Self {
            meta,
            ..Self::blank()
        };
        if rest.first() == Some(&b'"') {
            let (src, used) = self.push_unquoted(rest)?;
            let tail = rest[used..].strip_prefix(b" ").ok_or_else(unavailable)?;
            let dst = self.push_token(tail)?;
            self.set_split(src, dst)
        } else if let Some(at) = rest.iter().position(|&b| b == b'"') {
            if at < 2 || rest[at - 1] != b' ' {
                return Err(unavailable());
            }
            let src = self.push(&rest[..at - 1])?;
            let dst = self.push_token(&rest[at..])?;
            self.set_split(src, dst)
        } else {
            let raw = self.push(rest)?;
            self.raw_header = Some(raw.clone());
            if let Some((src, dst)) = symmetric_split(&self.meta[raw.clone()]) {
                self.src = raw.start + src.start..raw.start + src.end;
                self.dst = raw.start + dst.start..raw.start + dst.end;
                self.resolution = Resolution::Symmetric;
            }
            Ok(())
        }
    }

    fn push_token(&mut self, input: &[u8]) -> Result<Range<usize>, Status> {
        if input.first() == Some(&b'"') {
            let (range, used) = self.push_unquoted(input)?;
            if used != input.len() {
                return Err(unavailable());
            }
            Ok(range)
        } else {
            self.push(input)
        }
    }

    fn set_split(&mut self, src: Range<usize>, dst: Range<usize>) -> Result<(), Status> {
        self.src = strip_side(&self.meta, src, b"a/")?;
        self.dst = strip_side(&self.meta, dst, b"b/")?;
        self.resolution = Resolution::Exact;
        Ok(())
    }

    fn extended_header(&mut self, line: &[u8]) -> Result<(), Status> {
        if let Some(mode) = line.strip_prefix(b"old mode ") {
            set_once(&mut self.old_mode, parse_mode(mode)?)
        } else if let Some(mode) = line.strip_prefix(b"new mode ") {
            set_once(&mut self.new_mode, parse_mode(mode)?)
        } else if let Some(mode) = line.strip_prefix(b"deleted file mode ") {
            self.deleted = true;
            set_once(&mut self.old_mode, parse_mode(mode)?)?;
            set_once(&mut self.new_mode, 0)
        } else if let Some(mode) = line.strip_prefix(b"new file mode ") {
            self.new_file = true;
            set_once(&mut self.old_mode, 0)?;
            set_once(&mut self.new_mode, parse_mode(mode)?)
        } else if let Some(pct) = line
            .strip_prefix(b"similarity index ")
            .or_else(|| line.strip_prefix(b"dissimilarity index "))
        {
            let digits = pct.strip_suffix(b"%").ok_or_else(unavailable)?;
            if digits.is_empty() || digits.len() > 3 || !digits.iter().all(u8::is_ascii_digit) {
                return Err(unavailable());
            }
            Ok(())
        } else if let Some(path) = line.strip_prefix(b"rename from ") {
            self.moved_from(b'R', path)
        } else if let Some(path) = line.strip_prefix(b"rename to ") {
            self.moved_to(b'R', path)
        } else if let Some(path) = line.strip_prefix(b"copy from ") {
            self.moved_from(b'C', path)
        } else if let Some(path) = line.strip_prefix(b"copy to ") {
            self.moved_to(b'C', path)
        } else if let Some(rest) = line.strip_prefix(b"index ") {
            self.index_line(rest)
        } else if line.starts_with(b"Binary files ") && line.ends_with(b" differ") {
            self.binary = true;
            Ok(())
        } else if line.starts_with(b"Submodule ") {
            self.submodule = true;
            Ok(())
        } else {
            Err(unavailable())
        }
    }

    fn moved_from(&mut self, kind: u8, path: &[u8]) -> Result<(), Status> {
        if self.moved.is_some() || path.is_empty() {
            return Err(unavailable());
        }
        self.moved = Some(kind);
        if self.resolution != Resolution::Exact && path.first() != Some(&b'"') {
            let raw = self.raw_header.clone().ok_or_else(unavailable)?;
            let header = &self.meta[raw.clone()];
            let src_end = 2 + path.len();
            if header.starts_with(b"a/")
                && header.get(2..src_end) == Some(path)
                && header[src_end..].starts_with(b" b/")
                && header.len() > src_end + 3
            {
                self.src = raw.start + 2..raw.start + src_end;
                self.dst = raw.start + src_end + 3..raw.end;
                self.resolution = Resolution::Exact;
                return Ok(());
            }
        }
        if self.resolution != Resolution::Exact
            || !path_eq(path, b"", &self.meta[self.src.clone()])?
        {
            return Err(unavailable());
        }
        Ok(())
    }

    fn moved_to(&mut self, kind: u8, path: &[u8]) -> Result<(), Status> {
        if self.moved != Some(kind)
            || self.moved_to_seen
            || self.resolution != Resolution::Exact
            || !path_eq(path, b"", &self.meta[self.dst.clone()])?
        {
            return Err(unavailable());
        }
        self.moved_to_seen = true;
        Ok(())
    }

    fn index_line(&mut self, rest: &[u8]) -> Result<(), Status> {
        let (hashes, mode) = match rest.iter().position(|&b| b == b' ') {
            Some(at) => (&rest[..at], Some(&rest[at + 1..])),
            None => (rest, None),
        };
        let at = hashes
            .windows(2)
            .position(|w| w == b"..")
            .ok_or_else(unavailable)?;
        let (old, new) = (&hashes[..at], &hashes[at + 2..]);
        let valid = |oid: &[u8]| {
            !oid.is_empty() && oid.len() <= 64 && oid.iter().all(u8::is_ascii_hexdigit)
        };
        if !valid(old) || !valid(new) || !self.old_oid.is_empty() {
            return Err(unavailable());
        }
        self.old_oid = self.push(old)?;
        self.new_oid = self.push(new)?;
        if let Some(mode) = mode {
            let mode = parse_mode(mode)?;
            set_once(&mut self.old_mode, mode)?;
            set_once(&mut self.new_mode, mode)?;
        }
        Ok(())
    }

    fn side_line(&mut self, rest: &[u8], side: Side) -> Result<(), Status> {
        if self.binary {
            return Err(unavailable());
        }
        let (null_ok, prefix, path) = match side {
            Side::Old => (self.new_file, b"a/", &self.src),
            Side::New => (self.deleted, b"b/", &self.dst),
        };
        if rest == b"/dev/null" {
            return if null_ok { Ok(()) } else { Err(unavailable()) };
        }
        let rest = rest.strip_suffix(b"\t").unwrap_or(rest);
        if self.resolution == Resolution::Unresolved
            || !path_eq(rest, prefix, &self.meta[path.clone()])?
        {
            return Err(unavailable());
        }
        Ok(())
    }

    fn header(&self, hunkless: bool) -> Result<SectionHeader<'_>, Status> {
        let consistent = match self.moved {
            Some(_) => self.moved_to_seen,
            None => self.meta[self.src.clone()] == self.meta[self.dst.clone()],
        };
        if self.resolution == Resolution::Unresolved
            || !consistent
            || (self.new_file && self.deleted)
        {
            return Err(unavailable());
        }
        let text = |range: &Range<usize>| {
            std::str::from_utf8(&self.meta[range.clone()]).map_err(|_| unavailable())
        };
        let kind = match (self.new_file, self.deleted, self.moved) {
            (true, _, _) => b'A',
            (_, true, _) => b'D',
            (_, _, Some(kind)) => kind,
            _ => b'M',
        };
        Ok(SectionHeader {
            src: text(&self.src)?,
            dst: text(&self.dst)?,
            old_mode: self.old_mode,
            new_mode: self.new_mode,
            old_oid: text(&self.old_oid)?,
            new_oid: text(&self.new_oid)?,
            kind,
            binary: self.binary,
            hunkless,
        })
    }

    fn entry(
        &self,
        header: &SectionHeader<'_>,
        path: String,
        finding: Option<&'static str>,
    ) -> v1::VerificationEntry {
        let metadata = if self.binary {
            Some("binary")
        } else if self.submodule {
            Some(MetadataKind::Submodule.reason())
        } else {
            classify_modes(self.old_mode.unwrap_or(0), self.new_mode.unwrap_or(0))
                .map(MetadataKind::reason)
        };
        let (status, reason) = match (finding, metadata) {
            (Some(rule), _) => (Status::Failed, Some(rule)),
            (None, Some(kind)) => (Status::MetadataChanged, Some(kind)),
            (None, None) => (Status::Passed, None),
        };
        let mode = |mode: Option<u32>| mode.map(|m| format!("{m:06o}")).unwrap_or_default();
        v1::VerificationEntry {
            path,
            old_mode: mode(self.old_mode),
            new_mode: mode(self.new_mode),
            change_kind: char::from(header.kind).to_string(),
            status: Some(status as i32),
            reason: reason.map(str::to_owned),
        }
    }
}

fn set_once<T: PartialEq>(slot: &mut Option<T>, value: T) -> Result<(), Status> {
    match slot {
        Some(existing) if *existing != value => Err(unavailable()),
        _ => {
            *slot = Some(value);
            Ok(())
        }
    }
}

fn parse_mode(mode: &[u8]) -> Result<u32, Status> {
    if mode.len() != 6 || !mode.iter().all(|b| (b'0'..=b'7').contains(b)) {
        return Err(unavailable());
    }
    Ok(mode.iter().fold(0, |acc, b| acc * 8 + u32::from(b - b'0')))
}

fn strip_side(meta: &[u8], range: Range<usize>, prefix: &[u8]) -> Result<Range<usize>, Status> {
    if meta[range.clone()].starts_with(prefix) && range.len() > prefix.len() {
        Ok(range.start + prefix.len()..range.end)
    } else {
        Err(unavailable())
    }
}

/// `a/P b/P` with raw tokens: the only split where both sides agree; ranges are relative to `rest`.
fn symmetric_split(rest: &[u8]) -> Option<(Range<usize>, Range<usize>)> {
    if rest.len() < 7 || rest.len().is_multiple_of(2) {
        return None;
    }
    let mid = (rest.len() - 1) / 2;
    let symmetric = rest.starts_with(b"a/")
        && rest[mid] == b' '
        && rest[mid + 1..].starts_with(b"b/")
        && rest[2..mid] == rest[mid + 3..];
    symmetric.then(|| (2..mid, mid + 3..rest.len()))
}

/// Compares a raw or C-quoted path token to `prefix + expected` without allocating.
fn path_eq(token: &[u8], prefix: &[u8], expected: &[u8]) -> Result<bool, Status> {
    if token.first() != Some(&b'"') {
        return Ok(token.len() == prefix.len() + expected.len()
            && token.starts_with(prefix)
            && &token[prefix.len()..] == expected);
    }
    let mut want = prefix.iter().chain(expected);
    let mut equal = true;
    let used = unquote_with(token, |byte| {
        equal &= want.next() == Some(&byte);
        Ok(())
    })?;
    Ok(used == token.len() && equal && want.next().is_none())
}

/// Decodes git's C-style quoting (`quote_c_style`) into `sink`; returns the bytes consumed.
fn unquote_with(
    input: &[u8],
    mut sink: impl FnMut(u8) -> Result<(), Status>,
) -> Result<usize, Status> {
    let mut i = 1;
    let mut empty = true;
    loop {
        let byte = *input.get(i).ok_or_else(unavailable)?;
        i += 1;
        let decoded = match byte {
            b'"' => return if empty { Err(unavailable()) } else { Ok(i) },
            b'\\' => {
                let esc = *input.get(i).ok_or_else(unavailable)?;
                i += 1;
                match esc {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    b'"' | b'\\' => esc,
                    b'0'..=b'3' => {
                        let digits = input.get(i..i + 2).ok_or_else(unavailable)?;
                        if !digits.iter().all(|b| (b'0'..=b'7').contains(b)) {
                            return Err(unavailable());
                        }
                        i += 2;
                        ((esc - b'0') << 6) | ((digits[0] - b'0') << 3) | (digits[1] - b'0')
                    }
                    _ => return Err(unavailable()),
                }
            }
            _ => byte,
        };
        empty = false;
        sink(decoded)?;
    }
}

/// `@@ -a[,b] +c[,d] @@[ context]` → `(b, d)`; omitted counts are 1.
fn parse_hunk_header(line: &[u8]) -> Result<(u64, u64), Status> {
    let rest = line.strip_prefix(b"@@ -").ok_or_else(unavailable)?;
    let (old, rest) = parse_range(rest)?;
    let rest = rest.strip_prefix(b" +").ok_or_else(unavailable)?;
    let (new, rest) = parse_range(rest)?;
    let rest = rest.strip_prefix(b" @@").ok_or_else(unavailable)?;
    if !(rest.is_empty() || rest.starts_with(b" ")) || (old == 0 && new == 0) {
        return Err(unavailable());
    }
    Ok((old, new))
}

fn parse_range(input: &[u8]) -> Result<(u64, &[u8]), Status> {
    let (_, rest) = parse_number(input)?;
    match rest.strip_prefix(b",") {
        Some(rest) => parse_number(rest),
        None => Ok((1, rest)),
    }
}

fn parse_number(input: &[u8]) -> Result<(u64, &[u8]), Status> {
    let len = input.iter().take_while(|b| b.is_ascii_digit()).count();
    if len == 0 || len > 19 {
        return Err(unavailable());
    }
    let value = input[..len]
        .iter()
        .fold(0u64, |acc, b| acc * 10 + u64::from(b - b'0'));
    Ok((value, &input[len..]))
}

fn fill<R: BufRead>(reader: &mut R) -> Result<&[u8], Status> {
    loop {
        match reader.fill_buf() {
            Ok(_) => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(unavailable()),
        }
    }
    reader.fill_buf().map_err(|_| unavailable())
}

/// Reads one whole line (without `\n`) into `scratch`; `false` at clean EOF.
fn read_line<R: BufRead>(reader: &mut R, scratch: &mut Vec<u8>) -> Result<bool, Status> {
    scratch.clear();
    loop {
        let buf = fill(reader)?;
        if buf.is_empty() {
            return if scratch.is_empty() {
                Ok(false)
            } else {
                Err(unavailable())
            };
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(at) => (at + 1, true),
            None => (buf.len(), false),
        };
        if scratch.len() + take > SCRATCH_BYTES {
            return Err(unavailable());
        }
        scratch.extend_from_slice(&buf[..take]);
        reader.consume(take);
        if done {
            scratch.pop();
            return Ok(true);
        }
    }
}

/// Streams the rest of a line in reader-sized chunks (the last includes `\n`) without buffering it.
fn stream_line<R: BufRead>(reader: &mut R, mut sink: impl FnMut(&[u8])) -> Result<(), Status> {
    loop {
        let buf = fill(reader)?;
        if buf.is_empty() {
            return Err(unavailable());
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(at) => (at + 1, true),
            None => (buf.len(), false),
        };
        sink(&buf[..take]);
        reader.consume(take);
        if done {
            return Ok(());
        }
    }
}

/// Literal-prefix secret and conflict-marker matcher over one added line, fed in chunks.
struct Scanner {
    overlap: usize,
    prefix: [u8; 8],
    line_len: usize,
    finding: Option<&'static str>,
}

impl Scanner {
    fn new(overlap: usize) -> Self {
        Self {
            overlap,
            prefix: [0; 8],
            line_len: 0,
            finding: None,
        }
    }

    fn begin_line(&mut self, carry: &mut Vec<u8>) {
        carry.clear();
        self.line_len = 0;
    }

    fn feed(&mut self, carry: &mut Vec<u8>, chunk: &[u8]) {
        let ends_line = chunk.last() == Some(&b'\n');
        let content = if ends_line {
            &chunk[..chunk.len() - 1]
        } else {
            chunk
        };
        for (offset, &byte) in content
            .iter()
            .enumerate()
            .take(8usize.saturating_sub(self.line_len))
        {
            self.prefix[self.line_len + offset] = byte;
        }
        self.line_len += content.len();
        if self.finding.is_some() {
            return;
        }
        let carried = carry.len();
        if carried > 0 {
            carry.extend_from_slice(&content[..content.len().min(self.overlap)]);
            self.finding = find_rule(carry);
            carry.truncate(carried);
        }
        if self.finding.is_none() {
            self.finding = find_rule(content);
        }
        if ends_line || self.finding.is_some() {
            return;
        }
        let keep = self.overlap - 1;
        if content.len() >= keep {
            carry.clear();
            carry.extend_from_slice(&content[content.len() - keep..]);
        } else {
            carry.extend_from_slice(content);
            if carry.len() > keep {
                carry.drain(..carry.len() - keep);
            }
        }
    }

    fn end_line(&mut self) {
        if self.finding.is_some() {
            return;
        }
        let prefix = &self.prefix[..self.line_len.min(8)];
        let conflict = prefix == b"<<<<<<< "
            || prefix == b">>>>>>> "
            || prefix == b"======="
            || prefix == b"=======\r";
        if conflict {
            self.finding = Some("conflict_marker");
        }
    }
}

fn find_rule(hay: &[u8]) -> Option<&'static str> {
    (0..hay.len()).find_map(|at| {
        let rest = &hay[at..];
        match rest[0] {
            b'-' => private_key(rest).then_some("secret:private_key"),
            b'A' => token(rest, b"AKIA", 16, |b| {
                b.is_ascii_uppercase() || b.is_ascii_digit()
            })
            .then_some("secret:aws_access_key_id"),
            b'g' => {
                token(rest, b"ghp_", 36, u8::is_ascii_alphanumeric).then_some("secret:github_token")
            }
            b'x' => token(rest, b"xoxb-", 10, |b| {
                b.is_ascii_alphanumeric() || *b == b'-'
            })
            .then_some("secret:slack_bot_token"),
            _ => None,
        }
    })
}

fn token(rest: &[u8], prefix: &[u8], len: usize, valid: fn(&u8) -> bool) -> bool {
    rest.strip_prefix(prefix)
        .and_then(|tail| tail.get(..len))
        .is_some_and(|tail| tail.iter().all(valid))
}

fn private_key(rest: &[u8]) -> bool {
    let Some(label) = rest.strip_prefix(b"-----BEGIN ") else {
        return false;
    };
    for at in 0..=PRIVATE_KEY_LABEL_MAX.min(label.len()) {
        if label[at..].starts_with(b"PRIVATE KEY") {
            return true;
        }
        if !label
            .get(at)
            .is_some_and(|b| b.is_ascii_uppercase() || *b == b' ')
        {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct OwnedHeader {
        src: String,
        dst: String,
        old_mode: Option<u32>,
        new_mode: Option<u32>,
        old_oid: String,
        new_oid: String,
        kind: u8,
        binary: bool,
        hunkless: bool,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Event {
        Header(String),
        Added(String),
        Entry(String),
    }

    #[derive(Debug, Default)]
    struct Run {
        headers: Vec<OwnedHeader>,
        events: Vec<Event>,
        entries: Vec<(String, v1::VerificationEntry)>,
        added: Vec<(String, Vec<u8>)>,
        result: Option<Result<DiffCounts, Status>>,
    }

    impl Run {
        fn added_for(&self, path: &str) -> Vec<u8> {
            self.added
                .iter()
                .filter(|(p, _)| p == path)
                .flat_map(|(_, bytes)| bytes.iter().copied())
                .collect()
        }

        fn counts(&self) -> DiffCounts {
            self.result.unwrap().expect("scan ok")
        }
    }

    fn scan(input: &[u8], capacity: usize, overlap: usize) -> Run {
        let events = std::cell::RefCell::new(Vec::new());
        let mut headers = Vec::new();
        let mut added = Vec::new();
        let mut entries = Vec::new();
        let result = scan_patch(
            BufReader::with_capacity(capacity, input),
            overlap,
            &mut |h| {
                events.borrow_mut().push(Event::Header(h.dst.to_owned()));
                headers.push(OwnedHeader {
                    src: h.src.to_owned(),
                    dst: h.dst.to_owned(),
                    old_mode: h.old_mode,
                    new_mode: h.new_mode,
                    old_oid: h.old_oid.to_owned(),
                    new_oid: h.new_oid.to_owned(),
                    kind: h.kind,
                    binary: h.binary,
                    hunkless: h.hunkless,
                });
                Ok(())
            },
            &mut |path, bytes| {
                events.borrow_mut().push(Event::Added(path.to_owned()));
                added.push((path.to_owned(), bytes.to_vec()));
            },
            &mut |src, entry| {
                events.borrow_mut().push(Event::Entry(entry.path.clone()));
                entries.push((src.to_owned(), entry));
                Ok(())
            },
        );
        Run {
            headers,
            events: events.into_inner(),
            entries,
            added,
            result: Some(result),
        }
    }

    fn ok(input: &[u8]) -> Run {
        let run = scan(input, SCRATCH_BYTES, 4096);
        assert!(run.result.unwrap().is_ok(), "{run:?}");
        run
    }

    fn err(input: &[u8]) {
        for capacity in [1, 3, SCRATCH_BYTES] {
            let run = scan(input, capacity, 4096);
            assert_eq!(
                run.result,
                Some(Err(Status::DiffUnavailable)),
                "capacity {capacity}"
            );
        }
    }

    fn status(entry: &v1::VerificationEntry) -> (Status, Option<&str>) {
        (
            Status::try_from(entry.status.unwrap()).unwrap(),
            entry.reason.as_deref(),
        )
    }

    const PROBE: &[u8] = b"diff --git a/bin b/bin
new file mode 100644
index 0000000..bdc955b
Binary files /dev/null and b/bin differ
diff --git a/f b/f
index 5626abf..f738820 100644
--- a/f
+++ b/f
@@ -1,0 +2 @@ one
++++ two
diff --git a/link b/link
deleted file mode 120000
index 4d1ae35..0000000
--- a/link
+++ /dev/null
@@ -1 +0,0 @@
-f
\\ No newline at end of file
diff --git a/link b/link
new file mode 100644
index 0000000..6ae26cf
--- /dev/null
+++ b/link
@@ -0,0 +1 @@
+nowfile
diff --git a/old.txt b/new.txt
similarity index 84%
rename from old.txt
rename to new.txt
index 6532a12..9a8cbfd 100644
--- a/old.txt
+++ b/new.txt
@@ -4,0 +5 @@ for rename
+added
diff --git a/nonl b/nonl
index f2ba8f8..d4a5aa5 100644
--- a/nonl
+++ b/nonl
@@ -1 +1 @@
-abc
\\ No newline at end of file
+abd
\\ No newline at end of file
diff --git a/sm b/sm
index 6279fbb..55b8e3e 160000
--- a/sm
+++ b/sm
@@ -1 +1 @@
-Subproject commit 6279fbb5aa2265b2ca78d7f8d2d541411e7446a7
+Subproject commit 55b8e3e95cb21dc7f094329fb73ba2f996cd9d55
diff --git a/sp ace b/sp ace
old mode 100644
new mode 100755
diff --git \"a/t\\tab\" \"b/t\\tab\"
index bca70f3..4286f42 100644
--- \"a/t\\tab\"
+++ \"b/t\\tab\"
@@ -1 +1 @@
-q
+r
";

    #[test]
    fn counts_sections_and_hunk_lines() {
        let run = ok(PROBE);
        assert_eq!(
            run.counts(),
            DiffCounts {
                files: 9,
                added: 6,
                removed: 4
            }
        );
        let paths: Vec<_> = run.entries.iter().map(|(_, e)| e.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "bin", "f", "link", "link", "new.txt", "nonl", "sm", "sp ace", "t\tab"
            ]
        );
    }

    #[test]
    fn every_reader_chunking_yields_the_same_result() {
        let reference = ok(PROBE);
        for capacity in 1..=80 {
            let run = scan(PROBE, capacity, 4096);
            assert_eq!(run.result, reference.result, "capacity {capacity}");
            assert_eq!(run.entries, reference.entries, "capacity {capacity}");
            assert_eq!(run.headers, reference.headers, "capacity {capacity}");
            for (path, _) in &reference.entries {
                assert_eq!(
                    run.added_for(path),
                    reference.added_for(path),
                    "capacity {capacity}"
                );
            }
        }
    }

    #[test]
    fn plus_plus_plus_source_line_is_added_code() {
        let run = ok(PROBE);
        assert_eq!(run.added_for("f"), b"+++ two\n");
        let input = b"diff --git a/x b/x
index 1111111..2222222 100644
--- a/x
+++ b/x
@@ -1,2 +1,3 @@
---- a/y
-diff --git a/y b/y
++++ b/y
+@@ -1 +1 @@
+diff --git a/z b/z
";
        let run = ok(input);
        assert_eq!(
            run.counts(),
            DiffCounts {
                files: 1,
                added: 3,
                removed: 2
            }
        );
        assert_eq!(
            run.added_for("x"),
            b"+++ b/y\n@@ -1 +1 @@\ndiff --git a/z b/z\n"
        );
        assert_eq!(run.entries.len(), 1);
    }

    #[test]
    fn no_newline_marker_is_not_forwarded() {
        let run = ok(PROBE);
        assert_eq!(run.added_for("nonl"), b"abd\n");
        let (_, entry) = &run.entries[5];
        assert_eq!(status(entry), (Status::Passed, None));
    }

    #[test]
    fn binary_section_is_typed_metadata() {
        let run = ok(PROBE);
        let (src, entry) = &run.entries[0];
        assert_eq!((src.as_str(), entry.change_kind.as_str()), ("bin", "A"));
        assert_eq!(
            (entry.old_mode.as_str(), entry.new_mode.as_str()),
            ("000000", "100644")
        );
        assert_eq!(status(entry), (Status::MetadataChanged, Some("binary")));
        assert!(run.added_for("bin").is_empty());
    }

    #[test]
    fn typechange_yields_delete_then_add() {
        let run = ok(PROBE);
        let (_, deleted) = &run.entries[2];
        let (_, added) = &run.entries[3];
        assert_eq!(
            (deleted.change_kind.as_str(), deleted.old_mode.as_str()),
            ("D", "120000")
        );
        assert_eq!(status(deleted), (Status::MetadataChanged, Some("symlink")));
        assert_eq!(
            (added.change_kind.as_str(), added.new_mode.as_str()),
            ("A", "100644")
        );
        assert_eq!(run.added_for("link"), b"nowfile\n");
    }

    #[test]
    fn rename_with_one_line_edit_adds_one_line() {
        let run = ok(PROBE);
        let (src, entry) = &run.entries[4];
        assert_eq!(
            (
                src.as_str(),
                entry.path.as_str(),
                entry.change_kind.as_str()
            ),
            ("old.txt", "new.txt", "R")
        );
        assert_eq!(run.added_for("new.txt"), b"added\n");
        assert!(run.added_for("old.txt").is_empty());
        let pure = b"diff --git a/p q b/r s
similarity index 100%
copy from p q
copy to r s
";
        let run = ok(pure);
        let (src, entry) = &run.entries[0];
        assert_eq!(
            (
                src.as_str(),
                entry.path.as_str(),
                entry.change_kind.as_str()
            ),
            ("p q", "r s", "C")
        );
        assert_eq!(
            run.counts(),
            DiffCounts {
                files: 1,
                added: 0,
                removed: 0
            }
        );
        err(b"diff --git a/p q b/r s\nrename from p\nrename to q b/r s\n");
    }

    #[test]
    fn mode_only_change_and_submodule() {
        let run = ok(PROBE);
        let (_, entry) = &run.entries[7];
        assert_eq!(entry.path, "sp ace");
        assert_eq!(
            (entry.old_mode.as_str(), entry.new_mode.as_str()),
            ("100644", "100755")
        );
        assert_eq!(status(entry), (Status::MetadataChanged, Some("mode")));
        let (_, sm) = &run.entries[6];
        assert_eq!(status(sm), (Status::MetadataChanged, Some("submodule")));
        let run = ok(b"diff --git a/sm b/sm\nSubmodule sm 6279fbb..55b8e3e:\n");
        assert_eq!(
            status(&run.entries[0].1),
            (Status::MetadataChanged, Some("submodule"))
        );
    }

    #[test]
    fn quoted_and_tab_suffixed_paths_are_unquoted() {
        let run = ok(PROBE);
        assert_eq!(run.added_for("t\tab"), b"r\n");
        let input = "diff --git \"a/q\\\"t\" \"b/caf\\303\\251\"
similarity index 90%
rename from \"q\\\"t\"
rename to café
--- \"a/q\\\"t\"
+++ b/café\t
@@ -1 +1 @@
-x
+y
diff --git a/a b/c d b/a b/c d
new file mode 100644
index 0000000..8ba3a16
--- /dev/null
+++ b/a b/c d\t
@@ -0,0 +1 @@
+n
";
        let run = ok(input.as_bytes());
        assert_eq!(run.entries[0].0, "q\"t");
        assert_eq!(run.entries[0].1.path, "café");
        assert_eq!(run.added_for("café"), b"y\n");
        assert_eq!(run.entries[1].1.path, "a b/c d");
        err(b"diff --git \"a/x\\q\" \"b/x\\q\"\nold mode 100644\nnew mode 100755\n");
        err(b"diff --git \"a/\\377\" \"b/\\377\"\nold mode 100644\nnew mode 100755\n");
    }

    #[test]
    fn secret_split_across_chunk_boundary_is_found() {
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let line = format!("+{}{token}{}\n", "a".repeat(200), "b".repeat(200));
        let input = format!("diff --git a/k b/k\n--- a/k\n+++ b/k\n@@ -0,0 +1 @@\n{line}");
        for capacity in 1..=120 {
            let run = scan(input.as_bytes(), capacity, 64);
            assert_eq!(run.counts().added, 1, "capacity {capacity}");
            assert_eq!(
                status(&run.entries[0].1),
                (Status::Failed, Some("secret:github_token")),
                "capacity {capacity}"
            );
            assert_eq!(run.added_for("k"), &line.as_bytes()[1..]);
        }
        let key = "diff --git a/k b/k\n--- a/k\n+++ b/k\n@@ -1 +1,2 @@\n-x\n+-----BEGIN OPENSSH PRIVATE KEY-----\n+<<<<<<< HEAD\n";
        let clean = key.replace("PRIVATE", "PUBLIC");
        for capacity in [1, 5, 17, 64] {
            assert_eq!(
                status(&scan(key.as_bytes(), capacity, 64).entries[0].1),
                (Status::Failed, Some("secret:private_key"))
            );
            assert_eq!(
                status(&scan(clean.as_bytes(), capacity, 64).entries[0].1),
                (Status::Failed, Some("conflict_marker"))
            );
        }
        let benign = "diff --git a/k b/k\n--- a/k\n+++ b/k\n@@ -0,0 +1,3 @@\n+AKIA short\n+========\n+ghp_ x\n";
        assert_eq!(
            status(&ok(benign.as_bytes()).entries[0].1),
            (Status::Passed, None)
        );
    }

    #[test]
    fn long_added_line_streams_in_chunks() {
        let body = "z".repeat(3 * SCRATCH_BYTES);
        let input = format!(
            "diff --git a/l b/l\n--- a/l\n+++ b/l\n@@ -0,0 +1 @@\n+{body}AKIA0123456789ABCDEF\n"
        );
        let run = scan(input.as_bytes(), 8 * 1024, 4096);
        assert!(run.added.len() > 1);
        assert_eq!(run.added_for("l").len(), body.len() + 21);
        assert_eq!(
            status(&run.entries[0].1),
            (Status::Failed, Some("secret:aws_access_key_id"))
        );
    }

    #[test]
    fn truncated_hunk_is_unavailable() {
        err(b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1,2 @@\n+a\n");
        err(b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+a");
        err(b"diff --git a/x b/x\n--- a/x\n+++ b/x\n");
        err(b"diff --git a/x b/x\n--- a/x\n");
    }

    #[test]
    fn garbage_and_count_mismatch_are_unavailable() {
        err(b"hello\n");
        err(b"diff --git a/x b/x\nwhatever\n");
        err(b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+a\n+b\n");
        err(b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n+a\n+b\n");
        err(b"diff --git a/x b/x\n--- a/y\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n");
        err(b"diff --git a/x b/y\nindex 1..2\n");
        err(b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +0,0 @@\n");
        err(b"diff --git a/x b/x\nGIT binary patch\n");
        assert_eq!(ok(b"").counts(), DiffCounts::default());
    }

    #[test]
    fn on_entry_error_stops_the_scan() {
        let mut calls = 0;
        let result = scan_patch(PROBE, 4096, &mut |_| Ok(()), &mut |_, _| {}, &mut |_, _| {
            calls += 1;
            Err(Status::OutOfScope)
        });
        assert_eq!((result, calls), (Err(Status::OutOfScope), 1));
    }

    #[test]
    fn header_fires_before_hunk_bytes_and_carries_raw_fields() {
        let run = ok(PROBE);
        let f = run
            .events
            .iter()
            .position(|e| *e == Event::Header("f".into()))
            .unwrap();
        assert_eq!(run.events[f + 1], Event::Added("f".into()));
        assert_eq!(run.events[f + 2], Event::Entry("f".into()));
        assert_eq!(run.headers.len(), 9);
        let rename = &run.headers[4];
        assert_eq!(
            rename,
            &OwnedHeader {
                src: "old.txt".into(),
                dst: "new.txt".into(),
                old_mode: Some(0o100644),
                new_mode: Some(0o100644),
                old_oid: "6532a12".into(),
                new_oid: "9a8cbfd".into(),
                kind: b'R',
                binary: false,
                hunkless: false,
            }
        );
        let bin = &run.headers[0];
        assert_eq!(
            (
                bin.kind,
                bin.binary,
                bin.hunkless,
                bin.old_mode,
                bin.new_mode
            ),
            (b'A', true, true, Some(0), Some(0o100644))
        );
        let mode_only = &run.headers[7];
        assert_eq!(
            (
                mode_only.kind,
                mode_only.hunkless,
                mode_only.old_oid.as_str()
            ),
            (b'M', true, "")
        );
        let deleted = &run.headers[2];
        assert_eq!(
            (deleted.kind, deleted.old_mode, deleted.new_mode),
            (b'D', Some(0o120000), Some(0))
        );
    }

    #[test]
    fn on_header_error_aborts_before_any_added_byte() {
        let mut added = 0;
        let mut entries = 0;
        let result = scan_patch(
            &b"diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -0,0 +1 @@\n+x\n"[..],
            4096,
            &mut |_| Err(Status::OutOfScope),
            &mut |_, _| added += 1,
            &mut |_, _| {
                entries += 1;
                Ok(())
            },
        );
        assert_eq!((result, added, entries), (Err(Status::OutOfScope), 0, 0));
    }

    #[test]
    fn only_the_exact_no_newline_marker_is_accepted() {
        err(b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n\\ Kein Zeilenumbruch\n+b\n");
        err(b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+a\n\\ No newline at end of filex\n");
        err(b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+a\n\\ No newline at end of file\n\\ No newline at end of file\n");
        ok(b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+a\n\\ No newline at end of file\n");
    }

    #[test]
    fn long_rename_paths_stay_within_section_bounds() {
        let (old, new) = ("o".repeat(30_000), "n".repeat(30_000));
        let input = format!(
            "diff --git a/{old} b/{new}\nsimilarity index 90%\nrename from {old}\nrename to {new}\nindex 1111111..2222222 100644\n--- a/{old}\n+++ b/{new}\n@@ -1,0 +2 @@\n+x\n"
        );
        let run = ok(input.as_bytes());
        assert_eq!(
            (run.headers[0].src.len(), run.headers[0].dst.len()),
            (30_000, 30_000)
        );
        assert_eq!(run.added_for(&new), b"x\n");
        let (old, new) = ("o".repeat(33_000), "n".repeat(33_000));
        err(format!("diff --git a/{old} b/{new}\nrename from {old}\nrename to {new}\n").as_bytes());
        let quoted = "\\303\\251".repeat(4_000);
        let run = ok(format!("diff --git \"a/{quoted}\" \"b/{quoted}x\"\nrename from \"{quoted}\"\nrename to \"{quoted}x\"\n").as_bytes());
        assert_eq!(
            (run.headers[0].src.clone(), run.headers[0].dst.len()),
            ("é".repeat(4_000), 8_001)
        );
    }

    #[test]
    fn long_rename_destinations_move_one_path_copy_into_each_entry() {
        let (first, second) = ("n".repeat(42_000), "m".repeat(55_000));
        let section = |src: &str, dst: &str| {
            format!(
                "diff --git a/{src} b/{dst}\nsimilarity index 90%\nrename from {src}\nrename to {dst}\nindex 1111111..2222222 100644\n--- a/{src}\n+++ b/{dst}\n@@ -1,0 +2 @@\n+{src}\n"
            )
        };
        let input = section("a", &first) + &section("b", &second);
        let run = ok(input.as_bytes());
        let paths: Vec<_> = run
            .entries
            .iter()
            .map(|(src, e)| (src.as_str(), e.path.len(), e.path.capacity()))
            .collect();
        assert_eq!(paths, [("a", 42_000, 42_000), ("b", 55_000, 55_000)]);
        assert_eq!(
            (run.added_for(&first), run.added_for(&second)),
            (b"a\n".to_vec(), b"b\n".to_vec())
        );
    }

    #[test]
    fn classify_modes_orders_submodule_symlink_mode() {
        assert_eq!(
            classify_modes(0o160000, 0o120000),
            Some(MetadataKind::Submodule)
        );
        assert_eq!(
            classify_modes(0o120000, 0o100644),
            Some(MetadataKind::Symlink)
        );
        assert_eq!(classify_modes(0, 0o120000), Some(MetadataKind::Symlink));
        assert_eq!(classify_modes(0o100644, 0o100755), Some(MetadataKind::Mode));
        assert_eq!(classify_modes(0, 0o100755), None);
        assert_eq!(classify_modes(0o100644, 0o100644), None);
        assert_eq!(MetadataKind::Symlink.reason(), "symlink");
    }
}
