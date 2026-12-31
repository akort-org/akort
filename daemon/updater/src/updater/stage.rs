// SPDX-License-Identifier: AGPL-3.0-only
//! Background and resumable update artifact staging into `$STATE_DIR/updates/<version>/`
//! with strict size caps, streaming SHA-256 verification, `fsync` + atomic rename, and opt-out support.

use std::path::{Path, PathBuf};
use std::time::Duration;

use bytes::Bytes;
use http::StatusCode;
use http_body_util::Empty;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::watch;

use crate::error::DaemonError;
pub(crate) use crate::fsutil::{
    atomic_write_secure_file, ensure_secure_dir, fsync_dir, reject_if_symlink,
};
use crate::updater::manifest::{
    MAX_ARTIFACT_SIZE_BYTES, VerifiedManifest, is_lowercase_hex, validate_safe_version,
    validate_update_url,
};

mod transfer;

#[doc(hidden)]
pub use transfer::fetch_bytes_capped;
use transfer::{
    build_http_client, check_cancelled, next_frame_with_cancel, parse_content_length,
    send_with_redirects, validate_content_range, validate_full_content_length,
};

pub const UPDATES_DIR_NAME: &str = "updates";
pub const ARTIFACT_FILE_NAME: &str = "artifact.bin";
pub const PARTIAL_FILE_NAME: &str = "artifact.part";
/// Holds the SHA-256 of the whole artifact that `artifact.part` is the beginning of.
const PARTIAL_DIGEST_FILE_NAME: &str = "artifact.part.sha256";
pub const METADATA_FILE_NAME: &str = "staged.json";
pub const MAX_STAGE_SIZE_BYTES: u64 = MAX_ARTIFACT_SIZE_BYTES;
pub const MAX_METADATA_BYTES: u64 = 512 * 1024;
pub const MAX_REDIRECTS: usize = 5;
const MAX_RANGE_REQUESTS: usize = 64;
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);

const UPDATER_USER_AGENT: &str = concat!("akort-updater/", env!("CARGO_PKG_VERSION"));
const HASH_READ_BUF_BYTES: usize = 64 * 1024;

pub(crate) type HttpClient = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedUpdate {
    pub version: String,
    pub source_sha: String,
    pub min_schema_version: u32,
    pub target: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub url: String,
    pub changelog: String,
    pub artifact_path: PathBuf,
    pub metadata_path: PathBuf,
    pub staged_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StageProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct StagePolicy {
    pub max_bytes: u64,
    pub allow_http_loopback: bool,
    pub extra_root_certs_der: Vec<Vec<u8>>,
    pub request_timeout: Duration,
    pub chunk_timeout: Duration,
    /// When `false`, background auto-staging opts out without touching disk or network.
    pub background_auto_stage: bool,
}

impl Default for StagePolicy {
    fn default() -> Self {
        Self {
            max_bytes: MAX_STAGE_SIZE_BYTES,
            allow_http_loopback: false,
            extra_root_certs_der: Vec::new(),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            chunk_timeout: DEFAULT_CHUNK_TIMEOUT,
            background_auto_stage: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageOutcome {
    Staged(Box<StagedUpdate>),
    OptedOut,
}

/// Runs background auto-staging only when `policy.background_auto_stage` is enabled (opt-out supported).
pub async fn stage_background_if_enabled(
    state_dir: &Path,
    verified: &VerifiedManifest,
    policy: &StagePolicy,
    now_ms: i64,
    progress: Option<&watch::Sender<StageProgress>>,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<StageOutcome, DaemonError> {
    if !policy.background_auto_stage {
        return Ok(StageOutcome::OptedOut);
    }
    stage_candidate(state_dir, verified, policy, now_ms, progress, cancel)
        .await
        .map(|staged| StageOutcome::Staged(Box::new(staged)))
}

/// Downloads, verifies (streaming SHA-256 + exact size cap), `fsync`s, and atomically commits
/// a verified release candidate into `$STATE_DIR/updates/<version>/`.
///
/// Resumes from an existing valid `artifact.part` prefix via HTTP `Range` when supported.
pub async fn stage_candidate(
    state_dir: &Path,
    verified: &VerifiedManifest,
    policy: &StagePolicy,
    now_ms: i64,
    progress: Option<&watch::Sender<StageProgress>>,
    mut cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<StagedUpdate, DaemonError> {
    validate_safe_version(&verified.manifest.version)?;
    let expected_size = verified.artifact.size_bytes;
    let effective_max = policy.max_bytes.min(MAX_STAGE_SIZE_BYTES);
    if expected_size == 0 || expected_size > effective_max {
        return Err(DaemonError::QuarantineRejected(format!(
            "artifact size {expected_size} exceeds allowed staging cap 1..={effective_max}"
        )));
    }
    if !is_lowercase_hex(&verified.artifact.sha256, 64) {
        return Err(DaemonError::QuarantineRejected(
            "artifact sha256 must be 64 lowercase hex chars".into(),
        ));
    }
    validate_update_url(&verified.artifact.url, policy.allow_http_loopback)?;

    check_cancelled(cancel.as_deref())?;

    let updates_root = state_dir.join(UPDATES_DIR_NAME);
    ensure_secure_dir(&updates_root)?;
    let version_dir = updates_root.join(&verified.manifest.version);
    ensure_secure_dir(&version_dir)?;

    let part_path = version_dir.join(PARTIAL_FILE_NAME);
    let final_path = version_dir.join(ARTIFACT_FILE_NAME);
    let meta_path = version_dir.join(METADATA_FILE_NAME);

    reject_if_symlink(&part_path)?;
    reject_if_symlink(&final_path)?;
    reject_if_symlink(&meta_path)?;

    // Idempotent fast path: if already staged and on-disk SHA-256 verifies, reuse it.
    if meta_path.exists()
        && final_path.exists()
        && let Ok(existing) = verify_staged_update(
            state_dir,
            &verified.manifest.version,
            &verified.artifact.sha256,
            expected_size,
        )
        .await
        && existing.source_sha == verified.manifest.source_sha
        && existing.target == verified.target
        && existing.min_schema_version == verified.manifest.min_schema_version
    {
        emit_progress(progress, expected_size, expected_size);
        return Ok(existing);
    }
    // `staged.json` goes first and comes back last, so it never describes an artifact of another candidate.
    remove_if_present(&meta_path)?;
    remove_if_present(&final_path)?;

    // Another candidate's half would only fail this one's hash at the end; the digest is on disk before any byte is.
    if !is_part_of(&version_dir, &verified.artifact.sha256) {
        discard_part(&part_path, "it was begun for another artifact")?;
        let digest_path = version_dir.join(PARTIAL_DIGEST_FILE_NAME);
        atomic_write_secure_file(&digest_path, verified.artifact.sha256.as_bytes())?;
    }
    // Inspect any existing partial download for resumability.
    let (mut offset, mut hasher) =
        inspect_partial_file(&part_path, expected_size, effective_max).await?;
    if offset == expected_size {
        let actual_hex = hex::encode(hasher.finalize());
        if constant_time_eq_hex(&actual_hex, &verified.artifact.sha256) {
            return commit_part_to_staged(
                &version_dir,
                &part_path,
                &final_path,
                &meta_path,
                verified,
                now_ms,
                progress,
            )
            .await;
        }
        discard_part(&part_path, "it is complete, but its hash is wrong")?;
        offset = 0;
        hasher = Sha256::new();
    }

    emit_progress(progress, offset, expected_size);

    let client = build_http_client(policy.allow_http_loopback, &policy.extra_root_certs_der);
    let mut written = offset;

    for range_attempt in 0..MAX_RANGE_REQUESTS {
        if written == expected_size {
            break;
        }
        let response = {
            let resp = send_with_redirects(
                &client,
                &verified.artifact.url,
                (written > 0).then_some(written),
                policy.allow_http_loopback,
                policy.request_timeout,
                cancel.as_deref_mut(),
            )
            .await?;
            if written > 0 && resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                discard_part(&part_path, "the server refused to continue it")?;
                written = 0;
                hasher = Sha256::new();
                emit_progress(progress, 0, expected_size);
                send_with_redirects(
                    &client,
                    &verified.artifact.url,
                    None,
                    policy.allow_http_loopback,
                    policy.request_timeout,
                    cancel.as_deref_mut(),
                )
                .await?
            } else {
                resp
            }
        };

        let status = response.status();
        let (mut file, target_end_exclusive) = match (written > 0, status) {
            (true, StatusCode::PARTIAL_CONTENT) => {
                let range_end_inclusive =
                    validate_content_range(response.headers(), written, expected_size)?;
                let expected_chunk_len = range_end_inclusive - written + 1;
                if let Some(len) = parse_content_length(response.headers())?
                    && len != expected_chunk_len
                {
                    return Err(DaemonError::QuarantineRejected(format!(
                        "partial response Content-Length {len} does not match Content-Range length {expected_chunk_len}"
                    )));
                }
                let mut f = open_part_for_resume(&part_path).await?;
                f.set_len(written).await?;
                f.seek(std::io::SeekFrom::Start(written)).await?;
                (f, range_end_inclusive + 1)
            }
            (true, StatusCode::OK) => {
                // Server ignored Range and returned the complete artifact; restart from byte 0.
                validate_full_content_length(response.headers(), expected_size, effective_max)?;
                written = 0;
                hasher = Sha256::new();
                emit_progress(progress, 0, expected_size);
                (open_part_fresh(&part_path).await?, expected_size)
            }
            (false, StatusCode::OK) => {
                validate_full_content_length(response.headers(), expected_size, effective_max)?;
                (open_part_fresh(&part_path).await?, expected_size)
            }
            (_, other) => {
                return Err(DaemonError::QuarantineRejected(format!(
                    "update download failed with HTTP {}",
                    other.as_u16()
                )));
            }
        };

        let start_of_segment = written;
        let mut body = response.into_body();
        loop {
            let frame_res =
                next_frame_with_cancel(&mut body, policy.chunk_timeout, cancel.as_deref_mut())
                    .await;
            match frame_res {
                Ok(Some(frame)) => {
                    if let Some(chunk) = frame.data_ref() {
                        let Some(next_written) = written.checked_add(chunk.len() as u64) else {
                            drop(file);
                            let _ = tokio::fs::remove_file(&part_path).await;
                            return Err(DaemonError::QuarantineRejected(
                                "update download size overflow".into(),
                            ));
                        };
                        if next_written > target_end_exclusive
                            || next_written > expected_size
                            || next_written > effective_max
                        {
                            drop(file);
                            let _ = tokio::fs::remove_file(&part_path).await;
                            return Err(DaemonError::QuarantineRejected(format!(
                                "update download exceeded declared/max cap ({expected_size} / {effective_max} bytes)"
                            )));
                        }
                        file.write_all(chunk).await?;
                        hasher.update(chunk);
                        written = next_written;
                        emit_progress(progress, written, expected_size);
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let _ = file.flush().await;
                    let _ = file.sync_data().await;
                    return Err(err);
                }
            }
        }

        file.flush().await?;
        if written < target_end_exclusive {
            // Preserve valid partial prefix for resumable retry; never promote to artifact.bin.
            file.sync_data().await?;
            return Err(DaemonError::QuarantineRejected(format!(
                "truncated update download: received {written} of {expected_size} bytes"
            )));
        }
        file.sync_all().await?;
        drop(file);

        if written == expected_size {
            break;
        }
        if written == start_of_segment || range_attempt + 1 == MAX_RANGE_REQUESTS {
            return Err(DaemonError::QuarantineRejected(format!(
                "truncated update download after bounded range responses: received {written} of {expected_size} bytes"
            )));
        }
    }

    if written < expected_size {
        return Err(DaemonError::QuarantineRejected(format!(
            "truncated update download: received {written} of {expected_size} bytes"
        )));
    }

    let actual_sha256 = hex::encode(hasher.finalize());
    if !constant_time_eq_hex(&actual_sha256, &verified.artifact.sha256) {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(DaemonError::QuarantineRejected(format!(
            "update artifact sha256 mismatch: expected {}, got {actual_sha256}",
            verified.artifact.sha256
        )));
    }

    commit_part_to_staged(
        &version_dir,
        &part_path,
        &final_path,
        &meta_path,
        verified,
        now_ms,
        progress,
    )
    .await
}

/// Re-verifies a staged artifact on disk (metadata, exact byte length, and streaming SHA-256).
pub async fn verify_staged_update(
    state_dir: &Path,
    version: &str,
    expected_sha256: &str,
    expected_size_bytes: u64,
) -> Result<StagedUpdate, DaemonError> {
    validate_safe_version(version)?;
    if !is_lowercase_hex(expected_sha256, 64) {
        return Err(DaemonError::QuarantineRejected(
            "expected sha256 must be 64 lowercase hex chars".into(),
        ));
    }
    let updates_root = state_dir.join(UPDATES_DIR_NAME);
    reject_if_symlink(&updates_root)?;
    let version_dir = updates_root.join(version);
    reject_if_symlink(&version_dir)?;

    let meta_path = version_dir.join(METADATA_FILE_NAME);
    let final_path = version_dir.join(ARTIFACT_FILE_NAME);
    reject_if_symlink(&meta_path)?;
    reject_if_symlink(&final_path)?;

    let raw_meta = read_file_bounded_nofollow(&meta_path, MAX_METADATA_BYTES)
        .await
        .map_err(|err| match err {
            DaemonError::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
                DaemonError::QuarantineRejected(format!(
                    "staged update metadata missing for version {version}"
                ))
            }
            other => other,
        })?;
    let mut staged: StagedUpdate = serde_json::from_slice(&raw_meta).map_err(|err| {
        DaemonError::QuarantineRejected(format!("corrupt staged.json for {version}: {err}"))
    })?;

    if staged.version != version
        || !constant_time_eq_hex(&staged.sha256, expected_sha256)
        || staged.size_bytes != expected_size_bytes
    {
        return Err(DaemonError::QuarantineRejected(format!(
            "staged metadata mismatch for version {version}"
        )));
    }

    let meta = tokio::fs::symlink_metadata(&final_path)
        .await
        .map_err(|_| {
            DaemonError::QuarantineRejected(format!(
                "staged artifact binary missing for version {version}"
            ))
        })?;
    if !meta.file_type().is_file() {
        return Err(DaemonError::QuarantineRejected(
            "staged artifact path is not a regular file".into(),
        ));
    }
    if meta.len() != expected_size_bytes {
        return Err(DaemonError::QuarantineRejected(format!(
            "staged artifact size mismatch: expected {expected_size_bytes}, found {}",
            meta.len()
        )));
    }

    let (actual_len, actual_sha256) = hash_file_streaming(&final_path).await?;
    if actual_len != expected_size_bytes {
        return Err(DaemonError::QuarantineRejected(format!(
            "staged artifact length changed during verification: expected {expected_size_bytes}, read {actual_len}"
        )));
    }
    if !constant_time_eq_hex(&actual_sha256, expected_sha256) {
        return Err(DaemonError::QuarantineRejected(format!(
            "staged artifact digest verification failed: expected {expected_sha256}, got {actual_sha256}"
        )));
    }

    staged.artifact_path = final_path;
    staged.metadata_path = meta_path;
    Ok(staged)
}

/// Removes `$STATE_DIR/updates/<version>/` if present.
pub fn remove_staged_version(state_dir: &Path, version: &str) -> Result<(), DaemonError> {
    validate_safe_version(version)?;
    let updates_root = state_dir.join(UPDATES_DIR_NAME);
    if !updates_root.exists() {
        return Ok(());
    }
    reject_if_symlink(&updates_root)?;
    let version_dir = updates_root.join(version);
    if !version_dir.exists() {
        return Ok(());
    }
    reject_if_symlink(&version_dir)?;
    remove_if_present(&version_dir.join(METADATA_FILE_NAME))?;
    std::fs::remove_dir_all(&version_dir)?;
    Ok(())
}

/// Removes a partial download that cannot be resumed, and says why if there was one.
fn discard_part(path: &Path, reason: &'static str) -> Result<(), DaemonError> {
    match std::fs::remove_file(path) {
        Ok(()) => {
            tracing::warn!(path = %path.display(), reason, "a partial update download is thrown away");
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn remove_if_present(path: &Path) -> Result<(), DaemonError> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

async fn commit_part_to_staged(
    version_dir: &Path,
    part_path: &Path,
    final_path: &Path,
    meta_path: &Path,
    verified: &VerifiedManifest,
    now_ms: i64,
    progress: Option<&watch::Sender<StageProgress>>,
) -> Result<StagedUpdate, DaemonError> {
    // Ensure the partial file is durably synced before atomic rename (also covers pre-existing complete .part).
    let f = open_readonly_nofollow(part_path).await?;
    f.sync_all().await?;
    drop(f);

    std::fs::rename(part_path, final_path)?;
    remove_if_present(&version_dir.join(PARTIAL_DIGEST_FILE_NAME))?;
    fsync_dir(version_dir)?;

    let staged = StagedUpdate {
        version: verified.manifest.version.clone(),
        source_sha: verified.manifest.source_sha.clone(),
        min_schema_version: verified.manifest.min_schema_version,
        target: verified.target.clone(),
        sha256: verified.artifact.sha256.clone(),
        size_bytes: verified.artifact.size_bytes,
        url: verified.artifact.url.clone(),
        changelog: verified.manifest.changelog.clone(),
        artifact_path: final_path.to_path_buf(),
        metadata_path: meta_path.to_path_buf(),
        staged_at_ms: now_ms,
    };
    let encoded = serde_json::to_vec_pretty(&staged)?;
    atomic_write_secure_file(meta_path, &encoded)?;
    emit_progress(
        progress,
        verified.artifact.size_bytes,
        verified.artifact.size_bytes,
    );
    Ok(staged)
}

/// Whether an `artifact.part` in `version_dir` was begun for the artifact `sha256`; without a digest it was not.
pub(crate) fn is_part_of(version_dir: &Path, sha256: &str) -> bool {
    let digest_path = version_dir.join(PARTIAL_DIGEST_FILE_NAME);
    match read_file_bounded_nofollow_sync(&digest_path, sha256.len() as u64) {
        Ok(digest) => digest == sha256.as_bytes(),
        Err(DaemonError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(%error, "the digest of a partial update is unusable; the download starts again");
            false
        }
    }
}

async fn inspect_partial_file(
    part_path: &Path,
    expected_size: u64,
    max_bytes: u64,
) -> Result<(u64, Sha256), DaemonError> {
    let meta = match tokio::fs::symlink_metadata(part_path).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((0, Sha256::new())),
        Err(err) => return Err(err.into()),
    };
    if !meta.file_type().is_file() {
        return Err(DaemonError::QuarantineRejected(
            "partial update path is not a regular file".into(),
        ));
    }
    let len = meta.len();
    if len == 0 {
        return Ok((0, Sha256::new()));
    }
    if len > expected_size || len > max_bytes {
        discard_part(part_path, "it is longer than the artifact")?;
        return Ok((0, Sha256::new()));
    }
    let mut file = open_readonly_nofollow(part_path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_READ_BUF_BYTES];
    let mut hashed = 0u64;
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hashed = hashed.saturating_add(n as u64);
        if hashed > expected_size || hashed > max_bytes {
            drop(file);
            discard_part(part_path, "it grew longer than the artifact")?;
            return Ok((0, Sha256::new()));
        }
        hasher.update(&buf[..n]);
    }
    Ok((hashed, hasher))
}

pub(crate) fn read_file_bounded_nofollow_sync(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, DaemonError> {
    use std::io::Read;
    reject_if_symlink(path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(DaemonError::QuarantineRejected(format!(
            "updater metadata path is not a regular file: {}",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(DaemonError::QuarantineRejected(format!(
            "updater metadata file exceeds {max_bytes} byte cap: {}",
            path.display()
        )));
    }
    let mut out = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut out)?;
    if out.len() as u64 > max_bytes {
        return Err(DaemonError::QuarantineRejected(format!(
            "updater metadata file exceeded {max_bytes} byte cap during read: {}",
            path.display()
        )));
    }
    Ok(out)
}

pub(crate) fn verify_staged_update_sync(
    state_dir: &Path,
    version: &str,
    expected_sha256: &str,
    expected_size_bytes: u64,
) -> Result<StagedUpdate, DaemonError> {
    use std::io::Read;
    validate_safe_version(version)?;
    if !is_lowercase_hex(expected_sha256, 64) {
        return Err(DaemonError::QuarantineRejected(
            "expected sha256 must be 64 lowercase hex chars".into(),
        ));
    }
    let updates_root = state_dir.join(UPDATES_DIR_NAME);
    reject_if_symlink(&updates_root)?;
    let version_dir = updates_root.join(version);
    reject_if_symlink(&version_dir)?;

    let meta_path = version_dir.join(METADATA_FILE_NAME);
    let final_path = version_dir.join(ARTIFACT_FILE_NAME);
    reject_if_symlink(&meta_path)?;
    reject_if_symlink(&final_path)?;

    let raw_meta = read_file_bounded_nofollow_sync(&meta_path, MAX_METADATA_BYTES).map_err(
        |err| match err {
            DaemonError::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
                DaemonError::QuarantineRejected(format!(
                    "staged update metadata missing for version {version}"
                ))
            }
            other => other,
        },
    )?;
    let mut staged: StagedUpdate = serde_json::from_slice(&raw_meta).map_err(|err| {
        DaemonError::QuarantineRejected(format!("corrupt staged.json for {version}: {err}"))
    })?;
    if staged.version != version
        || !constant_time_eq_hex(&staged.sha256, expected_sha256)
        || staged.size_bytes != expected_size_bytes
    {
        return Err(DaemonError::QuarantineRejected(format!(
            "staged metadata mismatch for version {version}"
        )));
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let mut file = opts.open(&final_path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            DaemonError::QuarantineRejected(format!(
                "staged artifact binary missing for version {version}"
            ))
        } else {
            DaemonError::Io(err)
        }
    })?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(DaemonError::QuarantineRejected(
            "staged artifact path is not a regular file".into(),
        ));
    }
    if meta.len() != expected_size_bytes {
        return Err(DaemonError::QuarantineRejected(format!(
            "staged artifact size mismatch: expected {expected_size_bytes}, found {}",
            meta.len()
        )));
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_READ_BUF_BYTES];
    let mut actual_len = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        actual_len = actual_len.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    if actual_len != expected_size_bytes {
        return Err(DaemonError::QuarantineRejected(format!(
            "staged artifact length changed during verification: expected {expected_size_bytes}, read {actual_len}"
        )));
    }
    let actual_sha256 = hex::encode(hasher.finalize());
    if !constant_time_eq_hex(&actual_sha256, expected_sha256) {
        return Err(DaemonError::QuarantineRejected(format!(
            "staged artifact digest verification failed: expected {expected_sha256}, got {actual_sha256}"
        )));
    }
    staged.artifact_path = final_path;
    staged.metadata_path = meta_path;
    Ok(staged)
}

#[doc(hidden)]
pub async fn read_file_bounded_nofollow(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, DaemonError> {
    let file = open_readonly_nofollow(path).await?;
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return Err(DaemonError::QuarantineRejected(format!(
            "updater metadata path is not a regular file: {}",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(DaemonError::QuarantineRejected(format!(
            "updater metadata file exceeds {max_bytes} byte cap: {}",
            path.display()
        )));
    }
    let mut out = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut out).await?;
    if out.len() as u64 > max_bytes {
        return Err(DaemonError::QuarantineRejected(format!(
            "updater metadata file exceeded {max_bytes} byte cap during read: {}",
            path.display()
        )));
    }
    Ok(out)
}

async fn open_readonly_nofollow(path: &Path) -> Result<tokio::fs::File, DaemonError> {
    reject_if_symlink(path)?;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    Ok(opts.open(path).await?)
}

async fn hash_file_streaming(path: &Path) -> Result<(u64, String), DaemonError> {
    let mut file = open_readonly_nofollow(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_READ_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    Ok((total, hex::encode(hasher.finalize())))
}

async fn open_part_fresh(path: &Path) -> Result<tokio::fs::File, DaemonError> {
    reject_if_symlink(path)?;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let file = opts.open(path).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .await?;
    }
    Ok(file)
}

async fn open_part_for_resume(path: &Path) -> Result<tokio::fs::File, DaemonError> {
    reject_if_symlink(path)?;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    Ok(opts.open(path).await?)
}

fn constant_time_eq_hex(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn emit_progress(
    tx: Option<&watch::Sender<StageProgress>>,
    downloaded_bytes: u64,
    total_bytes: u64,
) {
    if let Some(tx) = tx {
        let _ = tx.send(StageProgress {
            downloaded_bytes,
            total_bytes,
        });
    }
}

#[cfg(test)]
mod tests;
