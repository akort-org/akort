//! The Command Center in a real window: its trigger, its drawer and its page.

mod drawer;
mod exposure;
mod keys;
mod page;
mod recovery;
mod stop;
mod stop_fence;
mod sync;
mod toasts;
mod trigger;

use std::sync::Arc;

use akort_client::shadow::atlas::AGENT_CLIENT;
use akort_client::{ScenarioInput, ShadowControls, StoreSnapshot, v1};
use akort_gpui::session::DesktopSession;
use akort_gpui::views::coordinator::coordinator_composer_focus_handle;
use akort_ui_session::test_support::wait_until;
use gpui::{
    Bounds, Context, Entity, FocusHandle, Modifiers, Pixels, Point, TestAppContext,
    VisualTestContext, px, size,
};

use crate::home_support::{leak, open_home};

/// The main window over the open Atlas thread, without motion, and with the focus in its composer.
struct Center {
    session: Entity<DesktopSession>,
    vcx: VisualTestContext,
}

impl Center {
    fn open(cx: &mut TestAppContext) -> Self {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (session, vcx) = open_home(cx, true, |_| {});
        let mut app = Self { session, vcx };
        // Rows count as seen only in an active window.
        app.vcx.update(|window, _| window.activate_window());
        app.resize(1512.0, 960.0);
        app.act(|s, cx| s.open_management(None, cx));
        app.wait(|s| s.snapshot.activity.loads > 0);
        app.focus_composer();
        app
    }

    /// The same window with nothing to answer, nothing running and no event; `edit` adds to that.
    fn open_quiet(cx: &mut TestAppContext) -> Self {
        let mut app = Self::open(cx);
        app.edit(quiet);
        app
    }

    fn read<T>(&self, read: impl FnOnce(&DesktopSession) -> T) -> T {
        self.session.read_with(&self.vcx, |s, _| read(s))
    }

    fn act(&mut self, act: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>)) {
        self.session.update(&mut self.vcx, act);
        self.vcx.run_until_parked();
    }

    /// Changes what the window shows. The store is no longer followed, so nothing overwrites it.
    fn edit(&mut self, edit: impl FnOnce(&mut StoreSnapshot)) {
        self.act(|s, cx| {
            s.detach_store_feed();
            s.publish_edit_for_test(edit, cx);
        });
    }

    /// Lets the shadow host work until `done` holds.
    fn wait(&mut self, done: impl Fn(&DesktopSession) -> bool) {
        let rt = self.read(|s| s.rt.clone());
        wait_until(&mut self.vcx, &rt, &self.session, done);
        self.vcx.run_until_parked();
    }

    fn shadow(&self) -> ShadowControls {
        self.read(|s| s.shadow.clone().expect("shadow controls"))
    }

    fn inject(&mut self, input: ScenarioInput) {
        let injected = self.shadow().inject(input);
        let rt = self.read(|s| s.rt.clone());
        rt.block_on(injected).expect("the scenario is valid");
    }

    /// Work handed to the host that has not ended; the host works only in `wait` and `inject`.
    fn pending(&self) -> usize {
        self.read(|s| s.rt.metrics().num_alive_tasks())
    }

    /// Adds an open prompt of the open thread, whose only button answers it.
    fn seed_prompt(&mut self, id: &str, surface: v1::PromptSurface) {
        self.seed_request(prompt(id, surface));
    }

    fn seed_request(&mut self, request: v1::OwnerRequest) {
        let id = request.r#ref.as_ref().expect("an id").id.clone();
        self.inject(ScenarioInput::SeedActionPrompt(Box::new(request)));
        self.wait(move |s| s.snapshot.requests.contains_key(&id));
    }

    /// Writes journal rows on the host and waits for the last one; returns their ids.
    fn record(&mut self, rows: impl IntoIterator<Item = v1::ActivityEvent>) -> Vec<String> {
        let shadow = self.shadow();
        let rows = rows.into_iter();
        let ids: Vec<String> = rows.map(|row| shadow.record_activity(row)).collect();
        let last = ids.last().expect("at least one row").clone();
        self.wait(move |s| s.snapshot.activity.rows.contains_key(&last));
        ids
    }

    fn resize(&mut self, width: f32, height: f32) {
        self.vcx.simulate_resize(size(px(width), px(height)));
        self.vcx.run_until_parked();
    }

    fn press(&mut self, keys: &str) {
        self.vcx.simulate_keystrokes(keys);
        self.vcx.run_until_parked();
    }

    fn type_text(&mut self, text: &str) {
        self.vcx.simulate_input(text);
        self.vcx.run_until_parked();
    }

    fn shows(&mut self, selector: &str) -> bool {
        self.vcx.debug_bounds(leak(selector.to_owned())).is_some()
    }

    fn bounds(&mut self, selector: &str) -> Bounds<Pixels> {
        let bounds = self.vcx.debug_bounds(leak(selector.to_owned()));
        bounds.unwrap_or_else(|| panic!("{selector} is drawn"))
    }

    fn click_at(&mut self, place: Point<Pixels>) {
        self.vcx.simulate_click(place, Modifiers::default());
        self.vcx.run_until_parked();
    }

    fn click(&mut self, selector: &str) {
        let place = self.bounds(selector).center();
        self.click_at(place);
    }

    /// Clicks a button that its row shows only under the pointer.
    fn click_in_row(&mut self, row: &str, button: &str) {
        self.hover(row);
        self.click(button);
    }

    fn hover(&mut self, selector: &str) {
        let place = self.bounds(selector).center();
        self.vcx
            .simulate_mouse_move(place, None, Modifiers::default());
        self.vcx.run_until_parked();
    }

    /// Opens the drawer with its shortcut.
    fn open_drawer(&mut self) {
        assert!(!self.drawer_open());
        self.press("ctrl-shift-a");
        assert!(self.drawer_open() && self.shows("cc-drawer"));
    }

    fn drawer_open(&self) -> bool {
        self.read(|s| s.center.drawer_open)
    }

    fn focused(&mut self) -> Option<FocusHandle> {
        self.vcx.update(|window, cx| window.focused(cx))
    }

    fn focus_composer(&mut self) {
        self.vcx.update(|window, cx| {
            coordinator_composer_focus_handle(cx).focus(window, cx);
        });
        self.vcx.run_until_parked();
        assert!(self.composer_has_focus());
    }

    fn composer_has_focus(&mut self) -> bool {
        self.vcx
            .update(|window, cx| coordinator_composer_focus_handle(cx).is_focused(window))
    }

    fn draft(&self) -> String {
        self.read(|s| s.composer_draft.clone())
    }
}

fn quiet(snapshot: &mut StoreSnapshot) {
    snapshot.requests = Arc::default();
    snapshot.recovery_batches = Arc::default();
    snapshot.update_status = None;
    Arc::make_mut(&mut snapshot.activity).rows.clear();
    for mission in Arc::make_mut(&mut snapshot.missions).values_mut() {
        mission.counts = None;
        mission.pause_phase = None;
    }
}

fn row_ref(kind: &str, id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision: 1,
        ..Default::default()
    })
}

fn prompt(id: &str, surface: v1::PromptSurface) -> v1::OwnerRequest {
    let action = v1::PromptAction {
        action_id: "retry".to_owned(),
        label: "Retry".to_owned(),
        style: Some(v1::PromptActionStyle::Primary as i32),
        keeps_open: false,
        behavior: Some(v1::prompt_action::Behavior::Resolve(true)),
    };
    let body = v1::ActionPromptBody {
        dedup_key: format!("test.{id}"),
        category: "test.prompt".to_owned(),
        severity: Some(v1::PromptSeverity::ActionRequired as i32),
        surface: Some(surface as i32),
        title: format!("Prompt {id}"),
        body: "Something needs an answer.".to_owned(),
        details: Vec::new(),
        actions: vec![action],
    };
    v1::OwnerRequest {
        r#ref: row_ref("owner_request", id),
        source_id: AGENT_CLIENT.to_owned(),
        body: Some(v1::owner_request::Body::ActionPrompt(body)),
        ..Default::default()
    }
}

/// A question without a thread, with one recommended answer.
fn question(id: &str) -> v1::OwnerRequest {
    let decision = v1::DecisionBody {
        question: format!("Question {id}?"),
        options: vec![v1::DecisionOption {
            option_key: "yes".to_owned(),
            label: "Yes".to_owned(),
            recommended: true,
        }],
    };
    v1::OwnerRequest {
        r#ref: row_ref("owner_request", id),
        body: Some(v1::owner_request::Body::Decision(decision)),
        ..Default::default()
    }
}

fn put_questions(snapshot: &mut StoreSnapshot, count: usize) {
    let requests = Arc::make_mut(&mut snapshot.requests);
    requests.extend((0..count).map(|n| {
        let id = format!("question-{n:02}");
        (id.clone(), question(&id))
    }));
}

fn put_running_threads(snapshot: &mut StoreSnapshot, count: usize) {
    let missions = Arc::make_mut(&mut snapshot.missions);
    missions.extend((0..count).map(|n| {
        let id = format!("running-{n:02}");
        let counts = v1::AgentCounts {
            running: 1,
            ..Default::default()
        };
        let mission = v1::Mission {
            r#ref: row_ref("missions", &id),
            title: format!("Running {n:02}"),
            counts: Some(counts),
            ..Default::default()
        };
        (id, mission)
    }));
}

/// A failure on the host. It names no thread, so it never folds with others.
fn failure(name: &str) -> v1::ActivityEvent {
    v1::ActivityEvent {
        kind: Some(v1::ActivityKind::AgentFailed as i32),
        severity: Some(v1::ActivitySeverity::Error as i32),
        audience: Some(v1::ActivityAudience::HostReaders as i32),
        agent_title: name.to_owned(),
        subject: row_ref("turns", name),
        subject_title: name.to_owned(),
        ..Default::default()
    }
}

/// Adds unread failures of the host, the first one the oldest.
fn put_failures(snapshot: &mut StoreSnapshot, count: usize) {
    let rows = &mut Arc::make_mut(&mut snapshot.activity).rows;
    rows.extend((1..=count).map(|n| {
        let mut row = failure(&format!("Failure {n:02}"));
        let id = format!("{n:020}-{n:032x}");
        row.r#ref = row_ref("activity", &id);
        (id, row)
    }));
}
