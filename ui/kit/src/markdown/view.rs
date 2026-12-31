//! How inline marks and web links look, and the only way a link reaches the browser.

use std::ops::Range;

use gpui::{
    AnyView, App, AppContext as _, Context, ElementId, FontStyle, FontWeight, HighlightStyle,
    InteractiveElement, InteractiveText, IntoElement, ParentElement, Render, SharedString,
    StrikethroughStyle, Styled, StyledText, UnderlineStyle, Window, div, px,
};

use super::inline::{Inline, MarkKind, web_url};
use crate::theme::{self, radius};

/// Characters in one line of the tooltip of a link.
const TOOLTIP_COLUMNS: usize = 80;

const BOLD: usize = 0;
const ITALIC: usize = 1;
const STRIKETHROUGH: usize = 2;
const CODE: usize = 3;
const LINK: usize = 4;

/// Opens a page in the browser; anything but a web URL is refused.
pub fn open_web_link(url: &str, cx: &App) {
    match web_url(url) {
        Some(url) => cx.open_url(url),
        None => tracing::warn!(code = "web_link_refused", url, "not a web URL; not opened"),
    }
}

/// The style of every stretch that some mark covers, in order and without overlap.
fn highlights(inline: &Inline, links: &[Range<usize>]) -> Vec<(Range<usize>, HighlightStyle)> {
    let marks = inline.marks.iter().map(|mark| {
        let look = match mark.kind {
            MarkKind::Bold => BOLD,
            MarkKind::Italic => ITALIC,
            MarkKind::Strikethrough => STRIKETHROUGH,
            MarkKind::Code => CODE,
            MarkKind::Link(_) => LINK,
        };
        (&mark.range, look)
    });
    let mut edges: Vec<(usize, i32, usize)> = marks
        .chain(links.iter().map(|range| (range, LINK)))
        .filter(|(range, _)| !range.is_empty())
        .flat_map(|(range, look)| [(range.start, 1, look), (range.end, -1, look)])
        .collect();
    edges.sort_unstable();
    let mut covered = [0i32; 5];
    let mut from = 0;
    let mut out = Vec::new();
    for (at, change, look) in edges {
        if at > from && covered.iter().any(|count| *count > 0) {
            out.push((from..at, highlight(covered.map(|count| count > 0))));
        }
        covered[look] += change;
        from = at;
    }
    out
}

fn highlight(looks: [bool; 5]) -> HighlightStyle {
    let accent = theme::ACCENT.hsla();
    let color = if looks[LINK] {
        Some(accent)
    } else {
        (looks[BOLD] || looks[CODE]).then(|| theme::INK.hsla())
    };
    HighlightStyle {
        color,
        font_weight: looks[BOLD].then_some(FontWeight::SEMIBOLD),
        font_style: looks[ITALIC].then_some(FontStyle::Italic),
        background_color: looks[CODE].then(|| theme::RAISED.hsla()),
        underline: looks[LINK].then_some(UnderlineStyle {
            thickness: px(1.0),
            color: Some(accent),
            wavy: false,
        }),
        strikethrough: looks[STRIKETHROUGH].then_some(StrikethroughStyle {
            thickness: px(1.0),
            color: None,
        }),
        ..Default::default()
    }
}

/// Draws the marks of `inline`; `links` are further ranges that look like links.
pub fn styled_text(inline: &Inline, links: &[Range<usize>]) -> StyledText {
    let text = StyledText::new(inline.text.shown().clone());
    let highlights = highlights(inline, links);
    if highlights.is_empty() {
        return text;
    }
    let code = inline.marks.iter().filter(|m| m.kind == MarkKind::Code);
    let code = code.map(|mark| (mark.range.clone(), SharedString::from(theme::FONT_MONO)));
    text.with_highlights(highlights)
        .with_font_family_overrides(code)
}

/// Text whose `links` can be clicked; those to the web show where they lead.
pub fn linked_text(
    id: impl Into<ElementId>,
    text: StyledText,
    links: Vec<(Range<usize>, String)>,
    on_click: impl Fn(&str, &mut Window, &mut App) + 'static,
) -> InteractiveText {
    let (ranges, targets): (Vec<_>, Vec<_>) = links.iter().cloned().unzip();
    InteractiveText::new(id, text)
        .on_click(ranges, move |ix, window, cx| {
            on_click(&targets[ix], window, cx);
        })
        .tooltip(move |at, _, cx| {
            let link = links.iter().find(|(range, _)| range.contains(&at));
            let url = link.and_then(|(_, target)| web_url(target))?;
            Some(url_tooltip(url, cx))
        })
}

struct UrlTooltip {
    url: SharedString,
}

impl Render for UrlTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let selector = self.url.clone();
        let characters: Vec<char> = self.url.chars().collect();
        let rows = characters.chunks(TOOLTIP_COLUMNS);
        div()
            .debug_selector(move || format!("tooltip:{selector}"))
            .flex()
            .flex_col()
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(radius::CHIP))
            .bg(theme::MENU)
            .border_1()
            .border_color(theme::LIP)
            .shadow_md()
            .font_family(theme::FONT_SANS)
            .text_size(px(theme::size::CHROME_SMALL))
            .text_color(theme::INK)
            .children(rows.map(|row| {
                div()
                    .whitespace_nowrap()
                    .child(row.iter().collect::<String>())
            }))
    }
}

/// The whole URL, so that no label can hide where a link leads.
pub fn url_tooltip(url: &str, cx: &mut App) -> AnyView {
    let url = SharedString::from(url.to_owned());
    cx.new(|_| UrlTooltip { url }).into()
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
