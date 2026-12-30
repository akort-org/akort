//! Safe daemon binary extraction from tar.gz, zip, or bare native executables.

use std::io::{Read, Write};
use std::path::Path;

use super::{
    DAEMON_BINARY_NAME, MAX_ARCHIVE_TEXT_BYTES, MAX_DAEMON_BINARY_BYTES,
    MAX_DECOMPRESSED_ARCHIVE_BYTES, MAX_ZIP_CENTRAL_DIRECTORY_BYTES,
};
use crate::error::DaemonError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactKind {
    TarGz,
    Zip,
    Executable,
}

fn classify_artifact(magic: &[u8]) -> Option<ArtifactKind> {
    if magic.starts_with(&[0x1f, 0x8b]) {
        return Some(ArtifactKind::TarGz);
    }
    if magic.starts_with(&[0x50, 0x4b, 0x03, 0x04]) {
        return Some(ArtifactKind::Zip);
    }
    const NATIVE: [&[u8]; 9] = [
        b"\x7fELF",
        &[0xfe, 0xed, 0xfa, 0xce],
        &[0xfe, 0xed, 0xfa, 0xcf],
        &[0xce, 0xfa, 0xed, 0xfe],
        &[0xcf, 0xfa, 0xed, 0xfe],
        &[0xca, 0xfe, 0xba, 0xbe],
        &[0xbe, 0xba, 0xfe, 0xca],
        b"MZ",
        b"#!",
    ];
    NATIVE
        .iter()
        .any(|native| magic.starts_with(native))
        .then_some(ArtifactKind::Executable)
}

fn read_magic(path: &Path) -> Result<Vec<u8>, DaemonError> {
    let mut magic = Vec::with_capacity(4);
    std::fs::File::open(path)?.take(4).read_to_end(&mut magic)?;
    Ok(magic)
}

fn reject(reason: impl Into<String>) -> DaemonError {
    DaemonError::QuarantineRejected(reason.into())
}

/// Writes the one daemon binary of a release archive (or a bare native executable) to a fresh private `dest`.
///
/// Fails closed on anything else: no archive is ever installed as the binary, and only one safe regular member is read.
pub fn extract_daemon_binary(artifact: &Path, dest: &Path) -> Result<(), DaemonError> {
    let written = (|| -> Result<(), DaemonError> {
        let mut out = create_private_new(dest)?;
        match classify_artifact(&read_magic(artifact)?) {
            Some(ArtifactKind::TarGz) => extract_from_tar_gz(artifact, &mut out)?,
            Some(ArtifactKind::Zip) => extract_from_zip(artifact, &mut out)?,
            Some(ArtifactKind::Executable) => {
                let mut sink = BoundedSink::new(&mut out, MAX_DAEMON_BINARY_BYTES);
                std::io::copy(&mut std::fs::File::open(artifact)?, &mut sink)?;
            }
            None => {
                return Err(reject(
                    "staged artifact is neither a release archive nor a native executable",
                ));
            }
        }
        drop(out);
        finish_extracted_binary(dest)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    written
}

fn create_private_new(path: &Path) -> Result<std::fs::File, DaemonError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    Ok(opts.open(path)?)
}

fn finish_extracted_binary(path: &Path) -> Result<(), DaemonError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    if file.metadata()?.len() == 0 {
        return Err(reject("the extracted daemon binary is empty"));
    }
    if classify_artifact(&read_magic(path)?) != Some(ArtifactKind::Executable) {
        return Err(reject(
            "the extracted daemon binary is not a native executable",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    file.sync_all()?;
    Ok(())
}

/// A writer that fails once more than `limit` bytes arrive and tracks their CRC-32.
struct BoundedSink<'a> {
    out: &'a mut std::fs::File,
    limit: u64,
    written: u64,
    crc: u32,
}

impl<'a> BoundedSink<'a> {
    fn new(out: &'a mut std::fs::File, limit: u64) -> Self {
        Self {
            out,
            limit,
            written: 0,
            crc: 0,
        }
    }
}

impl Write for BoundedSink<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.written + buf.len() as u64 > self.limit {
            return Err(std::io::Error::other(
                "the daemon binary exceeds its size bound",
            ));
        }
        let n = self.out.write(buf)?;
        self.crc = crc32_update(self.crc, &buf[..n]);
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC32_TABLE: [u32; 256] = crc32_table();

pub(super) fn crc32_update(crc: u32, bytes: &[u8]) -> u32 {
    let mut c = !crc;
    for byte in bytes {
        c = CRC32_TABLE[((c ^ u32::from(*byte)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// Validates an archive member path and returns its basename; absolute, drive, `..`, empty or odd components fail closed.
fn safe_member_basename(name: &str) -> Result<&str, DaemonError> {
    let trimmed = name.strip_suffix('/').unwrap_or(name);
    let unsafe_path = trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.contains('\0')
        || trimmed
            .split('/')
            .any(|part| part.is_empty() || part == "..");
    if unsafe_path {
        return Err(reject(format!("archive member path {name:?} is unsafe")));
    }
    Ok(trimmed.rsplit('/').next().unwrap_or(trimmed))
}

/// Streams `gzip -dc` into an in-process tar reader that copies only the daemon member.
fn extract_from_tar_gz(artifact: &Path, out: &mut std::fs::File) -> Result<(), DaemonError> {
    let mut child = std::process::Command::new("gzip")
        .arg("-dc")
        .arg("--")
        .arg(artifact)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| {
            reject(format!(
                "cannot run gzip to read the release archive: {error}"
            ))
        })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| reject("gzip produced no output stream"))?;
    let parsed = copy_tar_member(
        std::io::BufReader::new(stdout).take(MAX_DECOMPRESSED_ARCHIVE_BYTES),
        out,
    );
    if parsed.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    parsed?;
    if !status.success() {
        return Err(reject(format!(
            "gzip could not decompress the release archive ({status})"
        )));
    }
    Ok(())
}

fn read_tar_block(tar: &mut impl Read, block: &mut [u8; 512]) -> Result<bool, DaemonError> {
    let mut filled = 0;
    while filled < block.len() {
        let n = tar.read(&mut block[filled..])?;
        if n == 0 {
            return if filled == 0 {
                Ok(false)
            } else {
                Err(reject("the release archive ends inside a tar header"))
            };
        }
        filled += n;
    }
    Ok(true)
}

pub(super) fn tar_padding(size: u64) -> u64 {
    (512 - size % 512) % 512
}

fn skip_tar_bytes(tar: &mut impl Read, count: u64) -> Result<(), DaemonError> {
    let skipped = std::io::copy(&mut tar.take(count), &mut std::io::sink())?;
    if skipped != count {
        return Err(reject("the release archive is truncated"));
    }
    Ok(())
}

fn read_tar_text(tar: &mut impl Read, size: u64) -> Result<Vec<u8>, DaemonError> {
    if size > MAX_ARCHIVE_TEXT_BYTES {
        return Err(reject("a tar metadata record exceeds its size bound"));
    }
    let mut text = Vec::new();
    tar.take(size).read_to_end(&mut text)?;
    if text.len() as u64 != size {
        return Err(reject("the release archive is truncated"));
    }
    skip_tar_bytes(tar, tar_padding(size))?;
    Ok(text)
}

fn parse_tar_number(field: &[u8]) -> Result<u64, DaemonError> {
    if field.first().is_some_and(|byte| byte & 0x80 != 0) {
        let mut value: u64 = u64::from(field[0] & 0x7f);
        for byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|value| value.checked_add(u64::from(*byte)))
                .ok_or_else(|| reject("a tar size field overflows"))?;
        }
        return Ok(value);
    }
    let text = std::str::from_utf8(field)
        .map_err(|_| reject("a tar numeric field is not ASCII"))?
        .trim_matches(|c: char| c == '\0' || c == ' ');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| reject("a tar numeric field is not octal"))
}

fn verify_tar_checksum(block: &[u8; 512]) -> Result<(), DaemonError> {
    let recorded = parse_tar_number(&block[148..156])?;
    let unsigned: u64 = block
        .iter()
        .enumerate()
        .map(|(i, byte)| u64::from(if (148..156).contains(&i) { b' ' } else { *byte }))
        .sum();
    let signed: i64 = block
        .iter()
        .enumerate()
        .map(|(i, byte)| {
            i64::from(if (148..156).contains(&i) {
                b' ' as i8
            } else {
                *byte as i8
            })
        })
        .sum();
    if recorded != unsigned && i64::try_from(recorded).ok() != Some(signed) {
        return Err(reject("a tar header fails its checksum"));
    }
    Ok(())
}

fn tar_field_text(field: &[u8]) -> Result<String, DaemonError> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    String::from_utf8(field[..end].to_vec()).map_err(|_| reject("a tar member name is not UTF-8"))
}

fn ustar_name(block: &[u8; 512]) -> Result<String, DaemonError> {
    let name = tar_field_text(&block[0..100])?;
    if &block[257..262] == b"ustar" {
        let prefix = tar_field_text(&block[345..500])?;
        if !prefix.is_empty() {
            return Ok(format!("{prefix}/{name}"));
        }
    }
    Ok(name)
}

fn pax_path(records: &[u8]) -> Result<Option<String>, DaemonError> {
    let mut rest = records;
    let mut path = None;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|byte| *byte == b' ')
            .ok_or_else(|| reject("a pax record has no length"))?;
        let len: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|text| text.parse().ok())
            .filter(|len| *len > space + 1 && *len <= rest.len())
            .ok_or_else(|| reject("a pax record length is invalid"))?;
        let record = &rest[space + 1..len];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(value) = record.strip_prefix(b"path=") {
            path = Some(
                String::from_utf8(value.to_vec()).map_err(|_| reject("a pax path is not UTF-8"))?,
            );
        }
        rest = &rest[len..];
    }
    Ok(path)
}

/// Walks every tar header, rejecting unsafe paths, and copies the single regular daemon member into `out`.
fn copy_tar_member(mut tar: impl Read, out: &mut std::fs::File) -> Result<(), DaemonError> {
    let mut block = [0u8; 512];
    let mut long_name: Option<String> = None;
    let mut found = false;
    loop {
        if !read_tar_block(&mut tar, &mut block)? {
            return Err(reject("the release archive has no end-of-archive marker"));
        }
        if block.iter().all(|byte| *byte == 0) {
            std::io::copy(&mut tar, &mut std::io::sink())?;
            break;
        }
        verify_tar_checksum(&block)?;
        let size = parse_tar_number(&block[124..136])?;
        let typeflag = block[156];
        match typeflag {
            b'L' => {
                long_name = Some(tar_field_text(&read_tar_text(&mut tar, size)?)?);
                continue;
            }
            b'x' => {
                if let Some(path) = pax_path(&read_tar_text(&mut tar, size)?)? {
                    long_name = Some(path);
                }
                continue;
            }
            b'g' | b'K' => {
                skip_tar_bytes(&mut tar, size + tar_padding(size))?;
                continue;
            }
            _ => {}
        }
        let name = match long_name.take() {
            Some(name) => name,
            None => ustar_name(&block)?,
        };
        if safe_member_basename(&name)? != DAEMON_BINARY_NAME {
            skip_tar_bytes(&mut tar, size + tar_padding(size))?;
            continue;
        }
        if typeflag != b'0' && typeflag != 0 {
            return Err(reject(format!(
                "release archive member {name:?} is not a regular file"
            )));
        }
        if found {
            return Err(reject(format!(
                "the release archive carries more than one {DAEMON_BINARY_NAME}"
            )));
        }
        if size > MAX_DAEMON_BINARY_BYTES {
            return Err(reject("the daemon binary exceeds its size bound"));
        }
        let mut sink = BoundedSink::new(out, MAX_DAEMON_BINARY_BYTES);
        if std::io::copy(&mut (&mut tar).take(size), &mut sink)? != size {
            return Err(reject("the release archive is truncated"));
        }
        skip_tar_bytes(&mut tar, tar_padding(size))?;
        found = true;
    }
    if !found {
        return Err(reject(format!(
            "the release archive has no {DAEMON_BINARY_NAME}"
        )));
    }
    Ok(())
}

fn le16(bytes: &[u8], at: usize) -> u64 {
    u64::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

fn le32(bytes: &[u8], at: usize) -> u64 {
    u64::from(u32::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
    ]))
}

struct ZipMember {
    name: String,
    method: u64,
    crc32: u32,
    compressed: u64,
    uncompressed: u64,
    local_offset: u64,
}

fn read_exact_at(file: &mut std::fs::File, offset: u64, len: u64) -> Result<Vec<u8>, DaemonError> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.take(len).read_to_end(&mut buf)?;
    if buf.len() as u64 != len {
        return Err(reject("the release archive is truncated"));
    }
    Ok(buf)
}

/// Reads the central directory and returns the single safe regular daemon member.
fn find_zip_member(file: &mut std::fs::File) -> Result<ZipMember, DaemonError> {
    let len = file.metadata()?.len();
    let tail_len = len.min(22 + 65_535);
    let tail = read_exact_at(file, len - tail_len, tail_len)?;
    let eocd = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|at| tail[*at..].starts_with(b"PK\x05\x06"))
        .ok_or_else(|| reject("the release zip has no end of central directory"))?;
    let record = &tail[eocd..];
    if eocd + 22 + le16(record, 20) as usize != tail.len() {
        return Err(reject("the release zip has trailing data"));
    }
    let (disk, cd_disk, disk_entries, entries) = (
        le16(record, 4),
        le16(record, 6),
        le16(record, 8),
        le16(record, 10),
    );
    let (cd_size, cd_offset) = (le32(record, 12), le32(record, 16));
    if disk != 0 || cd_disk != 0 || disk_entries != entries {
        return Err(reject("multi-disk release zips are not supported"));
    }
    if entries == 0xffff || cd_size == 0xffff_ffff || cd_offset == 0xffff_ffff {
        return Err(reject("zip64 release archives are not supported"));
    }
    if cd_size > MAX_ZIP_CENTRAL_DIRECTORY_BYTES || cd_offset + cd_size > len {
        return Err(reject("the release zip central directory is out of bounds"));
    }
    let cd = read_exact_at(file, cd_offset, cd_size)?;
    let mut at = 0usize;
    let mut found: Option<ZipMember> = None;
    for _ in 0..entries {
        if at + 46 > cd.len() || !cd[at..].starts_with(b"PK\x01\x02") {
            return Err(reject("the release zip central directory is corrupt"));
        }
        let entry = &cd[at..];
        let made_by_host = le16(entry, 4) >> 8;
        let flags = le16(entry, 8);
        let method = le16(entry, 10);
        let name_len = le16(entry, 28) as usize;
        let extra_len = le16(entry, 30) as usize;
        let comment_len = le16(entry, 32) as usize;
        let external = le32(entry, 38);
        let end = 46 + name_len + extra_len + comment_len;
        if at + end > cd.len() {
            return Err(reject("the release zip central directory is corrupt"));
        }
        let name = std::str::from_utf8(&entry[46..46 + name_len])
            .map_err(|_| reject("a release zip member name is not UTF-8"))?
            .to_owned();
        at += end;
        if safe_member_basename(&name)? != DAEMON_BINARY_NAME {
            continue;
        }
        let unix_mode = (made_by_host == 3).then_some((external >> 16) & 0o170_000);
        let is_regular = !name.ends_with('/')
            && unix_mode.is_none_or(|mode| mode == 0 || mode == 0o100_000)
            && external & 0x10 == 0
            && external & 0x400 == 0;
        if !is_regular {
            return Err(reject(format!(
                "release zip member {name:?} is not a regular file"
            )));
        }
        if flags & 1 != 0 || (method != 0 && method != 8) {
            return Err(reject(format!(
                "release zip member {name:?} is encrypted or uses an unsupported method"
            )));
        }
        if found.is_some() {
            return Err(reject(format!(
                "the release zip carries more than one {DAEMON_BINARY_NAME}"
            )));
        }
        let uncompressed = le32(entry, 24);
        if uncompressed > MAX_DAEMON_BINARY_BYTES {
            return Err(reject("the daemon binary exceeds its size bound"));
        }
        found = Some(ZipMember {
            name,
            method,
            crc32: le32(entry, 16) as u32,
            compressed: le32(entry, 20),
            uncompressed,
            local_offset: le32(entry, 42),
        });
    }
    found.ok_or_else(|| reject(format!("the release zip has no {DAEMON_BINARY_NAME}")))
}

/// Copies a stored daemon member directly; inflates a deflated one with the platform unzipper and checks its CRC.
fn extract_from_zip(artifact: &Path, out: &mut std::fs::File) -> Result<(), DaemonError> {
    let mut file = std::fs::File::open(artifact)?;
    let member = find_zip_member(&mut file)?;
    let mut sink = BoundedSink::new(out, member.uncompressed);
    if member.method == 0 {
        let local = read_exact_at(&mut file, member.local_offset, 30)?;
        if !local.starts_with(b"PK\x03\x04") || member.compressed != member.uncompressed {
            return Err(reject("the release zip local header is corrupt"));
        }
        let data = member.local_offset + 30 + le16(&local, 26) + le16(&local, 28);
        let mut source = std::fs::File::open(artifact)?;
        std::io::Seek::seek(&mut source, std::io::SeekFrom::Start(data))?;
        std::io::copy(&mut source.take(member.uncompressed), &mut sink)?;
    } else {
        inflate_zip_member(artifact, &member.name, &mut sink)?;
    }
    if sink.written != member.uncompressed || sink.crc != member.crc32 {
        return Err(reject(
            "the extracted daemon binary does not match its zip size and CRC-32",
        ));
    }
    Ok(())
}

fn inflate_zip_member(
    artifact: &Path,
    member: &str,
    sink: &mut BoundedSink<'_>,
) -> Result<(), DaemonError> {
    // Tools read the member as a pattern, so only plain path characters may reach them.
    let plain = member
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
        && !member.split('/').any(|part| part.starts_with('-'));
    if !plain {
        return Err(reject(format!(
            "release zip member {member:?} has characters the unzipper cannot match literally"
        )));
    }
    #[cfg(windows)]
    let mut command = {
        let mut command = std::process::Command::new("tar");
        command.arg("-xOf").arg(artifact).arg(member);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = std::process::Command::new("unzip");
        command.arg("-p").arg(artifact).arg(member);
        command
    };
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| reject(format!("cannot run the unzipper: {error}")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| reject("the unzipper produced no output stream"))?;
    let copied = std::io::copy(&mut stdout, sink);
    if copied.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    copied?;
    if !status.success() {
        return Err(reject(format!(
            "the unzipper could not extract {member:?} ({status})"
        )));
    }
    Ok(())
}

