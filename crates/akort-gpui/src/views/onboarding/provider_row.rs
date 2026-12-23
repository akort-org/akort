use akort_proto::onboarding::validate_account_slug;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::session::DesktopSession;
use crate::theme::{self, Token};

use super::catalog::{NamedSubscription, ProviderEntry, provider_path_summary};
use super::catalog_ops::{
    add_named_sub_for_provider, remove_named_sub_for_provider, toggle_provider_checked,
};
use super::chrome::{
    BG_ELEVATED, BG_SELECTED_TINT, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_PRIMARY,
    STATE_RUNNING, STATUS_ERROR_BG, STATUS_ERROR_FG, STATUS_POSITIVE, STATUS_POSITIVE_BORDER,
    TEXT_BODY, TEXT_INK, TEXT_MUTED, TEXT_TERTIARY, checkbox_box,
};
use super::state::{slug_edit_input, ui_state};

fn provider_glyph_box(provider: &ProviderEntry, bump: f32) -> Div {
    let (bg, border, fg) = provider.glyph_palette;
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(28.0))
        .rounded(px(7.0))
        .bg(Token(bg))
        .border_1()
        .border_color(Token(border))
        .child(
            components::mono(11.5 + bump, Token(fg), provider.glyph.clone())
                .font_weight(FontWeight::SEMIBOLD),
        )
}

fn render_sub_chip(
    provider_id: &str,
    sub: &NamedSubscription,
    editing: bool,
    multi_mode: bool,
    can_remove: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let slug_err = validate_account_slug(&sub.slug).err();
    let pid = provider_id.to_owned();
    let sub_uid = sub.uid;
    let border_col = if slug_err.is_some() {
        STATUS_ERROR_FG
    } else if editing {
        BORDER_PRIMARY
    } else {
        BORDER_CARD
    };

    let mut chip = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(7.0))
        .bg(if slug_err.is_some() {
            STATUS_ERROR_BG
        } else {
            BG_SIDEBAR
        })
        .border_1()
        .border_color(border_col);

    if editing {
        let input = slug_edit_input(provider_id, sub_uid, &sub.slug, cx);
        let done_pid = pid.clone();
        chip = chip
            .child(components::mono(11.0 + bump, TEXT_TERTIARY, "name:"))
            .child(div().w(px(110.0)).min_w_0().child(input))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "onboard-sub-done-{pid}-{sub_uid}"
                    )))
                    .flex()
                    .items_center()
                    .px(px(5.0))
                    .h(px(20.0))
                    .rounded(px(4.0))
                    .bg(BG_ELEVATED)
                    .hover(|s| s.bg(BG_TONAL))
                    .cursor_pointer()
                    .child(components::icon("check", 11.0, STATE_RUNNING))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        let mut st = ui_state().lock();
                        if st.editing_sub.as_ref() == Some(&(done_pid.clone(), sub_uid)) {
                            st.editing_sub = None;
                        }
                        cx.notify();
                    })),
            );
    } else {
        let edit_pid = pid.clone();
        let edit_slug = sub.slug.clone();
        let dot_color = if slug_err.is_some() {
            STATUS_ERROR_FG
        } else {
            STATE_RUNNING
        };
        let label_part = div()
            .id(SharedString::from(format!(
                "onboard-sub-edit-{pid}-{sub_uid}"
            )))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .when(multi_mode, |el| {
                el.child(div().size(px(6.0)).rounded_full().bg(dot_color))
            })
            .when(!multi_mode, |el| {
                el.child(components::icon("pencil", 11.0, TEXT_TERTIARY))
            })
            .child(components::mono(
                11.5 + bump,
                if slug_err.is_some() {
                    STATUS_ERROR_FG
                } else {
                    TEXT_INK
                },
                format!("name: {}", sub.slug),
            ))
            .when(multi_mode && !sub.origin_tag.is_empty(), |el| {
                el.child(components::text(
                    11.0 + bump,
                    TEXT_TERTIARY,
                    format!("· {}", sub.origin_tag),
                ))
            })
            .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                ui_state().lock().editing_sub = Some((edit_pid.clone(), sub_uid));
                let input = slug_edit_input(&edit_pid, sub_uid, &edit_slug, cx);
                let next_slug = edit_slug.clone();
                input.update(cx, |ti, cx| {
                    if ti.text() != next_slug {
                        ti.set_text(next_slug, cx);
                    }
                    ti.focus(window, cx);
                });
                cx.notify();
            }));
        chip = chip.child(label_part);
    }

    if can_remove {
        let rm_pid = pid;
        chip = chip.child(
            div()
                .id(SharedString::from(format!(
                    "onboard-sub-rm-{rm_pid}-{sub_uid}"
                )))
                .flex()
                .items_center()
                .justify_center()
                .size(px(18.0))
                .rounded(px(4.0))
                .hover(|s| s.bg(BG_TONAL))
                .cursor_pointer()
                .child(components::icon("x", 10.0, TEXT_MUTED))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    remove_named_sub_for_provider(&rm_pid, sub_uid);
                    cx.notify();
                })),
        );
    }
    chip
}

fn add_named_sub_btn(provider_id: &str, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let pid = provider_id.to_owned();
    div().child(
        div()
            .id(SharedString::from(format!("onboard-add-sub-{pid}")))
            .flex()
            .items_center()
            .flex_none()
            .h(px(28.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .bg(BG_SIDEBAR)
            .border_1()
            .border_color(BORDER_CARD)
            .hover(|s| s.bg(BG_TONAL).border_color(BORDER_PRIMARY))
            .cursor_pointer()
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                TEXT_BODY,
                "+ Add named sub",
            ))
            .on_click(cx.listener(move |session, _: &ClickEvent, window, cx| {
                if let Ok((uid, slug)) = add_named_sub_for_provider(session, &pid, None) {
                    ui_state().lock().editing_sub = Some((pid.clone(), uid));
                    let input = slug_edit_input(&pid, uid, &slug, cx);
                    input.update(cx, |ti, cx| {
                        ti.set_text(slug, cx);
                        ti.focus(window, cx);
                    });
                }
                cx.notify();
            })),
    )
}

pub(super) fn render_provider_row(
    provider: &ProviderEntry,
    editing_sub: Option<&(String, u64)>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let supported = provider.is_supported();
    let expanded = supported && provider.checked && provider.subs.len() > 1;
    let toggle_id = provider.id.clone();
    let path_line = provider_path_summary(provider);
    let row_err = (supported && provider.checked)
        .then(|| {
            provider
                .subs
                .iter()
                .find_map(|s| validate_account_slug(&s.slug).err())
        })
        .flatten();

    let left_toggle = div()
        .id(SharedString::from(format!(
            "onboard-provider-toggle-{}",
            provider.id
        )))
        .flex()
        .flex_row()
        .items_center()
        .flex_1()
        .min_w_0()
        .gap(px(10.0))
        .when(supported, |el| el.cursor_pointer())
        .when(!supported, |el| el.opacity(0.65))
        .child(checkbox_box(supported && provider.checked))
        .child(provider_glyph_box(provider, bump))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(2.0))
                .child(
                    components::text(13.0 + bump, TEXT_INK, provider.display_name.clone())
                        .font_weight(FontWeight::MEDIUM)
                        .overflow_hidden(),
                )
                .child(components::mono(11.0 + bump, TEXT_TERTIARY, path_line).overflow_hidden()),
        )
        .when(supported, |el| {
            el.on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                toggle_provider_checked(session, &toggle_id);
                cx.notify();
            }))
        });

    let right_controls: AnyElement = if !supported {
        let hint = if provider.base_url.is_some() {
            "Use + Custom /v1"
        } else {
            "Coming soon"
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .gap(px(5.0))
            .h(px(26.0))
            .px(px(10.0))
            .rounded_full()
            .bg(BG_SIDEBAR)
            .border_1()
            .border_color(BORDER_CARD)
            .child(components::mono(10.5 + bump, TEXT_TERTIARY, hint))
            .into_any_element()
    } else if expanded {
        div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .h(px(26.0))
                    .px(px(9.0))
                    .rounded_full()
                    .bg(STATUS_POSITIVE)
                    .border_1()
                    .border_color(STATUS_POSITIVE_BORDER)
                    .child(div().size(px(6.0)).rounded_full().bg(STATE_RUNNING))
                    .child(components::mono(
                        11.0 + bump,
                        STATE_RUNNING,
                        format!("{} named", provider.subs.len()),
                    )),
            )
            .child(add_named_sub_btn(&provider.id, bump, cx))
            .into_any_element()
    } else if provider.checked {
        let mut group = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .gap(px(8.0));
        if let Some(sub) = provider.subs.first() {
            let is_editing = editing_sub == Some(&(provider.id.clone(), sub.uid));
            group = group.child(render_sub_chip(
                &provider.id,
                sub,
                is_editing,
                false,
                false,
                bump,
                cx,
            ));
        }
        group
            .child(add_named_sub_btn(&provider.id, bump, cx))
            .into_any_element()
    } else {
        let skip_pid = provider.id.clone();
        div()
            .id(SharedString::from(format!(
                "onboard-provider-skip-{}",
                provider.id
            )))
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .gap(px(5.0))
            .h(px(26.0))
            .px(px(10.0))
            .rounded_full()
            .bg(BG_SIDEBAR)
            .border_1()
            .border_color(BORDER_CARD)
            .hover(|s| s.bg(BG_TONAL))
            .cursor_pointer()
            .child(div().size(px(5.0)).rounded_full().bg(TEXT_TERTIARY))
            .child(components::text(
                11.0 + bump,
                TEXT_MUTED,
                if provider.detected { "Skip" } else { "Enable" },
            ))
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                toggle_provider_checked(session, &skip_pid);
                cx.notify();
            }))
            .into_any_element()
    };

    let border = if row_err.is_some() {
        STATUS_ERROR_FG
    } else if expanded {
        BORDER_PRIMARY
    } else {
        BORDER_CARD
    };
    let mut card = div()
        .flex()
        .flex_col()
        .w_full()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(10.0))
        .rounded(px(10.0))
        .bg(if expanded {
            BG_SELECTED_TINT
        } else {
            BG_ELEVATED
        })
        .border_1()
        .border_color(border)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .min_w_0()
                .gap(px(10.0))
                .child(left_toggle)
                .child(right_controls),
        );

    if expanded {
        let can_remove = provider.subs.len() > 1;
        let chips = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .pl(px(28.0))
            .children(provider.subs.iter().map(|sub| {
                let is_editing = editing_sub == Some(&(provider.id.clone(), sub.uid));
                render_sub_chip(&provider.id, sub, is_editing, true, can_remove, bump, cx)
            }));
        card = card.child(chips);
    }

    if let Some(err) = row_err {
        card = card.child(div().pl(px(28.0)).child(components::text(
            11.0 + bump,
            STATUS_ERROR_FG,
            err,
        )));
    }
    card
}
