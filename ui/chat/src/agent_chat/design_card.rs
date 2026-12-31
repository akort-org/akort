//! Cards for designs in a transcript: fenced blocks, links to project files, and attachments.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use gpui::{App, Context, Global, RenderImage};

use super::decode::{MAX_IMAGE_BYTES, SupportedImageFormat, decode_image_off_thread};
use crate::chat_view::late;
use crate::v1::{
    self, Attachment, RenderDesignPreviewRequest, RenderDesignPreviewResponse, TranscriptItem,
};
use akort_proto::{DesignFileKind, MAX_RAW_DESIGN_BYTES, validate_sha256};
use akort_ui_design::design_inspector::akdesign::{AkDesignScopeKey, AkDesignSource};
use akort_ui_design::design_inspector::state::canonical_expected_sha256;
use akort_ui_design::design_inspector::steer::collect_artifact_bytes;
use akort_ui_design::design_inspector::{
    attached_design, infer_inline_design_title, latest_digest, publish_digest,
};
use akort_ui_session::session::{AgentTarget, DesktopSession};

mod render;
mod source_text;
#[cfg(test)]
mod tests;
pub use render::render_inert_design_card;
pub(crate) use render::{render_attachment_design_card, render_inline_design_card};
pub use source_text::CardText;

pub const MAX_CACHED_DESIGN_CARDS: usize = 48;
pub const MAX_CONCURRENT_DESIGN_CARD_LOADS: usize = 4;
pub const MAX_CACHED_DESIGN_CARD_DECODED_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_AKDESIGN_ATTACHMENT_BYTES: usize = 512 * 1024;
const MAX_CACHED_VIEW_MODES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AkDesignCardViewMode {
    #[default]
    Preview,
    Source,
}

#[derive(Clone)]
pub enum AkDesignCardStatus {
    Loading {
        generation: u64,
    },
    Ready {
        response: Box<RenderDesignPreviewResponse>,
        image: Option<Arc<RenderImage>>,
        image_error: Option<String>,
    },
    Unavailable {
        reason: String,
    },
    Error {
        message: String,
    },
}

impl fmt::Debug for AkDesignCardStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loading { generation: g } => write!(f, "Loading({g})"),
            Self::Ready {
                response: r,
                image: im,
                image_error: e,
            } => {
                write!(f, "Ready({:?}, img={}, err={e:?})", r.title, im.is_some())
            }
            Self::Unavailable { reason } => write!(f, "Unavailable({reason:?})"),
            Self::Error { message } => write!(f, "Error({message:?})"),
        }
    }
}

struct DesignCardEntry {
    status: AkDesignCardStatus,
    decoded_bytes: usize,
}

#[derive(Default)]
pub struct AkDesignCardCache {
    entries: HashMap<String, DesignCardEntry>,
    lru: Vec<String>,
    in_flight: HashSet<String>,
    view_modes: HashMap<String, AkDesignCardViewMode>,
    /// Sources of attachments by the key of their entry, and gone with it.
    texts: HashMap<String, CardText>,
    generation: u64,
    total_decoded_bytes: usize,
}

impl Global for AkDesignCardCache {}

impl AkDesignCardCache {
    fn touch(&mut self, key: &str) {
        self.lru.retain(|k| k != key);
        self.lru.insert(0, key.to_owned());
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn cached_decoded_bytes(&self) -> usize {
        self.total_decoded_bytes
    }

    fn get_and_touch(&mut self, key: &str) -> Option<AkDesignCardStatus> {
        let status = self.entries.get(key)?.status.clone();
        self.touch(key);
        Some(status)
    }

    fn evict(&mut self) {
        while self.entries.len() > MAX_CACHED_DESIGN_CARDS
            || self.total_decoded_bytes > MAX_CACHED_DESIGN_CARD_DECODED_BYTES
        {
            let Some(pos) = self.lru.iter().rposition(|k| !self.in_flight.contains(k)) else {
                break;
            };
            // Never evict the most recently touched entry at index 0.
            if pos == 0 {
                break;
            }
            let evicted = self.lru.remove(pos);
            self.texts.remove(&evicted);
            if let Some(old) = self.entries.remove(&evicted) {
                self.total_decoded_bytes =
                    self.total_decoded_bytes.saturating_sub(old.decoded_bytes);
            }
        }
    }

    fn insert_entry(&mut self, key: String, entry: DesignCardEntry) {
        if let Some(old) = self.entries.remove(&key) {
            self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(old.decoded_bytes);
        }
        self.total_decoded_bytes = self.total_decoded_bytes.saturating_add(entry.decoded_bytes);
        self.entries.insert(key.clone(), entry);
        self.touch(&key);
        self.evict();
    }

    fn begin_load(&mut self, key: &str) -> Result<u64, AkDesignCardStatus> {
        if let Some(existing) = self.get_and_touch(key) {
            return Err(existing);
        }
        if self.in_flight.len() >= MAX_CONCURRENT_DESIGN_CARD_LOADS {
            return Err(AkDesignCardStatus::Loading { generation: 0 });
        }
        self.generation = self.generation.wrapping_add(1);
        let g = self.generation;
        self.in_flight.insert(key.to_owned());
        self.insert_entry(
            key.to_owned(),
            DesignCardEntry {
                status: AkDesignCardStatus::Loading { generation: g },
                decoded_bytes: 0,
            },
        );
        Ok(g)
    }

    fn is_loading(&self, key: &str, generation: u64) -> bool {
        self.entries.get(key).is_some_and(|entry| {
            matches!(entry.status, AkDesignCardStatus::Loading { generation: g } if g == generation)
        })
    }

    fn commit_load(
        &mut self,
        key: &str,
        generation: u64,
        status: AkDesignCardStatus,
        decoded_bytes: usize,
    ) -> bool {
        let ok = self.is_loading(key, generation);
        if ok {
            self.insert_cached_for_bytes(key.to_owned(), status, decoded_bytes);
        }
        ok
    }

    pub fn insert_cached_for_bytes(
        &mut self,
        key: String,
        status: AkDesignCardStatus,
        decoded_bytes: usize,
    ) {
        self.in_flight.remove(&key);
        let entry = DesignCardEntry {
            status,
            decoded_bytes,
        };
        self.insert_entry(key, entry);
    }

    fn begin_text(&mut self, key: &str) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.texts
            .insert(key.to_owned(), CardText::Loading { generation });
        generation
    }

    /// Whether anybody still waited for this text.
    fn commit_text(&mut self, key: &str, generation: u64, text: CardText) -> bool {
        match self.texts.get_mut(key) {
            Some(held) if *held == CardText::Loading { generation } => {
                *held = text;
                true
            }
            _ => false,
        }
    }

    fn forget_text(&mut self, key: &str) {
        self.texts.remove(key);
    }

    /// The bundle that a ready card shows, if the host named it.
    fn shown_digest(&self, key: &str) -> Option<&str> {
        match &self.entries.get(key)?.status {
            AkDesignCardStatus::Ready { response, .. } => {
                Some(canonical_expected_sha256(&response.content_sha256))
                    .filter(|digest| !digest.is_empty())
            }
            _ => None,
        }
    }

    fn remove(&mut self, key: &str) {
        self.in_flight.remove(key);
        self.texts.remove(key);
        if let Some(old) = self.entries.remove(key) {
            self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(old.decoded_bytes);
        }
        self.lru.retain(|k| k != key);
    }
}

pub fn clear_design_card_cache(cx: &mut App) {
    let c = cx.default_global::<AkDesignCardCache>();
    let generation = c.generation.wrapping_add(1);
    *c = AkDesignCardCache {
        generation,
        ..Default::default()
    };
}

pub fn cached_card_status(cache_key: &str, cx: &App) -> Option<AkDesignCardStatus> {
    cx.try_global::<AkDesignCardCache>()
        .and_then(|c| c.entries.get(cache_key).map(|e| e.status.clone()))
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn cached_card_text(cache_key: &str, cx: &App) -> Option<CardText> {
    cx.try_global::<AkDesignCardCache>()
        .and_then(|c| c.texts.get(cache_key).cloned())
}

pub fn card_view_mode(card_key: &str, cx: &App) -> AkDesignCardViewMode {
    cx.try_global::<AkDesignCardCache>()
        .and_then(|c| c.view_modes.get(card_key).copied())
        .unwrap_or_default()
}

pub fn toggle_card_view_mode(card_key: &str, cx: &mut App) {
    let next = match card_view_mode(card_key, cx) {
        AkDesignCardViewMode::Preview => AkDesignCardViewMode::Source,
        AkDesignCardViewMode::Source => AkDesignCardViewMode::Preview,
    };
    let c = cx.default_global::<AkDesignCardCache>();
    if c.view_modes.len() >= MAX_CACHED_VIEW_MODES && !c.view_modes.contains_key(card_key) {
        c.view_modes.clear();
    }
    c.view_modes.insert(card_key.to_owned(), next);
}

pub fn source_card_cache_key(
    session: &DesktopSession,
    target: Option<&AgentTarget>,
    source: &AkDesignSource,
) -> String {
    let (proto_target, resolved_pid) = session.build_preview_target_for_agent(target);
    let scope = AkDesignScopeKey::from_target(&proto_target, &resolved_pid);
    source.cache_key(&scope.environment_id, &scope.mission_id, &scope.project_id)
}

/// The design in `attachment`, or why it cannot be asked for.
pub fn attachment_design_source(
    item: &TranscriptItem,
    attachment: &Attachment,
    kind: DesignFileKind,
) -> Result<AkDesignSource, String> {
    let source = attached_design(item, attachment, kind)?;
    let sha256 = canonical_expected_sha256(attachment.sha256.trim());
    if validate_sha256("attachment.sha256", sha256).is_err() {
        return Err("The attachment has no valid checksum".to_owned());
    }
    let max = match kind {
        DesignFileKind::Akd | DesignFileKind::Akdesign => MAX_AKDESIGN_ATTACHMENT_BYTES,
        DesignFileKind::Fig => MAX_RAW_DESIGN_BYTES,
    };
    if attachment.byte_size > max as u64 {
        return Err(format!(
            "This file has {} bytes, and the preview takes at most {max}",
            attachment.byte_size
        ));
    }
    Ok(source)
}

pub(super) fn fence_design_source(language: &str, source: String) -> AkDesignSource {
    let pill = if language.eq_ignore_ascii_case("akd") {
        ".akd"
    } else {
        ".akdesign"
    };
    AkDesignSource::Inline {
        title: infer_inline_design_title(&source),
        source,
        pill,
    }
}

fn preview_req(
    target: &v1::Target,
    project_id: String,
    source: v1::render_design_preview_request::Source,
    title: String,
) -> RenderDesignPreviewRequest {
    RenderDesignPreviewRequest {
        target: Some(target.clone()),
        project_id,
        source: Some(source),
        node_id: String::new(),
        title,
        scale: 1.0,
        max_edge: 960,
    }
}

struct PreviewJob {
    rt: Arc<tokio::runtime::Runtime>,
    bg: gpui::BackgroundExecutor,
    svg: gpui::SvgRenderer,
    target: v1::Target,
    key: String,
    generation: u64,
    is_project_file: bool,
}

pub(super) fn scoped_target_for_source(
    session: &DesktopSession,
    agent_target: Option<&AgentTarget>,
    source: &AkDesignSource,
) -> (v1::Target, AkDesignScopeKey) {
    let (mut target, default_pid) = session.build_preview_target_for_agent(agent_target);
    let scope = AkDesignScopeKey::from_target(&target, &default_pid);
    if let AkDesignSource::WorkspaceFile { project_id, .. } = source {
        let pid = project_id.trim();
        if !pid.is_empty() {
            target.project_id = Some(pid.to_owned());
        }
    }
    (target, scope)
}

/// Somebody else loaded newer content of this project file, so the card has to load it too.
fn drop_if_outdated(key: &str, cx: &mut App) {
    let shown = cx
        .try_global::<AkDesignCardCache>()
        .and_then(|cache| cache.shown_digest(key));
    let is_outdated =
        shown.is_some_and(|shown| latest_digest(key, cx).is_some_and(|latest| latest != shown));
    if is_outdated {
        cx.default_global::<AkDesignCardCache>().remove(key);
    }
}

fn start_card_load_with_target(
    session: &DesktopSession,
    source: AkDesignSource,
    scope: &AkDesignScopeKey,
    mut target: v1::Target,
    cx: &mut Context<DesktopSession>,
) -> AkDesignCardStatus {
    let key = source.cache_key(&scope.environment_id, &scope.mission_id, &scope.project_id);
    let is_project_file = matches!(source, AkDesignSource::WorkspaceFile { .. });
    if is_project_file {
        drop_if_outdated(&key, cx);
    }
    let generation = match cx.default_global::<AkDesignCardCache>().begin_load(&key) {
        Ok(g) => g,
        Err(status) => return status,
    };
    let default_pid = if !scope.project_id.trim().is_empty() {
        scope.project_id.trim().to_owned()
    } else {
        target.project_id.as_deref().unwrap_or("").trim().to_owned()
    };
    let (pid, title) = match &source {
        AkDesignSource::WorkspaceFile { project_id, .. } => {
            let pid = if project_id.trim().is_empty() {
                default_pid
            } else {
                project_id.trim().to_owned()
            };
            if !pid.is_empty() {
                target.project_id = Some(pid.clone());
            }
            (pid, source.display_title())
        }
        AkDesignSource::Inline { title, .. } => (default_pid, title.clone()),
        AkDesignSource::Attachment { .. } => (default_pid, source.display_title()),
    };
    let req = preview_req(&target, pid, source.request_source(), title);
    let job = PreviewJob::new(session, target, key, generation, is_project_file, cx);
    let handle = job.rt.spawn(session.render_design_preview(req));
    cx.spawn(async move |this, cx| job.finish(&this, handle, cx).await)
        .detach();
    AkDesignCardStatus::Loading { generation }
}

pub(super) fn start_card_load(
    session: &DesktopSession,
    agent_target: Option<&AgentTarget>,
    source: AkDesignSource,
    cx: &mut Context<DesktopSession>,
) -> AkDesignCardStatus {
    let (target, scope) = scoped_target_for_source(session, agent_target, &source);
    start_card_load_with_target(session, source, &scope, target, cx)
}

pub fn refresh_design_card(
    session: &DesktopSession,
    source: AkDesignSource,
    scope: &AkDesignScopeKey,
    target: v1::Target,
    cx: &mut Context<DesktopSession>,
) {
    let key = source.cache_key(&scope.environment_id, &scope.mission_id, &scope.project_id);
    cx.default_global::<AkDesignCardCache>().remove(&key);
    let _ = start_card_load_with_target(session, source, scope, target, cx);
    cx.notify();
}

impl PreviewJob {
    fn new(
        session: &DesktopSession,
        target: v1::Target,
        key: String,
        generation: u64,
        is_project_file: bool,
        cx: &Context<DesktopSession>,
    ) -> Self {
        Self {
            rt: session.rt.clone(),
            bg: cx.background_executor().clone(),
            svg: cx.svg_renderer(),
            target,
            key,
            generation,
            is_project_file,
        }
    }

    fn commit(
        &self,
        this: &gpui::WeakEntity<DesktopSession>,
        status: AkDesignCardStatus,
        decoded_bytes: usize,
        cx: &mut gpui::AsyncApp,
    ) {
        let _ = this.update(cx, |_, cx| {
            let c = cx.default_global::<AkDesignCardCache>();
            let is_shown = c.commit_load(&self.key, self.generation, status, decoded_bytes);
            late::ended(&self.key, cx);
            if is_shown {
                cx.notify();
            }
        });
    }

    /// Before the picture is fetched, so that a newer digest from elsewhere is never overwritten.
    fn publish(
        &self,
        this: &gpui::WeakEntity<DesktopSession>,
        resp: &RenderDesignPreviewResponse,
        cx: &mut gpui::AsyncApp,
    ) {
        let digest = canonical_expected_sha256(&resp.content_sha256);
        if !self.is_project_file || digest.is_empty() {
            return;
        }
        // Without a session nobody is left who could ask for it.
        this.update(cx, |_, cx| {
            let cache = cx.default_global::<AkDesignCardCache>();
            if cache.is_loading(&self.key, self.generation) {
                publish_digest(self.key.clone(), digest.to_owned(), cx);
            }
        })
        .ok();
    }

    async fn finish(
        self,
        this: &gpui::WeakEntity<DesktopSession>,
        handle: tokio::task::JoinHandle<
            Result<RenderDesignPreviewResponse, akort_client::ClientError>,
        >,
        cx: &mut gpui::AsyncApp,
    ) {
        let res = handle
            .await
            .map_err(|j| format!("preview task failed: {j}"))
            .and_then(|r| r.map_err(|e| e.to_string()));
        let resp = match res {
            Ok(r) => r,
            Err(message) => {
                return self.commit(this, AkDesignCardStatus::Error { message }, 0, cx);
            }
        };
        self.publish(this, &resp, cx);
        if !resp.unavailable_reason.is_empty() && resp.png_artifact_id.is_empty() {
            let st = AkDesignCardStatus::Unavailable {
                reason: resp.unavailable_reason,
            };
            return self.commit(this, st, 0, cx);
        }
        let (image, bytes, image_error) = self.fetch_png(this, &resp, cx).await;
        let st = AkDesignCardStatus::Ready {
            response: Box::new(resp),
            image,
            image_error,
        };
        self.commit(this, st, bytes, cx);
    }

    async fn fetch_png(
        &self,
        this: &gpui::WeakEntity<DesktopSession>,
        resp: &RenderDesignPreviewResponse,
        cx: &mut gpui::AsyncApp,
    ) -> (Option<Arc<RenderImage>>, usize, Option<String>) {
        if resp.png_artifact_id.is_empty() {
            let reason = "The host sent no picture of this design".to_owned();
            return (None, 0, Some(reason));
        }
        let sha = canonical_expected_sha256(&resp.png_sha256).to_owned();
        let (id, target) = (resp.png_artifact_id.clone(), self.target.clone());
        let Ok(rpc) = this.update(cx, |s, _| s.fetch_artifact(target, &id, &sha)) else {
            let reason = "The conversation was closed".to_owned();
            return (None, 0, Some(reason));
        };
        let fetch = self.rt.spawn(async move {
            let stream = rpc.await.map_err(|e| e.to_string())?;
            collect_artifact_bytes(stream, MAX_IMAGE_BYTES)
                .await
                .map_err(|e| e.to_string())
        });
        let bytes = match fetch
            .await
            .map_err(|j| format!("artifact fetch task failed: {j}"))
            .and_then(|r| r)
        {
            Ok(b) => b,
            Err(e) => return (None, 0, Some(e)),
        };
        match decode_image_off_thread(SupportedImageFormat::Png, bytes, self.svg.clone(), &self.bg)
            .await
        {
            Ok((im, w, h)) => (
                Some(im),
                (w as usize).saturating_mul(h as usize).saturating_mul(4),
                None,
            ),
            Err(e) => (None, 0, Some(e.to_string())),
        }
    }
}
