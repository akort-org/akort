// SPDX-License-Identifier: AGPL-3.0-only
//! `RenderDesignPreview`: captures a design once, draws it in this process and registers picture and bundle.

use std::sync::Arc;
use std::time::Duration;

use akort_design_host::DesignHostError;
use akort_proto::v1;
use tonic::Status;

use crate::daemon::{Actor, AkortDaemon};

mod attachment;
mod cache;
mod emoji;
mod report;
mod rows;
mod scope;
#[cfg(test)]
mod size_tests;
mod source;
#[cfg(test)]
mod tests;
mod work;

use cache::RenderCache;
use rows::{Audience, NewRow, RowKind};
pub(crate) use scope::WorkspaceSelectors;
use work::{Outcome, PreviewJob};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_SLOTS: usize = 2;
pub const DEFAULT_CACHE_CAPACITY: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesignPreviewConfig {
    /// From the request for a design job to its result, waiting included.
    pub timeout: Duration,
    /// Design jobs that run at once; at least 1.
    pub slots: usize,
    /// Rendered previews to remember; 0 turns the cache off.
    pub cache_capacity: usize,
}

impl Default for DesignPreviewConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            slots: DEFAULT_SLOTS,
            cache_capacity: DEFAULT_CACHE_CAPACITY,
        }
    }
}

pub(crate) struct DesignPreviewer {
    cache: Arc<RenderCache>,
}

impl DesignPreviewer {
    pub(crate) fn new(cache_capacity: usize) -> Self {
        Self {
            cache: Arc::new(RenderCache::new(cache_capacity)),
        }
    }

    pub(crate) async fn render(
        &self,
        daemon: &AkortDaemon,
        actor: &Actor,
        request: v1::RenderDesignPreviewRequest,
    ) -> Result<v1::RenderDesignPreviewResponse, Status> {
        attachment::refuse_agents(actor, &request)?;
        let audience = Audience::of(&request);
        let scope = scope::authorize_preview_scope(daemon, actor, &request).await?;
        let options = source::render_options(&request)?;
        let (source, title) = source::resolve(daemon, actor, &scope, &request).await?;
        let job = PreviewJob {
            state_dir: daemon.state_dir().to_path_buf(),
            cache: Arc::clone(&self.cache),
            options,
            source,
        };
        let key = job.source.key(&scope);
        let outcome = daemon
            .design_jobs()
            .run(key, move || job.run())
            .await
            .map_err(job_status)?;

        let mut response = v1::RenderDesignPreviewResponse {
            title,
            ..Default::default()
        };
        let (bundle, drawn) = match outcome {
            Outcome::Refused { code, message } => return Err(Status::new(code, message)),
            Outcome::NotCaptured(failure) => {
                response.unavailable_reason = failure.reason;
                failure.report.write_to(&mut response);
                return Ok(response);
            }
            Outcome::Captured { bundle, drawn } => (bundle, drawn),
        };

        let author = rows::author(actor, &scope, audience);
        let bundle_row = NewRow::new(RowKind::Bundle, &bundle, &author, &scope);
        response.content_sha256 = bundle.sha256;
        response.bundle_artifact_id = bundle_row.id.clone();
        let mut new_rows = vec![bundle_row];
        match drawn {
            Ok((drawing, is_cached)) => {
                let picture_row = NewRow::new(RowKind::Picture, &drawing.png, &author, &scope);
                response.png_artifact_id = picture_row.id.clone();
                new_rows.push(picture_row);
                response.png_sha256 = drawing.png.sha256.clone();
                response.png_byte_len = u32::try_from(drawing.png.size_bytes)
                    .map_err(|_| Status::internal("preview picture length exceeds u32"))?;
                response.width = drawing.width;
                response.height = drawing.height;
                response.cache_hit = is_cached;
                drawing.report.clone().write_to(&mut response);
            }
            Err(failure) => {
                response.unavailable_reason = failure.reason;
                failure.report.write_to(&mut response);
            }
        }
        rows::register(daemon, new_rows).await?;
        Ok(response)
    }
}

/// Failures of the job itself; what is wrong with a design arrives as an [`Outcome`].
fn job_status(error: DesignHostError) -> Status {
    let message = format!("{}: {error}", error.code());
    tracing::warn!(code = error.code(), %error, "design preview job failed");
    match error {
        DesignHostError::Busy | DesignHostError::Stalled => Status::resource_exhausted(message),
        DesignHostError::DeadlineExceeded => Status::deadline_exceeded(message),
        _ => Status::internal(message),
    }
}
