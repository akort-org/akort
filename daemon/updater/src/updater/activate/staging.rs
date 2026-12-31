//! Update step 2: sweeps leftovers, extracts all five candidates and saves the installed binaries beside them.

use std::path::Path;

use super::archive::extract_bundle;
use super::bundle::{BUNDLE_BINARIES, BundleMember, INSTALL_JOURNAL_FILE, journal_exists};
use super::install_fence::{cannot_update_here, is_unwritable};
use super::{DAEMON_BINARY_NAME, fsync_dir, remove_if_exists};
use crate::error::DaemonError;
use crate::storage::sha256_file_hex;

pub(super) const RESTORE_SUFFIX: &str = ".restore";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StagedKind {
    Artifact,
    Candidate,
    Prev,
}

impl StagedKind {
    const ALL: [Self; 3] = [Self::Artifact, Self::Candidate, Self::Prev];

    fn label(self) -> &'static str {
        match self {
            Self::Artifact => "artifact",
            Self::Candidate => "candidate",
            Self::Prev => "prev",
        }
    }
}

fn staged_name(binary: &str, kind: StagedKind, nonce: uuid::Uuid) -> String {
    format!(".{binary}.{}.{nonce}", kind.label())
}

/// Whether `file` is exactly `.<binary>.<kind>.<uuid>`, which also rules out every path separator.
pub(super) fn is_staged_name(file: &str, binary: &str, kind: StagedKind) -> bool {
    file.strip_prefix('.')
        .and_then(|rest| rest.strip_prefix(binary))
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_prefix(kind.label()))
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|nonce| {
            uuid::Uuid::try_parse(nonce).is_ok_and(|parsed| parsed.to_string() == nonce)
        })
}

fn is_leftover(file: &str) -> bool {
    let file = file.strip_suffix(RESTORE_SUFFIX).unwrap_or(file);
    BUNDLE_BINARIES.iter().any(|binary| {
        StagedKind::ALL
            .iter()
            .any(|kind| is_staged_name(file, binary, *kind))
    })
}

/// Deletes the regular files a dead update staged; the caller holds the update lock, and no journal may exist.
pub(super) fn sweep_leftovers(dir: &Path) -> Result<(), DaemonError> {
    if journal_exists(dir)? {
        return Err(DaemonError::Invalid(format!(
            "{} must be settled before its files are swept",
            dir.join(INSTALL_JOURNAL_FILE).display()
        )));
    }
    let mut swept = false;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(is_leftover) && entry.file_type()?.is_file() {
            remove_if_exists(&entry.path())?;
            swept = true;
        }
    }
    if swept {
        fsync_dir(dir)?;
    }
    Ok(())
}

pub(super) fn create_private_new(path: &Path) -> Result<std::fs::File, DaemonError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

/// Copies `src` and its permissions to a new file and syncs it.
pub(super) fn copy_new_synced(src: &Path, dest: &Path) -> Result<(), DaemonError> {
    let mut source = std::fs::File::open(src)?;
    let mut copy = create_private_new(dest)?;
    std::io::copy(&mut source, &mut copy)?;
    copy.set_permissions(source.metadata()?.permissions())?;
    copy.sync_all()?;
    Ok(())
}

/// Names the install folder when its disk is what failed.
pub(super) fn name_full_disk(dir: &Path, error: DaemonError) -> DaemonError {
    use std::io::ErrorKind;
    match error {
        DaemonError::Io(io)
            if matches!(io.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded) =>
        {
            DaemonError::Invalid(format!(
                "Akort can't update itself because the disk of {} is full: {io}",
                dir.display()
            ))
        }
        other => other,
    }
}

/// Stages a verified release beside the installed binaries without touching one; the caller deletes what a failure leaves.
pub(super) fn stage_bundle(
    dir: &Path,
    artifact: &Path,
    artifact_sha256: &str,
) -> Result<Vec<BundleMember>, DaemonError> {
    let staged = (|| -> Result<Vec<BundleMember>, DaemonError> {
        sweep_leftovers(dir)?;
        let installed = BUNDLE_BINARIES
            .iter()
            .map(|name| is_installed(dir, name))
            .collect::<Result<Vec<_>, _>>()?;
        let nonce = uuid::Uuid::now_v7();
        extract_verified(dir, artifact, artifact_sha256, nonce)?;
        let mut members = Vec::with_capacity(BUNDLE_BINARIES.len());
        for (name, installed) in BUNDLE_BINARIES.iter().zip(installed) {
            let candidate = staged_name(name, StagedKind::Candidate, nonce);
            let prev = staged_name(name, StagedKind::Prev, nonce);
            members.push(BundleMember {
                name: (*name).to_owned(),
                candidate_sha256: sha256_file_hex(&dir.join(&candidate))?,
                candidate,
                prev_sha256: match installed {
                    true => Some(save_installed(&dir.join(name), &dir.join(&prev))?),
                    false => None,
                },
                prev,
            });
        }
        fsync_dir(dir)?;
        Ok(members)
    })();
    staged.map_err(|error| name_full_disk(dir, error))
}

/// Whether `name` is installed; a symlink or anything else that is not a regular file is refused.
fn is_installed(dir: &Path, name: &str) -> Result<bool, DaemonError> {
    let path = dir.join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(DaemonError::Invalid(format!(
            "Akort can't update itself because {} is not a regular file",
            path.display()
        ))),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && name != DAEMON_BINARY_NAME =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

/// Extracts from a private, digest-checked copy, which closes the window to swap the downloaded artifact.
fn extract_verified(
    dir: &Path,
    artifact: &Path,
    artifact_sha256: &str,
    nonce: uuid::Uuid,
) -> Result<(), DaemonError> {
    let copy = dir.join(staged_name(DAEMON_BINARY_NAME, StagedKind::Artifact, nonce));
    let mut source = std::fs::File::open(artifact)?;
    let mut out = create_private_new(&copy).map_err(|error| match is_unwritable(&error) {
        true => cannot_update_here(dir),
        false => error,
    })?;
    std::io::copy(&mut source, &mut out)?;
    drop(out);
    if sha256_file_hex(&copy)? != artifact_sha256 {
        return Err(DaemonError::QuarantineRejected(
            "staged artifact no longer matches its signed digest".into(),
        ));
    }
    let dests =
        BUNDLE_BINARIES.map(|name| dir.join(staged_name(name, StagedKind::Candidate, nonce)));
    extract_bundle(&copy, &dests)?;
    remove_if_exists(&copy)
}

fn save_installed(installed: &Path, prev: &Path) -> Result<String, DaemonError> {
    let sha = sha256_file_hex(installed)?;
    copy_new_synced(installed, prev)?;
    if sha256_file_hex(prev)? != sha {
        return Err(DaemonError::Invalid(format!(
            "{} changed while it was being saved",
            installed.display()
        )));
    }
    Ok(sha)
}
