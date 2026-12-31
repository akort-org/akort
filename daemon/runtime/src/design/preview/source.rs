// SPDX-License-Identifier: AGPL-3.0-only
use akort_proto::design_path_stem;
use akort_proto::v1::RenderDesignPreviewRequest;
pub(super) use akort_proto::v1::render_design_preview_request::Source as RequestSource;
use sha2::{Digest, Sha256};
use tonic::Status;

use super::attachment::{self, AttachedDesign};
use super::scope::{PreviewScope, WorkspaceSelectors, select_workspace};
use crate::daemon::{Actor, AkortDaemon};

pub(super) const MAX_INLINE_BYTES: usize = 512 * 1024;
const MAX_PATH_BYTES: usize = 1_024;
const MAX_NODE_ID_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct RenderOptions {
    /// `None` draws the first page.
    pub(super) node: Option<String>,
    pub(super) scale: f32,
    pub(super) max_edge: u32,
}

pub(super) enum PreviewSource {
    Inline(String),
    Workspace {
        workspace: Box<WorkspaceSelectors>,
        path: String,
    },
    Attachment(AttachedDesign),
}

impl PreviewSource {
    /// Known before the capture; the quoting keeps the fields apart.
    pub(super) fn key(&self, scope: &PreviewScope) -> String {
        let (kind, value) = match self {
            Self::Inline(text) => ("inline", hex::encode(Sha256::digest(text))),
            Self::Workspace { path, .. } => ("path", path.clone()),
            Self::Attachment(design) => {
                let (item, artifact, sha256) = &design.key;
                return format!("{:?}", ("attachment", item, artifact, sha256));
            }
        };
        format!("{:?}", (kind, &scope.mission_id, &scope.project_id, value))
    }
}

pub(super) fn render_options(
    request: &RenderDesignPreviewRequest,
) -> Result<RenderOptions, Status> {
    if !request.scale.is_finite() {
        return Err(Status::invalid_argument("scale must be finite"));
    }
    let node = &request.node_id;
    if node.len() > MAX_NODE_ID_BYTES || node.chars().any(char::is_control) || node.starts_with('-')
    {
        return Err(Status::invalid_argument("invalid node_id"));
    }
    Ok(RenderOptions {
        node: (!node.is_empty()).then(|| node.clone()),
        scale: match request.scale {
            0.0 => 1.0,
            scale => scale.clamp(0.5, 2.0),
        },
        max_edge: match request.max_edge {
            0 => 1200,
            edge => edge.clamp(128, 2048),
        },
    })
}

/// The source and the title of the preview.
pub(super) async fn resolve(
    daemon: &AkortDaemon,
    actor: &Actor,
    scope: &PreviewScope,
    request: &RenderDesignPreviewRequest,
) -> Result<(PreviewSource, String), Status> {
    let titled = |default: &str| {
        let title = &request.title;
        if title.trim().is_empty() {
            default.to_owned()
        } else {
            title.clone()
        }
    };
    match &request.source {
        None => Err(Status::invalid_argument("source is required")),
        Some(RequestSource::InlineSource(text)) => {
            if text.is_empty() || text.len() > MAX_INLINE_BYTES || text.contains('\0') {
                return Err(Status::invalid_argument(
                    "inline_source must be 1..=524288 bytes without NUL",
                ));
            }
            Ok((PreviewSource::Inline(text.clone()), titled("Inline Design")))
        }
        Some(RequestSource::WorkspacePath(path)) => {
            let stem = checked_stem(path)?;
            let workspace = Box::new(select_workspace(daemon, actor, scope).await?);
            let path = path.clone();
            Ok((PreviewSource::Workspace { workspace, path }, titled(stem)))
        }
        Some(RequestSource::Attachment(source)) => {
            let (design, name) = attachment::load(daemon, actor, scope, source).await?;
            Ok((PreviewSource::Attachment(design), titled(&name)))
        }
    }
}

pub(super) fn checked_stem(path: &str) -> Result<&str, Status> {
    if path.is_empty()
        || path.len() > MAX_PATH_BYTES
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path.starts_with(['-', '/'])
    {
        return Err(Status::invalid_argument(
            "workspace_path must be a clean relative path",
        ));
    }
    if path
        .split('/')
        .any(|segment| matches!(segment, "" | "." | "..") || segment.contains(':'))
    {
        return Err(Status::invalid_argument("invalid workspace_path segment"));
    }
    design_path_stem(path).ok_or_else(|| {
        Status::invalid_argument("workspace_path must be a named .akd, .akdesign or .fig file")
    })
}
