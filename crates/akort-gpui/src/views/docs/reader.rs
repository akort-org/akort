//! The open doc: breadcrumbs, title, freshness and a capped reading column.

use super::*;

fn breadcrumbs(project: &str, rel_path: &str, section: Option<&str>, bump: f32) -> Div {
    let mut crumbs = vec![project.to_owned()];
    crumbs.extend(
        rel_path
            .trim_start_matches(".akort/docs/")
            .split('/')
            .filter(|part| !part.is_empty())
            .map(|part| part.trim_end_matches(".md").to_owned()),
    );
    crumbs.extend(section.map(str::to_owned));
    components::text(
        size::CHROME_SMALL + bump,
        theme::TERTIARY,
        crumbs.join("  /  "),
    )
    .truncate()
}

fn mode_switch(project_id: &str, doc_id: &str, toc: bool, cx: &mut Cx) -> Div {
    let item = |id: String, label, active, toc_only, cx: &mut Cx| {
        let (pid, doc_id) = (project_id.to_owned(), doc_id.to_owned());
        components::segment(SharedString::from(id), label, active).on_click(cx.listener(
            move |session, _: &ClickEvent, _, cx| {
                run_docs_read(session, &pid, &doc_id, toc_only, None, cx);
            },
        ))
    };
    components::segmented([
        item(format!("docs-full-{doc_id}"), "Read", !toc, false, cx),
        item(format!("docs-toc-{doc_id}"), "Outline", toc, true, cx),
    ])
}

/// Which files changed since the doc was last checked, and the action that clears it.
fn stale_notice(
    session: &DesktopSession,
    entry: &DocSubsystemEntry,
    project_id: &str,
    bump: f32,
    cx: &mut Cx,
) -> Div {
    let mut body = col(6.0).flex_1().child(components::title(
        size::NODE_TITLE + bump,
        "The code changed after this doc was last checked",
    ));
    for file in entry.stale_files.iter().take(6) {
        body = body.child(
            components::mono(size::MONO_COUNTER + bump, theme::MUTED, file.clone()).truncate(),
        );
    }
    if entry.stale_files.len() > 6 {
        body = body.child(components::text(
            size::CHROME_SMALL + bump,
            theme::MUTED,
            format!("and {} more", entry.stale_files.len() - 6),
        ));
    }
    components::card()
        .border_color(theme::BORDER_AMBER)
        .p(px(14.0))
        .child(
            row(12.0)
                .items_start()
                .child(body)
                .child(verify_action(session, entry, project_id, bump, cx).items_end()),
        )
}

/// "Mark as checked" beside the commit it will record, or disabled with the reason none is known.
fn verify_action(
    session: &DesktopSession,
    entry: &DocSubsystemEntry,
    project_id: &str,
    bump: f32,
    cx: &mut Cx,
) -> Div {
    const LABEL: &str = "Mark as checked";
    let id = SharedString::from(format!("docs-verify-{}", entry.id));
    let projects = session.all_projects();
    let project = projects
        .iter()
        .find(|p| p.r#ref.as_ref().is_some_and(|r| r.id == project_id));
    let commit = match verification_commit(&session.snapshot, project, &session.selected_pr_id) {
        Ok(commit) => commit,
        Err(reason) => {
            return col(4.0)
                .flex_none()
                .child(components::disabled_cta(id, LABEL, reason).flex_none());
        }
    };
    let caption = row(4.0)
        .child(components::mono(
            size::MONO_COUNTER + bump,
            theme::BODY,
            commit.sha.chars().take(10).collect::<String>(),
        ))
        .child(
            components::text(
                size::CHROME_SMALL + bump,
                theme::MUTED,
                format!("from {}", commit.source),
            )
            .max_w(px(180.0))
            .truncate(),
        );
    let (pid, doc_id) = (project_id.to_owned(), entry.id.clone());
    let button = components::secondary_button(id, LABEL)
        .flex_none()
        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
            session.docs_mark_verified(&pid, &doc_id, &commit.sha, cx);
            bump_project_refresh_epoch(session, &pid);
            fetch_docs_index(session, &pid, true, cx);
        }));
    col(4.0).flex_none().child(button).child(caption)
}

fn render_outline(
    toc: &v1::DocToc,
    project_id: &str,
    doc_id: &str,
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    if toc.entries.is_empty() {
        return components::text(
            size::NODE_TITLE + bump,
            theme::MUTED,
            "This doc has no headings.",
        )
        .into_any_element();
    }
    let rows: Vec<_> = toc
        .entries
        .iter()
        .enumerate()
        .map(|(ix, item)| {
            let (pid, doc_id) = (project_id.to_owned(), doc_id.to_owned());
            let heading = item.heading.clone();
            let depth = item.level.saturating_sub(1).min(5) as f32;
            row(8.0)
                .id(SharedString::from(format!("docs-toc-entry-{ix}")))
                .min_h(px(36.0))
                .pl(px(12.0 + 16.0 * depth))
                .pr(px(12.0))
                .rounded(px(radius::BTN))
                .cursor_pointer()
                .hover(|s| s.bg(theme::RAISED))
                .child(
                    components::text(size::NODE_TITLE + bump, theme::BODY, item.heading.clone())
                        .truncate(),
                )
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    run_docs_read(session, &pid, &doc_id, false, Some(heading.clone()), cx);
                }))
        })
        .collect();
    components::card()
        .p(px(8.0))
        .children(rows)
        .into_any_element()
}

/// `None` when no doc is open.
pub(super) fn render_reader(
    session: &DesktopSession,
    page: &Page<'_>,
    bump: f32,
    cx: &mut Cx,
) -> Option<AnyElement> {
    let (cache, project_id) = (page.cache.as_ref()?, page.project_id.as_deref()?);
    let doc_id = cache.read_doc_id.as_deref()?;
    let resp = match &cache.read_state {
        DocsLoadState::Idle => return None,
        DocsLoadState::Loading => {
            return Some(reading_pane(
                "docs-reader-scroll",
                components::text(size::NODE_TITLE + bump, theme::MUTED, "Opening…"),
            ));
        }
        DocsLoadState::Error(err) => {
            return Some(reading_pane(
                "docs-reader-scroll",
                problem(format!("This doc could not be opened: {err}"), bump),
            ));
        }
        DocsLoadState::Ready(resp) => resp,
    };
    let indexed = page.model.subsystems.iter().find(|e| e.id == doc_id);
    let entry = indexed
        .cloned()
        .or_else(|| resp.meta.as_ref().map(DocSubsystemEntry::from));
    let title = entry
        .as_ref()
        .map(|e| e.title.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| doc_id.to_owned());

    let mut head = col(8.0);
    if let Some(entry) = &entry {
        head = head.child(breadcrumbs(
            &page.project_name,
            &entry.rel_path,
            cache.read_section.as_deref(),
            bump,
        ));
    }
    head = head.child(
        row(16.0)
            .justify_between()
            .child(
                components::heading(size::HEADING + 7.0 + bump, title.clone())
                    .line_height(px(30.0 + bump))
                    .flex_1()
                    .min_w_0(),
            )
            .child(mode_switch(project_id, doc_id, cache.read_toc_only, cx)),
    );
    let mut content = col(16.0);
    if let Some(entry) = &entry {
        let mut meta = row(8.0).flex_wrap().child(components::text(
            size::CHROME_SMALL + bump,
            theme::MUTED,
            doc_kind_label(entry.kind),
        ));
        let commit = entry.last_verified_commit.as_str();
        meta = if entry.stale {
            meta.child(stale_pill())
        } else if commit.is_empty() {
            meta.child(components::text(
                size::CHROME_SMALL + bump,
                theme::TERTIARY,
                "Never checked against the code",
            ))
            .child(
                verify_action(session, entry, project_id, bump, cx)
                    .flex_row()
                    .items_center(),
            )
        } else {
            meta.child(components::text(
                size::CHROME_SMALL + bump,
                theme::TERTIARY,
                "Checked at",
            ))
            .child(components::mono(
                size::MONO_COUNTER + bump,
                theme::TERTIARY,
                commit.chars().take(10).collect::<String>(),
            ))
        };
        for path in entry.owns_paths.iter().take(4) {
            meta = meta.child(
                components::mono(size::MONO_COUNTER + bump, theme::MUTED, path.clone())
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(radius::CHIP))
                    .bg(theme::RAISED),
            );
        }
        content = content.child(head.child(meta));
        if entry.stale {
            content = content.child(stale_notice(session, entry, project_id, bump, cx));
        }
    } else {
        content = content.child(head);
    }
    let body = match &resp.content {
        Some(v1::docs_read_response::Content::Body(body)) if !body.trim().is_empty() => {
            markdown::render(session, doc_id, &title, body, bump, cx)
        }
        Some(v1::docs_read_response::Content::Toc(toc)) => {
            render_outline(toc, project_id, doc_id, bump, cx)
        }
        _ => components::text(size::NODE_TITLE + bump, theme::MUTED, "This doc is empty.")
            .into_any_element(),
    };
    Some(reading_pane(
        "docs-reader-scroll",
        content.child(components::hairline_h()).child(body),
    ))
}
