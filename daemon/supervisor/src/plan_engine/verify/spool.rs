use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Mutex;

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::evaluate::roots;
use super::worker::AttemptOutcome;
use super::{DIR_SYNCS, VerifyConfig, manifest_path};

pub(super) fn spool_path(manifest_root: &Path, attempt_id: &str) -> PathBuf {
    manifest_root
        .join("spool")
        .join(format!("{attempt_id}.jsonl"))
}

/// Append-only manifest spool, ~200 B per entry on disk and a fixed buffer in RAM.
pub(super) struct Spool {
    dir: PathBuf,
    out: BufWriter<File>,
}

impl Spool {
    pub(super) fn create(manifest_root: &Path, attempt_id: &str) -> io::Result<Self> {
        let path = spool_path(manifest_root, attempt_id);
        let dir = path.parent().unwrap_or(manifest_root).to_owned();
        durable_dir(&dir)?;
        Ok(Self {
            dir,
            out: BufWriter::new(
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&path)?,
            ),
        })
    }

    pub(super) fn line<T: Serialize>(&mut self, value: &T) -> io::Result<()> {
        serde_json::to_writer(&mut self.out, value)?;
        self.out.write_all(b"\n")
    }

    pub(super) fn position(&mut self) -> io::Result<u64> {
        self.out.flush()?;
        self.out.get_mut().stream_position()
    }

    pub(super) fn rewind(&mut self, position: u64) -> io::Result<()> {
        self.out.flush()?;
        let file = self.out.get_mut();
        file.set_len(position)?;
        file.seek(SeekFrom::Start(position)).map(drop)
    }

    /// Flushes and fsyncs the spool, then hashes it: `(sha256:<hex>, size)`.
    pub(super) fn seal(self) -> io::Result<(String, u64)> {
        let mut file = self.out.into_inner().map_err(|error| error.into_error())?;
        file.sync_all()?;
        sync_dir(&self.dir)?;
        file.seek(SeekFrom::Start(0))?;
        digest_reader(file)
    }
}

/// Renames a sealed spool into `<manifest_root>/sha256/<hex>` and fsyncs the directory; idempotent.
pub(super) fn publish_manifest(
    config: &VerifyConfig,
    attempt_id: &str,
    digest: &str,
) -> io::Result<()> {
    let (_, manifest_root) = roots(config)?;
    let target = manifest_path(config, digest)?;
    let spool = spool_path(manifest_root, attempt_id);
    let dir = target.parent().unwrap_or(manifest_root);
    durable_dir(dir)?;
    if !(present(&target)? && !present(&spool)?) {
        if injected_publish_fault(attempt_id) {
            return Err(io::Error::other("injected publish fault"));
        }
        fs::rename(&spool, &target)?;
    }
    sync_dir(dir)?;
    sync_dir(spool.parent().unwrap_or(manifest_root))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()?;
    DIR_SYNCS.with_borrow_mut(|log| {
        if let Some(log) = log {
            log.push(dir.to_owned());
        }
    });
    Ok(())
}

/// Existence that fails closed: only `NotFound` means absent, any other metadata error propagates.
pub(super) fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Creates `dir` and each missing ancestor below the first existing one, fsyncing every new directory and its parent.
fn durable_dir(dir: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut cursor = dir;
    while !present(cursor)? {
        missing.push(cursor);
        cursor = parent_dir(cursor);
    }
    if missing.is_empty() {
        sync_dir(dir)?;
        return sync_dir(parent_dir(dir));
    }
    for new in missing.into_iter().rev() {
        match fs::create_dir(new) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        sync_dir(new)?;
        sync_dir(parent_dir(new))?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) static PUBLISH_FAULTS: Mutex<std::collections::BTreeMap<String, u32>> =
    Mutex::new(std::collections::BTreeMap::new());

#[cfg(test)]
fn injected_publish_fault(attempt_id: &str) -> bool {
    let mut faults = PUBLISH_FAULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match faults.get_mut(attempt_id) {
        Some(left) if *left > 0 => {
            *left -= 1;
            true
        }
        _ => false,
    }
}

#[cfg(not(test))]
fn injected_publish_fault(_attempt_id: &str) -> bool {
    false
}

#[cfg(test)]
pub(super) static RECOVERY_EVENTS: Mutex<Vec<(String, &'static str)>> = Mutex::new(Vec::new());

pub(super) fn record_recovery(_attempt_id: &str, _event: &'static str) {
    #[cfg(test)]
    RECOVERY_EVENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((_attempt_id.to_owned(), _event));
}

fn digest_reader(mut reader: impl Read) -> io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((format!("sha256:{}", hex::encode(hasher.finalize())), size))
}

fn digest_file(path: &Path) -> io::Result<(String, u64)> {
    digest_reader(File::open(path)?)
}

/// The fsynced `attempt → outcome + digest` journal, written before the manifest is published.
pub(super) fn journal_path(config: &VerifyConfig, attempt_id: &str) -> io::Result<PathBuf> {
    let (_, manifest_root) = roots(config)?;
    Ok(manifest_root
        .join("attempts")
        .join(format!("{attempt_id}.json")))
}

/// temp → fsync → rename → fsync the directory.
pub(super) fn write_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "journal has no parent"))?;
    durable_dir(dir)?;
    let tmp = path.with_extension("tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    sync_dir(dir)
}

/// The journaled outcome (finishing an interrupted publish); `Ok(None)` only when no usable result exists, any I/O error is `Err` so the claim is kept.
pub(super) fn read_journal(
    config: &VerifyConfig,
    attempt_id: &str,
) -> io::Result<Option<AttemptOutcome>> {
    let bytes = match fs::read(journal_path(config, attempt_id)?) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(outcome) = serde_json::from_slice::<AttemptOutcome>(&bytes)
        .ok()
        .filter(|outcome| outcome.attempt_id == attempt_id)
    else {
        return Ok(None);
    };
    let sealed = (outcome.manifest.digest.clone(), outcome.manifest.size_bytes);
    let path = manifest_path(config, &outcome.manifest.digest)?;
    if !present(&path)? {
        let spool = spool_path(roots(config)?.1, attempt_id);
        match digest_file(&spool) {
            Ok(found) if found == sealed => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    publish_manifest(config, attempt_id, &outcome.manifest.digest)?;
    let intact = digest_file(&path)? == sealed
        && super::read_manifest_counts(config, &outcome.manifest.digest)?
            == outcome.manifest.counts;
    Ok(intact.then_some(outcome))
}
