//! Paragraphs with inline code, file links and design cards.

use super::*;

pub(super) fn inline_code_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`'
            && let Some(rel) = text[i + 1..].find('`')
        {
            let end = i + 1 + rel;
            if end > i + 1 {
                ranges.push(i + 1..end);
            }
            i = end + 1;
            continue;
        }
        i += text[i..].chars().next().unwrap().len_utf8();
    }
    ranges
}

fn activate_paragraph_link(
    raw: &str,
    resolve_root: Option<&Path>,
    click_target: Option<&akort_ui_session::session::AgentTarget>,
    entity: &Entity<DesktopSession>,
    cx: &mut App,
) {
    if let Some(rel_path) = links::normalize_design_rel_path_for_root(resolve_root, raw) {
        let target_for_click = click_target.cloned();
        entity.update(cx, |session, cx| {
            let (scoped_target, project_id) =
                session.build_preview_target_for_agent(target_for_click.as_ref());
            akort_ui_design::design_inspector::open::open_design_inspector_akdesign_with_target(
                session,
                AkDesignSource::WorkspaceFile {
                    project_id,
                    rel_path,
                },
                Some(scoped_target),
                cx,
            );
        });
        return;
    }
    let Some(root) = resolve_root else {
        return;
    };
    let root = root.to_path_buf();
    let raw = raw.to_owned();
    entity.update(cx, |_, cx| link_open::open_verified_link(root, raw, cx));
}

pub(super) fn build_selectable_text(
    sel: BodyRow<'_>,
    block_id: String,
    styled: StyledText,
    full_text: &str,
) -> selectable_text::SelectableText {
    let eid = ElementId::Name(SharedString::from(format!(
        "selectable-text-{}-{block_id}",
        sel.thread_id
    )));
    selectable_text::SelectableText::new(
        sel.view,
        eid,
        sel.thread_id,
        sel.item_key,
        block_id,
        styled,
        full_text,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_paragraph(
    live: Option<&LiveScope<'_>>,
    message_key: &str,
    block_idx: usize,
    text: &str,
    body_color: theme::Token,
    bump: f32,
    selection: Option<BodyRow<'_>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let code_ranges = inline_code_ranges(text);
    let mut clickable: Vec<(Range<usize>, String)> = Vec::new();
    let mut design_paths: Vec<String> = Vec::new();
    let root = live.and_then(|live| live.root.as_deref());
    if let Some(root) = root {
        for (range, token) in links::extract_file_line_tokens(text) {
            if code_ranges
                .iter()
                .any(|code| code.start < range.end && range.start < code.end)
            {
                continue;
            }
            if links::validate_workspace_file_link_lexical(root, &token).is_ok() {
                clickable.push((range, token));
            }
        }
    }
    let design_tokens = live
        .map(|_| links::extract_design_file_tokens_for_root(text, root))
        .unwrap_or_default();
    for (range, token) in design_tokens {
        let Some(rel) = links::normalize_design_rel_path_for_root(root, &token) else {
            continue;
        };
        if !design_paths.contains(&rel) {
            design_paths.push(rel);
        }
        let overlaps_code = code_ranges
            .iter()
            .any(|code| code.start < range.end && range.start < code.end);
        let overlaps_click = clickable
            .iter()
            .any(|(existing, _)| existing.start < range.end && range.start < existing.end);
        if !overlaps_code && !overlaps_click {
            clickable.push((range, token));
        }
    }

    let wrapper = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .text_size(px(14.0 + bump))
        .line_height(px(21.7 + bump))
        .text_color(body_color);

    if code_ranges.is_empty() && clickable.is_empty() && design_paths.is_empty() {
        if let Some(sel) = selection {
            let styled = StyledText::new(SharedString::from(text.to_owned()));
            return selectable_paragraph_element(
                sel,
                format!("{}:p:{block_idx}", sel.item_key),
                styled,
                text,
                body_color,
                bump,
            );
        }
        return wrapper.child(text.to_owned()).into_any_element();
    }

    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    for range in &code_ranges {
        highlights.push((
            range.clone(),
            HighlightStyle {
                color: Some(theme::INK.hsla()),
                background_color: Some(theme::RAISED.hsla()),
                ..Default::default()
            },
        ));
    }
    for (range, _) in &clickable {
        highlights.push((
            range.clone(),
            HighlightStyle {
                color: Some(theme::ACCENT.hsla()),
                underline: Some(UnderlineStyle {
                    thickness: px(1.0),
                    color: Some(theme::ACCENT.hsla()),
                    wavy: false,
                }),
                ..Default::default()
            },
        ));
    }
    highlights.sort_by_key(|(range, _)| range.start);

    let styled = StyledText::new(SharedString::from(text.to_owned())).with_highlights(highlights);
    let styled = if code_ranges.is_empty() {
        styled
    } else {
        styled.with_font_family_overrides(
            code_ranges
                .iter()
                .cloned()
                .map(|range| (range, SharedString::from(theme::FONT_MONO))),
        )
    };

    let Some(live) = live else {
        return wrapper.child(styled).into_any_element();
    };
    let paragraph_el = if clickable.is_empty() {
        if let Some(sel) = selection {
            selectable_paragraph_element(
                sel,
                format!("{}:p:{block_idx}", sel.item_key),
                styled,
                text,
                body_color,
                bump,
            )
        } else {
            wrapper.child(styled).into_any_element()
        }
    } else {
        let entity = live.entity.clone();
        let click_target = live.target.cloned();
        let resolve_root = root.map(Path::to_path_buf);
        if let Some(sel) = selection {
            let block_id = format!("{}:p:{block_idx}", sel.item_key);
            let selectable = build_selectable_text(sel, block_id, styled, text).with_links(
                clickable,
                move |raw, _window, cx| {
                    activate_paragraph_link(
                        raw,
                        resolve_root.as_deref(),
                        click_target.as_ref(),
                        &entity,
                        cx,
                    );
                },
            );
            wrapper.child(selectable).into_any_element()
        } else {
            let click_ranges: Vec<Range<usize>> =
                clickable.iter().map(|(range, _)| range.clone()).collect();
            let linked: Vec<String> = clickable.into_iter().map(|(_, raw)| raw).collect();
            let element_id = ElementId::Name(SharedString::from(format!(
                "rich-link-{message_key}-{block_idx}"
            )));
            let interactive = InteractiveText::new(element_id, styled).on_click(
                click_ranges,
                move |index, _window, cx| {
                    let Some(raw) = linked.get(index).cloned() else {
                        return;
                    };
                    activate_paragraph_link(
                        &raw,
                        resolve_root.as_deref(),
                        click_target.as_ref(),
                        &entity,
                        cx,
                    );
                },
            );
            wrapper.child(interactive).into_any_element()
        }
    };

    if design_paths.is_empty() {
        return paragraph_el;
    }

    let (_, project_id) = live.session.build_preview_target_for_agent(live.target);
    let mut stack = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(paragraph_el);
    for (link_idx, rel_path) in design_paths.into_iter().take(4).enumerate() {
        let card_key = format!("link-{message_key}-{block_idx}-{link_idx}");
        let source = AkDesignSource::WorkspaceFile {
            project_id: project_id.clone(),
            rel_path,
        };
        stack = stack.child(design_card::render_inline_design_card(
            live.session,
            &live.entity,
            live.target,
            card_key,
            live.row_ref(),
            &source,
            bump,
            cx,
        ));
    }
    stack.into_any_element()
}
