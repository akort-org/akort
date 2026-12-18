//! Docs: generated PR review guides and their staleness, plus the project subsystem map.

use std::collections::BTreeSet;

use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder as _, px,
};

use crate::components;
use crate::layout::{self, LayoutRects};
use crate::session::DesktopSession;
use crate::theme::{self, AgentState};
use crate::v1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocsServiceStatus {
    Unsupported { reason: String },
    Empty,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocSubsystemEntry {
    pub id: String,
    pub kind: v1::DocKind,
    pub title: String,
    pub summary: String,
    pub rel_path: String,
    pub owns_paths: Vec<String>,
    pub stale: bool,
    pub stale_files: Vec<String>,
    pub last_verified_commit: String,
    pub token_estimate: u64,
}

impl From<&v1::DocMeta> for DocSubsystemEntry {
    fn from(meta: &v1::DocMeta) -> Self {
        let kind = meta
            .kind
            .and_then(|raw| v1::DocKind::try_from(raw).ok())
            .unwrap_or(v1::DocKind::Overview);
        Self {
            id: meta.id.clone(),
            kind,
            title: meta.title.clone(),
            summary: meta.summary.clone(),
            rel_path: meta.rel_path.clone(),
            owns_paths: meta.owns_paths.clone(),
            stale: meta.stale,
            stale_files: meta.stale_files.clone(),
            last_verified_commit: meta.last_verified_commit.clone(),
            token_estimate: meta.token_estimate,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrGuideSummaryRow {
    pub pr_id: String,
    pub pr_label: String,
    pub head_sha: String,
    pub entry_count: usize,
    pub stale: bool,
    pub has_witness: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsViewModel {
    pub service_status: DocsServiceStatus,
    pub subsystems: Vec<DocSubsystemEntry>,
    pub stale_subsystem_count: usize,
    pub pr_guides: Vec<PrGuideSummaryRow>,
    pub stale_pr_guide_count: usize,
}

pub fn doc_kind_label(kind: v1::DocKind) -> &'static str {
    match kind {
        v1::DocKind::Overview => "Overview",
        v1::DocKind::Domain => "Domain",
        v1::DocKind::Invariant => "Invariant",
        v1::DocKind::Decision => "Decision",
        v1::DocKind::Runbook => "Runbook",
        v1::DocKind::External => "External",
    }
}

pub fn build_docs_view_model(
    session: &DesktopSession,
    docs_override: Option<&[v1::DocMeta]>,
) -> DocsViewModel {
    build_docs_view_model_from_snapshot(&session.snapshot, docs_override)
}

fn build_docs_view_model_from_snapshot(
    snapshot: &akort_client::StoreSnapshot,
    docs_override: Option<&[v1::DocMeta]>,
) -> DocsViewModel {
    let (service_status, subsystems) = match docs_override {
        Some(docs) if !docs.is_empty() => (
            DocsServiceStatus::Ready,
            docs.iter().map(DocSubsystemEntry::from).collect::<Vec<_>>(),
        ),
        Some(_) => (DocsServiceStatus::Empty, Vec::new()),
        None => (
            DocsServiceStatus::Unsupported {
                reason: "DocsService is not wired into akort-client yet".to_owned(),
            },
            Vec::new(),
        ),
    };
    let stale_subsystem_count = subsystems.iter().filter(|entry| entry.stale).count();

    let mut guide_pr_ids: BTreeSet<String> = snapshot
        .pr_guides
        .values()
        .map(|entry| entry.pr_id.clone())
        .chain(snapshot.stale_pr_guides.iter().cloned())
        .chain(snapshot.prs.keys().cloned())
        .collect();
    if !snapshot.stale.contains("guides") && guide_pr_ids.is_empty() {
        guide_pr_ids = snapshot.prs.keys().cloned().collect();
    }

    let mut pr_guides = Vec::with_capacity(guide_pr_ids.len());
    for pr_id in guide_pr_ids {
        if pr_id.is_empty() {
            continue;
        }
        let entries = snapshot.pr_guide(&pr_id);
        let has_witness = entries.iter().any(|entry| entry.red_before_green.is_some());
        let stale = snapshot.is_pr_guide_stale(&pr_id);
        let pr = snapshot.prs.get(&pr_id);
        let pr_label = pr.map_or_else(
            || pr_id.clone(),
            |pull| {
                if pull.number > 0 {
                    format!("#{} {}", pull.number, pull.branch)
                } else {
                    pr_id.clone()
                }
            },
        );
        let head_sha = pr.map(|pull| pull.head_sha.clone()).unwrap_or_default();
        pr_guides.push(PrGuideSummaryRow {
            pr_id,
            pr_label,
            head_sha,
            entry_count: entries.len(),
            stale,
            has_witness,
        });
    }
    pr_guides.sort_by(|a, b| a.pr_id.cmp(&b.pr_id));
    let stale_pr_guide_count = pr_guides.iter().filter(|row| row.stale).count();

    DocsViewModel {
        service_status,
        subsystems,
        stale_subsystem_count,
        pr_guides,
        stale_pr_guide_count,
    }
}

pub fn docs_initialize_disabled_reason(status: &DocsServiceStatus) -> String {
    match status {
        DocsServiceStatus::Unsupported { reason } => reason.clone(),
        DocsServiceStatus::Empty => {
            "DocsService Upsert is not wired in akort-client yet".to_owned()
        }
        DocsServiceStatus::Ready => {
            "DocsService RebuildIndex is not wired in akort-client yet".to_owned()
        }
    }
}

pub fn stale_reaudit_targets(model: &DocsViewModel) -> Vec<(String, String)> {
    model
        .pr_guides
        .iter()
        .filter(|row| row.stale && !row.head_sha.is_empty())
        .map(|row| (row.pr_id.clone(), row.head_sha.clone()))
        .collect()
}

pub fn render_docs(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_docs_with_meta(session, layout, None, cx)
}

pub fn render_docs_with_meta(
    session: &DesktopSession,
    layout: &LayoutRects,
    docs_override: Option<&[v1::DocMeta]>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let model = build_docs_view_model(session, docs_override);
    let filter_stale = docs_filter_stale();

    let all_chip = components::pill_chip("All", !filter_stale)
        .id("docs-filter-all")
        .cursor_pointer()
        .on_click(cx.listener(|_, _: &gpui::ClickEvent, _, cx| {
            set_docs_filter_stale(false);
            cx.notify();
        }));
    let stale_chip = components::pill_chip("Stale only", filter_stale)
        .id("docs-filter-stale")
        .cursor_pointer()
        .on_click(cx.listener(|_, _: &gpui::ClickEvent, _, cx| {
            set_docs_filter_stale(true);
            cx.notify();
        }));

    let initialize_control: AnyElement = components::disabled_cta(
        "docs-initialize-disabled",
        "Initialize",
        docs_initialize_disabled_reason(&model.service_status),
    )
    .into_any_element();

    let pr_ids: Vec<String> = model
        .pr_guides
        .iter()
        .map(|row| row.pr_id.clone())
        .collect();
    let no_prs = pr_ids.is_empty();
    let refresh_control: AnyElement = if no_prs {
        components::disabled_cta(
            "docs-refresh-disabled",
            "Refresh",
            "No linked PRs carry a review guide to refresh",
        )
        .into_any_element()
    } else {
        let pr_ids = pr_ids.clone();
        components::secondary_button("docs-refresh", "Refresh")
            .on_click(cx.listener(move |session, _: &gpui::ClickEvent, _, cx| {
                for pr_id in &pr_ids {
                    session.refresh_pr_guide(pr_id, cx);
                }
            }))
            .into_any_element()
    };

    let reaudit_control: AnyElement = if no_prs {
        components::disabled_cta(
            "docs-reaudit-disabled",
            "Re-audit",
            "No PR review guides available to re-audit",
        )
        .into_any_element()
    } else {
        let stale_targets = stale_reaudit_targets(&model);
        if stale_targets.is_empty() {
            components::disabled_cta(
                "docs-reaudit-disabled",
                "Re-audit",
                "All PR review guides are up to date — use per-row Re-audit to regenerate an individual PR",
            )
            .into_any_element()
        } else {
            let targets = stale_targets;
            components::secondary_button("docs-reaudit", "Re-audit")
                .on_click(cx.listener(move |session, _: &gpui::ClickEvent, _, cx| {
                    for (pr_id, head_sha) in &targets {
                        session.generate_pr_guide(pr_id, head_sha, cx);
                    }
                }))
                .into_any_element()
        }
    };

    let toolbar = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(layout::PANEL_TOOLBAR_H))
        .px(px(12.0))
        .gap(px(8.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, "Docs")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    format!(
                        "{} subsystems · {} stale · {} PR guide entries",
                        model.subsystems.len(),
                        model.stale_subsystem_count,
                        model
                            .pr_guides
                            .iter()
                            .map(|row| row.entry_count)
                            .sum::<usize>()
                    ),
                ))
                .child(all_chip)
                .child(stale_chip),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(initialize_control)
                .child(refresh_control)
                .child(reaudit_control),
        );

    let subsystem_section = match &model.service_status {
        DocsServiceStatus::Unsupported { .. } => div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(theme::RAISED)
                            .font_family(theme::FONT_MONO)
                            .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                            .text_color(theme::MUTED)
                            .child(components::icon("info", 12.0, theme::MUTED))
                            .child("DocsService · Not wired in client"),
                    ),
            )
            .child(components::text(
                theme::size::CHROME + bump,
                theme::BODY,
                "The .akort/docs/ subsystem index awaits akort-client DocsService wiring (Index, ListStale, Search, Read).",
            )),
        DocsServiceStatus::Empty => div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(components::text(
                theme::size::CHROME + bump,
                theme::INK,
                "No project docs indexed yet.",
            ))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                "Use Initialize to create the .akort/docs/ subsystem map (overview, domain, invariants, decisions, runbooks).",
            )),
        DocsServiceStatus::Ready => {
            let mut cards = div().flex().flex_col().gap(px(8.0));
            for entry in &model.subsystems {
                if filter_stale && !entry.stale {
                    continue;
                }
                let (badge_label, badge_bg, badge_fg) = if entry.stale {
                    ("Stale", theme::STATUS_WARN, AgentState::NeedsYou.color())
                } else {
                    (
                        "Verified",
                        theme::STATUS_POSITIVE,
                        AgentState::Running.color(),
                    )
                };
                let mut stale_files = div().flex().flex_col().gap(px(2.0));
                for file in &entry.stale_files {
                    stale_files = stale_files.child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        AgentState::NeedsYou.color(),
                        file.clone(),
                    ));
                }
                let owns_paths: Vec<String> = entry.owns_paths.clone();
                cards = cards.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .p(px(12.0))
                        .rounded(px(8.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(if entry.stale {
                            AgentState::NeedsYou.color()
                        } else {
                            theme::CARD_EDGE
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(theme::RAISED)
                                                .font_family(theme::FONT_MONO)
                                                .text_size(theme::type_px(
                                                    theme::size::MONO_COUNTER,
                                                    bump,
                                                ))
                                                .text_color(theme::ACCENT)
                                                .child(doc_kind_label(entry.kind)),
                                        )
                                        .child(
                                            components::text(
                                                theme::size::CHROME + bump,
                                                theme::INK,
                                                entry.title.clone(),
                                            )
                                            .font_weight(FontWeight::SEMIBOLD),
                                        ),
                                )
                                .child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(badge_bg)
                                        .font_family(theme::FONT_MONO)
                                        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                                        .text_color(badge_fg)
                                        .child(badge_label),
                                ),
                        )
                        .when(!entry.summary.is_empty(), |card| {
                            card.child(components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::BODY,
                                entry.summary.clone(),
                            ))
                        })
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::ACCENT,
                            entry.rel_path.clone(),
                        ))
                        .when(!owns_paths.is_empty(), |card| {
                            let mut row = div().flex().flex_row().items_center().gap(px(4.0));
                            for path in owns_paths.iter().take(4) {
                                row = row.child(
                                    div()
                                        .px(px(5.0))
                                        .py(px(1.0))
                                        .rounded(px(4.0))
                                        .bg(theme::RAISED)
                                        .font_family(theme::FONT_MONO)
                                        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                                        .text_color(theme::MUTED)
                                        .child(path.clone()),
                                );
                            }
                            card.child(row)
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::TERTIARY,
                                    format!("verified @ {}", entry.last_verified_commit),
                                ))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::TERTIARY,
                                    format!("~{} tokens", entry.token_estimate),
                                )),
                        )
                        .when(entry.stale && !entry.stale_files.is_empty(), |card| {
                            card.child(stale_files)
                        }),
                );
            }
            if filter_stale && model.stale_subsystem_count == 0 {
                cards = cards.child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "All indexed subsystems are fresh.",
                ));
            }
            cards
        }
    };

    let mut guide_rows = div().flex().flex_col().gap(px(6.0));
    for row in &model.pr_guides {
        if filter_stale && !row.stale {
            continue;
        }
        let refresh_pr = row.pr_id.clone();
        let reaudit_pr = row.pr_id.clone();
        let reaudit_head = row.head_sha.clone();
        let mut badges = div().flex().flex_row().items_center().gap(px(4.0));
        if row.stale {
            badges = badges.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(theme::STATUS_WARN)
                    .font_family(theme::FONT_MONO)
                    .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                    .text_color(AgentState::NeedsYou.color())
                    .child("Stale"),
            );
        }
        if row.has_witness {
            badges = badges.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(theme::STATUS_POSITIVE)
                    .font_family(theme::FONT_MONO)
                    .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                    .text_color(AgentState::Running.color())
                    .child("Witness"),
            );
        }
        let row_reaudit_control: AnyElement = if row.head_sha.is_empty() {
            components::disabled_cta(
                SharedString::from(format!("docs-pr-reaudit-{}", row.pr_id)),
                "Re-audit",
                "Missing PR head commit SHA",
            )
            .h(px(24.0))
            .px(px(8.0))
            .into_any_element()
        } else {
            components::secondary_button(
                SharedString::from(format!("docs-pr-reaudit-{}", row.pr_id)),
                "Re-audit",
            )
            .h(px(24.0))
            .px(px(8.0))
            .on_click(cx.listener(move |session, _: &gpui::ClickEvent, _, cx| {
                session.generate_pr_guide(&reaudit_pr, &reaudit_head, cx);
            }))
            .into_any_element()
        };
        guide_rows = guide_rows.child(
            div()
                .id(SharedString::from(format!("docs-pr-guide-{}", row.pr_id)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(if row.stale {
                    AgentState::NeedsYou.color()
                } else {
                    theme::CARD_EDGE
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::icon("git-pull-request", 13.0, theme::ACCENT))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::INK,
                                row.pr_label.clone(),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            format!("head {}", row.head_sha),
                        ))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            format!("{} entries", row.entry_count),
                        ))
                        .child(badges),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            components::secondary_button(
                                SharedString::from(format!("docs-pr-refresh-{}", row.pr_id)),
                                "Refresh",
                            )
                            .h(px(24.0))
                            .px(px(8.0))
                            .on_click(cx.listener(
                                move |session, _: &gpui::ClickEvent, _, cx| {
                                    session.refresh_pr_guide(&refresh_pr, cx);
                                },
                            )),
                        )
                        .child(row_reaudit_control),
                ),
        );
    }
    if model.pr_guides.is_empty() || (filter_stale && model.stale_pr_guide_count == 0) {
        let note = if model.pr_guides.is_empty() {
            "No PR review guides loaded yet. Select a PR to fetch its guide."
        } else {
            "No stale PR review guides."
        };
        guide_rows = guide_rows.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            note,
        ));
    }

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(14.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(components::section_label("SUBSYSTEM MAP"))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            format!("{} stale", model.stale_subsystem_count),
                        )),
                )
                .child(subsystem_section),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(components::section_label("PR REVIEW GUIDES"))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            if model.stale_pr_guide_count > 0 {
                                AgentState::NeedsYou.color()
                            } else {
                                theme::TERTIARY
                            },
                            format!("{} stale", model.stale_pr_guide_count),
                        )),
                )
                .child(guide_rows),
        );

    if let Some(notice) = session.status_notice.as_ref() {
        let notice_el: Div = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(theme::STATUS_BLUE)
            .border_1()
            .border_color(AgentState::Waiting.color())
            .child(components::icon("info", 12.0, AgentState::Waiting.color()))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                notice.clone(),
            ));
        body = body.child(notice_el);
    }

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(toolbar)
        .child(
            div()
                .id("docs-scroll")
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .child(body),
        )
        .into_any_element()
}

static DOCS_UI_STATE: std::sync::OnceLock<parking_lot::Mutex<bool>> = std::sync::OnceLock::new();

fn docs_filter_stale() -> bool {
    *DOCS_UI_STATE
        .get_or_init(|| parking_lot::Mutex::new(false))
        .lock()
}

fn set_docs_filter_stale(stale: bool) {
    *DOCS_UI_STATE
        .get_or_init(|| parking_lot::Mutex::new(false))
        .lock() = stale;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    #[test]
    fn docs_view_model_reports_unsupported_without_override() {
        let snapshot = akort_client::StoreSnapshot::default();
        let model = build_docs_view_model_from_snapshot(&snapshot, None);
        assert!(matches!(
            model.service_status,
            DocsServiceStatus::Unsupported { .. }
        ));
        assert!(model.subsystems.is_empty());
        assert_eq!(model.stale_subsystem_count, 0);
    }

    #[test]
    fn docs_view_model_projects_override_and_stale_subsystems() {
        let snapshot = akort_client::StoreSnapshot::default();
        let docs = [
            v1::DocMeta {
                id: "doc-1".to_owned(),
                kind: Some(v1::DocKind::Invariant as i32),
                title: "Pure reducer".to_owned(),
                summary: "Store stays pure".to_owned(),
                rel_path: ".akort/docs/invariants/store.md".to_owned(),
                owns_paths: vec!["crates/akort-client".to_owned()],
                stale: true,
                stale_files: vec!["crates/akort-client/src/store.rs".to_owned()],
                last_verified_commit: "abc1234".to_owned(),
                token_estimate: 420,
                ..Default::default()
            },
            v1::DocMeta {
                id: "doc-2".to_owned(),
                kind: Some(v1::DocKind::Overview as i32),
                title: "Overview".to_owned(),
                rel_path: ".akort/docs/overview.md".to_owned(),
                stale: false,
                ..Default::default()
            },
        ];
        let model = build_docs_view_model_from_snapshot(&snapshot, Some(&docs));
        assert_eq!(model.service_status, DocsServiceStatus::Ready);
        assert_eq!(model.subsystems.len(), 2);
        assert_eq!(model.stale_subsystem_count, 1);
        assert_eq!(model.subsystems[0].kind, v1::DocKind::Invariant);
        assert_eq!(model.subsystems[0].stale_files.len(), 1);
        assert_eq!(doc_kind_label(v1::DocKind::Invariant), "Invariant");
        assert_eq!(doc_kind_label(v1::DocKind::Runbook), "Runbook");
    }

    #[test]
    fn docs_view_model_projects_pr_guides_with_stale_and_witness_flags() {
        let snapshot = akort_client::StoreSnapshot {
            prs: Arc::new(BTreeMap::from([(
                "pr-248".to_owned(),
                v1::PullRequest {
                    number: 248,
                    branch: "feat/map".to_owned(),
                    head_sha: "deadbeef".to_owned(),
                    ..Default::default()
                },
            )])),
            pr_guides: Arc::new(BTreeMap::from([
                (
                    "g1".to_owned(),
                    v1::GuideEntry {
                        pr_id: "pr-248".to_owned(),
                        ordinal: 0,
                        title: "Marker".to_owned(),
                        red_before_green: Some(v1::RedBeforeGreen {
                            test_command: "cargo test".to_owned(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ),
                (
                    "g2".to_owned(),
                    v1::GuideEntry {
                        pr_id: "pr-248".to_owned(),
                        ordinal: 1,
                        title: "Replay".to_owned(),
                        ..Default::default()
                    },
                ),
            ])),
            stale_pr_guides: Arc::new(BTreeSet::from(["pr-248".to_owned()])),
            ..Default::default()
        };
        let model = build_docs_view_model_from_snapshot(&snapshot, None);
        assert_eq!(model.pr_guides.len(), 1);
        let row = &model.pr_guides[0];
        assert_eq!(row.pr_id, "pr-248");
        assert_eq!(row.pr_label, "#248 feat/map");
        assert_eq!(row.head_sha, "deadbeef");
        assert_eq!(row.entry_count, 2);
        assert!(row.stale);
        assert!(row.has_witness);
        assert_eq!(model.stale_pr_guide_count, 1);
    }
}
