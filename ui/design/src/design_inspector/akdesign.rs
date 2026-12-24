//! Standalone `.akdesign` / `.fig` preview orchestration.

use std::fmt;
use std::sync::Arc;

use gpui::{App, Context, RenderImage};

use super::model::{self, DesignDocument};
use super::state::{ArtifactFetchState, DesignInspectorUiState, canonical_expected_sha256};
use super::steer::collect_artifact_bytes;
use crate::v1::{self, RenderDesignPreviewRequest, RenderDesignPreviewResponse};
use akort_ui_kit::images::decode::{
    MAX_IMAGE_BYTES, SupportedImageFormat, decode_image_off_thread,
};
use akort_ui_session::session::DesktopSession;

mod view;

pub use view::render_akdesign_inspector;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct AkDesignScopeKey {
    pub environment_id: String,
    pub mission_id: String,
    pub project_id: String,
}

impl AkDesignScopeKey {
    pub fn from_target(target: &v1::Target, resolved_project_id: &str) -> Self {
        let project_id = if !resolved_project_id.trim().is_empty() {
            resolved_project_id.trim().to_owned()
        } else {
            target.project_id.as_deref().unwrap_or("").trim().to_owned()
        };
        Self {
            environment_id: target.environment_id.trim().to_owned(),
            mission_id: target.mission_id.as_deref().unwrap_or("").trim().to_owned(),
            project_id,
        }
    }

    pub fn from_session(session: &DesktopSession) -> Self {
        let (target, project_id) = session.build_preview_target_for_agent(None);
        Self::from_target(&target, &project_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AkDesignSource {
    WorkspaceFile {
        project_id: String,
        rel_path: String,
    },
    Inline {
        title: String,
        source: String,
        pill: &'static str,
    },
}

impl AkDesignSource {
    pub fn display_title(&self) -> String {
        let (raw, fb) = match self {
            Self::WorkspaceFile { rel_path, .. } => (rel_path.trim(), "Untitled.akdesign"),
            Self::Inline { title, .. } => (title.trim(), "Inline design"),
        };
        if raw.is_empty() { fb } else { raw }.to_owned()
    }

    pub fn cache_key(&self, environment_id: &str, mission_id: &str, project_id: &str) -> String {
        let env = environment_id.trim();
        let mid = mission_id.trim();
        let pid = project_id.trim();
        match self {
            Self::WorkspaceFile {
                project_id: src_pid,
                rel_path,
            } => {
                let eff_pid = if src_pid.trim().is_empty() {
                    pid
                } else {
                    src_pid.trim()
                };
                format!("scope:{env}:{mid}:{eff_pid}:file:{rel_path}")
            }
            Self::Inline { title, source, .. } => {
                let h = source
                    .as_bytes()
                    .iter()
                    .fold(0xcbf29ce484222325u64, |a, &b| {
                        (a ^ u64::from(b)).wrapping_mul(0x100000001b3)
                    });
                format!("scope:{env}:{mid}:{pid}:inline:{title}:{h:016x}")
            }
        }
    }

    pub fn pill_label(&self) -> &'static str {
        match self {
            Self::WorkspaceFile { rel_path, .. } => {
                let lower = rel_path.trim().to_ascii_lowercase();
                [".fig", ".akd", ".akdesign"]
                    .into_iter()
                    .find(|ext| lower.ends_with(ext))
                    .unwrap_or(".akdesign")
            }
            Self::Inline { pill, .. } => pill,
        }
    }
}

#[derive(Clone, Default)]
pub enum AkDesignPreviewState {
    #[default]
    Idle,
    Loading {
        scope: AkDesignScopeKey,
        source: AkDesignSource,
        generation: u64,
    },
    Ready {
        scope: AkDesignScopeKey,
        source: AkDesignSource,
        response: Box<RenderDesignPreviewResponse>,
        parsed_doc: Option<Arc<DesignDocument>>,
        image: Option<Arc<RenderImage>>,
        image_error: Option<String>,
    },
    Unavailable {
        scope: AkDesignScopeKey,
        source: AkDesignSource,
        reason: String,
    },
    Error {
        scope: AkDesignScopeKey,
        source: AkDesignSource,
        message: String,
    },
}

impl fmt::Debug for AkDesignPreviewState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Idle => f.write_str("Idle"),
            Self::Loading {
                scope,
                source,
                generation,
            } => write!(f, "Loading({scope:?}, {source:?}, {generation})"),
            Self::Ready {
                scope,
                source,
                parsed_doc,
                image,
                image_error,
                ..
            } => write!(
                f,
                "Ready({scope:?}, {source:?}, doc={}, img={}, err={image_error:?})",
                parsed_doc.is_some(),
                image.is_some()
            ),
            Self::Unavailable {
                scope,
                source,
                reason,
            } => write!(f, "Unavailable({scope:?}, {source:?}, {reason})"),
            Self::Error {
                scope,
                source,
                message,
            } => write!(f, "Error({scope:?}, {source:?}, {message})"),
        }
    }
}

impl AkDesignPreviewState {
    pub fn source(&self) -> Option<&AkDesignSource> {
        match self {
            Self::Idle => None,
            Self::Loading { source, .. }
            | Self::Ready { source, .. }
            | Self::Unavailable { source, .. }
            | Self::Error { source, .. } => Some(source),
        }
    }

    pub fn scope(&self) -> Option<&AkDesignScopeKey> {
        match self {
            Self::Idle => None,
            Self::Loading { scope, .. }
            | Self::Ready { scope, .. }
            | Self::Unavailable { scope, .. }
            | Self::Error { scope, .. } => Some(scope),
        }
    }
}

fn reset_selection(ui: &mut DesignInspectorUiState) {
    ui.selected_artboard_id = None;
    ui.selected_layer_id = None;
    ui.hovered_layer_id = None;
    ui.canvas_zoom = None;
    ui.canvas_pan = (0.0, 0.0);
    ui.collapsed_layers.clear();
    ui.collapsed_revision = ui.collapsed_revision.wrapping_add(1);
    ui.cached_tree_flat = None;
    ui.cached_canvas_flat = None;
    ui.layer_list_state = None;
    ui.layer_list_key.clear();
    ui.layer_list_count = 0;
    ui.last_status = None;
}

pub fn open_akdesign_source(
    session: &DesktopSession,
    source: AkDesignSource,
    cx: &mut Context<DesktopSession>,
) {
    open_akdesign_source_with_target(session, source, None, cx);
}

pub fn open_akdesign_source_with_target(
    session: &DesktopSession,
    source: AkDesignSource,
    target_override: Option<v1::Target>,
    cx: &mut Context<DesktopSession>,
) {
    let (_, scope, _) = build_req(session, &source, target_override.as_ref());
    let reuse_existing = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        let same_target = ui.akdesign_target == target_override;
        match &ui.akdesign_state {
            // Always refresh WorkspaceFile on reopen so disk edits are never stuck behind stale cache.
            AkDesignPreviewState::Loading {
                scope: cur_scope,
                source: cur_src,
                ..
            } => same_target && *cur_scope == scope && *cur_src == source,
            AkDesignPreviewState::Ready {
                scope: cur_scope,
                source: cur_src,
                ..
            } => {
                same_target
                    && matches!(source, AkDesignSource::Inline { .. })
                    && *cur_scope == scope
                    && *cur_src == source
            }
            _ => false,
        }
    };
    if !reuse_existing {
        start_load(session, source, target_override, cx);
    }
}

pub fn refresh_akdesign_source(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let (cur, target_override) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        (ui.akdesign_source().cloned(), ui.akdesign_target.clone())
    };
    if let Some(src) = cur {
        start_load(session, src, target_override, cx);
    }
}

pub fn close_akdesign_source(cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.clear_akdesign();
    reset_selection(ui);
    cx.notify();
}

fn build_req(
    session: &DesktopSession,
    source: &AkDesignSource,
    target_override: Option<&v1::Target>,
) -> (v1::Target, AkDesignScopeKey, RenderDesignPreviewRequest) {
    use v1::render_design_preview_request::Source as ProtoSrc;
    let (mut target, default_pid) = match target_override {
        Some(explicit) => {
            let mut t = explicit.clone();
            if t.environment_id.trim().is_empty() {
                t.environment_id = session.build_preview_target().environment_id;
            }
            let pid = t
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    let mid = t.mission_id.as_deref()?.trim();
                    if mid.is_empty() {
                        return None;
                    }
                    session
                        .snapshot
                        .missions
                        .get(mid)
                        .map(|m| m.project_id.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            session
                                .store
                                .snapshot()
                                .missions
                                .get(mid)
                                .map(|m| m.project_id.trim().to_owned())
                                .filter(|s| !s.is_empty())
                        })
                })
                .unwrap_or_default();
            if t.project_id
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
                && !pid.is_empty()
            {
                t.project_id = Some(pid.clone());
            }
            (t, pid)
        }
        None => session.build_preview_target_for_agent(None),
    };
    let (project_id, proto_src, title) = match source {
        AkDesignSource::WorkspaceFile {
            project_id,
            rel_path,
        } => {
            let pid = if project_id.trim().is_empty() {
                default_pid
            } else {
                project_id.trim().to_owned()
            };
            if !pid.is_empty() && target.project_id.as_deref() != Some(pid.as_str()) {
                if target_override.is_none()
                    || target
                        .project_id
                        .as_deref()
                        .is_some_and(|cur| !cur.trim().is_empty())
                {
                    // Keep target.mission_id aligned with the requested project so daemon authz agrees.
                    target.mission_id = session
                        .snapshot
                        .missions
                        .iter()
                        .find(|(_, m)| m.project_id.trim() == pid)
                        .map(|(id, _)| id.clone());
                }
                target.project_id = Some(pid.clone());
            }
            (
                pid,
                ProtoSrc::WorkspacePath(rel_path.clone()),
                source.display_title(),
            )
        }
        AkDesignSource::Inline {
            title, source: src, ..
        } => (
            default_pid,
            ProtoSrc::InlineSource(src.clone()),
            title.clone(),
        ),
    };
    let scope = AkDesignScopeKey::from_target(&target, &project_id);
    let req = RenderDesignPreviewRequest {
        target: Some(target.clone()),
        project_id,
        source: Some(proto_src),
        node_id: String::new(),
        title,
        scale: 1.0,
        max_edge: 1200,
    };
    (target, scope, req)
}

fn start_load(
    session: &DesktopSession,
    source: AkDesignSource,
    target_override: Option<v1::Target>,
    cx: &mut Context<DesktopSession>,
) {
    let (target, scope, req) = build_req(session, &source, target_override.as_ref());
    let generation = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.akdesign_generation = ui.akdesign_generation.wrapping_add(1);
        // Bump fetch_generation so stale gate fetches and cached layer trees cannot collide.
        ui.fetch_generation = ui.fetch_generation.wrapping_add(1);
        if matches!(ui.fetch_state, ArtifactFetchState::Loading { .. }) {
            ui.fetch_state = ArtifactFetchState::Idle;
        }
        reset_selection(ui);
        let g = ui.akdesign_generation;
        ui.akdesign_target = target_override;
        ui.akdesign_state = AkDesignPreviewState::Loading {
            scope: scope.clone(),
            source: source.clone(),
            generation: g,
        };
        g
    };
    let (svg, bg, rt) = (
        cx.svg_renderer(),
        cx.background_executor().clone(),
        session.rt.clone(),
    );
    let handle = rt.spawn(session.render_design_preview(req));
    cx.spawn(async move |this, cx| {
        let resp = match handle.await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let s = AkDesignPreviewState::Error {
                    scope,
                    source,
                    message: e.to_string(),
                };
                return finish(&this, generation, s, cx);
            }
            Err(j) => {
                let msg = format!("preview task failed: {j}");
                return finish(
                    &this,
                    generation,
                    AkDesignPreviewState::Error {
                        scope,
                        source,
                        message: msg,
                    },
                    cx,
                );
            }
        };
        if !resp.unavailable_reason.is_empty()
            && resp.png_artifact_id.is_empty()
            && resp.inspector_json.is_empty()
        {
            let s = AkDesignPreviewState::Unavailable {
                scope,
                source,
                reason: resp.unavailable_reason,
            };
            return finish(&this, generation, s, cx);
        }
        let parsed_doc = (!resp.inspector_json.is_empty())
            .then(|| {
                model::parse_design_document(resp.inspector_json.as_bytes())
                    .ok()
                    .map(Arc::new)
            })
            .flatten();
        let (image, image_error) =
            fetch_png(&this, &rt, &bg, svg, target, generation, &resp, cx).await;
        let next = AkDesignPreviewState::Ready {
            scope,
            source,
            response: Box::new(resp),
            parsed_doc,
            image,
            image_error,
        };
        finish(&this, generation, next, cx);
    })
    .detach();
}

#[allow(clippy::too_many_arguments)]
async fn fetch_png(
    this: &gpui::WeakEntity<DesktopSession>,
    rt: &tokio::runtime::Runtime,
    bg: &gpui::BackgroundExecutor,
    svg: gpui::SvgRenderer,
    target: v1::Target,
    generation: u64,
    resp: &RenderDesignPreviewResponse,
    cx: &mut gpui::AsyncApp,
) -> (Option<Arc<RenderImage>>, Option<String>) {
    if resp.png_artifact_id.is_empty() {
        return (None, None);
    }
    let sha = canonical_expected_sha256(&resp.png_sha256).to_owned();
    let id = resp.png_artifact_id.clone();
    let rpc = this.update(cx, |s, cx| {
        (cx.default_global::<DesignInspectorUiState>()
            .akdesign_generation
            == generation)
            .then(|| s.fetch_artifact(target, &id, &sha))
    });
    let Some(rpc) = rpc.ok().flatten() else {
        return (None, None);
    };
    let fetch = rt.spawn(async move {
        let stream = rpc.await.map_err(|e| e.to_string())?;
        collect_artifact_bytes(stream, MAX_IMAGE_BYTES)
            .await
            .map_err(|e| e.to_string())
    });
    match fetch.await {
        Ok(Ok(bytes)) => {
            match decode_image_off_thread(SupportedImageFormat::Png, bytes, svg, bg).await {
                Ok((im, _, _)) => (Some(im), None),
                Err(e) => (None, Some(e.to_string())),
            }
        }
        Ok(Err(e)) => (None, Some(e)),
        Err(j) => (None, Some(format!("artifact fetch task failed: {j}"))),
    }
}

fn finish(
    this: &gpui::WeakEntity<DesktopSession>,
    generation: u64,
    next: AkDesignPreviewState,
    cx: &mut gpui::AsyncApp,
) {
    let _ = this.update(cx, |_, cx| {
        commit_state(generation, next, cx);
        cx.notify();
    });
}

fn commit_state(generation: u64, next: AkDesignPreviewState, cx: &mut App) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    if ui.akdesign_generation != generation {
        return;
    }
    if let AkDesignPreviewState::Ready {
        parsed_doc: Some(doc),
        ..
    } = &next
    {
        reset_selection(ui);
        ui.selected_artboard_id = doc.artboards.first().map(|b| b.id.clone());
    }
    ui.akdesign_state = next;
}
