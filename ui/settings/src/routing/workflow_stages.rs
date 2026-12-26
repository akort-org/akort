//! The stages a Workflow-first thread runs through, each on until it is switched off.

use super::*;
use crate::settings::parts::anchor_target;
use akort_ui_session::session::{SettingsAnchor, WORKFLOW_STAGES};

pub(crate) const TITLE: &str = "Workflow stages";
const DETAIL: &str =
    "Workflow-first threads run through these stages. Turn off any you don't want.";
const LAST_STAGE: &str = "At least one stage stays on";

/// "All 6 on" or "4 of 6 on".
pub(crate) fn stages_summary(session: &DesktopSession) -> String {
    let total = WORKFLOW_STAGES.len();
    match session.opted_out_workflow_stages().len() {
        0 => format!("All {total} on"),
        off => format!("{} of {total} on", total - off),
    }
}

pub(super) fn render_stages(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let off = session.opted_out_workflow_stages().len();
    let only_one_on = off + 1 == WORKFLOW_STAGES.len();
    let restore = (off > 0).then(|| {
        const ID: &str = "workflow-stages-restore";
        components::ghost_button(ID, "Restore defaults")
            .debug_selector(|| ID.to_owned())
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                s.restore_default_workflow_stages(cx);
            }))
    });
    let rows = WORKFLOW_STAGES.map(|stage| {
        let on = session.workflow_stage_enabled(stage.name);
        let id = format!("workflow-stage-{}", stage.name.to_ascii_lowercase());
        let selector = format!("{id}:{}", if on { "on" } else { "off" });
        let id = SharedString::from(id);
        let control = if on && only_one_on {
            components::switch_locked(id, on, LAST_STAGE)
        } else {
            components::switch(id, on).on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.set_workflow_stage_enabled(stage.name, !on, cx);
            }))
        };
        setting_row(
            stage.name,
            Some(stage.description.into()),
            control.debug_selector(move || selector),
            bump,
        )
        .into_any_element()
    });
    let card = components::card()
        .flex_none()
        .debug_selector(|| "workflow-stages".to_owned())
        .child(setting_row(
            TITLE,
            Some(DETAIL.into()),
            row().children(restore),
            bump,
        ))
        .child(components::hairline_h())
        .child(divided(rows));
    anchor_target(session, &SettingsAnchor::WorkflowStages, card, cx)
}
