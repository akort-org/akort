//! A host that serves planned tool outputs, and a text system that remembers every text it lays out.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;

use akort_client::{AkortClient, ArtifactStream, ClientError, Inbound, Rpc, v1};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use gpui::{
    Bounds, DevicePixels, Font, FontId, FontMetrics, FontRun, GlyphId, LineLayout, NoopTextSystem,
    Pixels, PlatformTextSystem, RenderGlyphParams, Result, Size, TextRenderingMode,
};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

#[derive(Default)]
pub struct OutputHost {
    /// What the next reads answer; a read without a plan fails.
    pub answers: Mutex<VecDeque<Result<String, ClientError>>>,
    /// The artifact IDs that were asked for.
    pub fetched: Mutex<Vec<String>>,
}

pub struct OutputClient {
    pub inner: Arc<dyn AkortClient>,
    pub host: Arc<OutputHost>,
}

macro_rules! forward_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                self.inner.$method(request)
            }
        )*)*
    };
}

macro_rules! impl_output_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for OutputClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*)*

            for_each_extended_unary_rpc!(forward_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.host.fetched.lock().push(request.artifact_id);
                let answer = self.host.answers.lock().pop_front();
                let answer = answer
                    .unwrap_or_else(|| Err(ClientError::Transport("no answer planned".to_owned())));
                let sha256 = request.expected_sha256;
                Box::pin(async move {
                    let data = answer?.into_bytes();
                    let chunk = v1::ArtifactChunk {
                        total_bytes: data.len() as u64,
                        data,
                        final_chunk: true,
                        sha256,
                        ..Default::default()
                    };
                    Ok(Box::pin(tokio_stream::iter([Ok(chunk)])) as ArtifactStream)
                })
            }
        }
    };
}
for_each_unary_rpc!(impl_output_client);

pub struct RecordingText {
    pub inner: NoopTextSystem,
    pub seen: Arc<Mutex<Vec<String>>>,
}

impl PlatformTextSystem for RecordingText {
    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        self.inner.add_fonts(fonts)
    }
    fn all_font_names(&self) -> Vec<String> {
        self.inner.all_font_names()
    }
    fn font_id(&self, descriptor: &Font) -> Result<FontId> {
        self.inner.font_id(descriptor)
    }
    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        self.inner.font_metrics(font_id)
    }
    fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
        self.inner.typographic_bounds(font_id, glyph_id)
    }
    fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
        self.inner.advance(font_id, glyph_id)
    }
    fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        self.inner.glyph_for_char(font_id, ch)
    }
    fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
        self.inner.glyph_raster_bounds(params)
    }
    fn rasterize_glyph(
        &self,
        params: &RenderGlyphParams,
        raster_bounds: Bounds<DevicePixels>,
    ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        self.inner.rasterize_glyph(params, raster_bounds)
    }
    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        self.seen.lock().push(text.to_owned());
        self.inner.layout_line(text, font_size, runs)
    }
    fn recommended_rendering_mode(&self, font_id: FontId, size: Pixels) -> TextRenderingMode {
        self.inner.recommended_rendering_mode(font_id, size)
    }
}
