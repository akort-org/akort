//! Agent composer layout.

use super::*;
use crate::views::agent_chat::composer;

/// Narrower panels keep the footer to route, mode and Send.
pub(in crate::views::agent_chat) const ROOMY_PANEL_W: f32 = 640.0;

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_composer(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    agent_title: &str,
    layout: &LayoutRects,
    queue_strip: Option<AnyElement>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    links::ensure_project_roots_loaded(session, cx);
    let bump = layout.type_bump;
    let compact = layout.panel.h < 500.0;
    let roomy = layout.panel.w >= ROOMY_PANEL_W;
    let steer_armed = steer_is_armed(session, target, presentation);
    let overlay_owns_focus =
        presentation == AgentPresentation::Inline && session.main_window_overlay_open();

    let placeholder = if steer_armed {
        format!("Steer {agent_title} on the current turn…")
    } else {
        format!("Message {agent_title}…")
    };

    let (draft_key, input_entity) = ensure_agent_composer_input(
        session,
        target,
        presentation,
        window_id,
        placeholder,
        bump,
        cx,
    );
    let input_text = input_entity.read(cx).text().to_owned();
    let draft_text = draft_quotes::full_draft(session, &target.thread_id, &input_text);
    let staged = staged_attachments(&target.thread_id, cx);
    let draft_is_blank = draft_text.trim().is_empty();
    let has_staged = !staged.is_empty();
    let any_uploading = staged.iter().any(StagedComposerAttachment::is_uploading);
    let any_failed = staged.iter().any(StagedComposerAttachment::is_failed);
    let is_submitting = cx
        .try_global::<ComposerAttachmentsState>()
        .is_some_and(|state| state.submitting_threads.contains(&target.thread_id));
    let steer_blocks_staged = has_staged
        && selected_delivery_mode(session, target, presentation, cx) == v1::SendDeliveryMode::Steer;
    let can_send = (!draft_is_blank || has_staged)
        && !any_uploading
        && !any_failed
        && !is_submitting
        && !steer_blocks_staged;

    let send_tooltip = if is_submitting {
        "Sending message with attachments…"
    } else if any_uploading {
        "Uploading attachments…"
    } else if any_failed {
        "Retry or remove failed attachments before sending"
    } else if steer_blocks_staged {
        "Steer doesn't support attachments"
    } else if draft_is_blank && has_staged {
        "Send attachments"
    } else if draft_is_blank {
        "Type a message to send"
    } else {
        "Send message"
    };
    let send_target = target.clone();
    let send_input = input_entity.clone();
    let send = composer::send_button(
        "agent-chat-queue",
        can_send,
        !overlay_owns_focus,
        send_tooltip,
        bump,
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        let text = draft_quotes::full_draft(s, &send_target.thread_id, send_input.read(cx).text());
        StagedComposerAttachment::submit_for_target(s, &send_target, &text, presentation, cx);
    }));

    let stop_spec = composer_stop_spec(session, &target.agent_id);
    let agent_state = session
        .agent(&target.agent_id)
        .and_then(DesktopSession::agent_state);
    let stop = composer::shows_stop(agent_state, stop_spec).then(|| {
        let stop_target = target.clone();
        composer::stop_button("agent-chat-stop", stop_spec, bump)
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                s.dispatch_agent_action(stop_target.clone(), stop_spec.action, window, cx);
            }))
            .into_any_element()
    });

    let route_agent_id = target.agent_id.clone();
    let route_picker_active = session.route_picker_open
        && session.route_picker_target_agent.as_deref() == Some(target.agent_id.as_str());
    let route = composer::route_pill(
        "agent-chat-route-pill",
        &session.snapshot,
        resolve_agent_route_view(&session.snapshot, &target.agent_id),
        route_picker_active,
        bump,
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.open_route_picker_for(Some(route_agent_id.clone()), cx);
    }));

    let footer = composer::ComposerFooter {
        route: route.into_any_element(),
        context: roomy
            .then(|| composer::context_pill(&session.snapshot, &target.agent_id, bump))
            .flatten()
            .map(IntoElement::into_any_element),
        stop,
        modes: composer::mode_control(session, target, presentation, cx),
        send: send.into_any_element(),
    };

    // Paste capture for media/attachment clipboard entries; plain text falls through to TextInput.
    let paste_target = target.clone();
    let is_running = session.is_thread_running(&target.thread_id);
    let quote_chips = draft_quotes::render_quote_chips(session, &target.thread_id, bump, cx);
    let citation_strip = citations::render_composer_citation_strip_for_app(&target.thread_id, cx);
    let slash_dismissed = delivery::is_slash_popup_dismissed(&target.thread_id, cx);
    let slash_popup = {
        let tid = target.thread_id.clone();
        let slash_input = input_entity.clone();
        let slash_draft_key = draft_key.clone();
        let slash_session = cx.entity();
        delivery::render_slash_command_popup(
            &input_text,
            slash_dismissed,
            move |_, window, cx| {
                if is_running {
                    let completed = "/clear ".to_owned();
                    slash_input.update(cx, |ti, cx| ti.set_text(completed.clone(), cx));
                    let completed =
                        draft_quotes::full_draft(slash_session.read(cx), &tid, &completed);
                    cx.default_global::<AgentChatInputState>()
                        .last_synced_drafts
                        .insert(slash_draft_key.clone(), completed.clone());
                    slash_session.update(cx, |s, cx| s.set_thread_draft(&tid, completed, cx));
                    slash_input.update(cx, |ti, cx| ti.focus(window, cx));
                } else {
                    let current = draft_quotes::full_draft(
                        slash_session.read(cx),
                        &tid,
                        slash_input.read(cx).text(),
                    );
                    delivery::set_slash_popup_dismissed(&tid, false, cx);
                    slash_session.update(cx, |s, cx| {
                        s.clear_context_for_thread_with_draft(tid.clone(), Some(current), cx);
                    });
                }
                window.refresh();
            },
            cx,
        )
    };

    let esc_input = input_entity.clone();
    let esc_thread_id = target.thread_id.clone();
    let box_el = composer::composer_card(
        SharedString::from(format!("agent-chat-composer-{draft_key}")),
        compact,
    )
    .capture_key_down(cx.listener(move |s, event: &KeyDownEvent, _window, cx| {
        let ks = &event.keystroke;
        if ks.key == "escape"
            && !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt
            && !ks.modifiers.shift
        {
            let current = esc_input.read(cx).text().to_owned();
            let dismissed = delivery::is_slash_popup_dismissed(&esc_thread_id, cx);
            if delivery::should_show_slash_popup(&current, dismissed) {
                delivery::set_slash_popup_dismissed(&esc_thread_id, true, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }
        if ks.key != "v" || !is_primary_mod(&ks.modifiers) || ks.modifiers.alt {
            return;
        }
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let has_image_entry = item.entries().iter().any(|entry| match entry {
            ClipboardEntry::Image(_) => true,
            ClipboardEntry::ExternalPaths(paths) => paths.paths().iter().any(|path| {
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .and_then(SupportedImageFormat::from_extension)
                    .is_some()
                    && !path.is_dir()
            }),
            ClipboardEntry::String(_) => false,
        });
        if !has_image_entry {
            return;
        }
        match stage_clipboard_item(&paste_target.thread_id, &item, cx) {
            Ok(0) => {}
            Ok(_) => {
                StagedComposerAttachment::start_uploads_for_target(s, &paste_target, cx);
                cx.stop_propagation();
            }
            Err(error) => {
                s.push_error_toast("Attachment rejected", Some(error.to_string().into()), cx);
                cx.stop_propagation();
            }
        }
    }))
    .drag_over::<ExternalPaths>(|style, _, _, _| {
        style
            .bg(theme::RAISED)
            .border_color(theme::ACCENT)
            .border_2()
    })
    .on_drop::<ExternalPaths>({
        let drop_target = target.clone();
        let drop_session = cx.entity();
        move |paths: &ExternalPaths, _window, cx: &mut App| match stage_dropped_paths(
            &drop_target.thread_id,
            paths.paths(),
            cx,
        ) {
            Ok(0) => {}
            Ok(_) => {
                drop_session.update(cx, |s, cx| {
                    StagedComposerAttachment::start_uploads_for_target(s, &drop_target, cx);
                });
            }
            Err(error) => {
                drop_session.update(cx, |s, cx| {
                    s.push_error_toast(
                        "Dropped attachment rejected",
                        Some(error.to_string().into()),
                        cx,
                    );
                });
            }
        }
    })
    .children(quote_chips)
    .children(citation_strip)
    .children(has_staged.then(|| render_staged_strip(target, &staged, bump, cx)))
    .child(composer::input_slot(
        "agent-chat-input".into(),
        compact,
        input_entity,
    ))
    .child(footer.render());

    let staged_handoff = session.staged_handoffs.get(&target.agent_id).map(|staged| {
        render_staged_handoff_pill(
            &target.agent_id,
            staged,
            session.is_handoff_backend_queued(&target.agent_id),
            bump,
            cx,
        )
    });
    composer::composer_stack(
        slash_popup.map(IntoElement::into_any_element),
        staged_handoff,
        queue_strip,
        box_el,
    )
}
