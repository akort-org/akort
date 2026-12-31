//! An answer as every surface draws it, and which option the host was sent.

use akort_client::shadow::atlas::{
    MISSION_LIVE, MISSION_USAGE, PROJECT_ATLAS, REQUEST_REFRESH, REQUEST_SNAPSHOTS,
};
use akort_client::v1;
use akort_client::v1::request_answer::Answer;
use akort_gpui::session::{ManagementView, PanelTab};
use akort_ui_session::command_center::NeedsScope;
use gpui::{Bounds, Pixels, TestAppContext, point, px};

use super::super::{Center, prompt};
use super::drawn::{Badges, Readable, Spot};

/// The icon and gap of the trigger's segment.
const TRIGGER_EXTRA: f32 = 17.0;

fn spot(app: &mut Center, selector: &str) -> Spot {
    let area = app.bounds(selector);
    Spot { area, extra: 0.0 }
}

fn trigger(app: &mut Center) -> Spot {
    let mut spot = spot(app, "cc-trigger");
    // It grows to the left.
    spot.area = spot.area.dilate(px(24.0));
    spot.extra = TRIGGER_EXTRA;
    spot
}

/// The heading of Needs you on Overview, between the composer and the first card.
fn overview_heading(app: &mut Center) -> Spot {
    let composer = app.bounds("home-composer-field");
    let rail = app.bounds("rail-needs-you");
    let card = app.bounds(&format!("home-review-{REQUEST_REFRESH}"));
    let from = point(rail.right() + px(8.0), composer.bottom());
    Spot {
        area: Bounds::from_corners(from, point(rail.right() + px(400.0), card.top())),
        extra: 0.0,
    }
}

fn numbers(spots: &[Spot], frame: &Badges) -> Vec<usize> {
    spots.iter().map(|spot| spot.number(frame)).collect()
}

/// In no frame does one surface show the old number and another the new one.
fn assert_falls_at_once(spots: &[Spot], frames: &[Badges], before: usize) {
    let shown: Vec<_> = frames.iter().map(|frame| numbers(spots, frame)).collect();
    let (old, new) = (vec![before; spots.len()], vec![before - 1; spots.len()]);
    let turn = shown.iter().position(|numbers| *numbers == new);
    let turn = turn.unwrap_or_else(|| panic!("never all at {}: {shown:?}", before - 1));
    assert!(turn > 0, "it started with the old number: {shown:?}");
    assert!(shown[..turn].iter().all(|n| *n == old), "{shown:?}");
    assert!(shown[turn..].iter().all(|n| *n == new), "{shown:?}");
}

fn is_answered(app: &Center, id: &str) -> bool {
    app.read(|s| {
        let request = s.snapshot.requests.get(id);
        request.is_none_or(|request| request.resolution.is_some())
    })
}

fn answer_and_wait(app: &mut Center, button: &str, id: &'static str) {
    app.click(button);
    app.wait(move |s| {
        let request = s.snapshot.requests.get(id);
        request.is_none_or(|request| request.resolution.is_some())
    });
}

/// The option the host has recorded for `id`.
fn sent_option(app: &mut Center, id: &'static str) -> Option<String> {
    app.wait(move |s| {
        let snapshot = s.store.snapshot();
        let request = snapshot.requests.get(id);
        request.is_none_or(|request| request.resolution.is_some())
    });
    let snapshot = app.read(|s| s.store.snapshot());
    let resolution = snapshot.requests[id].resolution.clone()?;
    match resolution.answer?.answer? {
        Answer::OptionKey(key) => Some(key),
        _ => None,
    }
}

#[test]
fn an_answer_in_the_drawer_lowers_trigger_sidebar_tab_and_drawer_in_one_frame() {
    let mut window = Readable::open("answer in the drawer");
    window.app.seed_prompt("mine", v1::PromptSurface::Banner);
    window.app.open_drawer();
    let app = &mut window.app;
    let tab = format!("tab-{}", PanelTab::NeedsYou.label());
    let spots = [
        trigger(app),
        spot(app, "rail-needs-you"),
        spot(app, &tab),
        spot(app, "cc-needs-header"),
    ];
    let frames = window.frames_of(|app| answer_and_wait(app, "cc-req-mine-primary", "mine"));
    assert!(is_answered(&window.app, "mine") && window.app.drawer_open());
    assert_falls_at_once(&spots, &frames, 3);
    window.close();
}

#[test]
fn an_answer_on_the_page_lowers_trigger_sidebar_segment_and_overview_in_one_frame() {
    let mut window = Readable::open("answer on the page");
    window.app.seed_prompt("mine", v1::PromptSurface::Banner);
    window.app.open_page();
    let app = &mut window.app;
    let spots = [
        trigger(app),
        spot(app, "rail-needs-you"),
        spot(app, "cc-seg-needs-you"),
        overview_heading(app),
    ];
    let frames = window.frames_of(|app| answer_and_wait(app, "home-answer-mine", "mine"));
    assert!(is_answered(&window.app, "mine"));
    assert_eq!(
        window.app.read(|s| s.visible_management()),
        Some(ManagementView::Home)
    );
    assert_falls_at_once(&spots, &frames, 3);
    window.close();
}

#[test]
fn the_last_answer_of_the_host_empties_every_surface_in_one_frame() {
    let mut window = Readable::open("the last answer");
    let app = &mut window.app;
    app.seed_prompt("mine", v1::PromptSurface::Banner);
    app.act(|s, cx| {
        let answer = |answer| v1::RequestAnswer {
            answer: Some(answer),
        };
        s.answer_request(
            REQUEST_REFRESH,
            answer(Answer::OptionKey("every-5s".to_owned())),
            cx,
        );
        let once = Answer::Approval(v1::ApprovalDecision::AllowOnce as i32);
        s.answer_request(REQUEST_SNAPSHOTS, answer(once), cx);
    });
    app.wait(|s| s.snapshot.open_requests().len() == 1);
    app.open_drawer();
    let tab = format!("tab-{}", PanelTab::NeedsYou.label());
    let spots = [
        trigger(app),
        spot(app, "rail-needs-you"),
        spot(app, &tab),
        spot(app, "cc-needs-header"),
    ];
    let frames = window.frames_of(|app| answer_and_wait(app, "cc-req-mine-primary", "mine"));
    assert_falls_at_once(&spots, &frames, 1);
    assert!(!window.app.shows("cc-trigger-needs") && !window.app.shows("cc-req-mine"));
    window.close();
}

/// Ids of the open requests in `scope`, in their order.
fn open_in(app: &Center, scope: &NeedsScope) -> Vec<String> {
    app.read(|s| {
        let requests = s.requests_in(scope).into_iter();
        requests
            .map(|request| request.r#ref.as_ref().expect("a ref").id.clone())
            .collect()
    })
}

#[gpui::test]
fn a_digit_picks_the_option_of_the_chosen_request_in_the_filtered_list(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    // A blocking request of Beacon, older than both of Atlas.
    app.seed_request(v1::OwnerRequest {
        source_id: String::new(),
        source_mission_id: Some(MISSION_USAGE.to_owned()),
        blocking: true,
        created_at: Some(Default::default()),
        ..prompt("beacon", v1::PromptSurface::Banner)
    });
    app.open_page();
    app.click(&format!("home-filter-{PROJECT_ATLAS}"));
    app.click("cc-seg-needs-you");
    let all = open_in(&app, &NeedsScope::All);
    assert_eq!(all, ["beacon", REQUEST_REFRESH, REQUEST_SNAPSHOTS]);
    let filtered = app.read(|s| s.needs_scope());
    assert_eq!(filtered, NeedsScope::Project(PROJECT_ATLAS.to_owned()));
    assert_eq!(app.painted_cards(), [REQUEST_REFRESH, REQUEST_SNAPSHOTS]);

    let question = app.read(|s| s.snapshot.requests[REQUEST_REFRESH].clone());
    let Some(v1::owner_request::Body::Decision(decision)) = question.body else {
        panic!("a decision");
    };
    let second = &decision.options[1];
    assert!(!second.recommended && second.option_key == "every-15s");
    app.click_near_left(&format!("inbox-card-{REQUEST_REFRESH}"));
    app.press("2");
    assert_eq!(
        app.shadow().dispatch_count("answer_request"),
        0,
        "only picked"
    );
    assert!(
        !app.read(|s| s.is_answering(REQUEST_REFRESH)),
        "and nothing waits for the host"
    );
    app.press("ctrl-enter");
    let sent = sent_option(&mut app, REQUEST_REFRESH);
    assert_eq!(sent.as_deref(), Some("every-15s"));
    assert_eq!(app.shadow().dispatch_count("answer_request"), 1);
    let snapshot = app.read(|s| s.store.snapshot());
    for id in ["beacon", REQUEST_SNAPSHOTS] {
        assert_eq!(snapshot.requests[id].resolution, None, "{id}");
    }
}

fn width(app: &mut Center, selector: &str) -> Pixels {
    app.bounds(selector).size.width
}

#[gpui::test]
fn a_changed_recommendation_is_drawn_and_sent_before_the_snapshot_has_it(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    let now = app.read(|s| s.snapshot.requests[REQUEST_REFRESH].clone());
    let recommend = |request: &v1::OwnerRequest, option: &str, revision| {
        let mut request = request.clone();
        request.r#ref.as_mut().expect("a ref").revision = revision;
        if let Some(v1::owner_request::Body::Decision(decision)) = &mut request.body {
            for known in &mut decision.options {
                known.recommended = known.option_key == option;
            }
        }
        request
    };
    // The snapshot has an older version, which recommends the other option.
    let old = recommend(&now, "every-15s", 0);
    app.edit(|next| super::put_request(next, old.clone()));
    app.open_drawer();
    let button = format!("cc-req-{REQUEST_REFRESH}-primary");
    let before = width(&mut app, &button);

    app.act(|s, cx| s.keep_host_row_for_test(REQUEST_REFRESH, now, cx));
    app.read(|s| assert_eq!(s.snapshot.requests[REQUEST_REFRESH], old, "still old"));
    let after = width(&mut app, &button);
    assert!(after < before, "\"Every 5s\" is shorter than \"Every 15s\"");

    app.click(&button);
    let sent = sent_option(&mut app, REQUEST_REFRESH);
    assert_eq!(sent.as_deref(), Some("every-5s"));
    assert_eq!(app.read(|s| s.active_mission_id.clone()), MISSION_LIVE);
}
