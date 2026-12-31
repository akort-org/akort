//! T62: Run ready with blocked steps names them and opens the design inspector on the first one.

use std::borrow::Cow;
use std::sync::Arc;

use akort_client::shadow::atlas::{
    ENV_LOCAL, MISSION_LIVE, MISSION_SEARCH, NODE_LOCATION_STREAM, NODE_MAP_VIEW,
};
use akort_client::{
    AkortClient, AkortStore, BackendMode, DeviceScope, Inbound, MemoryDeviceStorage, Rpc, connect,
    v1,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use akort_gpui::layout::compute_layout;
use akort_gpui::session::{DesktopSession, PanelTab, bootstrap_store};
use akort_gpui::views::design_inspector::DesignInspectorUiState;
use akort_gpui::views::design_inspector::open::DetailsTabs;
use akort_gpui::views::details::render_details;
use akort_gpui::views::plan::render_plan;
use gpui::{
    AppContext as _, Bounds, Context, DevicePixels, Entity, Font, FontId, FontMetrics, FontRun,
    GlyphId, IntoElement, LineLayout, Modifiers, NoopTextSystem, ParentElement, Pixels,
    PlatformTextSystem, Render, RenderGlyphParams, Result, Size, Styled, TestAppContext,
    TestDispatcher, TextRenderingMode, VisualTestContext, Window, div, px, size,
};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

use crate::receipts::echoed;

#[derive(Default)]
struct GateHost {
    list_calls: Mutex<usize>,
    run_ready_calls: Mutex<usize>,
    rows: Mutex<Vec<v1::DesignGateRow>>,
}

struct GateClient {
    inner: Arc<dyn AkortClient>,
    host: Arc<GateHost>,
}

macro_rules! forward_gate_rpc {
    (list_design_gates, $req:ident, $resp:ident) => {
        fn list_design_gates(&self, _request: v1::$req) -> Rpc<v1::$resp> {
            *self.host.list_calls.lock() += 1;
            let rows = self.host.rows.lock().clone();
            Box::pin(async move {
                Ok(v1::ListDesignGatesResponse {
                    rows,
                    ..Default::default()
                })
            })
        }
    };
    (run_ready, $req:ident, $resp:ident) => {
        fn run_ready(&self, request: v1::$req) -> Rpc<v1::$resp> {
            *self.host.run_ready_calls.lock() += 1;
            let receipt = echoed(
                request.meta,
                v1::Receipt {
                    phase: Some(v1::ReceiptPhase::Accepted as i32),
                    revision: 0,
                    ..Default::default()
                },
            );
            Box::pin(async move { Ok(receipt) })
        }
    };
    ($method:ident, $req:ident, $resp:ident) => {
        fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.inner.$method(request)
        }
    };
}

macro_rules! forward_extended_gate_rpc {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            forward_gate_rpc!($method, $req, $resp);
        )*)*
    };
}

macro_rules! impl_gate_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for GateClient {
            $($(
                forward_gate_rpc!($method, $req, $resp);
            )*)*

            for_each_extended_unary_rpc!(forward_extended_gate_rpc);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_gate_client);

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Surface {
    Plan,
    Details,
}

struct GateWindow {
    session: Entity<DesktopSession>,
    surface: Surface,
    blank: bool,
    size: (f32, f32),
}

impl Render for GateWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.blank {
            return div();
        }
        let layout = compute_layout(self.size.0, self.size.1, false, false);
        let panel = layout.panel;
        let surface = self.surface;
        let body = self.session.update(cx, |session, cx| match surface {
            Surface::Plan => render_plan(session, &layout, cx),
            Surface::Details => render_details(session, &layout, cx),
        });
        div().size_full().child(
            div()
                .absolute()
                .left(px(panel.x))
                .top(px(panel.y))
                .w(px(panel.w))
                .h(px(panel.h))
                .child(body),
        )
    }
}

struct Harness {
    app: TestAppContext,
    host: Arc<GateHost>,
    vcx: VisualTestContext,
    session: Entity<DesktopSession>,
    view: Entity<GateWindow>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    fn open(surface: Surface, rows: Vec<v1::DesignGateRow>) -> Self {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let text = Arc::new(RecordingText {
            inner: NoopTextSystem::new(),
            seen: seen.clone(),
        });
        let mut app =
            TestAppContext::build_with_text_system(TestDispatcher::new(0), Some("gates"), text);
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let host = Arc::new(GateHost {
            rows: Mutex::new(rows),
            ..Default::default()
        });
        let (store, controls, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("connects");
            let store = AkortStore::with_storage(
                Arc::new(GateClient {
                    inner: connected.client.clone(),
                    host: host.clone(),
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
        let session = app
            .new(|cx| DesktopSession::new(rt, store, controls, "Backend", mission_id, false, cx));
        let (view, vcx) = app.add_window_view(|_, _| GateWindow {
            session: session.clone(),
            surface,
            blank: false,
            size: (1440.0, 900.0),
        });
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1440.0), px(900.0)));
        vcx.run_until_parked();
        let mut harness = Self {
            app,
            host,
            vcx,
            session,
            view,
            seen,
        };
        harness.settle();
        harness
    }

    fn settle(&mut self) {
        let rt = self.session.read_with(&self.vcx, |s, _| s.rt.clone());
        for _ in 0..12 {
            self.view.update(&mut self.vcx, |_, cx| cx.notify());
            self.vcx.run_until_parked();
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
        }
        self.vcx.run_until_parked();
    }

    fn redraw(&mut self) {
        for _ in 0..3 {
            self.view.update(&mut self.vcx, |view, cx| {
                view.blank = true;
                cx.notify();
            });
            self.vcx.run_until_parked();
        }
        self.seen.lock().clear();
        self.view
            .update(&mut self.vcx, |view, _| view.blank = false);
        self.settle();
    }

    fn click(&mut self, selector: &'static str) {
        let bounds = self.vcx.debug_bounds(selector).expect(selector);
        self.vcx
            .simulate_click(bounds.center(), Modifiers::default());
        self.settle();
    }

    fn shown(&self, text: &str) -> bool {
        self.seen.lock().iter().any(|line| line.contains(text))
    }

    fn close(self) {
        self.session
            .read_with(&self.vcx, |s, _| s.store.clone())
            .close();
        self.app.quit();
    }
}

fn gate_row(
    mission_id: &str,
    node_id: &str,
    required: bool,
    block: Option<v1::DesignGateBlock>,
    state: v1::DesignGateState,
) -> v1::DesignGateRow {
    v1::DesignGateRow {
        gate: Some(v1::DesignGate {
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.to_owned(),
                mission_id: Some(mission_id.to_owned()),
                node_id: Some(node_id.to_owned()),
                ..Default::default()
            }),
            state: Some(state as i32),
            ..Default::default()
        }),
        required,
        block: block.map(|value| value as i32),
        unverified: false,
        ui_scopes: vec!["src/App.tsx".to_owned()],
        step_changed: false,
    }
}

#[test]
fn run_ready_names_blocked_steps_and_opens_design_inspector_on_first() {
    let rows = vec![
        gate_row(
            MISSION_LIVE,
            NODE_MAP_VIEW,
            true,
            Some(v1::DesignGateBlock::NoDesign),
            v1::DesignGateState::Pending,
        ),
        gate_row(
            MISSION_LIVE,
            NODE_LOCATION_STREAM,
            true,
            Some(v1::DesignGateBlock::AwaitingReview),
            v1::DesignGateState::Pending,
        ),
    ];
    let mut h = Harness::open(Surface::Plan, rows);
    let calls_before = *h.host.list_calls.lock();
    assert!(calls_before >= 1, "plan surface must watch design gates");

    let first_blocked = h.session.read_with(&h.vcx, |s, _| {
        akort_ui_session::design_gates::blocked(&s.snapshot, MISSION_LIVE)
    });
    assert_eq!(first_blocked.len(), 2);
    let expected_first_id = first_blocked[0].node_id.clone();
    let expected_first_title = first_blocked[0].title.clone();

    h.click("plan-run-ready");
    assert_eq!(*h.host.run_ready_calls.lock(), 1);
    assert!(
        *h.host.list_calls.lock() > calls_before,
        "run ready receipt must reload design gates"
    );

    h.redraw();
    assert!(h.shown("2 steps wait for a design"));
    assert!(h.shown(&expected_first_title));
    assert!(h.shown("Open design review"));

    h.click("plan-open-design-review");
    let (active_tab, design_active, selected_node) = h.vcx.update(|_, cx| {
        let tab = h.session.read(cx).active_tab;
        let design_active = cx
            .try_global::<DetailsTabs>()
            .is_some_and(|tabs| tabs.design_active);
        let selected_node = cx
            .try_global::<DesignInspectorUiState>()
            .and_then(|state| state.selected_node_id.clone());
        (tab, design_active, selected_node)
    });
    assert_eq!(active_tab, PanelTab::Details);
    assert!(design_active);
    assert_eq!(selected_node.as_deref(), Some(expected_first_id.as_str()));

    h.close();
}

#[test]
fn details_design_tab_watches_gates_and_counts_only_waiting_steps_of_active_mission() {
    let rows = vec![
        gate_row(
            MISSION_LIVE,
            NODE_MAP_VIEW,
            true,
            Some(v1::DesignGateBlock::NoDesign),
            v1::DesignGateState::Pending,
        ),
        gate_row(
            MISSION_LIVE,
            NODE_LOCATION_STREAM,
            false,
            None,
            v1::DesignGateState::Pending,
        ),
    ];
    let mut h = Harness::open(Surface::Details, rows);
    assert!(
        *h.host.list_calls.lock() >= 1,
        "details tabs must watch design gates"
    );

    // Inject a blocked step belonging to another mission; it must not raise the active tab count.
    h.session.update(&mut h.vcx, |s, cx| {
        s.publish_edit_for_test(
            |next| {
                let mut needs = (*next.design_gate_needs).clone();
                needs.insert(
                    "other-mission-step".to_owned(),
                    akort_client::DesignGateNeed {
                        mission_id: MISSION_SEARCH.to_owned(),
                        required: true,
                        block: Some(v1::DesignGateBlock::NoDesign),
                        unverified: false,
                        ui_scopes: Vec::new(),
                        step_changed: false,
                    },
                );
                next.design_gate_needs = Arc::new(needs);
            },
            cx,
        );
    });
    h.redraw();
    assert!(h.shown("Design (1)"));
    assert!(!h.shown("Design (2)"));

    h.close();
}
