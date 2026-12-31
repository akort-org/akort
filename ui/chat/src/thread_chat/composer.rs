//! The composer of one thread, configured by the surface that shows it.

mod picker;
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
use crate::coordinator::resolve_composer_target;
use crate::v1;
use akort_ui_kit::shortcuts::is_primary_mod;
use akort_ui_kit::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use akort_ui_kit::theme;
use akort_ui_session::composer::inputs::{self, ComposerMount};
use akort_ui_session::session::{
    AgentAction, AgentPresentation, AgentTarget, DesktopSession, resolve_agent_route_view,
};

use send_gate::SendGate;

const CONVERSATION_CHANGED: &str = "The conversation changed; try again";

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

/// The conversation a composer was drawn for, which its surface may have left since.
#[derive(Clone)]
struct Binding {
    target: AgentTarget,
    mount: ComposerMount,
    block: BlockReason,
}

impl Binding {
    /// The target to send to or stage on now, or why there is none.
    fn live_target(&self, session: &DesktopSession) -> Result<AgentTarget, &'static str> {
        let live = match self.mount {
            ComposerMount::Coordinator => resolve_composer_target(session, ""),
            ComposerMount::Agent(AgentPresentation::Inline) => {
                session.inline_agent.clone().ok_or(CONVERSATION_CHANGED)?
            }
            ComposerMount::Agent(AgentPresentation::Detached) => self.target.clone(),
        };
        if let Some(reason) = (self.block)(session, &live) {
            return Err(reason);
        }
        // The mission of a conversation can become known after it was drawn.
        let is_same =
            live.thread_id == self.target.thread_id && live.agent_id == self.target.agent_id;
        is_same.then_some(live).ok_or(CONVERSATION_CHANGED)
    }

    /// Runs `act` on the live target, or says why nothing happens.
    fn act(
        &self,
        session: &mut DesktopSession,
        cx: &mut Context<DesktopSession>,
        act: impl FnOnce(&mut DesktopSession, &AgentTarget, &mut Context<DesktopSession>),
    ) {
        match self.live_target(session) {
            Ok(target) => act(session, &target, cx),
            Err(reason) => {
                session.push_error_toast(reason, None, cx);
            }
        }
    }

    /// Like `act`, for what needs a thread to hold files.
    fn act_on_files(
        &self,
        session: &mut DesktopSession,
        cx: &mut Context<DesktopSession>,
        act: impl FnOnce(&AgentTarget, &mut Context<DesktopSession>),
    ) {
        self.act(session, cx, |session, target, cx| {
            if target.thread_id.is_empty() {
                let reason = "This agent has no thread to attach files to";
                session.push_error_toast(reason, None, cx);
                return;
            }
            act(target, cx);
        });
    }

    /// Stages pasted, dropped or picked items on the live target.
    fn attach(
        &self,
        session: &mut DesktopSession,
        items: Vec<IncomingAttachment>,
        rejected_title: &'static str,
        cx: &mut Context<DesktopSession>,
    ) {
        self.act_on_files(session, cx, |target, cx| {
            stage_in_background(target, items, rejected_title, cx);
        });
    }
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

fn subscribe(
    binding: Binding,
    draft_key: String,
    input: &Entity<TextInput>,
    cx: &mut Context<DesktopSession>,
) -> Subscription {
    cx.subscribe(input, move |session, input, event: &TextInputEvent, cx| {
        let thread_id = binding.target.thread_id.as_str();
        let is_blocked = (binding.block)(session, &binding.target).is_some();
        match event {
            TextInputEvent::Submit => binding.act(session, cx, |session, target, cx| {
                let draft = draft_quotes::full_draft(session, thread_id, input.read(cx).text());
                StagedComposerAttachment::submit_for_target(session, target, &draft, cx);
            }),
            TextInputEvent::SecondarySubmit => binding.act(session, cx, |session, target, cx| {
                let draft = draft_quotes::full_draft(session, thread_id, input.read(cx).text());
                StagedComposerAttachment::steer_for_target(session, target, &draft, cx);
            }),
            _ if is_blocked => {}
            TextInputEvent::Change(text) => {
                delivery::set_slash_popup_dismissed(thread_id, false, cx);
                let (draft, resync) = draft_quotes::edited_draft(session, thread_id, text);
                inputs::set_shown_draft(&draft_key, (!resync).then(|| draft.clone()), cx);
                session.set_thread_draft(thread_id, draft, cx);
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
    fn binding(&self) -> Binding {
        Binding {
            target: self.target.clone(),
            mount: self.mount,
            block: self.block,
        }
    }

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
            let subscription = subscribe(self.binding(), self.draft_key.clone(), &input, cx);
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
            attach: blocked.is_none().then(|| self.render_attach(cx)),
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

        let key_input = input.clone();
        let key_binding = self.binding();
        let drop_binding = self.binding();
        let card = chrome::composer_card(self.ids.card, self.compact)
            .capture_key_down(cx.listener(move |s, event: &KeyDownEvent, _, cx| {
                on_key(s, &key_binding, &key_input, event, cx);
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
                drop_binding.attach(s, items, "Dropped attachment rejected", cx);
            }))
            .children(chrome::draft_notices(
                session.draft_notices(thread_id),
                bump,
            ))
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
        let binding = self.binding();
        let input = input.clone();
        let button = chrome::send_button(
            self.ids.send,
            if session.is_saving_message(thread_id) {
                "Sending…"
            } else {
                "Send"
            },
            enabled,
            self.send_is_primary,
            tooltip,
            self.bump,
        )
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            binding.act(s, cx, |s, target, cx| {
                let draft = draft_quotes::full_draft(s, &target.thread_id, input.read(cx).text());
                StagedComposerAttachment::submit_for_target(s, target, &draft, cx);
            });
        }));
        let (id, state) = (self.ids.send, if enabled { "enabled" } else { "disabled" });
        div()
            .debug_selector(|| format!("{id}-{state}"))
            .flex_none()
            .child(button)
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

    fn render_attach(&self, cx: &mut Context<DesktopSession>) -> AnyElement {
        let binding = self.binding();
        chrome::attach_button(self.ids.send)
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                picker::open(&binding, s, cx);
            }))
            .into_any_element()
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
        let binding = self.binding();
        let draft_key = self.draft_key.clone();
        let repaint = self.repaint;
        let session = cx.entity();
        let popup_input = input.clone();
        delivery::render_slash_command_popup(
            input.read(cx).text(),
            delivery::is_slash_popup_dismissed(&self.target.thread_id, cx),
            move |_, window, cx| {
                let input = &popup_input;
                session.update(cx, |s, cx| {
                    binding.act(s, cx, |s, target, cx| {
                        let thread_id = target.thread_id.as_str();
                        if s.is_thread_running(thread_id) {
                            complete_clear(s, thread_id, &draft_key, input, cx);
                            input.update(cx, |ti, cx| ti.focus(window, cx));
                        } else {
                            let draft =
                                draft_quotes::full_draft(s, thread_id, input.read(cx).text());
                            delivery::set_slash_popup_dismissed(thread_id, false, cx);
                            s.clear_context_from_composer(thread_id, draft, cx);
                        }
                    });
                });
                repaint(window, cx);
            },
            cx,
        )
        .map(|popup| {
            popup
                .debug_selector(|| "composer-slash-popup".to_owned())
                .into_any_element()
        })
    }
}

/// Escape closes the slash popup and a paste takes attachments; every other key is the input's.
fn on_key(
    session: &mut DesktopSession,
    binding: &Binding,
    input: &Entity<TextInput>,
    event: &KeyDownEvent,
    cx: &mut Context<DesktopSession>,
) {
    let ks = &event.keystroke;
    let held = &ks.modifiers;
    if ks.key == "escape" && !(held.control || held.platform || held.alt || held.shift) {
        let thread_id = binding.target.thread_id.as_str();
        let dismissed = delivery::is_slash_popup_dismissed(thread_id, cx);
        if delivery::should_show_slash_popup(input.read(cx).text(), dismissed) {
            delivery::set_slash_popup_dismissed(thread_id, true, cx);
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
        binding.attach(session, items, "Attachment rejected", cx);
        cx.stop_propagation();
    }
}
