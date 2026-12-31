//! Extracts the five binaries of a release archive in one pass.

mod tar;
mod zip;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::BUNDLE_BINARIES;
use super::staging::create_private_new;
use crate::error::DaemonError;

#[cfg(all(test, unix))]
pub(super) use tar::tar_padding;

const NATIVE_MAGIC: [&[u8]; 9] = [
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

fn read_magic(path: &Path) -> Result<Vec<u8>, DaemonError> {
    let mut magic = Vec::with_capacity(4);
    std::fs::File::open(path)?.take(4).read_to_end(&mut magic)?;
    Ok(magic)
}

fn reject(reason: impl Into<String>) -> DaemonError {
    DaemonError::QuarantineRejected(reason.into())
}

fn too_large(member: &str) -> DaemonError {
    reject(format!(
        "release archive member {member:?} exceeds its size bound"
    ))
}

fn bundle_index(basename: &str) -> Option<usize> {
    BUNDLE_BINARIES.iter().position(|name| *name == basename)
}

/// The destinations of one extraction, in `BUNDLE_BINARIES` order, and which of them exist by now.
struct Extraction<'a> {
    dests: &'a [PathBuf; 5],
    created: [bool; 5],
}

impl Extraction<'_> {
    fn create(&mut self, member: usize) -> Result<std::fs::File, DaemonError> {
        if self.created[member] {
            return Err(reject(format!(
                "the release archive carries more than one {}",
                BUNDLE_BINARIES[member]
            )));
        }
        let file = create_private_new(&self.dests[member])?;
        self.created[member] = true;
        Ok(file)
    }

    fn finish(&self) -> Result<(), DaemonError> {
        if let Some(missing) = self.created.iter().position(|created| !created) {
            return Err(reject(format!(
                "the release archive has no {}",
                BUNDLE_BINARIES[missing]
            )));
        }
        self.dests
            .iter()
            .zip(BUNDLE_BINARIES)
            .try_for_each(|(dest, name)| finish_extracted_binary(dest, name))
    }
}

/// Writes each of the five binaries to its fresh `dests` entry, or none of them.
///
/// Refuses a bare executable, a member that is missing, present twice or not a regular file, and any unsafe path.
pub(super) fn extract_bundle(artifact: &Path, dests: &[PathBuf; 5]) -> Result<(), DaemonError> {
    let mut out = Extraction {
        dests,
        created: [false; 5],
    };
    let extracted = (|| -> Result<(), DaemonError> {
        let magic = read_magic(artifact)?;
        if magic.starts_with(&[0x1f, 0x8b]) {
            tar::extract_from_tar_gz(artifact, &mut out)?;
        } else if magic.starts_with(b"PK\x03\x04") {
            zip::extract_from_zip(artifact, &mut out)?;
        } else {
            return Err(reject("the staged artifact is not a release archive"));
        }
        out.finish()
    })();
    if extracted.is_err() {
        for (dest, created) in dests.iter().zip(out.created) {
            if created {
                let _ = std::fs::remove_file(dest);
            }
        }
    }
    extracted
}

fn finish_extracted_binary(path: &Path, name: &str) -> Result<(), DaemonError> {
    let magic = read_magic(path)?;
    if !NATIVE_MAGIC.iter().any(|native| magic.starts_with(native)) {
        return Err(reject(format!(
            "the extracted {name} is not a native executable"
        )));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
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
                "a release binary exceeds its size bound",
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

pub(in crate::updater::activate) fn crc32_update(crc: u32, bytes: &[u8]) -> u32 {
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
