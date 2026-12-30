//! Artifact chunk validation and SHA-256 verifying stream adapter.

use std::pin::Pin;
use std::task::{Context, Poll};

use sha2::{Digest, Sha256};
use tokio_stream::Stream;

use super::hex_lower;
use crate::mesh::status_error;
use crate::{ClientError, v1};

fn artifact_protocol_error(message: impl Into<String>) -> ClientError {
    ClientError::IncompatibleProtocol(message.into())
}

pub(super) fn validate_artifact_chunk(
    chunk: v1::ArtifactChunk,
    expected_sha256: &str,
    max_chunk_bytes: usize,
    max_total_bytes: u64,
    state: &mut ArtifactStreamState,
) -> Result<v1::ArtifactChunk, ClientError> {
    if state.final_seen {
        return Err(artifact_protocol_error(
            "artifact chunk arrived after final_chunk",
        ));
    }
    akort_proto::validate_sha256("chunk.sha256", &chunk.sha256)
        .map_err(|error| artifact_protocol_error(format!("invalid chunk sha256: {error}")))?;
    if !expected_sha256.is_empty() && chunk.sha256 != expected_sha256 {
        return Err(artifact_protocol_error(
            "artifact chunk sha256 differs from expected_sha256",
        ));
    }
    if state
        .sha256
        .as_deref()
        .is_some_and(|sha| sha != chunk.sha256)
    {
        return Err(artifact_protocol_error(
            "artifact chunk sha256 changed mid-stream",
        ));
    }
    if chunk.data.len() > max_chunk_bytes {
        return Err(artifact_protocol_error(format!(
            "artifact chunk of {} bytes exceeds cap {max_chunk_bytes}",
            chunk.data.len()
        )));
    }
    if chunk.total_bytes > max_total_bytes {
        return Err(artifact_protocol_error(format!(
            "artifact total_bytes {} exceeds cap {max_total_bytes}",
            chunk.total_bytes
        )));
    }
    if state
        .total_bytes
        .is_some_and(|total| total != chunk.total_bytes)
    {
        return Err(artifact_protocol_error(
            "artifact total_bytes changed mid-stream",
        ));
    }
    if chunk.offset != state.expected_offset {
        return Err(artifact_protocol_error(format!(
            "artifact chunk offset {} is not contiguous at {}",
            chunk.offset, state.expected_offset
        )));
    }
    if !chunk.final_chunk && chunk.data.is_empty() {
        return Err(artifact_protocol_error("empty non-final artifact chunk"));
    }
    let data_len = chunk.data.len() as u64;
    state.received_bytes = state
        .received_bytes
        .checked_add(data_len)
        .ok_or_else(|| artifact_protocol_error("artifact received byte overflow"))?;
    if state.received_bytes > max_total_bytes {
        return Err(artifact_protocol_error(format!(
            "artifact stream received {} bytes, over cap {max_total_bytes}",
            state.received_bytes
        )));
    }
    let end = chunk
        .offset
        .checked_add(data_len)
        .ok_or_else(|| artifact_protocol_error("artifact chunk offset overflow"))?;
    if (chunk.total_bytes > 0 || data_len > 0) && end > chunk.total_bytes {
        return Err(artifact_protocol_error(format!(
            "artifact chunk ends at {end} beyond total_bytes {}",
            chunk.total_bytes
        )));
    }
    if chunk.final_chunk {
        if end != chunk.total_bytes {
            return Err(artifact_protocol_error(format!(
                "final artifact chunk ended at {end}, declared total_bytes {}",
                chunk.total_bytes
            )));
        }
        state.final_seen = true;
    }
    state.expected_offset = end;
    state.total_bytes = Some(chunk.total_bytes);
    state.sha256 = Some(chunk.sha256.clone());
    Ok(chunk)
}

pub(super) struct ArtifactStreamState {
    pub(super) expected_offset: u64,
    pub(super) total_bytes: Option<u64>,
    pub(super) sha256: Option<String>,
    pub(super) received_bytes: u64,
    pub(super) final_seen: bool,
}

pub(super) struct VerifiedArtifactStream {
    pub(super) inner: Option<tonic::Streaming<v1::ArtifactChunk>>,
    pub(super) expected_sha256: String,
    pub(super) max_chunk_bytes: usize,
    pub(super) max_total_bytes: u64,
    pub(super) state: ArtifactStreamState,
    pub(super) hasher: Sha256,
    pub(super) pending_final: Option<v1::ArtifactChunk>,
    pub(super) terminated: bool,
}

impl VerifiedArtifactStream {
    fn terminate(&mut self) {
        self.terminated = true;
        self.inner = None;
        self.pending_final = None;
    }
}

impl Stream for VerifiedArtifactStream {
    type Item = Result<v1::ArtifactChunk, ClientError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.terminated {
            return Poll::Ready(None);
        }
        loop {
            if let Some(final_chunk) = self.pending_final.take() {
                let Some(inner) = self.inner.as_mut() else {
                    self.terminate();
                    return Poll::Ready(None);
                };
                match Pin::new(inner).poll_next(cx) {
                    Poll::Pending => {
                        self.pending_final = Some(final_chunk);
                        return Poll::Pending;
                    }
                    Poll::Ready(Some(Ok(_))) => {
                        self.terminate();
                        return Poll::Ready(Some(Err(artifact_protocol_error(
                            "artifact chunk arrived after final_chunk",
                        ))));
                    }
                    Poll::Ready(Some(Err(status))) => {
                        self.terminate();
                        return Poll::Ready(Some(Err(status_error(status))));
                    }
                    Poll::Ready(None) => {
                        self.terminate();
                        let actual = hex_lower(&std::mem::take(&mut self.hasher).finalize());
                        if actual != final_chunk.sha256
                            || (!self.expected_sha256.is_empty() && actual != self.expected_sha256)
                        {
                            return Poll::Ready(Some(Err(artifact_protocol_error(format!(
                                "artifact sha256 mismatch: declared {}, computed {actual}",
                                final_chunk.sha256
                            )))));
                        }
                        return Poll::Ready(Some(Ok(final_chunk)));
                    }
                }
            }
            let Some(inner) = self.inner.as_mut() else {
                self.terminate();
                return Poll::Ready(None);
            };
            match Pin::new(inner).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    let final_seen = self.state.final_seen;
                    self.terminate();
                    if !final_seen {
                        return Poll::Ready(Some(Err(ClientError::Transport(
                            "artifact stream ended before final_chunk".into(),
                        ))));
                    }
                    return Poll::Ready(None);
                }
                Poll::Ready(Some(Err(status))) => {
                    self.terminate();
                    return Poll::Ready(Some(Err(status_error(status))));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    let expected_sha256 = self.expected_sha256.clone();
                    let verified = validate_artifact_chunk(
                        chunk,
                        &expected_sha256,
                        self.max_chunk_bytes,
                        self.max_total_bytes,
                        &mut self.state,
                    );
                    match verified {
                        Ok(chunk) => {
                            self.hasher.update(&chunk.data);
                            if chunk.final_chunk {
                                self.pending_final = Some(chunk);
                                continue;
                            }
                            return Poll::Ready(Some(Ok(chunk)));
                        }
                        Err(error) => {
                            self.terminate();
                            return Poll::Ready(Some(Err(error)));
                        }
                    }
                }
            }
        }
    }
}
