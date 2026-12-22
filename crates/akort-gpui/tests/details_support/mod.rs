//! Renders the Details panel over a scriptable host and records the text it draws.
#![allow(dead_code)]

mod host;

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
use akort_gpui::layout::compute_layout;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::views::details::render_details;
use gpui::{
    AppContext as _, Bounds, Context, DevicePixels, Entity, Font, FontId, FontMetrics, FontRun,
    GlyphId, IntoElement, LineLayout, Modifiers, NoopTextSystem, ParentElement, Pixels,
    PlatformTextSystem, Render, RenderGlyphParams, Result, Size, Styled, TestAppContext,
    TestDispatcher, TextRenderingMode, VisualTestContext, Window, div, px, size,
};
use parking_lot::Mutex;

pub use host::{Host, ScriptedClient};

/// Records every string handed to text layout.
struct RecordingText {
    inner: NoopTextSystem,
    seen: Arc<Mutex<Vec<String>>>,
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

/// Draws nothing while `blank`, which empties the text layout cache.
pub struct DetailsHost {
    session: Entity<DesktopSession>,
    blank: bool,
}

impl Render for DetailsHost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.blank {
            return div();
        }
        let layout = compute_layout(1512.0, 2000.0, false, false);
        let details = self
            .session
            .update(cx, |session, cx| render_details(session, &layout, cx));
        div().size_full().child(details)
    }
}

pub struct Harness {
    app: TestAppContext,
    pub scripts: Arc<Host>,
    pub vcx: VisualTestContext,
    pub session: Entity<DesktopSession>,
    host: Entity<DetailsHost>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    /// Lists come from the shadow host unless `scripts` says otherwise. Both backends serve the same snapshot, so only `is_shadow` can change what renders.
    pub fn open(shadow_backend: bool) -> Self {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let text = Arc::new(RecordingText {
            inner: NoopTextSystem::new(),
            seen: seen.clone(),
        });
        let mut app =
            TestAppContext::build_with_text_system(TestDispatcher::new(0), Some("details"), text);
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let scripts = Arc::new(Host::default());
        let (store, controls, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("connects");
            let store = AkortStore::with_storage(
                Arc::new(ScriptedClient {
                    inner: connected.client.clone(),
                    host: scripts.clone(),
                }),
                DeviceScope {
                    environment_id: ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
                Arc::new(MemoryDeviceStorage::new()),
            );
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (store, connected.shadow, mission_id)
        });
        let controls = controls.filter(|_| shadow_backend);
        let session = app
            .new(|cx| DesktopSession::new(rt, store, controls, "Backend", mission_id, false, cx));
        session.read_with(&app, |s, _| assert_eq!(s.is_shadow(), shadow_backend));
        let (host, vcx) = app.add_window_view(|_, _| DetailsHost {
            session: session.clone(),
            blank: false,
        });
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1512.0), px(2000.0)));
        vcx.run_until_parked();
        Self {
            app,
            scripts,
            vcx,
            session,
            host,
            seen,
        }
    }

    /// Lets spawned RPCs finish and their results render; the clock stands still.
    pub fn settle(&mut self) {
        let rt = self.session.read_with(&self.vcx, |s, _| s.rt.clone());
        for _ in 0..12 {
            self.host.update(&mut self.vcx, |_, cx| cx.notify());
            self.vcx.run_until_parked();
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
        }
        self.vcx.run_until_parked();
    }

    /// Moves the UI clock on, then settles.
    pub fn advance(&mut self, by: Duration) {
        self.vcx.executor().advance_clock(by);
        self.settle();
    }

    pub fn click(&mut self, selector: &'static str) {
        let bounds = self.vcx.debug_bounds(selector).expect(selector);
        self.vcx
            .simulate_click(bounds.center(), Modifiers::default());
        self.settle();
    }

    /// Forgets the text drawn so far, then draws again, so `shown` tells what is on screen now.
    pub fn redraw(&mut self) {
        for _ in 0..3 {
            self.host.update(&mut self.vcx, |host, cx| {
                host.blank = true;
                cx.notify();
            });
            self.vcx.run_until_parked();
        }
        self.seen.lock().clear();
        self.host
            .update(&mut self.vcx, |host, _| host.blank = false);
        self.settle();
    }

    pub fn change(&mut self, edit: impl FnOnce(&mut DesktopSession)) {
        self.session.update(&mut self.vcx, |s, _| edit(s));
        self.settle();
    }

    pub fn open_tab(&mut self, tab: &'static str) {
        self.click(tab);
    }

    pub fn shown(&self, text: &str) -> bool {
        self.seen.lock().iter().any(|line| line.contains(text))
    }

    pub fn has(&mut self, selector: &'static str) -> bool {
        self.vcx.debug_bounds(selector).is_some()
    }

    pub fn close(self) {
        self.session
            .read_with(&self.vcx, |s, _| s.store.clone())
            .close();
        self.app.quit();
    }
}
