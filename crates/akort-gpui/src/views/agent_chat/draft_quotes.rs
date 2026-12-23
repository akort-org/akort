//! `[quote path:lines @ sha]` markers in a thread draft, shown as chips instead of raw input text.

use super::*;
use crate::theme::radius;

const MARKER_OPEN: &str = "[quote ";

/// `:12`, `:12-40`, ` @ sha` or both: what follows the path in a generated marker.
fn has_location_suffix(inner: &str) -> bool {
    if let Some((path, sha)) = inner.rsplit_once(" @ ") {
        return !path.is_empty()
            && !sha.is_empty()
            && !sha.contains(|c: char| c.is_whitespace() || matches!(c, '[' | ']'));
    }
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    inner.rsplit_once(':').is_some_and(|(path, lines)| {
        let (start, end) = lines.split_once('-').unwrap_or((lines, lines));
        !path.is_empty() && is_number(start) && is_number(end)
    })
}

fn has_balanced_brackets(inner: &str) -> bool {
    let mut depth = 0usize;
    for c in inner.chars() {
        match c {
            '[' => depth += 1,
            ']' if depth == 0 => return false,
            ']' => depth -= 1,
            _ => {}
        }
    }
    depth == 0
}

/// `]` followed by more file name, as in `a]b.rs`, is part of the path.
fn continues_path(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        Some('.') => chars.next().is_some_and(char::is_alphanumeric),
        Some(c) => c.is_alphanumeric() || matches!(c, '/' | '_' | '-'),
        None => false,
    }
}

/// Byte length of the marker `text` starts with; paths may contain brackets, as in `src/[id].tsx`.
fn marker_len(text: &str) -> Option<usize> {
    let rest = text.strip_prefix(MARKER_OPEN)?;
    let limit = [rest.find('\n'), rest.find(MARKER_OPEN)]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rest.len());
    rest[..limit]
        .match_indices(']')
        .find(|&(at, _)| {
            let inner = &rest[..at];
            has_location_suffix(inner)
                || (has_balanced_brackets(inner) && !continues_path(&rest[at + 1..]))
        })
        .map(|(at, _)| MARKER_OPEN.len() + at + 1)
}

/// Splits a draft into its markers and the text the input shows; a draft without markers is returned verbatim.
pub(crate) fn split_draft(draft: &str) -> (Vec<String>, String) {
    let mut markers = Vec::new();
    let mut body = String::new();
    let mut rest = draft;
    while let Some(start) = rest.find(MARKER_OPEN) {
        let Some(len) = marker_len(&rest[start..]) else {
            let (text, after) = rest.split_at(start + MARKER_OPEN.len());
            body.push_str(text);
            rest = after;
            continue;
        };
        let before = &rest[..start];
        let spaced = before.strip_suffix(' ');
        body.push_str(spaced.unwrap_or(before));
        markers.push(rest[start..start + len].to_owned());
        rest = &rest[start + len..];
        if spaced.is_none() && body.is_empty() {
            rest = rest.strip_prefix(' ').unwrap_or(rest);
        }
    }
    body.push_str(rest);
    (markers, body)
}

fn join_draft(markers: &[String], body: &str) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(markers.len() + 1);
    if !body.is_empty() || markers.is_empty() {
        parts.push(body);
    }
    parts.extend(markers.iter().map(String::as_str));
    parts.join(" ")
}

/// The message a draft sends: its prose, then its quotes, wherever the quotes were inserted.
pub(crate) fn outbound_text(draft: &str) -> String {
    let (markers, body) = split_draft(draft);
    join_draft(&markers, body.trim())
}

/// The complete draft for what the input shows, verbatim: receipts compare it, `outbound_text` sends it.
pub(crate) fn full_draft(session: &DesktopSession, thread_id: &str, input_text: &str) -> String {
    let draft = session.thread_draft(thread_id);
    let (markers, body) = split_draft(&draft);
    if body == input_text {
        return draft;
    }
    join_draft(&markers, input_text)
}

/// The draft after an input edit, and whether a typed or pasted marker must leave the input for the chips.
pub(crate) fn edited_draft(
    session: &DesktopSession,
    thread_id: &str,
    input_text: &str,
) -> (String, bool) {
    let (typed, body) = split_draft(input_text);
    if typed.is_empty() {
        return (full_draft(session, thread_id, input_text), false);
    }
    let (mut markers, _) = split_draft(&session.thread_draft(thread_id));
    markers.extend(typed);
    (join_draft(&markers, &body), true)
}

fn marker_location(marker: &str) -> &str {
    let inner = marker.strip_prefix(MARKER_OPEN).unwrap_or(marker);
    let inner = inner.strip_suffix(']').unwrap_or(inner);
    inner
        .rsplit_once(" @ ")
        .map_or(inner, |(location, _)| location)
}

pub(crate) fn render_quote_chips(
    session: &DesktopSession,
    thread_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let (markers, _) = split_draft(&session.thread_draft(thread_id));
    if markers.is_empty() {
        return None;
    }
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .w_full()
        .min_w_0()
        .gap(px(6.0));
    for (idx, marker) in markers.iter().enumerate() {
        let tid = thread_id.to_owned();
        row = row.child(
            div()
                .id(SharedString::from(format!("draft-quote-{thread_id}-{idx}")))
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .max_w_full()
                .gap(px(6.0))
                .h(px(26.0))
                .pl(px(8.0))
                .pr(px(4.0))
                .rounded(px(radius::BTN))
                .bg(theme::TINT)
                .border_1()
                .border_color(theme::BORDER_PRIMARY)
                .tooltip(components::text_tooltip(marker.clone()))
                .child(components::icon("quote", 12.0, theme::WAITING_DOT))
                .child(
                    components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::BODY,
                        marker_location(marker).to_owned(),
                    )
                    .min_w_0()
                    .truncate(),
                )
                .child(
                    components::icon_button(
                        SharedString::from(format!("draft-quote-rm-{thread_id}-{idx}")),
                        "x",
                        false,
                    )
                    .size(px(18.0))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        let (mut markers, body) = split_draft(&s.thread_draft(&tid));
                        if idx < markers.len() {
                            markers.remove(idx);
                            s.set_thread_draft(&tid, join_draft(&markers, &body), cx);
                            cx.notify();
                        }
                    })),
                ),
        );
    }
    Some(row.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "[quote src/tx.rs:84-112 @ deadbeef]";
    const B: &str = "[quote src/b.rs:4]";

    #[test]
    fn drafts_round_trip_through_chips_without_losing_text() {
        for draft in [
            "",
            "plain text ",
            "/clear ",
            "unfinished [quote src/tx",
            "[quote broken\nline] stays",
            A,
            &format!("{A} {B}"),
            &format!("fix this {A}"),
            &format!("fix  {A} {B}"),
        ] {
            let (markers, body) = split_draft(draft);
            assert_eq!(join_draft(&markers, &body), draft, "{draft:?}");
        }
        let (markers, body) = split_draft(&format!("fix this {A} {B}"));
        assert_eq!(
            (markers, body.as_str()),
            (vec![A.to_owned(), B.to_owned()], "fix this")
        );
        assert_eq!(split_draft(&format!("{A} then")).1, "then");
        assert_eq!(split_draft("unfinished [quote src/tx").0.len(), 0);
    }

    #[test]
    fn markers_keep_bracketed_paths_whole() {
        for marker in [
            "[quote src/[id].tsx:3 @ deadbeef]",
            "[quote src/[id].tsx:3-9]",
            "[quote src/[id].tsx @ deadbeef]",
            "[quote src/[id].tsx]",
            "[quote app/[[...slug]]/[id]/page.tsx:12 @ deadbeef]",
            "[quote app/[id]]",
            "[quote src/a]b.rs:4 @ deadbeef]",
            "[quote src/[id.rs:4 @ deadbeef]",
        ] {
            for (draft, body) in [
                (marker.to_owned(), ""),
                (format!("why {marker}"), "why"),
                (format!("{marker} why"), "why"),
                (format!("why {marker}, then"), "why, then"),
                (format!("why {B} {marker} see x[0]"), "why see x[0]"),
            ] {
                let (markers, text) = split_draft(&draft);
                assert_eq!(text, body, "{draft:?}");
                assert_eq!(markers.last().map(String::as_str), Some(marker));
                assert_eq!(
                    split_draft(&join_draft(&markers, &text)),
                    (markers, text),
                    "{draft:?}"
                );
            }
        }
        let (markers, body) = split_draft(&format!("unfinished [quote src/x {B}"));
        assert_eq!(
            (markers, body.as_str()),
            (vec![B.to_owned()], "unfinished [quote src/x")
        );
    }

    #[test]
    fn outbound_order_does_not_depend_on_where_the_quote_was_inserted() {
        for draft in [
            format!("{A} fix this"),
            format!("fix this {A}"),
            format!("fix {A} this"),
            format!("  fix this  {A}"),
        ] {
            assert_eq!(outbound_text(&draft), format!("fix this {A}"), "{draft:?}");
        }
        assert_eq!(outbound_text(&format!("{A} /clear")), format!("/clear {A}"));
        assert_eq!(outbound_text("  plain "), "plain");
    }

    #[test]
    fn chip_shows_the_location_only() {
        assert_eq!(
            marker_location("[quote src/[id].tsx:3 @ deadbeef]"),
            "src/[id].tsx:3"
        );
        assert_eq!(marker_location("[quote app/[id]]"), "app/[id]");
        assert_eq!(marker_location(A), "src/tx.rs:84-112");
        assert_eq!(marker_location(B), "src/b.rs:4");
    }
}
