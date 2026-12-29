use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

use super::discovery::discovery_settled;
use super::history_detail::{preview_button, render_manifest_detail};
use super::items::should_show_disabled_mcp_notice;
use super::model::{
    DISABLED_MCP_INERT_COPY_NOTICE, ImportSourceKind, build_import_source_ref,
    import_status_presentation, resolve_selected_manifest_id,
};
use super::scan::cached_detected_sources;
use super::state::{maybe_prefill_detected_path, source_input, ui_state};
use super::{
    BG_ELEVATED, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_HAIRLINE, TEXT_INK, TEXT_MUTED,
    TEXT_TERTIARY, badge_chip, notice_banner,
};

fn render_preview_form(
    session: &DesktopSession,
    source_kind: ImportSourceKind,
    selected_manifest: Option<&v1::ImportManifest>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let detected = cached_detected_sources(cx);
    let settled = discovery_settled(session, cx);
    let input = source_input(source_kind, cx);
    let selected_items = selected_manifest
        .and_then(|m| m.r#ref.as_ref())
        .map(|r| session.import_items(&r.id))
        .unwrap_or_default();
    let show_notice =
        should_show_disabled_mcp_notice(source_kind, selected_manifest, &selected_items);

    let detected_bar = (!detected.is_empty()).then(|| {
        let cards = detected.iter().fold(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .min_w_0()
                .gap(px(6.0)),
            |acc, det| {
                let kind = det.kind;
                let full_path = det.full_path.clone();
                let active = source_kind == kind;
                let ti = input.clone();
                acc.child(
                    div()
                        .id(SharedString::from(format!(
                            "import-detected-{}",
                            kind.as_ref_kind()
                        )))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(if active { BG_TONAL } else { BG_SIDEBAR })
                        .border_1()
                        .border_color(if active { theme::PRIMARY } else { BORDER_CARD })
                        .cursor_pointer()
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            TEXT_INK,
                            kind.label(),
                        ))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::ACCENT,
                            det.display_path.clone(),
                        ))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            ui_state(cx).source_kind = kind;
                            let path = full_path.clone();
                            ti.update(cx, |e, cx| e.set_text(path, cx));
                            cx.notify();
                        })),
                )
            },
        );
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap(px(4.0))
            .child(components::section_label("DETECTED ON THIS MACHINE"))
            .child(cards)
    });

    let kind_chips = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .min_w_0()
        .gap(px(6.0))
        .children(ImportSourceKind::ALL.into_iter().map(|kind| {
            let det = detected.clone();
            components::pill_chip(kind.label(), source_kind == kind)
                .id(SharedString::from(format!(
                    "import-kind-{}",
                    kind.as_ref_kind()
                )))
                .cursor_pointer()
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    ui_state(cx).source_kind = kind;
                    let ti = source_input(kind, cx);
                    if kind.is_snapshot() {
                        maybe_prefill_detected_path(&ti, kind, &det, cx);
                    }
                    cx.notify();
                }))
        }));

    div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(10.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
        .child(components::section_label("MANUAL SOURCE PREVIEW"))
        .children(detected_bar)
        .child(kind_chips)
        .when(show_notice, |f| {
            f.child(notice_banner(DISABLED_MCP_INERT_COPY_NOTICE, false, bump))
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(BG_ELEVATED)
                        .border_1()
                        .border_color(BORDER_CARD)
                        .child(input),
                )
                .child(
                    preview_button(
                        "import-wizard-preview",
                        "Preview import",
                        settled,
                        components::primary_button,
                        cx.listener(move |session, _: &ClickEvent, _, cx| {
                            let kind = ui_state(cx).source_kind;
                            let raw = source_input(kind, cx).read(cx).text().to_owned();
                            let env_id = session.snapshot.environment_id.clone();
                            match build_import_source_ref(kind, &raw, &env_id) {
                                Ok(source_ref) => {
                                    session.last_error = None;
                                    session.preview_import(source_ref, cx);
                                }
                                Err(msg) => {
                                    session.last_error = Some(msg);
                                    cx.notify();
                                }
                            }
                        }),
                    )
                    .flex_shrink_0(),
                ),
        )
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                TEXT_TERTIARY,
                source_kind.helper_copy(),
            )
            .min_w_0(),
        )
}

fn render_manifest_rows(
    manifests: &[&v1::ImportManifest],
    selected_id: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let mut rows = div().flex().flex_col().min_w_0().gap(px(6.0));
    if manifests.is_empty() {
        return rows.child(components::text(
            theme::size::CHROME_SMALL + bump,
            TEXT_MUTED,
            "No imports yet.",
        ));
    }
    for manifest in manifests {
        let Some(m_ref) = manifest.r#ref.clone() else {
            continue;
        };
        let id = m_ref.id.clone();
        let (status_label, status_bg, status_fg) = import_status_presentation(manifest.status);
        let source_path = manifest
            .source_ref
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_default();
        let kind_label = manifest.source_ref.as_ref().map_or_else(String::new, |r| {
            ImportSourceKind::from_ref_kind(&r.kind)
                .map_or_else(|| r.kind.clone(), |k| k.label().to_owned())
        });
        let active = selected_id == Some(id.as_str());
        rows = rows.child(
            div()
                .id(SharedString::from(format!("import-manifest-{id}")))
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(4.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(if active { BG_TONAL } else { BG_SIDEBAR })
                .border_1()
                .border_color(if active { theme::PRIMARY } else { BORDER_CARD })
                .cursor_pointer()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .min_w_0()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .flex_1()
                                .min_w_0()
                                .gap(px(6.0))
                                .child(badge_chip(status_label, status_bg, status_fg, bump))
                                .child(badge_chip(kind_label, BG_ELEVATED, TEXT_MUTED, bump))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    TEXT_INK,
                                    id.clone(),
                                )),
                        )
                        .child(
                            components::mono(
                                theme::size::MONO_COUNTER + bump,
                                TEXT_MUTED,
                                format!(
                                    "{} items · {} dup",
                                    manifest.item_count, manifest.duplicate_count
                                ),
                            )
                            .flex_shrink_0(),
                        ),
                )
                .child(
                    components::mono(theme::size::MONO_COUNTER + bump, theme::ACCENT, source_path)
                        .min_w_0()
                        .overflow_hidden(),
                )
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    {
                        let st = ui_state(cx);
                        st.selected_manifest_id = Some(id.clone());
                        st.duplicate_policy = v1::DuplicatePolicy::Skip;
                    }
                    if session.import_items(&id).is_empty() {
                        session.refresh_import_items(m_ref.clone(), cx);
                    }
                    cx.notify();
                })),
        );
    }
    rows
}

pub(super) fn render_history_drawer(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let manifests = session.import_manifests();
    let (open, source_kind, duplicate_policy, selected_id) = {
        let st = ui_state(cx);
        (
            st.history_drawer_open,
            st.source_kind,
            st.duplicate_policy,
            st.selected_manifest_id.clone(),
        )
    };
    let selected_id = resolve_selected_manifest_id(selected_id.as_deref(), &manifests);
    let selected_manifest = selected_id
        .as_deref()
        .and_then(|id| session.import_manifest(id));

    let toggle = div()
        .id("import-history-drawer-toggle")
        .debug_selector(|| "import-history-drawer-toggle".to_owned())
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(14.0))
        .py(px(10.0))
        .bg(BG_ELEVATED)
        .hover(|s| s.bg(BG_TONAL))
        .cursor_pointer()
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let st = ui_state(cx);
            st.history_drawer_open = !st.history_drawer_open;
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(
                    if open {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    13.0,
                    TEXT_MUTED,
                ))
                .child(
                    components::text(
                        theme::size::CHROME + bump,
                        TEXT_INK,
                        "Import history & undo",
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    TEXT_MUTED,
                    match manifests.len() {
                        1 => "1 import".to_owned(),
                        n => format!("{n} imports"),
                    },
                )),
        )
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            TEXT_TERTIARY,
            if open {
                "Hide"
            } else {
                "Manual preview & undo"
            },
        ));

    div()
        .flex()
        .flex_col()
        .flex_none()
        .min_w_0()
        .rounded(px(10.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
        .overflow_hidden()
        .child(toggle)
        .when(open, |drawer| {
            drawer.child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(px(10.0))
                    .p(px(12.0))
                    .border_t_1()
                    .border_color(BORDER_HAIRLINE)
                    .child(render_preview_form(
                        session,
                        source_kind,
                        selected_manifest,
                        bump,
                        cx,
                    ))
                    .child(render_manifest_rows(
                        &manifests,
                        selected_id.as_deref(),
                        bump,
                        cx,
                    ))
                    .when_some(selected_manifest, |d, m| {
                        d.child(render_manifest_detail(
                            session,
                            m,
                            duplicate_policy,
                            bump,
                            cx,
                        ))
                    }),
            )
        })
        .into_any_element()
}
