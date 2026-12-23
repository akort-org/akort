use crate::client::{ArtifactStream, Rpc, fetch_artifact_request, upload_artifact_request};
use crate::store::AkortStore;
use crate::store::publish::dispatch;
use crate::{ClientError, v1};

impl AkortStore {
    /// Streams artifact bytes straight from the peer; the snapshot never holds them.
    pub fn fetch_artifact(
        &self,
        target: v1::Target,
        artifact_id: &str,
        expected_sha256: &str,
        offset: u64,
    ) -> Rpc<ArtifactStream> {
        if offset != 0 {
            return Box::pin(async move {
                Err(ClientError::InvalidArgument(
                    "artifact offset resume is not served; fetch from offset 0".into(),
                ))
            });
        }
        match fetch_artifact_request(target, artifact_id, expected_sha256, offset) {
            Ok(request) => self.inner.client.fetch_artifact(request),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    pub fn upload_artifact(
        &self,
        media_type: &str,
        filename: &str,
        data: Vec<u8>,
        thread_id: Option<String>,
        mission_id: Option<String>,
    ) -> Rpc<v1::UploadArtifactResponse> {
        let target = v1::Target {
            thread_id: thread_id.clone(),
            mission_id: mission_id.clone(),
            ..self.target()
        };
        let request =
            upload_artifact_request(target, media_type, filename, data, thread_id, mission_id);
        dispatch(request, |request| {
            self.inner.client.upload_artifact(request)
        })
    }
}
