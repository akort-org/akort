//! The approval controls of one role and model, as every route and rule row shows them.

use super::approval_rule::{RuleValues, RuleView, approval_rule, edit_rule};
pub(in crate::views) use super::approval_rule::{
    all_saved, begin_save, discard_rules, finish_save, has_unsaved, is_stored, load_rules,
    other_rules, roles_with_rules, rules_state, send_rules, unread_rules,
};
use super::parts::select;
use super::widgets::{row, switch, switch_locked};
use super::*;
use crate::views::routing::models_menu::{MenuItem, menu};

/// Every "Keep free" menu is this wide, so the switches of two rows line up.
const KEEP_FREE_W: f32 = 72.0;
const CHANGED: &str = "This rule changed while you were editing it.";

/// One role and model, and the row that shows them; several rows can show the same rule.
#[derive(Clone)]
pub(in crate::views) struct RuleSlot {
    pub(in crate::views) role: String,
    pub(in crate::views) model: String,
    /// Tells the controls of two rows apart.
    pub(in crate::views) slot: String,
}

impl RuleSlot {
    fn id(&self, control: &str) -> SharedString {
        format!("models-{control}-{}", self.slot).into()
    }
}

pub(super) fn keep_free_label(pct: Option<u32>) -> SharedString {
    pct.map_or_else(|| "Off".into(), |pct| format!("{pct}%").into())
}

fn quiet(text: impl Into<SharedString>, bump: f32) -> Div {
    components::metadata(theme::size::CHROME_SMALL + bump, text).flex_none()
}

/// "Ask first" and "Keep free", or why they cannot be shown yet.
pub(in crate::views) fn rule_controls(
    session: &DesktopSession,
    rule: &RuleSlot,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let wrap = row().flex_none().gap(px(20.0));
    let (values, outdated) = match approval_rule(session, &rule.role, &rule.model, cx) {
        RuleView::Known { values, outdated } => (values, outdated),
        RuleView::Loading => {
            let id = rule.id("rule-loading");
            return wrap.child(
                quiet("Loading its approval rule", bump).debug_selector(move || id.to_string()),
            );
        }
        RuleView::Failed => {
            let id = rule.id("rule-retry");
            let selector = id.clone();
            let again = rule.clone();
            return wrap
                .gap(px(4.0))
                .child(quiet("Its approval rule did not load", bump))
                .child(
                    components::ghost_button(gpui::ElementId::from(id), "Try again")
                        .debug_selector(move || selector.to_string())
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            load_rules(s, &again.role, [again.model.clone()], true, cx);
                            cx.notify();
                        })),
                );
        }
    };
    let ask_id = rule.id("ask");
    let selector = ask_id.clone();
    let ask = if outdated {
        switch_locked(ask_id, values.ask_first, CHANGED)
    } else {
        let edited = rule.clone();
        switch(ask_id, values.ask_first).on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            edit_rule(
                s,
                &edited.role,
                &edited.model,
                |values| values.ask_first = !values.ask_first,
                cx,
            );
        }))
    }
    .debug_selector(move || selector.to_string());
    let edited = rule.clone();
    let presets = QUOTA_PRESETS.map(|pct| {
        let pct = (pct != 0).then_some(pct);
        (keep_free_label(pct), pct)
    });
    let keep_free = if outdated {
        quiet(keep_free_label(values.keep_free_pct), bump)
    } else {
        select(
            session,
            rule.id("keep-free"),
            keep_free_label(values.keep_free_pct),
            presets,
            move |s, pct, cx| {
                edit_rule(
                    s,
                    &edited.role,
                    &edited.model,
                    |values| values.keep_free_pct = pct,
                    cx,
                );
            },
            bump,
            cx,
        )
        .w(px(KEEP_FREE_W + 6.0 * bump))
    };
    wrap.child(
        row()
            .gap(px(12.0))
            .child(quiet("Ask first", bump))
            .child(ask),
    )
    .child(
        row()
            .gap(px(8.0))
            .child(
                quiet("Keep free", bump)
                    .id(gpui::ElementId::from(rule.id("keep-free-label")))
                    .tooltip(components::text_tooltip(
                        "Asks you when the account has less quota left than this",
                    )),
            )
            .child(keep_free),
    )
}

/// The row's own menu, with "Always ask".
pub(in crate::views) fn rule_menu(
    session: &DesktopSession,
    rule: &RuleSlot,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    let RuleView::Known {
        values,
        outdated: false,
    } = approval_rule(session, &rule.role, &rule.model, cx)
    else {
        return None;
    };
    let id = rule.id("menu");
    let selector = id.clone();
    let trigger = components::icon_button(gpui::ElementId::from(id.clone()), "ellipsis", false)
        .tooltip(components::text_tooltip("More"))
        .debug_selector(move || selector.to_string());
    let strict = RuleValues::always_ask();
    let item = MenuItem {
        label: "Always ask".into(),
        detail: Some("Ask first, whatever quota is left".into()),
        active: values == strict,
    };
    let edited = rule.clone();
    Some(menu(
        session,
        id,
        trigger,
        vec![(item, strict)],
        move |s, strict, cx| {
            edit_rule(
                s,
                &edited.role,
                &edited.model,
                |values| *values = strict,
                cx,
            );
        },
        bump,
        cx,
    ))
}
