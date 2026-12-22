//! Composer and thread drafts, and quotes appended to them.

use akort_client::{AkortStore, StoreSnapshot};
use gpui::Context;

use super::{DesktopSession, clear_thread_draft_if_unchanged};

impl DesktopSession {
    /// Draft text is owned by thread ID in the store so every window and pop-out shares it.
    pub fn set_composer_draft(&mut self, text: String, cx: &mut Context<Self>) {
        if let Some(thread) = self.coordinator_thread_id() {
            self.store.set_draft(&thread, &text);
        }
        self.composer_draft = text;
        cx.notify();
    }

    pub fn thread_draft(&self, thread_id: &str) -> String {
        if self.coordinator_thread_id().as_deref() == Some(thread_id) {
            return self.composer_draft.clone();
        }
        self.store
            .snapshot()
            .drafts
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_thread_draft(&mut self, thread_id: &str, text: String, cx: &mut Context<Self>) {
        self.store.set_draft(thread_id, &text);
        if self.coordinator_thread_id().as_deref() == Some(thread_id) {
            self.composer_draft = text;
        }
        cx.notify();
    }

    pub fn clear_thread_draft_if_unchanged(
        &mut self,
        thread_id: &str,
        submitted: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let coord = self.coordinator_thread_id();
        let cleared = clear_thread_draft_if_unchanged(
            &self.store,
            thread_id,
            submitted,
            coord.as_deref(),
            &mut self.composer_draft,
        );
        if cleared {
            cx.notify();
        }
        cleared
    }

    /// Appends `quote` to `mission_id`'s coordinator draft without clobbering another active mission.
    pub fn append_quote_for_mission(
        &mut self,
        mission_id: &str,
        quote: &str,
        cx: &mut Context<Self>,
    ) {
        apply_quote_for_mission(
            &self.store,
            &self.snapshot,
            &self.active_mission_id,
            &mut self.composer_draft,
            mission_id,
            quote,
        );
        cx.notify();
    }

    pub(super) fn expected_draft_snapshot(&self, thread_id: &str, text: &str) -> String {
        let current = self.thread_draft(thread_id);
        if current == text || current.trim() == text {
            current
        } else {
            text.to_owned()
        }
    }
}

pub(super) fn coordinator_thread_id_in_snapshot(
    snapshot: &StoreSnapshot,
    mission_id: &str,
) -> Option<String> {
    let root = &snapshot.missions.get(mission_id)?.root_id;
    snapshot.agents.get(root).map(|a| a.thread_id.clone())
}

/// `added` below `current`, a blank line apart; a blank side is left out.
pub(super) fn join_drafts(current: String, added: String) -> String {
    if current.trim().is_empty() {
        added
    } else if added.trim().is_empty() {
        current
    } else {
        format!("{}\n\n{added}", current.trim_end())
    }
}

fn append_quote_text(existing: &str, quote: &str) -> String {
    if existing.trim().is_empty() {
        quote.to_owned()
    } else {
        format!("{} {quote}", existing.trim_end())
    }
}

pub(super) fn apply_quote_for_mission(
    store: &AkortStore,
    snapshot: &StoreSnapshot,
    active_mission_id: &str,
    composer_draft: &mut String,
    mission_id: &str,
    quote: &str,
) {
    let is_active = mission_id == active_mission_id;
    let coord_thread = coordinator_thread_id_in_snapshot(snapshot, mission_id);
    let store_draft = if is_active {
        None
    } else {
        coord_thread
            .as_deref()
            .and_then(|t| store.snapshot().drafts.get(t).cloned())
    };
    let existing = if is_active {
        composer_draft.as_str()
    } else {
        store_draft.as_deref().unwrap_or("")
    };
    let next = append_quote_text(existing, quote);
    if let Some(thread) = coord_thread {
        store.set_draft(&thread, &next);
    }
    if is_active {
        *composer_draft = next;
    }
}
