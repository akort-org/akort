// SPDX-License-Identifier: AGPL-3.0-only
//! Artifact fetch streaming (`ArtifactService.FetchArtifact`).

use std::io::{ErrorKind, Read};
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

/// Durably writes an immutable content-addressed `$STATE_DIR/artifacts/sha256/<hex>` blob and returns `<hex>`.
#[cfg(unix)]
pub(crate) fn store_artifact_blob(state_dir: &Path, bytes: &[u8]) -> std::io::Result<String> {
    use std::io::Write;

    use rustix::fs::{Mode, OFlags, fsync, mkdirat, openat, renameat, unlinkat};

    if state_dir.as_os_str().is_empty() {
        return Err(std::io::Error::new(
            ErrorKind::NotFound,
            "artifact store unavailable",
        ));
    }
    if bytes.len() as u64 > MAX_FETCH_ARTIFACT_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "artifact exceeds maximum fetch size",
        ));
    }
    let hex = hex::encode(Sha256::digest(bytes));
    let mut dir = open_root_nofollow_from(rustix::fs::CWD, state_dir).map_err(|status| {
        std::io::Error::new(ErrorKind::PermissionDenied, status.message().to_owned())
    })?;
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
    let mut nonce = [0u8; 16];
    rand::TryRngCore::try_fill_bytes(&mut rand::rngs::OsRng, &mut nonce)
        .map_err(|err| std::io::Error::other(format!("os csprng failed: {err}")))?;
    let temp = format!(".tmp-{}-{}", std::process::id(), hex::encode(nonce));
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = openat(&dir, temp.as_str(), flags, Mode::from_raw_mode(0o600))?;
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::from(fd);
        file.write_all(bytes)?;
        file.sync_all()?;
        renameat(&dir, temp.as_str(), &dir, hex.as_str())?;
        Ok(fsync(&dir)?)
    })();
    if written.is_err() {
        let _ = unlinkat(&dir, temp.as_str(), rustix::fs::AtFlags::empty());
    }
    written.map(|()| hex)
}

#[cfg(not(unix))]
pub(crate) fn store_artifact_blob(_state_dir: &Path, _bytes: &[u8]) -> std::io::Result<String> {
    Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "disk-backed artifact writes require OS handle containment on this platform",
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
) -> Result<std::os::fd::OwnedFd, Status> {
    use std::path::Component;

    use rustix::fs::{Mode, OFlags, openat};

    if store_root.as_os_str().is_empty() {
        return Err(Status::not_found("artifact store unavailable"));
    }
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let start_path = if store_root.is_absolute() { "/" } else { "." };
    let mut dir = openat(base, start_path, dir_flags, Mode::empty())
        .map_err(|_| Status::data_loss("artifact store root unreadable"))?;
    for component in store_root.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => {
                dir = match openat(&dir, name, dir_flags, Mode::empty()) {
                    Ok(fd) => fd,
                    Err(rustix::io::Errno::NOENT) => {
                        return Err(Status::not_found("artifact bytes not found"));
                    }
                    Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
                        return Err(Status::permission_denied(
                            "artifact store symlink or non-directory refused",
                        ));
                    }
                    Err(_) => return Err(Status::data_loss("artifact store directory unreadable")),
                };
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(Status::permission_denied(
                    "artifact store root must not contain parent traversal",
                ));
            }
        }
    }
    Ok(dir)
}

#[cfg(unix)]
fn read_store_blob(
    store_root: &Path,
    store_segments: &[&str],
    digest_hex: &str,
) -> Result<Vec<u8>, Status> {
    read_store_blob_from(rustix::fs::CWD, store_root, store_segments, digest_hex)
}

#[cfg(unix)]
fn read_store_blob_from(
    base: rustix::fd::BorrowedFd<'_>,
    store_root: &Path,
    store_segments: &[&str],
    digest_hex: &str,
) -> Result<Vec<u8>, Status> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};

    if store_root.as_os_str().is_empty() {
        return Err(Status::not_found("artifact store unavailable"));
    }
    if validate_sha256("digest", digest_hex).is_err() {
        return Err(Status::data_loss("malformed stored artifact digest"));
    }
    let mut dir = open_root_nofollow_from(base, store_root)?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for segment in store_segments {
        dir = match openat(&dir, *segment, dir_flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => {
                return Err(Status::not_found("artifact bytes not found"));
            }
            Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
                return Err(Status::permission_denied(
                    "artifact store symlink or non-directory refused",
                ));
            }
            Err(_) => return Err(Status::data_loss("artifact store directory unreadable")),
        };
    }

    let file_flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = match openat(&dir, digest_hex, file_flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Err(Status::not_found("artifact bytes not found")),
        Err(rustix::io::Errno::LOOP) => {
            return Err(Status::permission_denied("artifact store symlink refused"));
        }
        Err(_) => return Err(Status::data_loss("artifact store entry unreadable")),
    };
    let stat = fstat(&fd).map_err(|_| Status::data_loss("artifact stat failed"))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(Status::permission_denied(
            "artifact store entry is not a regular file",
        ));
    }
    if u64::try_from(stat.st_size).unwrap_or(u64::MAX) > MAX_FETCH_ARTIFACT_BYTES {
        return Err(Status::resource_exhausted(
            "artifact exceeds maximum fetch size",
        ));
    }
    let mut bytes = Vec::with_capacity(stat.st_size.max(0) as usize);
    std::fs::File::from(fd)
        .take(MAX_FETCH_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| match err.kind() {
            ErrorKind::NotFound => Status::not_found("artifact bytes not found"),
            _ => Status::data_loss("artifact read failed"),
        })?;
    if bytes.len() as u64 > MAX_FETCH_ARTIFACT_BYTES {
        return Err(Status::resource_exhausted(
            "artifact exceeds maximum fetch size",
        ));
    }
    Ok(bytes)
}

#[cfg(not(unix))]
fn read_store_blob(
    _store_root: &Path,
    _store_segments: &[&str],
    _digest_hex: &str,
) -> Result<Vec<u8>, Status> {
    // Fail closed until native OS handle containment lands in `w4c-win-adapters-bridge`.
    Err(Status::unimplemented(
        "disk-backed artifact reads require OS handle containment on this platform",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::fd::AsFd;
    use std::path::Path;

    use sha2::{Digest, Sha256};
    use tonic::Code;

    use super::{
        open_root_nofollow_from, read_store_blob, read_store_blob_from, store_artifact_blob,
    };
    use crate::harness::session_store::test_support::TempDir;

    #[test]
    fn relative_store_root_opens_with_nofollow_and_blocks_parent_traversal_and_symlinks() {
        // CWD-relative directory opens cleanly without requiring an absolute path.
        assert!(open_root_nofollow_from(rustix::fs::CWD, Path::new("src")).is_ok());
        assert!(open_root_nofollow_from(rustix::fs::CWD, Path::new("./src")).is_ok());
        assert_eq!(
            open_root_nofollow_from(rustix::fs::CWD, Path::new("../akort-daemon"))
                .unwrap_err()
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
