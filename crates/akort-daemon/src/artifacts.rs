//! Artifact fetch streaming seam; filled by `w4b-int-authz-import`.

use std::pin::Pin;

use akort_proto::v1;
use tokio_stream::Stream;
use tonic::Status;

use crate::daemon::{Actor, AkortDaemon};

pub type ArtifactChunkStream =
    Pin<Box<dyn Stream<Item = Result<v1::ArtifactChunk, Status>> + Send + 'static>>;

pub async fn fetch_artifact(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::FetchArtifactRequest,
) -> Result<ArtifactChunkStream, Status> {
    Err(Status::unimplemented("FetchArtifact"))
}
