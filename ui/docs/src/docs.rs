//! Docs: a project's own docs and its pull request guides, as a list beside a reading pane.

mod data;
mod forge_repo;
mod guides;
mod list;
mod markdown;
mod model;
mod reader;
#[cfg(test)]
mod tests;
mod verify;

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder as _,
    px,
};

use crate::v1;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme::{self, radius, size};
use akort_ui_session::session::{DesktopSession, GuideLoad};

pub use akort_ui_session::project_index::active_docs_project_id;
use data::*;
pub use model::{
    DocSubsystemEntry, DocsServiceStatus, DocsViewModel, PrGuideSummaryRow, build_docs_view_model,
    doc_kind_label, docs_initialize_disabled_reason, stale_reaudit_targets,
};
use model::{build_docs_view_model_from_snapshot, starter_overview_markdown, verification_commit};

const DOCS_SEARCH_INPUT_KEY: &str = "docs-search-query";
const DOCS_REPO_ROOT_INPUT_KEY: &str = "docs-project-repo-root";
const LIST_W: f32 = 340.0;
const READING_W: f32 = 736.0;
const PAD: f32 = 24.0;
const SETUP_LIST_H: f32 = 380.0;

type Cx<'a> = Context<'a, DesktopSession>;

/// One frame's resolved Docs state, shared by the list and the reading pane.
struct Page<'a> {
    model: &'a DocsViewModel,
    index: DocsLoadState<Vec<v1::DocMeta>>,
    cache: Option<ProjectDocsCache>,
    project_id: Option<String>,
    project_name: String,
    query: String,
    filter_stale: bool,
    find_by_path: bool,
    guide: Option<String>,
}

fn row(gap: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(gap))
}

fn col(gap: f32) -> Div {
    div().flex().flex_col().min_w_0().gap(px(gap))
}

fn stale_pill() -> Div {
    components::state_pill("Needs update", Tone::Warn.fg(), Tone::Warn.fill())
}

fn problem(message: String, bump: f32) -> Div {
    row(8.0)
        .items_start()
        .p(px(12.0))
        .rounded(px(radius::INPUT))
        .bg(theme::STATUS_RED)
        .child(components::icon("circle-x", 14.0, theme::DANGER))
        .child(
            components::text(size::CHROME + bump, theme::DANGER, message)
                .flex_1()
                .min_w_0(),
        )
}

/// The folder part of a doc path in words, e.g. `domain / core`.
fn doc_place(rel_path: &str) -> String {
    rel_path
        .trim_start_matches(".akort/docs/")
        .trim_end_matches(".md")
        .replace('/', " / ")
}

fn reading_pane(id: &'static str, content: Div) -> AnyElement {
    div()
        .id(id)
        .size_full()
        .min_h_0()
        .overflow_y_scroll()
        .child(
            components::page_column(READING_W + 2.0 * PAD)
                .p(px(PAD))
                .child(content),
        )
        .into_any_element()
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
    let project_id = active_docs_project_id(session);
    let (filter_stale, find_by_path, query, guide, repo_form_open) = {
        let st = docs_ui_state().lock();
        (
            st.filter_stale,
            st.find_by_path,
            st.search_input.clone(),
            st.selected_guide.clone(),
            st.repo_form_open,
        )
    };
    if docs_override.is_none()
        && let Some(pid) = project_id.as_deref()
    {
        fetch_docs_index(session, pid, false, cx);
        if filter_stale {
            fetch_docs_stale(session, pid, false, cx);
        }
    }
    let cache = project_id.as_deref().and_then(|pid| {
        let key = cache_key(session, pid);
        docs_ui_state().lock().caches.get(&key).cloned()
    });
    let index = match (docs_override, &cache) {
        (Some(docs), _) => DocsLoadState::Ready(docs.to_vec()),
        (None, None) => DocsLoadState::Idle,
        (None, Some(cache)) if filter_stale && cache.stale_state != DocsLoadState::Idle => {
            cache.stale_state.clone()
        }
        (None, Some(cache)) => cache.index_state.clone(),
    };
    let model = match &index {
        DocsLoadState::Ready(rows) => {
            build_docs_view_model_from_snapshot(&session.snapshot, Some(rows))
        }
        _ => build_docs_view_model(session, docs_override),
    };
    let has_docs = match docs_override {
        Some(docs) => !docs.is_empty(),
        None => cache.as_ref().is_some_and(
            |c| matches!(&c.index_state, DocsLoadState::Ready(rows) if !rows.is_empty()),
        ),
    };
    let project_name = project_id
        .as_ref()
        .map(|pid| {
            let (_, names) = akort_ui_session::schedule_form::project_catalog(session);
            names.get(pid).cloned().unwrap_or_else(|| pid.clone())
        })
        .unwrap_or_default();
    let page = Page {
        guide: guide.filter(|id| model.pr_guides.iter().any(|g| g.pr_id == *id)),
        model: &model,
        index,
        cache,
        project_id,
        project_name,
        query,
        filter_stale,
        find_by_path,
    };

    let open = render_open(session, &page, bump, cx);
    let master = layout.management_list.is_some();
    let single_open = !master && open.is_some();
    let toolbar = render_toolbar(&page, has_docs, single_open, cx);
    let mut root = col(0.0)
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(toolbar);
    if repo_form_open && page.project_id.is_some() {
        root = root.child(render_repo_form(bump, cx));
    }
    let detail = |cx: &mut Cx| render_closed(&page, has_docs, cx);
    let body = if master {
        let pane = open.unwrap_or_else(|| detail(cx));
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                col(0.0)
                    .flex_none()
                    .w(px(LIST_W))
                    .h_full()
                    .border_r_1()
                    .border_color(theme::HAIRLINE)
                    .child(list::render_list(&page, bump, cx)),
            )
            .child(div().flex_1().min_w_0().h_full().child(pane))
    } else if let Some(pane) = open {
        col(0.0).flex_1().min_h_0().w_full().child(pane)
    } else {
        let list = list::render_list(&page, bump, cx);
        let body = col(0.0).flex_1().min_h_0().w_full();
        if has_docs {
            body.child(list)
        } else {
            body.child(col(0.0).flex_shrink(1.0).h(px(SETUP_LIST_H)).child(list))
                .child(div().flex_1().min_h_0().child(detail(cx)))
        }
    };
    root = root.child(body);
    if let Some(notice) = session.status_notice.as_ref() {
        root = root.child(
            row(8.0)
                .flex_none()
                .px(px(16.0))
                .py(px(8.0))
                .border_t_1()
                .border_color(theme::HAIRLINE)
                .child(components::icon("info", 14.0, Tone::Info.fg()))
                .child(components::text(
                    size::CHROME_SMALL + bump,
                    theme::BODY,
                    notice.clone(),
                )),
        );
    }
    root.into_any_element()
}

fn render_open(
    session: &DesktopSession,
    page: &Page<'_>,
    bump: f32,
    cx: &mut Cx,
) -> Option<AnyElement> {
    if let Some(id) = page.guide.as_deref() {
        let guide = page.model.pr_guides.iter().find(|g| g.pr_id == id)?;
        return Some(guides::render_guide(session, guide, bump, cx));
    }
    reader::render_reader(session, page, bump, cx)
}

/// The reading pane when nothing is open, with at most one next step.
fn render_closed(page: &Page<'_>, has_docs: bool, cx: &mut Cx) -> AnyElement {
    let Some(pid) = page.project_id.clone() else {
        return components::empty_state(
            "file-text",
            "Open a project first",
            "Docs belong to a project. Add one or open a thread to see its docs.",
        )
        .into_any_element();
    };
    let action = |button: Stateful<Div>| div().pt(px(8.0)).child(button);
    match &page.index {
        DocsLoadState::Error(reason) => {
            components::empty_state("circle-x", "Docs could not be loaded", reason.clone())
                .child(action(
                    components::secondary_button("docs-retry", "Try again").on_click(cx.listener(
                        move |session, _: &ClickEvent, _, cx| {
                            fetch_docs_index(session, &pid, true, cx);
                            if docs_ui_state().lock().filter_stale {
                                fetch_docs_stale(session, &pid, true, cx);
                            }
                        },
                    )),
                ))
                .into_any_element()
        }
        DocsLoadState::Idle | DocsLoadState::Loading => components::empty_state(
            "file-text",
            "Loading docs",
            "They appear here as soon as this computer answers.",
        )
        .into_any_element(),
        DocsLoadState::Ready(_) if !has_docs => components::empty_state(
            "file-text",
            "This project has no docs yet",
            "Docs tell agents how the code fits together. Start with a short overview.",
        )
        .child(action(
            components::primary_button("docs-initialize", "Create overview").on_click(cx.listener(
                move |session, _: &ClickEvent, _, cx| {
                    let body = starter_overview_markdown(&pid);
                    session.docs_upsert(&pid, "overview.md", body, 0, cx);
                    bump_project_refresh_epoch(session, &pid);
                    fetch_docs_index(session, &pid, true, cx);
                },
            )),
        ))
        .into_any_element(),
        DocsLoadState::Ready(_) => components::empty_state(
            "file-text",
            "Nothing open",
            "Pick a doc or a pull request guide from the list.",
        )
        .into_any_element(),
    }
}

fn render_toolbar(page: &Page<'_>, has_docs: bool, single_open: bool, cx: &mut Cx) -> Div {
    let mut bar = row(12.0)
        .flex_none()
        .justify_between()
        .h(px(48.0))
        .px(px(16.0))
        .border_b_1()
        .border_color(theme::HAIRLINE);
    if single_open {
        let pid = page.project_id.clone();
        return bar.child(
            components::ghost_button("docs-reader-close", "All docs").on_click(cx.listener(
                move |session, _: &ClickEvent, _, cx| {
                    docs_ui_state().lock().selected_guide = None;
                    if let Some(pid) = pid.as_deref() {
                        close_reader(session, pid);
                    }
                    cx.notify();
                },
            )),
        );
    }
    let model = page.model;
    let stale = model.stale_subsystem_count + model.stale_pr_guide_count;
    let stale_pid = page.project_id.clone();
    bar = bar.child(components::segmented([
        components::segment("docs-filter-all", "All", !page.filter_stale).on_click(cx.listener(
            |_, _: &ClickEvent, _, cx| {
                docs_ui_state().lock().filter_stale = false;
                cx.notify();
            },
        )),
        components::segment("docs-filter-stale", "Needs update", page.filter_stale)
            .when(stale > 0, |el| {
                el.child(components::count_pill(stale, Tone::Warn).h(px(16.0)))
            })
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                docs_ui_state().lock().filter_stale = true;
                if let Some(pid) = stale_pid.as_deref() {
                    fetch_docs_stale(session, pid, false, cx);
                }
                cx.notify();
            })),
    ]));

    let mut actions = row(4.0).flex_none();
    let targets = stale_reaudit_targets(model);
    if !targets.is_empty() {
        actions = actions.child(
            components::ghost_button("docs-reaudit", "Update old guides")
                .tooltip(components::text_tooltip(
                    "Rewrite every pull request guide that is behind its latest commit",
                ))
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    for (pr_id, head_sha) in &targets {
                        session.generate_pr_guide(pr_id, head_sha, cx);
                    }
                })),
        );
    }
    if let Some(pid) = page.project_id.clone() {
        actions = actions.child(
            components::ghost_button("docs-repo-toggle", "Repository folder")
                .tooltip(components::text_tooltip(
                    "Choose the folder this project's docs live in",
                ))
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    let mut st = docs_ui_state().lock();
                    st.repo_form_open = !st.repo_form_open;
                    cx.notify();
                })),
        );
        if has_docs {
            actions = actions.child(
                components::ghost_button("docs-initialize", "Rescan docs")
                    .tooltip(components::text_tooltip(
                        "Read every doc file again and rebuild the list",
                    ))
                    .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                        session.docs_rebuild_index(&pid, cx);
                        bump_project_refresh_epoch(session, &pid);
                        fetch_docs_index(session, &pid, true, cx);
                    })),
            );
        }
    }
    let pr_ids: Vec<String> = model.pr_guides.iter().map(|g| g.pr_id.clone()).collect();
    if page.project_id.is_some() || !pr_ids.is_empty() {
        let pid = page.project_id.clone();
        actions = actions.child(
            components::icon_button("docs-refresh", "rotate-cw", false)
                .tooltip(components::text_tooltip("Refresh"))
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    if let Some(pid) = pid.as_deref() {
                        fetch_docs_index(session, pid, true, cx);
                        fetch_docs_stale(session, pid, true, cx);
                    }
                    for pr_id in &pr_ids {
                        session.refresh_pr_guide(pr_id, cx);
                    }
                })),
        );
    }
    bar.child(actions)
}

fn connect_repo(session: &mut DesktopSession, root: &str, cx: &mut Cx) {
    let root = root.trim();
    let Some(pid) = active_docs_project_id(session).filter(|_| !root.is_empty()) else {
        return;
    };
    session.set_project_repo(&pid, root, cx);
    bump_project_refresh_epoch(session, &pid);
    fetch_docs_index(session, &pid, true, cx);
}

fn render_repo_form(bump: f32, cx: &mut Cx) -> Div {
    let input = bound_docs_input(
        DOCS_REPO_ROOT_INPUT_KEY,
        "/path/to/repository",
        cx,
        |st, next| st.repo_root_input = next,
        connect_repo,
    );
    let root = docs_ui_state().lock().repo_root_input.trim().to_owned();
    let connect = if root.is_empty() {
        components::disabled_cta("docs-bind-repo-disabled", "Connect", "Enter a folder path")
    } else {
        components::secondary_button("docs-bind-repo", "Connect").on_click(
            cx.listener(move |session, _: &ClickEvent, _, cx| connect_repo(session, &root, cx)),
        )
    };
    row(12.0)
        .flex_none()
        .px(px(16.0))
        .py(px(10.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(components::text(size::CHROME + bump, theme::BODY, "Repository folder").flex_none())
        .child(
            components::input_shell()
                .flex_1()
                .max_w(px(560.0))
                .child(div().flex_1().min_w_0().child(input)),
        )
        .child(connect.flex_none())
}
