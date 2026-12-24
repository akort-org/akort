//! The text inputs mounted for each thread's draft, in agent chats and in the Coordinator.

use std::collections::{HashMap, HashSet};

use gpui::{App, Entity, EntityId, Global, Subscription, Window, WindowId};

use super::attachments::{ComposerAttachmentsState, cancel_uploads_for_thread};
use super::draft_quotes;
use crate::session::AgentPresentation;
use akort_ui_kit::text_input::{self, TextInput};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[doc(hidden)]
pub struct ComposerKey {
    #[doc(hidden)]
    pub presentation: AgentPresentation,
    #[doc(hidden)]
    pub draft_key: String,
    #[doc(hidden)]
    pub thread_id: String,
}

#[derive(Default)]
#[doc(hidden)]
pub struct AgentChatInputState {
    #[doc(hidden)]
    pub inputs: HashMap<ComposerKey, Entity<TextInput>>,
    #[doc(hidden)]
    pub subscriptions: HashMap<String, (EntityId, Subscription)>,
    #[doc(hidden)]
    pub last_synced_drafts: HashMap<String, String>,
}

impl Global for AgentChatInputState {}

#[doc(hidden)]
pub fn composer_draft_key(
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    agent_id: &str,
) -> String {
    let pres_tag = match presentation {
        AgentPresentation::Inline => "inline",
        AgentPresentation::Detached => "detached",
    };
    match window_id {
        Some(id) => format!("agent-composer:{pres_tag}:{id:?}:{agent_id}"),
        None => format!("agent-composer:{pres_tag}:main:{agent_id}"),
    }
}

pub fn is_any_composer_focused(window: &Window, cx: &App) -> bool {
    cx.try_global::<AgentChatInputState>().is_some_and(|state| {
        state
            .inputs
            .values()
            .any(|entity| entity.read(cx).is_focused(window))
    })
}

pub fn is_any_composer_selecting(window: &Window, cx: &App) -> bool {
    cx.try_global::<AgentChatInputState>().is_some_and(|state| {
        state.inputs.values().any(|entity| {
            let ti = entity.read(cx);
            ti.is_focused(window) && !ti.selected_range().is_empty()
        })
    })
}

pub fn focus_composer_for_thread(thread_id: &str, window: &mut Window, cx: &mut App) -> bool {
    let input = cx.try_global::<AgentChatInputState>().and_then(|state| {
        state
            .inputs
            .iter()
            .find(|(k, _)| k.thread_id == thread_id)
            .map(|(_, entity)| entity.clone())
    });
    if let Some(input) = input {
        input.update(cx, |ti, cx| ti.focus(window, cx));
        return true;
    }
    false
}

/// Empties the mounted inputs of a thread whose sent `draft` was just cleared.
pub(crate) fn clear_composer_inputs(thread_id: &str, draft: &str, cx: &mut App) {
    let targets: Vec<(String, Entity<TextInput>)> = cx
        .try_global::<AgentChatInputState>()
        .map(|state| {
            state
                .inputs
                .iter()
                .filter(|(k, _)| k.thread_id == thread_id)
                .map(|(k, e)| (k.draft_key.clone(), e.clone()))
                .collect()
        })
        .unwrap_or_default();
    let (_, expected_body) = draft_quotes::split_draft(draft);
    for (draft_key, entity) in targets {
        if entity.read(cx).text() == expected_body {
            entity.update(cx, |ti, cx| ti.clear(cx));
            cx.default_global::<AgentChatInputState>()
                .last_synced_drafts
                .insert(draft_key, String::new());
        }
    }
}

pub fn prune_unmounted_composers(
    presentation: AgentPresentation,
    active_thread_id: Option<&str>,
    cx: &mut App,
) {
    let stale_keys: Vec<ComposerKey> = cx
        .try_global::<AgentChatInputState>()
        .map(|state| {
            state
                .inputs
                .keys()
                .filter(|key| {
                    key.presentation == presentation
                        && active_thread_id != Some(key.thread_id.as_str())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if !stale_keys.is_empty() {
        let state = cx.global_mut::<AgentChatInputState>();
        for key in &stale_keys {
            state.inputs.remove(key);
            state.subscriptions.remove(&key.draft_key);
            state.last_synced_drafts.remove(&key.draft_key);
        }
        if presentation == AgentPresentation::Inline && active_thread_id.is_none() {
            text_input::prune_text_inputs("agent-composer:inline:", None, cx);
        }
    }
    let mounted_threads: HashSet<String> = cx
        .try_global::<AgentChatInputState>()
        .map(|state| state.inputs.keys().map(|k| k.thread_id.clone()).collect())
        .unwrap_or_default();
    let stale_upload_threads: Vec<String> = cx
        .try_global::<ComposerAttachmentsState>()
        .map(|state| {
            state
                .active_uploads
                .keys()
                .filter(|tid| {
                    active_thread_id != Some(tid.as_str())
                        && !mounted_threads.contains(tid.as_str())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    for tid in stale_upload_threads {
        cancel_uploads_for_thread(&tid, cx);
    }
}

/// The Coordinator's mounted inputs by draft key, each with its thread, and the draft each one shows.
#[derive(Default)]
#[doc(hidden)]
pub struct CoordinatorInputs {
    pub inputs: HashMap<String, (String, Entity<TextInput>)>,
    pub last_synced_drafts: HashMap<String, String>,
}

impl Global for CoordinatorInputs {}

/// Empties the mounted inputs of a thread whose sent `draft` was just cleared.
pub(crate) fn clear_coordinator_inputs(thread_id: &str, draft: &str, cx: &mut App) {
    let targets: Vec<(String, Entity<TextInput>)> = cx
        .try_global::<CoordinatorInputs>()
        .map(|state| {
            state
                .inputs
                .iter()
                .filter(|(_, (tid, _))| tid == thread_id)
                .map(|(k, (_, e))| (k.clone(), e.clone()))
                .collect()
        })
        .unwrap_or_default();
    let (_, expected_body) = draft_quotes::split_draft(draft);
    for (draft_key, entity) in targets {
        if entity.read(cx).text() == expected_body {
            entity.update(cx, |ti, cx| ti.clear(cx));
            cx.default_global::<CoordinatorInputs>()
                .last_synced_drafts
                .insert(draft_key, String::new());
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn focus_handle_for_test(
    presentation: AgentPresentation,
    thread_id: &str,
    cx: &mut App,
) -> gpui::FocusHandle {
    use akort_ui_kit::text_input::TextInputConfig;
    use gpui::Focusable as _;
    if let Some(existing) = cx.try_global::<AgentChatInputState>().and_then(|state| {
        state
            .inputs
            .iter()
            .find(|(k, _)| k.presentation == presentation && k.thread_id == thread_id)
            .map(|(_, entity)| entity.focus_handle(cx))
    }) {
        return existing;
    }
    let draft_key = composer_draft_key(presentation, None, thread_id);
    let entity = text_input::input_for(&draft_key, TextInputConfig::composer("Message…"), cx);
    let handle = entity.focus_handle(cx);
    cx.default_global::<AgentChatInputState>().inputs.insert(
        ComposerKey {
            presentation,
            draft_key,
            thread_id: thread_id.to_owned(),
        },
        entity,
    );
    handle
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn tracked_composer_count_for_test(presentation: AgentPresentation, cx: &App) -> usize {
    cx.try_global::<AgentChatInputState>().map_or(0, |state| {
        state
            .inputs
            .keys()
            .filter(|k| k.presentation == presentation)
            .count()
    })
}
