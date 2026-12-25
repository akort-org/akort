//! The provider cards of Add account, in Settings and in Step 01.

use super::*;
use akort_ui_session::provider_mark::ProviderMark;
use gpui::{Role, Toggled};

const MARK_SIZE: f32 = 32.0;

fn card_frame(id: String) -> gpui::Stateful<Div> {
    let selector = id.clone();
    col()
        .id(SharedString::from(id))
        .debug_selector(move || selector)
        .justify_center()
        .min_h(px(64.0))
        .gap(px(4.0))
        .px(px(12.0))
        .py(px(9.0))
        .rounded(px(theme::radius::INPUT))
        .border_1()
        .role(Role::RadioButton)
}

/// The card that picks the provider called `title`; its width and what a click does are the caller's.
#[doc(hidden)]
pub fn provider_card(
    id: String,
    title: impl Into<SharedString>,
    accounts: usize,
    active: bool,
    bump: f32,
) -> gpui::Stateful<Div> {
    let title = title.into();
    let card = card_frame(id)
        .aria_label(title.clone())
        .aria_description(count_text(accounts))
        .aria_toggled(match active {
            true => Toggled::True,
            false => Toggled::False,
        })
        .child(
            row()
                .gap(px(6.0))
                .child(
                    components::title(theme::size::NODE_TITLE + bump, title)
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                )
                .children(
                    active.then(|| components::icon("circle-check", 14.0, theme::WAITING_DOT)),
                ),
        )
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            count_text(accounts),
        ));
    if active {
        return card.bg(theme::TINT).border_color(theme::BORDER_PRIMARY);
    }
    card.bg(theme::PANEL)
        .border_color(theme::CARD_EDGE)
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
}

fn count_text(accounts: usize) -> String {
    match accounts {
        0 => "No accounts".to_owned(),
        1 => "1 account".to_owned(),
        n => format!("{n} accounts"),
    }
}

/// The card of a provider this machine cannot use: it cannot be picked and gives the host's reason word for word.
#[doc(hidden)]
pub fn held_provider_card(
    id: String,
    provider: &v1::ProviderDescriptor,
    bump: f32,
) -> gpui::Stateful<Div> {
    let (label, reason) = (provider.label.clone(), provider.login_blocker.clone());
    let selector = format!("{id}:{reason}");
    let mark = ProviderMark::of(provider.badge.as_ref());
    card_frame(id)
        .aria_label(label.clone())
        .aria_description(reason.clone())
        .a11y_synthetic_children(|card| card.parent_node().set_disabled())
        .bg(theme::PANEL)
        .border_color(theme::CARD_EDGE)
        .cursor_not_allowed()
        .child(
            row()
                .items_start()
                .gap(px(12.0))
                .child(mark.render(MARK_SIZE, bump))
                .child(
                    col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(4.0))
                        .child(components::text(
                            theme::size::NODE_TITLE + bump,
                            theme::DISABLED,
                            label,
                        ))
                        .child(
                            components::metadata(theme::size::CHROME_SMALL + bump, reason)
                                .debug_selector(move || selector)
                                .line_height(px(18.0 + bump)),
                        ),
                )
                .child(components::icon("ban", 14.0, theme::DISABLED)),
        )
}
