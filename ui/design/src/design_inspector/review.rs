//! Which design revision is on screen, and whether feedback about it may still be sent.

use super::loader::LoadedDesign;
use super::picture_canvas::PictureCanvasState;
use super::presence::PaintedFrame;
use super::selection::active_artboard;
use super::*;
use gpui::WindowId;

pub(super) const OUTDATED: &str = "A newer version is out. Review it first";
const PIN_OUTDATED: &str =
    "This note belongs to an older version. Place it again on the latest one";
const FEEDBACK_OUTDATED: &str = "You wrote this for an older version. Confirm it first";

/// The revision on screen; it changes only when the owner opens a newer one.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayedDesign {
    pub key: ArtifactCacheKey,
    pub artifact: v1::DesignArtifact,
}

impl DisplayedDesign {
    fn new(node_id: &str, artifact: &v1::DesignArtifact) -> Self {
        Self {
            key: ArtifactCacheKey::new(node_id, artifact),
            artifact: artifact.clone(),
        }
    }

    /// The daemon re-numbers an unchanged design when it records some decisions.
    fn has_same_content(&self, other: &Self) -> bool {
        self.key.node_id == other.key.node_id
            && !self.key.content_digest.is_empty()
            && canonical_expected_sha256(&self.key.content_digest)
                == canonical_expected_sha256(&other.key.content_digest)
            && self.artifact.source == other.artifact.source
    }
}

fn live_design(session: &DesktopSession, node_id: &str) -> Option<DisplayedDesign> {
    active_design_artifact(session, node_id).map(|artifact| DisplayedDesign::new(node_id, artifact))
}

pub(super) fn is_loaded(ui: &DesignInspectorUiState, key: &ArtifactCacheKey) -> bool {
    matches!(&ui.fetch_state, ArtifactFetchState::Loaded { key: loaded, .. } if loaded == key)
}

fn carry_forward(ui: &mut DesignInspectorUiState, from: &ArtifactCacheKey, to: &ArtifactCacheKey) {
    let loaded = match &mut ui.fetch_state {
        ArtifactFetchState::Loaded { key, .. } => Some(key),
        _ => None,
    };
    let bound = [
        loaded,
        ui.pending_pin.as_mut().map(|pin| &mut pin.artifact),
        ui.sending_pins
            .get_mut(&from.node_id)
            .map(pin::SendingPin::artifact_mut),
        ui.feedback_artifact.as_mut(),
        ui.pending_decisions
            .get_mut(&from.node_id)
            .and_then(PendingDecision::artifact_mut),
    ];
    for key in bound.into_iter().flatten().filter(|key| *key == from) {
        *key = to.clone();
    }
}

/// Keeps the design the owner is looking at on screen when a newer revision arrives.
pub fn sync_displayed_design(
    session: &DesktopSession,
    node_id: &str,
    cx: &mut App,
) -> Option<DisplayedDesign> {
    let live = live_design(session, node_id);
    let ui = cx.default_global::<DesignInspectorUiState>();
    let next = match (ui.displayed.take(), live) {
        (_, None) => None,
        (Some(shown), Some(live)) if shown.has_same_content(&live) => {
            carry_forward(ui, &shown.key, &live.key);
            Some(live)
        }
        (Some(shown), Some(live))
            if shown.key.node_id == live.key.node_id
                && (!is_native(&shown.artifact) || is_loaded(ui, &shown.key)) =>
        {
            Some(shown)
        }
        (_, Some(live)) => Some(live),
    };
    ui.displayed.clone_from(&next);
    next
}

/// The revision waiting behind the one on screen, if any.
pub(super) fn newer_design(
    session: &DesktopSession,
    shown: &ArtifactCacheKey,
) -> Option<v1::DesignArtifact> {
    live_design(session, &shown.node_id)
        .filter(|live| live.key != *shown)
        .map(|live| live.artifact)
}

/// Brings the newest revision on screen; notes and feedback stay bound to the one they were written on.
pub fn review_newer_design(
    session: &DesktopSession,
    node_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.displayed = None;
    ui.last_status = None;
    if let Some(shown) = sync_displayed_design(session, node_id, cx) {
        ensure_artifact_loaded(session, node_id, &shown.artifact, cx);
    }
    cx.notify();
}

/// Why nothing can be said about `reviewed` right now; `None` once it is the live revision and open.
///
/// A design that this platform cannot draw counts as open; only [`approve_block`] asks for the picture.
pub fn review_block(
    session: &DesktopSession,
    reviewed: &ArtifactCacheKey,
    cx: &App,
) -> Option<&'static str> {
    let Some(live) = live_design(session, &reviewed.node_id) else {
        return Some("Attach a design first");
    };
    if live.key != *reviewed {
        return Some(OUTDATED);
    }
    if reviewed.content_digest.is_empty() || reviewed.revision == 0 {
        return Some("This design has no version to review");
    }
    let ui = cx
        .try_global::<DesignInspectorUiState>()
        .filter(|ui| ui.displayed.as_ref().is_some_and(|d| d.key == *reviewed));
    let Some(ui) = ui else {
        return Some("Open this version first");
    };
    match ArtifactSource::of(&live.artifact) {
        Some(ArtifactSource::Native { .. }) => {}
        Some(ArtifactSource::LinkedFigma { .. }) => return None,
        None => return Some("This version has no design to review"),
    }
    match &ui.fetch_state {
        ArtifactFetchState::Loaded { key, .. } if key == reviewed => None,
        ArtifactFetchState::Error { key, problem } if key == reviewed => {
            (!problem.is_unsupported()).then_some("The preview did not open. Refresh to try again")
        }
        _ => Some("Wait for the preview to open"),
    }
}

/// Why `reviewed` cannot be approved in any window right now.
///
/// The latest frame of a window must show exactly this revision, its bytes and the selected artboard.
pub fn approve_block(
    session: &DesktopSession,
    reviewed: &ArtifactCacheKey,
    cx: &App,
) -> Option<&'static str> {
    approve_block_in(session, reviewed, None, cx)
}

/// Like [`approve_block`], but only the frame of `window` counts if there is one.
pub(super) fn approve_block_in(
    session: &DesktopSession,
    reviewed: &ArtifactCacheKey,
    window: Option<WindowId>,
    cx: &App,
) -> Option<&'static str> {
    if let Some(reason) = review_block(session, reviewed, cx) {
        return Some(reason);
    }
    if live_design(session, &reviewed.node_id).is_some_and(|live| !is_native(&live.artifact)) {
        return None;
    }
    let ui = cx.try_global::<DesignInspectorUiState>();
    let (ui, design) = match ui.map(|ui| (ui, &ui.fetch_state)) {
        Some((ui, ArtifactFetchState::Loaded { design, .. })) => (ui, design),
        Some((_, ArtifactFetchState::Error { problem, .. })) => return Some(problem.heading()),
        _ => return Some("Wait for the preview to open"),
    };
    let Some(artboard) = active_artboard(design, ui.selected_artboard_id.as_deref()) else {
        return Some("This design has no artboards to approve");
    };
    let wanted = PaintedFrame {
        review: Some(reviewed.clone()),
        sha256: canonical_expected_sha256(&reviewed.content_digest).to_owned(),
        artboard: artboard.id.clone(),
    };
    let windows = cx
        .try_global::<PictureCanvasState>()
        .filter(|_| ui.akdesign_source().is_none())
        .map(|canvas| &canvas.windows);
    let is_anywhere = windows.is_some_and(|all| all.painted().any(|frame| *frame == wanted));
    if !is_anywhere {
        return Some(undrawn_reason(design, cx));
    }
    let is_here = |window| windows.and_then(|all| all.painted_in(window)) == Some(&wanted);
    (!window.is_none_or(is_here)).then_some("Look at the design in this window first")
}

fn undrawn_reason(design: &Arc<LoadedDesign>, cx: &App) -> &'static str {
    let failed = cx.try_global::<PictureCanvasState>().is_some_and(|canvas| {
        canvas.is_showing(design) && !canvas.has_picture() && canvas.problem().is_some()
    });
    if failed {
        "This artboard could not be drawn. Refresh to try again"
    } else {
        "Wait for the design to be drawn"
    }
}

fn bound_block(
    session: &DesktopSession,
    bound: &ArtifactCacheKey,
    outdated: &'static str,
    cx: &App,
) -> Option<&'static str> {
    let displayed = cx
        .try_global::<DesignInspectorUiState>()
        .and_then(|ui| ui.displayed.as_ref());
    if displayed.is_some_and(|shown| shown.key != *bound) {
        return Some(outdated);
    }
    review_block(session, bound, cx).map(
        |reason| {
            if reason == OUTDATED { outdated } else { reason }
        },
    )
}

/// Why the placed note cannot be sent.
pub fn pin_block(session: &DesktopSession, cx: &App) -> Option<&'static str> {
    let ui = cx.try_global::<DesignInspectorUiState>();
    let is_sending = |ui: &DesignInspectorUiState| {
        let placed = ui.pending_pin.as_ref().map(|pin| &pin.artifact.node_id);
        let node_id = placed.or(ui.selected_node_id.as_ref());
        node_id.is_some_and(|node_id| ui.sending_pins.contains_key(node_id))
    };
    if ui.is_some_and(is_sending) {
        return Some(pin::SENDING);
    }
    match ui.and_then(|ui| ui.pending_pin.as_ref()) {
        Some(pin) => bound_block(session, &pin.artifact, PIN_OUTDATED, cx),
        None => Some("Place the note first"),
    }
}

/// Why the written change request cannot be sent.
pub fn feedback_block(session: &DesktopSession, cx: &App) -> Option<&'static str> {
    let written_for = cx
        .try_global::<DesignInspectorUiState>()
        .and_then(|ui| ui.feedback_artifact.as_ref());
    match written_for {
        Some(key) => bound_block(session, key, FEEDBACK_OUTDATED, cx),
        None => Some("Open the design first"),
    }
}

/// The owner says the written change request also applies to the revision on screen.
pub fn confirm_feedback(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    let shown = cx
        .default_global::<DesignInspectorUiState>()
        .displayed
        .as_ref()
        .map(|shown| shown.key.clone())
        .ok_or("Open the design first")?;
    if let Some(reason) = review_block(session, &shown, cx) {
        return Err(reason);
    }
    cx.default_global::<DesignInspectorUiState>()
        .feedback_artifact = Some(shown);
    cx.notify();
    Ok(())
}
