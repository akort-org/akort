//! The inspector in a window, with a backend whose answers the test controls.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_LIVE, NODE_MAP_VIEW};
use akort_client::{
    AkortStore, BackendMode, DeviceScope, ShadowControls, StoreSnapshot, connect, v1,
};
use akort_design_host::DesignBundle;
use akort_gpui::layout::compute_layout;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::text_input::{TextInputConfig, input_for};
use akort_gpui::v1::{DesignGate, DesignGateState};
use akort_gpui::views::design_inspector::loader::{LoadedDesign, load_design};
use akort_gpui::views::design_inspector::picture_canvas::PictureCanvasState;
use akort_gpui::views::design_inspector::{
    AkDesignPreviewState, ArtifactCacheKey, ArtifactFetchState, DesignInspectorUiState,
    render_design_inspector, reset_ui_state, select_node, trigger_approve,
};
use akort_gpui::views::details::render_details;
use gpui::{
    AppContext as _, Bounds, Context, Entity, IntoElement, Modifiers, ParentElement, Pixels, Point,
    Render, Styled, TestAppContext, VisualTestContext, Window, WindowHandle, WindowId, div, point,
    px,
};
use parking_lot::{Mutex, MutexGuard};

use super::client::InterceptClient;

pub const CANVAS: &str = "design-inspector-canvas";
pub const PREVIEW_CANVAS: &str = "akdesign-artboard-img";
pub const PIN_INPUT: &str = "design-inspector-pin-note";
pub const FEEDBACK_INPUT: &str = "design-inspector-gate-reason";

/// Longer than the deadline of a design job.
const PATIENCE: Duration = Duration::from_secs(60);

/// The process draws one design at a time, so tests that run side by side would time each other out.
static ENGINE: Mutex<()> = Mutex::new(());

/// Two artboards and a token from a second file; "Home" starts at (100, 50) on the page.
pub fn map_design(chip: &str) -> DesignBundle {
    let tokens = "tokens \"Brand\" modes=[light] {\n  color brand = #112233\n}\n";
    let design = format!(
        r#"use "tokens.akd" as tok
design "Map view" version=1 {{
artboard "Home" id="home" x=100 y=50 w=400 h=300 layout=none fill=#ffffff {{
frame "Card" id="card" x=20 y=20 w=200 h=120 layout=none fill=$tok.brand {{
text "Courier map" id="title" x=8 y=8 w=120 h=24 size=16 color=#ffffff
rect "Chip" id="chip" x=8 y=60 w=40 h=12 fill={chip}
}}
}}
artboard "Detail" id="detail" x=600 y=50 w=200 h=100 layout=none fill=#eeeeee {{
rect "Dot" id="dot" x=50 y=20 w=60 h=40 fill=#ff0000
}}
}}
"#
    );
    let files = BTreeMap::from([
        ("map.akd".to_owned(), design.into_bytes()),
        ("tokens.akd".to_owned(), tokens.as_bytes().to_vec()),
    ]);
    DesignBundle::new("map.akd", files).expect("a small design fits")
}

pub fn first_design() -> DesignBundle {
    map_design("#abcdef")
}

pub fn second_design() -> DesignBundle {
    map_design("#fedcba")
}

/// One empty white artboard at the origin of its page.
pub fn blank_design(width: u32, height: u32) -> DesignBundle {
    let source = format!(
        "design \"Blank\" version=1 {{\nartboard \"Blank\" id=\"blank\" x=0 y=0 w={width} h={height} layout=none fill=#ffffff {{}}\n}}\n"
    );
    DesignBundle::inline(&source).expect("a small design fits")
}

pub fn artifact(
    revision: u64,
    source: v1::design_artifact::Source,
    content_digest: String,
) -> v1::DesignArtifact {
    v1::DesignArtifact {
        r#ref: Some(v1::Ref {
            kind: "design_artifacts".to_owned(),
            id: format!("{NODE_MAP_VIEW}@{revision}"),
            revision,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        plan_id: MISSION_LIVE.to_owned(),
        node_id: NODE_MAP_VIEW.to_owned(),
        source: Some(source),
        content_digest,
        revision,
    }
}

pub fn version(revision: u64, design: &DesignBundle) -> v1::DesignArtifact {
    let path = v1::design_artifact::Source::Path("ui/map.akd".to_owned());
    artifact(revision, path, design.digest())
}

pub fn linked(reference: &str) -> v1::DesignArtifact {
    let link = v1::design_artifact::Source::ExternalRef(reference.to_owned());
    artifact(1, link, "e".repeat(64))
}

pub fn key_of(artifact: &v1::DesignArtifact) -> ArtifactCacheKey {
    ArtifactCacheKey::new(NODE_MAP_VIEW, artifact)
}

fn snapshot_with(
    snapshot: &StoreSnapshot,
    artifact: v1::DesignArtifact,
    state: DesignGateState,
) -> StoreSnapshot {
    let id = artifact.r#ref.as_ref().expect("a ref").id.clone();
    let gate = DesignGate {
        target: Some(v1::Target {
            environment_id: ENV_LOCAL.to_owned(),
            mission_id: Some(MISSION_LIVE.to_owned()),
            node_id: Some(NODE_MAP_VIEW.to_owned()),
            entity_id: Some(NODE_MAP_VIEW.to_owned()),
            ..Default::default()
        }),
        state: Some(state as i32),
        artifact: Some(artifact.clone()),
        ..Default::default()
    };
    StoreSnapshot {
        design_gates: Arc::new([(NODE_MAP_VIEW.to_owned(), gate)].into_iter().collect()),
        design_artifacts: Arc::new([(id, artifact)].into_iter().collect()),
        ..snapshot.clone()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Inspector,
    Details,
    /// Draws nothing; closing the last inspector this way lets go of its designs.
    Nothing,
}

pub struct InspectorHost {
    session: Entity<DesktopSession>,
    surface: Surface,
}

impl Render for InspectorHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = compute_layout(1440.0, 900.0, false, false);
        let surface = self.surface;
        let element = self.session.update(cx, |s, cx| match surface {
            Surface::Inspector => Some(render_design_inspector(s, &layout, cx)),
            Surface::Details => Some(render_details(s, &layout, cx)),
            Surface::Nothing => None,
        });
        div().size_full().children(element)
    }
}

pub struct Bench<'a> {
    pub rt: Arc<tokio::runtime::Runtime>,
    pub session: Entity<DesktopSession>,
    pub store: AkortStore,
    pub client: Arc<InterceptClient>,
    pub controls: ShadowControls,
    pub mission_id: String,
    pub vcx: &'a mut VisualTestContext,
    host: Entity<InspectorHost>,
    _engine: MutexGuard<'static, ()>,
}

impl Drop for Bench<'_> {
    fn drop(&mut self) {
        self.store.close();
    }
}

impl<'a> Bench<'a> {
    /// The inspector without any design.
    pub fn start(cx: &'a mut TestAppContext, surface: Surface) -> Self {
        let engine = ENGINE.lock();
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, client, controls, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let controls = connected.shadow.clone().expect("shadow controls");
            let client = Arc::new(InterceptClient::new(connected.client.clone()));
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, client, controls, mission_id)
        });
        let session = cx.new(|cx| {
            let (rt, store, mission_id) = (rt.clone(), store.clone(), mission_id.clone());
            DesktopSession::new(rt, store, None, "Shadow", mission_id, false, cx)
        });
        session.update(cx, |_, cx| {
            reset_ui_state(cx);
            select_node(Some(NODE_MAP_VIEW.to_owned()), cx);
        });
        let (host, vcx) = cx.add_window_view(|_, _| InspectorHost {
            session: session.clone(),
            surface,
        });
        let mut bench = Self {
            rt,
            session,
            store,
            client,
            controls,
            mission_id,
            vcx,
            host,
            _engine: engine,
        };
        bench.settle();
        bench
    }

    /// `design` as version 1 under review, on screen as a picture.
    pub fn reviewing(cx: &'a mut TestAppContext, design: &DesignBundle) -> Self {
        let mut bench = Self::start(cx, Surface::Inspector);
        bench.client.serve(design);
        bench.arrive(version(1, design));
        bench.until_drawn();
        bench
    }

    pub fn draw(&mut self) {
        self.host.update(self.vcx, |_, cx| cx.notify());
        self.vcx.run_until_parked();
        self.vcx.update(|window, cx| window.draw(cx).clear(cx));
    }

    pub fn show(&mut self, surface: Surface) {
        self.host.update(self.vcx, |host, _| host.surface = surface);
        self.draw();
    }

    /// A second window on the same session, drawn once.
    pub fn open_window(&mut self, surface: Surface) -> WindowHandle<InspectorHost> {
        let session = self.session.clone();
        let window = self
            .vcx
            .add_window(|_, _| InspectorHost { session, surface });
        self.draw();
        window
    }

    pub fn show_in(&mut self, window: WindowHandle<InspectorHost>, surface: Surface) {
        let shown = window.update(self.vcx, |host, _, cx| {
            host.surface = surface;
            cx.notify();
        });
        shown.expect("the window is open");
        self.draw();
    }

    fn pump(&mut self, pass: u32) {
        self.rt.block_on(async {
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            // A design is drawn on its own thread, so spinning alone does not help.
            if pass >= 32 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
    }

    /// Lets everything work and draws, until `done` holds for what is on screen.
    pub fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        let mut pass = 0u32;
        loop {
            self.draw();
            if done(self) {
                return;
            }
            if Instant::now() >= deadline {
                let state = self.ui(|ui| format!("{:?} {:?}", ui.fetch_state, ui.akdesign_state));
                panic!("timed out waiting for {what}: {state}");
            }
            self.pump(pass);
            pass = pass.saturating_add(1);
        }
    }

    /// Gives the backend, which answers from memory, the chance to do what a test says must not happen.
    pub fn settle(&mut self) {
        for _ in 0..4 {
            self.pump(0);
            self.draw();
        }
    }

    /// The picture of the design under review is painted, and the header knows it.
    pub fn until_drawn(&mut self) {
        self.until("the design to be drawn", |bench| {
            let design = bench.ui(|ui| ui.fetch_state.design().cloned());
            design.is_some_and(|design| bench.is_picture_of(&design)) && bench.has(CANVAS)
        });
        self.draw();
        self.draw();
    }

    pub fn until_failed(&mut self) {
        self.until("the design to fail", |bench| {
            bench.ui(|ui| matches!(ui.fetch_state, ArtifactFetchState::Error { .. }))
        });
    }

    /// The preview is answered, and drawn if there is something to draw.
    pub fn until_previewed(&mut self) {
        self.until("the preview", |bench| {
            let design = match bench.ui(|ui| ui.akdesign_state.clone()) {
                AkDesignPreviewState::Idle
                | AkDesignPreviewState::Released { .. }
                | AkDesignPreviewState::Loading { .. } => return false,
                AkDesignPreviewState::Ready { design, .. } => design.ok(),
                _ => None,
            };
            design.is_none_or(|design| bench.is_picture_of(&design) && bench.has(PREVIEW_CANVAS))
        });
        self.draw();
    }

    /// Whether a window has painted the picture of exactly `design`.
    pub fn is_picture_of(&mut self, design: &Arc<LoadedDesign>) -> bool {
        self.canvas(|canvas| canvas.is_showing(design) && canvas.was_painted())
    }

    pub fn load(&self, design: &DesignBundle) -> LoadedDesign {
        let loading = load_design(design.encode(), design.digest(), None);
        self.rt.block_on(loading).expect("the design loads")
    }

    /// Puts `next` in place of whatever the inspector fetched or still fetches.
    pub fn set_fetch_state(&mut self, next: ArtifactFetchState) {
        self.ui(|ui| {
            ui.fetch_generation += 1;
            ui.fetch_state = next;
        });
    }

    pub fn arrive(&mut self, artifact: v1::DesignArtifact) {
        self.arrive_as(artifact, DesignGateState::Pending);
    }

    /// The shadow backend does not know this design, so the session stops following it.
    pub fn arrive_as(&mut self, artifact: v1::DesignArtifact, state: DesignGateState) {
        self.session.update(self.vcx, |s, cx| {
            s.detach_store_feed();
            s.snapshot = Arc::new(snapshot_with(&s.snapshot, artifact, state));
            cx.notify();
        });
        self.draw();
    }

    /// The structural revision of the step under review.
    pub fn step_revision(&mut self) -> u64 {
        self.session.read_with(self.vcx, |s, _| {
            s.snapshot.plan_nodes[NODE_MAP_VIEW].structural_revision
        })
    }

    pub fn bounds(&mut self, selector: &'static str) -> Bounds<Pixels> {
        let bounds = self.vcx.debug_bounds(selector);
        bounds.unwrap_or_else(|| panic!("{selector} is not on screen"))
    }

    pub fn has(&mut self, selector: &'static str) -> bool {
        self.vcx.debug_bounds(selector).is_some()
    }

    /// Where a page point of "Home" is in the window, while that artboard is fitted at its own size.
    pub fn on_home(&mut self, [x, y]: [f32; 2]) -> Point<Pixels> {
        let center = self.bounds(CANVAS).center();
        point(center.x + px(x - 300.0), center.y + px(y - 200.0))
    }

    pub fn click(&mut self, selector: &'static str) {
        let at = self.bounds(selector).center();
        self.click_at(at);
    }

    pub fn click_at(&mut self, at: Point<Pixels>) {
        self.vcx.simulate_click(at, Modifiers::default());
        self.draw();
    }

    pub fn ui<T>(&mut self, read: impl FnOnce(&mut DesignInspectorUiState) -> T) -> T {
        self.vcx
            .update(|_, cx| read(cx.default_global::<DesignInspectorUiState>()))
    }

    pub fn canvas<T>(&mut self, read: impl FnOnce(&PictureCanvasState) -> T) -> T {
        self.vcx
            .update(|_, cx| read(cx.default_global::<PictureCanvasState>()))
    }

    pub fn on_session<T>(
        &mut self,
        run: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>) -> T,
    ) -> T {
        self.session.update(self.vcx, run)
    }

    pub fn window_id(&mut self) -> WindowId {
        self.vcx
            .update(|window, _| window.window_handle().window_id())
    }

    /// What approving `key` in the first window without the button would do.
    pub fn approve(&mut self, key: &ArtifactCacheKey) -> Result<(), &'static str> {
        let window = self.window_id();
        self.approve_in(window, key)
    }

    pub fn approve_in(
        &mut self,
        window: WindowId,
        key: &ArtifactCacheKey,
    ) -> Result<(), &'static str> {
        self.on_session(|s, cx| trigger_approve(s, key, window, cx))
    }

    pub fn status(&mut self) -> String {
        self.ui(|ui| ui.last_status.clone()).unwrap_or_default()
    }

    pub fn text(&mut self, key: &str) -> String {
        self.vcx.update(|_, cx| {
            input_for(key, TextInputConfig::single_line(""), cx)
                .read(cx)
                .text()
                .to_owned()
        })
    }

    pub fn write(&mut self, key: &str, text: &str) {
        self.vcx.update(|_, cx| {
            input_for(key, TextInputConfig::single_line(""), cx)
                .update(cx, |input, cx| input.set_text(text, cx));
        });
        self.draw();
    }

    pub fn approvals(&self) -> Vec<(u64, String)> {
        let approvals = self.client.state.approvals.lock();
        approvals
            .iter()
            .map(|sent| (sent.artifact_revision, sent.content_digest.clone()))
            .collect()
    }

    pub fn revisions(&self) -> Vec<(u64, String)> {
        let revisions = self.client.state.revisions.lock();
        revisions
            .iter()
            .map(|sent| (sent.artifact_revision, sent.feedback.clone()))
            .collect()
    }

    /// Notes that reached an agent, whether queued or steered.
    pub fn sent_pins(&self) -> Vec<String> {
        let snapshot = self.store.snapshot();
        let queued = snapshot
            .queue
            .values()
            .map(|item| item.text_preview.clone());
        let steered = snapshot
            .transcript
            .values()
            .filter_map(|item| match &item.body {
                Some(v1::transcript_item::Body::Text(text)) => Some(text.text.clone()),
                _ => None,
            });
        queued
            .chain(steered)
            .filter(|text| text.contains("[design-pin]"))
            .collect()
    }
}
