//! The main window over a gRPC client of [`Host`], connected in the order the desktop app does it.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::{
    AkortStore, BackendMode, DeviceScope, DraftContent, InterestPhase, MemoryDeviceStorage,
};
use akort_gpui::RootView;
use akort_gpui::session::{
    BackgroundHost, BackgroundMode, DesktopSession, PanelTab, TrayIcon, bootstrap_store,
};
use akort_gpui::text_input::{TextInputConfig, input_for};
use akort_gpui::v1::{self, DesignGateBlock, DesignGateState};
use akort_gpui::views::agent_chat::{StagedComposerAttachment, staged_attachments};
use akort_gpui::views::coordinator::coordinator_composer_focus_handle;
use akort_gpui::views::design_inspector::open::open_design_inspector;
use akort_gpui::views::design_inspector::{
    DesignInspectorUiState, approve_block, canonical_expected_sha256,
};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{
    AppContext as _, Bounds, DevicePixels, Entity, Font, FontId, FontMetrics, FontRun, GlyphId,
    LineLayout, Modifiers, NoopTextSystem, Pixels, PlatformTextSystem, RenderGlyphParams, Result,
    Size, TestAppContext, TestDispatcher, TextRenderingMode, VisualTestContext, px, size,
};
use parking_lot::Mutex;

use crate::host::{Host, LIMIT};
use crate::plan::{Member, STEP};

/// What this window and an akortd without another version are built as.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const REASON_INPUT: &str = "design-inspector-gate-reason";
/// How far the app's clock moves with each look.
const STEP_OF_CLOCK: Duration = Duration::from_millis(5);

/// Remembers every text that is laid out.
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

fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: akort_client::shadow::atlas::ENV_LOCAL.to_owned(),
        principal_id: "owner".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

/// What the device has stored as the draft of a thread.
pub fn stored_draft(device: &MemoryDeviceStorage, thread: &str) -> Option<DraftContent> {
    device.state(&scope()).drafts.remove(thread)
}

pub struct App {
    cx: TestAppContext,
    pub vcx: VisualTestContext,
    rt: Arc<tokio::runtime::Runtime>,
    pub session: Entity<DesktopSession>,
    _root: Entity<RootView>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl App {
    /// Starts the app as `version` on what `device` has stored, and opens `mission`.
    pub fn open(
        host: &Host,
        device: &MemoryDeviceStorage,
        version: &'static str,
        mission: &Member,
    ) -> Self {
        // One thread: the test scheduler refuses a wake from any other.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let rt = Arc::new(rt.expect("tokio runtime"));
        let (store, first_mission) = rt.block_on(async {
            let mode = BackendMode::parse(&host.endpoint()).expect("a loopback endpoint");
            let token = host.token_file();
            let connected = mode
                .connect_with_token_file(Some(&token), "owner", "desktop-local")
                .await
                .expect("the owner's token");
            let device = Arc::new(device.clone());
            let store = AkortStore::with_storage(connected.client, scope(), device);
            let first_mission = tokio::time::timeout(LIMIT, bootstrap_store(&store)).await;
            let first_mission = first_mission.expect("in time").expect("store bootstraps");
            store.restore_outbox().await.expect("the host answers");
            store.load_drafts().await.expect("drafts are read");
            (store, first_mission)
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let text = Arc::new(RecordingText {
            inner: NoopTextSystem::new(),
            seen: seen.clone(),
        });
        let mut cx =
            TestAppContext::build_with_text_system(TestDispatcher::new(0), Some("e2e"), text);
        cx.update(register_keybindings);
        let session = cx.new(|cx| {
            let rt = rt.clone();
            let mut session =
                DesktopSession::new(rt, store, None, "Local", first_mission, false, cx);
            session.background = Some(BackgroundMode::new(true));
            let tray = TrayIcon::Visible;
            session.set_background_host(BackgroundHost::Managed { tray }, cx);
            session.set_app_version(version, cx);
            session
        });
        let (root, vcx) = cx.add_window_view(|w, cx| RootView::new(session.clone(), w, cx));
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1440.0), px(900.0)));
        vcx.run_until_parked();
        let mut app = Self {
            cx,
            vcx,
            rt,
            session,
            _root: root,
            seen,
        };
        app.show_mission(mission);
        app
    }

    /// What a click on the mission's thread in the sidebar does, until its messages are there.
    fn show_mission(&mut self, mission: &Member) {
        self.session.update(&mut self.vcx, |s, cx| {
            s.select_mission(mission.mission.clone(), cx);
        });
        self.until("the thread to open", |app| {
            app.read(|s| {
                let transcript = s.snapshot.interest("coordinator-transcript");
                s.coordinator_thread_id().as_deref() == Some(mission.thread.as_str())
                    && transcript.is_some_and(|it| it.phase == InterestPhase::Live)
                    && s.snapshot
                        .transcript
                        .values()
                        .any(|item| item.thread_id == mission.thread)
            })
        });
    }

    /// Quits: the app writes what its handlers still have to write, and its connection closes.
    pub fn quit(self) {
        let store = self.read(|s| s.store.clone());
        self.cx.quit();
        store.close();
    }

    /// Lets the client and the app work; it never asks for a redraw, so a view that is not told stays old.
    pub fn pump(&mut self) {
        self.vcx.run_until_parked();
        self.rt.block_on(async {
            tokio::time::sleep(Duration::from_millis(2)).await;
        });
        self.vcx.executor().advance_clock(STEP_OF_CLOCK);
        self.vcx.run_until_parked();
    }

    /// Gives the host and the app the chance to do what a test says must not happen.
    pub fn settle(&mut self) {
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            self.pump();
        }
    }

    /// Works until `done` holds; after [`LIMIT`] it fails with what is on screen.
    pub fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + LIMIT;
        while !done(self) {
            if Instant::now() >= deadline {
                let error = self.read(|s| s.last_error.clone());
                let design =
                    self.inspector(|ui| format!("{:?} {:?}", ui.last_status, ui.fetch_state));
                let seen = self.seen.lock();
                let latest = &seen[seen.len().saturating_sub(60)..];
                panic!(
                    "waited for {what}\nerror: {error:?}\ninspector: {design}\ntext: {latest:#?}"
                );
            }
            self.pump();
        }
    }

    pub fn read<R>(&self, look: impl FnOnce(&DesktopSession) -> R) -> R {
        self.session.read_with(&self.vcx, |s, _| look(s))
    }

    pub fn inspector<R>(&mut self, look: impl FnOnce(&DesignInspectorUiState) -> R) -> R {
        self.vcx
            .update(|_, cx| look(cx.default_global::<DesignInspectorUiState>()))
    }

    fn bounds(&mut self, selector: &str) -> Option<Bounds<Pixels>> {
        // gpui only takes names that live as long as the program.
        let selector: &'static str = Box::leak(selector.to_owned().into_boxed_str());
        self.vcx.debug_bounds(selector)
    }

    pub fn has(&mut self, selector: &str) -> bool {
        self.bounds(selector).is_some()
    }

    pub fn click(&mut self, selector: &str) {
        // A message may lie over the button; the owner would dismiss it first.
        self.session.update(&mut self.vcx, |s, cx| {
            s.clear_toasts_for_test();
            cx.notify();
        });
        self.vcx.run_until_parked();
        let bounds = self.bounds(selector);
        let at = bounds.unwrap_or_else(|| panic!("{selector} is not on screen"));
        self.vcx.simulate_click(at.center(), Modifiers::none());
        self.vcx.run_until_parked();
    }

    pub fn click_when_there(&mut self, selector: &str) {
        self.until(selector, |app| app.has(selector));
        self.click(selector);
    }

    /// Clicks a button that opens the file picker, and picks `file`.
    pub fn pick_file(&mut self, button: &str, file: PathBuf) {
        self.click_when_there(button);
        assert!(self.vcx.did_prompt_for_paths(), "{button} opens the picker");
        self.vcx.simulate_path_prompt_response(|_| Some(vec![file]));
        self.vcx.run_until_parked();
    }

    pub fn forget_text(&self) {
        self.seen.lock().clear();
    }

    /// Whether `text` was laid out since the start or the last [`App::forget_text`].
    pub fn saw(&self, text: &str) -> bool {
        self.seen.lock().iter().any(|line| line.contains(text))
    }

    pub fn type_message(&mut self, text: &str) {
        self.vcx.update(|w, cx| {
            coordinator_composer_focus_handle(cx).focus(w, cx);
            w.refresh();
        });
        self.vcx.run_until_parked();
        self.vcx.simulate_input(text);
    }

    pub fn press_enter(&mut self) {
        self.vcx.simulate_keystrokes("enter");
        self.vcx.run_until_parked();
    }

    pub fn files(&mut self, thread: &str) -> Vec<StagedComposerAttachment> {
        self.vcx.update(|_, cx| staged_attachments(thread, cx))
    }

    pub fn until_uploaded(&mut self, thread: &str) {
        self.until("the upload", |app| {
            let files = app.files(thread);
            !files.is_empty() && files.iter().all(StagedComposerAttachment::is_uploaded)
        });
    }

    /// The thread's messages that `keep` accepts, oldest first.
    pub fn messages(
        &self,
        thread: &str,
        keep: impl Fn(&v1::TranscriptItem) -> bool,
    ) -> Vec<v1::TranscriptItem> {
        let mut found: Vec<_> = self.read(|s| {
            let items = s.snapshot.transcript.values();
            let own = items.filter(|item| item.thread_id == thread && keep(item));
            own.cloned().collect()
        });
        found.sort_by_key(|item| item.ordinal);
        found
    }

    pub fn show_plan(&mut self) {
        self.session
            .update(&mut self.vcx, |s, cx| s.set_tab(PanelTab::Plan, cx));
        self.vcx.run_until_parked();
    }

    /// Opens the inspector as the Design tab does, without choosing a step.
    pub fn show_inspector(&mut self) {
        self.session
            .update(&mut self.vcx, |s, cx| open_design_inspector(s, None, cx));
        self.vcx.run_until_parked();
    }

    pub fn write_reason(&mut self, text: &str) {
        self.vcx.update(|_, cx| {
            let input = input_for(REASON_INPUT, TextInputConfig::single_line(""), cx);
            input.update(cx, |input, cx| input.set_text(text, cx));
        });
        self.vcx.run_until_parked();
    }

    /// Why the step may not start, as the host listed it.
    pub fn block(&self) -> Option<DesignGateBlock> {
        self.read(|s| s.snapshot.design_gate_needs.get(STEP)?.block)
    }

    pub fn is_approved(&self) -> bool {
        self.read(|s| {
            let gate = s.design_gate(STEP);
            gate.is_some_and(|gate| gate.state() == DesignGateState::Approved)
        })
    }

    /// The revision and the digest of the step's design on screen.
    pub fn shown_design(&mut self) -> Option<(u64, String)> {
        self.inspector(|ui| {
            let key = &ui.displayed.as_ref()?.key;
            let digest = canonical_expected_sha256(&key.content_digest).to_owned();
            (key.node_id == STEP).then_some((key.revision, digest))
        })
    }

    /// Exactly this design is painted and waits for the owner's decision.
    pub fn until_reviewable(&mut self, revision: u64, digest: &str) {
        self.until("the design to be up for review", |app| {
            let is_shown = app.shown_design() == Some((revision, digest.to_owned()));
            let key = app.inspector(|ui| ui.displayed.as_ref().map(|shown| shown.key.clone()));
            let is_open = key.is_some_and(|key| {
                app.session
                    .read_with(&app.vcx, |s, cx| approve_block(s, &key, cx).is_none())
            });
            is_shown && is_open && app.block() == Some(DesignGateBlock::AwaitingReview)
        });
    }

    pub fn approve(&mut self) {
        self.click("design-approve");
        self.until("the approval", |app| app.is_approved());
    }
}
