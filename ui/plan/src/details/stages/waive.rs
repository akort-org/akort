//! The owner's way to waive an open check. Evidence is bound by the agent that produced it, so it isn't offered here.

use akort_client::Command;

use super::super::live::{self, Stages};
use super::*;

/// The check whose reason form is open, exactly as it was shown.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Armed {
    check_id: String,
    revision: u64,
}

#[derive(Default)]
struct WaiveUi {
    armed: Option<Armed>,
    /// Validation message shown inside the waive form.
    input_error: Option<&'static str>,
}

impl Global for WaiveUi {}

fn reason_input(check_id: &str, cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    text_input::input_for(
        &format!("details-check-reason-{check_id}"),
        TextInputConfig::single_line("Why this check may be skipped"),
        cx,
    )
}

pub(super) fn waive(
    check: &v1::StageCheck,
    view: &live::View<Stages>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<gpui::Div> {
    let check_ref = check.r#ref.as_ref().filter(|r| !r.id.is_empty())?;
    if check.satisfied || check.waiver.is_some() {
        return None;
    }
    let small = theme::size::CHROME_SMALL + bump;
    if let Some(busy) = view.busy.as_deref() {
        return (busy == check_ref.id).then(|| components::text(small, theme::MUTED, "Sending…"));
    }
    let armed = Armed {
        check_id: check_ref.id.clone(),
        revision: check_ref.revision,
    };
    let buttons = div().flex().flex_row().flex_wrap().gap(px(8.0));
    if cx.default_global::<WaiveUi>().armed.as_ref() != Some(&armed) {
        let id = format!("details-check-waive-{}", armed.check_id);
        let keep_text = view.action_error.is_some();
        let open = components::secondary_button(SharedString::from(id.clone()), "Waive…")
            .debug_selector(move || id)
            .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                let ui = cx.default_global::<WaiveUi>();
                ui.armed = Some(armed.clone());
                ui.input_error = None;
                reason_input(&armed.check_id, cx).update(cx, |input, cx| {
                    if !keep_text {
                        input.clear(cx);
                    }
                    input.focus(window, cx);
                });
                cx.notify();
            }));
        return Some(buttons.child(open));
    }
    let input_error = cx.default_global::<WaiveUi>().input_error;
    let input = reason_input(&armed.check_id, cx);
    let field = components::input_shell().child(input.clone());
    let confirm = components::danger_button("details-check-waive-confirm", "Waive check")
        .debug_selector(|| "details-check-waive-confirm".to_owned())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let reason = input.read(cx).text().trim().to_owned();
            if reason.is_empty() {
                cx.default_global::<WaiveUi>().input_error =
                    Some("Type a reason to waive this check.");
                cx.notify();
                return;
            }
            let ui = cx.default_global::<WaiveUi>();
            ui.armed = None;
            ui.input_error = None;
            send(s, &armed, reason, cx);
        }));
    let cancel = components::ghost_button("details-check-waive-cancel", "Cancel")
        .debug_selector(|| "details-check-waive-cancel".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            *cx.default_global::<WaiveUi>() = WaiveUi::default();
            cx.notify();
        }));
    Some(
        components::sub_card()
            .gap(px(10.0))
            .p(px(12.0))
            .child(components::text(
                small,
                theme::BODY,
                format!(
                    "\"{}\" will count as met without evidence, and work waiting for it may go on. Your reason is kept with the check.",
                    check.name
                ),
            ))
            .child(field)
            .children(input_error.map(|msg| components::text(small, theme::DANGER, msg)))
            .child(buttons.child(confirm).child(cancel)),
    )
}

fn send(session: &DesktopSession, armed: &Armed, reason: String, cx: &mut Context<DesktopSession>) {
    let scope = session.store.scope();
    let command = Command::UpdateStage(v1::UpdateStageRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                environment_id: scope.environment_id.clone(),
                ..Default::default()
            }),
            device_id: scope.device_id.clone(),
            expected_revision: armed.revision,
            ..Default::default()
        }),
        check_id: armed.check_id.clone(),
        evidence_ref: None,
        waive_reason: Some(reason),
    });
    live::act::<Stages>(session, &armed.check_id, "waive check", command, cx);
}
