//! Standalone `.akdesign` / `.fig` preview orchestration.

use std::fmt;
use std::sync::Arc;

use gpui::{App, Context};

use super::digests::publish_digest;
use super::fetch::{DesignProblem, Job, fetch_design};
use super::loader::LoadedDesign;
use super::state::{
    ArtifactFetchState, DesignInspectorUiState, canonical_expected_sha256, reset_view, sync_mission,
};
use crate::v1::{self, RenderDesignPreviewRequest, RenderDesignPreviewResponse};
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
    /// A design file attached to a message; the daemon reads it through that message.
    Attachment {
        title: String,
        item_id: String,
        artifact_id: String,
        sha256: String,
        file_name: String,
        pill: &'static str,
    },
}

impl AkDesignSource {
    pub fn display_title(&self) -> String {
        let (raw, fb) = match self {
            Self::WorkspaceFile { rel_path, .. } => (rel_path.trim(), "Untitled.akdesign"),
            Self::Inline { title, .. } => (title.trim(), "Inline design"),
            Self::Attachment {
                title, file_name, ..
            } if title.trim().is_empty() => (file_name.trim(), "Attached design"),
            Self::Attachment { title, .. } => (title.trim(), "Attached design"),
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
            Self::Attachment {
                item_id,
                artifact_id,
                sha256,
                ..
            } => format!("scope:{env}:{mid}:{pid}:attachment:{item_id}:{artifact_id}:{sha256}"),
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
            Self::Inline { pill, .. } | Self::Attachment { pill, .. } => pill,
        }
    }

    /// What the daemon is asked to draw.
    pub fn request_source(&self) -> v1::render_design_preview_request::Source {
        use v1::render_design_preview_request::Source;
        match self {
            Self::WorkspaceFile { rel_path, .. } => Source::WorkspacePath(rel_path.clone()),
            Self::Inline { source, .. } => Source::InlineSource(source.clone()),
            Self::Attachment {
                item_id,
                artifact_id,
                sha256,
                ..
            } => Source::Attachment(v1::DesignAttachmentSource {
                item_id: item_id.clone(),
                artifact_id: artifact_id.clone(),
                sha256: sha256.clone(),
            }),
        }
    }
}

#[derive(Clone, Default)]
pub enum AkDesignPreviewState {
    #[default]
    Idle,
    /// The inspector was closed; the design is asked for again when it is back on screen.
    Released {
        scope: AkDesignScopeKey,
        source: AkDesignSource,
    },
    Loading {
        scope: AkDesignScopeKey,
        source: AkDesignSource,
        generation: u64,
    },
    Ready {
        scope: AkDesignScopeKey,
        source: AkDesignSource,
        response: Box<RenderDesignPreviewResponse>,
        /// Drawn from the bundle that the response names, not from its picture.
        design: Result<Arc<LoadedDesign>, DesignProblem>,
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
            Self::Released { scope, source } => write!(f, "Released({scope:?}, {source:?})"),
            Self::Loading {
                scope,
                source,
                generation,
            } => write!(f, "Loading({scope:?}, {source:?}, {generation})"),
            Self::Ready {
                scope,
                source,
                design,
                ..
            } => write!(f, "Ready({scope:?}, {source:?}, {design:?})"),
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
    pub(super) fn release(&mut self) {
        if let (Some(scope), Some(source)) = (self.scope().cloned(), self.source().cloned()) {
            *self = Self::Released { scope, source };
        }
    }

    pub fn source(&self) -> Option<&AkDesignSource> {
        match self {
            Self::Idle => None,
            Self::Released { source, .. }
            | Self::Loading { source, .. }
            | Self::Ready { source, .. }
            | Self::Unavailable { source, .. }
            | Self::Error { source, .. } => Some(source),
        }
    }

    pub fn scope(&self) -> Option<&AkDesignScopeKey> {
        match self {
            Self::Idle => None,
            Self::Released { scope, .. }
            | Self::Loading { scope, .. }
            | Self::Ready { scope, .. }
            | Self::Unavailable { scope, .. }
            | Self::Error { scope, .. } => Some(scope),
        }
    }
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
    sync_mission(session, cx);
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
                design,
                ..
            } => {
                same_target
                    && design.is_ok()
                    && matches!(
                        source,
                        AkDesignSource::Inline { .. } | AkDesignSource::Attachment { .. }
                    )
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
    reset_view(cx);
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.clear_akdesign();
    // Back in the review, only the step on screen can still be waiting for a design.
    if ui.attach_to != ui.selected_node_id {
        ui.attach_to = None;
    }
    cx.notify();
}

fn build_req(
    session: &DesktopSession,
    source: &AkDesignSource,
    target_override: Option<&v1::Target>,
) -> (v1::Target, AkDesignScopeKey, RenderDesignPreviewRequest) {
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
    let (project_id, title) = match source {
        AkDesignSource::WorkspaceFile { project_id, .. } => {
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
            (pid, source.display_title())
        }
        AkDesignSource::Inline { title, .. } => (default_pid, title.clone()),
        AkDesignSource::Attachment { .. } => (default_pid, source.display_title()),
    };
    let scope = AkDesignScopeKey::from_target(&target, &project_id);
    let req = RenderDesignPreviewRequest {
        target: Some(target.clone()),
        project_id,
        source: Some(source.request_source()),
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
    reset_view(cx);
    let generation = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.akdesign_generation = ui.akdesign_generation.wrapping_add(1);
        if matches!(ui.fetch_state, ArtifactFetchState::Loading { .. }) {
            ui.drop_review_design();
        }
        let g = ui.akdesign_generation;
        ui.akdesign_target = target_override;
        ui.akdesign_state = AkDesignPreviewState::Loading {
            scope: scope.clone(),
            source: source.clone(),
            generation: g,
        };
        g
    };
    let job = Job::spawn(&session.rt, session.render_design_preview(req));
    let previewing = cx.spawn(async move |this, cx| {
        let resp = match job.join().await {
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
        if resp.bundle_artifact_id.is_empty() && !resp.unavailable_reason.is_empty() {
            let s = AkDesignPreviewState::Unavailable {
                scope,
                source,
                reason: resp.unavailable_reason,
            };
            return finish(&this, generation, s, cx);
        }
        let design = if resp.bundle_artifact_id.is_empty() || resp.content_sha256.is_empty() {
            Err(DesignProblem::failed(
                "BUNDLE_MISSING",
                "The host sent a preview without the design it was made from",
            ))
        } else {
            let fetched = this.update(cx, |session, cx| {
                let ui = cx.default_global::<DesignInspectorUiState>();
                (ui.akdesign_generation == generation).then(|| {
                    let sha256 = canonical_expected_sha256(&resp.content_sha256).to_owned();
                    let rpc = session.fetch_artifact(target, &resp.bundle_artifact_id, &sha256);
                    fetch_design(session, rpc, sha256, None)
                })
            });
            // The owner moved on, or the session is gone.
            let Some(fetched) = fetched.ok().flatten() else {
                return;
            };
            fetched.await
        };
        if design.is_ok() && matches!(source, AkDesignSource::WorkspaceFile { .. }) {
            let key = scope_key(&scope, &source);
            let digest = canonical_expected_sha256(&resp.content_sha256).to_owned();
            // Without a session nobody is left who could ask for it.
            this.update(cx, |_, cx| publish_digest(key, digest, cx))
                .ok();
        }
        let next = AkDesignPreviewState::Ready {
            scope,
            source,
            response: Box::new(resp),
            design,
        };
        finish(&this, generation, next, cx);
    });
    cx.default_global::<DesignInspectorUiState>().previewing = Some(previewing);
    cx.notify();
}

fn scope_key(scope: &AkDesignScopeKey, source: &AkDesignSource) -> String {
    source.cache_key(&scope.environment_id, &scope.mission_id, &scope.project_id)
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
    ui.akdesign_state = next;
}
