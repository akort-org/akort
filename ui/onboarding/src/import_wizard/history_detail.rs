use std::collections::HashSet;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::session::{DesktopSession, Failure};

use super::discovery::{manual_preview_refusal, preview_manually};
use super::items::{
    ImportItemGroup, classify_import_item_group, compute_selected_item_ids, is_item_selectable,
    is_mcp_definition_item, item_id, item_skip_reason_label, summarize_import_preview,
};
use super::model::{
    ImportSourceKind, available_import_actions, import_item_disposition_label,
    import_status_presentation, openable_mission_id, policy_label,
};
use super::state::ui_state;
use super::workspace_data::display_item_label;
use super::{
    BG_ELEVATED, BG_SIDEBAR, BORDER_CARD, TEXT_INK, TEXT_MUTED, action_banner, badge_chip,
    notice_banner,
};

pub(super) const CANCEL_STAGED_COPY: &str = "Threads already imported stay in Akort if you cancel.";

/// What a manifest's source is previewed again as; a plain folder goes through the repository preview.
pub(super) fn preview_kind(ref_kind: &str) -> Option<ImportSourceKind> {
    match ref_kind {
        "dir" => Some(ImportSourceKind::Repo),
        _ => ImportSourceKind::from_ref_kind(ref_kind),
    }
}

/// Every preview makes a new manifest, so none starts while another may still make one of the same source.
pub(super) fn preview_button(
    id: &'static str,
    label: &'static str,
    refusal: Option<&'static str>,
    button: impl FnOnce(&'static str, &'static str) -> Stateful<Div>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let button = match refusal {
        None => button(id, label).on_click(on_click),
        Some(reason) => components::disabled_cta(id, label, reason),
    };
    button.debug_selector(move || id.to_owned())
}

fn render_item_groups(
    manifest: &v1::ImportManifest,
    manifest_id: &str,
    items: &[&v1::ImportItem],
    can_stage: bool,
    deselected: &HashSet<String>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let mut col = div().flex().flex_col().min_w_0().gap(px(8.0));
    if items.is_empty() {
        return col.child(components::text(
            theme::size::CHROME_SMALL + bump,
            TEXT_MUTED,
            "Items not hydrated yet — click the manifest above to load them.",
        ));
    }
    for group in ImportItemGroup::ORDER {
        let group_items: Vec<&v1::ImportItem> = items
            .iter()
            .copied()
            .filter(|item| classify_import_item_group(item) == group)
            .collect();
        if group_items.is_empty() {
            continue;
        }
        let selectable_ids: Vec<String> = group_items
            .iter()
            .copied()
            .filter(|i| is_item_selectable(i))
            .map(|i| item_id(i).to_owned())
            .collect();
        let selected_n = selectable_ids
            .iter()
            .filter(|id| !deselected.contains(*id))
            .count();
        let mut header = div()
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
                    .items_center()
                    .gap(px(6.0))
                    .child(components::section_label(group.label().to_uppercase()))
                    .child(badge_chip(
                        if can_stage && !selectable_ids.is_empty() {
                            format!("{selected_n}/{}", group_items.len())
                        } else {
                            format!("{}", group_items.len())
                        },
                        BG_SIDEBAR,
                        TEXT_MUTED,
                        bump,
                    )),
            );
        if can_stage && !selectable_ids.is_empty() {
            let (all_mid, all_ids) = (manifest_id.to_owned(), selectable_ids.clone());
            let (none_mid, none_ids) = (manifest_id.to_owned(), selectable_ids);
            header = header.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "import-group-all-{}",
                                group.slug()
                            )))
                            .cursor_pointer()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(BG_SIDEBAR)
                            .child(components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::ACCENT,
                                "Select all",
                            ))
                            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                if let Some(set) = ui_state(cx).deselected_items.get_mut(&all_mid) {
                                    for id in &all_ids {
                                        set.remove(id);
                                    }
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "import-group-none-{}",
                                group.slug()
                            )))
                            .cursor_pointer()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(BG_SIDEBAR)
                            .child(components::text(
                                theme::size::CHROME_SMALL + bump,
                                TEXT_MUTED,
                                "None",
                            ))
                            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                let st = ui_state(cx);
                                let set = st.deselected_items.entry(none_mid.clone()).or_default();
                                set.extend(none_ids.iter().cloned());
                                cx.notify();
                            })),
                    ),
            );
        }

        let mut rows = div().flex().flex_col().min_w_0().gap(px(4.0));
        for (idx, item) in group_items.iter().enumerate() {
            let (disp_label, disp_bg, disp_fg) = import_item_disposition_label(item.disposition);
            let is_skipped = item.disposition == Some(v1::ImportItemDisposition::Skipped as i32);
            let skip_reason = is_skipped
                .then(|| item_skip_reason_label(&item.source_path))
                .flatten();
            let selectable = can_stage && is_item_selectable(item);
            let id_str = item_id(item).to_owned();
            let checked = selectable && !deselected.contains(&id_str);
            let title = display_item_label(item, group);
            let mut badges = div()
                .flex()
                .flex_row()
                .items_center()
                .flex_shrink_0()
                .gap(px(4.0));
            if is_mcp_definition_item(item) {
                badges = badges.child(badge_chip("MCP", theme::STATUS_BLUE, theme::ACCENT, bump));
            }
            if let Some(reason) = skip_reason {
                badges = badges.child(badge_chip(
                    reason,
                    theme::STATUS_WARN,
                    AgentState::NeedsYou.color(),
                    bump,
                ));
            }
            badges = badges.child(badge_chip(disp_label, disp_bg, disp_fg, bump));
            if let Some(mission_id) = openable_mission_id(manifest, item) {
                badges = badges.child(
                    components::secondary_button(
                        SharedString::from(format!("import-open-thread-{mission_id}")),
                        "Open thread",
                    )
                    .flex_shrink_0()
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.select_mission(mission_id.clone(), cx);
                    })),
                );
            }
            let mut row = div()
                .id(SharedString::from(format!(
                    "import-item-{}-{idx}",
                    group.slug()
                )))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .min_w_0()
                .gap(px(8.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(BG_SIDEBAR)
                .border_1()
                .border_color(BORDER_CARD);
            if selectable {
                let (mid, iid) = (manifest_id.to_owned(), id_str);
                row = row
                    .cursor_pointer()
                    .child(components::checkbox_compact(checked))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        let st = ui_state(cx);
                        let set = st.deselected_items.entry(mid.clone()).or_default();
                        if !set.remove(&iid) {
                            set.insert(iid.clone());
                        }
                        cx.notify();
                    }));
            }
            row = row
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        if selectable && !checked {
                            TEXT_MUTED
                        } else {
                            TEXT_INK
                        },
                        title,
                    )
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden(),
                )
                .child(badges);
            rows = rows.child(row);
        }
        col = col.child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(4.0))
                .child(header)
                .child(rows),
        );
    }
    col
}

fn stage_manifest_selection(
    session: &mut DesktopSession,
    stage_ref: v1::Ref,
    stage_mid: &str,
    policy: v1::DuplicatePolicy,
    deselected: Option<&HashSet<String>>,
    cx: &mut Context<DesktopSession>,
) {
    match compute_selected_item_ids(&session.import_items(stage_mid), deselected) {
        Ok(ids) => {
            session.clear_last_error();
            session.stage_import_selected(stage_ref, policy, ids, cx);
        }
        Err(msg) => {
            session.report_failure(Failure::input(msg), cx);
        }
    }
}

pub(super) fn render_manifest_detail(
    session: &DesktopSession,
    manifest: &v1::ImportManifest,
    duplicate_policy: v1::DuplicatePolicy,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let manifest_ref = manifest.r#ref.clone().unwrap_or_default();
    let manifest_id = manifest_ref.id.clone();
    let items = session.import_items(&manifest_id);
    let actions = available_import_actions(manifest, &items);
    let (status_label, status_bg, status_fg) = import_status_presentation(manifest.status);
    let source_ref = manifest.source_ref.clone().unwrap_or_default();
    let counts = summarize_import_preview(manifest, &items);
    let deselected = ui_state(cx)
        .deselected_items
        .get(&manifest_id)
        .cloned()
        .unwrap_or_default();
    let first_mission = items.iter().find_map(|i| openable_mission_id(manifest, i));
    let terminal = matches!(
        manifest
            .status
            .and_then(|r| v1::ImportStatus::try_from(r).ok()),
        Some(v1::ImportStatus::Cancelled | v1::ImportStatus::Removed)
    );

    let source_kind = preview_kind(&source_ref.kind);
    let refusal = match source_kind {
        Some(kind) => manual_preview_refusal(session, kind, cx),
        None => {
            if ui_state(cx).warned_sources.insert(manifest_id.clone()) {
                tracing::warn!(import = %manifest_id, kind = %source_ref.kind, "unknown import source");
            }
            Some("Unknown import source")
        }
    };

    let policy_row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(components::section_label("DUPLICATE POLICY"))
        .children(
            [v1::DuplicatePolicy::Skip, v1::DuplicatePolicy::KeepBoth]
                .into_iter()
                .map(|p| {
                    components::pill_chip(policy_label(p), duplicate_policy == p)
                        .id(SharedString::from(format!("import-policy-{}", p as i32)))
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            ui_state(cx).duplicate_policy = p;
                            cx.notify();
                        }))
                }),
        );

    let mut actions_row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(8.0));
    let has_actions = actions.can_stage || actions.can_commit || actions.can_remove;
    if actions.can_stage {
        let (stage_ref, stage_mid, cancel_ref) = (
            manifest_ref.clone(),
            manifest_id.clone(),
            manifest_ref.clone(),
        );
        actions_row = actions_row
            .child(
                components::primary_button("import-wizard-stage", "Stage import").on_click(
                    cx.listener(move |session, _: &ClickEvent, _, cx| {
                        let (policy, desel) = {
                            let st = ui_state(cx);
                            (
                                st.duplicate_policy,
                                st.deselected_items.get(&stage_mid).cloned(),
                            )
                        };
                        stage_manifest_selection(
                            session,
                            stage_ref.clone(),
                            &stage_mid,
                            policy,
                            desel.as_ref(),
                            cx,
                        );
                    }),
                ),
            )
            .child(
                components::danger_button("import-wizard-cancel-previewed", "Cancel import")
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.cancel_import(cancel_ref.clone(), cx);
                    })),
            );
    }
    if actions.can_commit {
        let (commit_ref, cancel_ref) = (manifest_ref.clone(), manifest_ref.clone());
        actions_row = actions_row
            .child(
                components::primary_button("import-wizard-commit", "Commit import").on_click(
                    cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.commit_import(commit_ref.clone(), cx)
                    }),
                ),
            )
            .child(
                components::danger_button("import-wizard-cancel-staged", "Cancel staged import")
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.cancel_import(cancel_ref.clone(), cx);
                    })),
            );
    }
    if actions.can_remove
        && let Some(target_ref) = actions.remove_ref.clone()
    {
        let rev = manifest_ref.revision;
        let label = if actions.removable_copies.len() > 1 {
            "Remove imported items".to_owned()
        } else {
            "Remove import".to_owned()
        };
        actions_row = actions_row.child(
            components::danger_button(
                SharedString::from(format!("import-wizard-remove-{}", target_ref.id)),
                label,
            )
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.remove_import(target_ref.clone(), rev, cx);
            })),
        );
    }

    div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(10.0))
        .bg(BG_ELEVATED)
        .border_1()
        .border_color(BORDER_CARD)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(badge_chip(status_label, status_bg, status_fg, bump))
                .child(
                    components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::ACCENT,
                        source_ref.id.clone(),
                    )
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden(),
                ),
        )
        .when_some(first_mission, |d, mid| {
            d.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(theme::STATUS_POSITIVE)
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        AgentState::Running.color(),
                        "Committed live threads are ready in Akort.",
                    ))
                    .child(
                        components::primary_button(
                            "import-wizard-open-first-thread",
                            "Open first thread",
                        )
                        .on_click(cx.listener(
                            move |s, _: &ClickEvent, _, cx| {
                                s.select_mission(mid.clone(), cx);
                            },
                        )),
                    ),
            )
        })
        .when(actions.can_stage, |d| d.child(policy_row))
        .when(!counts.cap_summaries.is_empty(), |d| {
            d.child(notice_banner(
                format!(
                    "Preview truncated: {}.",
                    counts
                        .cap_summaries
                        .iter()
                        .map(|c| c.label.as_str())
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
                true,
                bump,
            ))
        })
        .child(render_item_groups(
            manifest,
            &manifest_id,
            &items,
            actions.can_stage,
            &deselected,
            bump,
            cx,
        ))
        .when(terminal, |d| {
            let path = source_ref.id.clone();
            d.child(action_banner(
                "Manifest is cancelled or removed. Re-preview to start over.".to_owned(),
                true,
                bump,
            ))
            .child(preview_button(
                "import-wizard-repreview",
                "Re-preview source",
                refusal,
                components::secondary_button,
                cx.listener(move |s, _: &ClickEvent, _, cx| {
                    if let Some(kind) = source_kind {
                        preview_manually(s, kind, &path, cx);
                    }
                }),
            ))
        })
        .when(has_actions, |d| d.child(actions_row))
        .when(actions.can_commit, |d| {
            d.child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    TEXT_MUTED,
                    CANCEL_STAGED_COPY,
                )
                .min_w_0()
                .debug_selector(|| "import-wizard-cancel-staged-note".to_owned()),
            )
        })
        .into_any_element()
}

#[cfg(test)]
#[path = "history_detail_tests.rs"]
mod detail_tests;

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use crate::v1;

    use super::stage_manifest_selection;

    #[gpui::test]
    fn rejected_stage_selection_shows_inline_without_log_or_toast(cx: &mut gpui::TestAppContext) {
        let session = akort_ui_session::test_support::test_session(cx, false);
        session.update(cx, |s, cx| {
            let manifest_ref = v1::Ref {
                kind: "imports".to_owned(),
                id: "import-1".to_owned(),
                revision: 1,
                environment_id: "env-local".to_owned(),
            };
            let item = v1::ImportItem {
                r#ref: Some(v1::Ref {
                    kind: "import_items".to_owned(),
                    id: "item-1".to_owned(),
                    revision: 1,
                    environment_id: "env-local".to_owned(),
                }),
                manifest_id: "import-1".to_owned(),
                source_path: "/src/item-1".to_owned(),
                disposition: Some(v1::ImportItemDisposition::New as i32),
                item_kind: Some("thread".to_owned()),
                ..Default::default()
            };
            Arc::make_mut(&mut s.snapshot)
                .apply_import_item(item)
                .unwrap();

            let deselected = HashSet::from(["item-1".to_owned()]);
            stage_manifest_selection(
                s,
                manifest_ref,
                "import-1",
                v1::DuplicatePolicy::Skip,
                Some(&deselected),
                cx,
            );

            assert_eq!(
                s.last_error.as_deref(),
                Some("Select at least one item to stage.")
            );
            assert!(s.center.log.is_empty());
            assert!(s.toasts.is_empty());
        });
    }
}
