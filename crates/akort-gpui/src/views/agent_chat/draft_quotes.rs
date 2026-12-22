//! `[quote path:lines @ sha]` markers in a thread draft, shown as chips instead of raw input text.

use super::*;
use crate::theme::radius;

const MARKER_OPEN: &str = "[quote ";

/// Splits a draft into its markers and the text the input shows; a draft without markers is returned verbatim.
pub(crate) fn split_draft(draft: &str) -> (Vec<String>, String) {
    let mut markers = Vec::new();
    let mut body = String::new();
    let mut rest = draft;
    while let Some(start) = rest.find(MARKER_OPEN) {
        let Some(len) = rest[start..].find([']', '\n']) else {
            break;
        };
        let end = start + len;
        if rest.as_bytes()[end] != b']' {
            body.push_str(&rest[..end]);
            rest = &rest[end..];
            continue;
        }
        let before = &rest[..start];
        let spaced = before.strip_suffix(' ');
        body.push_str(spaced.unwrap_or(before));
        markers.push(rest[start..=end].to_owned());
        rest = &rest[end + 1..];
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

/// The complete message for what the input currently shows: typed text plus the draft's quote chips.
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
    let inner = marker.trim_start_matches(MARKER_OPEN).trim_end_matches(']');
    inner.split(" @ ").next().unwrap_or(inner)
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
    fn chip_shows_the_location_only() {
        assert_eq!(marker_location(A), "src/tx.rs:84-112");
        assert_eq!(marker_location(B), "src/b.rs:4");
    }
}
