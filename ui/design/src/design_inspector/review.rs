//! Which design revision is on screen, and whether feedback about it may still be sent.

use super::loader::LoadedDesign;
use super::picture_canvas::PictureCanvasState;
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

/// Why `reviewed` cannot be approved right now; a native design must be on screen as a picture.
pub fn approve_block(
    session: &DesktopSession,
    reviewed: &ArtifactCacheKey,
    cx: &App,
) -> Option<&'static str> {
    if let Some(reason) = review_block(session, reviewed, cx) {
        return Some(reason);
    }
    if live_design(session, &reviewed.node_id).is_some_and(|live| !is_native(&live.artifact)) {
        return None;
    }
    let ui = cx.try_global::<DesignInspectorUiState>();
    match ui.map(|ui| &ui.fetch_state) {
        Some(ArtifactFetchState::Loaded { design, .. }) => {
            picture_block(design, cx.try_global::<PictureCanvasState>())
        }
        Some(ArtifactFetchState::Error { problem, .. }) => Some(problem.heading()),
        _ => Some("Wait for the preview to open"),
    }
}

/// A picture of another design does not count, nor one that no window could paint.
fn picture_block(
    design: &Arc<LoadedDesign>,
    canvas: Option<&PictureCanvasState>,
) -> Option<&'static str> {
    if design.scene.artboards.is_empty() {
        return Some("This design has no artboards to approve");
    }
    match canvas.filter(|canvas| canvas.is_showing(design)) {
        Some(canvas) if canvas.was_painted() => None,
        Some(canvas) if !canvas.has_picture() && canvas.problem().is_some() => {
            Some("This artboard could not be drawn. Refresh to try again")
        }
        _ => Some("Wait for the design to be drawn"),
    }
}

/// Why `window` cannot approve `reviewed`, although another window may have shown it.
pub(super) fn window_block(
    session: &DesktopSession,
    reviewed: &ArtifactCacheKey,
    window: WindowId,
    cx: &App,
) -> Option<&'static str> {
    let live = live_design(session, &reviewed.node_id);
    let is_drawn_here = live.is_some_and(|live| is_native(&live.artifact));
    let was_painted = cx
        .try_global::<PictureCanvasState>()
        .is_some_and(|canvas| canvas.was_painted_in(window));
    (is_drawn_here && !was_painted).then_some("Look at the design in this window first")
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
