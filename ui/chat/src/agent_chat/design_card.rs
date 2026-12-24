//! Inline `.akdesign` OLED visual cards for agent chat transcripts (fenced blocks, workspace links, attachments).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use gpui::{App, Context, Global, RenderImage};

use super::decode::{MAX_IMAGE_BYTES, SupportedImageFormat, decode_image_off_thread};
use super::media::build_transcript_attachment_target;
use crate::chat_view::late;
use crate::v1::{
    self, Attachment, RenderDesignPreviewRequest, RenderDesignPreviewResponse, TranscriptItem,
};
use akort_ui_design::design_inspector::akdesign::{AkDesignScopeKey, AkDesignSource};
use akort_ui_design::design_inspector::state::canonical_expected_sha256;
use akort_ui_design::design_inspector::steer::collect_artifact_bytes;
use akort_ui_session::session::{AgentTarget, DesktopSession};

mod render;
pub use render::render_inert_design_card;
pub(crate) use render::{render_attachment_design_card, render_inline_design_card};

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

struct DesignCardEntry(AkDesignCardStatus, usize, Option<String>);

#[derive(Default)]
pub struct AkDesignCardCache {
    entries: HashMap<String, DesignCardEntry>,
    lru: Vec<String>,
    in_flight: HashSet<String>,
    view_modes: HashMap<String, AkDesignCardViewMode>,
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

    fn get_and_touch(&mut self, key: &str) -> Option<(AkDesignCardStatus, Option<String>)> {
        let out = self.entries.get(key).map(|e| (e.0.clone(), e.2.clone()))?;
        self.touch(key);
        Some(out)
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
            if let Some(old) = self.entries.remove(&evicted) {
                self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(old.1);
            }
        }
    }

    fn insert_entry(&mut self, key: String, entry: DesignCardEntry) {
        if let Some(old) = self.entries.remove(&key) {
            self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(old.1);
        }
        self.total_decoded_bytes = self.total_decoded_bytes.saturating_add(entry.1);
        self.entries.insert(key.clone(), entry);
        self.touch(&key);
        self.evict();
    }

    fn begin_load(&mut self, key: &str) -> Result<u64, (AkDesignCardStatus, Option<String>)> {
        if let Some(existing) = self.get_and_touch(key) {
            return Err(existing);
        }
        if self.in_flight.len() >= MAX_CONCURRENT_DESIGN_CARD_LOADS {
            return Err((AkDesignCardStatus::Loading { generation: 0 }, None));
        }
        self.generation = self.generation.wrapping_add(1);
        let g = self.generation;
        self.in_flight.insert(key.to_owned());
        self.insert_entry(
            key.to_owned(),
            DesignCardEntry(AkDesignCardStatus::Loading { generation: g }, 0, None),
        );
        Ok(g)
    }

    fn commit_load(
        &mut self,
        key: &str,
        generation: u64,
        status: AkDesignCardStatus,
        decoded_bytes: usize,
        resolved_source: Option<String>,
    ) -> bool {
        let ok = matches!(
            self.entries.get(key),
            Some(DesignCardEntry(AkDesignCardStatus::Loading { generation: g }, _, _))
                if *g == generation
        );
        if ok {
            self.insert_cached_for_bytes(key.to_owned(), status, decoded_bytes, resolved_source);
        }
        ok
    }

    pub fn insert_cached_for_bytes(
        &mut self,
        key: String,
        status: AkDesignCardStatus,
        decoded_bytes: usize,
        resolved_source: Option<String>,
    ) {
        self.in_flight.remove(&key);
        self.insert_entry(key, DesignCardEntry(status, decoded_bytes, resolved_source));
    }

    pub(super) fn remove(&mut self, key: &str) {
        self.in_flight.remove(key);
        if let Some(old) = self.entries.remove(key) {
            self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(old.1);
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
        .and_then(|c| c.entries.get(cache_key).map(|e| e.0.clone()))
}

pub fn cached_card_resolved_source(cache_key: &str, cx: &App) -> Option<String> {
    cx.try_global::<AkDesignCardCache>()
        .and_then(|c| c.entries.get(cache_key)?.2.clone())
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

pub(super) fn attachment_design_ext(attachment: &Attachment) -> Option<&'static str> {
    let name = attachment.name.trim().to_ascii_lowercase();
    let mt = attachment.media_type.trim();
    if name.ends_with(".akd")
        || mt.eq_ignore_ascii_case("application/vnd.akort.akd")
        || mt.eq_ignore_ascii_case("text/x-akd")
    {
        Some(".akd")
    } else if name.ends_with(".akdesign")
        || mt.eq_ignore_ascii_case("application/vnd.akort.akdesign")
        || mt.eq_ignore_ascii_case("text/x-akdesign")
    {
        Some(".akdesign")
    } else {
        None
    }
}

pub fn is_akdesign_attachment(attachment: &Attachment) -> bool {
    attachment_design_ext(attachment).is_some()
}

pub(super) fn attachment_display_title(attachment: &Attachment) -> String {
    let (n, i) = (attachment.name.trim(), attachment.id.trim());
    if !n.is_empty() {
        n.to_owned()
    } else if !i.is_empty() {
        i.to_owned()
    } else {
        format!(
            "Attachment{}",
            attachment_design_ext(attachment).unwrap_or(".akdesign")
        )
    }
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

pub fn attachment_card_cache_key(
    session: &DesktopSession,
    target: &AgentTarget,
    attachment: &Attachment,
) -> String {
    let (proto_target, _) = session.build_preview_target_for_agent(Some(target));
    let env_id = attachment
        .artifact
        .as_ref()
        .map(|r| r.environment_id.trim())
        .filter(|id| !id.is_empty())
        .unwrap_or(proto_target.environment_id.trim());
    let mission_id = proto_target.mission_id.as_deref().unwrap_or("").trim();
    let att_id = if !attachment.id.trim().is_empty() {
        attachment.id.trim()
    } else {
        attachment.artifact.as_ref().map_or("", |r| r.id.trim())
    };
    let sha = canonical_expected_sha256(attachment.sha256.trim());
    format!("att:{env_id}:{mission_id}:{att_id}:{sha}")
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

pub fn attachment_inspector_source(
    cache_key: &str,
    attachment: &Attachment,
    cx: &App,
) -> Option<AkDesignSource> {
    Some(AkDesignSource::Inline {
        title: attachment_display_title(attachment),
        source: cached_card_resolved_source(cache_key, cx)?,
        pill: attachment_design_ext(attachment).unwrap_or(".akdesign"),
    })
}

/// Extracts a human-readable title/artboard name from inline `.akdesign` source.
pub fn infer_inline_design_title(source: &str) -> String {
    fn quoted(s: &str) -> Option<&str> {
        let a = s.find('"')? + 1;
        let b = s[a..].find('"')? + a;
        Some(s[a..b].trim()).filter(|c| !c.is_empty())
    }
    let clip = |raw: &str| {
        let mut out: String = raw.chars().take(64).collect();
        if raw.chars().count() > 64 {
            out.push('…');
        }
        out
    };
    for line in source.lines().take(32).map(str::trim) {
        if let Some(rest) = line
            .strip_prefix("// @title")
            .or_else(|| line.strip_prefix("# @title"))
        {
            let t = rest.trim().trim_matches('"');
            if !t.is_empty() {
                return clip(t);
            }
        }
        if let Some(q) = ["artboard", "screen", "page", "frame", "doc", "component"]
            .iter()
            .find_map(|kw| {
                line.strip_prefix(kw)
                    .filter(|r| r.starts_with(char::is_whitespace))
                    .and_then(quoted)
            })
            .or_else(|| {
                line.strip_prefix("\"name\"")
                    .and_then(|r| r.split_once(':'))
                    .and_then(|(_, rhs)| quoted(rhs))
            })
        {
            return clip(q);
        }
    }
    "Inline design".to_owned()
}

fn validate_attachment_meta(attachment: &Attachment) -> Result<(String, String), String> {
    let id = attachment
        .artifact
        .as_ref()
        .map(|r| r.id.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "attachment is missing its artifact reference".to_owned())?;
    let sha = canonical_expected_sha256(attachment.sha256.trim()).to_owned();
    if sha.len() != 64
        || !sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("attachment is missing a valid sha256 integrity digest".into());
    }
    let declared = usize::try_from(attachment.byte_size).unwrap_or(usize::MAX);
    if declared > MAX_AKDESIGN_ATTACHMENT_BYTES {
        return Err(format!(
            "attachment is {declared} bytes; cap is {MAX_AKDESIGN_ATTACHMENT_BYTES}"
        ));
    }
    Ok((id, sha))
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

fn start_card_load_with_target(
    session: &DesktopSession,
    source: AkDesignSource,
    scope: &AkDesignScopeKey,
    mut target: v1::Target,
    cx: &mut Context<DesktopSession>,
) -> AkDesignCardStatus {
    use v1::render_design_preview_request::Source as ProtoSource;
    let key = source.cache_key(&scope.environment_id, &scope.mission_id, &scope.project_id);
    let generation = match cx.default_global::<AkDesignCardCache>().begin_load(&key) {
        Ok(g) => g,
        Err((status, _)) => return status,
    };
    let default_pid = if !scope.project_id.trim().is_empty() {
        scope.project_id.trim().to_owned()
    } else {
        target.project_id.as_deref().unwrap_or("").trim().to_owned()
    };
    let (pid, proto_src, title) = match &source {
        AkDesignSource::WorkspaceFile {
            project_id,
            rel_path,
        } => {
            let pid = if project_id.trim().is_empty() {
                default_pid
            } else {
                project_id.trim().to_owned()
            };
            if !pid.is_empty() {
                target.project_id = Some(pid.clone());
            }
            (
                pid,
                ProtoSource::WorkspacePath(rel_path.clone()),
                source.display_title(),
            )
        }
        AkDesignSource::Inline {
            title, source: s, ..
        } => (
            default_pid,
            ProtoSource::InlineSource(s.clone()),
            title.clone(),
        ),
    };
    let req = preview_req(&target, pid, proto_src, title);
    let job = PreviewJob::new(session, target, key, generation, cx);
    let handle = job.rt.spawn(session.render_design_preview(req));
    cx.spawn(async move |this, cx| job.finish(&this, handle, None, cx).await)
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
        cx: &Context<DesktopSession>,
    ) -> Self {
        Self {
            rt: session.rt.clone(),
            bg: cx.background_executor().clone(),
            svg: cx.svg_renderer(),
            target,
            key,
            generation,
        }
    }

    fn commit(
        &self,
        this: &gpui::WeakEntity<DesktopSession>,
        status: AkDesignCardStatus,
        decoded_bytes: usize,
        resolved_source: Option<String>,
        cx: &mut gpui::AsyncApp,
    ) {
        let _ = this.update(cx, |_, cx| {
            let c = cx.default_global::<AkDesignCardCache>();
            let is_shown = c.commit_load(
                &self.key,
                self.generation,
                status,
                decoded_bytes,
                resolved_source,
            );
            late::ended(&self.key, cx);
            if is_shown {
                cx.notify();
            }
        });
    }

    async fn finish(
        self,
        this: &gpui::WeakEntity<DesktopSession>,
        handle: tokio::task::JoinHandle<
            Result<RenderDesignPreviewResponse, akort_client::ClientError>,
        >,
        resolved_source: Option<String>,
        cx: &mut gpui::AsyncApp,
    ) {
        let res = handle
            .await
            .map_err(|j| format!("preview task failed: {j}"))
            .and_then(|r| r.map_err(|e| e.to_string()));
        let resp = match res {
            Ok(r) => r,
            Err(message) => {
                return self.commit(
                    this,
                    AkDesignCardStatus::Error { message },
                    0,
                    resolved_source,
                    cx,
                );
            }
        };
        if !resp.unavailable_reason.is_empty() && resp.png_artifact_id.is_empty() {
            let st = AkDesignCardStatus::Unavailable {
                reason: resp.unavailable_reason,
            };
            return self.commit(this, st, 0, resolved_source, cx);
        }
        let (image, bytes, image_error) = self.fetch_png(this, &resp, cx).await;
        let st = AkDesignCardStatus::Ready {
            response: Box::new(resp),
            image,
            image_error,
        };
        self.commit(this, st, bytes, resolved_source, cx);
    }

    async fn fetch_png(
        &self,
        this: &gpui::WeakEntity<DesktopSession>,
        resp: &RenderDesignPreviewResponse,
        cx: &mut gpui::AsyncApp,
    ) -> (Option<Arc<RenderImage>>, usize, Option<String>) {
        if resp.png_artifact_id.is_empty() {
            return (None, 0, None);
        }
        let sha = canonical_expected_sha256(&resp.png_sha256).to_owned();
        let (id, target) = (resp.png_artifact_id.clone(), self.target.clone());
        let Ok(rpc) = this.update(cx, |s, _| s.fetch_artifact(target, &id, &sha)) else {
            return (None, 0, None);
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

pub(super) fn start_attachment_card_load(
    session: &DesktopSession,
    target: &AgentTarget,
    item: &TranscriptItem,
    attachment: &Attachment,
    cx: &mut Context<DesktopSession>,
) -> (AkDesignCardStatus, Option<String>) {
    let key = attachment_card_cache_key(session, target, attachment);
    if let Some(existing) = cx.default_global::<AkDesignCardCache>().get_and_touch(&key) {
        return existing;
    }
    let (artifact_id, expected_sha) = match validate_attachment_meta(attachment) {
        Ok(meta) => meta,
        Err(message) => {
            let status = AkDesignCardStatus::Error { message };
            cx.default_global::<AkDesignCardCache>()
                .insert_cached_for_bytes(key, status.clone(), 0, None);
            return (status, None);
        }
    };
    let generation = match cx.default_global::<AkDesignCardCache>().begin_load(&key) {
        Ok(g) => g,
        Err(existing) => return existing,
    };
    let artifact_target = build_transcript_attachment_target(session, target, item, attachment);
    let (preview_target, resolved_pid) = session.build_preview_target_for_agent(Some(target));
    let title = attachment_display_title(attachment);
    let fetch_rpc = session.fetch_artifact(artifact_target, &artifact_id, &expected_sha);
    let job = PreviewJob::new(session, preview_target, key, generation, cx);
    let fetch_handle = job.rt.spawn(async move {
        let stream = fetch_rpc.await.map_err(|e| e.to_string())?;
        let bytes = collect_artifact_bytes(stream, MAX_AKDESIGN_ATTACHMENT_BYTES)
            .await
            .map_err(|e| e.to_string())?;
        String::from_utf8(bytes).map_err(|e| format!("attachment is not valid UTF-8: {e}"))
    });
    cx.spawn(async move |this, cx| {
        let fetched = fetch_handle
            .await
            .map_err(|j| format!("attachment fetch task failed: {j}"))
            .and_then(|res| res);
        let verified_source = match fetched {
            Ok(src) => src,
            Err(message) => {
                return job.commit(&this, AkDesignCardStatus::Error { message }, 0, None, cx);
            }
        };
        let req = preview_req(
            &job.target,
            resolved_pid,
            v1::render_design_preview_request::Source::InlineSource(verified_source.clone()),
            title,
        );
        if let Ok(preview_rpc) = this.update(cx, |s, _| s.render_design_preview(req)) {
            let handle = job.rt.spawn(preview_rpc);
            job.finish(&this, handle, Some(verified_source), cx).await;
        }
    })
    .detach();
    (AkDesignCardStatus::Loading { generation }, None)
}
