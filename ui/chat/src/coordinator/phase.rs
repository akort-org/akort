//! What the snapshot knows about the open conversation: loading, empty, unreachable or ready.

use akort_client::InterestPhase;

use super::*;

const TREE: &str = "tree";
const TRANSCRIPT: &str = "coordinator-transcript";
const REASON_LINES: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ConversationPhase {
    NoThread,
    Loading,
    /// Nothing to show, and the host cannot serve it for this reason.
    Failed(Arc<str>),
    NoCoordinator,
    Empty,
    Ready,
    /// Rows from before the load that failed for this reason.
    Outdated(Arc<str>),
}

/// The session's snapshot trails the store after a thread switch, so both must agree.
fn interest_loaded(shown: &StoreSnapshot, latest: &StoreSnapshot, interest_id: &str) -> bool {
    let loaded = |snapshot: &StoreSnapshot| {
        snapshot
            .interest(interest_id)
            .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
    };
    loaded(shown) && loaded(latest)
}

/// Why the interest stopped loading; a failure of the thread shown before is not one of this thread.
fn interest_failure(
    shown: &StoreSnapshot,
    latest: &StoreSnapshot,
    interest_id: &str,
) -> Option<Arc<str>> {
    let (shown, latest) = (shown.interest(interest_id)?, latest.interest(interest_id)?);
    match (&shown.phase, &latest.phase) {
        (InterestPhase::Failed(reason), InterestPhase::Failed(_))
            if shown.generation == latest.generation =>
        {
            Some(Arc::clone(reason))
        }
        _ => None,
    }
}

pub(super) fn conversation_phase(
    session: &DesktopSession,
    thread_id: &str,
    has_rows: bool,
) -> ConversationPhase {
    if session.active_mission().is_none() {
        return ConversationPhase::NoThread;
    }
    let latest = session.store.snapshot();
    phase_of(&session.snapshot, &latest, thread_id, has_rows)
}

/// Loaded rows show while they are refreshed. A thread that was never stored has no window, and is empty once
/// its interest has loaded.
fn phase_of(
    shown: &StoreSnapshot,
    latest: &StoreSnapshot,
    thread_id: &str,
    has_rows: bool,
) -> ConversationPhase {
    if thread_id.is_empty() {
        return if interest_loaded(shown, latest, TREE) {
            ConversationPhase::NoCoordinator
        } else if let Some(reason) = interest_failure(shown, latest, TREE) {
            ConversationPhase::Failed(reason)
        } else {
            ConversationPhase::Loading
        };
    }
    let failure = interest_failure(shown, latest, TRANSCRIPT);
    let window = shown.transcript.thread(thread_id);
    let is_known_empty = window.is_some_and(|window| !window.is_stale());
    match failure {
        Some(reason) if has_rows => ConversationPhase::Outdated(reason),
        Some(reason) => ConversationPhase::Failed(reason),
        None if has_rows => ConversationPhase::Ready,
        None if is_known_empty || interest_loaded(shown, latest, TRANSCRIPT) => {
            ConversationPhase::Empty
        }
        None => ConversationPhase::Loading,
    }
}

/// Why this composer cannot send; `None` once its target has a thread.
pub(super) fn composer_block(
    session: &DesktopSession,
    target: &AgentTarget,
) -> Option<&'static str> {
    if !target.thread_id.is_empty() {
        return None;
    }
    Some(match conversation_phase(session, "", false) {
        ConversationPhase::NoThread => "Open a thread to send a message",
        ConversationPhase::NoCoordinator => "This thread has no coordinator to message",
        ConversationPhase::Failed(_) => "This thread could not be loaded",
        _ => "Loading this thread…",
    })
}

fn retry_button(id: &'static str, cx: &mut Context<DesktopSession>) -> impl IntoElement + use<> {
    components::secondary_button(id, "Retry")
        .flex_none()
        .debug_selector(move || id.to_owned())
        .on_click(cx.listener(|session, _: &ClickEvent, _, _| session.store.reconnect_now()))
}

pub(crate) fn render_failed(reason: &str, cx: &mut Context<DesktopSession>) -> AnyElement {
    components::empty_state(
        "circle-x",
        "Conversation could not be loaded",
        "The host gave this reason:",
    )
    .debug_selector(|| "conversation-failed".to_owned())
    .child(
        components::text(theme::size::NODE_TITLE, theme::MUTED, reason.to_owned())
            .debug_selector(|| "conversation-failed-reason".to_owned())
            .max_w(px(360.0))
            .line_height(px(20.0))
            .text_center()
            .line_clamp(REASON_LINES),
    )
    .child(
        div()
            .pt(px(8.0))
            .child(retry_button("conversation-retry", cx)),
    )
    .into_any_element()
}

/// Placeholder shown instead of rows; `None` when there are rows to show.
pub(super) fn render_phase_placeholder(
    phase: &ConversationPhase,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let (selector, icon, title, body) = match phase {
        ConversationPhase::Ready | ConversationPhase::Outdated(_) => return None,
        ConversationPhase::Failed(reason) => return Some(render_failed(reason, cx)),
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

/// Lies over the conversation, so that nothing moves when it comes and goes.
pub(super) fn render_updating_marker(bump: f32) -> AnyElement {
    div()
        .debug_selector(|| "conversation-updating".to_owned())
        .absolute()
        .top(px(8.0))
        .right(px(16.0))
        .px(px(8.0))
        .py(px(2.0))
        .rounded_full()
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::HAIRLINE)
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::TERTIARY,
            "Updating…",
        ))
        .into_any_element()
}

/// Lies over the conversation like the updating marker, which would otherwise never go away.
pub(crate) fn render_outdated_marker(
    reason: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let pill = div()
        .debug_selector(|| "conversation-outdated".to_owned())
        .flex()
        .items_center()
        .gap(px(8.0))
        .min_w_0()
        .max_w(px(480.0))
        .pl(px(12.0))
        .pr(px(4.0))
        .py(px(4.0))
        .rounded(px(theme::radius::BTN))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::HAIRLINE)
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::DANGER,
                format!("Conversation could not be updated: {reason}"),
            )
            .min_w_0()
            .truncate(),
        )
        .child(retry_button("conversation-outdated-retry", cx));
    div()
        .absolute()
        .top(px(8.0))
        .left(px(16.0))
        .right(px(16.0))
        .flex()
        .justify_end()
        .child(pill)
        .into_any_element()
}

#[cfg(test)]
#[path = "phase_tests.rs"]
mod tests;
