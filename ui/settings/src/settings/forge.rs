//! GitHub credential card; tokens never enter the desktop app.

use super::parts::disclosure_row;
use super::tools_rows::disclosure_body;
use super::widgets::{field, notice, row, rows_card, setting_row};
use super::*;
use akort_ui_kit::components::Tone;

pub(super) const CREDENTIAL_NOTE: &str = "Credential stays on the host";

pub(super) fn tracked_count(session: &DesktopSession) -> usize {
    let prs = session.snapshot.prs.values();
    prs.filter(|pr| pr.forge_key == "github").count()
}

pub(super) fn render_forge_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let tracked = tracked_count(session);
    let tracked = components::text(theme::size::CHROME + bump, theme::BODY, tracked.to_string())
        .debug_selector(move || format!("settings-forge-tracked:{tracked}"));
    rows_card([
        setting_row(
            "Pull requests tracked",
            Some("Your host signs in to GitHub. This app never sees the credential.".into()),
            tracked,
            bump,
        )
        .into_any_element(),
        disclosure_row(
            "settings-forge-advanced",
            "Advanced",
            None,
            CREDENTIAL_NOTE,
            bump,
            cx,
            |cx| render_command_helper(bump, cx),
        )
        .into_any_element(),
    ])
}

fn render_command_helper(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let ref_input = forge_ref_input(cx);
    let ui = cx.default_global::<SettingsUiState>().clone();
    let generate = components::secondary_button("settings-forge-generate", "Create command")
        .debug_selector(|| "settings-forge-generate".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<SettingsUiState>();
            match forge_ref_cli_command(&ui.forge_ref_draft) {
                Ok(command) => {
                    ui.forge_error = None;
                    ui.forge_command = Some(command);
                }
                Err(error) => {
                    ui.forge_command = None;
                    ui.forge_error = Some(error);
                }
            }
            cx.notify();
        }));
    let clear = components::ghost_button("settings-forge-clear", "Clear")
        .debug_selector(|| "settings-forge-clear".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<SettingsUiState>();
            ui.forge_error = None;
            ui.forge_command = None;
            ui.forge_ref_draft.clear();
            let input = forge_ref_input(cx);
            input.update(cx, |field, cx| field.sync_external("", cx));
            cx.notify();
        }));

    let mut body = disclosure_body()
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "To set or replace the credential, say where it is kept and run the command on the host. Enter a variable name or a file path, never the token itself.",
        ))
        .child(field("Credential location", ref_input, bump))
        .child(row().gap(px(8.0)).child(generate).child(clear));
    if let Some(command) = ui.forge_command {
        let copy = command.clone();
        body = body.child(
            components::sub_card()
                .gap(px(10.0))
                .p(px(12.0))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "Run this on the host. This app does not store or send tokens.",
                ))
                .child(components::mono(
                    theme::size::MONO_LOG + bump,
                    theme::INK,
                    command,
                ))
                .child(
                    row().child(
                        components::secondary_button("settings-forge-copy", "Copy command")
                            .debug_selector(|| "settings-forge-copy".to_owned())
                            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                                s.push_info_toast("Command copied", None, cx);
                            })),
                    ),
                ),
        );
    }
    body.children(
        ui.forge_error
            .map(|error| notice(Tone::Danger, error, bump)),
    )
}
