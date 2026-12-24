//! Browser tabs agents are connected to; absent when there are none.

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use super::card::{history_row, section_heading};
use super::history::cap_toggle;
use super::model::{attachment_label, external_origin_approval_label};
use super::{
    MAX_VISIBLE_REVERSE_ITEMS, NeedsYouUiState, active_browser_tab_bindings, visible_slice_len,
};
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::request_text::binding_id;
use akort_ui_session::session::DesktopSession;

pub(super) fn render_browser_tabs(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let bindings = active_browser_tab_bindings(&session.snapshot);
    if bindings.is_empty() {
        return None;
    }
    let expanded = cx
        .try_global::<NeedsYouUiState>()
        .is_some_and(|ui| ui.show_all_tab_bindings);
    let total = bindings.len();
    let shown = visible_slice_len(total, expanded, MAX_VISIBLE_REVERSE_ITEMS);

    let mut list = components::card();
    for (idx, binding) in bindings.into_iter().take(shown).enumerate() {
        let id = binding_id(binding).to_owned();
        let unbind_id = id.clone();
        let disconnect = components::secondary_button(
            SharedString::from(format!("browser-binding-unbind-{id}")),
            "Disconnect",
        )
        .flex_none()
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.unbind_tab(&unbind_id, cx)));
        let origin = components::mono(
            theme::size::MONO_LOG + bump,
            theme::INK,
            binding.origin.clone(),
        );
        let meta = components::metadata(
            theme::size::CHROME_SMALL + bump,
            format!(
                "{} · Other sites: {}",
                attachment_label(binding.attachment),
                external_origin_approval_label(binding.external_origin_approval).to_lowercase()
            ),
        );
        if idx > 0 {
            list = list.child(components::hairline_h());
        }
        list = list.child(
            history_row(
                origin.into_any_element(),
                meta.into_any_element(),
                [disconnect.into_any_element()],
            )
            .id(SharedString::from(format!("browser-binding-{id}")))
            .tooltip(components::text_tooltip(format!(
                "Profile {} · tab {} · {id}",
                binding.profile_id, binding.tab_id
            ))),
        );
    }
    let refresh = components::ghost_button("browser-bindings-refresh", "Refresh")
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.refresh_tab_bindings(cx)));
    Some(
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .pt(px(8.0))
            .child(
                section_heading("Connected browser tabs", total)
                    .child(div().flex_1())
                    .child(refresh),
            )
            .child(list)
            .children(cap_toggle(
                "reverse-bindings-toggle",
                total,
                expanded,
                |ui| ui.show_all_tab_bindings = !ui.show_all_tab_bindings,
                cx,
            ))
            .into_any_element(),
    )
}
