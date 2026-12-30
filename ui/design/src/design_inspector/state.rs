//! GPUI-local design inspector selection, gate actions and authorized artifact fetch state.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use akort_client::StoreSnapshot;
use akort_design::ir::CapabilityDiagnostic;
use gpui::{App, Context, Global, Subscription, Task};

use super::akdesign::{AkDesignPreviewState, AkDesignSource};
use super::decision::PendingDecision;
use super::fetch::{DesignProblem, Job, fetch_design};
use super::is_native;
use super::loader::LoadedDesign;
use super::picture_canvas::{PictureCanvasState, clear_design, retry_picture};
use super::pin::SendingPin;
use super::review::DisplayedDesign;
use super::scene::{LayerKind, PageRect};
use super::selection::active_artboard;
use crate::v1;
use akort_ui_kit::text_input;
use akort_ui_session::session::DesktopSession;

#[cfg(test)]
mod tests;

const DESIGN_INPUT_PREFIX: &str = "design-inspector-";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ArtifactCacheKey {
    pub node_id: String,
    pub artifact_id: String,
    pub revision: u64,
    pub content_digest: String,
}

impl ArtifactCacheKey {
    pub fn new(node_id: &str, artifact: &v1::DesignArtifact) -> Self {
        let artifact_id = artifact
            .r#ref
            .as_ref()
            .map(|r| r.id.trim())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{node_id}@{}", artifact.revision));
        Self {
            node_id: node_id.to_owned(),
            artifact_id,
            revision: artifact.revision,
            content_digest: artifact.content_digest.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub enum ArtifactFetchState {
    #[default]
    Idle,
    Loading {
        key: ArtifactCacheKey,
    },
    Loaded {
        key: ArtifactCacheKey,
        design: Arc<LoadedDesign>,
    },
    Error {
        key: ArtifactCacheKey,
        problem: DesignProblem,
    },
}

impl ArtifactFetchState {
    pub fn design(&self) -> Option<&Arc<LoadedDesign>> {
        match self {
            Self::Loaded { design, .. } => Some(design),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateFeedbackMode {
    Revise,
    Waive,
    RevokeWaiver,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingPin {
    /// The revision the pin was placed on.
    pub artifact: ArtifactCacheKey,
    pub artboard_id: String,
    pub layer_id: Option<String>,
    pub layer_kind: Option<LayerKind>,
    /// The page point of the note.
    pub x: f64,
    pub y: f64,
    pub layer_bounds: Option<PageRect>,
}

#[derive(Default)]
pub struct DesignInspectorUiState {
    pub selected_node_id: Option<String>,
    pub selected_artboard_id: Option<String>,
    pub selected_layer_id: Option<String>,
    pub hovered_layer_id: Option<String>,
    pub collapsed_layers: BTreeSet<String>,
    pub pin_mode: bool,
    pub pending_pin: Option<PendingPin>,
    /// Notes the backend has not answered yet, by node; leaving a node does not release its note.
    pub sending_pins: HashMap<String, SendingPin>,
    pub displayed: Option<DisplayedDesign>,
    pub feedback_mode: Option<GateFeedbackMode>,
    /// The revision the written change request is about.
    pub feedback_artifact: Option<ArtifactCacheKey>,
    /// Decisions the backend has not answered yet, by node; leaving a node does not release them.
    pub pending_decisions: HashMap<String, PendingDecision>,
    pub fetch_state: ArtifactFetchState,
    pub fetch_generation: u64,
    /// Dropping a task stops what it waits for.
    pub(super) fetching: Option<Task<()>>,
    pub(super) reading_notes: Option<Task<()>>,
    pub(super) previewing: Option<Task<()>>,
    /// What the engine says about the whole design under review; `None` until it has answered.
    pub document_notes: Option<Result<Vec<CapabilityDiagnostic>, DesignProblem>>,
    pub last_status: Option<String>,
    pub pin_input_sub: Option<Subscription>,
    pub gate_input_sub: Option<Subscription>,
    pub akdesign_state: AkDesignPreviewState,
    pub akdesign_target: Option<v1::Target>,
    pub akdesign_generation: u64,
}

impl DesignInspectorUiState {
    pub fn akdesign_source(&self) -> Option<&AkDesignSource> {
        self.akdesign_state.source()
    }

    pub fn clear_akdesign(&mut self) {
        self.akdesign_generation = self.akdesign_generation.wrapping_add(1);
        self.akdesign_state = AkDesignPreviewState::Idle;
        self.previewing = None;
        self.akdesign_target = None;
    }
}

impl Global for DesignInspectorUiState {}

pub fn canonical_expected_sha256(digest: &str) -> &str {
    digest.strip_prefix("sha256:").unwrap_or(digest)
}

fn node_is_known(snapshot: &StoreSnapshot, node_id: &str) -> bool {
    snapshot.design_gates.contains_key(node_id)
        || snapshot
            .design_artifacts
            .values()
            .any(|artifact| artifact.node_id == node_id)
        || snapshot.plan_nodes.contains_key(node_id)
}

pub fn resolve_inspector_node_id(
    session: &DesktopSession,
    selected_override: Option<&str>,
) -> Option<String> {
    let snapshot = &session.snapshot;
    if let Some(selected) = selected_override.map(str::trim).filter(|id| !id.is_empty())
        && node_is_known(snapshot, selected)
    {
        return Some(selected.to_owned());
    }
    if let Some(agent_id) = session
        .selected_agent_id
        .as_deref()
        .filter(|id| !id.is_empty())
        && let Some(node) = snapshot
            .plan_nodes
            .values()
            .find(|node| node.owner == agent_id)
    {
        return Some(node.id.clone());
    }
    if let Some(node_id) = snapshot
        .design_gates
        .keys()
        .find(|node_id| !node_id.is_empty())
    {
        return Some(node_id.clone());
    }
    if let Some(node_id) = snapshot
        .design_artifacts
        .values()
        .map(|artifact| artifact.node_id.as_str())
        .find(|node_id| !node_id.is_empty())
    {
        return Some(node_id.to_owned());
    }
    snapshot
        .plan_nodes
        .keys()
        .next()
        .filter(|node_id| !node_id.is_empty())
        .cloned()
}

pub fn active_design_artifact<'a>(
    session: &'a DesktopSession,
    node_id: &str,
) -> Option<&'a v1::DesignArtifact> {
    if let Some(gate) = session.design_gate(node_id)
        && let Some(artifact) = gate.artifact.as_ref()
        && artifact.source.is_some()
    {
        return Some(artifact);
    }
    session.design_artifacts_for_node(node_id).last().copied()
}

pub fn ensure_artifact_loaded(
    session: &DesktopSession,
    node_id: &str,
    artifact: &v1::DesignArtifact,
    cx: &mut Context<DesktopSession>,
) {
    if !is_native(artifact) {
        return;
    }
    let key = ArtifactCacheKey::new(node_id, artifact);
    let (generation, preferred) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        let same_key = match &ui.fetch_state {
            ArtifactFetchState::Loading { key: current }
            | ArtifactFetchState::Loaded { key: current, .. }
            | ArtifactFetchState::Error { key: current, .. } => *current == key,
            ArtifactFetchState::Idle => false,
        };
        if same_key {
            return;
        }
        ui.fetch_generation = ui.fetch_generation.wrapping_add(1);
        ui.fetch_state = ArtifactFetchState::Loading { key: key.clone() };
        ui.document_notes = None;
        ui.selected_layer_id = None;
        ui.hovered_layer_id = None;
        ui.last_status = None;
        (ui.fetch_generation, ui.selected_artboard_id.clone())
    };
    clear_design(cx);
    let expected_sha256 = canonical_expected_sha256(&key.content_digest).to_owned();
    let rpc = session.fetch_design_artifact(node_id, &key.artifact_id, &expected_sha256);
    let fetched = fetch_design(session, rpc, expected_sha256, preferred);
    let fetching = cx.spawn(async move |this, cx| {
        let result = fetched.await;
        this.update(cx, |session, cx| {
            if let Some(design) = apply_fetch_outcome(generation, key, result, cx) {
                read_document_notes(session, design, cx);
            }
            cx.notify();
        })
        .ok();
    });
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.fetching = Some(fetching);
    ui.reading_notes = None;
    cx.notify();
}

/// Asks the engine about the whole design under review, after its picture and off the UI thread.
fn read_document_notes(
    session: &DesktopSession,
    design: Arc<LoadedDesign>,
    cx: &mut Context<DesktopSession>,
) {
    let job = Job::spawn(&session.rt, design.document_notes());
    let reading = cx.spawn(async move |this, cx| {
        let notes = match job.join().await {
            Ok(notes) => notes.map_err(|error| {
                tracing::warn!(code = error.code(), %error, "design findings are incomplete");
                DesignProblem::from(&error)
            }),
            Err(join) => Err(DesignProblem::failed("TASK_FAILED", join.to_string())),
        };
        this.update(cx, |_, cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            let current = ui.fetch_state.design();
            if current.is_some_and(|current| Arc::ptr_eq(current, &design)) {
                ui.document_notes = Some(notes);
                cx.notify();
            }
        })
        .ok();
    });
    cx.default_global::<DesignInspectorUiState>().reading_notes = Some(reading);
}

/// Repeats what failed for `node_id`: the authorized fetch, the picture or the notes on the design.
pub fn retry_artifact_fetch(
    session: &DesktopSession,
    node_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    if let Some(design) = ui.fetch_state.design().cloned() {
        if matches!(ui.document_notes, Some(Err(_))) {
            ui.document_notes = None;
            read_document_notes(session, Arc::clone(&design), cx);
            cx.notify();
        }
        let canvas = cx.default_global::<PictureCanvasState>();
        if canvas.is_showing(&design) && canvas.problem().is_some() {
            retry_picture(session, cx);
        }
    } else if !matches!(ui.fetch_state, ArtifactFetchState::Loading { .. }) {
        ui.fetch_generation = ui.fetch_generation.wrapping_add(1);
        ui.fetch_state = ArtifactFetchState::Idle;
    }
    let displayed = cx
        .default_global::<DesignInspectorUiState>()
        .displayed
        .as_ref()
        .filter(|shown| shown.key.node_id == node_id)
        .map(|shown| shown.artifact.clone());
    if let Some(artifact) = displayed.or_else(|| active_design_artifact(session, node_id).cloned())
    {
        ensure_artifact_loaded(session, node_id, &artifact, cx);
    }
}

/// The design that is now on show, unless a newer request took over or it could not be loaded.
fn apply_fetch_outcome(
    generation: u64,
    key: ArtifactCacheKey,
    result: Result<Arc<LoadedDesign>, DesignProblem>,
    cx: &mut App,
) -> Option<Arc<LoadedDesign>> {
    let ui = cx.default_global::<DesignInspectorUiState>();
    if ui.fetch_generation != generation {
        return None;
    }
    match result {
        Ok(design) => {
            let shown = active_artboard(&design, ui.selected_artboard_id.as_deref());
            ui.selected_artboard_id = shown.map(|board| board.id.clone());
            ui.selected_layer_id = None;
            ui.hovered_layer_id = None;
            ui.fetch_state = ArtifactFetchState::Loaded {
                key,
                design: Arc::clone(&design),
            };
            Some(design)
        }
        Err(problem) => {
            ui.fetch_state = ArtifactFetchState::Error { key, problem };
            None
        }
    }
}

/// Lets go of what the owner looked at and of its picture; the design under review stays loaded.
pub(super) fn reset_view(cx: &mut App) {
    clear_design(cx);
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.selected_artboard_id = None;
    ui.selected_layer_id = None;
    ui.hovered_layer_id = None;
    ui.collapsed_layers.clear();
    ui.last_status = None;
}

/// Stops all work on designs and lets go of them; what the owner selected and wrote stays.
///
/// Whatever was open is fetched again when the inspector is next on screen.
pub(super) fn release_designs(cx: &mut App) {
    clear_design(cx);
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.hovered_layer_id = None;
    ui.drop_review_design();
    ui.akdesign_generation = ui.akdesign_generation.wrapping_add(1);
    ui.previewing = None;
    ui.akdesign_state.release();
}

fn reset_node_fields(cx: &mut App) {
    reset_view(cx);
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.pin_mode = false;
    ui.pending_pin = None;
    ui.displayed = None;
    ui.feedback_mode = None;
    ui.feedback_artifact = None;
    ui.drop_review_design();
    ui.pin_input_sub = None;
    ui.gate_input_sub = None;
}

impl DesignInspectorUiState {
    /// Drops the design under review and stops its fetch; the inspector asks for it again.
    pub(super) fn drop_review_design(&mut self) {
        self.fetch_state = ArtifactFetchState::Idle;
        self.fetch_generation = self.fetch_generation.wrapping_add(1);
        self.document_notes = None;
        self.fetching = None;
        self.reading_notes = None;
    }

    pub(super) fn is_showing(&self, node_id: &str) -> bool {
        self.selected_node_id
            .as_ref()
            .is_none_or(|shown| shown == node_id)
    }

    /// Reports on `node_id` only while it is the one on screen.
    pub(super) fn say_on(&mut self, node_id: &str, status: impl Into<String>) {
        if self.is_showing(node_id) {
            self.last_status = Some(status.into());
        }
    }
}

pub fn select_node(node_id: Option<String>, cx: &mut Context<DesktopSession>) {
    text_input::prune_text_inputs(DESIGN_INPUT_PREFIX, None, cx);
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.selected_node_id = node_id;
    reset_node_fields(cx);
    let ui = cx.default_global::<DesignInspectorUiState>();
    if ui.selected_node_id.is_some() {
        ui.clear_akdesign();
    }
    cx.notify();
}

/// Keeps the stored selection aligned with the resolved node, clearing node-scoped state on switches.
pub fn sync_selected_node(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Option<String> {
    let current = cx
        .default_global::<DesignInspectorUiState>()
        .selected_node_id
        .clone();
    let resolved = resolve_inspector_node_id(session, current.as_deref());
    let changed = cx
        .default_global::<DesignInspectorUiState>()
        .selected_node_id
        != resolved;
    if changed {
        text_input::prune_text_inputs(DESIGN_INPUT_PREFIX, None, cx);
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.selected_node_id = resolved.clone();
        reset_node_fields(cx);
    }
    resolved
}

pub fn reset_ui_state(cx: &mut Context<DesktopSession>) {
    text_input::prune_text_inputs(DESIGN_INPUT_PREFIX, None, cx);
    clear_design(cx);
    let ui = cx.default_global::<DesignInspectorUiState>();
    let generation = ui.fetch_generation.wrapping_add(1);
    let akdesign_generation = ui.akdesign_generation.wrapping_add(1);
    let sending_pins = std::mem::take(&mut ui.sending_pins);
    let pending_decisions = std::mem::take(&mut ui.pending_decisions);
    *ui = DesignInspectorUiState {
        sending_pins,
        pending_decisions,
        fetch_generation: generation,
        akdesign_generation,
        ..DesignInspectorUiState::default()
    };
}
