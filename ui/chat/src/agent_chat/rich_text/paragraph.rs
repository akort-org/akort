//! Prose with inline marks, web links, file links and design cards.

use super::link_tooltip::link_tooltip;
use super::*;

/// Deeper list items stand no further to the right.
const MAX_ITEM_DEPTH: usize = 8;

#[derive(Clone, Copy)]
pub(super) struct BodyStyle {
    pub(super) body_color: theme::Token,
    pub(super) bump: f32,
}

impl BodyStyle {
    fn text_box(self) -> gpui::Div {
        div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .text_size(px(14.0 + self.bump))
            .line_height(px(21.7 + self.bump))
            .text_color(self.body_color)
    }

    fn heading_box(self, level: usize) -> gpui::Div {
        let size = match level {
            1 => 18.0,
            2 => 16.0,
            _ => 14.0,
        };
        self.text_box()
            .text_size(px(size + self.bump))
            .line_height(px(size + 7.7 + self.bump))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme::INK)
    }
}

/// Opens what a click in a message names: a web page, a design, or a file of the workspace.
struct LinkOpener {
    /// `None` in text from outside a conversation, where only web links open.
    session: Option<Entity<DesktopSession>>,
    target: Option<akort_ui_session::session::AgentTarget>,
    root: Option<PathBuf>,
}

impl LinkOpener {
    fn new(live: Option<&LiveScope<'_>>) -> Self {
        Self {
            session: live.map(|live| live.entity.clone()),
            target: live.and_then(|live| live.target.cloned()),
            root: live.and_then(|live| live.root.clone()),
        }
    }

    fn open(&self, raw: &str, cx: &mut App) {
        if markdown::web_url(raw).is_some() {
            return markdown::open_web_link(raw, cx);
        }
        if let Some(session) = &self.session {
            self.open_in_workspace(raw, session, cx);
        }
    }

    fn open_in_workspace(&self, raw: &str, session: &Entity<DesktopSession>, cx: &mut App) {
        let root = self.root.as_deref();
        if let Some(rel_path) = links::normalize_design_rel_path_for_root(root, raw) {
            session.update(cx, |session, cx| {
                let (scoped_target, project_id) =
                    session.build_preview_target_for_agent(self.target.as_ref());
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
        let Some(root) = root.map(Path::to_path_buf) else {
            return;
        };
        let raw = raw.to_owned();
        session.update(cx, |_, cx| link_open::open_verified_link(root, raw, cx));
    }
}

pub(super) fn build_selectable_text(
    sel: BodyRow<'_>,
    block_id: String,
    styled: StyledText,
    full_text: &SourceText,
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
        full_text.clone(),
    )
}

/// A message of one paragraph that has nothing but words.
pub(super) fn render_plain(
    message_key: &str,
    text: &SourceText,
    style: BodyStyle,
    selection: Option<BodyRow<'_>>,
) -> AnyElement {
    let body = style
        .text_box()
        .debug_selector(|| format!("rich-plain-{message_key}"));
    let Some(sel) = selection else {
        return body.child(text.shown().clone()).into_any_element();
    };
    let styled = StyledText::new(text.shown().clone());
    let block_id = format!("{}:p:0", sel.item_key);
    body.child(build_selectable_text(sel, block_id, styled, text))
        .into_any_element()
}

/// The links of a text by their place in it, and the designs it names.
struct FoundLinks {
    links: Vec<(Range<usize>, String)>,
    /// Which of `links` have no mark of their own.
    workspace: Vec<Range<usize>>,
    designs: Vec<String>,
}

fn overlaps<'a>(range: &Range<usize>, mut others: impl Iterator<Item = &'a Range<usize>>) -> bool {
    others.any(|other| other.start < range.end && range.start < other.end)
}

fn find_links(live: Option<&LiveScope<'_>>, text: &ProseText) -> FoundLinks {
    let mut found = FoundLinks {
        links: text.inline.web_links(),
        workspace: Vec::new(),
        designs: Vec::new(),
    };
    let Some(live) = live else {
        return found;
    };
    let is_code = |mark: &&Mark| mark.kind == MarkKind::Code;
    let code = text.inline.marks.iter().filter(is_code);
    let code: Vec<Range<usize>> = code.map(|mark| mark.range.clone()).collect();
    let web: Vec<Range<usize>> = found.links.iter().map(|(range, _)| range.clone()).collect();
    if let Some(root) = live.root.as_deref() {
        for (range, token) in &text.files {
            if !overlaps(range, code.iter().chain(&web))
                && links::validate_workspace_file_link_lexical(root, token).is_ok()
            {
                found.workspace.push(range.clone());
                found.links.push((range.clone(), token.clone()));
            }
        }
    }
    if !text.may_name_design {
        return found;
    }
    let root = live.root.as_deref();
    for (range, token) in links::extract_design_file_tokens_for_root(&text.inline.text, root) {
        let Some(rel) = links::normalize_design_rel_path_for_root(root, &token) else {
            continue;
        };
        if overlaps(&range, web.iter()) {
            continue;
        }
        if !found.designs.contains(&rel) {
            found.designs.push(rel);
        }
        if !overlaps(&range, code.iter().chain(&found.workspace)) {
            found.workspace.push(range.clone());
            found.links.push((range, token));
        }
    }
    found
}

pub(super) fn render_prose(
    scope: BlockScope<'_>,
    kind: &ProseKind,
    text: &ProseText,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let BlockScope {
        live,
        message_key,
        block_idx,
        style,
    } = scope;
    let found = find_links(live, text);
    let styled = markdown::styled_text(&text.inline, &found.workspace);
    let opener = LinkOpener::new(live);
    let words = match scope.selection() {
        Some(sel) => {
            let block_id = format!("{}:p:{block_idx}", sel.item_key);
            let web_links = text.inline.web_links();
            let tooltip = (!web_links.is_empty()).then(|| {
                let id = format!("rich-link-tooltip-{message_key}-{block_idx}");
                link_tooltip(id, styled.layout().clone(), web_links)
            });
            let words = build_selectable_text(sel, block_id, styled, &text.inline.text)
                .with_links(found.links, move |raw, _, cx| opener.open(raw, cx));
            div()
                .relative()
                .w_full()
                .min_w_0()
                .child(words)
                .children(tooltip)
                .into_any_element()
        }
        None if found.links.is_empty() => styled.into_any_element(),
        None => {
            let id = SharedString::from(format!("rich-link-{message_key}-{block_idx}"));
            let open = move |raw: &str, _: &mut gpui::Window, cx: &mut App| opener.open(raw, cx);
            markdown::linked_text(id, styled, found.links, open).into_any_element()
        }
    };
    let body = lay_out(kind, words, style).debug_selector(|| {
        let name = match kind {
            ProseKind::Paragraph => "paragraph",
            ProseKind::Heading { .. } => "heading",
            ProseKind::Item { .. } => "item",
            ProseKind::Quote => "quote",
        };
        format!("rich-{name}-{message_key}-{block_idx}")
    });
    match live.filter(|_| !found.designs.is_empty()) {
        Some(live) => with_design_cards(
            live,
            &format!("link-{message_key}-{block_idx}"),
            body.into_any_element(),
            found.designs,
            style.bump,
            cx,
        ),
        None => body.into_any_element(),
    }
}

fn lay_out(kind: &ProseKind, words: AnyElement, style: BodyStyle) -> gpui::Div {
    match kind {
        ProseKind::Paragraph => style.text_box().child(words),
        ProseKind::Heading { level } => style.heading_box(*level).child(words),
        ProseKind::Quote => style
            .text_box()
            .pl(px(14.0))
            .border_l_2()
            .border_color(theme::EDGE)
            .text_color(theme::MUTED)
            .child(words),
        ProseKind::Item { depth, marker } => {
            let depth = (*depth).min(MAX_ITEM_DEPTH) as f32;
            let marker = div()
                .flex_none()
                .min_w(px(14.0))
                .text_color(theme::TERTIARY)
                .child(marker.clone());
            style
                .text_box()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .pl(px(4.0 + 20.0 * depth))
                .child(marker)
                .child(div().flex_1().min_w_0().child(words))
        }
    }
}

fn with_design_cards(
    live: &LiveScope<'_>,
    key: &str,
    body: AnyElement,
    designs: Vec<String>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (_, project_id) = live.session.build_preview_target_for_agent(live.target);
    let mut stack = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(body);
    for (link_idx, rel_path) in designs.into_iter().take(4).enumerate() {
        let source = AkDesignSource::WorkspaceFile {
            project_id: project_id.clone(),
            rel_path,
        };
        stack = stack.child(design_card::render_inline_design_card(
            live.session,
            &live.entity,
            live.target,
            format!("{key}-{link_idx}"),
            live.row_ref(),
            &source,
            bump,
            cx,
        ));
    }
    stack.into_any_element()
}
