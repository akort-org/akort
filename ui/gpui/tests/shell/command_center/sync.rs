//! One source of truth: every surface agrees after an answer, a filter or a jump.

use std::sync::Arc;

use akort_client::shadow::atlas::{MISSION_LIVE, PROJECT_ATLAS, PROJECT_BEACON};
use akort_client::{StoreSnapshot, v1};
use akort_gpui::session::{CommandCenterView, DesktopSession, ManagementView, PanelTab};
use akort_gpui::views::needs_you::focused_request_id;
use akort_ui_session::command_center::{
    InboxFilter, page_needs_count, sidebar_needs_count, tab_needs_count, trigger_needs_count,
};
use gpui::{Context, TestAppContext, point, px};

use super::{Center, question, row_ref};

/// A question of thread `mission`.
pub(super) fn question_of(id: &str, mission: &str) -> v1::OwnerRequest {
    v1::OwnerRequest {
        source_mission_id: Some(mission.to_owned()),
        ..question(id)
    }
}

pub(super) fn put_request(next: &mut StoreSnapshot, request: v1::OwnerRequest) {
    let id = request.r#ref.as_ref().expect("a ref").id.clone();
    Arc::make_mut(&mut next.requests).insert(id, request);
}

pub(super) fn put_thread(next: &mut StoreSnapshot, id: &str, project: &str) {
    let mission = v1::Mission {
        r#ref: row_ref("missions", id),
        project_id: project.to_owned(),
        title: format!("Thread {id}"),
        ..Default::default()
    };
    Arc::make_mut(&mut next.missions).insert(id.to_owned(), mission);
}

/// Two questions of the open Atlas thread and two of a Beacon thread.
pub(super) fn put_two_projects(next: &mut StoreSnapshot) {
    put_thread(next, "beacon-thread", PROJECT_BEACON);
    for (id, mission) in [
        ("a1", MISSION_LIVE),
        ("a2", MISSION_LIVE),
        ("b1", "beacon-thread"),
        ("b2", "beacon-thread"),
    ] {
        put_request(next, question_of(id, mission));
    }
}

/// What trigger, sidebar, page and thread tab count.
fn counts(app: &Center) -> [usize; 4] {
    app.read(|s| {
        [
            trigger_needs_count(s),
            sidebar_needs_count(s),
            page_needs_count(s),
            tab_needs_count(s),
        ]
    })
}

impl Center {
    fn selected(&mut self) -> Option<String> {
        self.vcx.update(|window, cx| focused_request_id(window, cx))
    }

    /// The cards of the inbox that were painted, from top to bottom.
    pub(super) fn painted_cards(&mut self) -> Vec<String> {
        let ids: Vec<String> = self.read(|s| s.snapshot.requests.keys().cloned().collect());
        let mut cards = Vec::new();
        for id in ids {
            let selector = format!("inbox-card-{id}");
            if self.shows(&selector) {
                cards.push((self.bounds(&selector).top(), id));
            }
        }
        cards.sort_by(|a, b| a.0.partial_cmp(&b.0).expect("a number"));
        cards.into_iter().map(|(_, id)| id).collect()
    }

    pub(super) fn open_inbox_page(&mut self) {
        self.act(|s, cx| s.open_command_center(CommandCenterView::NeedsYou, cx));
    }

    fn open_tab(&mut self) {
        self.act(|s, cx| {
            s.open_management(None, cx);
            s.set_tab(PanelTab::NeedsYou, cx);
        });
    }
}

#[gpui::test]
fn an_answer_in_the_drawer_lowers_every_count_in_the_same_frame(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.seed_prompt("mine", v1::PromptSurface::Banner);
    app.set_active();
    app.open_drawer();
    let before = counts(&app);
    assert!(before.iter().all(|count| *count > 0), "{before:?}");
    app.click("cc-req-mine-primary");
    let session = app.session.clone();
    // Looks after each step of the host, so a surface that is late would be caught.
    let rt = app.read(|s| s.rt.clone());
    let mut steps = 0;
    while app.shows("cc-req-mine") {
        steps += 1;
        assert!(steps < 5_000, "the answer never arrived");
        let now = counts(&app);
        assert_eq!(now, before, "nothing falls while the row is still drawn");
        rt.block_on(tokio::task::yield_now());
        app.vcx.run_until_parked();
    }
    let lower = before.map(|count| count - 1);
    assert_eq!(counts(&app), lower);
    session.read_with(&app.vcx, |s, _| assert!(s.center.drawer_open));

    app.open_tab_from_drawer();
    assert!(!app.shows("inbox-card-mine"));
    app.open_inbox_page();
    assert!(!app.shows("inbox-card-mine"));
}

impl Center {
    fn open_tab_from_drawer(&mut self) {
        self.press("escape");
        self.open_tab();
    }
}

#[gpui::test]
fn the_last_answer_empties_trigger_and_drawer_in_one_frame(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_request(next, question_of("one", MISSION_LIVE)));
    app.open_drawer();
    assert!(app.shows("cc-trigger-needs") && app.shows("cc-req-one"));
    assert_eq!(counts(&app), [1; 4]);
    app.edit(|next| Arc::make_mut(&mut next.requests).clear());
    assert!(!app.shows("cc-trigger-needs") && !app.shows("cc-req-one"));
    assert_eq!(counts(&app), [0; 4]);
}

#[gpui::test]
fn review_without_a_thread_opens_the_page_with_the_request_highlighted(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| {
        put_two_projects(next);
        put_request(next, question("alone"));
    });
    app.open_page();
    app.click(&format!("home-filter-{PROJECT_ATLAS}"));
    assert!(!app.shows("home-review-alone"), "the filter hides it");
    app.press("escape");
    assert!(
        app.read(|s| s.visible_management().is_none()),
        "a thread is open"
    );

    app.act(|s, cx| s.open_request("alone", cx));
    app.read(|s| {
        assert_eq!(s.visible_management(), Some(ManagementView::Home));
        assert_eq!(s.center.project, None);
    });
    assert!(app.shows("inbox-card-alone"));
    assert_eq!(app.selected().as_deref(), Some("alone"));
}

#[gpui::test]
fn review_in_the_drawer_opens_the_page_for_a_request_without_a_thread(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_request(next, question("alone")));
    app.open_drawer();
    app.click("cc-req-alone-review");
    assert!(!app.drawer_open());
    assert!(app.shows("inbox-card-alone"));
    assert_eq!(app.selected().as_deref(), Some("alone"));
}

#[gpui::test]
fn the_keys_reach_only_the_requests_of_the_filtered_project(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| {
        put_two_projects(next);
        // Agents on a fallback route have cards too, below the requests.
        next.agents = Arc::default();
    });
    app.open_page();
    app.click(&format!("home-filter-{PROJECT_ATLAS}"));
    app.click("cc-seg-needs-you");
    assert_eq!(app.painted_cards(), ["a1", "a2"]);
    assert_eq!(app.read(page_needs_count), 2);
    assert_eq!(app.read(trigger_needs_count), 4);

    app.click_near_left("inbox-card-a1");
    let mut visited = vec![app.selected()];
    for key in ["j", "j", "j", "k", "k", "k"] {
        app.press(key);
        visited.push(app.selected());
    }
    let visited: Vec<_> = visited.iter().map(|id| id.as_deref()).collect();
    let (a1, a2) = (Some("a1"), Some("a2"));
    assert_eq!(visited, [a1, a2, a2, a2, a1, a1, a1]);

    app.press("1");
    app.press("ctrl-enter");
    let answering = |app: &Center, id: &str| app.read(|s| s.is_answering(id));
    assert!(answering(&app, "a1"));
    assert!(["a2", "b1", "b2"].iter().all(|id| !answering(&app, id)));
}

#[gpui::test]
fn the_tab_lists_one_thread_and_the_page_lists_both(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(put_two_projects);
    app.open_tab();
    assert_eq!(app.painted_cards(), ["a1", "a2"]);
    assert_eq!(app.read(tab_needs_count), 2);
    app.open_inbox_page();
    assert_eq!(app.painted_cards(), ["a1", "a2", "b1", "b2"]);
    assert_eq!(app.read(page_needs_count), 4);
}

#[gpui::test]
fn a_reveal_happens_once_over_two_frames(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(put_two_projects);
    app.act(|s, cx| s.open_request("b1", cx));
    assert_eq!(app.selected().as_deref(), Some("b1"));
    assert_eq!(app.read(|s| s.center.reveal_request.clone()), None);
    app.press("j");
    assert_eq!(app.selected().as_deref(), Some("b2"));
    app.act(|_, cx| cx.notify());
    app.act(|_, cx| cx.notify());
    assert_eq!(app.selected().as_deref(), Some("b2"), "not pulled back");
}

#[gpui::test]
fn a_reveal_survives_a_filter_that_is_cleared_late(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_request(next, question("alone")));
    app.act(|s, cx| {
        s.open_request("alone", cx);
        s.set_inbox_filter(InboxFilter::Ci, cx);
    });
    app.vcx.run_until_parked();
    assert_eq!(app.read(|s| s.center.inbox_filter), InboxFilter::All);
    assert!(app.shows("inbox-card-alone"));
    assert_eq!(app.selected().as_deref(), Some("alone"));
}

#[gpui::test]
fn a_jump_from_the_page_to_the_tab_keeps_its_selection(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(put_two_projects);
    app.open_page();
    app.click("home-review-a2");
    assert!(app.read(|s| s.visible_management().is_none()));
    assert_eq!(app.painted_cards(), ["a1", "a2"]);
    assert_eq!(app.selected().as_deref(), Some("a2"));
    app.act(|_, cx| cx.notify());
    assert_eq!(app.selected().as_deref(), Some("a2"));
}

#[gpui::test]
fn a_reveal_is_dropped_by_navigating_away_first(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(put_two_projects);
    // Both in one frame, so the page never draws the reveal.
    app.act(|s, cx| {
        s.open_request("b1", cx);
        s.open_management(Some(ManagementView::Docs), cx);
    });
    app.open_inbox_page();
    assert_eq!(app.painted_cards().len(), 4);
    assert_eq!(app.selected(), None, "an old jump chose a card");
    assert_eq!(app.read(|s| s.center.reveal_request.clone()), None);
}

#[gpui::test]
fn a_reveal_in_a_tab_is_dropped_when_the_tab_goes_before_it_is_drawn(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(put_two_projects);
    type Step = fn(&mut DesktopSession, &mut Context<DesktopSession>);
    // How the tab goes, and how the same tab is shown again.
    let ways: [(&str, Step, Step); 3] = [
        (
            "back to the tree",
            |s, cx| s.back_to_tree(cx),
            |s, cx| s.set_tab(PanelTab::NeedsYou, cx),
        ),
        (
            "panel closed",
            |s, cx| s.set_panel_collapsed(true, cx),
            |s, cx| s.set_panel_collapsed(false, cx),
        ),
        (
            "another thread",
            |s, cx| s.select_mission("beacon-thread".to_owned(), cx),
            |s, cx| s.select_mission(MISSION_LIVE.to_owned(), cx),
        ),
    ];
    for (how, leave, show) in ways {
        app.act(|s, cx| {
            s.open_request("a2", cx);
            leave(s, cx);
        });
        app.act(show);
        app.read(|s| assert_eq!(s.active_tab, PanelTab::NeedsYou, "{how}"));
        assert_eq!(app.painted_cards(), ["a1", "a2"], "{how}");
        assert_eq!(app.selected(), None, "{how}");
    }
}

#[gpui::test]
fn a_jump_between_two_open_inboxes_keeps_its_selection(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| {
        put_two_projects(next);
        put_request(next, question("alone"));
    });
    app.open_tab();
    app.act(|s, cx| s.open_request("alone", cx));
    assert!(app.read(|s| s.visible_management().is_some()));
    assert_eq!(app.selected().as_deref(), Some("alone"), "from tab to page");
    app.act(|s, cx| s.open_request("a2", cx));
    assert!(app.read(|s| s.visible_management().is_none()));
    assert_eq!(app.selected().as_deref(), Some("a2"), "from page to tab");
    app.act(|s, cx| s.open_request("b1", cx));
    assert_eq!(app.read(|s| s.active_mission_id.clone()), "beacon-thread");
    assert_eq!(app.selected().as_deref(), Some("b1"), "from tab to tab");
}

#[gpui::test]
fn closing_the_only_inbox_releases_its_choice(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(put_two_projects);
    for on_page in [true, false] {
        let open = |app: &mut Center| {
            if on_page {
                app.open_inbox_page();
            } else {
                app.open_tab();
            }
        };
        open(&mut app);
        app.click_near_left("inbox-card-a2");
        assert_eq!(app.selected().as_deref(), Some("a2"));
        app.act(|s, cx| s.open_management(Some(ManagementView::Docs), cx));
        open(&mut app);
        // An empty part of the toolbar gives the inbox the keyboard and chooses nothing.
        let filter = app.bounds("inbox-filter-All");
        app.click_at(filter.origin - point(px(20.0), px(-4.0)));
        assert_eq!(app.selected(), None, "page: {on_page}");
        app.press("ctrl-enter");
        assert!(!app.read(|s| s.is_answering("a2")), "page: {on_page}");
    }
}

#[gpui::test]
fn of_two_jumps_in_one_frame_the_last_one_wins(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| {
        put_two_projects(next);
        put_request(next, question("alone"));
    });
    for (first, last) in [("alone", "a2"), ("a2", "alone"), ("a2", "b1"), ("b1", "a1")] {
        app.act(|s, cx| {
            s.open_request(first, cx);
            s.open_request(last, cx);
        });
        assert_eq!(app.selected().as_deref(), Some(last), "after {first}");
        assert_eq!(app.read(|s| s.center.reveal_request.clone()), None);
    }
}

#[gpui::test]
fn stop_needs_two_clicks_and_no_shortcut_sends_it(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.set_active();
    app.open_drawer();
    let row = format!("cc-thread-{MISSION_LIVE}");
    let stop = format!("{row}-stop");
    let stops = |app: &Center| {
        app.read(|s| {
            let sent = s.store.snapshot();
            let methods = sent.pending.values().map(|command| command.method);
            methods
                .filter(|m| m.contains("stop_all") || m.contains("StopAll"))
                .count()
        })
    };
    app.scroll("cc-drawer-body", -200.0);
    for _ in 0..12 {
        app.press("j");
        assert_eq!(stops(&app), 0);
    }
    app.click_in_row(&row, &stop);
    assert_eq!(stops(&app), 0, "the first click only asks");
    app.press("ctrl-enter");
    assert_eq!(stops(&app), 0);
    app.click_in_row(&row, &stop);
    assert_eq!(stops(&app), 0, "the key took the question back");
    app.click_in_row(&row, &stop);
    assert_eq!(stops(&app), 1);
}
