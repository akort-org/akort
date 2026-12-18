//! Pulls the one desktop binary out of a staged release artifact (bare executable, `.tar.gz` or `.zip`).

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::fsutil::{create_private_new, open_regular_nofollow};

#[cfg(windows)]
pub const DESKTOP_BINARY_NAME: &str = "akort-desktop.exe";
#[cfg(not(windows))]
pub const DESKTOP_BINARY_NAME: &str = "akort-desktop";
pub const MAX_DESKTOP_BINARY_BYTES: u64 = 512 * 1024 * 1024;

const MAX_DECOMPRESSED_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_TEXT_BYTES: u64 = 1024 * 1024;
const MAX_ZIP_CENTRAL_DIRECTORY_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactKind {
    TarGz,
    Zip,
    Executable,
}

fn classify(magic: &[u8]) -> Option<ArtifactKind> {
    const NATIVE: [&[u8]; 8] = [
        b"\x7fELF",
        &[0xfe, 0xed, 0xfa, 0xce],
        &[0xfe, 0xed, 0xfa, 0xcf],
        &[0xce, 0xfa, 0xed, 0xfe],
        &[0xcf, 0xfa, 0xed, 0xfe],
        &[0xca, 0xfe, 0xba, 0xbe],
        &[0xbe, 0xba, 0xfe, 0xca],
        b"MZ",
    ];
    if magic.starts_with(&[0x1f, 0x8b]) {
        Some(ArtifactKind::TarGz)
    } else if magic.starts_with(b"PK\x03\x04") {
        Some(ArtifactKind::Zip)
    } else {
        NATIVE
            .iter()
            .any(|native| magic.starts_with(native))
            .then_some(ArtifactKind::Executable)
    }
}

fn read_magic(path: &Path) -> Result<Vec<u8>, String> {
    let mut magic = Vec::with_capacity(4);
    open_regular_nofollow(path)
        .and_then(|f| f.take(4).read_to_end(&mut magic))
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Ok(magic)
}

fn io(err: std::io::Error) -> String {
    err.to_string()
}

/// Writes the desktop binary of `artifact` to a fresh private `dest`, fsynced and executable; `dest` is removed on error.
pub fn extract_desktop_binary(artifact: &Path, dest: &Path) -> Result<(), String> {
    extract_member(artifact, dest, DESKTOP_BINARY_NAME)
}

fn extract_member(artifact: &Path, dest: &Path, member: &str) -> Result<(), String> {
    let written = (|| -> Result<(), String> {
        let mut out = create_private_new(dest)
            .map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
        match classify(&read_magic(artifact)?) {
            Some(ArtifactKind::TarGz) => extract_from_tar_gz(artifact, &mut out, member)?,
            Some(ArtifactKind::Zip) => extract_from_zip(artifact, &mut out, member)?,
            Some(ArtifactKind::Executable) => {
                let mut sink = BoundedSink::new(&mut out, MAX_DESKTOP_BINARY_BYTES);
                std::io::copy(&mut open_regular_nofollow(artifact).map_err(io)?, &mut sink)
                    .map_err(io)?;
            }
            None => {
                return Err(
                    "staged artifact is neither a release archive nor a native executable".into(),
                );
            }
        }
        drop(out);
        finish_binary(dest)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    written
}

fn finish_binary(path: &Path) -> Result<(), String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io)?;
    if file.metadata().map_err(io)?.len() == 0 {
        return Err("the extracted desktop binary is empty".into());
    }
    if classify(&read_magic(path)?) != Some(ArtifactKind::Executable) {
        return Err("the extracted desktop binary is not a native executable".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o755))
            .map_err(io)?;
    }
    file.sync_all().map_err(io)
}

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
                "the desktop binary exceeds its size bound",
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

fn crc32_update(crc: u32, bytes: &[u8]) -> u32 {
    let mut c = !crc;
    for byte in bytes {
        c = CRC32_TABLE[((c ^ u32::from(*byte)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// Validates an archive member path and returns its basename; absolute, drive, `..` or empty components fail.
fn safe_member_basename(name: &str) -> Result<&str, String> {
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
        return Err(format!("archive member path {name:?} is unsafe"));
    }
    Ok(trimmed.rsplit('/').next().unwrap_or(trimmed))
}

fn extract_from_tar_gz(
    artifact: &Path,
    out: &mut std::fs::File,
    member: &str,
) -> Result<(), String> {
    let mut child = std::process::Command::new("gzip")
        .arg("-dc")
        .arg("--")
        .arg(artifact)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run gzip to read the release archive: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or("gzip produced no output stream")?;
    let parsed = copy_tar_member(
        std::io::BufReader::new(stdout).take(MAX_DECOMPRESSED_ARCHIVE_BYTES),
        out,
        member,
    );
    if parsed.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(io)?;
    parsed?;
    if !status.success() {
        return Err(format!(
            "gzip could not decompress the release archive ({status})"
        ));
    }
    Ok(())
}

fn read_tar_block(tar: &mut impl Read, block: &mut [u8; 512]) -> Result<bool, String> {
    let mut filled = 0;
    while filled < block.len() {
        let n = tar.read(&mut block[filled..]).map_err(io)?;
        if n == 0 {
            return if filled == 0 {
                Ok(false)
            } else {
                Err("the release archive ends inside a tar header".into())
            };
        }
        filled += n;
    }
    Ok(true)
}

fn tar_padding(size: u64) -> u64 {
    (512 - size % 512) % 512
}

/// A member's data plus its block padding; a crafted size near `u64::MAX` fails closed.
fn tar_padded(size: u64) -> Result<u64, String> {
    size.checked_add(tar_padding(size))
        .ok_or_else(|| "a tar member size overflows".into())
}

fn skip_tar_bytes(tar: &mut impl Read, count: u64) -> Result<(), String> {
    let skipped = std::io::copy(&mut tar.take(count), &mut std::io::sink()).map_err(io)?;
    if skipped != count {
        return Err("the release archive is truncated".into());
    }
    Ok(())
}

fn read_tar_text(tar: &mut impl Read, size: u64) -> Result<Vec<u8>, String> {
    if size > MAX_ARCHIVE_TEXT_BYTES {
        return Err("a tar metadata record exceeds its size bound".into());
    }
    let mut text = Vec::new();
    tar.take(size).read_to_end(&mut text).map_err(io)?;
    if text.len() as u64 != size {
        return Err("the release archive is truncated".into());
    }
    skip_tar_bytes(tar, tar_padding(size))?;
    Ok(text)
}

fn parse_tar_number(field: &[u8]) -> Result<u64, String> {
    if field.first().is_some_and(|byte| byte & 0x80 != 0) {
        let mut value = u64::from(field[0] & 0x7f);
        for byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(*byte)))
                .ok_or("a tar size field overflows")?;
        }
        return Ok(value);
    }
    let text = std::str::from_utf8(field)
        .map_err(|_| "a tar numeric field is not ASCII")?
        .trim_matches(|c: char| c == '\0' || c == ' ');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| "a tar numeric field is not octal".into())
}

fn verify_tar_checksum(block: &[u8; 512]) -> Result<(), String> {
    let recorded = parse_tar_number(&block[148..156])?;
    let field = |i: usize, byte: u8| if (148..156).contains(&i) { b' ' } else { byte };
    let unsigned: u64 = block
        .iter()
        .enumerate()
        .map(|(i, b)| u64::from(field(i, *b)))
        .sum();
    let signed: i64 = block
        .iter()
        .enumerate()
        .map(|(i, b)| i64::from(field(i, *b) as i8))
        .sum();
    if recorded != unsigned && i64::try_from(recorded).ok() != Some(signed) {
        return Err("a tar header fails its checksum".into());
    }
    Ok(())
}

fn tar_field_text(field: &[u8]) -> Result<String, String> {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8(field[..end].to_vec()).map_err(|_| "a tar member name is not UTF-8".into())
}

fn ustar_name(block: &[u8; 512]) -> Result<String, String> {
    let name = tar_field_text(&block[0..100])?;
    if &block[257..262] == b"ustar" {
        let prefix = tar_field_text(&block[345..500])?;
        if !prefix.is_empty() {
            return Ok(format!("{prefix}/{name}"));
        }
    }
    Ok(name)
}

fn pax_path(records: &[u8]) -> Result<Option<String>, String> {
    let mut rest = records;
    let mut path = None;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|b| *b == b' ')
            .ok_or("a pax record has no length")?;
        let len: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|t| t.parse().ok())
            .filter(|len| *len > space + 1 && *len <= rest.len())
            .ok_or("a pax record length is invalid")?;
        let record = &rest[space + 1..len];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(value) = record.strip_prefix(b"path=") {
            path = Some(String::from_utf8(value.to_vec()).map_err(|_| "a pax path is not UTF-8")?);
        }
        rest = &rest[len..];
    }
    Ok(path)
}

/// Walks every tar header, rejecting unsafe paths, and copies the single regular `member` into `out`.
fn copy_tar_member(
    mut tar: impl Read,
    out: &mut std::fs::File,
    member: &str,
) -> Result<(), String> {
    let mut block = [0u8; 512];
    let mut long_name: Option<String> = None;
    let mut found = false;
    loop {
        if !read_tar_block(&mut tar, &mut block)? {
            return Err("the release archive has no end-of-archive marker".into());
        }
        if block.iter().all(|b| *b == 0) {
            std::io::copy(&mut tar, &mut std::io::sink()).map_err(io)?;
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
                skip_tar_bytes(&mut tar, tar_padded(size)?)?;
                continue;
            }
            _ => {}
        }
        let name = match long_name.take() {
            Some(name) => name,
            None => ustar_name(&block)?,
        };
        if safe_member_basename(&name)? != member {
            skip_tar_bytes(&mut tar, tar_padded(size)?)?;
            continue;
        }
        if typeflag != b'0' && typeflag != 0 {
            return Err(format!(
                "release archive member {name:?} is not a regular file"
            ));
        }
        if found {
            return Err(format!(
                "the release archive carries more than one {member}"
            ));
        }
        if size > MAX_DESKTOP_BINARY_BYTES {
            return Err("the desktop binary exceeds its size bound".into());
        }
        let mut sink = BoundedSink::new(out, MAX_DESKTOP_BINARY_BYTES);
        if std::io::copy(&mut (&mut tar).take(size), &mut sink).map_err(io)? != size {
            return Err("the release archive is truncated".into());
        }
        skip_tar_bytes(&mut tar, tar_padding(size))?;
        found = true;
    }
    if !found {
        return Err(format!("the release archive has no {member}"));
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

fn read_exact_at(file: &mut std::fs::File, offset: u64, len: u64) -> Result<Vec<u8>, String> {
    file.seek(SeekFrom::Start(offset)).map_err(io)?;
    let mut buf = Vec::new();
    file.take(len).read_to_end(&mut buf).map_err(io)?;
    if buf.len() as u64 != len {
        return Err("the release archive is truncated".into());
    }
    Ok(buf)
}

/// Reads the central directory and returns the single safe regular `member`.
fn find_zip_member(file: &mut std::fs::File, member: &str) -> Result<ZipMember, String> {
    let len = file.metadata().map_err(io)?.len();
    let tail_len = len.min(22 + 65_535);
    let tail = read_exact_at(file, len - tail_len, tail_len)?;
    let eocd = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|at| tail[*at..].starts_with(b"PK\x05\x06"))
        .ok_or("the release zip has no end of central directory")?;
    let record = &tail[eocd..];
    if eocd + 22 + le16(record, 20) as usize != tail.len() {
        return Err("the release zip has trailing data".into());
    }
    let (disk, cd_disk, disk_entries, entries) = (
        le16(record, 4),
        le16(record, 6),
        le16(record, 8),
        le16(record, 10),
    );
    let (cd_size, cd_offset) = (le32(record, 12), le32(record, 16));
    if disk != 0 || cd_disk != 0 || disk_entries != entries {
        return Err("multi-disk release zips are not supported".into());
    }
    if entries == 0xffff || cd_size == 0xffff_ffff || cd_offset == 0xffff_ffff {
        return Err("zip64 release archives are not supported".into());
    }
    if cd_size > MAX_ZIP_CENTRAL_DIRECTORY_BYTES || cd_offset + cd_size > len {
        return Err("the release zip central directory is out of bounds".into());
    }
    let cd = read_exact_at(file, cd_offset, cd_size)?;
    let mut at = 0usize;
    let mut found: Option<ZipMember> = None;
    for _ in 0..entries {
        if at + 46 > cd.len() || !cd[at..].starts_with(b"PK\x01\x02") {
            return Err("the release zip central directory is corrupt".into());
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
            return Err("the release zip central directory is corrupt".into());
        }
        let name = std::str::from_utf8(&entry[46..46 + name_len])
            .map_err(|_| "a release zip member name is not UTF-8")?
            .to_owned();
        at += end;
        if safe_member_basename(&name)? != member {
            continue;
        }
        let unix_mode = (made_by_host == 3).then_some((external >> 16) & 0o170_000);
        let is_regular = !name.ends_with('/')
            && unix_mode.is_none_or(|mode| mode == 0 || mode == 0o100_000)
            && external & 0x10 == 0
            && external & 0x400 == 0;
        if !is_regular {
            return Err(format!("release zip member {name:?} is not a regular file"));
        }
        if flags & 1 != 0 || (method != 0 && method != 8) {
            return Err(format!(
                "release zip member {name:?} is encrypted or uses an unsupported method"
            ));
        }
        if found.is_some() {
            return Err(format!("the release zip carries more than one {member}"));
        }
        let uncompressed = le32(entry, 24);
        if uncompressed > MAX_DESKTOP_BINARY_BYTES {
            return Err("the desktop binary exceeds its size bound".into());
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
    found.ok_or_else(|| format!("the release zip has no {member}"))
}

fn extract_from_zip(artifact: &Path, out: &mut std::fs::File, member: &str) -> Result<(), String> {
    let mut file = open_regular_nofollow(artifact).map_err(io)?;
    let found = find_zip_member(&mut file, member)?;
    let mut sink = BoundedSink::new(out, found.uncompressed);
    if found.method == 0 {
        let local = read_exact_at(&mut file, found.local_offset, 30)?;
        if !local.starts_with(b"PK\x03\x04") || found.compressed != found.uncompressed {
            return Err("the release zip local header is corrupt".into());
        }
        let data = found.local_offset + 30 + le16(&local, 26) + le16(&local, 28);
        file.seek(SeekFrom::Start(data)).map_err(io)?;
        std::io::copy(&mut (&mut file).take(found.uncompressed), &mut sink).map_err(io)?;
    } else {
        inflate_zip_member(artifact, &found.name, &mut sink)?;
    }
    if sink.written != found.uncompressed || sink.crc != found.crc32 {
        return Err("the extracted desktop binary does not match its zip size and CRC-32".into());
    }
    Ok(())
}

fn inflate_zip_member(
    artifact: &Path,
    member: &str,
    sink: &mut BoundedSink<'_>,
) -> Result<(), String> {
    // Tools read the member as a pattern, so only plain path characters may reach them.
    let plain = member
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
        && !member.split('/').any(|part| part.starts_with('-'));
    if !plain {
        return Err(format!(
            "release zip member {member:?} has characters the unzipper cannot match literally"
        ));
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
        .map_err(|e| format!("cannot run the unzipper: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or("the unzipper produced no output stream")?;
    let copied = std::io::copy(&mut stdout, sink);
    if copied.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(io)?;
    copied.map_err(io)?;
    if !status.success() {
        return Err(format!(
            "the unzipper could not extract {member:?} ({status})"
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::crc32_update;

    pub const NEW_BINARY: &[u8] = b"\x7fELF\x02\x01\x01new-desktop-binary";

    pub struct TarEntry<'a> {
        pub name: &'a str,
        pub typeflag: u8,
        pub data: &'a [u8],
    }

    pub fn tar(entries: &[TarEntry<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        for entry in entries {
            let mut header = [0u8; 512];
            header[..entry.name.len()].copy_from_slice(entry.name.as_bytes());
            header[100..108].copy_from_slice(b"0000755\0");
            header[124..136].copy_from_slice(format!("{:011o}\0", entry.data.len()).as_bytes());
            header[156] = entry.typeflag;
            header[257..263].copy_from_slice(b"ustar\0");
            header[148..156].copy_from_slice(b"        ");
            let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
            header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            out.extend_from_slice(&header);
            out.extend_from_slice(entry.data);
            out.resize(out.len() + (512 - entry.data.len() % 512) % 512, 0);
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    pub fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut child = std::process::Command::new("gzip")
            .arg("-c")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("gzip");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(bytes)
            .expect("feed gzip");
        child.wait_with_output().expect("gzip output").stdout
    }

    /// A stored (method 0) zip; `unix_mode` sets the external attributes' file type bits.
    pub fn stored_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data, unix_mode) in entries {
            let crc = crc32_update(0, data);
            let offset = out.len() as u32;
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&[20, 3, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend_from_slice(&(unix_mode << 16).to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::handoff::tests::TempDir;

    fn extract(dir: &TempDir, artifact: &[u8]) -> Result<Vec<u8>, String> {
        let src = dir.path().join(format!(
            "artifact-{}",
            crate::handoff::fsutil::unique_suffix()
        ));
        std::fs::write(&src, artifact).unwrap();
        let dest = src.with_extension("out");
        let result = extract_desktop_binary(&src, &dest).map(|()| std::fs::read(&dest).unwrap());
        if result.is_err() {
            assert!(!dest.exists(), "failed extraction leaves no output");
        }
        result
    }

    #[test]
    fn bare_executable_is_copied_and_made_executable() {
        let dir = TempDir::new("extract-bare");
        assert_eq!(extract(&dir, NEW_BINARY).unwrap(), NEW_BINARY);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let src = dir.path().join("bin");
            std::fs::write(&src, NEW_BINARY).unwrap();
            let dest = dir.path().join("bin.out");
            extract_desktop_binary(&src, &dest).unwrap();
            assert_eq!(
                std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        assert!(extract(&dir, b"#!/bin/sh\necho hi\n").is_err());
        assert!(extract(&dir, b"plain text").is_err());
        assert!(extract(&dir, b"").is_err());
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "tar.gz extraction shells out to gzip, which Windows lacks by default"
    )]
    fn tar_gz_selects_the_single_desktop_member() {
        let dir = TempDir::new("extract-tar");
        let nested = format!("akort-1.2.3/bin/{DESKTOP_BINARY_NAME}");
        let archive = tar(&[
            TarEntry {
                name: "akort-1.2.3/",
                typeflag: b'5',
                data: b"",
            },
            TarEntry {
                name: "akort-1.2.3/bin/akortd",
                typeflag: b'0',
                data: b"\x7fELFdaemon",
            },
            TarEntry {
                name: &nested,
                typeflag: b'0',
                data: NEW_BINARY,
            },
        ]);
        assert_eq!(extract(&dir, &gzip(&archive)).unwrap(), NEW_BINARY);
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "tar.gz extraction shells out to gzip, which Windows lacks by default"
    )]
    fn tar_gz_rejects_symlinks_traversal_duplicates_and_missing() {
        let dir = TempDir::new("extract-tar-bad");
        let cases: Vec<Vec<TarEntry<'_>>> = vec![
            vec![TarEntry {
                name: DESKTOP_BINARY_NAME,
                typeflag: b'2',
                data: b"",
            }],
            vec![TarEntry {
                name: "../evil",
                typeflag: b'0',
                data: NEW_BINARY,
            }],
            vec![TarEntry {
                name: "/abs/x",
                typeflag: b'0',
                data: NEW_BINARY,
            }],
            vec![
                TarEntry {
                    name: DESKTOP_BINARY_NAME,
                    typeflag: b'0',
                    data: NEW_BINARY,
                },
                TarEntry {
                    name: DESKTOP_BINARY_NAME,
                    typeflag: b'0',
                    data: NEW_BINARY,
                },
            ],
            vec![TarEntry {
                name: "other",
                typeflag: b'0',
                data: NEW_BINARY,
            }],
            vec![TarEntry {
                name: DESKTOP_BINARY_NAME,
                typeflag: b'0',
                data: b"not native",
            }],
        ];
        for (i, entries) in cases.iter().enumerate() {
            assert!(extract(&dir, &gzip(&tar(entries))).is_err(), "case {i}");
        }
        let mut corrupt = tar(&[TarEntry {
            name: DESKTOP_BINARY_NAME,
            typeflag: b'0',
            data: NEW_BINARY,
        }]);
        corrupt[0] ^= 1;
        assert!(extract(&dir, &gzip(&corrupt)).is_err(), "bad checksum");
    }

    #[test]
    fn a_tar_size_near_u64_max_fails_closed() {
        let dir = TempDir::new("extract-tar-huge");
        for (name, typeflag) in [("global", b'g'), ("other", b'0')] {
            let mut archive = tar(&[TarEntry {
                name,
                typeflag,
                data: b"",
            }]);
            let header = &mut archive[..512];
            header[124] = 0x80;
            header[125..128].fill(0);
            header[128..136].fill(0xff);
            header[148..156].copy_from_slice(b"        ");
            let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
            header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            let mut out = std::fs::File::create(dir.path().join(name)).unwrap();
            let err = copy_tar_member(&archive[..], &mut out, DESKTOP_BINARY_NAME).unwrap_err();
            assert!(err.contains("overflows"), "{name}: {err}");
        }
    }

    #[test]
    fn zip_selects_the_single_desktop_member() {
        let dir = TempDir::new("extract-zip");
        let nested = format!("bin/{DESKTOP_BINARY_NAME}");
        let zip = stored_zip(&[
            ("bin/akortd", b"\x7fELFdaemon", 0o100_755),
            (&nested, NEW_BINARY, 0o100_755),
        ]);
        assert_eq!(extract(&dir, &zip).unwrap(), NEW_BINARY);
    }

    #[test]
    fn zip_rejects_symlinks_traversal_duplicates_and_corruption() {
        let dir = TempDir::new("extract-zip-bad");
        assert!(
            extract(
                &dir,
                &stored_zip(&[(DESKTOP_BINARY_NAME, NEW_BINARY, 0o120_777)])
            )
            .is_err()
        );
        assert!(extract(&dir, &stored_zip(&[("../x", NEW_BINARY, 0o100_755)])).is_err());
        assert!(
            extract(
                &dir,
                &stored_zip(&[
                    (DESKTOP_BINARY_NAME, NEW_BINARY, 0o100_755),
                    (DESKTOP_BINARY_NAME, NEW_BINARY, 0o100_755),
                ])
            )
            .is_err()
        );
        assert!(extract(&dir, &stored_zip(&[("other", NEW_BINARY, 0o100_755)])).is_err());
        let mut flipped = stored_zip(&[(DESKTOP_BINARY_NAME, NEW_BINARY, 0o100_755)]);
        let data_at = 30 + DESKTOP_BINARY_NAME.len() + 6;
        flipped[data_at] ^= 0xff;
        assert!(extract(&dir, &flipped).is_err(), "CRC mismatch");
        let mut trailing = stored_zip(&[(DESKTOP_BINARY_NAME, NEW_BINARY, 0o100_755)]);
        trailing.extend_from_slice(b"junk");
        assert!(extract(&dir, &trailing).is_err(), "trailing data");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_artifact_is_refused() {
        let dir = TempDir::new("extract-link");
        let real = dir.path().join("real");
        std::fs::write(&real, NEW_BINARY).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(extract_desktop_binary(&link, &dir.path().join("out")).is_err());
    }
}
