use akort_design::ir::{CapabilityDiagnostic, extend_diagnostics_dedup};
use akort_design::limits::MAX_CPU_RENDER_PIXELS;
use akort_design::raster::{RasterOptions, Rasterizer};
use akort_design::{DesignEngine, DesignError, DesignLimits, NodeId, RenderBackend};

use super::{ArtboardPicture, DesignStage, StagedDocument};
use crate::error::DesignHostError;

impl DesignStage {
    /// The page units the picture of `artboard` covers, shadows and overflow included; draws nothing.
    pub fn picture_extent(
        &self,
        doc: &StagedDocument,
        artboard: &NodeId,
    ) -> Result<[f32; 2], DesignHostError> {
        let options = raster_options(&self.engine, doc, 1.0);
        let (list, _) = rasterizer(&self.engine, doc).record_node(artboard, &options)?;
        let [_, _, width, height] = list.crop_bounds;
        Ok([width, height])
    }
}

fn raster_options(engine: &DesignEngine, doc: &StagedDocument, scale: f32) -> RasterOptions {
    let config = engine.config();
    RasterOptions {
        scale,
        budget: doc.budget.clone(),
        backend: RenderBackend::Cpu,
        emoji: config.emoji.clone(),
        font_dirs: config.font_dirs.clone(),
        ..RasterOptions::default()
    }
}

fn rasterizer<'a>(engine: &'a DesignEngine, doc: &'a StagedDocument) -> Rasterizer<'a> {
    Rasterizer::new_with_cosmic_shaper(
        &doc.linked.document,
        &doc.resolved,
        &doc.assets,
        engine.shaper(),
        engine.icons(),
    )
    .with_limits(*engine.limits())
}

/// Records `artboard` for its crop, checks the size, and only then draws it with the same rasterizer.
pub(super) fn draw(
    engine: &DesignEngine,
    doc: &StagedDocument,
    artboard: &NodeId,
    scale: f32,
) -> Result<ArtboardPicture, DesignHostError> {
    if !scale.is_finite() || scale <= 0.0 {
        let message = format!("invalid picture scale {scale}: expected a finite number above 0");
        return Err(DesignError::InvalidParams(message).into());
    }
    let limits = engine.limits();
    let options = raster_options(engine, doc, scale);
    let rasterizer = rasterizer(engine, doc);

    let (list, _) = rasterizer.record_node(artboard, &options)?;
    let (page_origin, crop) = (list.page_origin, list.crop_bounds);
    // Gives its memory back before the drawing records again.
    drop(list);
    let expected = picture_size(crop, scale);
    check_size(expected, limits)?;

    let output = rasterizer.render_node(artboard, &options)?;
    let size = [output.image.width, output.image.height];
    let is_as_recorded = size == expected && output.scale_applied == scale;
    let origin = origin_of(page_origin, crop).filter(|_| is_as_recorded);
    let mut diagnostics = output.diagnostics;
    extend_diagnostics_dedup(
        &mut diagnostics,
        engine.shaper().font_diagnostics().iter().cloned(),
    );
    if origin.is_none() {
        diagnostics.push(CapabilityDiagnostic {
            code: "PictureOriginUnknown".to_owned(),
            node_id: Some(artboard.as_str().to_owned()),
            message: "where the picture lies on its page is unknown, so outlines are off"
                .to_owned(),
        });
    }
    Ok(ArtboardPicture {
        png: output.png_bytes,
        size,
        scale: output.scale_applied,
        origin,
        diagnostics,
    })
}

/// The size the engine draws a crop of `[x, y, width, height]` at.
pub(super) fn picture_size([_, _, width, height]: [f32; 4], scale: f32) -> [u32; 2] {
    [width, height].map(|side| {
        let pixels = f64::from(side.max(1.0) * scale) - 0.01;
        pixels.ceil().max(1.0) as u32
    })
}

fn check_size([width, height]: [u32; 2], limits: &DesignLimits) -> Result<(), DesignError> {
    let edge = u64::from(width.max(height));
    let pixels = u64::from(width) * u64::from(height);
    for (limit, actual, max) in [
        ("MAX_RENDER_EDGE", edge, u64::from(limits.max_render_edge)),
        ("MAX_RENDER_PIXELS", pixels, limits.max_render_pixels),
        ("MAX_CPU_RENDER_PIXELS", pixels, MAX_CPU_RENDER_PIXELS),
    ] {
        if actual > max {
            return Err(DesignError::LimitExceeded { limit, actual, max });
        }
    }
    Ok(())
}

/// The page point of the top left pixel; the crop is relative to `page_origin`.
pub(super) fn origin_of(page_origin: Option<[f32; 2]>, crop: [f32; 4]) -> Option<[f32; 2]> {
    let [x, y] = page_origin?;
    let origin = [x + crop[0], y + crop[1]];
    let is_finite = origin.iter().chain(&crop).all(|value| value.is_finite());
    is_finite.then_some(origin)
}
