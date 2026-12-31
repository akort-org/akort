//! One conversation of a paged host on one surface of the app.

use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::{AGENT_MAP_VIEW, ENV_LOCAL, THREAD_COORDINATOR};
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use akort_gpui::RootView;
use akort_gpui::session::{AgentTarget, DesktopSession, WindowKey, bootstrap_store};
use akort_gpui::views::popout::PopoutView;
use gpui::{
    AppContext as _, Entity, Modifiers, Pixels, PlatformInput, ScrollDelta, ScrollEvent,
    TestAppContext, VisualTestContext, point, px, size,
};

use crate::paged_client::{Page, PagedClient, PagedHost, Thread};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Coordinator,
    Inline,
    Popout,
}

pub const SURFACES: [Surface; 3] = [Surface::Coordinator, Surface::Inline, Surface::Popout];

pub const LONG: Thread = Thread {
    messages: 2_000,
    newest: 100,
    page: 50,
    is_blank: false,
    quote: None,
    make: None,
};

pub struct Screen {
    pub rt: Arc<tokio::runtime::Runtime>,
    pub session: Entity<DesktopSession>,
    pub host: Arc<PagedHost>,
    pub surface: Surface,
    pub target: AgentTarget,
    pub main: VisualTestContext,
    /// The window that shows the conversation.
    pub vcx: VisualTestContext,
    _views: (Entity<RootView>, Option<Entity<PopoutView>>),
}

fn leak(name: String) -> &'static str {
    Box::leak(name.into_boxed_str())
}

impl Screen {
    /// Shows the end of `thread`; the session has no shadow controls, so no thread is the scripted demo.
    pub fn open(surface: Surface, thread: Thread, cx: &mut TestAppContext) -> Self {
        Self::open_planned(surface, thread, [], cx)
    }

    /// `open`, with plans for the first older pages, which the first frame may ask for.
    pub fn open_planned(
        surface: Surface,
        thread: Thread,
        pages: impl IntoIterator<Item = Page>,
        cx: &mut TestAppContext,
    ) -> Self {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let rt = Arc::new(rt);
        let host = Arc::new(PagedHost::default());
        let (store, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let client = PagedClient {
                inner: connected.client.clone(),
                host: host.clone(),
            };
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.into(),
                principal_id: "owner-test".into(),
                device_id: "desktop-local".into(),
            };
            host.threads
                .lock()
                .unwrap()
                .insert(THREAD_COORDINATOR.to_owned(), thread);
            let store = AkortStore::new(Arc::new(client), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, mission_id)
        });
        cx.update(akort_gpui::views::shortcuts::register_keybindings);
        let session = cx
            .new(|cx| DesktopSession::new(rt.clone(), store, None, "test", mission_id, false, cx));
        let target = session.read_with(cx, |s, _| {
            let agent_id = match surface {
                Surface::Coordinator => s.coordinator_agent_id().expect("a coordinator"),
                Surface::Inline | Surface::Popout => AGENT_MAP_VIEW.to_owned(),
            };
            s.resolve_agent_target(&agent_id)
                .expect("the agent has a thread")
        });
        host.threads
            .lock()
            .unwrap()
            .insert(target.thread_id.clone(), thread);
        for page in pages {
            host.plan(&target.thread_id, page);
        }
        let (root, main) = cx.add_window_view(|w, cx| RootView::new(session.clone(), w, cx));
        let main = main.clone();
        main.simulate_resize(size(px(1440.0), px(900.0)));
        main.run_until_parked();
        let mut screen = Self {
            rt,
            session,
            host,
            surface,
            target,
            vcx: main.clone(),
            main,
            _views: (root, None),
        };
        match surface {
            Surface::Coordinator => {}
            Surface::Inline => screen.open_inline(),
            Surface::Popout => {
                let (vcx, view) = screen.open_popout(cx);
                screen.vcx = vcx;
                screen._views.1 = Some(view);
            }
        }
        screen.pump_until("messages", |s| s.loaded() > 0);
        screen
    }

    pub fn open_inline(&mut self) {
        let target = self.target.clone();
        self.session
            .update(&mut self.main, |s, cx| s.open_agent_inline(target, cx));
        self.main.run_until_parked();
    }

    pub fn open_popout(&self, cx: &mut TestAppContext) -> (VisualTestContext, Entity<PopoutView>) {
        let (session, target) = (self.session.clone(), self.target.clone());
        let (view, vcx) = cx.add_window_view(|window, cx| {
            let key = WindowKey::agent(target.mission_id, target.agent_id);
            PopoutView::new(session, key, window, cx)
        });
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1100.0), px(820.0)));
        vcx.run_until_parked();
        (vcx, view)
    }

    pub fn thread_id(&self) -> &str {
        &self.target.thread_id
    }

    pub fn asked(&self) -> usize {
        self.host.asked_for(self.thread_id())
    }

    pub fn plan(&self, page: Page) {
        self.host.plan(self.thread_id(), page);
    }

    /// The next older page waits until the sender is used.
    pub fn hold(&self) -> tokio::sync::oneshot::Sender<()> {
        let (release, held) = tokio::sync::oneshot::channel();
        self.plan(Page::Hold(held));
        release
    }

    /// Lets the runtime run once and draws what follows.
    pub fn pump(&mut self) {
        self.rt.block_on(async {
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
        });
        self.vcx.run_until_parked();
    }

    pub fn pump_until(&mut self, what: &str, mut is_done: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        self.vcx.run_until_parked();
        let mut pass = 0u32;
        while !is_done(self) {
            assert!(Instant::now() < deadline, "{:?}: no {what}", self.surface);
            self.pump();
            pass = pass.saturating_add(1);
            if pass >= 32 {
                self.rt
                    .block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
            }
        }
    }

    /// Runs long enough for any request that a layout makes by itself.
    pub fn settle(&mut self) {
        for _ in 0..12 {
            self.pump();
        }
    }

    pub fn y(&mut self, selector: &str) -> Option<Pixels> {
        let name = leak(selector.to_owned());
        self.vcx.debug_bounds(name).map(|bounds| bounds.top())
    }

    pub fn shows(&mut self, selector: &str) -> bool {
        self.y(selector).is_some()
    }

    pub fn id_of(&self, ordinal: u64) -> String {
        self.host.id_of(self.thread_id(), ordinal)
    }

    pub fn row(&self, ordinal: u64) -> String {
        let kind = match self.surface {
            Surface::Coordinator => "conversation-row",
            Surface::Inline | Surface::Popout => "agent-chat-row",
        };
        format!("{kind}-{}", self.id_of(ordinal))
    }

    pub fn has_row(&mut self, ordinal: u64) -> bool {
        let row = self.row(ordinal);
        self.shows(&row)
    }

    /// The ordinal of the oldest loaded message.
    pub fn oldest(&self) -> u64 {
        self.session.read_with(&self.vcx, |s, _| {
            let window = s.snapshot.transcript.thread(self.thread_id());
            let first = window.and_then(|window| window.row(0));
            first.expect("messages are loaded").ordinal
        })
    }

    pub fn loaded(&self) -> usize {
        self.session.read_with(&self.vcx, |s, _| {
            let window = s.snapshot.transcript.thread(self.thread_id());
            window.map_or(0, |window| window.len())
        })
    }

    /// Each message on screen with its y.
    pub fn visible(&mut self) -> Vec<(String, Pixels)> {
        let messages = self.oldest()..=self.oldest() + self.loaded() as u64;
        let list = self.list();
        messages
            .filter_map(|ordinal| {
                let row = self.row(ordinal);
                let y = self.y(&row)?;
                (y >= list.top() && y < list.bottom()).then_some((row, y))
            })
            .collect()
    }

    /// Worker cards can follow the last message of the Coordinator and fill its viewport.
    pub fn scroll_to_messages(&mut self) {
        self.scroll_until("messages", |s| s.visible().len() > 1);
    }

    pub fn assert_still(&mut self, before: &[(String, Pixels)], case: &str) {
        assert!(!before.is_empty(), "{case}: messages are on screen");
        for (row, y) in before {
            let now = self.y(row);
            assert!(
                now.is_some_and(|now| (now - *y).abs() < px(0.01)),
                "{:?}, {case}: {row} was at {y:?} and is at {now:?}",
                self.surface
            );
        }
    }

    pub fn list(&mut self) -> gpui::Bounds<Pixels> {
        let name = match self.surface {
            Surface::Coordinator => "coordinator-thread",
            Surface::Inline | Surface::Popout => "agent-chat-transcript",
        };
        self.vcx
            .debug_bounds(name)
            .expect("the conversation is drawn")
    }

    pub fn scroll(&mut self, up: f32) {
        let position = self.list().center();
        self.vcx.update(|window, cx| {
            let wheel = ScrollEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.0), px(up))),
                ..Default::default()
            };
            window.dispatch_event(PlatformInput::Scroll(wheel), cx);
        });
        self.vcx.run_until_parked();
    }

    /// Scrolls up until `is_done`, without letting any page arrive.
    pub fn scroll_until(&mut self, what: &str, mut is_done: impl FnMut(&mut Self) -> bool) {
        for _ in 0..400 {
            if is_done(self) {
                return;
            }
            self.scroll(120.0);
        }
        panic!("{:?}: scrolling never shows {what}", self.surface);
    }

    pub fn scroll_to_oldest(&mut self) {
        let oldest = self.oldest();
        self.scroll_until("the oldest message", |s| s.has_row(oldest));
        for _ in 0..4 {
            self.scroll(400.0);
        }
    }

    pub fn click(&mut self, selector: &str) {
        let name = leak(selector.to_owned());
        let bounds = self.vcx.debug_bounds(name);
        let bounds = bounds.unwrap_or_else(|| panic!("{:?}: no {name}", self.surface));
        self.vcx.simulate_click(bounds.center(), Modifiers::none());
        self.vcx.run_until_parked();
    }

    /// What a click on "Jump to source" does.
    pub fn jump(&mut self, ordinal: u64) {
        self.jump_to(ordinal, 0);
    }

    /// The same for a quote that begins at `offset` of the message's text.
    pub fn jump_to(&mut self, ordinal: u64, offset: usize) {
        use akort_gpui::views::agent_chat::citations::TranscriptCitationUiState;
        let thread_id = self.thread_id().to_owned();
        let item = self.id_of(ordinal);
        self.vcx.update(|window, cx| {
            cx.default_global::<TranscriptCitationUiState>()
                .request_jump(&thread_id, &item, offset);
            window.refresh();
        });
        self.vcx.run_until_parked();
    }
}
