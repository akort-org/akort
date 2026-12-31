//! Open tool rows in the Coordinator, an inline chat and a pop-out: what they show, load and measure.

mod host;

use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, ClientError, connect};
use akort_gpui::session::{DesktopSession, WindowKey, bootstrap_store};
use akort_gpui::v1::{self, transcript_item::Body};
use akort_gpui::views::popout::PopoutView;
use akort_gpui::{RootView, views::shortcuts};
use akort_ui_session::test_support::scale::{
    Scale, ScaleSession, coordinator_id, mission_id, row_id, summarize_threads, text_row,
};
use gpui::{
    Bounds, Entity, Modifiers, NoopTextSystem, Pixels, TestAppContext, TestDispatcher,
    VisualTestContext, px, size,
};
use parking_lot::Mutex;

use crate::screen::{SURFACES, Surface};
use host::{OutputClient, OutputHost, RecordingText};

/// Also the ID in `detail_ref`, as the daemon writes it.
const OUTPUT_ID: &str = "tool-output-0123456789abcdef0123456789abcdef";
const OUTPUT: &str = "first line\nsecond line\nthird line\nfourth line\nfifth line";
const INPUT: &str = "cargo check";
const REMOVED: &str = "this tool output was removed to save space";
/// The message above the call, the call, and the message below it.
const ROWS: usize = 3;
const CALL: usize = 1;
const BELOW: usize = 2;

struct Screen {
    app: TestAppContext,
    rt: Arc<tokio::runtime::Runtime>,
    session: Entity<DesktopSession>,
    host: Arc<OutputHost>,
    surface: Surface,
    /// The Coordinator is on screen beside an inline chat, so that one shows another thread.
    thread: usize,
    vcx: VisualTestContext,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Screen {
    fn open(surface: Surface) -> Self {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let text = Arc::new(RecordingText {
            inner: NoopTextSystem::new(),
            seen: seen.clone(),
        });
        let mut app =
            TestAppContext::build_with_text_system(TestDispatcher::new(0), Some("tool rows"), text);
        app.update(shortcuts::register_keybindings);
        let scale = Scale {
            visible_rows: ROWS,
            other_rows: ROWS,
            agents: 2,
            threads: 2,
            projects: 1,
        };
        let session = ScaleSession::open(scale, &mut app).session;
        let (rt, scope) = session.read_with(&app, |s, _| (s.rt.clone(), s.store.scope().clone()));
        let host = Arc::new(OutputHost::default());
        let store = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let client = OutputClient {
                inner: connected.client.clone(),
                host: host.clone(),
            };
            let store = AkortStore::new(Arc::new(client), scope);
            bootstrap_store(&store).await.expect("store bootstraps");
            store
        });
        session.update(&mut app, |session, _| session.store = store);

        let thread = usize::from(surface != Surface::Coordinator);
        let vcx = match surface {
            Surface::Coordinator | Surface::Inline => {
                let root = session.clone();
                let (_, vcx) = app.add_window_view(|window, cx| RootView::new(root, window, cx));
                vcx.clone()
            }
            Surface::Popout => {
                let key = WindowKey::agent(mission_id(thread), coordinator_id(thread));
                let session = session.clone();
                let (_, vcx) =
                    app.add_window_view(|window, cx| PopoutView::new(session, key, window, cx));
                vcx.clone()
            }
        };
        vcx.simulate_resize(size(px(1440.0), px(900.0)));
        let mut screen = Self {
            app,
            rt,
            session,
            host,
            surface,
            thread,
            vcx,
            seen,
        };
        if surface == Surface::Inline {
            screen.session.update(&mut screen.vcx, |session, cx| {
                assert!(session.open_agent_inline_by_id(&coordinator_id(thread), cx));
            });
        }
        screen.vcx.run_until_parked();
        screen
    }

    /// Puts the next revision of the call, always with the internal `detail_ref` of a live one.
    fn put_call(&mut self, revision: u64, outcome: v1::ToolOutcome, has_output: bool) {
        let mut item = text_row(self.thread, CALL, String::new());
        if let Some(id) = &mut item.r#ref {
            id.revision = revision;
        }
        item.body = Some(Body::Tool(v1::ToolSummary {
            tool_key: "shell".to_owned(),
            summary: INPUT.to_owned(),
            outcome: Some(outcome as i32),
            detail_ref: Some(v1::Ref {
                kind: "tool_call".to_owned(),
                id: OUTPUT_ID.to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
        }));
        item.attachments = has_output
            .then(|| v1::Attachment {
                id: OUTPUT_ID.to_owned(),
                media_type: "text/plain".to_owned(),
                byte_size: OUTPUT.len() as u64,
                sha256: "a".repeat(64),
                name: "output.txt".to_owned(),
                artifact: Some(v1::Ref {
                    kind: "artifact".to_owned(),
                    id: OUTPUT_ID.to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                ..Default::default()
            })
            .into_iter()
            .collect();
        let key = self.key();
        self.session.update(&mut self.vcx, |session, cx| {
            session.publish_edit_for_test(
                |snapshot| {
                    Arc::make_mut(&mut snapshot.transcript).insert(key, item);
                    summarize_threads(snapshot);
                },
                cx,
            );
        });
        self.vcx.run_until_parked();
    }

    fn plan(&self, answer: Result<&str, ClientError>) {
        let answer = answer.map(str::to_owned);
        self.host.answers.lock().push_back(answer);
    }

    fn key(&self) -> String {
        row_id(self.thread, CALL)
    }

    fn bounds(&mut self, selector: &str) -> Option<Bounds<Pixels>> {
        let selector: &'static str = Box::leak(selector.to_owned().into_boxed_str());
        self.vcx.debug_bounds(selector)
    }

    fn row(&mut self, ordinal: usize) -> Bounds<Pixels> {
        let kind = match self.surface {
            Surface::Coordinator => "conversation-row",
            Surface::Inline | Surface::Popout => "agent-chat-row",
        };
        let row = format!("{kind}-{}", row_id(self.thread, ordinal));
        let bounds = self.bounds(&row);
        bounds.unwrap_or_else(|| panic!("{:?}: no {row}", self.surface))
    }

    /// Allows for the rounding to whole pixels.
    fn assert_moved(&mut self, below: Bounds<Pixels>, by: Pixels, case: &str) {
        let moved = self.row(BELOW).top() - below.top();
        assert!(
            (moved - by).abs() < px(1.0),
            "{:?}, {case}: the message below moved by {moved:?} instead of {by:?}",
            self.surface
        );
    }

    fn has_note(&mut self, text: &str) -> bool {
        let note = format!("tool-note-{}:{text}", self.key());
        self.bounds(&note).is_some()
    }

    fn has_output(&mut self) -> bool {
        let output = format!("tool-output-{}", self.key());
        self.bounds(&output).is_some()
    }

    fn click(&mut self, selector: &str) {
        let bounds = self.bounds(selector);
        let bounds = bounds.unwrap_or_else(|| panic!("{:?}: no {selector}", self.surface));
        self.vcx.simulate_click(bounds.center(), Modifiers::none());
        self.vcx.run_until_parked();
    }

    fn toggle(&mut self) {
        let header = format!("tool-row-{}", self.key());
        self.click(&header);
    }

    /// Clicks a Copy button and returns what it copied.
    fn copy(&mut self, part: &str) -> Option<String> {
        let button = format!("copy-tool-{part}-{}:Copy", self.key());
        self.click(&button);
        let copied = self.vcx.read_from_clipboard();
        copied.and_then(|item| item.text())
    }

    fn pump(&mut self) {
        self.rt.block_on(async {
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
        });
        self.vcx.run_until_parked();
    }

    fn pump_until(&mut self, what: &str, mut is_done: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !is_done(self) {
            assert!(Instant::now() < deadline, "{:?}: no {what}", self.surface);
            self.pump();
        }
    }

    fn fetched(&self) -> Vec<String> {
        self.host.fetched.lock().clone()
    }

    /// Neither the internal reference nor a file chip was ever laid out.
    fn assert_nothing_internal_shown(&self) {
        let seen = self.seen.lock();
        assert!(seen.iter().any(|text| text.contains(INPUT)), "it records");
        for hidden in ["tool-output-", "tool_call", "output.txt"] {
            let shown = seen.iter().find(|text| text.contains(hidden));
            assert_eq!(shown, None, "{:?} shows {hidden}", self.surface);
        }
    }

    fn close(self) {
        self.session
            .read_with(&self.vcx, |session, _| session.store.clone())
            .close();
        self.app.quit();
    }
}

#[test]
fn a_row_opened_while_the_tool_runs_shows_the_result_that_arrives() {
    for surface in SURFACES {
        let mut screen = Screen::open(surface);
        screen.put_call(1, v1::ToolOutcome::Pending, false);
        let (closed, below) = (screen.row(CALL), screen.row(BELOW));
        screen.toggle();
        assert!(screen.has_note("Running"), "{surface:?}");
        let running = screen.row(CALL);
        assert!(running.size.height > closed.size.height, "{surface:?}");
        screen.assert_moved(below, running.size.height - closed.size.height, "opened");
        screen.pump();
        assert!(screen.fetched().is_empty(), "{surface:?}: nothing to load");

        screen.plan(Ok(OUTPUT));
        screen.put_call(2, v1::ToolOutcome::Succeeded, true);
        screen.pump_until("output", Screen::has_output);
        let ended = screen.row(CALL);
        assert_eq!(ended.top(), running.top(), "{surface:?}: it stays in place");
        assert!(ended.size.height > running.size.height, "{surface:?}");
        screen.assert_moved(
            below,
            ended.size.height - closed.size.height,
            "the output arrived",
        );
        assert_eq!(screen.copy("output").as_deref(), Some(OUTPUT));
        assert_eq!(screen.copy("input").as_deref(), Some(INPUT));

        screen.toggle();
        assert!(!screen.has_output(), "{surface:?}: closed");
        screen.assert_moved(below, px(0.0), "closed");
        screen.toggle();
        assert!(screen.has_output(), "{surface:?}: from the cache");
        screen.pump();
        assert_eq!(screen.fetched(), [OUTPUT_ID], "{surface:?}");
        screen.assert_nothing_internal_shown();
        screen.close();
    }
}

#[test]
fn a_call_without_an_attachment_says_so_and_loads_nothing() {
    for surface in SURFACES {
        let mut screen = Screen::open(surface);
        screen.put_call(1, v1::ToolOutcome::Pending, false);
        screen.toggle();
        let ends = [
            (v1::ToolOutcome::Succeeded, "No output available"),
            (v1::ToolOutcome::Failed, "No output available"),
            (v1::ToolOutcome::Ambiguous, "No result"),
        ];
        for (revision, (outcome, text)) in (2..).zip(ends) {
            screen.put_call(revision, outcome, false);
            assert!(screen.has_note(text), "{surface:?}: {text}");
            screen.pump();
        }
        assert!(screen.fetched().is_empty(), "{surface:?}");
        screen.assert_nothing_internal_shown();
        screen.close();
    }
}

#[test]
fn a_removed_output_is_final_and_any_other_failure_can_be_retried() {
    for surface in SURFACES {
        let retry = format!(
            "tool-output-retry-{}",
            row_id(usize::from(surface != Surface::Coordinator), CALL)
        );
        let mut screen = Screen::open(surface);
        screen.put_call(1, v1::ToolOutcome::Succeeded, true);
        screen.plan(Err(ClientError::NotFound(REMOVED.to_owned())));
        screen.toggle();
        screen.pump_until("removal", |s| s.has_note(REMOVED));
        assert!(screen.bounds(&retry).is_none(), "{surface:?}: no Retry");
        screen.assert_nothing_internal_shown();
        screen.close();

        let mut screen = Screen::open(surface);
        screen.put_call(1, v1::ToolOutcome::Failed, true);
        screen.plan(Err(ClientError::Transport("link down".to_owned())));
        screen.toggle();
        screen.pump_until("reason", |s| s.has_note("transport: link down"));
        screen.plan(Ok(OUTPUT));
        screen.click(&retry);
        screen.pump_until("output", Screen::has_output);
        assert!(screen.bounds(&retry).is_none(), "{surface:?}: it worked");
        assert_eq!(screen.fetched(), [OUTPUT_ID, OUTPUT_ID], "{surface:?}");
        screen.assert_nothing_internal_shown();
        screen.close();
    }
}
