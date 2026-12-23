//! "Move to the next model when" and "When the first model recovers" of an open role.

use super::*;
use crate::views::settings::parts::select;
use crate::views::settings::widgets::switch;

const OUTAGE_CHOICES: [Option<u64>; 4] =
    [None, Some(MIN_OUTAGE_FAILOVER_SECS), Some(60), Some(120)];
/// Below this content width the rules stand under each other.
const TWO_COLUMNS_MIN_W: f32 = 520.0;

pub(super) fn outage_label(after_secs: Option<u64>) -> SharedString {
    after_secs.map_or_else(|| "Off".into(), |secs| format!("After {secs} s").into())
}

fn rule_line(title: &'static str, control: impl IntoElement, bump: f32) -> Div {
    row()
        .justify_between()
        .gap(px(12.0))
        .min_h(px(32.0))
        .child(
            components::text(theme::size::NODE_TITLE + bump, theme::BODY, title)
                .flex_1()
                .min_w_0(),
        )
        .child(row().flex_none().child(control))
}

fn toggle(
    (id, title): (&'static str, &'static str),
    role_key: &str,
    on: bool,
    pick: fn(&mut PolicyDraft) -> &mut bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let role_key = role_key.to_owned();
    let control = switch(id, on)
        .debug_selector(move || id.to_owned())
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            role_draft::edit_draft(
                &role_key,
                |draft| {
                    let value = pick(draft);
                    *value = !*value;
                },
                cx,
            );
        }));
    rule_line(title, control, bump)
}

pub(super) fn render_rules(
    session: &DesktopSession,
    role_key: &str,
    draft: &PolicyDraft,
    width: f32,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let quota = toggle(
        ("trig-macro", "Quota runs out"),
        role_key,
        draft.on_macro_quota,
        |d| &mut d.on_macro_quota,
        bump,
        cx,
    );
    let errors = toggle(
        ("trig-model-err", "The model returns errors"),
        role_key,
        draft.on_model_error,
        |d| &mut d.on_model_error,
        bump,
        cx,
    );
    let offline = toggle(
        ("trig-offline", "You are offline"),
        role_key,
        draft.on_offline_use_local,
        |d| &mut d.on_offline_use_local,
        bump,
        cx,
    );
    let edited = role_key.to_owned();
    let outage = rule_line(
        "The provider is down",
        select(
            session,
            "trig-outage",
            outage_label(draft.outage_after_secs),
            OUTAGE_CHOICES.map(|secs| (outage_label(secs), secs)),
            move |_, secs, cx| {
                role_draft::edit_draft(&edited, |draft| draft.outage_after_secs = secs, cx);
            },
            bump,
            cx,
        ),
        bump,
    );
    let rules = if width >= TWO_COLUMNS_MIN_W {
        row()
            .items_start()
            .gap(px(32.0))
            .child(col().flex_1().gap(px(4.0)).child(quota).child(outage))
            .child(col().flex_1().gap(px(4.0)).child(errors).child(offline))
    } else {
        col()
            .gap(px(4.0))
            .children([quota, outage, errors, offline])
    };
    col()
        .gap(px(12.0))
        .child(
            col()
                .gap(px(4.0))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "Move to the next model when",
                ))
                .child(rules),
        )
        .child(render_recovery(
            session,
            role_key,
            draft.failback_policy,
            width,
            bump,
            cx,
        ))
}

/// The choices of "When the first model recovers", each with what it means.
const RECOVERY_CHOICES: [(v1::FailbackPolicy, &str, &str); 3] = [
    (
        v1::FailbackPolicy::FailbackNewAgentsImmediately,
        "New agents only",
        "New agents use the first model again. Running agents stay where they are.",
    ),
    (
        v1::FailbackPolicy::FailbackNextTurn,
        "Next turn",
        "Running agents move back after their current turn.",
    ),
    (
        v1::FailbackPolicy::FailbackManual,
        "When I say so",
        "Agents stay where they are until you switch them back.",
    ),
];

pub(super) fn recovery_label(policy: v1::FailbackPolicy) -> &'static str {
    RECOVERY_CHOICES
        .iter()
        .find(|(choice, ..)| *choice == policy)
        .map_or("", |(_, label, _)| *label)
}

fn render_recovery(
    session: &DesktopSession,
    role_key: &str,
    current: v1::FailbackPolicy,
    width: f32,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let choices = RECOVERY_CHOICES;
    let title = "When the first model recovers";
    if width < TWO_COLUMNS_MIN_W {
        let label = recovery_label(current);
        let role_key = role_key.to_owned();
        let control = select(
            session,
            "models-recover",
            label,
            choices.map(|(policy, label, _)| (label.into(), policy)),
            move |_, policy, cx| {
                role_draft::edit_draft(&role_key, |draft| draft.failback_policy = policy, cx);
            },
            bump,
            cx,
        );
        return rule_line(title, control, bump);
    }
    let control = components::segmented(choices.into_iter().enumerate().map(
        |(ix, (policy, label, detail))| {
            let role_key = role_key.to_owned();
            components::segment(
                SharedString::from(format!("models-recover-{ix}")),
                label,
                policy == current,
            )
            .debug_selector(move || format!("models-recover-{ix}"))
            .tooltip(components::text_tooltip(detail))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                role_draft::edit_draft(&role_key, |draft| draft.failback_policy = policy, cx);
            }))
        },
    ));
    rule_line(title, control, bump)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_choice_drops_below_the_minimum_delay() {
        for secs in OUTAGE_CHOICES.into_iter().flatten() {
            assert!(secs >= MIN_OUTAGE_FAILOVER_SECS);
        }
        assert!(PolicyDraft::default().outage_after_secs.unwrap() >= MIN_OUTAGE_FAILOVER_SECS);
        assert_eq!(OUTAGE_CHOICES.map(outage_label)[2], "After 60 s");
    }
}
