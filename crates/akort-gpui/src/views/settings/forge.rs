//! GitHub credential card; tokens never enter the desktop app.

use super::remote::credential_header;
use super::widgets::{col, disclosure, field, notice, row, rows_card, value_row};
use super::*;
use crate::components::Tone;

pub(super) fn render_forge_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let tracked = session
        .snapshot
        .prs
        .values()
        .filter(|pr| pr.forge_key == "github")
        .count();
    let header = credential_header(
        "Pull request sync",
        "The machine running your threads signs in to GitHub. This app never sees the token.",
        components::state_pill("Kept on the host", theme::MUTED, theme::RAISED),
        bump,
    );
    rows_card([
        header.into_any_element(),
        value_row("Pull requests tracked", tracked.to_string(), bump).into_any_element(),
        disclosure("settings-forge-advanced", "Advanced", bump, cx, |cx| {
            render_command_helper(bump, cx)
        })
        .into_any_element(),
    ])
}

fn render_command_helper(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let ref_input = forge_ref_input(cx);
    let ui = cx.default_global::<SettingsUiState>().clone();
    let generate = components::secondary_button("settings-forge-generate", "Create command")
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
    let clear = components::ghost_button("settings-forge-clear", "Clear").on_click(cx.listener(
        |_, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<SettingsUiState>();
            ui.forge_error = None;
            ui.forge_command = None;
            ui.forge_ref_draft.clear();
            let input = forge_ref_input(cx);
            input.update(cx, |field, cx| field.sync_external("", cx));
            cx.notify();
        },
    ));

    let mut body = col()
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            format!(
                "{FORGE_VAULT_MANAGED_BADGE}. To set or replace the credential, say where it lives and run the command on that machine. Enter a variable name or a file path, never the token itself."
            ),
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
                    "Run this on your akortd host. The desktop app does not store or send tokens.",
                ))
                .child(components::mono(
                    theme::size::MONO_LOG + bump,
                    theme::INK,
                    command,
                ))
                .child(row().child(
                    components::secondary_button("settings-forge-copy", "Copy command").on_click(
                        cx.listener(move |s, _: &ClickEvent, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                            s.push_info_toast("Command copied", None, cx);
                        }),
                    ),
                )),
        );
    }
    body.children(
        ui.forge_error
            .map(|error| notice(Tone::Danger, error, bump)),
    )
}
