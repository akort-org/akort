use std::path::PathBuf;

use akort_daemon_authz::authz::{self, ActorKind, ReadScope, UnknownBridge};
use akort_daemon_kernel::tool_outputs::{self, OutputBody};
use akort_daemon_workspace::artifacts::{
    ArtifactChunkStream, ArtifactSource, DiskStoreKind, MAX_ARTIFACT_ID_BYTES,
    MAX_FETCH_ARTIFACT_BYTES, canonical_sha256, read_store_blob,
};
use akort_proto::{MAX_ARTIFACT_CHUNK_BYTES, v1, validate_sha256};
use sha2::{Digest, Sha256};
use tonic::Status;

use crate::daemon::{Actor, AkortDaemon};
use crate::plan_engine::verify::{MANIFEST_MEDIA_TYPE, VerifyConfig};
use crate::state::ref_id;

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
    if request
        .artifact_id
        .starts_with(tool_outputs::IDENTITY_PREFIX)
    {
        return fetch_tool_output(daemon, actor, request).await;
    }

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

    stream_verified(request, bytes, stored_sha256, declared_size)
}

/// Streams a tool call's output to whoever may read its thread; to anyone else it is as unknown as an id nobody has.
async fn fetch_tool_output(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::FetchArtifactRequest,
) -> Result<ArtifactChunkStream, Status> {
    let artifact_id = request.artifact_id.clone();
    let scope = ReadScope::Artifacts {
        artifact_id: Some(artifact_id.clone()),
        mission_id: request
            .target
            .as_ref()
            .and_then(|target| target.mission_id.clone()),
    };
    let body = daemon
        .read_pinned(
            actor,
            scope,
            UnknownBridge::Unauthenticated,
            move |state, viewer, sql| {
                let unknown = || Status::not_found("artifact not found");
                let found = tool_outputs::find_output(sql, &artifact_id).map_err(|error| {
                    tracing::error!(code = "tool_output_unreadable", %artifact_id, %error, "a tool output could not be looked up");
                    // Any other caller may be outside the thread, which is not known here.
                    match viewer.actor.kind {
                        ActorKind::Owner => Status::from(error),
                        _ => unknown(),
                    }
                })?;
                let found = found.ok_or_else(unknown)?;
                let thread = ReadScope::Thread {
                    thread_id: Some(found.thread_id),
                };
                authz::authorize_read(state, viewer, &thread).map_err(|_| unknown())?;
                Ok(found.body)
            },
            |body, _| Ok(body),
        )
        .await?;
    match body {
        OutputBody::Stored { bytes, sha256 } => {
            let size = bytes.len() as u64;
            stream_verified(request, bytes, Some(sha256), size)
        }
        OutputBody::Removed => Err(Status::not_found(
            "this tool output was removed to save space",
        )),
        OutputBody::Absent => Err(Status::not_found("this tool call has no stored output")),
    }
}

/// Checks `bytes` against what was recorded and requested, then streams them from the requested offset.
fn stream_verified(
    request: &v1::FetchArtifactRequest,
    bytes: Vec<u8>,
    stored_sha256: Option<String>,
    declared_size: u64,
) -> Result<ArtifactChunkStream, Status> {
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

#[cfg(test)]
mod tests;
