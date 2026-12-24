//! What a conversation is drawn from. A copy shares the snapshot's own allocations.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::{RequestRows, StoreSnapshot, ThreadWindow};
use gpui::{Edges, Pixels, SharedString};

use crate::coordinator::JumpFilter;
use crate::v1;

/// Everything `ChatView::sync` reads.
#[derive(Clone, Default)]
pub(crate) struct ChatModel {
    pub(crate) window: Arc<ThreadWindow>,
    /// Request IDs of the sent messages without a host row, in send order.
    pub(crate) outgoing: Vec<SharedString>,
    /// Names the host row that replaces a sent message.
    pub(crate) request_rows: Arc<RequestRows>,
    /// The agent whose verification card closes the conversation.
    pub(crate) verification: Option<SharedString>,
    /// Batches and workers; `None` in an agent's chat.
    pub(crate) coordinator: Option<CoordinatorModel>,
    pub(crate) style: ChatStyle,
}

/// What the Coordinator shows between its messages.
#[derive(Clone)]
pub(crate) struct CoordinatorModel {
    pub(crate) root_id: SharedString,
    pub(crate) filter: JumpFilter,
    pub(crate) agents: Arc<BTreeMap<String, v1::Agent>>,
    pub(crate) waves: Arc<BTreeMap<String, v1::Wave>>,
    /// The latest route switch among the thread's agents; it shows only while no message records a handoff.
    pub(crate) route_switch: Option<RouteSwitch>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RouteSwitch {
    pub(crate) key: SharedString,
    /// Seconds and nanoseconds; an undated switch goes last.
    pub(crate) occurred_at: Option<(i64, i32)>,
}

/// What row heights depend on besides the rows; a change measures every row again.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[doc(hidden)]
pub struct ChatStyle {
    pub(crate) bump: f32,
    pub(crate) compact: bool,
    pub(crate) padding: Edges<Pixels>,
}

impl ChatModel {
    /// The messages of `thread_id`; the caller adds what its surface shows besides them.
    pub(crate) fn of(snapshot: &StoreSnapshot, thread_id: &str, style: ChatStyle) -> Self {
        let window = snapshot.transcript.thread(thread_id);
        Self {
            window: window.map(Arc::clone).unwrap_or_default(),
            request_rows: Arc::clone(&snapshot.request_rows),
            style,
            ..Self::default()
        }
    }

    /// Whether both give the same rows, found by comparing pointers.
    pub(crate) fn has_same_rows(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.window, &other.window)
            && self.outgoing == other.outgoing
            && self.verification == other.verification
            && match (&self.coordinator, &other.coordinator) {
                (Some(a), Some(b)) => a.has_same_rows(b),
                (None, None) => true,
                _ => false,
            }
    }

    /// The same conversation under another filter.
    pub(super) fn filtered(&self, filter: JumpFilter) -> Self {
        let mut model = self.clone();
        if let Some(coordinator) = &mut model.coordinator {
            coordinator.filter = filter;
        }
        model
    }

    pub(super) fn filter(&self) -> JumpFilter {
        self.coordinator
            .as_ref()
            .map(|coordinator| coordinator.filter)
            .unwrap_or_default()
    }

    /// The end of the thread as this filter shows it; a list of errors has none.
    pub(super) fn shows_tail(&self) -> bool {
        self.filter() != JumpFilter::Errors
    }

    /// A row above the messages offers or loads older ones.
    pub(crate) fn shows_older(&self) -> bool {
        let older = self.window.older();
        self.filter() == JumpFilter::Latest
            && (older.has_more || older.loading || older.error.is_some())
    }
}

impl CoordinatorModel {
    pub(super) fn has_same_rows(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.agents, &other.agents)
            && Arc::ptr_eq(&self.waves, &other.waves)
            && self.root_id == other.root_id
            && self.filter == other.filter
            && self.route_switch == other.route_switch
    }
}
