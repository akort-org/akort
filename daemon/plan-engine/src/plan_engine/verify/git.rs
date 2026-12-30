//! Pinned `git diff --raw` / `-p` invocations for one verify attempt, under an address-space limit.

use std::cell::RefCell;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::thread::JoinHandle;

use akort_proto::v1;

use super::{DiffCounts, DiffSink, RawEntry, VerifyAbort, VerifyConfig, parser};

type Status = v1::VerificationEntryStatus;

const STDERR_TAIL_BYTES: usize = 4096;
const MAX_RAW_FIELD_BYTES: usize = 64 * 1024;
const MEMORY_EVIDENCE: [&[u8]; 3] = [b"Out of memory", b"Cannot allocate memory", b"mmap failed"];

/// Every config key that changes `--raw` / `-p` shape, scanning eligibility or path quoting.
const PINNED_CONFIG: [&str; 18] = [
    "core.commitGraph=false",
    "diff.ignoreSubmodules=none",
    "diff.submodule=short",
    "submodule.recurse=false",
    "status.submoduleSummary=false",
    "core.quotePath=false",
    "core.attributesFile=/dev/null",
    "core.bigFileThreshold=512m",
    "core.autocrlf=false",
    "diff.orderFile=/dev/null",
    "diff.suppressBlankEmpty=false",
    "diff.mnemonicPrefix=false",
    "diff.noprefix=false",
    "diff.relative=false",
    "diff.renames=true",
    "diff.algorithm=myers",
    "color.diff=false",
    "color.ui=false",
];
const SHARED_DIFF_FLAGS: [&str; 7] = [
    "-M",
    "-C",
    "--ignore-submodules=none",
    "--submodule=short",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--inter-hunk-context=0",
];
/// Applies `RLIMIT_AS` (KiB in `$1`) before exec'ing git (`$2...`). The workspace's `unsafe_code = "forbid"` rules
/// out `CommandExt::pre_exec`, and a post-spawn `prlimit` would race; exit 125 means the limit was not applied.
const LIMIT_THEN_EXEC: &str = "ulimit -v \"$1\" || exit 125; shift; exec \"$@\"";
const LIMIT_NOT_APPLIED: i32 = 125;
const RAW_FLAGS: [&str; 3] = ["--raw", "-z", "--no-abbrev"];
const PATCH_FLAGS: [&str; 5] = ["-p", "-U0", "--no-color", "--no-ext-diff", "--no-textconv"];
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";
const EMPTY_BLOB_SHA1: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
const EMPTY_BLOB_SHA256: &str = "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813";

#[cfg(test)]
thread_local! {
    static SPAWNED_CHILDREN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SPAWNED_ARGV: RefCell<Vec<Vec<String>>> = const { RefCell::new(Vec::new()) };
}

/// Runs both diff streams for `base..head` in `repo` and pairs the k-th raw record with the k-th patch section.
///
/// `sink.on_raw_entry` sees each raw record before any of its hunks reach `on_added`. Any `Err` means the
/// attempt produced no usable result: entries already handed to `sink` are partial output and the caller
/// must discard them. Exit mapping: both children exit 0 → ok; a failed child whose last 4 KiB of stderr
/// shows ENOMEM → `DiffMemoryLimitExceeded`; any other non-zero exit or signal → `DiffUnavailable`.
///
/// Pipe safety: both children run concurrently and are read in lockstep on this thread (one raw record per
/// patch section), with stderr drained by one thread per child. A child that runs ahead only blocks on its
/// own stdout pipe and never waits on us or on the other child, so no read order can deadlock; `wait()` runs
/// only after stdout hit EOF, or after `kill()` when the attempt already failed.
///
/// Trust line: repository metadata under `.git/` (config and includes, `info/attributes`, alternates,
/// commit-graph) is trusted and not policed here. Tracked content is untrusted, so committed `.gitattributes`
/// are ignored via `--attr-source=<empty tree>`, replace refs are off, and every shape-changing key is pinned.
#[doc(hidden)]
pub fn diff_entries(
    repo: &Path,
    base: &str,
    head: &str,
    config: &VerifyConfig,
    sink: &mut dyn DiffSink,
) -> Result<DiffCounts, VerifyAbort> {
    if !is_sha_pair(base, head) {
        return Err(unavailable_abort());
    }
    let (empty_tree, empty_blob) = match base.len() {
        40 => (EMPTY_TREE_SHA1, EMPTY_BLOB_SHA1),
        _ => (EMPTY_TREE_SHA256, EMPTY_BLOB_SHA256),
    };
    let home = TempHome::new().map_err(|_| unavailable_abort())?;
    let diff = |mode_flags: &[&str]| {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", LIMIT_THEN_EXEC, "sh"])
            .arg(
                config
                    .child_as_limit_bytes
                    .div_ceil(1024)
                    .max(1)
                    .to_string(),
            )
            .arg(git_binary().unwrap_or(Path::new("git")))
            .arg(format!("--attr-source={empty_tree}"))
            .args(["--no-replace-objects", "--literal-pathspecs"]);
        for pin in PINNED_CONFIG {
            command.args(["-c", pin]);
        }
        command
            .arg("diff")
            .args(mode_flags)
            .args(SHARED_DIFF_FLAGS)
            .args([
                format!("{base}^{{commit}}"),
                format!("{head}^{{commit}}"),
                "--".to_owned(),
            ])
            .current_dir(repo);
        pin_object_policy(&mut command, home.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        GitChild::spawn(command)
    };
    let mut raw_child = diff(&RAW_FLAGS).map_err(|_| unavailable_abort())?;
    let mut patch_child = match diff(&PATCH_FLAGS) {
        Ok(child) => child,
        Err(_) => {
            let _ = raw_child.finish(true);
            return Err(unavailable_abort());
        }
    };
    let pairing = RefCell::new(Pairing::new(
        BufReader::new(raw_child.take_stdout()),
        sink,
        empty_blob,
    ));
    let mut patch_out = BufReader::new(patch_child.take_stdout());
    let announced = pairing.borrow_mut().announce();
    let scanned = announced
        .and_then(|()| {
            parser::scan_patch(
                &mut patch_out,
                config.max_rule_match_bytes,
                &mut |header| pairing.borrow_mut().on_header(header),
                &mut |path, bytes| pairing.borrow_mut().on_added(path, bytes),
                &mut |src, entry| pairing.borrow_mut().on_section(src, entry),
            )
        })
        .and_then(|counts| {
            let files = pairing.borrow_mut().finish()?;
            at_eof(&mut patch_out)?;
            Ok(DiffCounts { files, ..counts })
        });
    let failed = scanned.is_err();
    let sink_abort = pairing.into_inner().abort;
    drop(patch_out);
    let raw_exit = raw_child.finish(failed);
    let patch_exit = patch_child.finish(failed);
    if let Some(abort) = sink_abort {
        return Err(abort);
    }
    for exit in [raw_exit, patch_exit] {
        if exit == Err(Status::DiffMemoryLimitExceeded) {
            return Err(VerifyAbort::Status(Status::DiffMemoryLimitExceeded));
        }
    }
    raw_exit
        .and(patch_exit)
        .and(scanned)
        .map_err(VerifyAbort::Status)
}

fn unavailable() -> Status {
    Status::DiffUnavailable
}

fn unavailable_abort() -> VerifyAbort {
    VerifyAbort::Status(Status::DiffUnavailable)
}

fn is_hex_sha(rev: &str) -> bool {
    matches!(rev.len(), 40 | 64) && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Full lowercase hex object ids of one hash algorithm; the only revisions a verify attempt accepts.
#[doc(hidden)]
pub fn is_sha_pair(base: &str, head: &str) -> bool {
    is_hex_sha(base) && is_hex_sha(head) && base.len() == head.len()
}

/// Object policy for every verify git child: pinned env only, no replace refs, lazy fetch or system/global config.
pub(super) fn pin_object_policy<'c>(command: &'c mut Command, home: &Path) -> &'c mut Command {
    command
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
}

/// `git -C <dir> --no-replace-objects -c core.commitGraph=false` under `pin_object_policy`.
#[doc(hidden)]
pub fn pinned_git(dir: &Path, home: &Path) -> Command {
    let mut command = Command::new(git_binary().unwrap_or(Path::new("git")));
    command
        .arg("-C")
        .arg(dir)
        .args(["--no-replace-objects", "-c", "core.commitGraph=false"]);
    pin_object_policy(&mut command, home);
    command
}

fn at_eof<R: BufRead>(reader: &mut R) -> Result<(), Status> {
    match reader.fill_buf() {
        Ok([]) => Ok(()),
        _ => Err(unavailable()),
    }
}

/// Maps one child's exit to the attempt outcome. Memory needs a numeric failing exit (not the wrapper's 125)
/// plus ENOMEM text in the stderr tail; signals and wait errors are never classified as memory.
fn classify_exit(status: io::Result<ExitStatus>, stderr_tail: &[u8]) -> Result<(), Status> {
    let code = match status {
        Ok(status) if status.success() => return Ok(()),
        Ok(status) => status.code(),
        Err(_) => None,
    };
    let enomem = MEMORY_EVIDENCE
        .iter()
        .any(|needle| stderr_tail.windows(needle.len()).any(|w| w == *needle));
    match code {
        Some(code) if code != LIMIT_NOT_APPLIED && enomem => Err(Status::DiffMemoryLimitExceeded),
        _ => Err(unavailable()),
    }
}

/// An isolated `HOME` for the git children, removed on drop.
#[doc(hidden)]
pub struct TempHome(PathBuf);

impl TempHome {
    #[doc(hidden)]
    pub fn new() -> io::Result<Self> {
        let path = std::env::temp_dir().join(format!("akort-verify-home-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }

    #[doc(hidden)]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct GitChild {
    child: Child,
    stderr: Option<JoinHandle<Vec<u8>>>,
}

impl GitChild {
    fn spawn(mut command: Command) -> io::Result<Self> {
        if git_binary().is_none() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        let mut child = command.spawn()?;
        #[cfg(test)]
        {
            SPAWNED_CHILDREN.with(|count| count.set(count.get() + 1));
            SPAWNED_ARGV.with(|argv| {
                let args = command
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned());
                argv.borrow_mut().push(args.collect());
            });
        }
        let stderr = child.stderr.take().map(drain_stderr_tail).transpose();
        match stderr {
            Ok(stderr) => Ok(Self { child, stderr }),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(err)
            }
        }
    }

    fn take_stdout(&mut self) -> Box<dyn Read + Send> {
        match self.child.stdout.take() {
            Some(stdout) => Box::new(stdout),
            None => Box::new(io::empty()),
        }
    }

    /// Reaps the child; `kill` first when the attempt already failed and its stdout may never be drained.
    fn finish(mut self, kill: bool) -> Result<(), Status> {
        if kill {
            let _ = self.child.kill();
        }
        drop(self.child.stdout.take());
        let status = self.child.wait();
        let tail = self
            .stderr
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        classify_exit(status, &tail)
    }
}

/// The `git` executable resolved once from the daemon's `PATH`; children run with a cleared environment.
fn git_binary() -> Option<&'static Path> {
    static GIT: OnceLock<Option<PathBuf>> = OnceLock::new();
    GIT.get_or_init(|| {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join("git"))
            .find(|candidate| candidate.is_file())
    })
    .as_deref()
}

fn drain_stderr_tail(mut stderr: ChildStderr) -> io::Result<JoinHandle<Vec<u8>>> {
    std::thread::Builder::new()
        .name("akort-verify-git-stderr".into())
        .spawn(move || {
            let mut tail = Vec::with_capacity(2 * STDERR_TAIL_BYTES);
            let mut chunk = [0u8; STDERR_TAIL_BYTES];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        tail.extend_from_slice(&chunk[..n]);
                        if tail.len() > STDERR_TAIL_BYTES {
                            tail.drain(..tail.len() - STDERR_TAIL_BYTES);
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            tail
        })
}

/// One raw record plus its full oids, which the shared [`RawEntry`] seam does not carry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawRecord {
    entry: RawEntry,
    src_oid: String,
    dst_oid: String,
}

/// Record-by-record reader over `git diff --raw -z`; holds one reusable field buffer, never the stream.
struct RawStream<R> {
    reader: R,
    field: Vec<u8>,
}

impl<R: BufRead> RawStream<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            field: Vec::new(),
        }
    }

    fn next_record(&mut self) -> Result<Option<RawRecord>, Status> {
        if !self.read_field()? {
            return Ok(None);
        }
        let mut record = parse_raw_header(&self.field)?;
        record.entry.src_path = self.read_path()?;
        record.entry.dst_path = if matches!(record.entry.status, b'R' | b'C') {
            self.read_path()?
        } else {
            record.entry.src_path.clone()
        };
        Ok(Some(record))
    }

    fn read_path(&mut self) -> Result<String, Status> {
        if !self.read_field()? {
            return Err(unavailable());
        }
        String::from_utf8(self.field.clone()).map_err(|_| unavailable())
    }

    /// Reads one NUL-terminated field into `self.field`; `false` only at a clean end of stream.
    fn read_field(&mut self) -> Result<bool, Status> {
        self.field.clear();
        loop {
            let available = match self.reader.fill_buf() {
                Ok(available) => available,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(unavailable()),
            };
            if available.is_empty() {
                return if self.field.is_empty() {
                    Ok(false)
                } else {
                    Err(unavailable())
                };
            }
            let (take, done) = match available.iter().position(|&b| b == 0) {
                Some(at) => (at, true),
                None => (available.len(), false),
            };
            if self.field.len() + take > MAX_RAW_FIELD_BYTES {
                return Err(unavailable());
            }
            self.field.extend_from_slice(&available[..take]);
            self.reader.consume(take + usize::from(done));
            if done {
                return if self.field.is_empty() {
                    Err(unavailable())
                } else {
                    Ok(true)
                };
            }
        }
    }
}

/// Parses `:<src_mode> <dst_mode> <src_oid> <dst_oid> <status>[<score>]` (full oids via `--no-abbrev`).
fn parse_raw_header(field: &[u8]) -> Result<RawRecord, Status> {
    let rest = field.strip_prefix(b":").ok_or_else(unavailable)?;
    let mut parts = rest.split(|&b| b == b' ');
    let (Some(src_mode), Some(dst_mode), Some(src_oid), Some(dst_oid), Some(status), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(unavailable());
    };
    let oid = |oid: &[u8]| match std::str::from_utf8(oid) {
        Ok(oid) if is_hex_sha(oid) => Ok(oid.to_owned()),
        _ => Err(unavailable()),
    };
    let (&letter, score) = status.split_first().ok_or_else(unavailable)?;
    let similarity = match (letter, score) {
        (b'A' | b'D' | b'M' | b'T', []) => None,
        (b'R' | b'C', digits)
            if (1..=3).contains(&digits.len()) && digits.iter().all(u8::is_ascii_digit) =>
        {
            let value: u16 = std::str::from_utf8(digits)
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or_else(unavailable)?;
            Some(
                u8::try_from(value)
                    .ok()
                    .filter(|v| *v <= 100)
                    .ok_or_else(unavailable)?,
            )
        }
        _ => return Err(unavailable()),
    };
    Ok(RawRecord {
        entry: RawEntry {
            status: letter,
            similarity,
            src_mode: parse_mode(src_mode)?,
            dst_mode: parse_mode(dst_mode)?,
            src_path: String::new(),
            dst_path: String::new(),
        },
        src_oid: oid(src_oid)?,
        dst_oid: oid(dst_oid)?,
    })
}

fn parse_mode(mode: &[u8]) -> Result<u32, Status> {
    if mode.len() != 6 {
        return Err(unavailable());
    }
    std::str::from_utf8(mode)
        .ok()
        .and_then(|s| u32::from_str_radix(s, 8).ok())
        .ok_or_else(unavailable)
}

fn mode_string(mode: u32) -> String {
    format!("{mode:06o}")
}

fn severity(entry: &v1::VerificationEntry) -> u8 {
    match super::entry_status(entry) {
        Ok(Status::Passed) => 0,
        Ok(Status::MetadataChanged) => 1,
        Ok(Status::Failed) => 2,
        _ => 3,
    }
}

/// Which slice of a raw record a patch section covers; a raw `T` arrives as a D section then an A section.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Half {
    Whole,
    TypeDelete,
    TypeAdd(v1::VerificationEntry),
}

/// Checks a section's extended headers against its raw record before any hunk bytes are forwarded.
fn header_matches(
    raw: &RawRecord,
    header: &parser::SectionHeader<'_>,
    half: &Half,
    empty_blob: &str,
) -> bool {
    let entry = &raw.entry;
    let zero = "0".repeat(raw.src_oid.len());
    let (old_mode, new_mode, old_oid, new_oid) = match half {
        Half::Whole => (
            entry.src_mode,
            entry.dst_mode,
            raw.src_oid.as_str(),
            raw.dst_oid.as_str(),
        ),
        Half::TypeDelete => (entry.src_mode, 0, raw.src_oid.as_str(), zero.as_str()),
        Half::TypeAdd(_) => (0, entry.dst_mode, zero.as_str(), raw.dst_oid.as_str()),
    };
    let unchanged_content = *half == Half::Whole && raw.src_oid == raw.dst_oid;
    let oids_match = match (header.old_oid, header.new_oid) {
        ("", "") => unchanged_content,
        (old, new) => {
            !old.is_empty()
                && !new.is_empty()
                && old_oid.starts_with(old)
                && new_oid.starts_with(new)
        }
    };
    // A text change always has hunks, so a hunkless section must be one of the shapes git emits without them.
    let hunkless_ok = !header.hunkless
        || header.binary
        || unchanged_content
        || [old_oid, new_oid]
            .iter()
            .all(|oid| *oid == zero || *oid == empty_blob)
        || old_mode == 0o160000
        || new_mode == 0o160000;
    header.src == entry.src_path
        && header.dst == entry.dst_path
        && header.old_mode.is_none_or(|mode| mode == old_mode)
        && header.new_mode.is_none_or(|mode| mode == new_mode)
        && oids_match
        && hunkless_ok
}

/// Pairs patch sections with raw records through an O(1) cursor: the announced next record, the section in
/// progress, and the first half of a split `T` record.
struct Pairing<'s, R> {
    raw: RawStream<R>,
    sink: &'s mut dyn DiffSink,
    next: Option<RawRecord>,
    active: Option<(RawRecord, Half)>,
    type_delete_done: Option<(RawRecord, v1::VerificationEntry)>,
    records: u64,
    unpaired_bytes: bool,
    abort: Option<VerifyAbort>,
    empty_blob: &'static str,
}

impl<'s, R: BufRead> Pairing<'s, R> {
    fn new(reader: R, sink: &'s mut dyn DiffSink, empty_blob: &'static str) -> Self {
        Self {
            raw: RawStream::new(reader),
            sink,
            next: None,
            active: None,
            type_delete_done: None,
            records: 0,
            unpaired_bytes: false,
            abort: None,
            empty_blob,
        }
    }

    /// Reads the next raw record and runs the grant hook before any of its hunks are scanned.
    fn announce(&mut self) -> Result<(), Status> {
        self.next = self.raw.next_record()?;
        let Some(record) = &self.next else {
            return Ok(());
        };
        self.records += 1;
        self.sink.on_raw_entry(&record.entry).map_err(|abort| {
            self.abort = Some(abort);
            unavailable()
        })
    }

    fn on_header(&mut self, header: &parser::SectionHeader<'_>) -> Result<(), Status> {
        if self.active.is_some() {
            return Err(unavailable());
        }
        let (raw, half) = match self.type_delete_done.take() {
            Some((raw, first)) if header.kind == b'A' => (raw, Half::TypeAdd(first)),
            Some(_) => return Err(unavailable()),
            None => {
                let raw = self.next.take().ok_or_else(unavailable)?;
                let half = match (raw.entry.status, header.kind) {
                    (b'T', b'D') => Half::TypeDelete,
                    (b'T', b'M') => Half::Whole,
                    (letter, kind) if letter == kind => Half::Whole,
                    _ => return Err(unavailable()),
                };
                (raw, half)
            }
        };
        if !header_matches(&raw, header, &half, self.empty_blob) {
            return Err(unavailable());
        }
        self.active = Some((raw, half));
        Ok(())
    }

    fn on_added(&mut self, path: &str, bytes: &[u8]) {
        match &self.active {
            Some((raw, _)) if raw.entry.dst_path == path => self.sink.on_added(path, bytes),
            _ => self.unpaired_bytes = true,
        }
    }

    fn on_section(&mut self, src: &str, entry: v1::VerificationEntry) -> Result<(), Status> {
        let (raw, half) = self.active.take().ok_or_else(unavailable)?;
        if self.unpaired_bytes || src != raw.entry.src_path || entry.path != raw.entry.dst_path {
            return Err(unavailable());
        }
        match half {
            Half::TypeDelete => {
                self.type_delete_done = Some((raw, entry));
                self.announce()
            }
            Half::TypeAdd(first) => {
                let first_wins = (severity(&first), first.reason.as_deref() == Some("binary"))
                    > (severity(&entry), entry.reason.as_deref() == Some("binary"));
                let merged = if first_wins {
                    v1::VerificationEntry {
                        path: entry.path,
                        ..first
                    }
                } else {
                    entry
                };
                self.emit(&raw.entry, merged)
            }
            Half::Whole => {
                self.emit(&raw.entry, entry)?;
                self.announce()
            }
        }
    }

    /// Types the entry from the raw record: authoritative modes, status letter and mode class
    /// (so a merged gitlink→symlink `T` is `submodule`); scanner failures and `binary` keep precedence.
    fn emit(&mut self, raw: &RawEntry, mut entry: v1::VerificationEntry) -> Result<(), Status> {
        entry.old_mode = mode_string(raw.src_mode);
        entry.new_mode = mode_string(raw.dst_mode);
        entry.change_kind = char::from(raw.status).to_string();
        if severity(&entry) <= 1
            && entry.reason.as_deref() != Some("binary")
            && let Some(kind) = parser::classify_modes(raw.src_mode, raw.dst_mode)
        {
            entry.set_status(Status::MetadataChanged);
            entry.reason = Some(kind.reason().to_owned());
        }
        self.sink.on_entry(entry).map_err(|abort| {
            self.abort = Some(abort);
            unavailable()
        })
    }

    /// Ends pairing: every raw record must have been matched and the raw stream must be at EOF.
    fn finish(&mut self) -> Result<u64, Status> {
        if self.next.is_some()
            || self.active.is_some()
            || self.type_delete_done.is_some()
            || self.unpaired_bytes
        {
            return Err(unavailable());
        }
        Ok(self.records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Event {
        Raw(RawEntry),
        Added(String, Vec<u8>),
        Entry(v1::VerificationEntry),
    }

    #[derive(Default)]
    struct Recorder {
        events: Vec<Event>,
        reject_raw_path: Option<String>,
    }

    impl DiffSink for Recorder {
        fn on_raw_entry(&mut self, entry: &RawEntry) -> Result<(), VerifyAbort> {
            self.events.push(Event::Raw(entry.clone()));
            match &self.reject_raw_path {
                Some(path) if *path == entry.src_path || *path == entry.dst_path => {
                    Err(VerifyAbort::OutOfScope(path.clone()))
                }
                _ => Ok(()),
            }
        }

        fn on_added(&mut self, path: &str, bytes: &[u8]) {
            match self.events.last_mut() {
                Some(Event::Added(last, buf)) if last == path => buf.extend_from_slice(bytes),
                _ => self
                    .events
                    .push(Event::Added(path.to_owned(), bytes.to_vec())),
            }
        }

        fn on_entry(&mut self, entry: v1::VerificationEntry) -> Result<(), VerifyAbort> {
            self.events.push(Event::Entry(entry));
            Ok(())
        }
    }

    impl Recorder {
        fn entries(&self) -> Vec<&v1::VerificationEntry> {
            self.events
                .iter()
                .filter_map(|event| match event {
                    Event::Entry(entry) => Some(entry),
                    _ => None,
                })
                .collect()
        }

        fn added(&self, path: &str) -> Vec<u8> {
            self.events
                .iter()
                .filter_map(|event| match event {
                    Event::Added(p, bytes) if p == path => Some(bytes.as_slice()),
                    _ => None,
                })
                .flatten()
                .copied()
                .collect()
        }
    }

    struct Repo(TempHome);

    impl Repo {
        fn new() -> Self {
            let repo = Self(TempHome::new().expect("temp repo"));
            repo.git(&["init", "-q", "-b", "main"]);
            repo
        }

        fn path(&self) -> &Path {
            self.0.path()
        }

        fn git(&self, args: &[&str]) -> String {
            let output = Command::new("git")
                .arg("-C")
                .arg(self.path())
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout)
                .expect("utf8")
                .trim()
                .to_owned()
        }

        fn write(&self, rel: &str, contents: &[u8]) {
            std::fs::write(self.path().join(rel), contents).expect("write file");
        }

        fn commit(&self, message: &str) -> String {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "--allow-empty", "-m", message]);
            self.git(&["rev-parse", "HEAD"])
        }
    }

    fn run(
        repo: &Repo,
        base: &str,
        head: &str,
        config: &VerifyConfig,
        sink: &mut Recorder,
    ) -> Result<DiffCounts, VerifyAbort> {
        diff_entries(repo.path(), base, head, config, sink)
    }

    fn status_of(entry: &v1::VerificationEntry) -> (Status, Option<&str>) {
        let status = super::super::entry_status(entry).expect("a known status");
        (status, entry.reason.as_deref())
    }

    fn numbered_lines(n: usize) -> String {
        (0..n).map(|i| format!("line number {i}\n")).collect()
    }

    #[test]
    fn rename_with_one_line_edit_announces_raw_before_hunks() {
        let repo = Repo::new();
        repo.write("old.txt", numbered_lines(20).as_bytes());
        let base = repo.commit("base");
        repo.git(&["mv", "old.txt", "new.txt"]);
        repo.write(
            "new.txt",
            numbered_lines(20)
                .replace("line number 7\n", "edited seven\n")
                .as_bytes(),
        );
        let head = repo.commit("head");
        let mut sink = Recorder::default();
        let before = SPAWNED_CHILDREN.with(std::cell::Cell::get);
        let counts = run(&repo, &base, &head, &VerifyConfig::default(), &mut sink).expect("diff");
        assert_eq!(
            SPAWNED_CHILDREN.with(std::cell::Cell::get) - before,
            2,
            "exactly raw + patch children"
        );
        assert_eq!(
            counts,
            DiffCounts {
                files: 1,
                added: 1,
                removed: 1
            }
        );
        let [
            Event::Raw(raw),
            Event::Added(path, bytes),
            Event::Entry(entry),
        ] = sink.events.as_slice()
        else {
            panic!("unexpected events {:?}", sink.events);
        };
        assert_eq!(
            (raw.status, raw.src_path.as_str(), raw.dst_path.as_str()),
            (b'R', "old.txt", "new.txt")
        );
        assert!(raw.similarity.is_some_and(|s| s >= 90));
        assert_eq!(
            (path.as_str(), bytes.as_slice()),
            ("new.txt", b"edited seven\n".as_slice())
        );
        assert_eq!(
            (entry.path.as_str(), entry.change_kind.as_str()),
            ("new.txt", "R")
        );
        assert_eq!(
            (entry.old_mode.as_str(), entry.new_mode.as_str()),
            ("100644", "100644")
        );
        assert_eq!(status_of(entry), (Status::Passed, None));
    }

    #[test]
    fn both_children_carry_the_pinned_flags_before_a_pathspec_free_tail() {
        let repo = Repo::new();
        repo.write("a.txt", b"a\n");
        let base = repo.commit("base");
        repo.write("a.txt", b"a\nb\n");
        let head = repo.commit("head");
        SPAWNED_ARGV.with(|argv| argv.borrow_mut().clear());
        let mut sink = Recorder::default();
        run(&repo, &base, &head, &VerifyConfig::default(), &mut sink).expect("diff");
        let argv = SPAWNED_ARGV.with(|argv| argv.borrow().clone());
        let [raw, patch] = argv.as_slice() else {
            panic!("exactly two children, got {argv:?}");
        };
        let tree = match base.len() {
            40 => EMPTY_TREE_SHA1,
            _ => EMPTY_TREE_SHA256,
        };
        for (name, args) in [("raw", raw), ("patch", patch)] {
            let at = |flag: &str| args.iter().position(|arg| arg == flag);
            assert_eq!(args[0], "-c", "{name}: sh -c wrapper");
            assert_eq!(args[1], LIMIT_THEN_EXEC, "{name}: RLIMIT_AS wrapper");
            let diff = at("diff").unwrap_or_else(|| panic!("{name}: no diff subcommand: {args:?}"));
            let globals = [
                format!("--attr-source={tree}"),
                "--no-replace-objects".to_owned(),
                "--literal-pathspecs".to_owned(),
            ];
            for global in &globals {
                let index =
                    at(global).unwrap_or_else(|| panic!("{name}: missing {global}: {args:?}"));
                assert!(index < diff, "{name}: {global} must precede `diff`");
            }
            for pin in PINNED_CONFIG {
                let pair = args.windows(2).position(|w| w[0] == "-c" && w[1] == pin);
                assert!(
                    pair.is_some_and(|index| index < diff),
                    "{name}: -c {pin} must precede `diff`"
                );
            }
            for flag in SHARED_DIFF_FLAGS {
                assert!(
                    at(flag).is_some_and(|index| index > diff),
                    "{name}: {flag} must follow `diff`"
                );
            }
            assert!(
                args.windows(2).any(|w| w[0] == "-M" && w[1] == "-C"),
                "{name}: rename and copy detection flags are adjacent and identical across children"
            );
            let tail = &args[args.len() - 3..];
            assert_eq!(
                tail,
                [
                    format!("{base}^{{commit}}"),
                    format!("{head}^{{commit}}"),
                    "--".to_owned()
                ],
                "{name}: trailing revisions and `--`, no pathspec"
            );
        }
        for flag in RAW_FLAGS {
            assert!(raw.iter().any(|arg| arg == flag), "raw: {flag}");
        }
        for flag in PATCH_FLAGS {
            assert!(patch.iter().any(|arg| arg == flag), "patch: {flag}");
        }
        for flag in ["--no-textconv", "--no-ext-diff", "--no-color", "-U0"] {
            assert!(patch.iter().any(|arg| arg == flag), "patch carries {flag}");
        }
        assert!(
            !raw.iter().any(|arg| arg == "-p"),
            "the raw stream is not a patch stream"
        );
    }

    #[test]
    fn raw_entry_rejection_aborts_before_hunks() {
        let repo = Repo::new();
        repo.write("a.txt", b"a\n");
        let base = repo.commit("base");
        repo.write("a.txt", b"a\nb\n");
        repo.write("secret.txt", b"x\n");
        let head = repo.commit("head");
        let mut sink = Recorder {
            reject_raw_path: Some("a.txt".into()),
            ..Recorder::default()
        };
        let result = run(&repo, &base, &head, &VerifyConfig::default(), &mut sink);
        assert_eq!(result, Err(VerifyAbort::OutOfScope("a.txt".into())));
        assert!(
            matches!(sink.events.as_slice(), [Event::Raw(_)]),
            "{:?}",
            sink.events
        );
    }

    #[test]
    fn repo_local_noprefix_and_submodule_ignore_are_overridden() {
        let repo = Repo::new();
        let gitlink = |sha: &str| {
            repo.git(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{sha},sub"),
            ]);
        };
        repo.write(
            ".gitmodules",
            b"[submodule \"x\"]\n\tpath = sub\n\turl = ./nowhere\n",
        );
        gitlink("1111111111111111111111111111111111111111");
        repo.git(&["commit", "-q", "-m", "base"]);
        let base = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["config", "diff.noprefix", "true"]);
        repo.git(&["config", "submodule.x.ignore", "all"]);
        repo.git(&["config", "diff.ignoreSubmodules", "all"]);
        gitlink("2222222222222222222222222222222222222222");
        repo.write("file.txt", b"hello\n");
        repo.git(&["add", "file.txt"]);
        repo.git(&["commit", "-q", "-m", "head"]);
        let head = repo.git(&["rev-parse", "HEAD"]);
        let mut sink = Recorder::default();
        let counts = run(&repo, &base, &head, &VerifyConfig::default(), &mut sink).expect("diff");
        assert_eq!(counts.files, 2);
        let entries = sink.entries();
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["file.txt", "sub"]);
        assert_eq!(
            (entries[1].old_mode.as_str(), entries[1].new_mode.as_str()),
            ("160000", "160000")
        );
        assert_eq!(
            status_of(entries[1]),
            (Status::MetadataChanged, Some("submodule"))
        );
        assert_eq!(sink.added("file.txt"), b"hello\n");
    }

    #[cfg(unix)]
    #[test]
    fn mode_symlink_type_change_and_quoted_paths_are_typed() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let repo = Repo::new();
        let quoted = "tab\there \"q\" ü.txt";
        repo.write("exec.sh", b"echo hi\n");
        symlink("exec.sh", repo.path().join("link")).expect("symlink");
        let base = repo.commit("base");
        std::fs::set_permissions(
            repo.path().join("exec.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        std::fs::remove_file(repo.path().join("link")).expect("rm link");
        repo.write("link", b"plain\n");
        symlink("elsewhere", repo.path().join("new link")).expect("symlink");
        repo.write(quoted, b"quoted body\n");
        repo.write("empty", b"");
        let head = repo.commit("head");
        let mut sink = Recorder::default();
        let counts = run(&repo, &base, &head, &VerifyConfig::default(), &mut sink).expect("diff");
        assert_eq!(counts.files, 5);
        let raws = sink
            .events
            .iter()
            .filter(|e| matches!(e, Event::Raw(_)))
            .count();
        assert_eq!(raws, 5);
        let typed: Vec<_> = sink
            .entries()
            .iter()
            .map(|e| {
                (
                    e.path.clone(),
                    e.change_kind.clone(),
                    e.old_mode.clone(),
                    e.new_mode.clone(),
                    e.reason.clone(),
                )
            })
            .collect();
        let row = |p: &str, k: &str, o: &str, n: &str, r: Option<&str>| {
            (
                p.to_owned(),
                k.to_owned(),
                o.to_owned(),
                n.to_owned(),
                r.map(str::to_owned),
            )
        };
        assert_eq!(
            typed,
            [
                row("empty", "A", "000000", "100644", None),
                row("exec.sh", "M", "100644", "100755", Some("mode")),
                row("link", "T", "120000", "100644", Some("symlink")),
                row("new link", "A", "000000", "120000", Some("symlink")),
                row(quoted, "A", "000000", "100644", None),
            ]
        );
        assert_eq!(sink.added("link"), b"plain\n");
        assert_eq!(sink.added(quoted), b"quoted body\n");
    }

    #[test]
    fn invalid_or_unknown_revisions_are_unavailable() {
        let repo = Repo::new();
        repo.write("a.txt", b"a\n");
        let head = repo.commit("base");
        let unavailable = Err(VerifyAbort::Status(Status::DiffUnavailable));
        let missing = "0123456789abcdef0123456789abcdef01234567";
        let upper = head.to_ascii_uppercase();
        let cases = [
            (missing, head.as_str()),
            ("HEAD~1", head.as_str()),
            (head.as_str(), "--output=/tmp/x"),
            (upper.as_str(), head.as_str()),
        ];
        for (base, head) in cases {
            let mut sink = Recorder::default();
            assert_eq!(
                run(&repo, base, head, &VerifyConfig::default(), &mut sink),
                unavailable,
                "{base}..{head}"
            );
        }
        let before = SPAWNED_CHILDREN.with(std::cell::Cell::get);
        let mut sink = Recorder::default();
        assert_eq!(
            run(
                &repo,
                upper.as_str(),
                &head,
                &VerifyConfig::default(),
                &mut sink
            ),
            unavailable
        );
        assert_eq!(
            SPAWNED_CHILDREN.with(std::cell::Cell::get),
            before,
            "malformed revs never spawn"
        );
    }

    #[test]
    fn partial_clone_missing_blob_is_unavailable_without_lazy_fetch() {
        let source = Repo::new();
        source.write("a.txt", b"old\n");
        let base = source.commit("base");
        source.write("a.txt", b"old\nnew\n");
        let head = source.commit("head");
        source.git(&["config", "uploadpack.allowFilter", "true"]);
        let clone = Repo(TempHome::new().expect("clone dir"));
        let url = format!("file://{}", source.path().display());
        let clone_path = clone.path().to_str().expect("utf8 path");
        source.git(&[
            "clone",
            "-q",
            "--filter=blob:none",
            "--no-checkout",
            &url,
            clone_path,
        ]);
        let blob = clone.git(&["rev-parse", &format!("{head}:a.txt")]);
        let blob_present = || {
            Command::new("git")
                .arg("-C")
                .arg(clone.path())
                .args(["cat-file", "-e", &blob])
                .env("GIT_NO_LAZY_FETCH", "1")
                .status()
                .expect("cat-file")
                .success()
        };
        assert!(!blob_present(), "clone must start without the head blob");
        let before = SPAWNED_CHILDREN.with(std::cell::Cell::get);
        let mut sink = Recorder::default();
        let result = run(&clone, &base, &head, &VerifyConfig::default(), &mut sink);
        assert_eq!(result, Err(VerifyAbort::Status(Status::DiffUnavailable)));
        assert_eq!(SPAWNED_CHILDREN.with(std::cell::Cell::get) - before, 2);
        assert!(
            !blob_present(),
            "no lazy fetch may have filled the missing blob"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn address_space_limit_maps_by_stderr_evidence() {
        let repo = Repo::new();
        let base = repo.commit("base");
        repo.write("big.txt", numbered_lines(1_000_000).as_bytes());
        let head = repo.commit("big");
        let limited = |bytes: u64| VerifyConfig {
            child_as_limit_bytes: bytes,
            ..VerifyConfig::default()
        };
        // At 8 MiB the dynamic loader cannot map libc (exit 127, no ENOMEM text), so this is not memory evidence.
        let mut sink = Recorder::default();
        assert_eq!(
            run(&repo, &base, &head, &limited(8 << 20), &mut sink),
            Err(VerifyAbort::Status(Status::DiffUnavailable))
        );
        let mut sink = Recorder::default();
        assert_eq!(
            run(&repo, &base, &head, &limited(32 << 20), &mut sink),
            Err(VerifyAbort::Status(Status::DiffMemoryLimitExceeded))
        );
        let mut sink = Recorder::default();
        assert_eq!(
            run(&repo, &base, &head, &VerifyConfig::default(), &mut sink).map(|c| c.added),
            Ok(1_000_000)
        );
    }

    #[cfg(unix)]
    #[test]
    fn exit_classification_needs_memory_evidence() {
        use std::os::unix::process::ExitStatusExt;
        let ok = ExitStatus::from_raw(0);
        let fatal = ExitStatus::from_raw(128 << 8);
        let sigkill = ExitStatus::from_raw(9);
        assert_eq!(classify_exit(Ok(ok), b"Out of memory"), Ok(()));
        assert_eq!(
            classify_exit(Ok(fatal), b"fatal: Out of memory, malloc failed"),
            Err(Status::DiffMemoryLimitExceeded)
        );
        assert_eq!(
            classify_exit(Ok(fatal), b"fatal: mmap failed: Cannot allocate memory"),
            Err(Status::DiffMemoryLimitExceeded)
        );
        assert_eq!(
            classify_exit(Ok(fatal), b"fatal: bad revision"),
            Err(Status::DiffUnavailable)
        );
        assert_eq!(
            classify_exit(Ok(sigkill), b""),
            Err(Status::DiffUnavailable)
        );
        assert_eq!(
            classify_exit(Ok(sigkill), b"Out of memory"),
            Err(Status::DiffUnavailable)
        );
        assert_eq!(
            classify_exit(
                Ok(ExitStatus::from_raw(125 << 8)),
                b"Cannot allocate memory"
            ),
            Err(Status::DiffUnavailable)
        );
        assert_eq!(
            classify_exit(Err(io::Error::other("wait")), b"Out of memory"),
            Err(Status::DiffUnavailable)
        );
    }

    #[test]
    fn hex_named_files_never_stand_in_for_revisions() {
        let repo = Repo::new();
        let bogus_base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let bogus_head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let bogus_wide = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        repo.write(bogus_base, b"x\n");
        repo.write(bogus_head, b"y\n");
        repo.write(bogus_wide, b"z\n");
        let head = repo.commit("base");
        let blob = repo.git(&["rev-parse", &format!("{head}:{bogus_base}")]);
        let unavailable = Err(VerifyAbort::Status(Status::DiffUnavailable));
        let cases = [
            (bogus_base, bogus_head),
            (bogus_base, head.as_str()),
            (blob.as_str(), head.as_str()),
            (bogus_wide, bogus_wide),
        ];
        for (base, head) in cases {
            let mut sink = Recorder::default();
            assert_eq!(
                run(&repo, base, head, &VerifyConfig::default(), &mut sink),
                unavailable,
                "{base}..{head}"
            );
            assert!(sink.events.is_empty());
        }
    }

    #[test]
    fn committed_attributes_pinned_config_and_replace_refs_cannot_hide_additions() {
        let repo = Repo::new();
        repo.write("a.txt", b"old\n");
        let base = repo.commit("base");
        repo.write(".gitattributes", b"* binary\n");
        repo.write("a.txt", b"old\nSECRET=1\n");
        let head = repo.commit("head");
        repo.git(&["config", "core.bigFileThreshold", "1"]);
        repo.git(&["config", "diff.orderFile", ".gitattributes"]);
        repo.write("a.txt", b"innocent\n");
        let decoy = repo.commit("decoy");
        repo.git(&["replace", &head, &decoy]);
        let mut sink = Recorder::default();
        run(&repo, &base, &head, &VerifyConfig::default(), &mut sink).expect("diff");
        let entries = sink.entries();
        assert_eq!(
            entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            [".gitattributes", "a.txt"]
        );
        assert!(
            entries
                .iter()
                .all(|e| e.reason.as_deref() != Some("binary")),
            "{entries:?}"
        );
        assert_eq!(sink.added("a.txt"), b"SECRET=1\n");
    }

    fn section(path: &str, kind: &str) -> v1::VerificationEntry {
        v1::VerificationEntry {
            path: path.into(),
            change_kind: kind.into(),
            status: Some(Status::Passed as i32),
            ..Default::default()
        }
    }

    fn header<'a>(
        path: &'a str,
        kind: u8,
        modes: (Option<u32>, Option<u32>),
        oids: (&'a str, &'a str),
    ) -> parser::SectionHeader<'a> {
        parser::SectionHeader {
            src: path,
            dst: path,
            old_mode: modes.0,
            new_mode: modes.1,
            old_oid: oids.0,
            new_oid: oids.1,
            kind,
            binary: false,
            hunkless: false,
        }
    }

    fn pair_one(raw: &[u8], header: &parser::SectionHeader<'_>) -> Result<(), Status> {
        let mut sink = Recorder::default();
        let mut pairing = Pairing::new(raw, &mut sink, EMPTY_BLOB_SHA1);
        pairing.announce().expect("announce");
        pairing.on_header(header)
    }

    #[test]
    fn hunkless_sections_must_be_metadata_binary_empty_or_gitlink() {
        let one = "1111111111111111111111111111111111111111";
        let two = "2222222222222222222222222222222222222222";
        let zero = "0000000000000000000000000000000000000000";
        let hunkless = |mut h: parser::SectionHeader<'static>| {
            h.hunkless = true;
            h
        };
        let modified = format!(":100644 100644 {one} {two} M\0a\0");
        let truncated = hunkless(header("a", b'M', (None, None), ("1111111", "2222222")));
        assert_eq!(
            pair_one(modified.as_bytes(), &truncated),
            Err(Status::DiffUnavailable)
        );
        let binary = parser::SectionHeader {
            binary: true,
            ..truncated
        };
        assert_eq!(pair_one(modified.as_bytes(), &binary), Ok(()));
        let mode_only = format!(":100644 100755 {one} {one} M\0a\0");
        let mode_header = hunkless(header(
            "a",
            b'M',
            (Some(0o100644), Some(0o100755)),
            ("", ""),
        ));
        assert_eq!(pair_one(mode_only.as_bytes(), &mode_header), Ok(()));
        let empty_add = format!(":000000 100644 {zero} {EMPTY_BLOB_SHA1} A\0a\0");
        let empty_header = hunkless(header(
            "a",
            b'A',
            (Some(0), Some(0o100644)),
            ("0000000", "e69de29"),
        ));
        assert_eq!(pair_one(empty_add.as_bytes(), &empty_header), Ok(()));
        let full_add = format!(":000000 100644 {zero} {two} A\0a\0");
        let full_header = hunkless(header(
            "a",
            b'A',
            (Some(0), Some(0o100644)),
            ("0000000", "2222222"),
        ));
        assert_eq!(
            pair_one(full_add.as_bytes(), &full_header),
            Err(Status::DiffUnavailable)
        );
        let gitlink = format!(":160000 160000 {one} {two} M\0a\0");
        assert_eq!(pair_one(gitlink.as_bytes(), &truncated), Ok(()));
    }

    #[test]
    fn type_change_merge_prefers_binary_on_ties() {
        let raw = b":100644 120000 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 T\0t\0";
        let mut sink = Recorder::default();
        let mut pairing = Pairing::new(&raw[..], &mut sink, EMPTY_BLOB_SHA1);
        pairing.announce().expect("announce");
        let delete = parser::SectionHeader {
            binary: true,
            hunkless: true,
            ..header("t", b'D', (Some(0o100644), Some(0)), ("1111111", "0000000"))
        };
        pairing.on_header(&delete).expect("delete");
        let mut first = section("t", "D");
        first.set_status(Status::MetadataChanged);
        first.reason = Some("binary".into());
        pairing.on_section("t", first).expect("delete half");
        pairing
            .on_header(&header(
                "t",
                b'A',
                (Some(0), Some(0o120000)),
                ("0000000", "2222222"),
            ))
            .expect("add");
        let mut second = section("t", "A");
        second.set_status(Status::MetadataChanged);
        second.reason = Some("symlink".into());
        pairing.on_section("t", second).expect("add half");
        assert_eq!(
            status_of(sink.entries()[0]),
            (Status::MetadataChanged, Some("binary"))
        );
    }

    const PAIRING_RAW: &[u8] = b":100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 M\0a\0\
:120000 100644 3333333333333333333333333333333333333333 4444444444444444444444444444444444444444 T\0t\0";

    fn fresh(sink: &mut Recorder) -> Pairing<'_, &'static [u8]> {
        let mut pairing = Pairing::new(PAIRING_RAW, sink, EMPTY_BLOB_SHA1);
        pairing.announce().expect("announce");
        pairing
    }

    #[test]
    fn raw_stream_parses_records_and_rejects_garbage() {
        let stream = b":100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 R087\0old name\0new\tname\0\
:000000 120000 0000000000000000000000000000000000000000 3333333333333333333333333333333333333333 A\0l\0";
        let mut raw = RawStream::new(&stream[..]);
        let first = raw.next_record().expect("first").expect("some");
        assert_eq!(
            (first.entry.status, first.entry.similarity),
            (b'R', Some(87))
        );
        assert_eq!(
            (first.entry.src_path.as_str(), first.entry.dst_path.as_str()),
            ("old name", "new\tname")
        );
        assert_eq!(first.dst_oid, "2222222222222222222222222222222222222222");
        let second = raw.next_record().expect("second").expect("some");
        assert_eq!(
            (
                second.entry.src_mode,
                second.entry.dst_mode,
                second.entry.dst_path.as_str()
            ),
            (0, 0o120000, "l")
        );
        assert_eq!(raw.next_record(), Ok(None));
        let full = "1111111111111111111111111111111111111111";
        for garbage in [
            format!(":100644 100644 {full} {full} M\0"),
            format!(":100644 100644 {full} {full} U\0p\0"),
            format!(":100644 100644 abc1234 {full} M\0p\0"),
            "x\0p\0".to_owned(),
            format!(":100644 100644 {full} {full} M\0p"),
        ] {
            assert_eq!(
                RawStream::new(garbage.as_bytes()).next_record(),
                Err(Status::DiffUnavailable),
                "{garbage:?}"
            );
        }
    }

    #[test]
    fn pairing_validates_headers_before_forwarding_bytes() {
        let modified = header("a", b'M', (None, None), ("1111111", "2222222"));
        let rejected = [
            header("b", b'M', (None, None), ("1111111", "2222222")),
            header("a", b'A', (None, None), ("1111111", "2222222")),
            header("a", b'M', (Some(0o100755), None), ("1111111", "2222222")),
            header("a", b'M', (None, None), ("", "")),
            header("a", b'M', (None, None), ("2222222", "2222222")),
        ];
        for bad in rejected {
            let mut sink = Recorder::default();
            assert_eq!(
                fresh(&mut sink).on_header(&bad),
                Err(Status::DiffUnavailable),
                "{bad:?}"
            );
        }

        let mut sink = Recorder::default();
        let mut pairing = fresh(&mut sink);
        pairing.on_added("a", b"early\n");
        pairing.on_header(&modified).expect("header");
        assert_eq!(
            pairing.on_section("a", section("a", "M")),
            Err(Status::DiffUnavailable)
        );
        assert!(sink.added("a").is_empty());

        let mut sink = Recorder::default();
        let mut pairing = fresh(&mut sink);
        pairing.on_header(&modified).expect("a header");
        pairing.on_added("a", b"x\n");
        pairing.on_section("a", section("a", "M")).expect("a");
        pairing
            .on_header(&header(
                "t",
                b'D',
                (Some(0o120000), Some(0)),
                ("3333333", "0000000"),
            ))
            .expect("t delete");
        pairing
            .on_section("t", section("t", "D"))
            .expect("t delete half");
        assert_eq!(pairing.finish(), Err(Status::DiffUnavailable));
        pairing
            .on_header(&header(
                "t",
                b'A',
                (Some(0), Some(0o100644)),
                ("0000000", "4444444"),
            ))
            .expect("t add");
        pairing.on_added("t", b"plain\n");
        pairing
            .on_section("t", section("t", "A"))
            .expect("t add half");
        assert_eq!(pairing.finish(), Ok(2));
        assert_eq!(pairing.on_header(&modified), Err(Status::DiffUnavailable));
        let typed: Vec<_> = sink
            .entries()
            .iter()
            .map(|e| (e.change_kind.clone(), e.reason.clone()))
            .collect();
        assert_eq!(
            typed,
            [
                ("M".to_owned(), None),
                ("T".to_owned(), Some("symlink".to_owned()))
            ]
        );
        assert_eq!(
            (sink.added("a"), sink.added("t")),
            (b"x\n".to_vec(), b"plain\n".to_vec())
        );

        let mut sink = Recorder::default();
        let mut pairing = fresh(&mut sink);
        pairing.on_header(&modified).expect("a header");
        pairing.on_section("a", section("a", "M")).expect("a");
        pairing
            .on_header(&header(
                "t",
                b'D',
                (Some(0o120000), Some(0)),
                ("3333333", "0000000"),
            ))
            .expect("t delete");
        pairing
            .on_section("t", section("t", "D"))
            .expect("t delete half");
        assert_eq!(
            pairing.on_header(&header("t", b'M', (None, None), ("3333333", "4444444"))),
            Err(Status::DiffUnavailable)
        );
    }

    #[test]
    fn gitlink_to_symlink_type_change_is_a_submodule() {
        let raw = b":160000 120000 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 T\0s\0";
        let mut sink = Recorder::default();
        let mut pairing = Pairing::new(&raw[..], &mut sink, EMPTY_BLOB_SHA1);
        pairing.announce().expect("announce");
        pairing
            .on_header(&header(
                "s",
                b'D',
                (Some(0o160000), Some(0)),
                ("1111111", "0000000"),
            ))
            .expect("delete");
        let mut first = section("s", "D");
        first.set_status(Status::MetadataChanged);
        first.reason = Some("submodule".into());
        pairing.on_section("s", first).expect("delete half");
        pairing
            .on_header(&header(
                "s",
                b'A',
                (Some(0), Some(0o120000)),
                ("0000000", "2222222"),
            ))
            .expect("add");
        let mut second = section("s", "A");
        second.set_status(Status::MetadataChanged);
        second.reason = Some("symlink".into());
        pairing.on_section("s", second).expect("add half");
        assert_eq!(pairing.finish(), Ok(1));
        let entries = sink.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (
                entries[0].old_mode.as_str(),
                entries[0].new_mode.as_str(),
                entries[0].change_kind.as_str()
            ),
            ("160000", "120000", "T")
        );
        assert_eq!(
            status_of(entries[0]),
            (Status::MetadataChanged, Some("submodule"))
        );
    }
}
