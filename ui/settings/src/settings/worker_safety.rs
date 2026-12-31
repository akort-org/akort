//! Agent safety: whether agents on this Mac may run without a sandbox, and what the running host does.

use super::widgets::{
    col, notice, row, rows_card, setting_row, switch, switch_locked, title_block,
};
use super::*;
use akort_ui_kit::components::Tone;
use akort_ui_session::session::{BackgroundHost, WorkerContainment};

#[cfg(test)]
mod tests;

pub(super) const RUN_WITHOUT_SANDBOX: &str = "Run agents without a sandbox";
const ID: &str = "settings-worker-trust";
const CONFIRM: &str = "settings-worker-trust-confirm";
const ABOUT: &str = "Akort cannot sandbox agents on macOS yet. Without a sandbox, Claude, Codex and OpenCode agents can read and change any file you can. Antigravity stays unavailable on macOS.";
const OFF: &str = "While this is off, no agent starts on this Mac.";

/// How to make the running host follow the choice, or why the choice is not up to this app.
fn host_text(containment: WorkerContainment, host: BackgroundHost) -> Option<String> {
    match host {
        BackgroundHost::External if containment.applied == Some(true) => {
            Some("Akort did not start this host.".to_owned())
        }
        BackgroundHost::External => Some(
            "Akort did not start this host. Start it with --allow-uncontained-local-workers."
                .to_owned(),
        ),
        BackgroundHost::Managed { tray } if containment.needs_new_host(host) => {
            Some(format!("To apply this, {}", tray.new_host_steps()))
        }
        BackgroundHost::Managed { .. } | BackgroundHost::Unknown => None,
    }
}

pub(super) fn render_worker_safety_card(
    session: &DesktopSession,
    containment: WorkerContainment,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let host = session.background_host();
    let on = containment.is_on(host);
    let locked = match host {
        BackgroundHost::Managed { .. } => None,
        BackgroundHost::External => Some("Akort did not start this host."),
        BackgroundHost::Unknown => Some("Waiting for the Akort service to say how it was started."),
    };
    let control = match locked {
        Some(reason) => switch_locked(ID, on, reason),
        None => switch(ID, on).on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.settings_menu = (!on).then(|| CONFIRM.into());
            if on {
                s.set_allow_uncontained(false, cx);
            }
            cx.notify();
        })),
    };
    let detail = if on {
        ABOUT.to_owned()
    } else {
        format!("{ABOUT} {OFF}")
    };
    let setting = setting_row(
        RUN_WITHOUT_SANDBOX,
        Some(detail.into()),
        control.debug_selector(|| ID.to_owned()),
        bump,
    );
    let asks = locked.is_none() && !on && session.settings_menu.as_deref() == Some(CONFIRM);
    let problem = session.worker_choice_problem().map(|problem| {
        let text = format!("The saved choice could not be read, so it counts as off: {problem}");
        notice(Tone::Warn, text, bump).debug_selector(|| "settings-worker-trust-problem".to_owned())
    });
    let host_note = host_text(containment, host).map(|text| {
        notice(Tone::Info, text, bump).debug_selector(|| "settings-worker-trust-host".to_owned())
    });
    let notes: Vec<_> = problem.into_iter().chain(host_note).collect();
    let mut block = col().child(setting);
    if asks {
        block = block.child(render_confirm(bump, cx));
    }
    if !notes.is_empty() {
        block = block.child(col().gap(px(8.0)).px(px(16.0)).pb(px(12.0)).children(notes));
    }
    rows_card([block.into_any_element()])
}

fn render_confirm(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let cancel = components::secondary_button("settings-worker-trust-cancel", "Cancel")
        .debug_selector(|| "settings-worker-trust-cancel".to_owned())
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.settings_menu = None;
            cx.notify();
        }));
    let accept = components::danger_button("settings-worker-trust-accept", "Run without a sandbox")
        .debug_selector(|| "settings-worker-trust-accept".to_owned())
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.settings_menu = None;
            s.set_allow_uncontained(true, cx);
            cx.notify();
        }));
    row()
        .debug_selector(|| CONFIRM.to_owned())
        .flex_wrap()
        .gap(px(16.0))
        .px(px(16.0))
        .pb(px(12.0))
        .child(title_block(
            "Run agents without a sandbox?",
            Some("Agents can then read and change any file you can.".into()),
            bump,
        ))
        .child(row().flex_none().gap(px(8.0)).child(cancel).child(accept))
}
