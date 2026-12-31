//! What counts as seen, in the drawer and on the page.

mod banners;
mod cards;
mod toasts;

use std::sync::Arc;
use std::time::Duration;

use akort_client::{StoreSnapshot, v1};
use akort_gpui::session::{Failure, ManagementView};
use akort_gpui::theme;
use akort_ui_session::command_center::{EventKey, pulse};
use gpui::{Bounds, Pixels, Point, ScrollDelta, ScrollEvent, TestAppContext, point, px};

use super::sync::drawn::{Readable, text_width};
use super::{Center, row_ref};

/// 12 May 2026, long before any failure of this device.
pub(super) const BASE_S: i64 = 1_778_544_000;

pub(super) fn event_id(cursor: u64) -> String {
    format!("{cursor:020}-{cursor:032x}")
}

/// A row about a thread of its own, so that it folds with no other; later cursors are newer.
pub(super) fn event(cursor: u64, kind: v1::ActivityKind) -> v1::ActivityEvent {
    let severity = match kind {
        v1::ActivityKind::AgentFailed => v1::ActivitySeverity::Error,
        v1::ActivityKind::RouteRollover => v1::ActivitySeverity::Warning,
        _ => v1::ActivitySeverity::Success,
    };
    let at = chrono::DateTime::from_timestamp(BASE_S + cursor as i64, 0);
    v1::ActivityEvent {
        r#ref: row_ref("activity", &event_id(cursor)),
        kind: Some(kind as i32),
        severity: Some(severity as i32),
        occurred_at: Some(akort_proto::utc_to_timestamp(at.expect("a valid time"))),
        mission_id: Some(format!("journal-{cursor}")),
        mission_title: format!("Journal {cursor}"),
        count: 1,
        ..Default::default()
    }
}

pub(super) fn put_event(snapshot: &mut StoreSnapshot, row: v1::ActivityEvent) {
    let id = row.r#ref.as_ref().expect("a ref").id.clone();
    let feed = Arc::make_mut(&mut snapshot.activity);
    feed.rows.insert(id, row);
}

pub(super) fn put_events(
    snapshot: &mut StoreSnapshot,
    cursors: std::ops::Range<u64>,
    kind: v1::ActivityKind,
) {
    for cursor in cursors {
        put_event(snapshot, event(cursor, kind));
    }
}

pub(super) fn event_row(cursor: u64) -> String {
    format!("cc-event-host-{}", event_id(cursor))
}

impl Center {
    /// The quiet window, active as in use.
    pub(super) fn open_active(cx: &mut TestAppContext) -> Self {
        let mut app = Self::open_quiet(cx);
        app.set_active();
        app
    }

    pub(super) fn set_active(&mut self) {
        self.vcx.update(|window, _| window.activate_window());
        self.vcx.run_until_parked();
        assert!(self.vcx.update(|window, _| window.is_window_active()));
    }

    pub(super) fn open_page(&mut self) {
        self.act(|s, cx| s.open_management(Some(ManagementView::Home), cx));
        assert!(self.shows("cc-seg-overview"));
    }

    pub(super) fn pass(&mut self, millis: u64) {
        self.vcx
            .executor()
            .advance_clock(Duration::from_millis(millis));
        self.vcx.run_until_parked();
    }

    /// Turns the wheel over the middle of `area`; a negative `by` goes down the list.
    pub(super) fn scroll(&mut self, area: &str, by: f32) {
        let position = self.bounds(area).center();
        self.vcx.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(0.0), px(by))),
            ..Default::default()
        });
        self.vcx.run_until_parked();
    }

    /// Whether at least half of `row` was painted inside `area`.
    pub(super) fn is_painted_in(&mut self, row: &str, area: &str) -> bool {
        if !self.shows(row) {
            return false;
        }
        let (row, area) = (self.bounds(row), self.bounds(area));
        let shown = row.intersect(&area);
        let size = |b: Bounds<Pixels>| {
            f32::from(b.size.width).max(0.0) * f32::from(b.size.height).max(0.0)
        };
        size(row) > 0.0 && size(shown) * 2.0 >= size(row)
    }

    pub(super) fn is_read(&self, cursor: u64) -> bool {
        self.read(|s| s.center.marks.is_read(&event_id(cursor)))
    }

    pub(super) fn unread_failures(&self) -> usize {
        self.read(|s| pulse(s).unread_failures)
    }

    pub(super) fn fail(&mut self, title: &str) {
        let title = title.to_owned();
        self.act(|s, cx| s.report_failure(Failure::action(title, None), cx));
    }

    /// The toasts there are, each of which the last frame has to show.
    pub(super) fn toast_titles(&mut self) -> Vec<String> {
        let toasts: Vec<_> = self.read(|s| {
            let toasts = s.toasts.iter();
            toasts.map(|t| (t.id, t.title.to_string())).collect()
        });
        for (id, title) in &toasts {
            assert!(self.shows(&format!("toast-card-{id}")), "{title}");
        }
        toasts.into_iter().map(|(_, title)| title).collect()
    }

    /// The newest failure of this device: its row's selector and whether it is unread.
    pub(super) fn newest_log_row(&self) -> (String, bool) {
        self.read(|s| {
            let entry = s.center.log.iter().max_by_key(|entry| entry.id);
            let entry = entry.expect("a logged failure");
            (format!("cc-event-device-{}", entry.id), entry.unread)
        })
    }

    pub(super) fn click_near_left(&mut self, selector: &str) {
        let place: Point<Pixels> = self.bounds(selector).origin + point(px(6.0), px(6.0));
        self.click_at(place);
    }
}

#[gpui::test]
fn a_narrow_overview_marks_nothing_read_and_leaving_changes_nothing(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.resize(1200.0, 900.0);
    app.open_page();
    assert!(!app.shows("home-recent-column"), "no room for Recent");
    app.edit(|next| put_events(next, 1..2, v1::ActivityKind::AgentFailed));
    app.fail("Send failed");
    assert_eq!(app.toast_titles(), ["Send failed"]);
    assert_eq!(app.unread_failures(), 2);
    assert!(app.shows("cc-trigger-failures"));

    app.press("escape");
    assert!(app.read(|s| s.visible_management().is_none()));
    app.pass(1_000);
    assert_eq!(app.unread_failures(), 2);
    assert!(app.shows("cc-trigger-failures"));
}

#[gpui::test]
fn the_recent_column_of_a_wide_overview_marks_its_rows_read(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.resize(1900.0, 900.0);
    app.open_page();
    assert!(app.shows("home-recent-column"));
    app.edit(|next| put_events(next, 1..2, v1::ActivityKind::AgentFailed));
    assert!(app.is_painted_in(&event_row(1), "home-recent-column"));
    assert!(app.is_read(1));
}

#[gpui::test]
fn the_drawer_reads_the_failures_that_were_on_screen_and_names_the_rest(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_events(next, 1..26, v1::ActivityKind::AgentFailed));
    assert_eq!(app.unread_failures(), 25);
    app.open_drawer();
    let painted: Vec<u64> = (1..26)
        .filter(|cursor| app.is_painted_in(&event_row(*cursor), "cc-drawer-body"))
        .collect();
    assert!(!painted.is_empty() && painted.len() < 20, "{painted:?}");
    assert!(app.shows("cc-more-failures"));
    let hidden = (1..26).filter(|c| !app.shows(&event_row(*c))).count();
    assert_eq!(hidden, 5, "the list ends after 20 rows");

    app.press("escape");
    assert!(!app.drawer_open());
    let read: Vec<u64> = (1..26).filter(|cursor| app.is_read(*cursor)).collect();
    assert_eq!(read, painted);
    assert_eq!(app.unread_failures(), 25 - painted.len());
}

#[gpui::test]
fn a_failure_painted_under_a_dialog_stays_unread_until_it_closes(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.open_drawer();
    app.edit(|next| {
        let modal = super::prompt("modal", v1::PromptSurface::Modal);
        Arc::make_mut(&mut next.requests).insert("modal".to_owned(), modal);
    });
    assert!(app.shows("action-prompt-modal"));
    app.edit(|next| put_events(next, 1..2, v1::ActivityKind::AgentFailed));
    assert!(app.is_painted_in(&event_row(1), "cc-drawer-body"));
    assert!(!app.is_read(1));

    app.press("escape");
    assert!(!app.shows("action-prompt-modal") && app.drawer_open());
    assert!(app.is_read(1), "now it is in the open");
}

#[gpui::test]
fn a_failure_painted_in_an_inactive_window_stays_unread_until_it_is_active(
    cx: &mut TestAppContext,
) {
    let mut app = Center::open_active(cx);
    app.open_drawer();
    app.vcx.deactivate_window();
    app.edit(|next| put_events(next, 1..2, v1::ActivityKind::AgentFailed));
    assert!(app.is_painted_in(&event_row(1), "cc-drawer-body"));
    assert!(!app.is_read(1));
    app.set_active();
    assert!(app.is_read(1));
}

#[gpui::test]
fn clear_empties_recent_at_once_when_every_failure_was_seen(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_events(next, 1..4, v1::ActivityKind::AgentFailed));
    app.open_drawer();
    assert_eq!(app.unread_failures(), 0);
    assert!((1..4).all(|cursor| app.shows(&event_row(cursor))));
    app.click("cc-recent-clear");
    assert!((1..4).all(|cursor| !app.shows(&event_row(cursor))));
}

#[gpui::test]
fn clear_asks_once_more_while_a_failure_was_never_seen(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_events(next, 1..26, v1::ActivityKind::AgentFailed));
    app.open_drawer();
    let unseen = app.unread_failures();
    assert!(unseen > 0);
    app.click("cc-recent-clear");
    assert!(app.shows(&event_row(25)), "the first click only asks");
    assert_eq!(app.unread_failures(), unseen);
    app.click("cc-recent-clear");
    assert!(!app.shows(&event_row(25)));
    assert_eq!(app.unread_failures(), 0);
    let left = app.read(|s| {
        let ids = s.snapshot.activity.rows.keys();
        ids.filter(|id| !s.center.marks.is_dismissed(id)).count()
    });
    assert_eq!(left, 0, "also those beyond the list");
}

#[test]
fn the_drawer_names_the_rest_and_clear_asks_with_the_right_numbers() {
    let mut window = Readable::open("numbers of the drawer");
    window.app.edit(super::quiet);
    window
        .app
        .edit(|next| put_events(next, 1..26, v1::ActivityKind::AgentFailed));
    let texts = window.texts_of(Center::open_drawer);
    assert!(window.app.shows("cc-more-failures"));
    let rest = |text: &&String| text.ends_with("more unread failures");
    let rest: Vec<_> = texts.iter().filter(rest).collect();
    assert_eq!(rest, ["5 more unread failures"], "25 less the 20 listed");

    let button = |app: &mut Center| f32::from(app.bounds("cc-recent-clear").size.width);
    let padding = button(&mut window.app) - text_width("Clear", theme::size::CHROME_SMALL);
    let unseen = window.app.unread_failures();
    assert!(unseen > 5, "some of the 20 were below the fold");
    let question = format!("Clear 25, {unseen} unread failures?");
    let texts = window.texts_of(|app| app.click("cc-recent-clear"));
    assert!(texts.contains(&question), "{question}: {texts:?}");
    let asked = button(&mut window.app) - text_width(&question, theme::size::CHROME_SMALL);
    // The question has a border of one pixel on each side.
    assert!((asked - padding).abs() < 2.6, "{asked} and {padding}");
    window.close();
}

/// The keys the last painted frame reported.
pub(super) fn exposed_events(app: &Center) -> Vec<EventKey> {
    app.read(|s| s.center.exposed.events.iter().cloned().collect())
}
