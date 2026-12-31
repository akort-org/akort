//! What a reader of the live conversation sees in the main window: refreshes, jumps, selection and late images.

use std::sync::Arc;

use akort_client::StoreSnapshot;
use gpui::{
    Bounds, Modifiers, MouseButton, Pixels, ScrollDelta, ScrollEvent, TestAppContext, point, px,
};

use crate::window_tests::scale::ScaleApp;
use akort_ui_chat::agent_chat::citations::TranscriptCitationUiState;
use akort_ui_chat::agent_chat::media::MediaArtifactCache;
use akort_ui_chat::agent_chat::selectable_text::active_selection;
use akort_ui_chat::chat_view::test_support as conversations;
use akort_ui_session::composer::delivery::TurnState;
use akort_ui_session::test_support::scale::{Scale, put_row, row_id, thread_id};

const ROWS: usize = 60;
const PILL: &str = "jump-to-latest-message";

struct Reader(ScaleApp);

impl Reader {
    fn open(rows: usize, cx: &mut TestAppContext) -> Self {
        let scale = Scale {
            visible_rows: rows,
            other_rows: 1,
            agents: 2,
            threads: 2,
            projects: 1,
        };
        Self(ScaleApp::open(scale, cx))
    }

    fn bounds(&mut self, selector: &str) -> Option<Bounds<Pixels>> {
        let selector: &'static str = Box::leak(selector.to_owned().into_boxed_str());
        self.0.vcx.debug_bounds(selector)
    }

    fn shows(&mut self, selector: &str) -> bool {
        self.bounds(selector).is_some()
    }

    fn row(&mut self, ordinal: usize) -> Option<Bounds<Pixels>> {
        self.bounds(&format!("conversation-row-{}", row_id(0, ordinal)))
    }

    fn y(&mut self, ordinal: usize) -> Option<Pixels> {
        self.row(ordinal).map(|row| row.top())
    }

    /// Positive `delta` moves towards the start.
    fn scroll(&mut self, delta: f32) {
        let list = self.bounds("coordinator-thread").expect("a conversation");
        self.0.vcx.simulate_event(ScrollEvent {
            position: list.center(),
            delta: ScrollDelta::Pixels(point(px(0.0), px(delta))),
            ..Default::default()
        });
        self.0.vcx.run_until_parked();
    }

    fn jump_to(&mut self, item_id: &str) {
        let item_id = item_id.to_owned();
        self.0.act(move |_, cx| {
            cx.default_global::<TranscriptCitationUiState>()
                .request_jump(&thread_id(0), &item_id, 0);
            cx.notify();
        });
    }

    fn turn_state(&self) -> TurnState {
        let session = &self.0.session;
        session.read_with(&self.0.vcx, |session, _| session.turn_state(&thread_id(0)))
    }

    /// What the store publishes while it loads the thread again, and once it has.
    fn set_refreshing(&mut self, is_refreshing: bool) {
        self.0.publish(|snapshot| {
            snapshot.set_thread_stale(&thread_id(0), is_refreshing);
            for interest in Arc::make_mut(&mut snapshot.interests) {
                if interest.interest_id == "coordinator-transcript" {
                    interest.phase = if is_refreshing {
                        akort_client::InterestPhase::Loading
                    } else {
                        akort_client::InterestPhase::Live
                    };
                    interest.applied_cursor = (!is_refreshing).then_some(1);
                }
            }
        });
    }
}

#[gpui::test]
fn a_loaded_conversation_stays_on_screen_while_it_is_refreshed(cx: &mut TestAppContext) {
    let mut reader = Reader::open(ROWS, cx);
    let last = reader.row(ROWS - 1).expect("the newest message");
    assert!(!reader.shows("conversation-updating"));
    assert!(matches!(reader.turn_state(), TurnState::Running(_)));

    reader.set_refreshing(true);
    assert!(reader.shows("conversation-updating"));
    assert!(!reader.shows("conversation-loading"));
    assert_eq!(reader.row(ROWS - 1), Some(last), "nothing moves");
    assert!(
        matches!(reader.turn_state(), TurnState::Loading),
        "no action can name a turn that may be over"
    );

    reader.set_refreshing(false);
    assert!(!reader.shows("conversation-updating"));
    assert_eq!(reader.row(ROWS - 1), Some(last));
    assert!(matches!(reader.turn_state(), TurnState::Running(_)));
}

#[gpui::test]
fn an_empty_thread_loads_only_until_its_emptiness_is_known(cx: &mut TestAppContext) {
    let mut reader = Reader::open(0, cx);
    assert!(
        reader.shows("conversation-empty"),
        "a thread that was never stored has no window"
    );
    reader.set_refreshing(true);
    assert!(reader.shows("conversation-loading") && !reader.shows("conversation-updating"));

    let publish = |reader: &mut Reader, edit: fn(&mut StoreSnapshot)| reader.0.publish(edit);
    publish(&mut reader, |snapshot| {
        snapshot.set_thread_stale(&thread_id(0), false);
    });
    assert!(reader.shows("conversation-empty"));
    publish(&mut reader, |snapshot| snapshot.transcript = Arc::default());
    assert!(reader.shows("conversation-loading"));
}

#[gpui::test]
fn a_citation_jump_goes_to_a_loaded_message_and_leaves_the_place_for_any_other(
    cx: &mut TestAppContext,
) {
    let mut reader = Reader::open(ROWS, cx);
    let top = reader.bounds("coordinator-thread").expect("drawn").top();
    assert_eq!(reader.y(5), None);
    reader.jump_to(&row_id(0, 5));
    // The highlight is a border and padding around the row.
    let row = reader.y(5).expect("the quoted message");
    assert!(row >= top && row < top + px(40.0), "{row:?} from {top:?}");
    assert!(reader.shows(PILL), "the end is far below");
    let is_highlighted = reader.0.vcx.update(|_, cx| {
        let ui = cx.global::<TranscriptCitationUiState>();
        ui.is_highlighted(&thread_id(0), &row_id(0, 5))
    });
    assert!(is_highlighted);

    reader.jump_to("item-never-loaded");
    assert_eq!(reader.y(5), Some(row));

    let pill = reader.bounds(PILL).expect("shown").center();
    reader.0.vcx.simulate_click(pill, Modifiers::default());
    reader.0.vcx.run_until_parked();
    assert!(reader.shows(&format!("conversation-row-{}", row_id(0, ROWS - 1))));
    assert!(!reader.shows(PILL));
}

#[gpui::test]
fn a_selection_belongs_to_the_conversation_and_outlives_its_row(cx: &mut TestAppContext) {
    let mut reader = Reader::open(ROWS, cx);
    let text = "The quoted sentence stands in a message of its own.";
    reader
        .0
        .publish(|snapshot| put_row(snapshot, 0, ROWS - 1, text.to_owned()));
    let row = reader.row(ROWS - 1).expect("the newest message");
    let start = point(row.left() + px(41.0), row.bottom() - px(8.0));
    let end = point(start.x + px(160.0), start.y);
    let (vcx, none) = (&mut reader.0.vcx, Modifiers::default());
    vcx.simulate_mouse_down(start, MouseButton::Left, none);
    vcx.simulate_mouse_move(end, Some(MouseButton::Left), none);
    vcx.simulate_mouse_up(end, MouseButton::Left, none);
    let selected = |reader: &mut Reader| {
        let vcx = &mut reader.0.vcx;
        vcx.update(|_, cx| active_selection(cx).and_then(|held| held.selected_text()))
    };
    let quoted = selected(&mut reader).expect("a drag selects");
    assert!(text.contains(&quoted) && !quoted.is_empty(), "{quoted}");

    reader.scroll(2_000.0);
    assert_eq!(reader.row(ROWS - 1), None);
    assert_eq!(selected(&mut reader), Some(quoted));
    let vcx = &mut reader.0.vcx;
    let (holder, own) = vcx.update(|_, cx| {
        let holder = conversations::active_selection(cx).map(|(view, _)| view);
        (holder, conversations::views_of(&thread_id(0), cx))
    });
    assert_eq!(own, [holder.expect("a conversation holds it")]);
}

#[gpui::test]
fn a_failed_image_corrects_the_height_of_its_row_off_screen(cx: &mut TestAppContext) {
    let mut reader = Reader::open(ROWS, cx);
    let first_shown = (0..ROWS).find(|ordinal| reader.row(*ordinal).is_some());
    let first_shown = first_shown.expect("messages");
    // Above the screen, and near enough that the list builds it.
    let late = first_shown - 2;
    let broken = "```svg\n<svg width=\"10\" height=\"10\"><rect></svg>\n```";
    reader
        .0
        .publish(|snapshot| put_row(snapshot, 0, late, broken.to_owned()));
    assert_eq!(reader.row(late), None);
    let (loads, bytes) = reader.0.vcx.update(|_, cx| {
        let cache = cx.default_global::<MediaArtifactCache>();
        (cache.cached_entry_count(), cache.cached_decoded_bytes())
    });
    assert_eq!((loads, bytes), (1, 0), "the load ended without an image");

    // The row above the screen comes into view line by line; a wrong height would show as a jump.
    let mut y = reader.y(first_shown).expect("on screen");
    for _ in 0..12 {
        reader.scroll(20.0);
        y += px(20.0);
        assert_eq!(reader.y(first_shown), Some(y));
    }
    assert!(reader.shows(&format!("conversation-row-{}", row_id(0, late))));
}
