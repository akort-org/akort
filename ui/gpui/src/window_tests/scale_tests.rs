//! Work per user action in the main window at 1,000 and 100,000 rows, counted and never timed.
//!
//! Assertions marked `TARGET` record today's cost. Work on that path must reverse them to the named
//! budget ("Budgets" in the O(1) engine contract), not delete or loosen them.
//!
//! `cargo test -p akort-gpui --lib scale_tests -- --nocapture --test-threads=1` prints the tables.

use std::time::Duration;

use gpui::{Modifiers, TestAppContext};

use super::scale::ScaleApp;
use crate::views::home;
use akort_ui_kit::scale_counters::{Counts, REGIONS, Rows, Surface};
use akort_ui_session::session::{ManagementView, TURN_ITEMS_READ};
use akort_ui_session::test_support::scale::{Scale, coordinator_id, mission_id, put_row};
use akort_ui_work::tree::hover::ENTER_DELAY_MS;

const AGENTS: usize = 200;
const THREADS: usize = 100;
const PROJECTS: usize = 10;

// Closed drawer does not render; lane 6b sets the final value when it wires Center.
const EVERY_REGION_ONCE: [usize; REGIONS] = [1, 1, 1, 1, 1, 1, 0];
/// Another thread or agent is on screen; the status strip shows neither.
const ALL_BUT_STATUS: [usize; REGIONS] = [1, 1, 1, 1, 0, 1, 0];
/// Home replaces the chat and the panel.
const HOME_REGIONS: [usize; REGIONS] = [1, 1, 0, 0, 0, 1, 0];
/// Chat and Panel, which show the visible thread: the chat its rows, the Tree its latest line.
const ROW_READERS: [usize; REGIONS] = [0, 0, 1, 1, 0, 0, 0];
const PANEL_ONLY: [usize; REGIONS] = [0, 0, 0, 1, 0, 0, 0];
/// Most short rows that fit in the viewport and the list's overdraw.
const VISIBLE_AND_OVERDRAW: usize = 24;
/// Most sidebar rows that fit in its part of the window and the list's overdraw.
const SIDEBAR_ROWS: usize = 30;
/// Most Home cards that fit in the window and the list's overdraw.
const HOME_CARDS: usize = 5;

/// Work done by one scenario.
#[derive(Clone, Copy, Debug)]
struct Step {
    counts: Counts,
    /// Frames of the whole window.
    frames: u64,
    /// Rows read to find each thread's current turn.
    turn_rows: usize,
}

impl Step {
    /// Exactly one frame, which rendered `regions`.
    fn assert_one_frame(&self, regions: [usize; REGIONS]) {
        assert_eq!(self.frames, 1);
        assert_eq!(self.counts.renders, regions);
    }

    /// Nothing on screen changed, so no frame was drawn and no row read.
    fn assert_nothing_drawn(&self) {
        assert_eq!(self.frames, 0);
        assert_eq!(self.counts, Counts::default());
        assert_eq!(self.turn_rows, 0);
    }

    /// Budget: rows built per frame <= visible + overdraw. Already met by the coordinator chat.
    fn assert_coordinator_built_is_bounded(&self) {
        let built = self.counts.rows(Surface::Coordinator).built;
        assert!((1..=VISIBLE_AND_OVERDRAW).contains(&built), "{built} built");
    }

    /// The agent chat builds what is near the screen and reads no other row, at any size.
    fn assert_agent_chat_is_bounded(&self) {
        let Rows { built, visited } = self.counts.rows(Surface::AgentChat);
        assert!((1..=VISIBLE_AND_OVERDRAW).contains(&built), "{built} built");
        assert_eq!(visited, 0);
    }

    fn visited(&self, surface: Surface) -> usize {
        self.counts.rows(surface).visited
    }

    /// Cards and turns come from facts the store keeps per thread, whatever a thread holds.
    fn assert_facts_read_no_rows(&self) {
        assert_eq!(self.visited(Surface::Tree), 0);
        assert_eq!(self.turn_rows, 0);
    }

    /// Budget: rows built per frame <= visible + overdraw, and only the `visited` reads that grouping needs.
    fn assert_sidebar_drawn(&self, visited: usize) {
        let rows = self.counts.rows(Surface::Sidebar);
        assert!((1..=SIDEBAR_ROWS).contains(&rows.built), "{rows:?}");
        assert_eq!(rows.visited, visited);
    }

    fn assert_sidebar_untouched(&self) {
        assert_eq!(self.counts.rows(Surface::Sidebar), Rows::default());
    }
}

struct Report {
    app: ScaleApp,
    frames: u64,
}

impl Report {
    fn open(rows: usize, cx: &mut TestAppContext) -> (Self, Step) {
        let scale = Scale {
            visible_rows: rows,
            other_rows: rows,
            agents: AGENTS,
            threads: THREADS,
            projects: PROJECTS,
        };
        println!("\nCells of the last columns are rows built / rows visited.\n");
        println!(
            "| Rows | Scenario | Frames | Rail | Header | Chat | Panel | Status | Overlays | Center \
             | Coordinator | Agent chat | Sidebar | Home | Tree facts visited | Turn rows read |"
        );
        println!("|{}", "---|".repeat(16));
        TURN_ITEMS_READ.take();
        let mut report = Self {
            app: ScaleApp::open(scale, cx),
            frames: 0,
        };
        let first = report.step("first frame");
        (report, first)
    }

    /// The work since the last step, printed as a table row.
    fn step(&mut self, name: &str) -> Step {
        let counts = self.app.take_counts();
        let frames = self
            .app
            .root
            .read_with(&self.app.vcx, |root, _| root.render_count());
        let step = Step {
            counts,
            frames: frames - self.frames,
            turn_rows: TURN_ITEMS_READ.take(),
        };
        self.frames = frames;
        let cell = |surface| {
            let Rows { built, visited } = counts.rows(surface);
            format!("{built} / {visited}")
        };
        println!(
            "| {} | {name} | {} | {} | {} | {} | {} | {} | {} | {} |",
            self.app.scale.visible_rows,
            step.frames,
            counts.renders.map(|n| n.to_string()).join(" | "),
            cell(Surface::Coordinator),
            cell(Surface::AgentChat),
            cell(Surface::Sidebar),
            cell(Surface::Home),
            step.visited(Surface::Tree),
            step.turn_rows,
        );
        step
    }

    fn put_row(&mut self, name: &str, thread: usize, ordinal: usize, text: &str) -> Step {
        self.app
            .publish(|snapshot| put_row(snapshot, thread, ordinal, text.to_owned()));
        self.step(name)
    }
}

/// `rows` in the visible thread and as many again spread over the other 99.
fn transcript_scenarios(rows: usize, cx: &mut TestAppContext) {
    let (mut report, first) = Report::open(rows, cx);
    let scale = report.app.scale;
    first.assert_one_frame(EVERY_REGION_ONCE);
    first.assert_coordinator_built_is_bounded();
    // Once to group the threads by project, once to order them.
    first.assert_sidebar_drawn(PROJECTS + 2 * THREADS);
    // The first frame of a thread reads its loaded messages once, for batches and spawn notices.
    assert_eq!(first.visited(Surface::Coordinator), rows);
    first.assert_facts_read_no_rows();

    report.app.publish(|_| {});
    report.step("unchanged frame").assert_nothing_drawn();

    let streamed = "A longer streamed answer";
    let delta = report.put_row("delta, visible thread", 0, rows - 1, streamed);
    delta.assert_one_frame(ROW_READERS);
    delta.assert_coordinator_built_is_bounded();
    delta.assert_sidebar_untouched();
    // The message before and after the change, in a thread of any length.
    assert_eq!(delta.visited(Surface::Coordinator), 2);
    delta.assert_facts_read_no_rows();

    let last = scale.rows_in(1) - 1;
    report
        .put_row("delta, background thread", 1, last, streamed)
        .assert_nothing_drawn();

    let appended = report.put_row("appended row", 0, rows, "One more row");
    appended.assert_one_frame(ROW_READERS);
    appended.assert_coordinator_built_is_bounded();
    appended.assert_sidebar_untouched();
    assert_eq!(appended.visited(Surface::Coordinator), 1);
    appended.assert_facts_read_no_rows();

    let card = report
        .app
        .vcx
        .debug_bounds("tree-card-coordinator-0000")
        .expect("the tree shows its root");
    let vcx = &mut report.app.vcx;
    vcx.simulate_mouse_move(card.center(), None, Modifiers::default());
    vcx.executor()
        .advance_clock(Duration::from_millis(ENTER_DELAY_MS + 10));
    let hover = report.step("hover in the tree");
    // Only the frame that opens the card is counted; each animation frame after it costs the same.
    hover.assert_one_frame(PANEL_ONLY);
    hover.assert_sidebar_untouched();
    assert_eq!(hover.counts.rows(Surface::Coordinator), Rows::default());
    hover.assert_facts_read_no_rows();
}

fn navigation_scenarios(rows: usize, cx: &mut TestAppContext) {
    let (mut report, _) = Report::open(rows, cx);
    let scale = report.app.scale;

    report
        .app
        .act(|session, cx| session.select_mission(mission_id(1), cx));
    let switched = report.step("thread switch");
    switched.assert_one_frame(ALL_BUT_STATUS);
    switched.assert_coordinator_built_is_bounded();
    // The open thread comes first in its project.
    switched.assert_sidebar_drawn(THREADS);
    assert_eq!(switched.visited(Surface::Coordinator), scale.rows_in(1));
    switched.assert_facts_read_no_rows();

    report
        .app
        .act(|session, cx| session.select_mission(mission_id(0), cx));
    let back = report.step("switch back");
    back.assert_one_frame(ALL_BUT_STATUS);
    back.assert_coordinator_built_is_bounded();
    assert_eq!(back.visited(Surface::Coordinator), 0);

    // The coordinator's own thread, so the panel shows `rows` rows too.
    report.app.act(|session, cx| {
        assert!(session.open_agent_inline_by_id(&coordinator_id(0), cx));
    });
    let chat = report.step("agent chat opened");
    chat.assert_one_frame([0, 1, 1, 1, 0, 1, 0]);
    chat.assert_sidebar_untouched();
    chat.assert_agent_chat_is_bounded();

    let delta = report.put_row("agent chat, delta", 0, rows - 1, "A longer streamed answer");
    delta.assert_one_frame(ROW_READERS);
    delta.assert_sidebar_untouched();
    delta.assert_agent_chat_is_bounded();

    let appended = report.put_row("agent chat, append", 0, rows, "One more row");
    appended.assert_one_frame(ROW_READERS);
    appended.assert_agent_chat_is_bounded();

    report
        .app
        .act(|session, cx| session.open_management(Some(ManagementView::Home), cx));
    let home = report.step("home opened");
    report.app.publish(|_| {});
    report.step("home, unchanged frame").assert_nothing_drawn();
    home.assert_one_frame(HOME_REGIONS);
    home.assert_sidebar_drawn(0);
    // Budget: cards built per frame <= visible + overdraw, and only their threads read, to order them.
    let cards = home.counts.rows(Surface::Home);
    let card = 1 + home::MAX_THREADS_PER_PROJECT;
    assert!(
        (card..=HOME_CARDS * card).contains(&cards.built),
        "{cards:?}"
    );
    assert!(
        cards.visited <= HOME_CARDS * THREADS / PROJECTS,
        "{cards:?}"
    );
    assert_eq!(home.visited(Surface::Coordinator), 0);
    let last = scale.rows_in(1) - 1;
    report
        .put_row("home, delta", 1, last, "A longer streamed answer")
        .assert_nothing_drawn();
}

#[gpui::test]
fn transcript_work_at_1_000_rows(cx: &mut TestAppContext) {
    transcript_scenarios(1_000, cx);
}

#[gpui::test]
fn transcript_work_at_100_000_rows(cx: &mut TestAppContext) {
    transcript_scenarios(100_000, cx);
}

#[gpui::test]
fn navigation_work_at_1_000_rows(cx: &mut TestAppContext) {
    navigation_scenarios(1_000, cx);
}

#[gpui::test]
fn navigation_work_at_100_000_rows(cx: &mut TestAppContext) {
    navigation_scenarios(100_000, cx);
}
