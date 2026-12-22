//! A main window over a snapshot of any size, driven the way the store drives the app.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use akort_client::{ConnectionState, InterestPhase, InterestStatus, StoreSnapshot, ThreadSummary};
use gpui::{Context, Entity, TestAppContext, VisualTestContext, px, size};

use crate::RootView;
use crate::session::DesktopSession;
use crate::v1;
use crate::views::scale_counters::{self, Counts};
use crate::views::shortcuts::register_keybindings;
use crate::views::test_support::test_session;

const ENVIRONMENT: &str = "env-local";
/// The session's own interest ids, live in every generated snapshot.
const COORDINATOR_TRANSCRIPT: &str = "coordinator-transcript";
const INTERESTS: [&str; 4] = [
    "environment",
    "tree",
    "coordinator-queue",
    COORDINATOR_TRANSCRIPT,
];

/// The Tree's layout cache is shared by every test in the process and keyed by revision.
const REVISIONS_PER_SNAPSHOT: u64 = 1_000_000;
static SNAPSHOTS: AtomicU64 = AtomicU64::new(1);

/// Size of a generated snapshot. Thread 0 is the visible one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Scale {
    /// Transcript rows of the visible thread.
    pub(crate) visible_rows: usize,
    /// Transcript rows spread evenly over the other threads.
    pub(crate) other_rows: usize,
    /// Agents in total: one coordinator per thread, the rest workers of the visible thread.
    pub(crate) agents: usize,
    pub(crate) threads: usize,
    pub(crate) projects: usize,
}

pub(crate) fn mission_id(thread: usize) -> String {
    format!("mission-{thread:04}")
}

pub(crate) fn coordinator_id(thread: usize) -> String {
    format!("coordinator-{thread:04}")
}

pub(crate) fn thread_id(thread: usize) -> String {
    format!("thread-{thread:04}")
}

pub(crate) fn row_id(thread: usize, ordinal: usize) -> String {
    format!("item-{thread:04}-{ordinal:07}")
}

fn row_ref(kind: &str, id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        environment_id: ENVIRONMENT.to_owned(),
        ..Default::default()
    })
}

/// A text row; ten rows make a turn.
pub(crate) fn text_row(thread: usize, ordinal: usize, text: String) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: row_ref("transcript", &row_id(thread, ordinal)),
        thread_id: thread_id(thread),
        turn_id: format!("turn-{thread:04}-{}", ordinal / 10),
        ordinal: ordinal as u64,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            text,
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// Adds or replaces one row, as a streamed delta or an append does.
pub(crate) fn put_row(snapshot: &mut StoreSnapshot, thread: usize, ordinal: usize, text: String) {
    Arc::make_mut(&mut snapshot.transcript)
        .insert(row_id(thread, ordinal), text_row(thread, ordinal, text));
    summarize_threads(snapshot);
}

/// Brings the thread summaries in line with the loaded rows, as the store does.
pub(crate) fn summarize_threads(snapshot: &mut StoreSnapshot) {
    let threads = snapshot.transcript.threads();
    let summaries = threads.map(|(id, window)| (id.to_owned(), ThreadSummary::from(&**window)));
    snapshot.thread_summaries = Arc::new(summaries.collect());
}

impl Scale {
    /// Transcript rows generated for `thread`.
    pub(crate) fn rows_in(&self, thread: usize) -> usize {
        if thread == 0 {
            return self.visible_rows;
        }
        let others = self.threads - 1;
        self.other_rows / others + usize::from(thread - 1 < self.other_rows % others)
    }

    pub(crate) fn total_rows(&self) -> usize {
        self.visible_rows + self.other_rows
    }

    /// The only place that builds a whole transcript.
    fn fill_transcript(&self, snapshot: &mut StoreSnapshot) {
        let rows = (0..self.threads).flat_map(|thread| {
            (0..self.rows_in(thread)).map(move |ordinal| {
                let row = text_row(thread, ordinal, format!("Row {ordinal} of thread {thread}"));
                (row_id(thread, ordinal), row)
            })
        });
        snapshot.transcript = Arc::new(rows.collect());
        summarize_threads(snapshot);
    }

    pub(crate) fn snapshot(&self) -> StoreSnapshot {
        assert!(self.threads > 1 && self.projects > 0 && self.agents >= self.threads);
        let mut snapshot = StoreSnapshot {
            revision: SNAPSHOTS.fetch_add(1, Ordering::Relaxed) * REVISIONS_PER_SNAPSHOT,
            environment_id: ENVIRONMENT.to_owned(),
            connection: ConnectionState::Live,
            projects_hydrated: true,
            ..Default::default()
        };
        // Any generation the session asks for counts as live.
        let live = |id: &str| InterestStatus {
            interest_id: id.to_owned(),
            generation: u64::MAX,
            phase: InterestPhase::Live,
            applied_cursor: Some(1),
            caught_up: true,
        };
        snapshot.interests = Arc::new(INTERESTS.map(live).to_vec());
        snapshot.projects = Arc::new(
            (0..self.projects)
                .map(|ix| {
                    let id = format!("proj-{ix:03}");
                    let project = v1::Project {
                        r#ref: row_ref("projects", &id),
                        name: format!("Project {ix:03}"),
                        ..Default::default()
                    };
                    (id, project)
                })
                .collect(),
        );
        let workers = self.agents - self.threads;
        snapshot.missions = Arc::new(
            (0..self.threads)
                .map(|thread| {
                    let mission = v1::Mission {
                        r#ref: row_ref("missions", &mission_id(thread)),
                        project_id: format!("proj-{:03}", thread % self.projects),
                        root_id: coordinator_id(thread),
                        title: format!("Thread {thread:04}"),
                        counts: Some(v1::AgentCounts {
                            running: 1,
                            ..Default::default()
                        }),
                        ..Default::default()
                    };
                    (mission_id(thread), mission)
                })
                .collect(),
        );
        let coordinators = (0..self.threads).map(|thread| {
            let agent = v1::Agent {
                r#ref: row_ref("agents", &coordinator_id(thread)),
                thread_id: thread_id(thread),
                title: format!("Coordinator {thread:04}"),
                role_key: "coordinator".to_owned(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            };
            (coordinator_id(thread), agent)
        });
        let workers = (0..workers).map(|ix| {
            let id = format!("worker-{ix:04}");
            let agent = v1::Agent {
                r#ref: row_ref("agents", &id),
                parent_id: Some(coordinator_id(0)),
                thread_id: format!("thread-{id}"),
                title: format!("Worker {ix:04}"),
                role_key: "worker".to_owned(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            };
            (id, agent)
        });
        snapshot.agents = Arc::new(coordinators.chain(workers).collect());
        self.fill_transcript(&mut snapshot);
        snapshot
    }
}

/// A real `RootView` window on a generated snapshot, with thread 0 open.
pub(crate) struct ScaleApp {
    pub(crate) scale: Scale,
    pub(crate) session: Entity<DesktopSession>,
    pub(crate) root: Entity<RootView>,
    pub(crate) vcx: VisualTestContext,
}

impl ScaleApp {
    /// Opens the window and draws it; the counts hold the first frame.
    pub(crate) fn open(scale: Scale, cx: &mut TestAppContext) -> Self {
        cx.update(register_keybindings);
        let session = test_session(cx, true);
        session.update(cx, |session, cx| {
            session.detach_store_feed();
            session.active_mission_id = mission_id(0);
            session.composer_draft.clear();
            session.projects_loaded = true;
            session.assume_transcript_interest(COORDINATOR_TRANSCRIPT, &thread_id(0));
            session.receive_store_snapshot(Arc::new(scale.snapshot()), cx);
        });
        cx.run_until_parked();
        scale_counters::take();
        let handle = cx.open_window(size(px(1512.0), px(960.0)), {
            let session = session.clone();
            move |window, cx| RootView::new(session, window, cx)
        });
        let root = handle.root(cx).expect("window has its root view");
        let vcx = VisualTestContext::from_window(handle.into(), cx);
        vcx.run_until_parked();
        Self {
            scale,
            session,
            root,
            vcx,
        }
    }

    /// Publishes the next revision after `edit`, as the store listener does, and draws the result.
    pub(crate) fn publish(&mut self, edit: impl FnOnce(&mut StoreSnapshot)) {
        self.act(|session, cx| {
            let mut next = (*session.snapshot).clone();
            next.revision += 1;
            edit(&mut next);
            session.receive_store_snapshot(Arc::new(next), cx);
        });
    }

    /// Runs a session action and draws the result.
    pub(crate) fn act(
        &mut self,
        action: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>),
    ) {
        self.session.update(&mut self.vcx, action);
        self.vcx.run_until_parked();
    }

    pub(crate) fn window_id(&mut self) -> gpui::WindowId {
        self.vcx
            .update(|window, _| window.window_handle().window_id())
    }

    /// Work done since the last call.
    pub(crate) fn take_counts(&mut self) -> Counts {
        self.vcx.run_until_parked();
        scale_counters::take()
    }
}
