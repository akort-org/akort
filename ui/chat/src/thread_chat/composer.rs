//! The composer of one thread, configured by the surface that shows it.

mod send_gate;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, ExternalPaths, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div,
};

use crate::agent_chat::{
    IncomingAttachment, StagedComposerAttachment, StopButtonSpec, citations, composer as chrome,
    delivery, draft_quotes, reading_attachments, render_staged_handoff_pill, stage_in_background,
    staged_attachments,
};
use crate::v1;
use akort_ui_kit::shortcuts::is_primary_mod;
use akort_ui_kit::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use akort_ui_kit::theme;
use akort_ui_session::composer::inputs::{self, ComposerMount};
use akort_ui_session::session::{
    AgentAction, AgentPresentation, AgentTarget, DesktopSession, resolve_agent_route_view,
};

use send_gate::SendGate;

/// Why a composer cannot be used now; asked again when something is sent, pasted or dropped.
type BlockReason = fn(&DesktopSession, &AgentTarget) -> Option<&'static str>;
type StopHandler =
    fn(&mut DesktopSession, &AgentTarget, AgentAction, &mut Window, &mut Context<DesktopSession>);

pub(crate) struct ComposerIds {
    pub(crate) card: SharedString,
    pub(crate) input: SharedString,
    pub(crate) send: &'static str,
    pub(crate) stop: &'static str,
    pub(crate) route: &'static str,
}

/// What one surface decides about its composer; everything else is the same on all of them.
pub(crate) struct ComposerConfig<'a> {
    pub(crate) target: &'a AgentTarget,
    pub(crate) mount: ComposerMount,
    pub(crate) draft_key: String,
    pub(crate) ids: ComposerIds,
    /// Gives way to the reason while the composer is blocked.
    pub(crate) placeholder: String,
    pub(crate) block: BlockReason,
    pub(crate) bump: f32,
    pub(crate) compact: bool,
    pub(crate) shows_context: bool,
    pub(crate) send_is_primary: bool,
    pub(crate) stop: StopButtonSpec,
    pub(crate) on_stop: StopHandler,
    pub(crate) route_picker_active: bool,
    /// Repaints the surface this composer is on.
    pub(crate) repaint: fn(&mut Window, &mut App),
    pub(crate) queue_strip: Option<AnyElement>,
}

/// Completes the input to `/clear `, ready for a message.
fn complete_clear(
    session: &mut DesktopSession,
    thread_id: &str,
    draft_key: &str,
    input: &Entity<TextInput>,
    cx: &mut Context<DesktopSession>,
) {
    let completed = "/clear ";
    input.update(cx, |ti, cx| ti.set_text(completed.to_owned(), cx));
    let draft = draft_quotes::full_draft(session, thread_id, completed);
    inputs::set_shown_draft(draft_key, Some(draft.clone()), cx);
    session.set_thread_draft(thread_id, draft, cx);
}

/// Stages pasted or dropped items, or says why this composer takes none.
fn attach(
    session: &mut DesktopSession,
    target: &AgentTarget,
    block: BlockReason,
    items: Vec<IncomingAttachment>,
    rejected_title: &'static str,
    cx: &mut Context<DesktopSession>,
) {
    let no_thread = target
        .thread_id
        .is_empty()
        .then_some("This agent has no thread to attach files to");
    if let Some(reason) = block(session, target).or(no_thread) {
        session.push_error_toast(reason, None, cx);
        return;
    }
    stage_in_background(target, items, rejected_title, cx);
}

fn subscribe(
    target: AgentTarget,
    draft_key: String,
    block: BlockReason,
    input: &Entity<TextInput>,
    cx: &mut Context<DesktopSession>,
) -> Subscription {
    cx.subscribe(input, move |session, input, event: &TextInputEvent, cx| {
        let thread_id = target.thread_id.as_str();
        if let Some(reason) = block(session, &target) {
            if matches!(
                event,
                TextInputEvent::Submit | TextInputEvent::SecondarySubmit
            ) {
                session.push_error_toast(reason, None, cx);
            }
            return;
        }
        match event {
            TextInputEvent::Change(text) => {
                delivery::set_slash_popup_dismissed(thread_id, false, cx);
                let (draft, resync) = draft_quotes::edited_draft(session, thread_id, text);
                inputs::set_shown_draft(&draft_key, (!resync).then(|| draft.clone()), cx);
                session.set_thread_draft(thread_id, draft, cx);
            }
            TextInputEvent::Submit => {
                let draft = draft_quotes::full_draft(session, thread_id, input.read(cx).text());
                StagedComposerAttachment::submit_for_target(session, &target, &draft, cx);
            }
            TextInputEvent::SecondarySubmit => {
                let draft = draft_quotes::full_draft(session, thread_id, input.read(cx).text());
                StagedComposerAttachment::steer_for_target(session, &target, &draft, cx);
            }
            TextInputEvent::Tab(false) => {
                let dismissed = delivery::is_slash_popup_dismissed(thread_id, cx);
                if delivery::should_show_slash_popup(input.read(cx).text(), dismissed) {
                    complete_clear(session, thread_id, &draft_key, &input, cx);
                }
            }
            TextInputEvent::TertiarySubmit
            | TextInputEvent::Up
            | TextInputEvent::Down
            | TextInputEvent::Tab(true) => {}
        }
    })
}

impl ComposerConfig<'_> {
    /// The input of this composer, showing the thread's draft and wired to it.
    pub(crate) fn mount_input(
        &self,
        session: &DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) -> Entity<TextInput> {
        let placeholder = (self.block)(session, self.target).unwrap_or(&self.placeholder);
        let mut config = TextInputConfig::composer(placeholder.to_owned());
        config.font_size = theme::size::CONVERSATION + self.bump;
        config.line_height = 20.0 + self.bump;
        let input = text_input::input_for(&self.draft_key, config, cx);

        let thread_id = self.target.thread_id.as_str();
        let surface = match self.mount {
            ComposerMount::Coordinator => Some(delivery::ComposerSurface::Coordinator),
            ComposerMount::Agent(AgentPresentation::Inline) => {
                Some(delivery::ComposerSurface::InlineAgent)
            }
            ComposerMount::Agent(AgentPresentation::Detached) => None,
        };
        if let Some(surface) = surface {
            delivery::retarget(surface, thread_id, cx);
        }
        inputs::mount_composer(self.mount, &self.draft_key, thread_id, &input, cx);
        inputs::sync_draft(&self.draft_key, session.thread_draft(thread_id), cx);
        if inputs::needs_subscription(&self.draft_key, cx) {
            let subscription = subscribe(
                self.target.clone(),
                self.draft_key.clone(),
                self.block,
                &input,
                cx,
            );
            inputs::set_subscription(&self.draft_key, subscription, cx);
        }
        input
    }

    pub(crate) fn render(
        self,
        session: &DesktopSession,
        input: Entity<TextInput>,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let Self { target, bump, .. } = self;
        let thread_id = target.thread_id.as_str();
        let blocked = (self.block)(session, target);
        let staged = staged_attachments(thread_id, cx);
        let reading = reading_attachments(thread_id, cx);
        let has_attachments = !staged.is_empty() || !reading.is_empty();

        let footer = chrome::ComposerFooter {
            route: match blocked {
                Some(_) => div().into_any_element(),
                None => self.render_route(session, cx),
            },
            context: self
                .shows_context
                .then(|| chrome::context_pill(&session.snapshot, &target.agent_id, bump))
                .flatten()
                .map(IntoElement::into_any_element),
            stop: self.render_stop(session, cx),
            modes: chrome::mode_control(session, target, cx),
            send: self.render_send(session, &staged, !reading.is_empty(), &input, cx),
        };
        let slash_popup = match blocked {
            Some(_) => None,
            None => self.render_slash_popup(&input, cx),
        };
        let quote_chips = draft_quotes::render_quote_chips(session, thread_id, bump, cx);
        let citation_strip = citations::render_composer_citation_strip_for_app(thread_id, cx);
        let staged_strip = has_attachments
            .then(|| chrome::render_staged_strip(target, &staged, &reading, bump, cx));

        let block = self.block;
        let key_input = input.clone();
        let key_target = target.clone();
        let drop_target = target.clone();
        let card = chrome::composer_card(self.ids.card, self.compact)
            .capture_key_down(cx.listener(move |s, event: &KeyDownEvent, _, cx| {
                on_key(s, &key_target, block, &key_input, event, cx);
            }))
            .when(blocked.is_none(), |card| {
                card.drag_over::<ExternalPaths>(|style, _, _, _| {
                    style
                        .bg(theme::RAISED)
                        .border_color(theme::ACCENT)
                        .border_2()
                })
            })
            .on_drop(cx.listener(move |s, paths: &ExternalPaths, _, cx| {
                let paths = paths.paths().iter().cloned();
                let items = paths.map(IncomingAttachment::File).collect();
                attach(
                    s,
                    &drop_target,
                    block,
                    items,
                    "Dropped attachment rejected",
                    cx,
                );
            }))
            .children(quote_chips)
            .children(citation_strip)
            .children(staged_strip)
            .child(chrome::input_slot(self.ids.input, self.compact, input))
            .child(footer.render());

        let staged_handoff = session.staged_handoffs.get(&target.agent_id).map(|staged| {
            let is_queued = session.is_handoff_backend_queued(&target.agent_id);
            render_staged_handoff_pill(&target.agent_id, staged, is_queued, bump, cx)
        });
        chrome::composer_stack(slash_popup, staged_handoff, self.queue_strip, card)
    }

    fn render_send(
        &self,
        session: &DesktopSession,
        staged: &[StagedComposerAttachment],
        is_reading: bool,
        input: &Entity<TextInput>,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let thread_id = self.target.thread_id.as_str();
        let draft = draft_quotes::full_draft(session, thread_id, input.read(cx).text());
        let gate = SendGate {
            blocked: (self.block)(session, self.target),
            retry: chrome::unanswered(session, self.target, cx),
            is_submitting: session.is_submitting(thread_id, cx),
            is_reading,
            is_uploading: staged.iter().any(StagedComposerAttachment::is_uploading),
            has_failed: staged.iter().any(StagedComposerAttachment::is_failed),
            steers: session.delivery_mode(thread_id, cx) == v1::SendDeliveryMode::Steer,
            has_attachments: is_reading || !staged.is_empty(),
            draft_is_blank: draft.trim().is_empty(),
        };
        let (enabled, tooltip) = gate.resolve();
        let block = self.block;
        let target = self.target.clone();
        let input = input.clone();
        chrome::send_button(
            self.ids.send,
            enabled,
            self.send_is_primary,
            tooltip,
            self.bump,
        )
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if let Some(reason) = block(s, &target) {
                s.push_error_toast(reason, None, cx);
                return;
            }
            let draft = draft_quotes::full_draft(s, &target.thread_id, input.read(cx).text());
            StagedComposerAttachment::submit_for_target(s, &target, &draft, cx);
        }))
        .into_any_element()
    }

    fn render_stop(
        &self,
        session: &DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) -> Option<AnyElement> {
        let agent_state = session
            .agent(&self.target.agent_id)
            .and_then(DesktopSession::agent_state);
        if !chrome::shows_stop(agent_state, self.stop) {
            return None;
        }
        let (on_stop, action) = (self.on_stop, self.stop.action);
        let target = self.target.clone();
        let button = chrome::stop_button(self.ids.stop, self.stop, self.bump).on_click(
            cx.listener(move |s, _: &ClickEvent, window, cx| {
                on_stop(s, &target, action, window, cx);
            }),
        );
        Some(button.into_any_element())
    }

    fn render_route(
        &self,
        session: &DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let agent_id = self.target.agent_id.clone();
        chrome::route_pill(
            self.ids.route,
            &session.snapshot,
            resolve_agent_route_view(&session.snapshot, &agent_id),
            self.route_picker_active,
            self.bump,
        )
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.open_route_picker_for(Some(agent_id.clone()), cx);
        }))
        .into_any_element()
    }

    fn render_slash_popup(
        &self,
        input: &Entity<TextInput>,
        cx: &mut Context<DesktopSession>,
    ) -> Option<AnyElement> {
        let thread_id = self.target.thread_id.clone();
        let draft_key = self.draft_key.clone();
        let repaint = self.repaint;
        let session = cx.entity();
        let popup_input = input.clone();
        delivery::render_slash_command_popup(
            input.read(cx).text(),
            delivery::is_slash_popup_dismissed(&thread_id, cx),
            move |_, window, cx| {
                let input = &popup_input;
                session.update(cx, |s, cx| {
                    if s.is_thread_running(&thread_id) {
                        complete_clear(s, &thread_id, &draft_key, input, cx);
                        input.update(cx, |ti, cx| ti.focus(window, cx));
                    } else {
                        let draft = draft_quotes::full_draft(s, &thread_id, input.read(cx).text());
                        delivery::set_slash_popup_dismissed(&thread_id, false, cx);
                        s.clear_context_from_composer(&thread_id, draft, cx);
                    }
                });
                repaint(window, cx);
            },
            cx,
        )
        .map(IntoElement::into_any_element)
    }
}

/// Escape closes the slash popup and a paste takes attachments; every other key is the input's.
fn on_key(
    session: &mut DesktopSession,
    target: &AgentTarget,
    block: BlockReason,
    input: &Entity<TextInput>,
    event: &KeyDownEvent,
    cx: &mut Context<DesktopSession>,
) {
    let ks = &event.keystroke;
    let held = &ks.modifiers;
    if ks.key == "escape" && !(held.control || held.platform || held.alt || held.shift) {
        let dismissed = delivery::is_slash_popup_dismissed(&target.thread_id, cx);
        if delivery::should_show_slash_popup(input.read(cx).text(), dismissed) {
            delivery::set_slash_popup_dismissed(&target.thread_id, true, cx);
            cx.stop_propagation();
            cx.notify();
        }
        return;
    }
    if ks.key != "v" || !is_primary_mod(held) || held.alt {
        return;
    }
    let items = cx
        .read_from_clipboard()
        .map(IncomingAttachment::from_clipboard)
        .unwrap_or_default();
    if !items.is_empty() {
        attach(session, target, block, items, "Attachment rejected", cx);
        cx.stop_propagation();
    }
}
