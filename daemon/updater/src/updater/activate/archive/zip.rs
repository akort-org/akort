//! Reads a release `.zip`: stored members in process, deflated ones through the platform's unzipper.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::super::{MAX_BINARY_BYTES, MAX_ZIP_CENTRAL_DIRECTORY_BYTES};
use super::{BoundedSink, Extraction, bundle_index, reject, safe_member_basename, too_large};
use crate::error::DaemonError;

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
    index: usize,
    name: String,
    method: u64,
    crc32: u32,
    compressed: u64,
    uncompressed: u64,
    local_offset: u64,
}

fn read_exact_at(file: &mut std::fs::File, offset: u64, len: u64) -> Result<Vec<u8>, DaemonError> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.take(len).read_to_end(&mut buf)?;
    if buf.len() as u64 != len {
        return Err(reject("the release archive is truncated"));
    }
    Ok(buf)
}

/// Reads the central directory and returns every bundle member, each a safe regular file.
fn find_zip_members(file: &mut std::fs::File) -> Result<Vec<ZipMember>, DaemonError> {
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
    let mut found: Vec<ZipMember> = Vec::new();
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
        let Some(index) = bundle_index(safe_member_basename(&name)?) else {
            continue;
        };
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
        let uncompressed = le32(entry, 24);
        if uncompressed > MAX_BINARY_BYTES {
            return Err(too_large(&name));
        }
        found.push(ZipMember {
            index,
            name,
            method,
            crc32: le32(entry, 16) as u32,
            compressed: le32(entry, 20),
            uncompressed,
            local_offset: le32(entry, 42),
        });
    }
    Ok(found)
}

/// Copies stored members directly; inflates deflated ones with the platform unzipper. Checks every CRC.
pub(super) fn extract_from_zip(
    artifact: &Path,
    out: &mut Extraction<'_>,
) -> Result<(), DaemonError> {
    let mut file = std::fs::File::open(artifact)?;
    for member in find_zip_members(&mut file)? {
        let mut dest = out.create(member.index)?;
        let mut sink = BoundedSink::new(&mut dest, member.uncompressed);
        if member.method == 0 {
            copy_stored_member(&mut file, &member, &mut sink)?;
        } else {
            inflate_zip_member(artifact, &member.name, &mut sink)?;
        }
        if sink.written != member.uncompressed || sink.crc != member.crc32 {
            return Err(reject(format!(
                "release zip member {:?} does not match its size and CRC-32",
                member.name
            )));
        }
    }
    Ok(())
}

fn copy_stored_member(
    file: &mut std::fs::File,
    member: &ZipMember,
    sink: &mut BoundedSink<'_>,
) -> Result<(), DaemonError> {
    let local = read_exact_at(file, member.local_offset, 30)?;
    if !local.starts_with(b"PK\x03\x04") || member.compressed != member.uncompressed {
        return Err(reject("the release zip local header is corrupt"));
    }
    let data = member.local_offset + 30 + le16(&local, 26) + le16(&local, 28);
    file.seek(SeekFrom::Start(data))?;
    std::io::copy(&mut file.take(member.uncompressed), sink)?;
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
