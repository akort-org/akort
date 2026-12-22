//! The left column: one search box, then docs and pull request guides.

use super::*;

fn list_row(id: SharedString, selected: bool) -> Stateful<Div> {
    let row = col(2.0)
        .id(id)
        .flex_none()
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(radius::BTN))
        .cursor_pointer();
    if selected {
        row.bg(theme::TINT)
    } else {
        row.hover(|s| s.bg(theme::RAISED))
    }
}

fn row_title(label: String, icon: &'static str, bump: f32) -> Div {
    row(8.0)
        .child(components::icon(icon, 14.0, theme::MUTED))
        .child(
            components::title(size::NODE_TITLE + bump, label)
                .flex_1()
                .min_w_0()
                .truncate(),
        )
}

fn row_meta(meta: impl Into<SharedString>, bump: f32) -> Div {
    components::text(size::CHROME_SMALL + bump, theme::MUTED, meta)
        .pl(px(22.0))
        .truncate()
}

fn note(message: impl Into<SharedString>, bump: f32) -> Div {
    components::text(size::CHROME + bump, theme::MUTED, message)
        .px(px(12.0))
        .py(px(8.0))
}

fn group(label: String) -> Div {
    components::section_label(label)
        .px(px(12.0))
        .pt(px(12.0))
        .pb(px(4.0))
}

fn matches(query: &str, fields: &[&str]) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty() || fields.iter().any(|f| f.to_lowercase().contains(&query))
}

fn doc_row(
    id: SharedString,
    entry: &DocSubsystemEntry,
    project_id: &str,
    selected: bool,
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let (pid, doc_id) = (project_id.to_owned(), entry.id.clone());
    let mut heading = row_title(entry.title.clone(), "file-text", bump);
    if entry.stale {
        heading = heading.child(stale_pill());
    }
    let kind = doc_kind_label(entry.kind);
    let meta = if entry.summary.is_empty() {
        kind.to_owned()
    } else {
        format!("{kind} · {}", entry.summary)
    };
    list_row(id, selected)
        .child(heading)
        .child(row_meta(meta, bump))
        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
            run_docs_read(session, &pid, &doc_id, false, None, cx);
        }))
        .into_any_element()
}

fn search_results(
    cache: &ProjectDocsCache,
    project_id: &str,
    bump: f32,
    cx: &mut Cx,
) -> Vec<AnyElement> {
    let mut out = Vec::new();
    match &cache.search_state {
        DocsLoadState::Idle => {}
        DocsLoadState::Loading => out.push(note("Searching…", bump).into_any_element()),
        DocsLoadState::Error(err) => {
            out.push(problem(format!("Search failed: {err}"), bump).into_any_element())
        }
        DocsLoadState::Ready(hits) => {
            out.push(group(format!("RESULTS · {}", hits.len())).into_any_element());
            if hits.is_empty() {
                let message = format!("Nothing matches “{}”.", cache.search_query);
                out.push(note(message, bump).into_any_element());
            }
            for (ix, hit) in hits.iter().enumerate() {
                let (pid, doc_id) = (project_id.to_owned(), hit.doc_id.clone());
                let section = (!hit.section_slug.is_empty()).then(|| hit.section_slug.clone());
                let place = doc_place(&hit.rel_path);
                let excerpt = markdown::excerpt(&hit.snippet);
                out.push(
                    list_row(SharedString::from(format!("docs-hit-open-{ix}")), false)
                        .child(row_title(hit.heading.clone(), "search", bump))
                        .child(row_meta(place, bump))
                        .when(!excerpt.is_empty(), |el| {
                            el.child(
                                components::text(size::CHROME_SMALL + bump, theme::BODY, excerpt)
                                    .pl(px(22.0))
                                    .line_clamp(2),
                            )
                        })
                        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                            run_docs_read(session, &pid, &doc_id, false, section.clone(), cx);
                        }))
                        .into_any_element(),
                );
            }
        }
    }
    match &cache.files_state {
        DocsLoadState::Idle => {}
        DocsLoadState::Loading => {
            out.push(note("Finding docs for these files…", bump).into_any_element())
        }
        DocsLoadState::Error(err) => {
            out.push(problem(format!("Lookup failed: {err}"), bump).into_any_element())
        }
        DocsLoadState::Ready(docs) => {
            out.push(group(format!("DOCS FOR THESE FILES · {}", docs.len())).into_any_element());
            if docs.is_empty() {
                out.push(note("No doc covers these files.", bump).into_any_element());
            }
            for (ix, meta) in docs.iter().enumerate() {
                out.push(doc_row(
                    SharedString::from(format!("docs-file-match-open-{ix}")),
                    &DocSubsystemEntry::from(meta),
                    project_id,
                    false,
                    bump,
                    cx,
                ));
            }
        }
    }
    out
}

fn doc_rows(page: &Page<'_>, bump: f32, cx: &mut Cx) -> Vec<AnyElement> {
    let mut out = Vec::new();
    let Some(project_id) = page.project_id.as_deref() else {
        return out;
    };
    let docs: Vec<_> = page
        .model
        .subsystems
        .iter()
        .filter(|entry| entry.stale || !page.filter_stale)
        .filter(|entry| {
            matches(
                &page.query,
                &[&entry.title, &entry.summary, &entry.rel_path],
            )
        })
        .collect();
    if docs.is_empty() {
        out.push(group("DOCS".to_owned()).into_any_element());
    } else {
        out.push(group(format!("DOCS · {}", docs.len())).into_any_element());
        let selected = page
            .cache
            .as_ref()
            .filter(|_| page.guide.is_none())
            .and_then(|cache| cache.read_doc_id.as_deref());
        for entry in docs {
            out.push(doc_row(
                SharedString::from(format!("docs-read-{}", entry.id)),
                entry,
                project_id,
                selected == Some(entry.id.as_str()),
                bump,
                cx,
            ));
        }
        return out;
    }
    let message = match &page.index {
        DocsLoadState::Idle | DocsLoadState::Loading => "Loading docs…",
        DocsLoadState::Error(_) => "Docs could not be loaded.",
        DocsLoadState::Ready(_) if !page.query.trim().is_empty() => {
            if page.find_by_path {
                "Press Enter to find the docs that cover this file."
            } else {
                "No title matches. Press Enter to search inside docs."
            }
        }
        DocsLoadState::Ready(_) if page.filter_stale => "Every doc is up to date.",
        DocsLoadState::Ready(_) => "No docs yet.",
    };
    out.push(note(message, bump).into_any_element());
    out
}

fn guide_rows(page: &Page<'_>, bump: f32, cx: &mut Cx) -> Vec<AnyElement> {
    let guides: Vec<_> = page
        .model
        .pr_guides
        .iter()
        .filter(|guide| guide.stale || !page.filter_stale)
        .filter(|guide| matches(&page.query, &[&guide.pr_label]))
        .collect();
    if guides.is_empty() {
        return Vec::new();
    }
    let mut out = vec![group(format!("PULL REQUEST GUIDES · {}", guides.len())).into_any_element()];
    for guide in guides {
        let mut heading = row_title(guide.pr_label.clone(), "git-pull-request", bump);
        if guide.stale {
            heading = heading.child(stale_pill());
        }
        let selected = page.guide.as_deref() == Some(guide.pr_id.as_str());
        let pr_id = guide.pr_id.clone();
        out.push(
            list_row(
                SharedString::from(format!("docs-pr-guide-{}", guide.pr_id)),
                selected,
            )
            .child(heading)
            .when(guide.entry_count > 0, |el| {
                el.child(row_meta(guides::step_count(guide.entry_count), bump))
            })
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                docs_ui_state().lock().selected_guide = Some(pr_id.clone());
                session.refresh_pr_guide(&pr_id, cx);
                cx.notify();
            }))
            .into_any_element(),
        );
    }
    out
}

pub(super) fn render_list(page: &Page<'_>, bump: f32, cx: &mut Cx) -> Div {
    let input = bound_docs_input(
        DOCS_SEARCH_INPUT_KEY,
        "Search docs",
        cx,
        DocsUiState::edit_search,
        submit_search,
    );
    let search = components::input_shell()
        .flex_none()
        .mx(px(16.0))
        .mt(px(16.0))
        .mb(px(4.0))
        .child(components::icon("search", 14.0, theme::MUTED))
        .child(div().flex_1().min_w_0().child(input));
    let mode = |id: &'static str, label, by_path: bool, cx: &mut Cx| {
        components::segment(id, label, page.find_by_path == by_path)
            .debug_selector(move || id.to_owned())
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                set_find_by_path(session, by_path, cx);
            }))
    };
    let modes = row(8.0)
        .flex_none()
        .mx(px(16.0))
        .mt(px(4.0))
        .child(components::segmented([
            mode("docs-search-text", "Text", false, cx),
            mode("docs-search-path", "File path", true, cx),
        ]))
        .when(page.find_by_path, |el| {
            el.child(
                components::text(
                    size::CHROME_SMALL + bump,
                    theme::TERTIARY,
                    "Separate paths with commas",
                )
                .truncate(),
            )
        });
    let mut rows = Vec::new();
    if let (Some(cache), Some(pid)) = (page.cache.as_ref(), page.project_id.as_deref()) {
        rows = search_results(cache, pid, bump, cx);
    }
    if rows.is_empty() {
        rows = doc_rows(page, bump, cx);
        rows.extend(guide_rows(page, bump, cx));
    }
    col(0.0)
        .flex_1()
        .min_h_0()
        .w_full()
        .child(search)
        .child(modes)
        .child(
            col(2.0)
                .id("docs-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(8.0))
                .pb(px(16.0))
                .children(rows),
        )
}
