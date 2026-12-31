//! Reads numbers and texts from what was painted, frame by frame.

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use akort_gpui::components::Tone;
use akort_gpui::{RootView, theme};
use gpui::{
    App, AppContext as _, Bounds, Context, DevicePixels, Entity, Font, FontId, FontMetrics,
    FontRun, GlyphId, IntoElement, LineLayout, NoopTextSystem, ParentElement, Pixels,
    PlatformTextSystem, Quad, Render, RenderGlyphParams, Result, ScaledPixels, Size, Styled,
    TestAppContext, TestDispatcher, TextRenderingMode, VisualTestContext, Window, div, point, px,
    size,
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

/// The amber count badges that can be read in one painted frame.
pub(in super::super) type Badges = Vec<Bounds<Pixels>>;

/// Only badges that show their whole area and that no opaque area painted later touches.
/// Not seen: covers that are images, paths, glyphs or see-through; rounded corners count as filled.
fn badges(window: &Window) -> Badges {
    let scale = window.scale_factor();
    let amber = gpui::solid_background(Tone::Warn.fill().hsla());
    // They are listed in the order in which they are drawn.
    let quads = window.painted_quads();
    let area = |bounds: Bounds<ScaledPixels>| {
        bounds.size.width.as_f32().max(0.0) * bounds.size.height.as_f32().max(0.0)
    };
    let shown = |quad: &Quad| quad.bounds.intersect(&quad.content_mask.bounds);
    // A rounded area is painted in pieces: the same bounds, each time with a clip of its own.
    let mut pieces: Vec<(Bounds<ScaledPixels>, f32, usize)> = Vec::new();
    for (at, quad) in quads.iter().enumerate() {
        if quad.background != amber {
            continue;
        }
        let seen = area(shown(quad));
        match pieces.iter_mut().find(|(b, _, _)| *b == quad.bounds) {
            Some((_, sum, last)) => (*sum, *last) = (*sum + seen, at),
            None => pieces.push((quad.bounds, seen, at)),
        }
    }
    let is_free = |bounds: &Bounds<ScaledPixels>, last: usize| {
        !quads[last + 1..].iter().any(|cover| {
            let is_opaque = cover.background.as_solid().is_some_and(|c| c.a >= 1.0);
            is_opaque && !shown(cover).intersect(bounds).is_empty()
        })
    };
    let place = |value: ScaledPixels| px(value.as_f32() / scale);
    let readable = pieces
        .iter()
        .filter(|(bounds, seen, last)| *seen > 0.99 * area(*bounds) && is_free(bounds, *last));
    let badges = readable.map(|(bounds, _, _)| {
        Bounds::new(
            point(place(bounds.origin.x), place(bounds.origin.y)),
            size(place(bounds.size.width), place(bounds.size.height)),
        )
    });
    badges.collect()
}

type Look = Box<dyn FnMut(&mut Window, &mut App)>;

/// Draws the main window and has a look at each frame just before the next one is drawn.
struct Witness {
    root: Entity<RootView>,
    look: Rc<RefCell<Option<Look>>>,
}

impl Render for Witness {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(look) = self.look.borrow_mut().as_mut() {
            look(window, cx);
        }
        div().size_full().child(self.root.clone())
    }
}

/// A `Center` whose painted numbers and texts can be read.
pub(in super::super) struct Readable {
    pub(in super::super) app: Center,
    cx: TestAppContext,
    look: Rc<RefCell<Option<Look>>>,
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
        let look = Rc::new(RefCell::new(None));
        let session = app.session.clone();
        let window = cx.open_window(size(px(1512.0), px(960.0)), {
            let look = look.clone();
            move |window, cx| Witness {
                root: cx.new(|cx| RootView::new(session, window, cx)),
                look,
            }
        });
        app.vcx = VisualTestContext::from_window(window.into(), &cx);
        app.set_active();
        app.focus_composer();
        Self {
            app,
            cx,
            look,
            laid_out,
        }
    }

    /// The badges of the frame before `act`, and of every frame painted because of it.
    pub(in super::super) fn frames_of(&mut self, act: impl FnOnce(&mut Center)) -> Vec<Badges> {
        self.states_of(|window, _| badges(window), act)
    }

    /// What `look` finds before `act`, and after every frame that is painted because of it.
    pub(in super::super) fn states_of<T: 'static>(
        &mut self,
        mut look: impl FnMut(&mut Window, &mut App) -> T + 'static,
        act: impl FnOnce(&mut Center),
    ) -> Vec<T> {
        self.settle();
        let states = Rc::new(RefCell::new(Vec::new()));
        let seen = states.clone();
        *self.look.borrow_mut() = Some(Box::new(move |window, cx| {
            let state = look(window, cx);
            seen.borrow_mut().push(state);
        }));
        act(&mut self.app);
        self.settle();
        let last = self.look.borrow_mut().take();
        let mut last = last.expect("it was just set");
        self.app.vcx.update(|window, cx| last(window, cx));
        drop(last);
        states.take()
    }

    /// Paints until no callback waits for a next frame.
    fn settle(&mut self) {
        for _ in 0..50 {
            self.app.vcx.run_until_parked();
            let update = |window: &mut Window, cx: &mut App| window.simulate_next_frame(cx);
            if self.app.vcx.update(update) == 0 {
                return;
            }
        }
        panic!("the window asks for one frame after another");
    }

    /// Texts that came new on screen while `act` ran.
    pub(in super::super) fn texts_of(&mut self, act: impl FnOnce(&mut Center)) -> Vec<String> {
        self.app.vcx.run_until_parked();
        self.laid_out.lock().clear();
        act(&mut self.app);
        self.settle();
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

/// Amber areas in a row, square and round, some of which are cut off or covered.
struct Samples;

impl Render for Samples {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let at = |x: f32, width: f32| {
            let place = div().absolute().left(px(x)).top(px(10.0));
            place.w(px(width)).h(px(20.0))
        };
        let badge = |x: f32| at(x, 30.0).bg(Tone::Warn.fill().hsla());
        let cut = |x: f32| at(x, 20.0).overflow_hidden();
        let dark = gpui::black();
        div()
            .size_full()
            .child(badge(0.0))
            .child(badge(50.0).rounded_full())
            .child(cut(100.0).child(badge(0.0).top(px(0.0))))
            .child(cut(150.0).child(badge(0.0).top(px(0.0)).rounded_full()))
            // An opaque edge over the right end of each.
            .child(badge(200.0))
            .child(badge(250.0).rounded_full())
            .child(at(225.0, 10.0).bg(dark))
            .child(at(275.0, 10.0).bg(dark))
            // A see-through layer over one, and an opaque area below another.
            .child(badge(300.0).rounded_full())
            .child(at(300.0, 30.0).bg(dark.opacity(0.4)))
            .child(at(350.0, 60.0).bg(dark))
            .child(badge(360.0).rounded_full())
    }
}

#[gpui::test]
fn only_badges_in_the_open_are_read(cx: &mut TestAppContext) {
    let (_, vcx) = cx.add_window_view(|_, _| Samples);
    let found = vcx.update(|window, _| badges(window));
    let lefts: Vec<_> = found.iter().map(|badge| f32::from(badge.left())).collect();
    assert_eq!(lefts, [0.0, 50.0, 300.0, 360.0]);
}
