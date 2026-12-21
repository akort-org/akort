//! Standalone `.akdesign` / `.fig` preview orchestration and inspector rendering.

use std::fmt;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, FontWeight, ImageSource, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, RenderImage, Stateful, StatefulInteractiveElement,
    Styled, StyledImage as _, div, img, px,
};

use super::model::{self, DesignDocument};
use super::state::{
    DesignInspectorUiState, cached_canvas_layers, cached_tree_layers, canonical_expected_sha256,
};
use super::steer::collect_artifact_bytes;
use crate::components::{self, icon, metadata, mono, pill_chip, section_label, text};
use crate::session::DesktopSession;
use crate::theme::{self, AgentState, size};
use crate::v1::{self, RenderDesignPreviewRequest, RenderDesignPreviewResponse};
use crate::views::agent_chat::decode::{
    MAX_IMAGE_BYTES, SupportedImageFormat, decode_image_off_thread,
};

const MAX_DIAG: usize = 50;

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

fn hrow(gap: f32) -> Div {
    div().flex().flex_row().items_center().gap(px(gap))
}

fn vbox(gap: f32) -> Div {
    div().flex().flex_col().gap(px(gap))
}

fn icon_btn(id: &'static str, label: &'static str, glyph: &'static str) -> Stateful<Div> {
    components::secondary_button(id, label)
        .debug_selector(move || id.to_owned())
        .h(px(26.0))
        .gap(px(4.0))
        .child(icon(glyph, 12.0, theme::MUTED))
}

fn status_badge(state: &AkDesignPreviewState, bump: f32) -> Div {
    let (label, fill, col) = match state {
        AkDesignPreviewState::Idle | AkDesignPreviewState::Loading { .. } => (
            "Loading".into(),
            theme::STATUS_BLUE,
            AgentState::Waiting.color(),
        ),
        AkDesignPreviewState::Unavailable { .. } => (
            "UNAVAILABLE".into(),
            theme::STATUS_WARN,
            AgentState::NeedsYou.color(),
        ),
        AkDesignPreviewState::Error { .. } => ("ERROR".into(), theme::STATUS_RED, theme::DANGER),
        AkDesignPreviewState::Ready { response: r, .. } => {
            match (r.error_count, r.warning_count, r.check_passed) {
                (e, _, _) if e > 0 => (format!("{e} err"), theme::STATUS_RED, theme::DANGER),
                (_, 0, false) => ("FAIL".into(), theme::STATUS_RED, theme::DANGER),
                (_, w, _) if w > 0 => (
                    format!("{w} warn"),
                    theme::STATUS_WARN,
                    AgentState::NeedsYou.color(),
                ),
                _ => (
                    "PASS".into(),
                    theme::STATUS_POSITIVE,
                    AgentState::Running.color(),
                ),
            }
        }
    };
    hrow(0.0)
        .h(px(20.0))
        .px(px(7.0))
        .rounded(px(5.0))
        .bg(fill)
        .text_size(theme::type_px(size::TRAY_LABEL, bump))
        .text_color(col)
        .font_weight(FontWeight::MEDIUM)
        .child(label)
}

fn render_header(
    session: &DesktopSession,
    state: &AkDesignPreviewState,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let src = state.source();
    let title = match state {
        AkDesignPreviewState::Ready { response, .. } if !response.title.trim().is_empty() => {
            response.title.clone()
        }
        _ => src
            .map(AkDesignSource::display_title)
            .unwrap_or_else(|| "Design".into()),
    };
    let pill = src.map_or(".akdesign", AkDesignSource::pill_label);
    let gates =
        !session.snapshot.design_gates.is_empty() || !session.snapshot.design_artifacts.is_empty();
    let (cl_lbl, cl_ic) = if gates {
        ("Gates", "layers")
    } else {
        ("Close", "x")
    };
    let refresh = icon_btn("akdesign-refresh", "Refresh", "rotate-cw")
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| refresh_akdesign_source(s, cx)));
    let close = icon_btn("akdesign-close", cl_lbl, cl_ic)
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| close_akdesign_source(cx)));
    let left = hrow(8.0)
        .min_w_0()
        .child(icon("drafting-compass", 13.0, theme::ACCENT))
        .child(mono(size::CHROME_SMALL + bump, theme::INK, title))
        .child(
            pill_chip(pill, true)
                .h(px(20.0))
                .debug_selector(move || format!("akdesign-pill-{pill}")),
        )
        .child(status_badge(state, bump));
    hrow(8.0)
        .debug_selector(|| "akdesign-header".into())
        .justify_between()
        .flex_none()
        .px(px(12.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .bg(theme::NAV)
        .child(left)
        .child(hrow(6.0).child(refresh).child(close))
        .into_any_element()
}

fn render_diagnostics_card(resp: &RenderDesignPreviewResponse, bump: f32) -> AnyElement {
    let summary = if resp.error_count == 0
        && resp.warning_count == 0
        && resp.info_count == 0
        && resp.check_passed
    {
        "PASS".into()
    } else {
        format!(
            "{} err · {} warn · {} info",
            resp.error_count, resp.warning_count, resp.info_count
        )
    };
    let top = hrow(6.0)
        .justify_between()
        .child(section_label("DIAGNOSTICS"))
        .child(super::mono_small(summary, theme::TERTIARY, bump));
    let card = super::section_card()
        .debug_selector(|| "akdesign-diagnostics-card".into())
        .child(top);
    if resp.diagnostics.is_empty() {
        let (ic, col, msg) = if resp.check_passed {
            (
                "circle-check",
                AgentState::Running.color(),
                "All design checks passed.",
            )
        } else {
            ("info", theme::MUTED, "No diagnostic items reported.")
        };
        let row = hrow(6.0)
            .child(icon(ic, 12.0, col))
            .child(metadata(size::TRAY_LABEL + bump, msg));
        return card.child(row).into_any_element();
    }
    let mut list = vbox(6.0);
    for d in resp.diagnostics.iter().take(MAX_DIAG) {
        let sev = d.severity.trim().to_ascii_lowercase();
        let (ic, col) = match sev.as_str() {
            "error" | "err" => ("circle-x", theme::DANGER),
            "warning" | "warn" => ("triangle", AgentState::NeedsYou.color()),
            _ => ("info", theme::MUTED),
        };
        let rule = if d.rule.is_empty() {
            sev
        } else {
            d.rule.clone()
        };
        let mut head =
            hrow(5.0)
                .child(icon(ic, 11.0, col))
                .child(mono(size::TRAY_LABEL + bump, col, rule));
        if !d.node_id.is_empty() {
            head = head.child(super::mono_small(
                format!("#{}", d.node_id),
                theme::TERTIARY,
                bump,
            ));
        }
        let item = vbox(2.0)
            .p(px(6.0))
            .rounded(px(5.0))
            .bg(theme::TILE)
            .border_1()
            .border_color(theme::HAIRLINE)
            .child(head)
            .child(text(
                size::TRAY_LABEL + bump,
                theme::BODY,
                d.message.clone(),
            ));
        list = list.child(item);
    }
    if resp.diagnostics.len() > MAX_DIAG {
        let more = format!("+{} more diagnostics", resp.diagnostics.len() - MAX_DIAG);
        list = list.child(metadata(size::TRAY_LABEL + bump, more));
    }
    card.child(list).into_any_element()
}

fn render_artboard_card(
    resp: &RenderDesignPreviewResponse,
    image: Option<&Arc<RenderImage>>,
    image_error: Option<&str>,
    bump: f32,
) -> AnyElement {
    let (w, h) = if resp.width > 0 && resp.height > 0 {
        (resp.width, resp.height)
    } else if let Some(im) = image {
        let s = im.size(0);
        (s.width.0.max(0) as u32, s.height.0.max(0) as u32)
    } else {
        (0, 0)
    };
    let dims = if w > 0 && h > 0 {
        format!("{w}×{h}")
    } else {
        "—".into()
    };
    let meta = hrow(6.0)
        .child(super::mono_small(dims, theme::MUTED, bump))
        .children(
            resp.cache_hit
                .then(|| pill_chip("cached", false).h(px(18.0))),
        );
    let head = hrow(8.0)
        .justify_between()
        .child(section_label("ARTBOARD PREVIEW"))
        .child(meta);
    let mut card = super::section_card()
        .debug_selector(|| "akdesign-artboard-card".into())
        .child(head);
    if let Some(err) = image_error {
        let msg = format!("PNG preview decode failed: {err}");
        let ban = hrow(6.0)
            .p(px(8.0))
            .rounded(px(6.0))
            .bg(theme::STATUS_RED)
            .child(icon("circle-x", 12.0, theme::DANGER))
            .child(text(size::TRAY_LABEL + bump, theme::DANGER, msg));
        card = card.child(ban);
    }
    let stage = if let Some(im) = image {
        let s = if w > 0 && h > 0 {
            (720.0 / w as f32).min(520.0 / h as f32).min(1.0)
        } else {
            1.0
        };
        let (dw, dh) = if w > 0 && h > 0 {
            ((w as f32 * s).max(1.0), (h as f32 * s).max(1.0))
        } else {
            (360.0, 240.0)
        };
        let el = img(ImageSource::from(Arc::clone(im)))
            .w(px(dw))
            .h(px(dh))
            .object_fit(ObjectFit::Contain);
        div()
            .debug_selector(|| "akdesign-artboard-img".into())
            .flex()
            .items_center()
            .justify_center()
            .p(px(16.0))
            .rounded(px(8.0))
            .bg(theme::DOTS)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(el)
    } else {
        div()
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .rounded(px(8.0))
            .bg(theme::DOTS)
            .border_1()
            .border_color(theme::HAIRLINE)
            .child(metadata(
                size::CHROME_SMALL + bump,
                "No rendered PNG artboard available.",
            ))
    };
    card.child(stage).into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn state_card(
    sel: &'static str,
    glyph: Option<(&'static str, theme::Token)>,
    heading: &'static str,
    body: String,
    color: theme::Token,
    retry: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut card = super::section_card().debug_selector(move || sel.to_owned());
    card = match glyph {
        Some((g, c)) => card.child(
            hrow(6.0)
                .child(icon(g, 13.0, c))
                .child(section_label(heading)),
        ),
        None => card.child(section_label(heading)),
    };
    card = card.child(text(size::CHROME_SMALL + bump, color, body));
    if retry {
        let btn = icon_btn("akdesign-retry", "Retry", "rotate-cw")
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| refresh_akdesign_source(s, cx)));
        card = card.child(hrow(0.0).child(btn));
    }
    div().flex_1().p(px(16.0)).child(card).into_any_element()
}

fn render_ready(
    session: &DesktopSession,
    resp: &RenderDesignPreviewResponse,
    doc: Option<&Arc<DesignDocument>>,
    image: Option<&Arc<RenderImage>>,
    image_error: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let center = vbox(10.0)
        .id("akdesign-center-scroll")
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .p(px(12.0))
        .overflow_y_scroll()
        .child(render_artboard_card(resp, image, image_error, bump));
    let diag = render_diagnostics_card(resp, bump);
    let mut row = div()
        .flex()
        .flex_row()
        .flex_1()
        .min_h(px(0.0))
        .overflow_hidden();
    if let Some(doc) = doc {
        let sel = cx
            .try_global::<DesignInspectorUiState>()
            .and_then(|u| u.selected_artboard_id.clone());
        let ab = sel
            .as_deref()
            .filter(|id| doc.artboards.iter().any(|b| b.id == *id))
            .or_else(|| doc.artboards.first().map(|b| b.id.as_str()))
            .map(str::to_owned);
        if let Some(ab) = ab.as_deref() {
            let (tree, canvas) = (
                cached_tree_layers(doc, ab, cx),
                cached_canvas_layers(doc, ab, cx),
            );
            let left = super::render_layer_pane(session, doc, Some(ab), &tree, bump, cx);
            let right = super::render_inspector_pane(
                Some(doc),
                Some(canvas.as_ref()),
                Some(diag),
                bump,
                cx,
            );
            row = row.child(left).child(center).child(right);
        } else {
            row = row.child(center).child(super::render_inspector_pane(
                Some(doc),
                None,
                Some(diag),
                bump,
                cx,
            ));
        }
    } else {
        let right = vbox(10.0)
            .id("akdesign-diag-scroll")
            .flex_none()
            .w(px(super::RIGHT_PANE_W))
            .h_full()
            .p(px(12.0))
            .border_l_1()
            .border_color(theme::HAIRLINE)
            .overflow_y_scroll()
            .child(diag);
        row = row.child(center).child(right);
    }
    row.into_any_element()
}

pub fn render_akdesign_inspector(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let state = cx
        .default_global::<DesignInspectorUiState>()
        .akdesign_state
        .clone();
    let header = render_header(session, &state, bump, cx);
    let body = match &state {
        AkDesignPreviewState::Idle | AkDesignPreviewState::Loading { .. } => {
            let t = state
                .source()
                .map(AkDesignSource::display_title)
                .unwrap_or_else(|| "design".into());
            state_card(
                "akdesign-loading-card",
                None,
                "RENDERING PREVIEW",
                format!("Rendering {t}…"),
                theme::MUTED,
                false,
                bump,
                cx,
            )
        }
        AkDesignPreviewState::Unavailable { reason, .. } => state_card(
            "akdesign-unavailable-card",
            Some(("triangle", AgentState::NeedsYou.color())),
            "PREVIEW UNAVAILABLE",
            reason.clone(),
            theme::BODY,
            true,
            bump,
            cx,
        ),
        AkDesignPreviewState::Error { message, .. } => state_card(
            "akdesign-error-card",
            Some(("circle-x", theme::DANGER)),
            "PREVIEW FAILED",
            message.clone(),
            theme::DANGER,
            true,
            bump,
            cx,
        ),
        AkDesignPreviewState::Ready {
            response,
            parsed_doc,
            image,
            image_error,
            ..
        } => render_ready(
            session,
            response,
            parsed_doc.as_ref(),
            image.as_ref(),
            image_error.as_deref(),
            bump,
            cx,
        ),
    };
    vbox(0.0)
        .flex_1()
        .min_h(px(0.0))
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(header)
        .child(body)
        .into_any_element()
}
