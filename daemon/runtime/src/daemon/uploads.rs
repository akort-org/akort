use akort_daemon_authz::authz::{ActorKind, ReadScope};
use akort_proto::v1;
use tonic::Status;

use super::{Actor, AkortDaemon, remediation};

const MAX_UPLOAD_MEDIA_TYPE_BYTES: usize = 256;
pub(super) const MAX_UPLOAD_FILENAME_BYTES: usize = 512;
const MAX_UPLOAD_SCOPE_ID_BYTES: usize = 256;

fn validate_upload(request: &v1::UploadArtifactRequest) -> Result<(), Status> {
    if request.data.len() as u64 > akort_daemon_workspace::artifacts::MAX_FETCH_ARTIFACT_BYTES {
        return Err(Status::resource_exhausted(
            "artifact exceeds the 16 MiB upload cap",
        ));
    }
    let media_type = &request.media_type;
    let token =
        |part: &str| !part.is_empty() && !part.chars().any(|c| c.is_whitespace() || c.is_control());
    let well_formed = media_type.len() <= MAX_UPLOAD_MEDIA_TYPE_BYTES
        && media_type
            .split_once('/')
            .is_some_and(|(ty, sub)| token(ty) && token(sub) && !sub.contains('/'));
    if !well_formed {
        return Err(Status::invalid_argument(
            "media_type must be a 1..=256 byte type/subtype",
        ));
    }
    if media_type == crate::plan_engine::verify::MANIFEST_MEDIA_TYPE {
        return Err(Status::invalid_argument(
            "media_type is reserved for daemon verify manifests",
        ));
    }
    let filename = &request.filename;
    if !remediation::bounded_text(filename, MAX_UPLOAD_FILENAME_BYTES)
        || filename.contains(['/', '\\'])
        || filename.contains("..")
    {
        return Err(Status::invalid_argument(
            "filename must be a <=512 byte bare name",
        ));
    }
    for scope in [&request.thread_id, &request.mission_id] {
        if scope
            .as_deref()
            .is_some_and(|id| !remediation::bounded_text(id, MAX_UPLOAD_SCOPE_ID_BYTES))
        {
            return Err(Status::invalid_argument(
                "thread_id and mission_id must be <=256 non-control bytes",
            ));
        }
    }
    Ok(())
}

impl AkortDaemon {
    /// `fetch_artifact_with_verify_config` binds `ReadScope::Artifacts` to the validated `artifact_id` and `target.mission_id`.
    pub async fn read_artifact(
        &self,
        actor: &Actor,
        request: &v1::FetchArtifactRequest,
    ) -> Result<akort_daemon_workspace::artifacts::ArtifactChunkStream, Status> {
        crate::bound::artifacts::fetch_artifact_with_verify_config(
            self,
            actor,
            request,
            &self.verify,
        )
        .await
    }

    /// Persists bounded bytes content-addressed, then commits the `Artifact` row `FetchArtifact` serves.
    pub async fn upload_artifact(
        &self,
        actor: &Actor,
        request: v1::UploadArtifactRequest,
    ) -> Result<v1::UploadArtifactResponse, Status> {
        use sha2::{Digest, Sha256};

        self.refuse_while_updating()?;
        if matches!(actor.kind, ActorKind::Bridge { .. }) {
            return Err(Status::permission_denied(
                "UploadArtifact is not available to browser bridges",
            ));
        }
        let non_empty = |id: Option<&String>| id.filter(|id| !id.is_empty()).cloned();
        let target = request.target.as_ref();
        let mission_id = match (
            non_empty(request.mission_id.as_ref()),
            non_empty(target.and_then(|t| t.mission_id.as_ref())),
        ) {
            (Some(a), Some(b)) if a != b => {
                return Err(Status::invalid_argument(
                    "mission_id disagrees with target.mission_id",
                ));
            }
            (a, b) => a.or(b),
        };
        let thread_id = match (
            non_empty(request.thread_id.as_ref()),
            non_empty(target.and_then(|t| t.thread_id.as_ref())),
        ) {
            (Some(a), Some(b)) if a != b => {
                return Err(Status::invalid_argument(
                    "thread_id disagrees with target.thread_id",
                ));
            }
            (a, b) => a.or(b),
        };
        self.read_authorized(
            actor,
            ReadScope::Artifacts {
                artifact_id: None,
                mission_id,
            },
            |_| (),
        )
        .await?;
        if let Some(thread_id) = thread_id {
            self.read_authorized(
                actor,
                ReadScope::Thread {
                    thread_id: Some(thread_id),
                },
                |_| (),
            )
            .await?;
        }
        validate_upload(&request)?;
        let v1::UploadArtifactRequest {
            media_type,
            filename,
            data,
            ..
        } = request;
        let sha256 = hex::encode(Sha256::digest(&data));
        let size_bytes = data.len() as u64;
        #[cfg(unix)]
        let chunks: Vec<Vec<u8>> = {
            let state_dir = self.state_dir().to_path_buf();
            let stored = tokio::task::spawn_blocking(move || {
                akort_daemon_workspace::artifacts::write_artifact_blob(&state_dir, &data)
            })
            .await
            .map_err(|_| Status::internal("artifact write worker aborted"))?
            .map_err(|error| {
                tracing::warn!(%error, "artifact upload write failed");
                Status::internal("artifact write failed")
            })?;
            if stored != sha256 {
                return Err(Status::data_loss("stored artifact digest mismatch"));
            }
            Vec::new()
        };
        #[cfg(not(unix))]
        let chunks: Vec<Vec<u8>> = if data.is_empty() {
            // One empty ordinal-0 chunk, or FetchArtifact would fall through to the (absent) disk store.
            vec![Vec::new()]
        } else {
            data.chunks(akort_proto::MAX_ARTIFACT_CHUNK_BYTES)
                .map(<[u8]>::to_vec)
                .collect()
        };
        let author_id = actor.principal.clone();
        let digest = format!("sha256:{sha256}");
        let artifact_ref = self
            .host(move |tx| {
                let artifact_id = tx.next_id("artifact");
                let artifact_ref = tx.make_ref("artifacts", &artifact_id, 1);
                for (ordinal, bytes) in chunks.into_iter().enumerate() {
                    let chunk_id = format!("{artifact_id}/{ordinal}");
                    tx.put(v1::Chunk {
                        r#ref: Some(tx.make_ref("chunks", &chunk_id, 1)),
                        ordinal: ordinal as u64,
                        digest: hex::encode(Sha256::digest(&bytes)),
                        data: bytes,
                    });
                }
                tx.put(v1::Artifact {
                    r#ref: Some(artifact_ref.clone()),
                    source_revision: filename,
                    digest,
                    media_type,
                    size_bytes,
                    author_id,
                });
                Ok(artifact_ref)
            })
            .await?
            .map_err(crate::error::issue_status)?;
        Ok(v1::UploadArtifactResponse {
            artifact_ref: Some(artifact_ref),
            sha256,
            size_bytes,
        })
    }

    pub async fn render_design_preview(
        &self,
        actor: &Actor,
        request: v1::RenderDesignPreviewRequest,
    ) -> Result<v1::RenderDesignPreviewResponse, Status> {
        self.design_previewer.render(self, actor, request).await
    }
}
