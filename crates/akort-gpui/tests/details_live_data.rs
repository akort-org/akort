//! Details must show sample data and local-only buttons on the shadow backend only.

use std::borrow::Cow;
use std::sync::Arc;

use akort_client::shadow::atlas::{AGENT_PR_WATCH, ENV_LOCAL, MISSION_SEARCH};
use akort_client::{
    AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, StoreSnapshot, connect, v1,
};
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

struct TabCase {
    tab: &'static str,
    demo_text: &'static [&'static str],
    local_buttons: &'static [&'static str],
    live_text: &'static str,
}

const TABS: [TabCase; 8] = [
    TabCase {
        tab: "details-tab-Resources",
        demo_text: &[
            "41%",
            "68%",
            "Running commands",
            "cargo test -p delivery",
            "cargo build -p events",
            "Running · 06:43",
            "Stuck · 12:08",
            "Shared build slots",
            "compile 2/2 · held 06:12",
            "Free on Studio",
            "Force release",
            "Reserve GPU",
        ],
        local_buttons: &["details-force-release", "details-acquire-lease"],
        live_text: "No resource data yet",
    },
    TabCase {
        tab: "details-tab-Ownership",
        demo_text: &[
            "Who owns which files",
            "src/location/stream.rs",
            "src/map/courier_layer.tsx",
            "tests/replay/offline.rs",
            "Contested",
            "Exclusive",
            "main → feat/live-map #248",
            "main → feat/stream #193",
            "Cleaned up after merge",
            "Grant files",
        ],
        local_buttons: &["details-grant-files"],
        live_text: "No ownership data yet",
    },
    TabCase {
        tab: "details-tab-Contracts",
        demo_text: &[
            "C1 Position",
            "C3 FallbackMarker",
            "C6 bind_feed",
            "replay.json · 8 cases",
            "48 KB · head b21a4dc",
            "ios-replay.log · 148 lines",
            "Verification",
        ],
        local_buttons: &[],
        live_text: "No contracts yet",
    },
    TabCase {
        tab: "details-tab-Stages",
        demo_text: &[
            "Research",
            "Verify",
            "Build checklist",
            "4 of 6 done",
            "PositionEvent schema frozen",
            "Offline fallback marker gate",
            "Acknowledge escalation",
        ],
        local_buttons: &["details-ack-escalation"],
        live_text: "Queued for Coordinator",
    },
    TabCase {
        tab: "details-tab-Watcher",
        demo_text: &[
            "Pull request watch · every 30 min",
            "Poll PRs #248, #193, #251",
            "Wakes the lead when",
            "Merge conflict introduced on main",
            "Last runs",
            "4 of 26",
            "10:30",
            "Notified",
        ],
        local_buttons: &[],
        live_text: "No watcher runs yet",
    },
    TabCase {
        tab: "details-tab-Log",
        demo_text: &[],
        local_buttons: &[],
        live_text: "Read-only. Closing the log does not stop the agent.",
    },
    TabCase {
        tab: "details-tab-Route",
        demo_text: &[],
        local_buttons: &[],
        live_text: "Model route for Coordinator",
    },
    TabCase {
        tab: "design-tab-Design",
        demo_text: &[],
        local_buttons: &[],
        live_text: "No designs to review yet",
    },
];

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

struct DetailsHost(Entity<DesktopSession>);

impl Render for DetailsHost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = compute_layout(1512.0, 2000.0, false, false);
        let details = self
            .0
            .update(cx, |session, cx| render_details(session, &layout, cx));
        div().size_full().child(details)
    }
}

struct Harness {
    app: TestAppContext,
    vcx: VisualTestContext,
    session: Entity<DesktopSession>,
    host: Entity<DetailsHost>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    /// Both backends serve the same snapshot, so only `is_shadow` can change what renders.
    fn open(shadow_backend: bool) -> Self {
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
        let (store, controls, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("connects");
            let store = AkortStore::with_storage(
                connected.client.clone(),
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
        let (host, vcx) = app.add_window_view(|_, _| DetailsHost(session.clone()));
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1512.0), px(2000.0)));
        vcx.run_until_parked();
        Self {
            app,
            vcx,
            session,
            host,
            seen,
        }
    }

    fn change(&mut self, edit: impl FnOnce(&mut DesktopSession)) {
        self.session.update(&mut self.vcx, |s, _| edit(s));
        self.host.update(&mut self.vcx, |_, cx| cx.notify());
        self.vcx.run_until_parked();
    }

    fn open_tab(&mut self, tab: &'static str) {
        let bounds = self.vcx.debug_bounds(tab).expect(tab);
        self.vcx
            .simulate_click(bounds.center(), Modifiers::default());
        self.host.update(&mut self.vcx, |_, cx| cx.notify());
        self.vcx.run_until_parked();
    }

    fn shown(&self, text: &str) -> bool {
        self.seen.lock().iter().any(|line| line.contains(text))
    }

    fn has(&mut self, selector: &'static str) -> bool {
        self.vcx.debug_bounds(selector).is_some()
    }

    fn close(self) {
        self.session
            .read_with(&self.vcx, |s, _| s.store.clone())
            .close();
        self.app.quit();
    }
}

#[test]
fn shadow_backend_keeps_sample_data_and_local_buttons() {
    let mut h = Harness::open(true);
    for case in &TABS {
        h.open_tab(case.tab);
        for text in case.demo_text {
            assert!(h.shown(text), "{} lost {text:?}", case.tab);
        }
        for button in case.local_buttons {
            assert!(h.has(button), "{} lost {button}", case.tab);
        }
    }
    h.close();
}

#[test]
fn live_backend_never_renders_sample_data_or_local_buttons() {
    let mut h = Harness::open(false);
    for case in &TABS {
        h.open_tab(case.tab);
        assert!(
            h.shown(case.live_text),
            "{} shows {:?}",
            case.tab,
            case.live_text
        );
        for button in TABS.iter().flat_map(|c| c.local_buttons) {
            assert!(!h.has(button), "{} rendered {button}", case.tab);
        }
    }
    for text in TABS.iter().flat_map(|c| c.demo_text) {
        assert!(!h.shown(text), "live Details rendered {text:?}");
    }
    h.close();
}

#[test]
fn live_backend_keeps_real_state_and_rpc_buttons() {
    let mut h = Harness::open(false);
    h.open_tab("details-tab-Watcher");
    assert!(h.has("watcher-toggle-pause"));

    h.open_tab("details-tab-Contracts");
    assert!(!h.has("details-resume-tree"));
    h.change(|s| {
        let mut missions = (*s.snapshot.missions).clone();
        let mission = missions
            .get_mut(&s.active_mission_id)
            .expect("active mission");
        mission.pause_phase = Some(v1::PausePhase::Paused as i32);
        s.snapshot = Arc::new(StoreSnapshot {
            missions: Arc::new(missions),
            ..(*s.snapshot).clone()
        });
    });
    assert!(h.has("details-resume-tree"));
    assert!(!h.shown("checkpoints saved"));

    h.open_tab("details-tab-Stages");
    h.change(|s| s.selected_agent_id = Some(AGENT_PR_WATCH.to_owned()));
    assert!(h.shown("No stage data yet"));

    h.open_tab("details-tab-Watcher");
    h.change(|s| {
        s.selected_agent_id = None;
        let mut agents = (*s.snapshot.agents).clone();
        agents.retain(|_, agent| agent.role_key != "watcher");
        s.snapshot = Arc::new(StoreSnapshot {
            agents: Arc::new(agents),
            ..(*s.snapshot).clone()
        });
    });
    assert!(h.shown("No watcher yet"));
    assert!(!h.has("watcher-toggle-pause"));
    h.close();
}

#[test]
fn watcher_tab_never_shows_or_controls_another_threads_watcher() {
    const TOGGLE: &str = "watcher-toggle-pause";
    for shadow_backend in [false, true] {
        let mut h = Harness::open(shadow_backend);
        h.open_tab("details-tab-Watcher");
        assert!(h.has(TOGGLE));

        h.change(|s| {
            s.active_mission_id = MISSION_SEARCH.to_owned();
            s.selected_agent_id = None;
            let mut agents = (*s.snapshot.agents).clone();
            let orphan = v1::Agent {
                parent_id: Some("agent-not-loaded".to_owned()),
                ..agents[AGENT_PR_WATCH].clone()
            };
            agents.insert("agent-a-orphan-watcher".to_owned(), orphan);
            s.snapshot = Arc::new(StoreSnapshot {
                agents: Arc::new(agents),
                ..(*s.snapshot).clone()
            });
        });
        assert!(h.shown("No watcher yet"));
        assert!(!h.has(TOGGLE), "discovered another thread's watcher");

        h.change(|s| s.selected_agent_id = Some(AGENT_PR_WATCH.to_owned()));
        assert!(!h.has(TOGGLE), "followed a selection into another thread");

        h.change(|s| {
            let root = s.coordinator_agent_id().expect("search root");
            let mut agents = (*s.snapshot.agents).clone();
            agents.insert(root.clone(), v1::Agent::default());
            let own = v1::Agent {
                parent_id: Some(root),
                ..agents[AGENT_PR_WATCH].clone()
            };
            agents.insert("agent-search-watcher".to_owned(), own);
            s.snapshot = Arc::new(StoreSnapshot {
                agents: Arc::new(agents),
                ..(*s.snapshot).clone()
            });
        });
        assert!(
            h.has(TOGGLE),
            "this thread's own watcher stays controllable"
        );
        h.close();
    }
}

#[test]
fn every_tab_stays_inside_a_narrow_panel() {
    let mut h = Harness::open(true);
    for width in [360.0, 520.0, 700.0] {
        h.vcx.simulate_resize(size(px(width), px(800.0)));
        h.vcx.run_until_parked();
        for case in &TABS {
            let tab = h.vcx.debug_bounds(case.tab).expect(case.tab);
            assert!(
                tab.left() >= px(0.0) && tab.right() <= px(width),
                "{} is clipped at {width}: {tab:?}",
                case.tab
            );
        }
    }
    h.close();
}
