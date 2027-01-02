// SPDX-License-Identifier: AGPL-3.0-only

//! Bounded JSONL file reading, shared by Claude Code and Codex readers.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Take};
use std::path::PathBuf;

use serde_json::Value;

use crate::dir::Dir;

/// Maximum bytes read from the start of a session file when scanning for metadata.
pub const MAX_HEAD_BYTES: u64 = 64 * 1024;

/// How a line ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    Whole,
    /// The bytes ended without a line break: the last line of a file, or one that a limit cut.
    Open,
    /// It had more bytes than allowed and was passed over.
    TooLong,
}

/// An opened session file whose reads stop at the length seen when it was opened.
pub struct SessionFile {
    file: File,
    len: u64,
}

impl SessionFile {
    pub fn open(dir: &Dir, path: &str) -> io::Result<Self> {
        let file = dir.file(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Disables kernel read-ahead where supported so short head reads do not pull whole files.
    pub fn expect_short_reads(&self) {
        #[cfg(target_os = "linux")]
        if let Err(error) = rustix::fs::fadvise(&self.file, 0, None, rustix::fs::Advice::Random) {
            tracing::debug!(reason = "session_read_advice_failed", %error);
        }
    }

    /// Reads at most the first `max_bytes` of the file.
    pub fn head(&mut self, max_bytes: u64) -> io::Result<BufReader<Take<&File>>> {
        Ok(BufReader::new(self.read_from(0, max_bytes)?))
    }

    /// Reads whole lines in the last `max_bytes`, returning whether earlier bytes were skipped; a line that begins with these bytes counts as cut.
    pub fn tail(&mut self, max_bytes: u64) -> io::Result<(BufReader<Take<&File>>, bool)> {
        let start = self.len.saturating_sub(max_bytes);
        let mut reader = BufReader::new(self.read_from(start, max_bytes)?);
        if start > 0 {
            let mut discard = Vec::new();
            read_bounded_line(&mut reader, &mut discard, 0)?;
        }
        Ok((reader, start > 0))
    }

    fn read_from(&self, start: u64, max_bytes: u64) -> io::Result<Take<&File>> {
        let mut file = &self.file;
        file.seek(SeekFrom::Start(start))?;
        Ok(file.take(max_bytes.min(self.len.saturating_sub(start))))
    }
}

/// Reads one line into `buf`, without its line break; `None` at the end.
pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<Option<Line>> {
    buf.clear();
    let mut oversized = false;
    let mut saw_any = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            let line = if oversized { Line::TooLong } else { Line::Open };
            return Ok(saw_any.then_some(line));
        }
        saw_any = true;
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            if !oversized {
                if buf.len() + nl > max_bytes {
                    oversized = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(&available[..nl]);
                }
            }
            reader.consume(nl + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Some(if oversized {
                Line::TooLong
            } else {
                Line::Whole
            }));
        }
        let len = available.len();
        if !oversized {
            if buf.len() + len > max_bytes {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(available);
            }
        }
        reader.consume(len);
    }
}

/// What `select` takes from the first record it knows in the head of a file; a record that the limit cut is no record.
pub(crate) fn find_in_head<T>(
    dir: &Dir,
    name: &str,
    select: impl Fn(&Value) -> Option<T>,
) -> io::Result<Option<T>> {
    let mut file = SessionFile::open(dir, name)?;
    file.expect_short_reads();
    let is_all = file.len() <= MAX_HEAD_BYTES;
    let mut head = file.head(MAX_HEAD_BYTES)?;
    let mut buf = Vec::new();
    while let Some(line) = read_bounded_line(&mut head, &mut buf, MAX_HEAD_BYTES as usize)? {
        if (line == Line::Whole || line == Line::Open && is_all)
            && let Ok(record) = serde_json::from_slice(&buf)
            && let Some(found) = select(&record)
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// A folder in the source's own spelling, unless it is blank.
pub(crate) fn folder_path(text: &str) -> Option<PathBuf> {
    (!text.trim().is_empty()).then(|| text.into())
}

/// The `cwd` of a record.
pub(crate) fn cwd_of(record: &Value) -> Option<PathBuf> {
    record.get("cwd")?.as_str().and_then(folder_path)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::path::Path;

    use akort_import_format::{Folder, Found, Limits, Millis, ReadError, Reader, ThreadKey};
    use akort_redact::BearerPrefixes;

    use super::*;
    use crate::tests::TempDir;

    /// Gives a file its time in milliseconds since 1970.
    pub(crate) fn set_time(path: &Path, ms: u64) {
        let file = fs::File::options().write(true).open(path).expect("open");
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms);
        file.set_modified(time).expect("time");
    }

    /// What the kernel gave this thread in all its reads so far, without those of this function.
    #[cfg(target_os = "linux")]
    pub(crate) fn bytes_read() -> u64 {
        use std::cell::Cell;

        thread_local! {
            static OWN: Cell<u64> = const { Cell::new(0) };
        }
        let text = fs::read_to_string("/proc/thread-self/io").expect("the kernel counts reads");
        let count = text.lines().find_map(|line| line.strip_prefix("rchar: "));
        let count: u64 = count.expect("rchar").parse().expect("number");
        let others = count - OWN.get();
        OWN.set(OWN.get() + text.len() as u64);
        others
    }

    /// For a reader whose chats come in a later step.
    pub(crate) fn assert_lists_only_folders(reader: &dyn Reader) {
        let prefixes = BearerPrefixes::new(["akort-agent:", "akort-bridge:"]);
        let key = ThreadKey::new(reader.id(), "place", "id", prefixes).expect("key");
        assert_eq!(reader.threads(&[]), Err(ReadError::Unsupported));
        assert_eq!(reader.title(&key), Err(ReadError::Unsupported));
        let read = reader.read(&key, &Limits::default());
        assert_eq!(read, Err(ReadError::Unsupported));
    }

    /// What was left out, by reason.
    pub(crate) fn skipped(found: &Found<Folder>) -> Vec<(&'static str, Option<u32>)> {
        let mut all: Vec<_> = found.skipped.iter().map(|s| (s.reason, s.count)).collect();
        all.sort_unstable();
        all
    }

    pub(crate) fn folder(path: &str, last_used: impl Into<Option<Millis>>) -> Folder {
        Folder {
            path: path.into(),
            last_used: last_used.into(),
        }
    }

    #[test]
    fn bounded_line_reads_crlf_and_drains_oversized_lines() {
        let input = b"first\r\n0123456789abcdef\nlast";
        let mut reader = Cursor::new(&input[..]);
        let mut buf = Vec::new();

        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 8).unwrap(),
            Some(Line::Whole)
        );
        assert_eq!(buf, b"first");
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 8).unwrap(),
            Some(Line::TooLong)
        );
        assert!(buf.is_empty());
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 8).unwrap(),
            Some(Line::Open)
        );
        assert_eq!(buf, b"last");
        assert_eq!(read_bounded_line(&mut reader, &mut buf, 8).unwrap(), None);
    }

    #[test]
    fn head_and_tail_bound_reads_and_drop_partial_first_tail_line() {
        let tmp = TempDir::new("jsonl");
        tmp.write("s.jsonl", "line-one\nline-two\nline-three\n");
        let dir = Dir::open(tmp.path()).expect("open dir");
        let mut file = SessionFile::open(&dir, "s.jsonl").expect("open session");
        assert_eq!(file.len(), 29);

        let mut head = file.head(12).expect("head");
        let mut bytes = Vec::new();
        head.read_to_end(&mut bytes).expect("read head");
        assert_eq!(bytes, b"line-one\nlin");

        let (mut tail, cut) = file.tail(15).expect("tail");
        assert!(cut);
        let mut buf = Vec::new();
        assert_eq!(
            read_bounded_line(&mut tail, &mut buf, 64).unwrap(),
            Some(Line::Whole)
        );
        assert_eq!(buf, b"line-three");
        assert_eq!(read_bounded_line(&mut tail, &mut buf, 64).unwrap(), None);

        // `line-three` begins with these bytes, which cannot tell that it does.
        let (mut tail, cut) = file.tail(11).expect("tail");
        assert!(cut);
        assert_eq!(read_bounded_line(&mut tail, &mut buf, 64).unwrap(), None);

        let (mut whole, cut) = file.tail(100).expect("whole tail");
        assert!(!cut);
        assert_eq!(
            read_bounded_line(&mut whole, &mut buf, 64).unwrap(),
            Some(Line::Whole)
        );
        assert_eq!(buf, b"line-one");
    }

    #[test]
    fn a_record_that_the_head_cuts_is_refused_and_the_last_open_one_is_taken() {
        let tmp = TempDir::new("head");
        let record = r#"{"cwd":" /kept spelling "}"#;
        let fill = "x".repeat(MAX_HEAD_BYTES as usize - record.len() - 1);
        let nested = "[".repeat(10_000);
        let mut variants = 0;
        for (name, text, expected) in [
            ("open end", record.to_owned(), Some(" /kept spelling ")),
            (
                "open end, head exactly full",
                format!("{fill}\n{record}"),
                Some(" /kept spelling "),
            ),
            (
                "cut behind a whole looking record",
                format!("{fill}\n{record},\"more\":1}}\n"),
                None,
            ),
            (
                "broken, then good",
                format!("{nested}\n\r\n{record}\r\n"),
                Some(" /kept spelling "),
            ),
            ("blank", "{\"cwd\":\"  \"}\n".to_owned(), None),
            (
                "behind the head",
                format!("{fill}xxxxxxxxx\n{record}\n{record}\n"),
                None,
            ),
        ] {
            tmp.write("s.jsonl", &text);
            let dir = Dir::open(tmp.path()).expect("dir");
            let found = find_in_head(&dir, "s.jsonl", cwd_of).expect("read");
            assert_eq!(found, expected.map(PathBuf::from), "{name}");
            variants += 1;
        }
        assert_eq!(variants, 6);
        println!("variants: {variants}");
    }
}
