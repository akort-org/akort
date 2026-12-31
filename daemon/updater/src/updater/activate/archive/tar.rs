//! Reads a release `.tar.gz` through the platform's `gzip`.

use std::io::Read;
use std::path::Path;

use super::super::{MAX_ARCHIVE_TEXT_BYTES, MAX_BINARY_BYTES, MAX_DECOMPRESSED_ARCHIVE_BYTES};
use super::{BoundedSink, Extraction, bundle_index, reject, safe_member_basename, too_large};
use crate::error::DaemonError;

/// Streams `gzip -dc` into an in-process tar reader that copies only the five binaries.
pub(super) fn extract_from_tar_gz(
    artifact: &Path,
    out: &mut Extraction<'_>,
) -> Result<(), DaemonError> {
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
    let parsed = copy_tar_members(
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

pub(in crate::updater::activate) fn tar_padding(size: u64) -> u64 {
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

/// Walks every tar header, rejecting unsafe paths, and copies each binary of the bundle into `out`.
fn copy_tar_members(mut tar: impl Read, out: &mut Extraction<'_>) -> Result<(), DaemonError> {
    let mut block = [0u8; 512];
    let mut long_name: Option<String> = None;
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
        let Some(member) = bundle_index(safe_member_basename(&name)?) else {
            skip_tar_bytes(&mut tar, size + tar_padding(size))?;
            continue;
        };
        if typeflag != b'0' && typeflag != 0 {
            return Err(reject(format!(
                "release archive member {name:?} is not a regular file"
            )));
        }
        if size > MAX_BINARY_BYTES {
            return Err(too_large(&name));
        }
        let mut file = out.create(member)?;
        let mut sink = BoundedSink::new(&mut file, MAX_BINARY_BYTES);
        if std::io::copy(&mut (&mut tar).take(size), &mut sink)? != size {
            return Err(reject("the release archive is truncated"));
        }
        skip_tar_bytes(&mut tar, tar_padding(size))?;
    }
    Ok(())
}
