// SPDX-License-Identifier: AGPL-3.0-only
//! Artifact fetch streaming (`ArtifactService.FetchArtifact`).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use akort_proto::{MAX_ARTIFACT_CHUNK_BYTES, v1, validate_sha256};
use sha2::{Digest, Sha256};
use tokio_stream::Stream;
use tonic::Status;

use crate::authz::{self, ReadScope};
use crate::daemon::{Actor, AkortDaemon};
use crate::plan_engine::verify::{MANIFEST_MEDIA_TYPE, VerifyConfig};
use crate::state::ref_id;

/// Maximum artifact payload size served by `FetchArtifact`.
pub const MAX_FETCH_ARTIFACT_BYTES: u64 = 16 * 1024 * 1024;

const MAX_ARTIFACT_ID_BYTES: usize = 256;

pub type ArtifactChunkStream =
    Pin<Box<dyn Stream<Item = Result<v1::ArtifactChunk, Status>> + Send + 'static>>;

enum DiskStoreKind {
    VerifyManifest,
    ArtifactBlob,
}

enum ArtifactSource {
    Inline {
        bytes: Vec<u8>,
        stored_sha256: Option<String>,
        declared_size: u64,
    },
    Disk {
        kind: DiskStoreKind,
        expected_hex: String,
        declared_size: u64,
    },
}

fn canonical_sha256(digest: &str) -> Option<String> {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    validate_sha256("digest", hex).ok().map(|()| hex.to_owned())
}

fn validate_request(
    daemon: &AkortDaemon,
    request: &v1::FetchArtifactRequest,
) -> Result<(), Status> {
    if request.artifact_id.is_empty()
        || request.artifact_id.len() > MAX_ARTIFACT_ID_BYTES
        || request.artifact_id.chars().any(char::is_control)
    {
        return Err(Status::invalid_argument(
            "artifact_id must be 1..=256 non-control bytes",
        ));
    }
    if let Some(target) = request.target.as_ref()
        && !target.environment_id.is_empty()
        && target.environment_id != daemon.environment_id()
    {
        return Err(Status::not_found(format!(
            "environment {} is not served by this host",
            target.environment_id
        )));
    }
    if !request.expected_sha256.is_empty()
        && validate_sha256("expected_sha256", &request.expected_sha256).is_err()
    {
        return Err(Status::invalid_argument(
            "expected_sha256 must be 64 lowercase hex characters",
        ));
    }
    Ok(())
}

/// Streams a single authorized artifact in chunks bounded by [`MAX_ARTIFACT_CHUNK_BYTES`].
/// Request fields never touch a filesystem path: lookup is strictly by opaque projection ID,
/// and disk-backed artifacts are resolved solely from their stored SHA-256 digest under the
/// daemon's trusted store root.
pub async fn fetch_artifact(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::FetchArtifactRequest,
) -> Result<ArtifactChunkStream, Status> {
    fetch_artifact_with_verify_config(daemon, actor, request, &VerifyConfig::default()).await
}

/// Like [`fetch_artifact`], resolving verification manifests against `verify`'s trusted
/// resolved `manifest_root` (falling back to `$STATE_DIR/verify/manifests` when unset).
pub async fn fetch_artifact_with_verify_config(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::FetchArtifactRequest,
    verify: &VerifyConfig,
) -> Result<ArtifactChunkStream, Status> {
    validate_request(daemon, request)?;

    let artifact_id = request.artifact_id.clone();
    let scope = ReadScope::Artifacts {
        artifact_id: Some(artifact_id.clone()),
        mission_id: request
            .target
            .as_ref()
            .and_then(|target| target.mission_id.clone()),
    };

    let source = daemon
        .read_visible(actor, scope, move |state, viewer| {
            let Some(artifact) = state.get::<v1::Artifact>(&artifact_id) else {
                return Err(Status::not_found("artifact not found"));
            };
            if !authz::agent_can_see_artifact(state, viewer, artifact) {
                return Err(Status::permission_denied("artifact outside caller scope"));
            }
            if artifact.size_bytes > MAX_FETCH_ARTIFACT_BYTES {
                return Err(Status::resource_exhausted(
                    "artifact exceeds maximum fetch size",
                ));
            }
            let stored_sha256 = canonical_sha256(&artifact.digest);
            let declared_size = artifact.size_bytes;

            let prefix = format!("{artifact_id}/");
            let mut chunks: Vec<&v1::Chunk> = state
                .tables
                .chunks
                .values()
                .filter(|chunk| {
                    let id = ref_id(&chunk.r#ref);
                    id == artifact_id || id.starts_with(&prefix)
                })
                .collect();

            if !chunks.is_empty() {
                for chunk in &chunks {
                    if !authz::chunk_readable(state, viewer, chunk) {
                        return Err(Status::permission_denied(
                            "artifact chunk outside caller scope",
                        ));
                    }
                }
                chunks.sort_by_key(|chunk| chunk.ordinal);
                let mut total: u64 = 0;
                for (expected_ordinal, chunk) in chunks.iter().enumerate() {
                    if chunk.ordinal != expected_ordinal as u64 {
                        return Err(Status::data_loss("artifact chunks are not contiguous"));
                    }
                    total = total
                        .checked_add(chunk.data.len() as u64)
                        .ok_or_else(|| Status::resource_exhausted("artifact size overflow"))?;
                    if total > MAX_FETCH_ARTIFACT_BYTES {
                        return Err(Status::resource_exhausted(
                            "artifact exceeds maximum fetch size",
                        ));
                    }
                }
                let mut bytes = Vec::with_capacity(total as usize);
                for chunk in chunks {
                    bytes.extend_from_slice(&chunk.data);
                }
                return Ok(ArtifactSource::Inline {
                    bytes,
                    stored_sha256,
                    declared_size,
                });
            }

            let Some(expected_hex) = stored_sha256 else {
                return if declared_size == 0 {
                    Err(Status::not_found("artifact bytes not found"))
                } else {
                    Err(Status::data_loss(
                        "artifact has no verifiable content digest",
                    ))
                };
            };
            let kind = if artifact.media_type == MANIFEST_MEDIA_TYPE {
                DiskStoreKind::VerifyManifest
            } else {
                DiskStoreKind::ArtifactBlob
            };
            Ok(ArtifactSource::Disk {
                kind,
                expected_hex,
                declared_size,
            })
        })
        .await??;

    let (bytes, stored_sha256, declared_size) = match source {
        ArtifactSource::Inline {
            bytes,
            stored_sha256,
            declared_size,
        } => (bytes, stored_sha256, declared_size),
        ArtifactSource::Disk {
            kind,
            expected_hex,
            declared_size,
        } => {
            let (store_root, store_segments): (PathBuf, &'static [&'static str]) = match kind {
                DiskStoreKind::VerifyManifest => match verify.manifest_root.as_deref() {
                    Some(custom_root) => (custom_root.to_path_buf(), &["sha256"]),
                    None => (
                        daemon.state_dir().to_path_buf(),
                        &["verify", "manifests", "sha256"],
                    ),
                },
                DiskStoreKind::ArtifactBlob => {
                    (daemon.state_dir().to_path_buf(), &["artifacts", "sha256"])
                }
            };
            let leaf = expected_hex.clone();
            let bytes = tokio::task::spawn_blocking(move || {
                read_store_blob(&store_root, store_segments, &leaf)
            })
            .await
            .map_err(|_| Status::internal("artifact read worker aborted"))??;
            (bytes, Some(expected_hex), declared_size)
        }
    };

    let total_bytes = bytes.len() as u64;
    if declared_size != 0 && declared_size != total_bytes {
        return Err(Status::data_loss("artifact size mismatch"));
    }
    let sha256 = hex::encode(Sha256::digest(&bytes));
    if stored_sha256
        .as_deref()
        .is_some_and(|expected| expected != sha256)
    {
        return Err(Status::data_loss("artifact digest mismatch"));
    }
    if !request.expected_sha256.is_empty() && request.expected_sha256 != sha256 {
        return Err(Status::failed_precondition("artifact sha256 mismatch"));
    }
    if request.offset > total_bytes {
        return Err(Status::out_of_range("offset exceeds artifact size"));
    }

    let mut cursor = request.offset as usize;
    let mut done = false;
    let stream = tokio_stream::iter(std::iter::from_fn(move || {
        if done {
            return None;
        }
        if cursor == bytes.len() {
            done = true;
            return Some(Ok(v1::ArtifactChunk {
                offset: total_bytes,
                data: Vec::new(),
                final_chunk: true,
                total_bytes,
                sha256: sha256.clone(),
            }));
        }
        let end = (cursor + MAX_ARTIFACT_CHUNK_BYTES).min(bytes.len());
        let chunk_offset = cursor as u64;
        let data = bytes[cursor..end].to_vec();
        cursor = end;
        let final_chunk = cursor == bytes.len();
        if final_chunk {
            done = true;
        }
        Some(Ok(v1::ArtifactChunk {
            offset: chunk_offset,
            data,
            final_chunk,
            total_bytes,
            sha256: sha256.clone(),
        }))
    }));

    Ok(Box::pin(stream))
}

/// Why a content-addressed store read failed; each variant keeps the exact [`Status`] code callers rely on.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
enum StoreBlobError {
    NotFound(&'static str),
    Denied(&'static str),
    TooLarge,
    DataLoss(&'static str),
    #[cfg(not(unix))]
    Unsupported(&'static str),
}

const TOO_LARGE_MESSAGE: &str = "artifact exceeds maximum fetch size";

impl From<StoreBlobError> for Status {
    fn from(error: StoreBlobError) -> Self {
        match error {
            StoreBlobError::NotFound(message) => Status::not_found(message),
            StoreBlobError::Denied(message) => Status::permission_denied(message),
            StoreBlobError::TooLarge => Status::resource_exhausted(TOO_LARGE_MESSAGE),
            StoreBlobError::DataLoss(message) => Status::data_loss(message),
            #[cfg(not(unix))]
            StoreBlobError::Unsupported(message) => Status::unimplemented(message),
        }
    }
}

impl From<StoreBlobError> for std::io::Error {
    fn from(error: StoreBlobError) -> Self {
        match error {
            StoreBlobError::NotFound(message) => Self::new(ErrorKind::NotFound, message),
            StoreBlobError::Denied(message) => Self::new(ErrorKind::PermissionDenied, message),
            StoreBlobError::TooLarge => Self::new(ErrorKind::InvalidInput, TOO_LARGE_MESSAGE),
            StoreBlobError::DataLoss(message) => Self::other(message),
            #[cfg(not(unix))]
            StoreBlobError::Unsupported(message) => Self::new(ErrorKind::Unsupported, message),
        }
    }
}

#[cfg(windows)]
impl From<win_fs::WinFsError> for StoreBlobError {
    fn from(error: win_fs::WinFsError) -> Self {
        use win_fs::WinFsError;

        match error {
            WinFsError::Empty => Self::NotFound("artifact store unavailable"),
            WinFsError::NotFound => Self::NotFound("artifact bytes not found"),
            WinFsError::Traversal | WinFsError::BadSegment => {
                Self::Denied("artifact store root must not contain parent traversal")
            }
            WinFsError::Symlink | WinFsError::NotDir => {
                Self::Denied("artifact store symlink or non-directory refused")
            }
            WinFsError::NotFile => Self::Denied("target path is not a regular file"),
            WinFsError::Unsupported => {
                Self::Unsupported("artifact store filesystem identity unavailable")
            }
            WinFsError::Io(_) => Self::DataLoss("artifact store entry unreadable"),
        }
    }
}

fn is_valid_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Durably writes an immutable content-addressed `$STATE_DIR/artifacts/sha256/<hex>` blob and returns the
/// lowercase SHA-256 `<hex>`. Symlinks, reparse points and non-directories in the store path are refused.
pub fn write_artifact_blob(state_dir: &Path, bytes: &[u8]) -> std::io::Result<String> {
    if state_dir.as_os_str().is_empty() {
        return Err(std::io::Error::new(
            ErrorKind::NotFound,
            "artifact store unavailable",
        ));
    }
    if bytes.len() as u64 > MAX_FETCH_ARTIFACT_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            TOO_LARGE_MESSAGE,
        ));
    }
    let hex = hex::encode(Sha256::digest(bytes));
    write_blob_to_store(state_dir, bytes, &hex)?;
    Ok(hex)
}

pub(crate) fn store_artifact_blob(state_dir: &Path, bytes: &[u8]) -> std::io::Result<String> {
    write_artifact_blob(state_dir, bytes)
}

/// Reads `$STATE_DIR/artifacts/sha256/<digest_hex>`, refusing symlinks, reparse points, non-regular
/// files and blobs above [`MAX_FETCH_ARTIFACT_BYTES`]. A malformed digest is `InvalidInput`.
pub fn read_artifact_blob(state_dir: &Path, digest_hex: &str) -> std::io::Result<Vec<u8>> {
    if !is_valid_sha256_hex(digest_hex) {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "digest must be 64 lowercase hex characters",
        ));
    }
    Ok(read_store_blob_bytes(
        state_dir,
        &["artifacts", "sha256"],
        digest_hex,
    )?)
}

fn read_store_blob(
    store_root: &Path,
    store_segments: &[&str],
    digest_hex: &str,
) -> Result<Vec<u8>, Status> {
    Ok(read_store_blob_bytes(
        store_root,
        store_segments,
        digest_hex,
    )?)
}

/// Reads the already-opened blob, enforcing the cap by metadata size and by a bounded read.
#[cfg(any(unix, windows))]
fn read_capped(file: std::fs::File, size: u64) -> Result<Vec<u8>, StoreBlobError> {
    use std::io::Read;

    if size > MAX_FETCH_ARTIFACT_BYTES {
        return Err(StoreBlobError::TooLarge);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or_default());
    file.take(MAX_FETCH_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| match err.kind() {
            ErrorKind::NotFound => StoreBlobError::NotFound("artifact bytes not found"),
            _ => StoreBlobError::DataLoss("artifact read failed"),
        })?;
    if bytes.len() as u64 > MAX_FETCH_ARTIFACT_BYTES {
        return Err(StoreBlobError::TooLarge);
    }
    Ok(bytes)
}

#[cfg(unix)]
fn write_blob_to_store(state_dir: &Path, bytes: &[u8], hex: &str) -> std::io::Result<()> {
    use std::io::Write;

    use rustix::fs::{Mode, OFlags, fsync, mkdirat, openat, renameat, unlinkat};

    let mut dir = open_root_nofollow_from(rustix::fs::CWD, state_dir)?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for segment in ["artifacts", "sha256"] {
        match mkdirat(&dir, segment, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(err) => return Err(err.into()),
        }
        dir = openat(&dir, segment, dir_flags, Mode::empty()).map_err(|err| match err {
            rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR => std::io::Error::new(
                ErrorKind::PermissionDenied,
                "artifact store symlink or non-directory refused",
            ),
            other => other.into(),
        })?;
    }
    let temp = temp_blob_name()?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = openat(&dir, temp.as_str(), flags, Mode::from_raw_mode(0o600))?;
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::from(fd);
        file.write_all(bytes)?;
        file.sync_all()?;
        renameat(&dir, temp.as_str(), &dir, hex)?;
        Ok(fsync(&dir)?)
    })();
    if written.is_err() {
        let _ = unlinkat(&dir, temp.as_str(), rustix::fs::AtFlags::empty());
    }
    written
}

#[cfg(windows)]
fn write_blob_to_store(state_dir: &Path, bytes: &[u8], hex: &str) -> std::io::Result<()> {
    let (mut current, mut held_dirs) = win_fs::open_root_chain(state_dir)?;
    let root_index = held_dirs.len() - 1;
    for segment in ["artifacts", "sha256"] {
        current = win_fs::ensure_pinned_child_dir(&mut held_dirs, root_index, &current, segment)?;
    }
    let temp = temp_blob_name()?;
    Ok(win_fs::atomic_write_in_pinned_dir(
        &held_dirs, root_index, &current, &temp, hex, bytes,
    )?)
}

#[cfg(not(any(unix, windows)))]
fn write_blob_to_store(_state_dir: &Path, _bytes: &[u8], _hex: &str) -> std::io::Result<()> {
    Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "disk-backed artifact writes require OS handle containment on this platform",
    ))
}

#[cfg(any(unix, windows))]
fn temp_blob_name() -> std::io::Result<String> {
    let mut nonce = [0u8; 16];
    rand::TryRngCore::try_fill_bytes(&mut rand::rngs::OsRng, &mut nonce)
        .map_err(|err| std::io::Error::other(format!("os csprng failed: {err}")))?;
    Ok(format!(
        ".tmp-{}-{}",
        std::process::id(),
        hex::encode(nonce)
    ))
}

/// Walks `store_root` component-by-component using `O_NOFOLLOW | O_DIRECTORY` without any
/// pre-check `symlink_metadata` or `canonicalize`. Supports both absolute paths (from `/`) and
/// relative paths (from `base`, e.g. `AT_FDCWD` when `akortd` runs with a relative `--state-dir`),
/// always refusing `..` parent traversal and symlinks in any component.
#[cfg(unix)]
fn open_root_nofollow_from(
    base: rustix::fd::BorrowedFd<'_>,
    store_root: &Path,
) -> Result<std::os::fd::OwnedFd, StoreBlobError> {
    use std::path::Component;

    use rustix::fs::{Mode, OFlags, openat};

    if store_root.as_os_str().is_empty() {
        return Err(StoreBlobError::NotFound("artifact store unavailable"));
    }
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let start_path = if store_root.is_absolute() { "/" } else { "." };
    let mut dir = openat(base, start_path, dir_flags, Mode::empty())
        .map_err(|_| StoreBlobError::DataLoss("artifact store root unreadable"))?;
    for component in store_root.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => {
                dir = match openat(&dir, name, dir_flags, Mode::empty()) {
                    Ok(fd) => fd,
                    Err(rustix::io::Errno::NOENT) => {
                        return Err(StoreBlobError::NotFound("artifact bytes not found"));
                    }
                    Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
                        return Err(StoreBlobError::Denied(
                            "artifact store symlink or non-directory refused",
                        ));
                    }
                    Err(_) => {
                        return Err(StoreBlobError::DataLoss(
                            "artifact store directory unreadable",
                        ));
                    }
                };
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(StoreBlobError::Denied(
                    "artifact store root must not contain parent traversal",
                ));
            }
        }
    }
    Ok(dir)
}

#[cfg(unix)]
fn read_store_blob_bytes(
    store_root: &Path,
    store_segments: &[&str],
    digest_hex: &str,
) -> Result<Vec<u8>, StoreBlobError> {
    read_store_blob_bytes_from(rustix::fs::CWD, store_root, store_segments, digest_hex)
}

#[cfg(unix)]
fn read_store_blob_bytes_from(
    base: rustix::fd::BorrowedFd<'_>,
    store_root: &Path,
    store_segments: &[&str],
    digest_hex: &str,
) -> Result<Vec<u8>, StoreBlobError> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};

    if store_root.as_os_str().is_empty() {
        return Err(StoreBlobError::NotFound("artifact store unavailable"));
    }
    if !is_valid_sha256_hex(digest_hex) {
        return Err(StoreBlobError::DataLoss("malformed stored artifact digest"));
    }
    let mut dir = open_root_nofollow_from(base, store_root)?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for segment in store_segments {
        dir = match openat(&dir, *segment, dir_flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => {
                return Err(StoreBlobError::NotFound("artifact bytes not found"));
            }
            Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
                return Err(StoreBlobError::Denied(
                    "artifact store symlink or non-directory refused",
                ));
            }
            Err(_) => {
                return Err(StoreBlobError::DataLoss(
                    "artifact store directory unreadable",
                ));
            }
        };
    }

    let file_flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = match openat(&dir, digest_hex, file_flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => {
            return Err(StoreBlobError::NotFound("artifact bytes not found"));
        }
        Err(rustix::io::Errno::LOOP) => {
            return Err(StoreBlobError::Denied("artifact store symlink refused"));
        }
        Err(_) => return Err(StoreBlobError::DataLoss("artifact store entry unreadable")),
    };
    let stat = fstat(&fd).map_err(|_| StoreBlobError::DataLoss("artifact stat failed"))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(StoreBlobError::Denied(
            "artifact store entry is not a regular file",
        ));
    }
    read_capped(
        std::fs::File::from(fd),
        u64::try_from(stat.st_size).unwrap_or(u64::MAX),
    )
}

#[cfg(windows)]
fn read_store_blob_bytes(
    store_root: &Path,
    store_segments: &[&str],
    digest_hex: &str,
) -> Result<Vec<u8>, StoreBlobError> {
    if store_root.as_os_str().is_empty() {
        return Err(StoreBlobError::NotFound("artifact store unavailable"));
    }
    if !is_valid_sha256_hex(digest_hex) {
        return Err(StoreBlobError::DataLoss("malformed stored artifact digest"));
    }
    let (mut current, mut held_dirs) = win_fs::open_root_chain(store_root)?;
    let root_index = held_dirs.len() - 1;
    for segment in store_segments {
        win_fs::validate_single_segment(segment)?;
        current = win_fs::verbatim_child(&current, segment.as_ref());
        held_dirs.push(win_fs::open_pinned_dir(&current)?);
    }
    let file = win_fs::open_pinned_file(&win_fs::verbatim_child(&current, digest_hex.as_ref()))?;
    if win_fs::is_reparse_point(&file)? {
        return Err(StoreBlobError::Denied("artifact store symlink refused"));
    }
    let meta = file
        .metadata()
        .map_err(|_| StoreBlobError::DataLoss("artifact stat failed"))?;
    if !meta.is_file() {
        return Err(StoreBlobError::Denied(
            "artifact store entry is not a regular file",
        ));
    }
    if meta.len() > MAX_FETCH_ARTIFACT_BYTES {
        return Err(StoreBlobError::TooLarge);
    }
    win_fs::verify_contained(&held_dirs, root_index, &file)?;
    read_capped(file, meta.len())
}

#[cfg(not(any(unix, windows)))]
fn read_store_blob_bytes(
    _store_root: &Path,
    _store_segments: &[&str],
    _digest_hex: &str,
) -> Result<Vec<u8>, StoreBlobError> {
    Err(StoreBlobError::Unsupported(
        "disk-backed artifact reads require OS handle containment on this platform",
    ))
}

/// True only for an unredirected volume root (`\\?\X:\`) or share root (`\\?\UNC\server\share[\]`), which rejects `SUBST` subdirectories.
#[cfg(any(windows, test))]
fn is_volume_root_canonical(canonical: &Path) -> bool {
    let Some(text) = canonical.to_str() else {
        return false;
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        let rest = rest.strip_suffix('\\').unwrap_or(rest);
        let mut parts = rest.split('\\');
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        !server.is_empty() && !share.is_empty() && parts.next().is_none()
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
    } else {
        false
    }
}

/// Handle-pinned containment building blocks shared with `docs`: every ancestor is opened without
/// following reparse points and held open (no `FILE_SHARE_DELETE`), so a verified path cannot be swapped.
#[cfg(windows)]
pub(crate) mod win_fs {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::path::{Component, Path, PathBuf};

    #[derive(Debug)]
    pub(crate) enum WinFsError {
        Empty,
        Traversal,
        BadSegment,
        Symlink,
        NotDir,
        NotFile,
        NotFound,
        Unsupported,
        Io(std::io::Error),
    }

    impl From<WinFsError> for std::io::Error {
        fn from(error: WinFsError) -> Self {
            use std::io::ErrorKind;

            match error {
                WinFsError::Empty => Self::new(ErrorKind::NotFound, "artifact store unavailable"),
                WinFsError::NotFound => Self::new(ErrorKind::NotFound, "artifact path not found"),
                WinFsError::Traversal | WinFsError::BadSegment => Self::new(
                    ErrorKind::PermissionDenied,
                    "artifact store path must be plain names without traversal",
                ),
                WinFsError::Symlink | WinFsError::NotDir => Self::new(
                    ErrorKind::PermissionDenied,
                    "artifact store symlink or non-directory refused",
                ),
                WinFsError::NotFile => Self::new(
                    ErrorKind::PermissionDenied,
                    "target path is not a regular file",
                ),
                WinFsError::Unsupported => Self::new(
                    ErrorKind::Unsupported,
                    "artifact store filesystem identity unavailable",
                ),
                WinFsError::Io(error) => error,
            }
        }
    }

    pub(crate) fn is_not_found(error: &std::io::Error) -> bool {
        use windows_sys::Win32::Foundation::{ERROR_DIRECTORY, ERROR_PATH_NOT_FOUND};

        let codes = [ERROR_PATH_NOT_FOUND as i32, ERROR_DIRECTORY as i32];
        error.kind() == std::io::ErrorKind::NotFound
            || error
                .raw_os_error()
                .is_some_and(|code| codes.contains(&code))
    }

    fn io(error: std::io::Error) -> WinFsError {
        if is_not_found(&error) {
            WinFsError::NotFound
        } else {
            WinFsError::Io(error)
        }
    }

    /// Opens `path` itself (never a reparse target) with `access`, sharing read/write but not delete so the
    /// handle pins its name.
    pub(crate) fn open_pinned(path: &Path, access: u32) -> Result<File, WinFsError> {
        use std::os::windows::fs::OpenOptionsExt;

        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };

        std::fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(io)
    }

    pub(crate) fn open_pinned_file(path: &Path) -> Result<File, WinFsError> {
        use windows_sys::Win32::Foundation::GENERIC_READ;

        open_pinned(path, GENERIC_READ)
    }

    pub(crate) fn is_reparse_point(file: &File) -> Result<bool, WinFsError> {
        use std::os::windows::fs::MetadataExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        let meta = file.metadata().map_err(io)?;
        Ok(meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }

    /// `FILE_TRAVERSE` (== `FILE_EXECUTE`) already counts as read access in `IoCheckShareAccess`, so withholding
    /// `FILE_SHARE_DELETE` still blocks rename and delete without `FILE_LIST_DIRECTORY`.
    pub(crate) fn open_pinned_dir(path: &Path) -> Result<File, WinFsError> {
        use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_TRAVERSE};

        let dir = open_pinned(path, FILE_TRAVERSE | FILE_READ_ATTRIBUTES)?;
        if is_reparse_point(&dir)? {
            return Err(WinFsError::Symlink);
        }
        if !dir.metadata().map_err(io)?.is_dir() {
            return Err(WinFsError::NotDir);
        }
        Ok(dir)
    }

    pub(crate) fn file_identity(file: &File) -> Result<(u64, u64), WinFsError> {
        let info = winapi_util::file::information(file).map_err(io)?;
        let (serial, index) = (info.volume_serial_number(), info.file_index());
        if !crate::routing::accounts::is_unique_file_id(serial, index) {
            return Err(WinFsError::Unsupported);
        }
        Ok((serial, index))
    }

    /// The `(volume, file index)` of the object at `path` itself, opened without following a reparse point.
    pub(crate) fn path_identity(path: &Path) -> Result<(u64, u64), WinFsError> {
        use std::os::windows::fs::OpenOptionsExt;

        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };

        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(io)?;
        file_identity(&file)
    }

    /// Splits an absolute disk or UNC path into a verbatim root (`\\?\C:\`, `\\?\UNC\server\share\`) and validated names.
    pub(crate) fn to_verbatim(absolute: &Path) -> Result<(OsString, Vec<OsString>), WinFsError> {
        use std::os::windows::ffi::OsStrExt;
        use std::path::Prefix;

        let has_separator = |name: &OsStr| {
            name.encode_wide()
                .any(|unit| unit == u16::from(b'/') || unit == u16::from(b'\\'))
        };
        let mut components = absolute.components().peekable();
        let (mut root, share_root) = match components.next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => (
                    OsString::from(format!(r"\\?\{}:", char::from(drive))),
                    false,
                ),
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    if server.is_empty()
                        || share.is_empty()
                        || has_separator(server)
                        || has_separator(share)
                    {
                        return Err(WinFsError::Unsupported);
                    }
                    let mut unc = OsString::from(r"\\?\UNC\");
                    unc.push(server);
                    unc.push(r"\");
                    unc.push(share);
                    (unc, true)
                }
                Prefix::DeviceNS(_) | Prefix::Verbatim(_) => return Err(WinFsError::Unsupported),
            },
            _ => return Err(WinFsError::Unsupported),
        };
        // A share is always rooted, but `\\?\UNC\server\share` without a trailing `\` yields no `RootDir`.
        if components.next_if_eq(&Component::RootDir).is_none() && !share_root {
            return Err(WinFsError::Unsupported);
        }
        root.push(r"\");
        let mut names = Vec::new();
        for component in components {
            match component {
                Component::Normal(name) if has_separator(name) => {
                    return Err(WinFsError::BadSegment);
                }
                Component::Normal(name) => names.push(name.to_owned()),
                Component::CurDir => return Err(WinFsError::BadSegment),
                Component::ParentDir => return Err(WinFsError::Traversal),
                Component::Prefix(_) | Component::RootDir => return Err(WinFsError::Unsupported),
            }
        }
        Ok((root, names))
    }

    /// Appends one validated name by string concatenation, so std's `PathBuf::push` never reparses a verbatim path.
    pub(crate) fn verbatim_child(parent: &Path, name: &OsStr) -> PathBuf {
        use std::os::windows::ffi::OsStrExt;

        let mut child = parent.as_os_str().to_owned();
        if parent.as_os_str().encode_wide().last() != Some(u16::from(b'\\')) {
            child.push(r"\");
        }
        child.push(name);
        child.into()
    }

    /// Exactly one plain path component: no separators, `:` (drive-relative names, NTFS streams), `.` or `..`.
    pub(crate) fn validate_single_segment(segment: &str) -> Result<(), WinFsError> {
        if segment.is_empty() {
            return Err(WinFsError::Empty);
        }
        if segment == ".." {
            return Err(WinFsError::Traversal);
        }
        if segment == "." || segment.contains(['\0', '/', '\\', ':']) {
            return Err(WinFsError::BadSegment);
        }
        let mut components = Path::new(segment).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(name)), None) if name == segment => Ok(()),
            _ => Err(WinFsError::BadSegment),
        }
    }

    /// Opens and holds every directory from the volume or UNC share root down to `root` (the last entry),
    /// returning the verbatim path of `root`.
    pub(crate) fn open_root_chain(root: &Path) -> Result<(PathBuf, Vec<File>), WinFsError> {
        use std::os::windows::io::AsHandle;
        use std::path::Prefix;

        if root.as_os_str().is_empty() {
            return Err(WinFsError::Empty);
        }
        for component in root.components() {
            match component {
                Component::ParentDir => return Err(WinFsError::Traversal),
                Component::Prefix(prefix) => match prefix.kind() {
                    Prefix::Disk(_)
                    | Prefix::VerbatimDisk(_)
                    | Prefix::UNC(..)
                    | Prefix::VerbatimUNC(..) => {}
                    Prefix::DeviceNS(_) | Prefix::Verbatim(_) => {
                        return Err(WinFsError::Unsupported);
                    }
                },
                Component::RootDir | Component::CurDir | Component::Normal(_) => {}
            }
        }
        // `absolute` also resolves drive-relative (`C:dir`) and rooted (`\dir`) roots; `..` is refused above.
        let absolute = std::path::absolute(root).map_err(io)?;
        let (volume, names) = to_verbatim(&absolute)?;
        let mut current = PathBuf::from(volume);
        let volume_dir = open_pinned_dir(&current)?;
        let canon_volume = crate::ipc::final_path_by_handle(volume_dir.as_handle()).map_err(io)?;
        if !super::is_volume_root_canonical(&canon_volume) {
            return Err(WinFsError::Symlink);
        }
        current = canon_volume;
        let mut held = vec![volume_dir];
        for name in &names {
            current = verbatim_child(&current, name);
            held.push(open_pinned_dir(&current)?);
        }
        Ok((current, held))
    }

    /// Proves `target` lives strictly below the root pinned at `held_dirs[root_index]` and that no pinned
    /// directory was swapped for a reparse point.
    pub(crate) fn verify_contained(
        held_dirs: &[File],
        root_index: usize,
        target: &File,
    ) -> Result<(), WinFsError> {
        use std::os::windows::io::AsHandle;

        for dir in held_dirs {
            if is_reparse_point(dir)? {
                return Err(WinFsError::Symlink);
            }
        }
        let root = held_dirs.get(root_index).ok_or(WinFsError::Empty)?;
        let canon_root = crate::ipc::final_path_by_handle(root.as_handle()).map_err(io)?;
        let canon_target = crate::ipc::final_path_by_handle(target.as_handle()).map_err(io)?;
        if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
            return Err(WinFsError::Symlink);
        }
        if path_identity(&canon_target)? != file_identity(target)?
            || path_identity(&canon_root)? != file_identity(root)?
        {
            return Err(WinFsError::Symlink);
        }
        Ok(())
    }

    /// Creates `segment` under the pinned `parent` if missing, pins it, proves containment, and returns its
    /// verbatim path.
    pub(crate) fn ensure_pinned_child_dir(
        held_dirs: &mut Vec<File>,
        root_index: usize,
        parent: &Path,
        segment: &str,
    ) -> Result<PathBuf, WinFsError> {
        validate_single_segment(segment)?;
        let child = verbatim_child(parent, segment.as_ref());
        let dir = match open_pinned_dir(&child) {
            Err(WinFsError::NotFound) => {
                match std::fs::create_dir(&child) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(io(error)),
                }
                open_pinned_dir(&child)?
            }
            other => other?,
        };
        verify_contained(held_dirs, root_index, &dir)?;
        held_dirs.push(dir);
        Ok(child)
    }

    /// Writes `bytes` to an exclusive temp file in the pinned `dir_path`, then replaces `final_name` with it
    /// while every ancestor stays pinned. The temp file is removed on any failure.
    pub(crate) fn atomic_write_in_pinned_dir(
        held_dirs: &[File],
        root_index: usize,
        dir_path: &Path,
        temp_name: &str,
        final_name: &str,
        bytes: &[u8],
    ) -> Result<(), WinFsError> {
        use std::io::Write;
        use std::os::windows::fs::OpenOptionsExt;

        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };

        validate_single_segment(temp_name)?;
        validate_single_segment(final_name)?;
        let temp_path = verbatim_child(dir_path, temp_name.as_ref());
        let final_path = verbatim_child(dir_path, final_name.as_ref());
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&temp_path)
            .map_err(io)?;
        let replaced = (|| -> Result<(), WinFsError> {
            if is_reparse_point(&file)? {
                return Err(WinFsError::Symlink);
            }
            verify_contained(held_dirs, root_index, &file)?;
            file.write_all(bytes).map_err(io)?;
            file.sync_all().map_err(io)?;
            match open_pinned(&final_path, FILE_READ_ATTRIBUTES) {
                Ok(existing) => {
                    if is_reparse_point(&existing)? {
                        return Err(WinFsError::Symlink);
                    }
                    if !existing.metadata().map_err(io)?.is_file() {
                        return Err(WinFsError::NotFile);
                    }
                    drop(existing);
                }
                Err(WinFsError::NotFound) => {}
                Err(error) => return Err(error),
            }
            drop(file);
            crate::ipc::move_replace(&temp_path, &final_path).map_err(io)
        })();
        if replaced.is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        replaced
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::fd::AsFd;
    use std::path::Path;

    use sha2::{Digest, Sha256};
    use tonic::Code;

    use super::{
        open_root_nofollow_from, read_store_blob, read_store_blob_bytes_from, store_artifact_blob,
    };
    use crate::harness::session_store::test_support::TempDir;

    fn read_store_blob_from(
        base: std::os::fd::BorrowedFd<'_>,
        store_root: &Path,
        store_segments: &[&str],
        digest_hex: &str,
    ) -> Result<Vec<u8>, tonic::Status> {
        Ok(read_store_blob_bytes_from(
            base,
            store_root,
            store_segments,
            digest_hex,
        )?)
    }

    #[test]
    fn relative_store_root_opens_with_nofollow_and_blocks_parent_traversal_and_symlinks() {
        // CWD-relative directory opens cleanly without requiring an absolute path.
        assert!(open_root_nofollow_from(rustix::fs::CWD, Path::new("src")).is_ok());
        assert!(open_root_nofollow_from(rustix::fs::CWD, Path::new("./src")).is_ok());
        assert_eq!(
            tonic::Status::from(
                open_root_nofollow_from(rustix::fs::CWD, Path::new("../akort-daemon")).unwrap_err()
            )
            .code(),
            Code::PermissionDenied
        );

        let base = TempDir::new("artifact-rel-root");
        let manifests = base.0.join("rel/manifests/sha256");
        std::fs::create_dir_all(&manifests).expect("create relative manifest store");
        let payload = b"relative-root manifest payload".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));
        std::fs::write(manifests.join(&sha), &payload).expect("write manifest");

        let base_dir = std::fs::File::open(&base.0).expect("open temp base");
        let read = read_store_blob_from(
            base_dir.as_fd(),
            Path::new("rel/manifests"),
            &["sha256"],
            &sha,
        )
        .expect("relative store root must read verified blob");
        assert_eq!(read, payload);

        // Parent traversal in a relative root is refused.
        let parent_err = read_store_blob_from(
            base_dir.as_fd(),
            Path::new("rel/../rel/manifests"),
            &["sha256"],
            &sha,
        )
        .unwrap_err();
        assert_eq!(parent_err.code(), Code::PermissionDenied);

        // Symlink inside a relative root path is refused without following.
        std::os::unix::fs::symlink(base.0.join("rel"), base.0.join("sym-rel"))
            .expect("create relative symlink");
        let sym_err = read_store_blob_from(
            base_dir.as_fd(),
            Path::new("sym-rel/manifests"),
            &["sha256"],
            &sha,
        )
        .unwrap_err();
        assert_eq!(sym_err.code(), Code::PermissionDenied);
    }

    #[test]
    fn store_blob_round_trips_and_rewrites_identical_content() {
        let state = TempDir::new("artifact-store-write");
        let payload = b"design snapshot".to_vec();
        let hex = store_artifact_blob(&state.0, &payload).expect("first write");
        assert_eq!(
            store_artifact_blob(&state.0, &payload).expect("same content"),
            hex
        );
        let read = read_store_blob(&state.0, &["artifacts", "sha256"], &hex).expect("read back");
        assert_eq!(read, payload);
        let leftovers = std::fs::read_dir(state.0.join("artifacts/sha256"))
            .expect("store dir")
            .filter(|entry| {
                entry
                    .as_ref()
                    .is_ok_and(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            })
            .count();
        assert_eq!(leftovers, 0, "no temp files survive a successful write");
    }

    #[test]
    fn store_blob_refuses_a_symlinked_store_without_writing_through_it() {
        let state = TempDir::new("artifact-store-symlink");
        let outside = TempDir::new("artifact-store-outside");
        std::os::unix::fs::symlink(&outside.0, state.0.join("artifacts")).expect("symlink");
        let err = store_artifact_blob(&state.0, b"payload").expect_err("symlinked store");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(
            !outside.0.join("sha256").exists(),
            "nothing may be created inside the symlink target"
        );
        assert_eq!(std::fs::read_dir(&outside.0).expect("outside").count(), 0);
    }

    #[test]
    fn store_blob_rejects_an_empty_state_dir_without_touching_cwd() {
        let before = Path::new("artifacts").exists();
        let err = store_artifact_blob(Path::new(""), b"payload").expect_err("empty state dir");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(Path::new("artifacts").exists(), before);
    }
}

#[cfg(test)]
mod volume_root_tests {
    use std::path::Path;

    use super::is_volume_root_canonical;

    #[test]
    fn accepts_only_unredirected_volume_and_share_roots() {
        for root in [
            r"\\?\C:\",
            r"\\?\d:\",
            r"\\?\UNC\srv\share",
            r"\\?\UNC\srv\share\",
        ] {
            assert!(is_volume_root_canonical(Path::new(root)), "{root}");
        }
    }

    #[test]
    fn rejects_subst_subdirectories_and_malformed_roots() {
        for root in [
            r"\\?\C:\mid\real",
            r"\\?\C:\mid",
            r"\\?\C:",
            r"\\?\1:\",
            r"\\?\UNC\srv\share\sub",
            r"\\?\UNC\srv\share\sub\",
            r"\\?\UNC\srv",
            r"\\?\UNC\srv\",
            r"\\?\UNC\\share",
            r"\\?\UNC\srv\\",
            r"\\?\UNC\",
            r"C:\",
            r"\\srv\share",
            "",
        ] {
            assert!(!is_volume_root_canonical(Path::new(root)), "{root:?}");
        }
    }
}

#[cfg(all(test, windows))]
mod win_fs_tests {
    use std::ffi::OsString;
    use std::path::Path;

    use super::win_fs::{WinFsError, to_verbatim, validate_single_segment};

    fn split(path: &str) -> Result<(OsString, Vec<OsString>), WinFsError> {
        to_verbatim(Path::new(path))
    }

    #[test]
    fn to_verbatim_splits_disk_and_share_paths_into_root_and_names() {
        let (root, names) = split(r"C:\a\b").expect("disk path");
        assert_eq!(root, OsString::from(r"\\?\C:\"));
        assert_eq!(names, [OsString::from("a"), OsString::from("b")]);

        let (root, names) = split(r"\\?\C:\a").expect("verbatim disk path");
        assert_eq!(root, OsString::from(r"\\?\C:\"));
        assert_eq!(names, [OsString::from("a")]);

        let (root, names) = split(r"\\srv\share\x").expect("unc path");
        assert_eq!(root, OsString::from(r"\\?\UNC\srv\share\"));
        assert_eq!(names, [OsString::from("x")]);

        let (root, names) = split(r"\\srv\share").expect("bare share");
        assert_eq!(root, OsString::from(r"\\?\UNC\srv\share\"));
        assert!(names.is_empty());
    }

    #[test]
    fn to_verbatim_refuses_relative_device_and_traversal_paths() {
        for relative in [r"a\b", r"C:a", r"\a"] {
            assert!(
                matches!(split(relative), Err(WinFsError::Unsupported)),
                "{relative}"
            );
        }
        for device in [r"\\.\C:\a", r"\\?\GLOBALROOT\a"] {
            assert!(
                matches!(split(device), Err(WinFsError::Unsupported)),
                "{device}"
            );
        }
        assert!(matches!(split(r"C:\a\..\b"), Err(WinFsError::Traversal)));
    }

    #[test]
    fn validate_single_segment_accepts_plain_names_only() {
        assert!(validate_single_segment("blob.md").is_ok());
        assert!(matches!(
            validate_single_segment(""),
            Err(WinFsError::Empty)
        ));
        assert!(matches!(
            validate_single_segment(".."),
            Err(WinFsError::Traversal)
        ));
        for bad in [".", "a/b", r"a\b", "a:b", "C:", "a\0b", "name:stream"] {
            assert!(
                matches!(validate_single_segment(bad), Err(WinFsError::BadSegment)),
                "{bad:?}"
            );
        }
    }
}
