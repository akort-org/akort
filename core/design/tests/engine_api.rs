//! Compiles only while `akort-design` offers the functions the design lanes build on.

use akort_design::assets::store::WorkspaceAssetStore;
use akort_design::assets::validate::ValidationMode;
use akort_design::engine::inspect::{InspectReport, InspectRequest};
use akort_design::error::DesignResult;
use akort_design::fs::WorkspaceFs;
use akort_design::ir::{AkDesignDocument, CapabilityDiagnostic, ResolvedView, Transform2D};
use akort_design::limits::RequestMemoryBudget;
use akort_design::linker::{LinkedProject, LoadedManifest, ProjectGraph};
use akort_design::raster::display_list::DisplayList;
use akort_design::raster::{RasterOptions, RasterOutput, Rasterizer};
use akort_design::text_icons::CosmicTextShaper;
use akort_design::traits::{AssetLookup, DesignParser, DesignService, IconResolver};
use akort_design::{
    CheckReport, DesignEngine, DesignLimits, JailedFs, NodeId, ParseMode, RenderRequest,
    RenderResult, ThemeOverlay, ViewportSpec,
};

type LoadGraph = fn(
    &dyn WorkspaceFs,
    &dyn DesignParser,
    &str,
    ParseMode,
    Option<&RequestMemoryBudget>,
    &DesignLimits,
    Option<Option<&str>>,
) -> DesignResult<ProjectGraph>;
type RectToAabb = fn(Transform2D, f32, f32, f32, f32) -> (f32, f32, f32, f32);
type OpenAssets = fn(
    &JailedFs,
    &AkDesignDocument,
    &DesignLimits,
    &RequestMemoryBudget,
) -> DesignResult<WorkspaceAssetStore>;
type Render = fn(&DesignEngine, &str, Option<&str>, &RenderRequest) -> DesignResult<RenderResult>;
type Resolve = fn(
    &DesignEngine,
    &AkDesignDocument,
    Option<&ThemeOverlay>,
    Option<&ViewportSpec>,
) -> DesignResult<ResolvedView>;
type Inspect =
    fn(&DesignEngine, &str, Option<&str>, &InspectRequest) -> DesignResult<InspectReport>;

/// A picture and its recording come from one rasterizer.
fn draw(
    doc: &AkDesignDocument,
    resolved: &ResolvedView,
    assets: &dyn AssetLookup,
    shaper: &CosmicTextShaper,
    icons: &dyn IconResolver,
    node: &NodeId,
    options: &RasterOptions,
) -> DesignResult<(RasterOutput, DisplayList, Vec<CapabilityDiagnostic>)> {
    let rasterizer = Rasterizer::new_with_cosmic_shaper(doc, resolved, assets, shaper, icons);
    let (list, notes) = rasterizer.record_node(node, options)?;
    Ok((rasterizer.render_node(node, options)?, list, notes))
}

#[test]
fn the_engine_offers_the_functions_the_lanes_use() {
    let _: LoadGraph = akort_design::linker::load_project_graph_with_limits;
    let _: fn(ProjectGraph, &DesignLimits) -> DesignResult<LinkedProject> =
        akort_design::linker::link_project_with_limits;
    let _: fn(&str) -> DesignResult<LoadedManifest> = akort_design::linker::parse_manifest_toml;
    let _: fn(&LoadedManifest) -> DesignResult<Option<DesignLimits>> =
        LoadedManifest::validated_limits;
    let _: fn(&DesignLimits, bool, Option<&DesignLimits>) -> DesignLimits =
        DesignLimits::resolve_with_manifest;

    let _: Render = DesignEngine::render_direct;
    let _: fn(&DesignEngine, &str, ValidationMode) -> DesignResult<CheckReport> =
        DesignEngine::check;
    let _: fn(&DesignEngine, &str, &str) -> DesignResult<akort_design::engine::CommitReport> =
        DesignEngine::import;
    let _: Resolve = DesignEngine::resolve_linked_view;
    let _: Inspect = DesignEngine::inspect_at;
    let _: fn(&DesignEngine) -> &JailedFs = DesignEngine::fs;
    let _: fn(&DesignEngine) -> &CosmicTextShaper = DesignEngine::shaper;
    let _: fn(&CosmicTextShaper) -> Option<&str> = CosmicTextShaper::font_fingerprint;

    let _: OpenAssets = WorkspaceAssetStore::open_referenced_lazy;
    let _ = draw;
    let _ = |list: &DisplayList| -> ([f32; 4], Option<[f32; 2]>) {
        (list.crop_bounds, list.page_origin)
    };

    let _: fn(&str) -> Option<String> = akort_design::source_path::twin_path;
    let _: RectToAabb = akort_design::layout::transformed_rect_aabb;
    let _: fn(&dyn DesignService) -> std::io::Result<()> = akort_design::mcp::run_stdio_server;
    assert!(akort_design::engine::COMPILER_VERSION.contains("1.2.0"));
}

#[cfg(unix)]
#[test]
fn the_engine_opens_a_verified_folder() {
    let _: fn(
        String,
        std::os::fd::OwnedFd,
        akort_design::DesignEngineConfig,
    ) -> DesignResult<DesignEngine> = DesignEngine::from_verified_root_fd;
}
