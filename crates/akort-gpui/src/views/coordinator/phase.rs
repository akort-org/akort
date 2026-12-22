//! What the snapshot knows about the open conversation: loading, empty, unreachable or ready.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConversationPhase {
    NoThread,
    Loading,
    NoCoordinator,
    Empty,
    Ready,
}

/// The session's snapshot trails the store after a thread switch, so both must agree.
fn interest_loaded(session: &DesktopSession, interest_id: &str) -> bool {
    let loaded = |snapshot: &StoreSnapshot| {
        snapshot.interest(interest_id).is_some_and(|i| {
            i.phase == akort_client::InterestPhase::Live && i.applied_cursor.is_some()
        })
    };
    loaded(&session.snapshot) && loaded(&session.store.snapshot())
}

pub(super) fn conversation_phase(
    session: &DesktopSession,
    thread_id: &str,
    has_items: bool,
) -> ConversationPhase {
    if session.active_mission().is_none() {
        return ConversationPhase::NoThread;
    }
    if thread_id.is_empty() {
        return if interest_loaded(session, "tree") {
            ConversationPhase::NoCoordinator
        } else {
            ConversationPhase::Loading
        };
    }
    if has_items {
        ConversationPhase::Ready
    } else if interest_loaded(session, "coordinator-transcript") {
        ConversationPhase::Empty
    } else {
        ConversationPhase::Loading
    }
}

/// Why this composer cannot send; `None` once its target has a thread.
pub(super) fn composer_block(
    session: &DesktopSession,
    target: &AgentTarget,
    standalone_popout: bool,
) -> Option<&'static str> {
    if !target.thread_id.is_empty() {
        return None;
    }
    if standalone_popout {
        return Some("This agent is not available");
    }
    Some(match conversation_phase(session, "", false) {
        ConversationPhase::NoThread => "Open a thread to send a message",
        ConversationPhase::NoCoordinator => "This thread has no coordinator to message",
        _ => "Loading this thread…",
    })
}

/// Placeholder shown instead of rows; `None` when there are rows to show.
pub(super) fn render_phase_placeholder(phase: ConversationPhase) -> Option<AnyElement> {
    let (selector, icon, title, body) = match phase {
        ConversationPhase::Ready => return None,
        ConversationPhase::NoThread => (
            "conversation-no-thread",
            "messages-square",
            "No thread open",
            "Open a thread from the sidebar to see its conversation.",
        ),
        ConversationPhase::Loading => (
            "conversation-loading",
            "messages-square",
            "Loading conversation…",
            "Messages appear here as soon as they arrive.",
        ),
        ConversationPhase::NoCoordinator => (
            "conversation-no-coordinator",
            "info",
            "No coordinator in this thread",
            "There is no agent here to receive messages.",
        ),
        ConversationPhase::Empty => (
            "conversation-empty",
            "messages-square",
            "Start the conversation",
            "Describe what you want done. The coordinator plans the work and reports back here.",
        ),
    };
    Some(
        components::empty_state(icon, title, body)
            .debug_selector(|| selector.to_owned())
            .into_any_element(),
    )
}
