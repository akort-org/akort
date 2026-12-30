//! Pin mode: place a pin on the design and send a note about it to the agent.

use super::*;
use akort_ui_session::composer::delivery::AWAITING_REPLY;
use akort_ui_session::session::Retry;

pub(super) const SENDING: &str = "Sending your note";

/// A note on its way to the agent; it stays in the composer until the backend accepts it.
#[derive(Debug, Clone)]
pub struct SendingPin {
    mode: steer::PinDispatchMode,
    pin: PendingPin,
    retry: Retry,
    awaiting_reply: bool,
}

impl SendingPin {
    pub(super) fn artifact_mut(&mut self) -> &mut ArtifactCacheKey {
        &mut self.pin.artifact
    }
}

/// The unanswered note about `node_id`, once only a retry of the same request is allowed.
fn retry_of(node_id: &str, cx: &App) -> Option<Retry> {
    let ui = cx.try_global::<DesignInspectorUiState>()?;
    let sending = ui.sending_pins.get(node_id)?;
    sending.awaiting_reply.then(|| sending.retry.clone())
}

/// The Inspect / Add note switch above the canvas.
pub(super) fn render_mode_switch(cx: &mut Context<DesktopSession>) -> gpui::Div {
    let pin_mode = cx.default_global::<DesignInspectorUiState>().pin_mode;
    let mode = |id: &'static str, label: &'static str, pin: bool| {
        components::segment(id, label, pin_mode == pin)
            .debug_selector(move || id.to_owned())
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                let ui = cx.default_global::<DesignInspectorUiState>();
                ui.pin_mode = pin;
                if !pin {
                    ui.pending_pin = None;
                }
                cx.notify();
            }))
    };
    components::segmented([
        mode("design-inspect-mode", "Inspect", false),
        mode("design-pin-mode", "Add note", true),
    ])
}

/// Sends the placed note about exactly the revision it was placed on.
pub fn trigger_pin_note(
    session: &mut DesktopSession,
    note: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<steer::PinDispatchMode, &'static str> {
    if let Some(reason) = review::pin_block(session, cx) {
        return Err(reason);
    }
    let placed = cx
        .default_global::<DesignInspectorUiState>()
        .pending_pin
        .clone()
        .ok_or("Place the note first")?;
    let pin = placed.clone();
    let payload = steer::DesignPin {
        node_id: pin.artifact.node_id,
        artifact_id: pin.artifact.artifact_id,
        artifact_revision: pin.artifact.revision,
        content_digest: pin.artifact.content_digest,
        artboard_id: pin.artboard_id,
        layer_id: pin.layer_id,
        layer_kind: pin.layer_kind,
        x: pin.x,
        y: pin.y,
        layer_bounds: pin.layer_bounds,
        note: note.to_owned(),
    };
    let sent_note = note.to_owned();
    let node_id = placed.artifact.node_id.clone();
    let (waiting_node, done_node) = (node_id.clone(), node_id.clone());
    let (mode, retry) = steer::follow_pin(
        session,
        &payload,
        move |cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            if let Some(sending) = ui.sending_pins.get_mut(&waiting_node) {
                sending.awaiting_reply = true;
                ui.say_on(&waiting_node, AWAITING_REPLY);
            }
        },
        cx,
        move |session, result, cx| finish_pin(session, &done_node, &sent_note, result, cx),
    )?;
    let ui = cx.default_global::<DesignInspectorUiState>();
    let sending = SendingPin {
        mode,
        pin: placed,
        retry,
        awaiting_reply: false,
    };
    ui.sending_pins.insert(node_id, sending);
    ui.last_status = Some(SENDING.to_owned());
    Ok(mode)
}

/// Only an accepted note leaves the composer, and only if nobody changed it since; a refused one stays.
fn finish_pin(
    session: &mut DesktopSession,
    node_id: &str,
    note: &str,
    result: Result<(), String>,
    cx: &mut Context<DesktopSession>,
) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    let Some(sent) = ui.sending_pins.remove(node_id) else {
        return;
    };
    let on_screen = ui.is_showing(node_id);
    match result {
        Ok(()) => {
            ui.say_on(
                node_id,
                match sent.mode {
                    steer::PinDispatchMode::SteerActiveTurn => "Note sent to the agent",
                    steer::PinDispatchMode::QueueMessage => "Note queued for the agent",
                },
            );
            if !on_screen || ui.pending_pin.as_ref() != Some(&sent.pin) {
                return;
            }
            let input = pin_input(cx);
            if input.read(cx).text() == note {
                input.update(cx, |input, cx| input.clear(cx));
                cx.default_global::<DesignInspectorUiState>().pending_pin = None;
            }
        }
        Err(message) if on_screen => {
            if ui.pending_pin.is_none() {
                ui.pending_pin = Some(sent.pin);
                ui.pin_mode = true;
            }
            ui.say_on(node_id, format!("Your note was not sent. {message}"));
            let input = pin_input(cx);
            if input.read(cx).text().is_empty() {
                input.update(cx, |input, cx| input.set_text(note, cx));
            }
            session.push_error_toast("Your note was not sent", Some(message.into()), cx);
        }
        Err(message) => {
            let detail = format!("{message}\n{note}");
            session.push_error_toast("Your note was not sent", Some(detail.into()), cx);
        }
    }
}

fn pin_input(cx: &mut Context<DesktopSession>) -> gpui::Entity<TextInput> {
    ensure_design_input(
        PIN_INPUT_KEY,
        "What should the agent change here?",
        true,
        cx,
    )
}

/// The note bar under the canvas, shown only in pin mode.
pub(super) fn render_pin_composer(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let pending_pin = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        if !ui.pin_mode {
            return None;
        }
        ui.pending_pin.clone()
    };
    let input = pin_input(cx);
    let blocked = review::pin_block(session, cx);
    let layer_name = pending_pin.as_ref().and_then(|pin| {
        let ui = cx.try_global::<DesignInspectorUiState>()?;
        let board = ui.fetch_state.design()?.scene.artboard(&pin.artboard_id)?;
        Some(board.layer(pin.layer_id.as_deref()?)?.name.clone())
    });
    let place = match &pending_pin {
        None => "Click the design to place your note".to_owned(),
        Some(pin) if review::newer_design(session, &pin.artifact).is_some() => format!(
            "Placed on version {}. Place it again on the latest version",
            pin.artifact.revision
        ),
        Some(pin) => match layer_name.or_else(|| pin.layer_id.clone()) {
            Some(layer) => format!("Note on {layer}"),
            None => "Note on the whole artboard".to_owned(),
        },
    };
    let send_input = input.clone();
    let selected = cx
        .default_global::<DesignInspectorUiState>()
        .selected_node_id
        .clone();
    let retry = selected.and_then(|node_id| retry_of(&node_id, cx));
    let send_button = match blocked {
        _ if let Some(retry) = retry => receipt::retry_button("design-pin-send", retry, cx),
        Some(reason) => components::disabled_cta("design-pin-send", "Send note", reason),
        None => components::primary_button("design-pin-send", "Send note").on_click(cx.listener(
            move |s, _: &ClickEvent, _, cx| {
                let note = send_input.read(cx).text().to_owned();
                if let Err(message) = trigger_pin_note(s, &note, cx) {
                    cx.default_global::<DesignInspectorUiState>().last_status =
                        Some(message.to_owned());
                }
                cx.notify();
            },
        )),
    };
    Some(
        col(8.0)
            .flex_none()
            .px(px(16.0))
            .py(px(12.0))
            .border_t_1()
            .border_color(theme::HAIRLINE)
            .child(
                row(6.0)
                    .child(components::icon("pin", 12.0, theme::MUTED))
                    .child(
                        components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, place)
                            .truncate(),
                    ),
            )
            .child(
                row(8.0)
                    .child(
                        components::input_shell()
                            .flex_1()
                            .child(div().flex_1().min_w_0().child(input)),
                    )
                    .child(send_button.debug_selector(|| "design-pin-send".to_owned())),
            )
            .into_any_element(),
    )
}
