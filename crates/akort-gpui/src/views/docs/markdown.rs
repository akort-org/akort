//! Reading layout for a project doc: headings, paragraphs, lists, quotes; code and tables reuse chat's renderer.

use std::ops::Range;

use gpui::{
    AnyElement, Context, FontWeight, HighlightStyle, IntoElement, ParentElement, SharedString,
    Styled, StyledText, div, px,
};

use crate::components;
use crate::session::DesktopSession;
use crate::theme::{self, size};
use crate::views::agent_chat::rich_text::render_rich_message_body;

const LINE: f32 = 22.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Block {
    Heading(usize, String),
    Paragraph(String),
    Item {
        depth: usize,
        marker: String,
        text: String,
    },
    Quote(String),
    Rule,
    Rich(String),
}

fn without_front_matter(body: &str) -> &str {
    let Some(rest) = body.strip_prefix("---\n") else {
        return body;
    };
    rest.find("\n---\n").map_or(body, |end| &rest[end + 5..])
}

fn heading(line: &str) -> Option<Block> {
    let level = line.bytes().take_while(|b| *b == b'#').count();
    let text = line.get(level..)?.strip_prefix(' ')?;
    (1..=6)
        .contains(&level)
        .then(|| Block::Heading(level, text.trim().to_owned()))
}

fn list_item(line: &str) -> Option<Block> {
    let trimmed = line.trim_start();
    let depth = (line.len() - trimmed.len()) / 2;
    let (marker, text) = trimmed.split_once(' ')?;
    let digits = marker.strip_suffix('.').unwrap_or("");
    let marker = if matches!(marker, "-" | "*" | "+") {
        "•".to_owned()
    } else if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        marker.to_owned()
    } else {
        return None;
    };
    Some(Block::Item {
        depth,
        marker,
        text: text.trim().to_owned(),
    })
}

fn is_table_rule(line: &str) -> bool {
    let line = line.trim();
    line.contains('|')
        && line.contains("--")
        && line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

pub(super) fn parse(body: &str) -> Vec<Block> {
    let body = body.replace("\r\n", "\n");
    let lines: Vec<&str> = without_front_matter(&body).lines().collect();
    let mut blocks: Vec<Block> = Vec::new();
    let mut open = false;
    let mut ix = 0;
    while ix < lines.len() {
        let (line, trimmed) = (lines[ix], lines[ix].trim());
        let continues = std::mem::take(&mut open);
        if trimmed.starts_with("```") {
            let end = (ix + 1..lines.len())
                .find(|&i| lines[i].trim().starts_with("```"))
                .unwrap_or(lines.len() - 1);
            blocks.push(Block::Rich(lines[ix..=end].join("\n")));
            ix = end + 1;
            continue;
        }
        if trimmed.contains('|') && lines.get(ix + 1).is_some_and(|next| is_table_rule(next)) {
            let end = (ix + 2..lines.len())
                .find(|&i| !lines[i].contains('|'))
                .unwrap_or(lines.len());
            blocks.push(Block::Rich(lines[ix..end].join("\n")));
            ix = end;
            continue;
        }
        ix += 1;
        if trimmed.is_empty() {
            continue;
        }
        if let Some(block) = heading(trimmed) {
            blocks.push(block);
        } else if matches!(trimmed, "---" | "***" | "___") {
            blocks.push(Block::Rule);
        } else if let Some(block) = list_item(line) {
            blocks.push(block);
            open = true;
        } else if let Some(quote) = trimmed.strip_prefix('>') {
            match blocks.last_mut() {
                Some(Block::Quote(text)) if continues => {
                    text.push(' ');
                    text.push_str(quote.trim());
                }
                _ => blocks.push(Block::Quote(quote.trim().to_owned())),
            }
            open = true;
        } else {
            match blocks.last_mut() {
                Some(Block::Paragraph(text) | Block::Item { text, .. }) if continues => {
                    text.push(' ');
                    text.push_str(trimmed);
                }
                _ => blocks.push(Block::Paragraph(trimmed.to_owned())),
            }
            open = true;
        }
    }
    blocks
}

/// Strips `**bold**` and `` `code` `` marks, returning the styled ranges of the plain text.
pub(super) fn inline(raw: &str) -> (String, Vec<Range<usize>>, Vec<Range<usize>>) {
    let (mut plain, mut bold, mut code) = (String::new(), Vec::new(), Vec::new());
    let mut rest = raw;
    while let Some(at) = rest.find(['`', '*']) {
        plain.push_str(&rest[..at]);
        rest = &rest[at..];
        let mark = if rest.starts_with('`') { "`" } else { "**" };
        let inner = rest
            .strip_prefix(mark)
            .and_then(|after| after.find(mark).map(|end| &after[..end]))
            .filter(|inner| !inner.is_empty());
        if let Some(inner) = inner {
            let start = plain.len();
            plain.push_str(inner);
            let ranges = if mark == "`" { &mut code } else { &mut bold };
            ranges.push(start..plain.len());
            rest = &rest[inner.len() + 2 * mark.len()..];
        } else {
            plain.push_str(&rest[..1]);
            rest = &rest[1..];
        }
    }
    plain.push_str(rest);
    (plain, bold, code)
}

/// One line of plain words from a raw search excerpt.
pub(super) fn excerpt(raw: &str) -> String {
    let words: Vec<_> = raw
        .lines()
        .filter(|line| heading(line.trim()).is_none())
        .flat_map(str::split_whitespace)
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .collect();
    inline(&words.join(" ")).0
}

fn styled(raw: &str) -> StyledText {
    let (plain, bold, code) = inline(raw);
    let mut marks: Vec<(Range<usize>, HighlightStyle)> = bold
        .into_iter()
        .map(|range| {
            let style = HighlightStyle {
                color: Some(theme::INK.hsla()),
                font_weight: Some(FontWeight::SEMIBOLD),
                ..Default::default()
            };
            (range, style)
        })
        .chain(code.iter().cloned().map(|range| {
            let style = HighlightStyle {
                color: Some(theme::INK.hsla()),
                background_color: Some(theme::RAISED.hsla()),
                ..Default::default()
            };
            (range, style)
        }))
        .collect();
    marks.sort_by_key(|(range, _)| range.start);
    let text = StyledText::new(SharedString::from(plain)).with_highlights(marks);
    if code.is_empty() {
        return text;
    }
    text.with_font_family_overrides(
        code.into_iter()
            .map(|range| (range, SharedString::from(theme::FONT_MONO))),
    )
}

/// `title` is already shown above the body, so a matching first heading is dropped.
pub(super) fn render(
    session: &DesktopSession,
    doc_key: &str,
    title: &str,
    body: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let blocks = parse(body);
    let repeats_title =
        matches!(blocks.first(), Some(Block::Heading(1, text)) if text.as_str() == title);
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
    for (ix, block) in blocks.iter().enumerate().skip(usize::from(repeats_title)) {
        let element = match block {
            Block::Heading(level, text) => {
                let (font, top) = match level {
                    1 => (size::HEADING + 3.0, 24.0),
                    2 => (size::HEADING + 1.0, 20.0),
                    _ => (size::CONVERSATION + 0.5, 12.0),
                };
                components::heading(font + bump, inline(text).0)
                    .line_height(px(font + 8.0 + bump))
                    .pt(px(top))
                    .pb(px(8.0))
                    .into_any_element()
            }
            Block::Paragraph(text) => prose().pb(px(12.0)).child(styled(text)).into_any_element(),
            Block::Item {
                depth,
                marker,
                text,
            } => {
                let last = !matches!(blocks.get(ix + 1), Some(Block::Item { .. }));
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
                    .child(div().flex_1().min_w_0().child(styled(text)))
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
                        .child(styled(text)),
                )
                .into_any_element(),
            Block::Rule => div()
                .py(px(12.0))
                .child(components::hairline_h())
                .into_any_element(),
            Block::Rich(source) => div()
                .pt(px(4.0))
                .pb(px(16.0))
                .child(render_rich_message_body(
                    session,
                    &format!("docs-{doc_key}-{ix}"),
                    source,
                    theme::BODY,
                    bump,
                    cx,
                ))
                .into_any_element(),
        };
        column = column.child(element);
    }
    column.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_front_matter_prose_lists_code_and_tables() {
        let body = "---\ntitle: X\n---\n\n# Core\nOne\ntwo\n\n- a\n  more\n  - b\n1. c\n\n> q\n> r\n\n```rust\n# not a heading\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\nend";
        let item = |depth, marker: &str, text: &str| Block::Item {
            depth,
            marker: marker.to_owned(),
            text: text.to_owned(),
        };
        assert_eq!(
            parse(body),
            vec![
                Block::Heading(1, "Core".to_owned()),
                Block::Paragraph("One two".to_owned()),
                item(0, "•", "a more"),
                item(1, "•", "b"),
                item(0, "1.", "c"),
                Block::Quote("q r".to_owned()),
                Block::Rich("```rust\n# not a heading\n```".to_owned()),
                Block::Rich("| a | b |\n|---|---|\n| 1 | 2 |".to_owned()),
                Block::Rule,
                Block::Paragraph("end".to_owned()),
            ]
        );
        assert_eq!(parse(""), Vec::new());
        assert_eq!(parse("```"), vec![Block::Rich("```".to_owned())]);
    }

    #[test]
    fn excerpts_read_as_one_plain_line() {
        assert_eq!(
            excerpt("## Retry\n\nWhen the `socket` drops,\nretry.\n\n| 1 | 2 |"),
            "When the socket drops, retry. 1 2"
        );
        assert_eq!(excerpt("# Only a heading"), "");
    }

    #[test]
    fn inline_marks_are_stripped_and_unbalanced_marks_survive() {
        let (plain, bold, code) = inline("Use **one** `é` and 2 * 3 `x");
        assert_eq!(plain, "Use one é and 2 * 3 `x");
        assert_eq!(&plain[bold[0].clone()], "one");
        assert_eq!(&plain[code[0].clone()], "é");
        assert_eq!((bold.len(), code.len()), (1, 1));
    }
}
