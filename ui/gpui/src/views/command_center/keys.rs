//! The drawer's own view state, and what its keys do.

use gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, FocusHandle, IntoElement,
    KeyDownEvent, MouseDownEvent, MouseUpEvent, ParentElement, Pixels, ScrollHandle, Styled,
    Subscription, WeakEntity, Window, canvas, div, point, px,
};

use super::arming::{Armed, Arming, when_stop_expires};
use super::drawer::model::{RequestStep, RowKey, drawer_query};
use super::exposure::{ExposureReport, ExposureTracker};
use super::rows::EVENT_ROW_H;
use crate::views::overlays;
use akort_ui_kit::shortcuts::{DismissTarget, is_primary_mod};
use akort_ui_session::command_center::{
    Action, Jump, NeedsKey, NeedsScope, OngoingItem, OngoingKey, RecentItem, RequestPrimaryAction,
    ongoing, recent,
};
use akort_ui_session::session::{
    DesktopSession, RecentOnScreen, RecentSurface, SessionEvent, UnseenFailures,
};
use akort_ui_work::needs_you::{build_decision_answer, request_id};

#[cfg(test)]
mod tests;

pub(crate) const EVENT_GAP: f32 = 4.0;
/// From the top of one event to the top of the next.
pub(crate) const EVENT_STRIDE: f32 = EVENT_ROW_H + EVENT_GAP;

/// A row of the last frame and its place among the children of the scroll area.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DrawnRow {
    pub(crate) key: RowKey,
    pub(crate) child: usize,
}

/// View state of the drawer; what the rows show stays in the session.
pub(crate) struct CenterUi {
    session: WeakEntity<DesktopSession>,
    /// Focused while the drawer owns the keyboard.
    pub(crate) focus: FocusHandle,
    pub(crate) scroll: ScrollHandle,
    pub(crate) tracker: ExposureTracker,
    pub(crate) highlight: Option<RowKey>,
    pub(crate) hovered: Option<RowKey>,
    pub(crate) arming: Arming,
    drawn: Vec<DrawnRow>,
    was_open: bool,
    _follow: [Subscription; 2],
}

impl CenterUi {
    pub(crate) fn open(session: &Entity<DesktopSession>, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| Self {
            session: session.downgrade(),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            tracker: ExposureTracker::new(),
            highlight: None,
            hovered: None,
            arming: Arming::default(),
            drawn: Vec::new(),
            was_open: false,
            _follow: [
                cx.observe(session, |ui: &mut Self, session, cx| {
                    ui.follow(&session, cx)
                }),
                cx.subscribe(
                    session,
                    |ui: &mut Self, session, SessionEvent::StoreChanged, cx| {
                        ui.follow(&session, cx);
                    },
                ),
            ],
        })
    }

    /// Starts afresh when the drawer opens or closes, and disarms under a layer above it.
    fn follow(&mut self, session: &Entity<DesktopSession>, cx: &mut Context<Self>) {
        let (is_open, top) = {
            let session = session.read(cx);
            (session.center.drawer_open, session.top_overlay())
        };
        if self.was_open != is_open {
            self.was_open = is_open;
            self.highlight = None;
            self.hovered = None;
            self.drawn.clear();
            self.arming.disarm();
            self.scroll.set_offset(point(px(0.0), px(0.0)));
            if !is_open {
                self.tracker.clear();
                session.update(cx, |session, cx| {
                    session.clear_recent_on_screen(RecentSurface::Drawer, cx);
                });
            }
        } else if is_open && top != Some(DismissTarget::CommandCenterDrawer) {
            self.disarm(cx);
        }
    }

    /// Takes in the rows about to be drawn; what pointed at a row that has left points at nothing.
    pub(crate) fn set_drawn(&mut self, drawn: Vec<DrawnRow>, events: &[RecentItem]) {
        if let Some(RowKey::Event(key)) = &self.highlight
            && let Some(row) = events.iter().find(|item| item.keys.contains(key))
        {
            // A newer event folded into the row, which now goes by that one.
            self.highlight = row.keys.first().cloned().map(RowKey::Event);
        }
        let is_drawn = |key: &RowKey| drawn.iter().any(|row| row.key == *key);
        if self.highlight.as_ref().is_some_and(|key| !is_drawn(key)) {
            self.highlight = None;
        }
        let stop_left = match self.arming.shown() {
            Some(Armed::Stop(id)) => !is_drawn(&RowKey::Ongoing(OngoingKey::Thread(id.clone()))),
            _ => false,
        };
        if stop_left {
            self.arming.disarm();
        }
        self.drawn = drawn;
    }

    /// Returns whether Stop or Clear was waiting for its second click.
    pub(crate) fn disarm(&mut self, cx: &mut Context<Self>) -> bool {
        let was_armed = self.arming.disarm();
        if was_armed {
            cx.notify();
        }
        was_armed
    }

    /// Whether this click on Stop is the second one; the first only arms it.
    pub(crate) fn click_stop(&mut self, thread: &str, cx: &mut Context<Self>) -> bool {
        let confirmed = self.arming.confirms_stop(thread);
        if !confirmed {
            let click = self.arming.arm(Armed::Stop(thread.to_owned()));
            let ui = cx.weak_entity();
            when_stop_expires(click, cx, move |click, cx| {
                ui.update(cx, |ui, cx| {
                    if ui.arming.expire(click) {
                        cx.notify();
                    }
                })
                .ok();
            });
        }
        cx.notify();
        confirmed
    }

    pub(crate) fn ask_about(&mut self, unseen: UnseenFailures, cx: &mut Context<Self>) {
        self.arming.arm(Armed::Clear(unseen));
        cx.notify();
    }

    pub(crate) fn hover(&mut self, key: &RowKey, is_over: bool, cx: &mut Context<Self>) {
        let was_over = self.hovered.as_ref() == Some(key);
        if was_over != is_over {
            self.hovered = is_over.then(|| key.clone());
            cx.notify();
        }
    }

    fn place_of_highlight(&self) -> Option<usize> {
        let key = self.highlight.as_ref()?;
        self.drawn.iter().position(|row| row.key == *key)
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(at) = step_from(self.place_of_highlight(), by, self.drawn.len()) else {
            return;
        };
        let row = &self.drawn[at];
        self.highlight = Some(row.key.clone());
        // The heading above the first row comes into view with it.
        self.scroll
            .scroll_to_item(if at == 0 { 0 } else { row.child });
        cx.notify();
    }

    /// The highlighted row if at least half of it is inside the scroll area.
    fn highlight_on_screen(&self) -> Option<&RowKey> {
        let row = self.drawn.get(self.place_of_highlight()?)?;
        let laid_out = self.scroll.bounds_for_item(row.child)?;
        let bounds = laid_out + self.scroll.offset();
        is_half_inside(bounds, self.scroll.bounds()).then_some(&row.key)
    }

    /// Moves the highlight off an event about to go, to the next event or else the one before.
    fn step_off_event(&mut self) {
        let Some(at) = self.place_of_highlight() else {
            return;
        };
        let is_event = |row: &&DrawnRow| matches!(row.key, RowKey::Event(_));
        let after = self.drawn.get(at + 1).filter(is_event);
        let before = at.checked_sub(1).and_then(|at| self.drawn.get(at));
        let next = after.or_else(|| before.filter(is_event));
        self.highlight = next.map(|row| row.key.clone());
    }

    fn take_report(&mut self, report: ExposureReport, cx: &mut Context<Self>) {
        let list = on_screen(&report);
        self.session
            .update(cx, |session, cx| {
                session.set_recent_on_screen(list);
                session.note_exposed(report.exposed, cx);
            })
            .ok();
    }
}

fn on_screen(report: &ExposureReport) -> RecentOnScreen {
    let first = report.first_event;
    RecentOnScreen {
        surface: RecentSurface::Drawer,
        query: drawer_query(),
        first_row_top: first.map(|event| px(event.top)),
        row_height: px(EVENT_ROW_H),
        row_stride: px(EVENT_STRIDE),
        row_width: px(first.map_or(0.0, |event| event.width)),
        visible_width: px(first.map_or(0.0, |event| event.visible_width)),
        visible: report
            .visible_range
            .map(|range| (px(range.top), px(range.bottom))),
        window_active: report.window_active,
        covered: report.covered,
    }
}

/// Reports the drawn rows and watches every click of the window. Place it in the uncached root after the drawer.
pub(crate) fn reporter(ui: &Entity<CenterUi>, covered: bool, cx: &App) -> AnyElement {
    let owner = ui.downgrade();
    let rows = ui.read(cx).tracker.reporter(covered, move |report, _, cx| {
        owner.update(cx, |ui, cx| ui.take_report(report, cx)).ok();
    });
    div()
        .absolute()
        .size(px(0.0))
        .child(rows)
        .child(press_watch(ui.downgrade()))
        .into_any_element()
}

/// Listens on the window itself, because an element under a toast or dialog hears no click on it.
fn press_watch(ui: WeakEntity<CenterUi>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let pressed = ui.clone();
            window.on_mouse_event(move |_: &MouseDownEvent, phase, _, cx| {
                if phase.capture() {
                    pressed.update(cx, |ui, _| ui.arming.press()).ok();
                }
            });
            window.on_mouse_event(move |_: &MouseUpEvent, phase, window, cx| {
                if phase.capture() {
                    let ui = ui.clone();
                    // The click itself is handled after the capture phase.
                    window.defer(cx, move |_, cx| {
                        ui.update(cx, |ui, cx| {
                            if ui.arming.release() {
                                cx.notify();
                            }
                        })
                        .ok();
                    });
                }
            });
        },
    )
    .absolute()
    .size(px(0.0))
}

fn is_half_inside(row: Bounds<Pixels>, area: Bounds<Pixels>) -> bool {
    let shown = row.bottom().min(area.bottom()) - row.top().max(area.top());
    row.size.height > Pixels::ZERO && shown * 2.0 >= row.size.height
}

/// The place `by` rows away, held at both ends; the first step lands on the first row, or the last when going up.
fn step_from(at: Option<usize>, by: isize, count: usize) -> Option<usize> {
    let last = count.checked_sub(1)?;
    Some(match at {
        Some(at) => at.saturating_add_signed(by).min(last),
        None if by < 0 => last,
        None => 0,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Step(isize),
    Open,
    RunPrimary,
    Dismiss,
}

fn command_of(event: &KeyDownEvent) -> Option<Command> {
    let ks = &event.keystroke;
    let mods = &ks.modifiers;
    if ks.key == "enter" && is_primary_mod(mods) && !mods.shift && !mods.alt {
        return Some(Command::RunPrimary);
    }
    if mods.modified() {
        return None;
    }
    match ks.key.as_str() {
        "j" | "down" => Some(Command::Step(1)),
        "k" | "up" => Some(Command::Step(-1)),
        "enter" => Some(Command::Open),
        "delete" => Some(Command::Dismiss),
        _ => None,
    }
}

pub(crate) fn handle_key(
    ui: &Entity<CenterUi>,
    session: &mut DesktopSession,
    event: &KeyDownEvent,
    window: &Window,
    cx: &mut Context<DesktopSession>,
) {
    let window_id = window.window_handle().window_id();
    if session.top_overlay() != Some(DismissTarget::CommandCenterDrawer)
        || overlays::is_lightbox_open_for_window(Some(window_id), true, cx)
    {
        return;
    }
    let Some(command) = command_of(event) else {
        return;
    };
    cx.stop_propagation();
    if let Command::Step(by) = command {
        return ui.update(cx, |ui, cx| ui.step(by, cx));
    }
    // A key held down must not open or answer one row after another.
    if event.is_held {
        return;
    }
    match command {
        Command::Step(_) => {}
        Command::Open => {
            if let Some(key) = ui.read(cx).highlight.clone() {
                open_row(session, &key, cx);
            }
        }
        Command::RunPrimary => {
            if let Some(key) = ui.read(cx).highlight_on_screen().cloned() {
                run_primary(session, &key, cx);
            }
        }
        Command::Dismiss => {
            if let Some(key @ RowKey::Event(_)) = ui.read(cx).highlight.clone()
                && let Some(item) = event_of(session, &key)
            {
                ui.update(cx, |ui, cx| {
                    ui.step_off_event();
                    cx.notify();
                });
                session.dismiss_event(&item.keys, cx);
            }
        }
    }
}

fn ongoing_of(session: &DesktopSession, key: &OngoingKey) -> Option<OngoingItem> {
    let mut items = ongoing::items(session, None).into_iter();
    items.find(|item| item.key == *key)
}

fn event_of(session: &DesktopSession, key: &RowKey) -> Option<RecentItem> {
    let RowKey::Event(key) = key else {
        return None;
    };
    let mut items = recent::items(session, &drawer_query()).into_iter();
    items.find(|item| item.keys.contains(key))
}

pub(crate) fn open_row(
    session: &mut DesktopSession,
    key: &RowKey,
    cx: &mut Context<DesktopSession>,
) {
    let jump = match key {
        RowKey::Need(NeedsKey::Request(id)) => return session.open_request(id, cx),
        RowKey::Need(NeedsKey::Recovery(id)) => Some(Jump::Recovery(id.clone())),
        RowKey::Ongoing(key) => ongoing_of(session, key).map(|item| item.jump),
        RowKey::Event(_) => event_of(session, key).and_then(|item| item.jump),
    };
    if let Some(jump) = jump {
        session.jump(jump, cx);
    }
}

/// Runs what the first button of a row does, unless that could end or stop something.
fn run_primary(session: &mut DesktopSession, key: &RowKey, cx: &mut Context<DesktopSession>) {
    let action = match key {
        RowKey::Need(key) => return run_need(session, key, cx),
        RowKey::Ongoing(key) => {
            ongoing_of(session, key).and_then(|item| item.actions.into_iter().next())
        }
        RowKey::Event(_) => event_of(session, key).and_then(|item| item.action),
    };
    if let Some(action) = action.filter(is_safe) {
        session.run_action(action, cx);
    }
}

fn is_safe(action: &Action) -> bool {
    match action {
        Action::Stop(_) | Action::CancelImport(_) | Action::CancelUpdate => false,
        Action::RetryImport(_)
        | Action::StageUpdate(_)
        | Action::OpenUpdates
        | Action::Pause(_)
        | Action::Resume(_)
        | Action::ResumeRecovery(_)
        | Action::RunSchedule(_) => true,
    }
}

/// The first button of a request or of paused leads, for the mouse and the keyboard.
pub(crate) fn run_need(
    session: &mut DesktopSession,
    key: &NeedsKey,
    cx: &mut Context<DesktopSession>,
) {
    let id = match key {
        NeedsKey::Recovery(id) => {
            return session.run_action(Action::ResumeRecovery(id.clone()), cx);
        }
        NeedsKey::Request(id) => id,
    };
    let step = {
        let open = session.requests_in(&NeedsScope::All);
        let request = open.into_iter().find(|request| request_id(request) == *id);
        request.map(|request| RequestStep::of(session, id, request))
    };
    match step {
        Some(RequestStep::CheckAgain) => session.check_answer_again(id, cx),
        Some(RequestStep::SendAgain) => session.send_answer_again(id, cx),
        Some(RequestStep::Answer(RequestPrimaryAction::ActionPrompt(action))) => {
            session.execute_action_prompt_action(id, &action, cx);
        }
        Some(RequestStep::Answer(RequestPrimaryAction::DecisionOption { option_key, .. })) => {
            let environment = session.snapshot.environment_id.clone();
            if let Some(answer) = build_decision_answer(&option_key, "", &environment) {
                session.answer_request(id, answer, cx);
            }
        }
        Some(RequestStep::Sending | RequestStep::Review) | None => {}
    }
}
