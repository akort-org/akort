//! Import wizard: preview, stage and commit import manifests and their items.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::OnceLock;

use crate::components;
use crate::layout::{self, LayoutRects};
use crate::session::DesktopSession;
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, AgentState, Token};
use crate::v1;

const SOURCE_INPUT_KEY: &str = "import-wizard-source-path";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSourceKind {
    Repo,
    Session,
}

impl ImportSourceKind {
    pub fn as_ref_kind(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Session => "session",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Repo => "Local repository",
            Self::Session => "Session transcript",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportWizardActions {
    pub can_stage: bool,
    pub can_commit: bool,
    pub can_cancel: bool,
    pub can_remove: bool,
    pub removable_copies: Vec<v1::Ref>,
    pub stage_step_index: usize,
}

fn removable_copy(copy_ref: &v1::Ref) -> bool {
    matches!(copy_ref.kind.as_str(), "projects" | "threads") && !copy_ref.id.is_empty()
}

pub fn available_import_actions(
    manifest: &v1::ImportManifest,
    items: &[&v1::ImportItem],
) -> ImportWizardActions {
    let status = manifest
        .status
        .and_then(|raw| v1::ImportStatus::try_from(raw).ok());
    let mut actions = ImportWizardActions {
        can_stage: false,
        can_commit: false,
        can_cancel: false,
        can_remove: false,
        removable_copies: Vec::new(),
        stage_step_index: 0,
    };
    match status {
        Some(v1::ImportStatus::Previewed) => {
            actions.can_stage = true;
            actions.can_cancel = true;
        }
        Some(v1::ImportStatus::Staged) => {
            actions.can_commit = true;
            actions.can_cancel = true;
            actions.stage_step_index = 1;
        }
        Some(v1::ImportStatus::Committed) => {
            actions.stage_step_index = 2;
            for item in items {
                let Some(copy_ref) = item.copy_ref.as_ref().filter(|r| removable_copy(r)) else {
                    continue;
                };
                if !actions.removable_copies.contains(copy_ref) {
                    actions.removable_copies.push(copy_ref.clone());
                }
            }
            actions.can_remove = !actions.removable_copies.is_empty();
        }
        Some(v1::ImportStatus::Cancelled | v1::ImportStatus::Removed) | None => {}
    }
    actions
}

pub fn step_pill_active(active_step_index: usize, pill_index: usize) -> bool {
    match pill_index {
        0 => active_step_index == 0 || active_step_index == 1,
        1 => active_step_index == 2,
        2 => active_step_index == 3,
        _ => false,
    }
}

pub fn resolve_selected_manifest_id(
    preferred: Option<&str>,
    manifests: &[&v1::ImportManifest],
) -> Option<String> {
    if let Some(id) = preferred
        && manifests
            .iter()
            .any(|m| m.r#ref.as_ref().is_some_and(|r| r.id == id))
    {
        return Some(id.to_owned());
    }
    manifests
        .first()
        .and_then(|m| m.r#ref.as_ref())
        .map(|r| r.id.clone())
}

pub fn build_import_source_ref(
    kind: ImportSourceKind,
    path: &str,
    environment_id: &str,
) -> Result<v1::Ref, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Source path is required".to_owned());
    }
    if trimmed.split('/').any(|segment| segment == "..") {
        return Err("Source path must not contain `..` traversal segments".to_owned());
    }
    Ok(v1::Ref {
        kind: kind.as_ref_kind().to_owned(),
        id: trimmed.to_owned(),
        revision: 0,
        environment_id: environment_id.to_owned(),
    })
}

pub fn import_status_presentation(status: Option<i32>) -> (&'static str, Token, Token) {
    match status.and_then(|raw| v1::ImportStatus::try_from(raw).ok()) {
        Some(v1::ImportStatus::Previewed) => ("Previewed", theme::STATUS_BLUE, theme::ACCENT),
        Some(v1::ImportStatus::Staged) => {
            ("Staged", theme::STATUS_WARN, AgentState::NeedsYou.color())
        }
        Some(v1::ImportStatus::Committed) => (
            "Committed",
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
        ),
        Some(v1::ImportStatus::Cancelled) => ("Cancelled", theme::RAISED, theme::MUTED),
        Some(v1::ImportStatus::Removed) => {
            ("Removed", theme::STATUS_RED, AgentState::Failed.color())
        }
        None => ("Unknown", theme::RAISED, theme::MUTED),
    }
}

pub fn import_item_disposition_label(disposition: Option<i32>) -> (&'static str, Token, Token) {
    match disposition.and_then(|raw| v1::ImportItemDisposition::try_from(raw).ok()) {
        Some(v1::ImportItemDisposition::New) => ("New", theme::STATUS_BLUE, theme::ACCENT),
        Some(v1::ImportItemDisposition::Duplicate) => (
            "Duplicate",
            theme::STATUS_WARN,
            AgentState::NeedsYou.color(),
        ),
        Some(v1::ImportItemDisposition::Skipped) => ("Skipped", theme::RAISED, theme::MUTED),
        Some(v1::ImportItemDisposition::Imported) => (
            "Imported",
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
        ),
        None => ("Pending", theme::RAISED, theme::MUTED),
    }
}

struct ImportWizardUiState {
    source_kind: ImportSourceKind,
    duplicate_policy: v1::DuplicatePolicy,
    selected_manifest_id: Option<String>,
}

impl Default for ImportWizardUiState {
    fn default() -> Self {
        Self {
            source_kind: ImportSourceKind::Repo,
            duplicate_policy: v1::DuplicatePolicy::Skip,
            selected_manifest_id: None,
        }
    }
}

fn ui_state() -> &'static Mutex<ImportWizardUiState> {
    static STATE: OnceLock<Mutex<ImportWizardUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(ImportWizardUiState::default()))
}

fn subscribed_inputs() -> &'static Mutex<HashSet<EntityId>> {
    static IDS: OnceLock<Mutex<HashSet<EntityId>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn source_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let input = input_for(
        SOURCE_INPUT_KEY,
        TextInputConfig::single_line("/path/to/repo or session.jsonl"),
        cx,
    );
    let id = input.entity_id();
    if subscribed_inputs().lock().insert(id) {
        cx.subscribe(&input, |_session, _entity, event, cx| {
            if matches!(event, TextInputEvent::Change(_) | TextInputEvent::Submit) {
                cx.notify();
            }
        })
        .detach();
    }
    input
}

fn badge_chip(label: impl Into<SharedString>, bg: Token, fg: Token, bump: f32) -> Div {
    div()
        .flex_none()
        .px(px(6.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(bg)
        .font_family(theme::FONT_MONO)
        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
        .text_color(fg)
        .child(label.into())
}

fn policy_label(policy: v1::DuplicatePolicy) -> &'static str {
    match policy {
        v1::DuplicatePolicy::Skip => "Skip",
        v1::DuplicatePolicy::Replace => "Replace",
        v1::DuplicatePolicy::KeepBoth => "Keep both",
    }
}

fn action_banner(text: String, ok: bool, bump: f32) -> Div {
    let (bg, fg, icon) = if ok {
        (
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
            "circle-check",
        )
    } else {
        (theme::STATUS_RED, AgentState::Failed.color(), "circle-x")
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(fg)
        .child(components::icon(icon, 12.0, fg))
        .child(components::text(theme::size::CHROME_SMALL + bump, fg, text))
}

/// Fills the panel with the live import pipeline: preview -> stage -> commit plus cancel/remove reverse states.
pub fn render_import_wizard(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let manifests = session.import_manifests();
    let manifest_count = manifests.len();
    let item_count = session.snapshot.import_items.len();
    let input = source_input(cx);
    let (source_kind, duplicate_policy, selected_id) = {
        let st = ui_state().lock();
        (
            st.source_kind,
            st.duplicate_policy,
            st.selected_manifest_id.clone(),
        )
    };
    let selected_id = resolve_selected_manifest_id(selected_id.as_deref(), &manifests);
    let selected_manifest = selected_id
        .as_deref()
        .and_then(|id| session.import_manifest(id));
    let active_step_index = selected_manifest
        .map(|manifest| {
            let manifest_id = manifest
                .r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .unwrap_or_default();
            let items = session.import_items(manifest_id);
            available_import_actions(manifest, &items).stage_step_index + 1
        })
        .unwrap_or(0);
    let selected_status = selected_manifest
        .and_then(|manifest| manifest.status)
        .and_then(|raw| v1::ImportStatus::try_from(raw).ok());
    let cancel_active = selected_status == Some(v1::ImportStatus::Cancelled);
    let remove_active = selected_status == Some(v1::ImportStatus::Removed);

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
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, "Import")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    format!("{manifest_count} manifests · {item_count} items"),
                )),
        )
        .child(
            components::secondary_button("import-wizard-refresh", "Refresh").on_click(cx.listener(
                |session, _: &ClickEvent, _, cx| {
                    session.refresh_imports(cx);
                },
            )),
        );

    let step_chips = ["1. Preview", "2. Stage", "3. Commit"]
        .into_iter()
        .enumerate()
        .map(|(idx, label)| (label, step_pill_active(active_step_index, idx)));
    let steps = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.0))
        .children(step_chips.map(|(label, active)| components::pill_chip(label, active)))
        .child(badge_chip(
            "Reverse: Cancel",
            if cancel_active {
                theme::STATUS_WARN
            } else {
                theme::RAISED
            },
            if cancel_active {
                AgentState::NeedsYou.color()
            } else {
                theme::MUTED
            },
            bump,
        ))
        .child(badge_chip(
            "Reverse: Remove",
            if remove_active {
                theme::STATUS_RED
            } else {
                theme::RAISED
            },
            if remove_active {
                AgentState::Failed.color()
            } else {
                theme::MUTED
            },
            bump,
        ));

    let kind_chips = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .children(
            [ImportSourceKind::Repo, ImportSourceKind::Session]
                .into_iter()
                .map(|kind| {
                    components::pill_chip(kind.label(), source_kind == kind)
                        .id(SharedString::from(format!(
                            "import-kind-{}",
                            kind.as_ref_kind()
                        )))
                        .cursor_pointer()
                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                            ui_state().lock().source_kind = kind;
                            cx.notify();
                        }))
                }),
        );

    let preview_form = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(components::section_label("PREVIEW SOURCE"))
        .child(kind_chips)
        .child(
            div()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(theme::BG)
                .border_1()
                .border_color(theme::INPUT_EDGE)
                .child(input.clone()),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::TERTIARY,
                    "Previewed sources are never committed until you stage and commit them.",
                ))
                .child(
                    components::primary_button("import-wizard-preview", "Preview import").on_click(
                        cx.listener(move |session, _: &ClickEvent, _, cx| {
                            let kind = ui_state().lock().source_kind;
                            let raw = source_input(cx).read(cx).text().to_owned();
                            let env_id = session.snapshot.environment_id.clone();
                            match build_import_source_ref(kind, &raw, &env_id) {
                                Ok(source_ref) => {
                                    session.last_error = None;
                                    session.preview_import(source_ref, cx);
                                }
                                Err(message) => {
                                    session.last_error = Some(message);
                                    cx.notify();
                                }
                            }
                        }),
                    ),
                ),
        );

    let mut manifest_rows = div().flex().flex_col().gap(px(6.0));
    if manifests.is_empty() {
        manifest_rows = manifest_rows.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "No import manifests yet. Preview a local repository or session transcript to begin.",
        ));
    }
    for manifest in manifests {
        let Some(manifest_ref) = manifest.r#ref.clone() else {
            continue;
        };
        let id = manifest_ref.id.clone();
        let status = manifest.status;
        let (status_label, status_bg, status_fg) = import_status_presentation(status);
        let source_path = manifest
            .source_ref
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_default();
        let active = selected_id.as_deref() == Some(id.as_str());
        let row = div()
            .id(SharedString::from(format!("import-manifest-{id}")))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(if active { theme::RAISED } else { theme::PANEL })
            .border_1()
            .border_color(if active {
                theme::PRIMARY
            } else {
                theme::CARD_EDGE
            })
            .cursor_pointer()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(badge_chip(status_label, status_bg, status_fg, bump))
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::INK,
                                id.clone(),
                            ))
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::TERTIARY,
                                format!("rev {}", manifest_ref.revision),
                            )),
                    )
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::MUTED,
                        format!(
                            "{} items · {} duplicates",
                            manifest.item_count, manifest.duplicate_count
                        ),
                    )),
            )
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::ACCENT,
                source_path,
            ))
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                {
                    let mut st = ui_state().lock();
                    st.selected_manifest_id = Some(id.clone());
                    st.duplicate_policy = v1::DuplicatePolicy::Skip;
                }
                if session.import_items(&id).is_empty() {
                    session.refresh_import_items(manifest_ref.clone(), cx);
                }
                cx.notify();
            }));
        manifest_rows = manifest_rows.child(row);
    }

    let detail: AnyElement = match selected_manifest {
        None => div()
            .p(px(12.0))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                "Select a manifest to inspect its items and available actions.",
            ))
            .into_any_element(),
        Some(manifest) => {
            let manifest_id = manifest
                .r#ref
                .as_ref()
                .map(|r| r.id.clone())
                .unwrap_or_default();
            let manifest_ref = manifest.r#ref.clone().unwrap_or_default();
            let items = session.import_items(&manifest_id);
            let actions = available_import_actions(manifest, &items);
            let (status_label, status_bg, status_fg) = import_status_presentation(manifest.status);
            let terminal = matches!(
                manifest
                    .status
                    .and_then(|raw| v1::ImportStatus::try_from(raw).ok()),
                Some(v1::ImportStatus::Cancelled | v1::ImportStatus::Removed)
            );
            let source_ref = manifest.source_ref.clone().unwrap_or_default();
            let source_kind = [ImportSourceKind::Repo, ImportSourceKind::Session]
                .into_iter()
                .find(|k| k.as_ref_kind() == source_ref.kind);

            let policy_row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::section_label("DUPLICATE POLICY"))
                .children(
                    [
                        v1::DuplicatePolicy::Skip,
                        v1::DuplicatePolicy::Replace,
                        v1::DuplicatePolicy::KeepBoth,
                    ]
                    .into_iter()
                    .map(|policy| {
                        components::pill_chip(policy_label(policy), duplicate_policy == policy)
                            .id(SharedString::from(format!(
                                "import-policy-{}",
                                policy as i32
                            )))
                            .cursor_pointer()
                            .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                                ui_state().lock().duplicate_policy = policy;
                                cx.notify();
                            }))
                    }),
                );

            let mut items_col = div().flex().flex_col().gap(px(4.0));
            if items.is_empty() {
                items_col = items_col.child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "Items not hydrated yet — select the manifest to load them.",
                ));
            }
            for item in &items {
                let (disposition_label, disposition_bg, disposition_fg) =
                    import_item_disposition_label(item.disposition);
                let copy_tag = item
                    .copy_ref
                    .as_ref()
                    .map(|r| format!(" → {}:{}", r.kind, r.id))
                    .unwrap_or_default();
                items_col = items_col.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::INK,
                            format!("{}{}", item.source_path, copy_tag),
                        ))
                        .child(badge_chip(
                            disposition_label,
                            disposition_bg,
                            disposition_fg,
                            bump,
                        )),
                );
            }

            let mut actions_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0));
            let mut has_actions = false;
            if actions.can_stage {
                has_actions = true;
                let stage_ref = manifest_ref.clone();
                let cancel_ref = manifest_ref.clone();
                actions_row = actions_row
                    .child(
                        components::primary_button("import-wizard-stage", "Stage import").on_click(
                            cx.listener(move |session, _: &ClickEvent, _, cx| {
                                let policy = ui_state().lock().duplicate_policy;
                                session.stage_import(stage_ref.clone(), policy, cx);
                            }),
                        ),
                    )
                    .child(
                        components::danger_button(
                            "import-wizard-cancel-previewed",
                            "Cancel import",
                        )
                        .on_click(cx.listener(
                            move |session, _: &ClickEvent, _, cx| {
                                session.cancel_import(cancel_ref.clone(), cx);
                            },
                        )),
                    );
            }
            if actions.can_commit {
                has_actions = true;
                let commit_ref = manifest_ref.clone();
                let cancel_ref = manifest_ref.clone();
                actions_row = actions_row
                    .child(
                        components::primary_button("import-wizard-commit", "Commit import")
                            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                                session.commit_import(commit_ref.clone(), cx);
                            })),
                    )
                    .child(
                        components::danger_button(
                            "import-wizard-cancel-staged",
                            "Cancel staged import",
                        )
                        .on_click(cx.listener(
                            move |session, _: &ClickEvent, _, cx| {
                                session.cancel_import(cancel_ref.clone(), cx);
                            },
                        )),
                    );
            }
            if actions.can_remove {
                has_actions = true;
                let revision = manifest_ref.revision;
                for (idx, copy) in actions.removable_copies.iter().enumerate() {
                    let copy_ref = copy.clone();
                    let label = format!("Remove imported {}", copy_ref.kind);
                    actions_row = actions_row.child(
                        components::danger_button(
                            SharedString::from(format!(
                                "import-wizard-remove-{}-{idx}",
                                copy_ref.id
                            )),
                            label,
                        )
                        .on_click(cx.listener(
                            move |session, _: &ClickEvent, _, cx| {
                                session.remove_import(copy_ref.clone(), revision, cx);
                            },
                        )),
                    );
                }
            }

            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::RAISED)
                .border_1()
                .border_color(theme::CARD_EDGE)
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
                                .gap(px(6.0))
                                .child(badge_chip(status_label, status_bg, status_fg, bump))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::ACCENT,
                                    source_ref.id.clone(),
                                )),
                        )
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            source_kind.map_or(source_ref.kind.clone(), |k| k.label().to_owned()),
                        )),
                )
                .when(actions.can_stage, |detail| detail.child(policy_row))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(components::section_label(format!("ITEMS ({})", items.len())))
                        .child(items_col),
                )
                .when(terminal, |detail| {
                    let status_word = if manifest.status
                        == Some(v1::ImportStatus::Removed as i32)
                    {
                        "removed"
                    } else {
                        "cancelled"
                    };
                    detail
                        .child(action_banner(
                            format!(
                                "Import {status_word}. Nothing else is pending for this manifest — re-preview the source to start over."
                            ),
                            true,
                            bump,
                        ))
                        .child(
                            components::secondary_button(
                                "import-wizard-repreview",
                                "Re-preview source",
                            )
                            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                                let kind = [ImportSourceKind::Repo, ImportSourceKind::Session]
                                    .into_iter()
                                    .find(|k| k.as_ref_kind() == source_ref.kind)
                                    .unwrap_or(ImportSourceKind::Repo);
                                let env_id = session.snapshot.environment_id.clone();
                                if let Ok(next_ref) =
                                    build_import_source_ref(kind, &source_ref.id, &env_id)
                                {
                                    session.preview_import(next_ref, cx);
                                }
                            })),
                        )
                })
                .when(has_actions, |detail| detail.child(actions_row))
                .into_any_element()
        }
    };

    let error_banner: AnyElement = match session.last_error.as_ref() {
        Some(message) => action_banner(message.clone(), false, bump).into_any_element(),
        None => div().into_any_element(),
    };

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(toolbar)
        .child(
            div()
                .id("import-wizard-scroll")
                .flex()
                .flex_col()
                .gap(px(10.0))
                .p(px(12.0))
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .child(steps)
                .child(error_banner)
                .child(preview_form)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(components::section_label(format!(
                            "MANIFESTS ({manifest_count})"
                        )))
                        .child(manifest_rows),
                )
                .child(components::section_label("DETAIL"))
                .child(detail),
        )
        .into_any_element()
}
