//! Coordinator composer input binding and footer.

use super::*;
use crate::session::AgentAction;
use crate::views::agent_chat::composer as chrome;

pub(super) fn coordinator_queue_is_primary_for(
    active_tab: PanelTab,
    inline_agent_open: bool,
    overlay_owns_focus: bool,
    settings_or_management_open: bool,
    standalone_popout: bool,
) -> bool {
    let panel_owns_primary = !standalone_popout
        && (inline_agent_open || active_tab == PanelTab::NeedsYou || settings_or_management_open);
    !overlay_owns_focus && !panel_owns_primary
}

fn coordinator_queue_is_primary(session: &DesktopSession, standalone_popout: bool) -> bool {
    let overlay_owns_focus = if standalone_popout {
        false
    } else {
        session.main_window_overlay_open()
    };
    let settings_or_management_open = session.full_page_open();
    coordinator_queue_is_primary_for(
        session.active_tab,
        session.inline_agent.is_some(),
        overlay_owns_focus,
        settings_or_management_open,
        standalone_popout,
    )
}

fn ensure_coordinator_input(
    session: &DesktopSession,
    target: &AgentTarget,
    standalone_popout: bool,
    placeholder: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> (String, Entity<TextInput>) {
    let draft_key = if standalone_popout {
        format!("coordinator-composer:popout:{}", target.agent_id)
    } else if let Some(win_id) = session.main_window_id {
        format!("coordinator-composer:main:{win_id:?}:{}", target.agent_id)
    } else {
        format!("coordinator-composer:main:{}", target.agent_id)
    };
    let mut config = TextInputConfig::composer(placeholder);
    config.font_size = theme::size::CONVERSATION + bump;
    config.line_height = 20.0 + bump;
    let input = text_input::input_for(&draft_key, config, cx);

    if !standalone_popout {
        let handle = input.focus_handle(cx);
        cx.default_global::<CoordinatorComposerState>().focus_handle = Some(handle);
    }

    let ext_draft = session.thread_draft(&target.thread_id);
    let needs_sync = cx
        .try_global::<CoordinatorComposerState>()
        .and_then(|s| s.last_synced_drafts.get(&draft_key))
        .is_none_or(|prev| prev != &ext_draft);
    if needs_sync {
        let (_, body) = agent_chat::draft_quotes::split_draft(&ext_draft);
        input.update(cx, |ti, cx| ti.sync_external(&body, cx));
        cx.default_global::<CoordinatorComposerState>()
            .last_synced_drafts
            .insert(draft_key.clone(), ext_draft);
    }

    let entity_id = input.entity_id();
    let needs_sub = cx
        .try_global::<CoordinatorComposerState>()
        .and_then(|s| s.subscriptions.get(&draft_key))
        .is_none_or(|(id, thread_id, _)| *id != entity_id || *thread_id != target.thread_id);

    let presentation = if standalone_popout {
        AgentPresentation::Detached
    } else {
        AgentPresentation::Inline
    };
    if needs_sub {
        let sub_target = target.clone();
        let sub_key = draft_key.clone();
        let sub = cx.subscribe(
            &input,
            move |s, entity, event: &TextInputEvent, cx| match event {
                _ if sub_target.thread_id.is_empty() => {
                    if matches!(
                        event,
                        TextInputEvent::Submit | TextInputEvent::SecondarySubmit
                    ) && let Some(reason) =
                        phase::composer_block(s, &sub_target, standalone_popout)
                    {
                        s.push_error_toast(reason, None, cx);
                    }
                }
                TextInputEvent::Change(text) => {
                    agent_chat::delivery::set_slash_popup_dismissed(
                        &sub_target.thread_id,
                        false,
                        cx,
                    );
                    let (draft, resync) =
                        agent_chat::draft_quotes::edited_draft(s, &sub_target.thread_id, text);
                    let synced = &mut cx
                        .default_global::<CoordinatorComposerState>()
                        .last_synced_drafts;
                    if resync {
                        synced.remove(&sub_key);
                    } else {
                        synced.insert(sub_key.clone(), draft.clone());
                    }
                    s.set_thread_draft(&sub_target.thread_id, draft, cx);
                }
                TextInputEvent::Submit => {
                    let current = agent_chat::draft_quotes::full_draft(
                        s,
                        &sub_target.thread_id,
                        entity.read(cx).text(),
                    );
                    agent_chat::StagedComposerAttachment::submit_for_target(
                        s,
                        &sub_target,
                        &current,
                        presentation,
                        cx,
                    );
                }
                TextInputEvent::SecondarySubmit => {
                    let current = agent_chat::draft_quotes::full_draft(
                        s,
                        &sub_target.thread_id,
                        entity.read(cx).text(),
                    );
                    agent_chat::StagedComposerAttachment::steer_for_target(
                        s,
                        &sub_target,
                        &current,
                        cx,
                    );
                }
                TextInputEvent::Tab(false) => {
                    let current = entity.read(cx).text().to_owned();
                    let dismissed =
                        agent_chat::delivery::is_slash_popup_dismissed(&sub_target.thread_id, cx);
                    if agent_chat::delivery::should_show_slash_popup(&current, dismissed) {
                        let completed = "/clear ".to_owned();
                        entity.update(cx, |ti, cx| ti.set_text(completed.clone(), cx));
                        let completed = agent_chat::draft_quotes::full_draft(
                            s,
                            &sub_target.thread_id,
                            &completed,
                        );
                        cx.default_global::<CoordinatorComposerState>()
                            .last_synced_drafts
                            .insert(sub_key.clone(), completed.clone());
                        s.set_thread_draft(&sub_target.thread_id, completed, cx);
                    }
                }
                TextInputEvent::TertiarySubmit
                | TextInputEvent::Up
                | TextInputEvent::Down
                | TextInputEvent::Tab(true) => {}
            },
        );
        cx.default_global::<CoordinatorComposerState>()
            .subscriptions
            .insert(
                draft_key.clone(),
                (entity_id, target.thread_id.clone(), sub),
            );
    }

    cx.default_global::<CoordinatorComposerState>()
        .inputs
        .insert(draft_key.clone(), (target.thread_id.clone(), input.clone()));

    (draft_key, input)
}

pub(super) fn render_composer(
    session: &DesktopSession,
    layout: &LayoutRects,
    target: &AgentTarget,
    standalone_popout: bool,
    queue_strip: Option<AnyElement>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let target_name = if standalone_popout {
        session
            .agent(&target.agent_id)
            .map(|a| a.title.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| target.agent_id.clone())
    } else {
        "Coordinator".to_owned()
    };
    let blocked = phase::composer_block(session, target, standalone_popout);
    let placeholder = blocked.map_or_else(|| format!("Message {target_name}…"), str::to_owned);

    let (draft_key, input_entity) =
        ensure_coordinator_input(session, target, standalone_popout, placeholder, bump, cx);
    let input_text = input_entity.read(cx).text().to_owned();
    let draft_text = agent_chat::draft_quotes::full_draft(session, &target.thread_id, &input_text);
    let draft_is_blank = draft_text.trim().is_empty();
    let presentation = if standalone_popout {
        AgentPresentation::Detached
    } else {
        AgentPresentation::Inline
    };
    let is_running = session.is_thread_running(&target.thread_id);
    let quote_chips =
        agent_chat::draft_quotes::render_quote_chips(session, &target.thread_id, bump, cx);
    let citation_strip =
        agent_chat::citations::render_composer_citation_strip_for_app(&target.thread_id, cx);
    let slash_dismissed = agent_chat::delivery::is_slash_popup_dismissed(&target.thread_id, cx);
    let slash_popup = if blocked.is_some() {
        None
    } else {
        let tid = target.thread_id.clone();
        let slash_input = input_entity.clone();
        let slash_draft_key = draft_key.clone();
        let slash_session = cx.entity();
        agent_chat::delivery::render_slash_command_popup(
            &input_text,
            slash_dismissed,
            move |_, window, cx| {
                if is_running {
                    let completed = "/clear ".to_owned();
                    slash_input.update(cx, |ti, cx| ti.set_text(completed.clone(), cx));
                    let completed = agent_chat::draft_quotes::full_draft(
                        slash_session.read(cx),
                        &tid,
                        &completed,
                    );
                    cx.default_global::<CoordinatorComposerState>()
                        .last_synced_drafts
                        .insert(slash_draft_key.clone(), completed.clone());
                    slash_session.update(cx, |s, cx| s.set_thread_draft(&tid, completed, cx));
                    slash_input.update(cx, |ti, cx| ti.focus(window, cx));
                } else {
                    let current = agent_chat::draft_quotes::full_draft(
                        slash_session.read(cx),
                        &tid,
                        slash_input.read(cx).text(),
                    );
                    agent_chat::delivery::set_slash_popup_dismissed(&tid, false, cx);
                    slash_session.update(cx, |s, cx| {
                        s.clear_context_for_thread_with_draft(tid.clone(), Some(current), cx);
                    });
                }
                window.refresh();
            },
            cx,
        )
    };

    let send_target = target.clone();
    let send_input = input_entity.clone();
    let send = chrome::send_button(
        "composer-queue",
        !draft_is_blank && blocked.is_none(),
        coordinator_queue_is_primary(session, standalone_popout),
        match blocked {
            Some(reason) => reason,
            None if draft_is_blank => "Type a message to send",
            None => "Send message",
        },
        bump,
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        if let Some(reason) = blocked {
            s.push_error_toast(reason, None, cx);
            return;
        }
        let text = agent_chat::draft_quotes::full_draft(
            s,
            &send_target.thread_id,
            send_input.read(cx).text(),
        );
        agent_chat::StagedComposerAttachment::submit_for_target(
            s,
            &send_target,
            &text,
            presentation,
            cx,
        );
    }));

    let stop_spec = agent_chat::StopButtonSpec {
        icon: "square",
        label: "Stop",
        action: AgentAction::StopAgentOrSubtree,
    };
    let agent_state = session
        .agent(&target.agent_id)
        .and_then(DesktopSession::agent_state);
    let stop = chrome::shows_stop(agent_state, stop_spec).then(|| {
        let stop_target = target.agent_id.clone();
        chrome::stop_button("composer-stop", stop_spec, bump)
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.stop_agent(&stop_target, cx);
            }))
            .into_any_element()
    });

    let route_agent_id = target.agent_id.clone();
    let route_picker_active = session.route_picker_open
        && session
            .route_picker_target_agent
            .as_deref()
            .is_none_or(|id| id == target.agent_id);
    let route = chrome::route_pill(
        "composer-route-pill",
        &session.snapshot,
        resolve_agent_route_view(&session.snapshot, &target.agent_id),
        route_picker_active,
        bump,
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.open_route_picker_for(Some(route_agent_id.clone()), cx);
    }));

    let footer = chrome::ComposerFooter {
        route: if blocked.is_some() {
            div().into_any_element()
        } else {
            route.into_any_element()
        },
        context: chrome::context_pill(&session.snapshot, &target.agent_id, bump)
            .map(IntoElement::into_any_element),
        stop,
        modes: chrome::mode_control(session, target, presentation, cx),
        send: send.into_any_element(),
    };

    let esc_input = input_entity.clone();
    let esc_thread_id = target.thread_id.clone();
    let card = chrome::composer_card(
        SharedString::from(format!("composer-box-{draft_key}")),
        false,
    )
    .capture_key_down(cx.listener(move |_, event: &KeyDownEvent, _window, cx| {
        let ks = &event.keystroke;
        if ks.key == "escape"
            && !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt
            && !ks.modifiers.shift
        {
            let current = esc_input.read(cx).text().to_owned();
            let dismissed = agent_chat::delivery::is_slash_popup_dismissed(&esc_thread_id, cx);
            if agent_chat::delivery::should_show_slash_popup(&current, dismissed) {
                agent_chat::delivery::set_slash_popup_dismissed(&esc_thread_id, true, cx);
                cx.stop_propagation();
                cx.notify();
            }
        }
    }))
    .children(quote_chips)
    .children(citation_strip)
    .child(chrome::input_slot(
        SharedString::from(format!("composer-input-{draft_key}")),
        false,
        input_entity,
    ))
    .child(footer.render());

    let staged_handoff = session.staged_handoffs.get(&target.agent_id).map(|staged| {
        agent_chat::render_staged_handoff_pill(
            &target.agent_id,
            staged,
            session.is_handoff_backend_queued(&target.agent_id),
            bump,
            cx,
        )
    });
    chrome::composer_stack(
        slash_popup.map(IntoElement::into_any_element),
        staged_handoff,
        queue_strip,
        card,
    )
}
