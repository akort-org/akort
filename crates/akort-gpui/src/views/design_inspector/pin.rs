//! Pin mode: place a pin on the design and send a note about it to the agent.

use super::*;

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

/// The note bar under the canvas, shown only in pin mode.
pub(super) fn render_pin_composer(
    node_id: &str,
    artifact: &v1::DesignArtifact,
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
    let input = ensure_design_input(
        PIN_INPUT_KEY,
        "What should the agent change here?",
        true,
        cx,
    );
    let place = match &pending_pin {
        None => "Click the design to place your note".to_owned(),
        Some(pin) => match pin.layer_id.as_deref() {
            Some(layer) => format!("Note on {layer}"),
            None => "Note on the whole artboard".to_owned(),
        },
    };
    let send_node = node_id.to_owned();
    let send_artifact = artifact.clone();
    let send_pin = pending_pin.clone();
    let send_input = input.clone();
    let can_send = pending_pin.is_some();
    let send_button = if can_send {
        components::primary_button("design-pin-send", "Send note").on_click(cx.listener(
            move |s, _: &ClickEvent, _, cx| {
                let Some(pin) = send_pin.as_ref() else {
                    return;
                };
                let payload = steer::DesignPin {
                    node_id: send_node.clone(),
                    artifact_id: send_artifact
                        .r#ref
                        .as_ref()
                        .map(|r| r.id.clone())
                        .unwrap_or_else(|| format!("{send_node}@{}", send_artifact.revision)),
                    artifact_revision: send_artifact.revision,
                    content_digest: send_artifact.content_digest.clone(),
                    artboard_id: pin.artboard_id.clone(),
                    layer_id: pin.layer_id.clone(),
                    layer_kind: pin.layer_kind,
                    x: pin.x,
                    y: pin.y,
                    layer_bounds: pin.layer_bounds,
                    note: send_input.read(cx).text().to_owned(),
                };
                match steer::dispatch_pin_steer(s, &payload, cx) {
                    Ok(mode) => {
                        let ui = cx.default_global::<DesignInspectorUiState>();
                        ui.pending_pin = None;
                        ui.last_status = Some(match mode {
                            steer::PinDispatchMode::SteerActiveTurn => {
                                "Note sent to the agent".to_owned()
                            }
                            steer::PinDispatchMode::QueueMessage => {
                                "Note queued for the agent".to_owned()
                            }
                        });
                        send_input.update(cx, |input, cx| input.clear(cx));
                    }
                    Err(message) => {
                        cx.default_global::<DesignInspectorUiState>().last_status =
                            Some(message.to_owned());
                    }
                }
                cx.notify();
            },
        ))
    } else {
        components::disabled_cta("design-pin-send", "Send note", "Place the note first")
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
