//! Prose that goes on from another text, and the places where a block may be cut.

use super::*;

fn paragraph(raw: &str) -> SourceText {
    raw.into()
}

fn resumed(open: OpenProse, text: &str) -> (Option<Block>, Vec<Block>) {
    let mut prose = Prose::resume(open);
    lines(text).for_each(|line| prose.push(line));
    let blocks = prose.take();
    (prose.take_resumed(), blocks)
}

#[test]
fn a_resumed_block_goes_on_without_a_second_marker() {
    let (first, rest) = resumed(OpenProse::Item { depth: 2 }, "more\nwords\n- next");
    let Some(Block::Item {
        depth,
        marker,
        text,
    }) = first
    else {
        panic!("expected the rest of an item");
    };
    assert_eq!((depth, &*marker, &*text), (2, "", "more\nwords"));
    assert!(matches!(&rest[..], [Block::Item { depth: 0, .. }]));
}

#[test]
fn a_block_that_does_not_go_on_leaves_nothing() {
    for open in [
        OpenProse::Paragraph,
        OpenProse::Item { depth: 1 },
        OpenProse::Quote { empty: 1 },
    ] {
        let (first, rest) = resumed(open, "\nafter");
        assert_eq!(first, None, "{open:?}");
        assert_eq!(rest.len(), 1);
    }
}

#[test]
fn empty_lines_of_a_quote_count_across_two_texts() {
    let mut prose = Prose::new(LineBreaks::Kept);
    lines("> a\n>\n").for_each(|line| prose.push(line));
    let open = prose.open().expect("an open quote");
    assert_eq!(open, OpenProse::Quote { empty: 1 });
    let (first, _) = resumed(open, ">\n> b");
    assert!(matches!(first, Some(Block::Quote(text)) if *text == *"\n\nb"));
}

#[test]
fn neither_side_of_a_cut_line_loses_a_space() {
    let mut prose = Prose::new(LineBreaks::Kept);
    for line in lines("- one ") {
        prose.push_unfinished(line);
    }
    let open = prose.open().expect("an open item");
    assert!(matches!(&prose.take()[..], [Block::Item { text, .. }] if **text == *"one "));
    let mut prose = Prose::resume(open);
    for line in lines(" - two") {
        prose.push_rest(line);
    }
    assert!(prose.take().is_empty());
    let rest = prose.take_resumed();
    assert!(matches!(rest, Some(Block::Item { text, .. }) if *text == *" - two"));
}

#[test]
fn the_places_of_marks_are_the_outermost_ones() {
    let places = mark_places(&paragraph("a **b *c* d** `e` [f g](https://h.i) 2 * 3"));
    assert_eq!(places.closed, [2..13, 14..17, 18..36]);
    assert_eq!(places.open, None);
}

#[test]
fn a_mark_that_more_text_could_close_is_open() {
    for (raw, open) in [
        ("a **b c", Some(2)),
        ("a `b **c** d", Some(2)),
        ("a _b c", Some(2)),
        ("a [b c", Some(2)),
        ("a [b c]", Some(2)),
        ("a [b c](https://d", Some(2)),
        ("a [b] c", None),
        ("a [b](c\nd", None),
        ("a * b ** c", None),
        ("snake_case and 2*3", None),
    ] {
        assert_eq!(mark_places(&paragraph(raw)).open, open, "{raw:?}");
    }
}
