//! Reading layout for a project doc: headings, paragraphs, lists, quotes; code and tables reuse chat's renderer in its inert mode.

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement, SharedString, Styled, div, px,
};

use akort_ui_chat::agent_chat::rich_text::render_inert_rich_body;
use akort_ui_kit::components;
use akort_ui_kit::markdown::{self, Block, Line, LineBreaks, LineKind, Prose, SourceText};
use akort_ui_kit::theme::{self, size};
use akort_ui_session::session::DesktopSession;

const LINE: f32 = 22.0;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Section {
    Prose(Block),
    /// The source of a block of code or a table.
    Rich(String),
}

fn without_front_matter(body: &str) -> &str {
    let Some(rest) = body.strip_prefix("---\n") else {
        return body;
    };
    rest.find("\n---\n").map_or(body, |end| &rest[end + 5..])
}

fn is_table_rule(line: &str) -> bool {
    let line = line.trim();
    line.contains('|')
        && line.contains("--")
        && line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// How many lines the table at the start of `lines` has.
fn table_len(lines: &[Line<'_>]) -> Option<usize> {
    let [head, rule, rows @ ..] = lines else {
        return None;
    };
    let is_table = head.text.contains('|') && is_table_rule(rule.text);
    let is_row = |line: &&Line<'_>| line.text.contains('|');
    is_table.then(|| 2 + rows.iter().take_while(is_row).count())
}

fn sections(body: &str) -> Vec<Section> {
    let body = body.replace("\r\n", "\n");
    let lines: Vec<Line<'_>> = markdown::lines(without_front_matter(&body)).collect();
    let mut sections = Vec::new();
    let mut prose = Prose::new(LineBreaks::Joined);
    let mut at = 0;
    while at < lines.len() {
        let rest = &lines[at..];
        let code = markdown::take_fenced(rest).map(|code| code.used);
        let Some(used) = code.or_else(|| table_len(rest)) else {
            prose.push(rest[0]);
            at += 1;
            continue;
        };
        sections.extend(prose.take().into_iter().map(Section::Prose));
        let source: Vec<&str> = rest[..used].iter().map(|line| line.text).collect();
        sections.push(Section::Rich(source.join("\n")));
        at += used;
    }
    sections.extend(prose.take().into_iter().map(Section::Prose));
    sections
}

/// One line of plain words from a raw search excerpt.
pub(super) fn excerpt(raw: &str) -> String {
    let is_heading = |line: &Line<'_>| matches!(line.kind(), LineKind::Heading { .. });
    let words: Vec<_> = markdown::lines(raw)
        .filter(|line| !is_heading(line))
        .flat_map(|line| line.text.split_whitespace())
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .collect();
    let words = SourceText::from(words.join(" ").as_str());
    markdown::inline(&words).text.to_string()
}

fn styled(id: String, text: &SourceText) -> AnyElement {
    let inline = markdown::inline(text);
    let text = markdown::styled_text(&inline, &[]);
    let links = inline.web_links();
    if links.is_empty() {
        return text.into_any_element();
    }
    let open = |url: &str, _: &mut gpui::Window, cx: &mut gpui::App| {
        markdown::open_web_link(url, cx);
    };
    markdown::linked_text(SharedString::from(id), text, links, open).into_any_element()
}

/// `title` is already shown above the body, so a matching first heading is dropped.
pub(super) fn render(
    doc_key: &str,
    title: &str,
    body: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let sections = sections(body);
    let repeats_title = matches!(
        sections.first(),
        Some(Section::Prose(Block::Heading { level: 1, text })) if *text == *title
    );
    let prose = || {
        div()
            .w_full()
            .min_w_0()
            .font_family(theme::FONT_SANS)
            .text_size(px(size::CONVERSATION + 0.5 + bump))
            .line_height(px(LINE + bump))
            .text_color(theme::BODY)
    };
    let mut column = div().flex().flex_col().w_full().min_w_0();
    for (ix, section) in sections.iter().enumerate().skip(usize::from(repeats_title)) {
        let text_id = format!("docs-{doc_key}-{ix}-text");
        let block = match section {
            Section::Prose(block) => block,
            Section::Rich(source) => {
                let key = format!("docs-{doc_key}-{ix}");
                let rich = render_inert_rich_body(&key, source, theme::BODY, bump, cx);
                column = column.child(div().pt(px(4.0)).pb(px(16.0)).child(rich));
                continue;
            }
        };
        let element = match block {
            Block::Heading { level, text } => {
                let (font, top) = match level {
                    1 => (size::HEADING + 3.0, 24.0),
                    2 => (size::HEADING + 1.0, 20.0),
                    _ => (size::CONVERSATION + 0.5, 12.0),
                };
                div()
                    .font_family(theme::FONT_SANS)
                    .text_size(px(font + bump))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::INK)
                    .child(styled(text_id, text))
                    .line_height(px(font + 8.0 + bump))
                    .pt(px(top))
                    .pb(px(8.0))
                    .into_any_element()
            }
            Block::Paragraph(text) => prose()
                .pb(px(12.0))
                .child(styled(text_id, text))
                .into_any_element(),
            Block::Item {
                depth,
                marker,
                text,
            } => {
                let last = !matches!(
                    sections.get(ix + 1),
                    Some(Section::Prose(Block::Item { .. }))
                );
                prose()
                    .flex()
                    .flex_row()
                    .gap(px(8.0))
                    .pl(px(4.0 + 20.0 * *depth as f32))
                    .pb(px(if last { 12.0 } else { 4.0 }))
                    .child(
                        div()
                            .flex_none()
                            .min_w(px(14.0))
                            .text_color(theme::TERTIARY)
                            .child(marker.clone()),
                    )
                    .child(div().flex_1().min_w_0().child(styled(text_id, text)))
                    .into_any_element()
            }
            Block::Quote(text) => div()
                .pb(px(12.0))
                .child(
                    prose()
                        .pl(px(14.0))
                        .border_l_2()
                        .border_color(theme::EDGE)
                        .text_color(theme::MUTED)
                        .child(styled(text_id, text)),
                )
                .into_any_element(),
            Block::Rule => div()
                .py(px(12.0))
                .child(components::hairline_h())
                .into_any_element(),
        };
        column = column.child(element);
    }
    column.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sections as `kind: text`, which leaves the source positions out.
    fn described(body: &str) -> Vec<String> {
        let describe = |section: Section| match section {
            Section::Rich(source) => format!("rich: {source}"),
            Section::Prose(Block::Heading { level, text }) => format!("h{level}: {}", &*text),
            Section::Prose(Block::Paragraph(text)) => format!("p: {}", &*text),
            Section::Prose(Block::Quote(text)) => format!("q: {}", &*text),
            Section::Prose(Block::Rule) => "rule".to_owned(),
            Section::Prose(Block::Item {
                depth,
                marker,
                text,
            }) => format!("{depth}{marker} {}", &*text),
        };
        sections(body).into_iter().map(describe).collect()
    }

    #[test]
    fn parses_front_matter_prose_lists_code_and_tables() {
        let body = "---\ntitle: X\n---\n\n# Core\nOne\ntwo\n\n- a\n  more\n  - b\n1. c\n\n> q\n> r\n\n```rust\n# not a heading\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\nend";
        assert_eq!(
            described(body),
            [
                "h1: Core",
                "p: One two",
                "0• a more",
                "1• b",
                "01. c",
                "q: q r",
                "rich: ```rust\n# not a heading\n```",
                "rich: | a | b |\n|---|---|\n| 1 | 2 |",
                "rule",
                "p: end",
            ]
        );
        assert!(described("").is_empty());
        assert_eq!(described("```"), ["rich: ```"]);
    }

    #[test]
    fn excerpts_read_as_one_plain_line() {
        assert_eq!(
            excerpt("## Retry\n\nWhen the `socket` drops,\nretry.\n\n| 1 | 2 |"),
            "When the socket drops, retry. 1 2"
        );
        assert_eq!(excerpt("# Only a heading"), "");
    }
}
