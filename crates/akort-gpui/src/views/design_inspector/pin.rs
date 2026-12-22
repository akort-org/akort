//! Pin mode: place a pin on the design and send a note about it to the agent.

use super::*;

pub(super) const SENDING: &str = "Sending your note";

/// A note on its way to the agent; it stays in the composer until the backend accepts it.
#[derive(Debug, Clone, PartialEq)]
pub struct SendingPin {
    generation: u64,
    mode: steer::PinDispatchMode,
    pin: PendingPin,
}

impl SendingPin {
    pub(super) fn artifact_mut(&mut self) -> &mut ArtifactCacheKey {
        &mut self.pin.artifact
    }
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
    let generation = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.pin_generation = ui.pin_generation.wrapping_add(1);
        ui.pin_generation
    };
    let sent_note = note.to_owned();
    let mode = steer::dispatch_pin_steer(session, &payload, cx, move |session, result, cx| {
        finish_pin(session, generation, &sent_note, result, cx);
    })?;
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.sending_pin = Some(SendingPin {
        generation,
        mode,
        pin: placed,
    });
    ui.last_status = Some(SENDING.to_owned());
    Ok(mode)
}

/// Only an accepted note leaves the composer; a refused one stays placed and written.
fn finish_pin(
    session: &mut DesktopSession,
    generation: u64,
    note: &str,
    result: Result<(), String>,
    cx: &mut Context<DesktopSession>,
) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    let sent = ui
        .sending_pin
        .take_if(|sending| sending.generation == generation);
    match (result, sent) {
        (Ok(()), None) => {}
        (Ok(()), Some(sent)) => {
            ui.pending_pin.take_if(|pin| *pin == sent.pin);
            ui.last_status = Some(match sent.mode {
                steer::PinDispatchMode::SteerActiveTurn => "Note sent to the agent".to_owned(),
                steer::PinDispatchMode::QueueMessage => "Note queued for the agent".to_owned(),
            });
            let input = pin_input(cx);
            if input.read(cx).text() == note {
                input.update(cx, |input, cx| input.clear(cx));
            }
        }
        (Err(message), Some(sent)) => {
            if ui.pending_pin.is_none() {
                ui.pending_pin = Some(sent.pin);
                ui.pin_mode = true;
            }
            ui.last_status = Some(format!("Your note was not sent. {message}"));
            session.push_error_toast("Your note was not sent", Some(message.into()), cx);
        }
        (Err(message), None) => {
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
    let place = match &pending_pin {
        None => "Click the design to place your note".to_owned(),
        Some(pin) if review::newer_design(session, &pin.artifact).is_some() => format!(
            "Placed on version {}. Place it again on the latest version",
            pin.artifact.revision
        ),
        Some(pin) => match pin.layer_id.as_deref() {
            Some(layer) => format!("Note on {layer}"),
            None => "Note on the whole artboard".to_owned(),
        },
    };
    let send_input = input.clone();
    let send_button = match blocked {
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
