//! Reads numbers and texts from what was painted, frame by frame.

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use akort_gpui::components::Tone;
use akort_gpui::{RootView, theme};
use gpui::{
    AppContext as _, Bounds, Context, DevicePixels, Entity, Font, FontId, FontMetrics, FontRun,
    GlyphId, IntoElement, LineLayout, NoopTextSystem, ParentElement, Pixels, PlatformTextSystem,
    Render, RenderGlyphParams, Result, Size, Styled, TestAppContext, TestDispatcher,
    TextRenderingMode, VisualTestContext, Window, div, point, px, size,
};
use parking_lot::Mutex;

use super::super::Center;

/// How much wider each digit is than the one before, so that the width of a number tells its value.
const DIGIT_STEP: f32 = 4.0;
const EM: f32 = 0.6;
const PILL_PADDING: f32 = 12.0;

/// The width of `text` in these tests.
pub(in super::super) fn text_width(text: &str, font_size: f32) -> f32 {
    let widths = text.chars().map(|c| char_width(c, font_size));
    widths.sum()
}

fn char_width(c: char, font_size: f32) -> f32 {
    font_size * EM
        + c.to_digit(10)
            .map_or(0.0, |digit| digit as f32 * DIGIT_STEP)
}

/// Lays out digits by their value and records every string it lays out.
struct TellingText {
    inner: NoopTextSystem,
    laid_out: Arc<Mutex<Vec<String>>>,
}

impl PlatformTextSystem for TellingText {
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
        self.laid_out.lock().push(text.to_owned());
        let mut line = self.inner.layout_line(text, font_size, runs);
        let before = |index: usize| {
            let digits = text[..index].chars().filter_map(|c| c.to_digit(10));
            px(digits.map(|digit| digit as f32 * DIGIT_STEP).sum())
        };
        for run in &mut line.runs {
            let mut glyphs = std::mem::take(&mut run.glyphs).into_vec();
            for glyph in &mut glyphs {
                glyph.position.x += before(glyph.index);
            }
            run.glyphs = gpui::ShapedGlyphs::from_vec(glyphs);
        }
        line.width += before(text.len());
        line
    }
    fn recommended_rendering_mode(&self, font_id: FontId, size: Pixels) -> TextRenderingMode {
        self.inner.recommended_rendering_mode(font_id, size)
    }
}

/// The amber count badges of one painted frame.
pub(in super::super) type Badges = Vec<Bounds<Pixels>>;

fn badges(window: &Window) -> Badges {
    let scale = window.scale_factor();
    let amber = gpui::solid_background(Tone::Warn.fill().hsla());
    let quads = window.painted_quads().into_iter();
    quads
        .filter(|quad| quad.background == amber)
        .map(|quad| {
            let place = |value: gpui::ScaledPixels| px(value.as_f32() / scale);
            let (origin, area) = (quad.bounds.origin, quad.bounds.size);
            Bounds::new(
                point(place(origin.x), place(origin.y)),
                size(place(area.width), place(area.height)),
            )
        })
        .collect()
}

/// Draws the main window and keeps the badges of every frame before the one it is part of.
struct Witness {
    root: Entity<RootView>,
    frames: Rc<RefCell<Vec<Badges>>>,
}

impl Render for Witness {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.frames.borrow_mut().push(badges(window));
        div().size_full().child(self.root.clone())
    }
}

/// A `Center` whose painted numbers and texts can be read.
pub(in super::super) struct Readable {
    pub(in super::super) app: Center,
    cx: TestAppContext,
    frames: Rc<RefCell<Vec<Badges>>>,
    laid_out: Arc<Mutex<Vec<String>>>,
}

impl Readable {
    /// The Atlas thread on the shadow host, as `Center::open` has it.
    pub(in super::super) fn open(name: &'static str) -> Self {
        let laid_out = Arc::new(Mutex::new(Vec::new()));
        let text = Arc::new(TellingText {
            inner: NoopTextSystem::new(),
            laid_out: laid_out.clone(),
        });
        let mut cx =
            TestAppContext::build_with_text_system(TestDispatcher::new(0), Some(name), text);
        let mut app = Center::open(&mut cx);
        // The same session in a window that keeps its frames.
        app.vcx.update(|window, _| window.remove_window());
        app.vcx.run_until_parked();
        let frames = Rc::new(RefCell::new(Vec::new()));
        let session = app.session.clone();
        let window = cx.open_window(size(px(1512.0), px(960.0)), {
            let frames = frames.clone();
            move |window, cx| Witness {
                root: cx.new(|cx| RootView::new(session, window, cx)),
                frames,
            }
        });
        app.vcx = VisualTestContext::from_window(window.into(), &cx);
        app.set_active();
        app.focus_composer();
        Self {
            app,
            cx,
            frames,
            laid_out,
        }
    }

    /// Every frame painted while `act` ran, and the one on screen after it.
    pub(in super::super) fn frames_of(&mut self, act: impl FnOnce(&mut Center)) -> Vec<Badges> {
        self.app.vcx.run_until_parked();
        self.frames.borrow_mut().clear();
        act(&mut self.app);
        self.app.vcx.run_until_parked();
        let mut frames = self.frames.take();
        frames.push(self.app.vcx.update(|window, _| badges(window)));
        frames
    }

    /// Texts that came new on screen while `act` ran.
    pub(in super::super) fn texts_of(&mut self, act: impl FnOnce(&mut Center)) -> Vec<String> {
        self.app.vcx.run_until_parked();
        self.laid_out.lock().clear();
        act(&mut self.app);
        self.app.vcx.run_until_parked();
        std::mem::take(&mut *self.laid_out.lock())
    }

    pub(in super::super) fn close(self) {
        let store = self.app.read(|s| s.store.clone());
        store.close();
        self.cx.quit();
    }
}

/// Where a surface draws its count, and what lies in its badge beside the number.
#[derive(Debug, Clone, Copy)]
pub(in super::super) struct Spot {
    pub(in super::super) area: Bounds<Pixels>,
    pub(in super::super) extra: f32,
}

impl Spot {
    /// The number the topmost badge of this spot shows; 0 without a badge.
    pub(in super::super) fn number(&self, frame: &Badges) -> usize {
        let inside = frame.iter().filter(|b| self.area.contains(&b.center()));
        let badge = inside.min_by(|a, b| a.top().partial_cmp(&b.top()).expect("a number"));
        let Some(badge) = badge else {
            return 0;
        };
        let width = f32::from(badge.size.width) - PILL_PADDING - self.extra;
        let off_by = |n: &usize| {
            let text = text_width(&n.to_string(), theme::size::MONO_COUNTER);
            (text - width).abs()
        };
        let nearest = (1..30).min_by(|a, b| off_by(a).total_cmp(&off_by(b)));
        let nearest = nearest.expect("some number");
        assert!(off_by(&nearest) < 0.8, "no number is as wide as {badge:?}");
        nearest
    }
}
