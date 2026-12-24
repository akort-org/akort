//! Editable per-window, per-agent multi-line composer for inline and detached agent chat surfaces.

pub(super) mod staged;
mod view;

pub(crate) use crate::composer::attachments::restore_staged_attachments;
pub use crate::composer::attachments::{
    IncomingAttachment, MAX_STAGED_ATTACHMENTS, ReadingAttachment, StagedComposerAttachment,
    clear_staged_attachments, reading_attachments, remove_reading_attachment,
    remove_staged_attachment, stage_in_background, stage_pasted_image, staged_attachments,
};
pub(crate) use crate::composer::inputs::clear_composer_inputs;
pub use crate::composer::inputs::{
    focus_composer_for_thread, is_any_composer_focused, is_any_composer_selecting,
    prune_unmounted_composers,
};
pub(crate) use staged::render_staged_handoff_pill;
use staged::render_staged_strip;
pub(super) use view::ROOMY_PANEL_W;
pub(crate) use view::render_composer;

use std::collections::HashSet;

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, ExternalPaths, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled, WindowId, div,
    px,
};

use crate::components;
use crate::composer::attachments::{AttachmentUploadState, cancel_uploads_for_thread};
use crate::composer::inputs::{AgentChatInputState, ComposerKey, composer_draft_key};
use crate::layout::LayoutRects;
use crate::session::{
    AgentPresentation, AgentTarget, DesktopSession, HandoffContextMode, HandoffTiming,
    StagedHandoff, resolve_agent_route_view,
};
use crate::shortcuts::is_primary_mod;
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme;
use crate::v1;

use super::{StopButtonSpec, citations, delivery, draft_quotes, links, stop_spec_for_session};

pub(crate) fn composer_stop_spec(session: &DesktopSession, agent_id: &str) -> StopButtonSpec {
    stop_spec_for_session(session, agent_id)
}

fn ensure_agent_composer_input(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    placeholder: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> (String, Entity<TextInput>) {
    let draft_key = composer_draft_key(presentation, window_id, &target.agent_id);
    let mut config = TextInputConfig::composer(placeholder);
    config.font_size = theme::size::CONVERSATION + bump;
    config.line_height = 20.0 + bump;
    let input = text_input::input_for(&draft_key, config, cx);

    let composer_key = ComposerKey {
        presentation,
        draft_key: draft_key.clone(),
        thread_id: target.thread_id.clone(),
    };

    if presentation == AgentPresentation::Inline {
        delivery::retarget(
            delivery::ComposerSurface::InlineAgent,
            &target.thread_id,
            cx,
        );
        let stale: Vec<ComposerKey> = cx
            .try_global::<AgentChatInputState>()
            .map(|state| {
                state
                    .inputs
                    .keys()
                    .filter(|k| k.presentation == AgentPresentation::Inline && *k != &composer_key)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if !stale.is_empty() {
            let state = cx.global_mut::<AgentChatInputState>();
            for k in &stale {
                state.inputs.remove(k);
                state.subscriptions.remove(&k.draft_key);
                state.last_synced_drafts.remove(&k.draft_key);
            }
            let still_mounted: HashSet<String> = cx
                .try_global::<AgentChatInputState>()
                .map(|s| s.inputs.keys().map(|k| k.thread_id.clone()).collect())
                .unwrap_or_default();
            for k in stale {
                if k.thread_id != composer_key.thread_id && !still_mounted.contains(&k.thread_id) {
                    cancel_uploads_for_thread(&k.thread_id, cx);
                }
            }
        }
    }

    let ext_draft = session.thread_draft(&target.thread_id);
    let needs_sync = cx
        .try_global::<AgentChatInputState>()
        .and_then(|s| s.last_synced_drafts.get(&draft_key))
        .is_none_or(|prev| prev != &ext_draft);
    if needs_sync {
        let (_, body) = draft_quotes::split_draft(&ext_draft);
        input.update(cx, |ti, cx| ti.sync_external(&body, cx));
        cx.default_global::<AgentChatInputState>()
            .last_synced_drafts
            .insert(draft_key.clone(), ext_draft);
    }

    let entity_id = input.entity_id();
    let needs_sub = cx
        .try_global::<AgentChatInputState>()
        .and_then(|s| s.subscriptions.get(&draft_key))
        .is_none_or(|(id, _)| *id != entity_id);

    if needs_sub {
        let sub_target = target.clone();
        let sub_key = draft_key.clone();
        let sub = cx.subscribe(
            &input,
            move |session, entity, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(text) => {
                    delivery::set_slash_popup_dismissed(&sub_target.thread_id, false, cx);
                    let (draft, resync) =
                        draft_quotes::edited_draft(session, &sub_target.thread_id, text);
                    let synced = &mut cx
                        .default_global::<AgentChatInputState>()
                        .last_synced_drafts;
                    if resync {
                        synced.remove(&sub_key);
                    } else {
                        synced.insert(sub_key.clone(), draft.clone());
                    }
                    session.set_thread_draft(&sub_target.thread_id, draft, cx);
                }
                TextInputEvent::Submit => {
                    let current = draft_quotes::full_draft(
                        session,
                        &sub_target.thread_id,
                        entity.read(cx).text(),
                    );
                    StagedComposerAttachment::submit_for_target(session, &sub_target, &current, cx);
                }
                TextInputEvent::SecondarySubmit => {
                    let current = draft_quotes::full_draft(
                        session,
                        &sub_target.thread_id,
                        entity.read(cx).text(),
                    );
                    StagedComposerAttachment::steer_for_target(session, &sub_target, &current, cx);
                }
                TextInputEvent::Tab(false) => {
                    let current = entity.read(cx).text().to_owned();
                    let dismissed = delivery::is_slash_popup_dismissed(&sub_target.thread_id, cx);
                    if delivery::should_show_slash_popup(&current, dismissed) {
                        let completed = "/clear ".to_owned();
                        entity.update(cx, |ti, cx| ti.set_text(completed.clone(), cx));
                        let completed =
                            draft_quotes::full_draft(session, &sub_target.thread_id, &completed);
                        cx.default_global::<AgentChatInputState>()
                            .last_synced_drafts
                            .insert(sub_key.clone(), completed.clone());
                        session.set_thread_draft(&sub_target.thread_id, completed, cx);
                    }
                }
                TextInputEvent::TertiarySubmit
                | TextInputEvent::Up
                | TextInputEvent::Down
                | TextInputEvent::Tab(true) => {}
            },
        );
        let state = cx.default_global::<AgentChatInputState>();
        state
            .subscriptions
            .insert(draft_key.clone(), (entity_id, sub));
    }

    cx.default_global::<AgentChatInputState>()
        .inputs
        .insert(composer_key, input.clone());

    (draft_key, input)
}
