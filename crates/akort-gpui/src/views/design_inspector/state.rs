//! GPUI-local design inspector selection, gate actions and authorized artifact fetch state.

use std::collections::BTreeSet;
use std::sync::Arc;

use akort_client::StoreSnapshot;
use gpui::{App, Context, Global, ListState, Subscription};

use super::akdesign::{AkDesignPreviewState, AkDesignSource};
use super::model::{
    self, Bounds, DesignDocument, FlatLayerList, FlatLayerRow, LayerKind,
    MAX_INSPECTOR_ARTIFACT_BYTES, MAX_INSPECTOR_LAYERS, flatten_layer_tree, parse_design_document,
};
use super::steer::collect_artifact_bytes;
use crate::session::DesktopSession;
use crate::text_input;
use crate::v1;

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
        doc: Arc<DesignDocument>,
    },
    Error {
        key: ArtifactCacheKey,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateFeedbackMode {
    Revise,
    Waive,
    RevokeWaiver,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingPin {
    pub artboard_id: String,
    pub layer_id: Option<String>,
    pub layer_kind: Option<LayerKind>,
    pub x: f64,
    pub y: f64,
    pub layer_bounds: Option<Bounds>,
}

pub struct DesignInspectorUiState {
    pub selected_node_id: Option<String>,
    pub selected_artboard_id: Option<String>,
    pub selected_layer_id: Option<String>,
    pub hovered_layer_id: Option<String>,
    pub collapsed_layers: BTreeSet<String>,
    pub collapsed_revision: u64,
    /// `None` keeps the artboard fitted to the canvas.
    pub canvas_zoom: Option<f64>,
    pub canvas_pan: (f64, f64),
    pub pin_mode: bool,
    pub pending_pin: Option<PendingPin>,
    pub feedback_mode: Option<GateFeedbackMode>,
    pub last_feedback_mode: Option<GateFeedbackMode>,
    pub fetch_state: ArtifactFetchState,
    pub fetch_generation: u64,
    pub cached_tree_flat: Option<((u64, String, u64), Arc<FlatLayerList>)>,
    pub cached_canvas_flat: Option<((u64, String), Arc<FlatLayerList>)>,
    pub layer_list_state: Option<ListState>,
    pub layer_list_key: String,
    pub layer_list_count: usize,
    pub last_status: Option<String>,
    pub pin_input_sub: Option<Subscription>,
    pub gate_input_sub: Option<Subscription>,
    pub akdesign_state: AkDesignPreviewState,
    pub akdesign_target: Option<v1::Target>,
    pub akdesign_generation: u64,
}

impl Default for DesignInspectorUiState {
    fn default() -> Self {
        Self {
            selected_node_id: None,
            selected_artboard_id: None,
            selected_layer_id: None,
            hovered_layer_id: None,
            collapsed_layers: BTreeSet::new(),
            collapsed_revision: 0,
            canvas_zoom: None,
            canvas_pan: (0.0, 0.0),
            pin_mode: false,
            pending_pin: None,
            feedback_mode: None,
            last_feedback_mode: None,
            fetch_state: ArtifactFetchState::Idle,
            fetch_generation: 0,
            cached_tree_flat: None,
            cached_canvas_flat: None,
            layer_list_state: None,
            layer_list_key: String::new(),
            layer_list_count: 0,
            last_status: None,
            pin_input_sub: None,
            gate_input_sub: None,
            akdesign_state: AkDesignPreviewState::Idle,
            akdesign_target: None,
            akdesign_generation: 0,
        }
    }
}

impl DesignInspectorUiState {
    pub fn akdesign_source(&self) -> Option<&AkDesignSource> {
        self.akdesign_state.source()
    }

    pub fn clear_akdesign(&mut self) {
        self.akdesign_generation = self.akdesign_generation.wrapping_add(1);
        self.akdesign_state = AkDesignPreviewState::Idle;
        self.akdesign_target = None;
    }
}

impl Global for DesignInspectorUiState {}

pub fn canonical_expected_sha256(digest: &str) -> &str {
    digest.strip_prefix("sha256:").unwrap_or(digest)
}

pub fn pending_pin_for_row(row: &FlatLayerRow) -> PendingPin {
    if row.kind == LayerKind::Artboard {
        PendingPin {
            artboard_id: row.artboard_id.clone(),
            layer_id: None,
            layer_kind: None,
            x: row.bounds.center_x(),
            y: row.bounds.center_y(),
            layer_bounds: Some(row.bounds),
        }
    } else {
        PendingPin {
            artboard_id: row.artboard_id.clone(),
            layer_id: Some(row.id.clone()),
            layer_kind: Some(row.kind),
            x: row.bounds.center_x(),
            y: row.bounds.center_y(),
            layer_bounds: Some(row.bounds),
        }
    }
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
    if model::is_external_fig_artifact(artifact) || !model::is_native_design_artifact(artifact) {
        return;
    }
    let key = ArtifactCacheKey::new(node_id, artifact);
    let generation = {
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
        ui.last_status = None;
        ui.fetch_generation
    };
    let expected_sha256 = canonical_expected_sha256(&key.content_digest).to_owned();
    let artifact_id = key.artifact_id.clone();
    let rpc = session.fetch_design_artifact(node_id, &artifact_id, &expected_sha256);
    let handle = session.rt.spawn(async move {
        let stream = rpc.await.map_err(|error| error.to_string())?;
        let bytes = collect_artifact_bytes(stream, MAX_INSPECTOR_ARTIFACT_BYTES)
            .await
            .map_err(|error| error.to_string())?;
        parse_design_document(&bytes).map(Arc::new)
    });
    cx.spawn(async move |this, cx| {
        let result: Result<Arc<DesignDocument>, String> = match handle.await {
            Ok(parsed) => parsed,
            Err(join) => Err(format!("artifact fetch task failed: {join}")),
        };
        this.update(cx, |_, cx| {
            apply_fetch_outcome(generation, key, result, cx);
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// Clears a failed artifact fetch for `node_id` and starts a fresh authorized fetch if native.
pub fn retry_artifact_fetch(
    session: &DesktopSession,
    node_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    let should_reset = matches!(
        cx.default_global::<DesignInspectorUiState>().fetch_state,
        ArtifactFetchState::Error { .. } | ArtifactFetchState::Idle
    );
    if should_reset {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.fetch_generation = ui.fetch_generation.wrapping_add(1);
        ui.fetch_state = ArtifactFetchState::Idle;
        ui.cached_tree_flat = None;
        ui.cached_canvas_flat = None;
    }
    if let Some(artifact) = active_design_artifact(session, node_id).cloned() {
        ensure_artifact_loaded(session, node_id, &artifact, cx);
    }
}

/// Cached flat layer rows for the virtualized tree pane, respecting `collapsed_layers`.
pub fn cached_tree_layers(
    doc: &DesignDocument,
    artboard_id: &str,
    cx: &mut App,
) -> Arc<FlatLayerList> {
    let ui = cx.default_global::<DesignInspectorUiState>();
    let cache_key = (
        ui.fetch_generation,
        artboard_id.to_owned(),
        ui.collapsed_revision,
    );
    if let Some((existing_key, flat)) = &ui.cached_tree_flat
        && *existing_key == cache_key
    {
        return Arc::clone(flat);
    }
    let flat = Arc::new(flatten_layer_tree(
        doc,
        Some(artboard_id),
        &ui.collapsed_layers,
        MAX_INSPECTOR_LAYERS,
    ));
    ui.cached_tree_flat = Some((cache_key, Arc::clone(&flat)));
    flat
}

/// Cached flat layer rows for the canvas preview and hit-testing: never affected by tree collapse.
pub fn cached_canvas_layers(
    doc: &DesignDocument,
    artboard_id: &str,
    cx: &mut App,
) -> Arc<FlatLayerList> {
    let ui = cx.default_global::<DesignInspectorUiState>();
    let cache_key = (ui.fetch_generation, artboard_id.to_owned());
    if let Some((existing_key, flat)) = &ui.cached_canvas_flat
        && *existing_key == cache_key
    {
        return Arc::clone(flat);
    }
    let empty = BTreeSet::new();
    let flat = Arc::new(flatten_layer_tree(
        doc,
        Some(artboard_id),
        &empty,
        MAX_INSPECTOR_LAYERS,
    ));
    ui.cached_canvas_flat = Some((cache_key, Arc::clone(&flat)));
    flat
}

fn apply_fetch_outcome(
    generation: u64,
    key: ArtifactCacheKey,
    result: Result<Arc<DesignDocument>, String>,
    cx: &mut App,
) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    if ui.fetch_generation != generation {
        return;
    }
    match result {
        Ok(doc) => {
            let keep_artboard = ui
                .selected_artboard_id
                .as_deref()
                .is_some_and(|id| doc.artboards.iter().any(|board| board.id == id));
            if !keep_artboard {
                ui.selected_artboard_id = doc.artboards.first().map(|board| board.id.clone());
            }
            ui.selected_layer_id = None;
            ui.hovered_layer_id = None;
            ui.fetch_state = ArtifactFetchState::Loaded { key, doc };
            ui.cached_tree_flat = None;
            ui.cached_canvas_flat = None;
            ui.layer_list_state = None;
            ui.layer_list_key.clear();
            ui.layer_list_count = 0;
        }
        Err(message) => {
            ui.fetch_state = ArtifactFetchState::Error { key, message };
        }
    }
}

fn structural_revision(session: &DesktopSession, node_id: &str) -> u64 {
    session
        .snapshot
        .plan_nodes
        .get(node_id)
        .map_or(0, |node| node.structural_revision)
}

pub fn trigger_approve(
    session: &mut DesktopSession,
    node_id: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    let structural = structural_revision(session, node_id);
    let artifact =
        active_design_artifact(session, node_id).ok_or("no design artifact attached to node")?;
    if artifact.content_digest.is_empty() {
        return Err("design artifact has no content digest");
    }
    if artifact.revision == 0 {
        return Err("design artifact revision is missing");
    }
    let revision = artifact.revision;
    let content_digest = artifact.content_digest.clone();
    session.approve_design(node_id, structural, revision, &content_digest, cx);
    Ok(())
}

pub fn trigger_revise(
    session: &mut DesktopSession,
    node_id: &str,
    feedback: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    let feedback = feedback.trim();
    if feedback.is_empty() {
        return Err("revise feedback is required");
    }
    let structural = structural_revision(session, node_id);
    let revision = active_design_artifact(session, node_id)
        .map(|artifact| artifact.revision)
        .or_else(|| {
            session
                .design_gate(node_id)
                .and_then(|gate| gate.artifact.as_ref())
                .map(|artifact| artifact.revision)
        })
        .filter(|revision| *revision > 0)
        .ok_or("no design artifact revision to revise")?;
    session.revise_design(node_id, structural, revision, feedback, cx);
    Ok(())
}

pub fn trigger_waive(
    session: &mut DesktopSession,
    node_id: &str,
    reason: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("waiver reason is required");
    }
    let structural = structural_revision(session, node_id);
    session.waive_design(node_id, structural, reason, cx);
    Ok(())
}

pub fn trigger_revoke_waiver(
    session: &mut DesktopSession,
    node_id: &str,
    reason: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("revocation reason is required");
    }
    let gate = session
        .design_gate(node_id)
        .ok_or("no design gate cached for node")?;
    if gate.state != Some(v1::DesignGateState::Waived as i32) {
        return Err("design gate is not waived");
    }
    let waiver_revision = gate
        .artifact
        .as_ref()
        .map(|artifact| artifact.revision)
        .filter(|revision| *revision > 0)
        .ok_or("waiver revision is missing")?;
    let structural = structural_revision(session, node_id);
    session.revoke_design_waiver(node_id, structural, waiver_revision, reason, cx);
    Ok(())
}

fn reset_node_fields(ui: &mut DesignInspectorUiState) {
    ui.selected_artboard_id = None;
    ui.selected_layer_id = None;
    ui.hovered_layer_id = None;
    ui.canvas_zoom = None;
    ui.canvas_pan = (0.0, 0.0);
    ui.collapsed_layers.clear();
    ui.collapsed_revision = ui.collapsed_revision.wrapping_add(1);
    ui.pin_mode = false;
    ui.pending_pin = None;
    ui.feedback_mode = None;
    ui.last_feedback_mode = None;
    ui.fetch_state = ArtifactFetchState::Idle;
    ui.fetch_generation = ui.fetch_generation.wrapping_add(1);
    ui.cached_tree_flat = None;
    ui.cached_canvas_flat = None;
    ui.layer_list_state = None;
    ui.layer_list_key.clear();
    ui.layer_list_count = 0;
    ui.last_status = None;
    ui.pin_input_sub = None;
    ui.gate_input_sub = None;
}

pub fn select_node(node_id: Option<String>, cx: &mut Context<DesktopSession>) {
    text_input::prune_text_inputs(DESIGN_INPUT_PREFIX, None, cx);
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.selected_node_id = node_id;
    reset_node_fields(ui);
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
        reset_node_fields(ui);
    }
    resolved
}

pub fn toggle_layer_collapse_raw(layer_id: &str, cx: &mut App) -> bool {
    let ui = cx.default_global::<DesignInspectorUiState>();
    if !ui.collapsed_layers.remove(layer_id) {
        ui.collapsed_layers.insert(layer_id.to_owned());
    }
    ui.collapsed_revision = ui.collapsed_revision.wrapping_add(1);
    ui.cached_tree_flat = None;
    true
}

pub fn toggle_layer_collapse(layer_id: &str, cx: &mut Context<DesktopSession>) {
    toggle_layer_collapse_raw(layer_id, cx);
    cx.notify();
}

pub fn reset_ui_state(cx: &mut Context<DesktopSession>) {
    text_input::prune_text_inputs(DESIGN_INPUT_PREFIX, None, cx);
    let ui = cx.default_global::<DesignInspectorUiState>();
    let generation = ui.fetch_generation.wrapping_add(1);
    let akdesign_generation = ui.akdesign_generation.wrapping_add(1);
    *ui = DesignInspectorUiState {
        fetch_generation: generation,
        akdesign_generation,
        ..DesignInspectorUiState::default()
    };
}

#[cfg(test)]
mod tests {
    use akort_client::shadow::atlas::NODE_MAP_VIEW;
    use akort_client::{BackendMode, connect, v1};
    use gpui::{AppContext as _, TestAppContext};
    use std::sync::Arc;

    use super::*;
    use crate::session::bootstrap_store;

    fn external_artifact(node_id: &str) -> v1::DesignArtifact {
        v1::DesignArtifact {
            r#ref: Some(v1::Ref {
                kind: "design_artifacts".to_owned(),
                id: format!("{node_id}@3"),
                revision: 3,
                ..Default::default()
            }),
            plan_id: "mission-live".to_owned(),
            node_id: node_id.to_owned(),
            source: Some(v1::design_artifact::Source::ExternalRef(
                "figma:file/abc.fig".to_owned(),
            )),
            content_digest: "sha256:abc123".to_owned(),
            revision: 3,
        }
    }

    #[test]
    fn canonical_expected_sha256_strips_only_the_prefix() {
        assert_eq!(canonical_expected_sha256("sha256:abcd"), "abcd");
        assert_eq!(canonical_expected_sha256("abcd"), "abcd");
        assert_eq!(canonical_expected_sha256("sha512:abcd"), "sha512:abcd");
    }

    #[test]
    fn cache_key_prefers_ref_id_and_preserves_digest() {
        let artifact = external_artifact("node-1");
        let key = ArtifactCacheKey::new("node-1", &artifact);
        assert_eq!(key.artifact_id, "node-1@3");
        assert_eq!(key.revision, 3);
        assert_eq!(key.content_digest, "sha256:abc123");
        let mut bare = artifact;
        bare.r#ref = None;
        assert_eq!(
            ArtifactCacheKey::new("node-2", &bare).artifact_id,
            "node-2@3"
        );
    }

    #[gpui::test]
    fn resolve_prefers_override_then_owned_node_then_gates_artifacts_then_plan(
        cx: &mut TestAppContext,
    ) {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let store = akort_client::AkortStore::new(
                connected.client,
                akort_client::DeviceScope {
                    environment_id: akort_client::shadow::atlas::ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });
        session.read_with(cx, |s, _| {
            assert_eq!(
                resolve_inspector_node_id(s, Some(NODE_MAP_VIEW)),
                Some(NODE_MAP_VIEW.to_owned())
            );
            assert!(resolve_inspector_node_id(s, None).is_some());
        });
        session.update(cx, |s, _| {
            s.selected_agent_id = Some("agent-map-view".to_owned());
            let first = resolve_inspector_node_id(s, None);
            assert_eq!(first.as_deref(), Some(NODE_MAP_VIEW));
            assert_eq!(resolve_inspector_node_id(s, Some("missing-node")), first);
        });
        session.update(cx, |s, _| {
            s.snapshot = Arc::new(akort_client::StoreSnapshot {
                design_gates: Arc::new(
                    [(
                        "gate-node".to_owned(),
                        v1::DesignGate {
                            state: Some(v1::DesignGateState::Pending as i32),
                            ..Default::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                ),
                plan_nodes: Arc::new(Default::default()),
                ..(*s.snapshot).clone()
            });
            assert_eq!(
                resolve_inspector_node_id(s, None).as_deref(),
                Some("gate-node")
            );
        });
        store.close();
    }

    #[gpui::test]
    fn external_fig_never_fetches_and_native_starts_loading(cx: &mut TestAppContext) {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let store = akort_client::AkortStore::new(
                connected.client,
                akort_client::DeviceScope {
                    environment_id: akort_client::shadow::atlas::ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });
        session.update(cx, |s, cx| {
            let external = external_artifact(NODE_MAP_VIEW);
            ensure_artifact_loaded(s, NODE_MAP_VIEW, &external, cx);
            assert!(matches!(
                cx.default_global::<DesignInspectorUiState>().fetch_state,
                ArtifactFetchState::Idle
            ));
            let native = v1::DesignArtifact {
                source: Some(v1::design_artifact::Source::Path(
                    "ui/map.akort.design.json".to_owned(),
                )),
                content_digest: "sha256:0123456789abcdef".to_owned(),
                ..external.clone()
            };
            ensure_artifact_loaded(s, NODE_MAP_VIEW, &native, cx);
            match &cx.default_global::<DesignInspectorUiState>().fetch_state {
                ArtifactFetchState::Loading { key } => {
                    assert_eq!(key.artifact_id, "node-map-view@3");
                    assert_eq!(canonical_expected_sha256(&key.content_digest).len(), 16);
                }
                other => panic!("expected Loading, got {other:?}"),
            }
        });
        store.close();
    }

    #[gpui::test]
    fn stale_fetch_generation_never_overwrites_newer_selection(cx: &mut TestAppContext) {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let store = akort_client::AkortStore::new(
                connected.client,
                akort_client::DeviceScope {
                    environment_id: akort_client::shadow::atlas::ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (store, connected.shadow, mission_id)
        });
        let _session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });
        let artifact = external_artifact(NODE_MAP_VIEW);
        let key = ArtifactCacheKey::new(NODE_MAP_VIEW, &artifact);
        let doc = Arc::new(
            parse_design_document(
                &serde_json::to_vec(&serde_json::json!({
                    "schema_version": 1,
                    "artboards": [{"id": "b", "width": 10, "height": 10}]
                }))
                .expect("json"),
            )
            .expect("parses"),
        );
        cx.update(|cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            ui.fetch_generation = 5;
            ui.fetch_state = ArtifactFetchState::Loading { key: key.clone() };
            apply_fetch_outcome(4, key.clone(), Ok(doc.clone()), cx);
            assert!(matches!(
                cx.default_global::<DesignInspectorUiState>().fetch_state,
                ArtifactFetchState::Loading { .. }
            ));
            apply_fetch_outcome(5, key.clone(), Ok(doc), cx);
            match &cx.default_global::<DesignInspectorUiState>().fetch_state {
                ArtifactFetchState::Loaded { key: loaded, doc } => {
                    assert_eq!(loaded, &key);
                    assert_eq!(doc.artboards[0].id, "b");
                }
                other => panic!("expected Loaded, got {other:?}"),
            }
        });
        store.close();
    }

    #[gpui::test]
    fn trigger_guards_reject_empty_inputs_and_waived_reverse(cx: &mut TestAppContext) {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let store = akort_client::AkortStore::new(
                connected.client,
                akort_client::DeviceScope {
                    environment_id: akort_client::shadow::atlas::ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });
        session.update(cx, |s, cx| {
            assert_eq!(
                trigger_approve(s, NODE_MAP_VIEW, cx),
                Err("no design artifact attached to node")
            );
            assert_eq!(
                trigger_revise(s, NODE_MAP_VIEW, "  ", cx),
                Err("revise feedback is required")
            );
            assert_eq!(
                trigger_waive(s, NODE_MAP_VIEW, " ", cx),
                Err("waiver reason is required")
            );
            assert_eq!(
                trigger_revoke_waiver(s, NODE_MAP_VIEW, "why", cx),
                Err("no design gate cached for node")
            );
            s.snapshot = Arc::new(akort_client::StoreSnapshot {
                design_gates: Arc::new(
                    [(
                        NODE_MAP_VIEW.to_owned(),
                        v1::DesignGate {
                            state: Some(v1::DesignGateState::Pending as i32),
                            artifact: Some(v1::DesignArtifact {
                                revision: 2,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                ),
                ..(*s.snapshot).clone()
            });
            assert_eq!(
                trigger_revoke_waiver(s, NODE_MAP_VIEW, "why", cx),
                Err("design gate is not waived")
            );
        });
        store.close();
    }
}
