//! The text inputs mounted for each thread's draft, in agent chats and in the Coordinator.

use std::collections::{HashMap, HashSet};

use gpui::{App, Entity, Global, Subscription, Window, WindowId};

use super::attachments::{ComposerAttachmentsState, cancel_uploads_for_thread};
use super::draft_quotes;
use crate::session::AgentPresentation;
use akort_ui_kit::text_input::{self, TextInput};

/// The surface a composer is mounted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum ComposerMount {
    Agent(AgentPresentation),
    Coordinator,
}

struct MountedComposer {
    mount: ComposerMount,
    thread_id: String,
    input: Entity<TextInput>,
    /// The draft the input shows; `None` makes the next render write it again.
    shown_draft: Option<String>,
    /// Belongs to `input` and `thread_id`; dropped when either changes.
    subscription: Option<Subscription>,
}

/// Every mounted composer by draft key.
#[derive(Default)]
struct ComposerInputs {
    mounted: HashMap<String, MountedComposer>,
}

impl Global for ComposerInputs {}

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

fn mounted(cx: &App) -> impl Iterator<Item = &MountedComposer> {
    cx.try_global::<ComposerInputs>()
        .into_iter()
        .flat_map(|state| state.mounted.values())
}

fn agent_composers(cx: &App) -> impl Iterator<Item = &MountedComposer> {
    mounted(cx).filter(|composer| matches!(composer.mount, ComposerMount::Agent(_)))
}

/// Records what `draft_key` shows. One inline agent is open at a time, so mounting it drops the others.
#[doc(hidden)]
pub fn mount_composer(
    mount: ComposerMount,
    draft_key: &str,
    thread_id: &str,
    input: &Entity<TextInput>,
    cx: &mut App,
) {
    let state = cx.default_global::<ComposerInputs>();
    let mut left_threads = Vec::new();
    match state.mounted.get_mut(draft_key) {
        Some(composer) if composer.input == *input => {
            if composer.thread_id != thread_id {
                let left = std::mem::replace(&mut composer.thread_id, thread_id.to_owned());
                composer.subscription = None;
                left_threads.push(left);
            }
        }
        _ => {
            let composer = MountedComposer {
                mount,
                thread_id: thread_id.to_owned(),
                input: input.clone(),
                shown_draft: None,
                subscription: None,
            };
            let replaced = state.mounted.insert(draft_key.to_owned(), composer);
            left_threads.extend(replaced.map(|composer| composer.thread_id));
        }
    }
    if mount != ComposerMount::Agent(AgentPresentation::Inline) {
        return;
    }
    left_threads.extend(unmount(cx, |key, composer| {
        composer.mount == mount && key != draft_key
    }));
    cancel_unmounted_uploads(left_threads, cx);
}

/// Removes the matching composers and returns their threads.
fn unmount(cx: &mut App, is_stale: impl Fn(&str, &MountedComposer) -> bool) -> Vec<String> {
    if !cx.has_global::<ComposerInputs>() {
        return Vec::new();
    }
    cx.global_mut::<ComposerInputs>()
        .mounted
        .extract_if(|key, composer| is_stale(key, composer))
        .map(|(_, composer)| composer.thread_id)
        .collect()
}

/// Cancels the uploads of those `threads` that no composer shows any more, the Coordinator's included.
fn cancel_unmounted_uploads(threads: Vec<String>, cx: &mut App) {
    let shown: HashSet<String> = mounted(cx).map(|c| c.thread_id.clone()).collect();
    for thread_id in threads {
        if !shown.contains(&thread_id) {
            cancel_uploads_for_thread(&thread_id, cx);
        }
    }
}

/// Writes `draft` into the input, unless it is the draft the input already shows.
#[doc(hidden)]
pub fn sync_draft(draft_key: &str, draft: String, cx: &mut App) {
    let state = cx.default_global::<ComposerInputs>();
    let Some(composer) = state.mounted.get_mut(draft_key) else {
        return;
    };
    if composer.shown_draft.as_ref() == Some(&draft) {
        return;
    }
    let input = composer.input.clone();
    let (_, body) = draft_quotes::split_draft(&draft);
    composer.shown_draft = Some(draft);
    input.update(cx, |ti, cx| ti.sync_external(&body, cx));
}

/// Notes the draft an edit left in the input; `None` when the input must be written again.
#[doc(hidden)]
pub fn set_shown_draft(draft_key: &str, draft: Option<String>, cx: &mut App) {
    let state = cx.default_global::<ComposerInputs>();
    if let Some(composer) = state.mounted.get_mut(draft_key) {
        composer.shown_draft = draft;
    }
}

#[doc(hidden)]
pub fn needs_subscription(draft_key: &str, cx: &App) -> bool {
    cx.try_global::<ComposerInputs>()
        .and_then(|state| state.mounted.get(draft_key))
        .is_some_and(|composer| composer.subscription.is_none())
}

#[doc(hidden)]
pub fn set_subscription(draft_key: &str, subscription: Subscription, cx: &mut App) {
    let state = cx.default_global::<ComposerInputs>();
    if let Some(composer) = state.mounted.get_mut(draft_key) {
        composer.subscription = Some(subscription);
    }
}

/// Whether an agent chat's composer has the focus; the Coordinator's does not count.
pub fn is_any_composer_focused(window: &Window, cx: &App) -> bool {
    agent_composers(cx).any(|composer| composer.input.read(cx).is_focused(window))
}

/// Whether text is selected in the focused composer of an agent chat.
pub fn is_any_composer_selecting(window: &Window, cx: &App) -> bool {
    agent_composers(cx).any(|composer| {
        let ti = composer.input.read(cx);
        ti.is_focused(window) && !ti.selected_range().is_empty()
    })
}

/// Focuses the agent chat that shows `thread_id`; `false` when none does.
pub fn focus_composer_for_thread(thread_id: &str, window: &mut Window, cx: &mut App) -> bool {
    let input = agent_composers(cx)
        .find(|composer| composer.thread_id == thread_id)
        .map(|composer| composer.input.clone());
    let Some(input) = input else {
        return false;
    };
    input.update(cx, |ti, cx| ti.focus(window, cx));
    true
}

/// Empties the mounted inputs of a thread whose sent `draft` was just cleared.
pub(crate) fn clear_composer_inputs(thread_id: &str, draft: &str, cx: &mut App) {
    let targets: Vec<(String, Entity<TextInput>)> = cx
        .try_global::<ComposerInputs>()
        .into_iter()
        .flat_map(|state| &state.mounted)
        .filter(|(_, composer)| composer.thread_id == thread_id)
        .map(|(key, composer)| (key.clone(), composer.input.clone()))
        .collect();
    let (_, expected_body) = draft_quotes::split_draft(draft);
    for (draft_key, input) in targets {
        if input.read(cx).text() == expected_body {
            input.update(cx, |ti, cx| ti.clear(cx));
            set_shown_draft(&draft_key, Some(String::new()), cx);
        }
    }
}

pub fn prune_unmounted_composers(
    presentation: AgentPresentation,
    active_thread_id: Option<&str>,
    cx: &mut App,
) {
    let removed = unmount(cx, |_, composer| {
        composer.mount == ComposerMount::Agent(presentation)
            && active_thread_id != Some(composer.thread_id.as_str())
    });
    if !removed.is_empty()
        && presentation == AgentPresentation::Inline
        && active_thread_id.is_none()
    {
        text_input::prune_text_inputs("agent-composer:inline:", None, cx);
    }
    let uploading: Vec<String> = cx
        .try_global::<ComposerAttachmentsState>()
        .into_iter()
        .flat_map(|state| state.active_uploads.keys())
        .filter(|thread_id| active_thread_id != Some(thread_id.as_str()))
        .cloned()
        .collect();
    cancel_unmounted_uploads(uploading, cx);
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
    let mount = ComposerMount::Agent(presentation);
    if let Some(existing) =
        mounted(cx).find(|composer| composer.mount == mount && composer.thread_id == thread_id)
    {
        return existing.input.focus_handle(cx);
    }
    let draft_key = composer_draft_key(presentation, None, thread_id);
    let input = text_input::input_for(&draft_key, TextInputConfig::composer("Message…"), cx);
    mount_composer(mount, &draft_key, thread_id, &input, cx);
    input.focus_handle(cx)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn tracked_composer_count_for_test(presentation: AgentPresentation, cx: &App) -> usize {
    mounted(cx)
        .filter(|composer| composer.mount == ComposerMount::Agent(presentation))
        .count()
}
