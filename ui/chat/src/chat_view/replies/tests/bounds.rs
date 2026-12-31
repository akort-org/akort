//! What a cut cannot keep whole, and that it never moves more than it may.

use akort_ui_kit::markdown::inline;
use gpui::SharedString;

use super::generate::filler;
use super::*;
use crate::agent_chat::rich_text::{Open, RichBlock, read_text};

fn blocks(row: &Row, text: &str) -> Vec<RichBlock> {
    let shown = shown(row, text);
    let reading = read_text(&shown, known(row).0, &SharedString::default(), true);
    reading.parts.into_iter().map(|part| part.block).collect()
}

fn rows_of(name: &str, doc: &str) -> Vec<Row> {
    let texts = split(doc);
    let rows = compute(&texts);
    assert_bytes(name, doc, &texts, &rows);
    rows
}

#[test]
fn a_mark_opened_three_kilobytes_before_the_cut_shows_its_markers() {
    let doc = format!(
        "{}**{}** end",
        filler(ROW - 3_072),
        "word ".repeat(1_200).trim()
    );
    let texts = split(&doc);
    let rows = rows_of("a long mark", &doc);
    let mut shown = String::new();
    for block in rows
        .iter()
        .zip(&texts)
        .flat_map(|(row, text)| blocks(row, text))
    {
        let RichBlock::Paragraph(text) = block else {
            panic!("expected paragraphs");
        };
        let inline = inline(&text);
        assert!(inline.marks.is_empty());
        shown.push_str(&inline.text);
    }
    assert_eq!(shown.matches("**").count(), 2);
}

#[test]
fn a_line_of_five_kilobytes_is_cut_without_losing_a_byte() {
    let long = "é".repeat(2_560);
    let cases = [
        ("code", format!("```rust\n{long}\n```")),
        (
            "a table",
            format!("| a | b |\n|---|---|\n| 1 | {long} |\n| 2 | 3 |"),
        ),
        ("a diff", format!("diff --git a b\n+{long}\n-x")),
        ("a heading", format!("# {long}")),
    ];
    for (name, block) in cases {
        for shift in [30, 1_000, 2_500, 5_000] {
            let doc = format!("{}{block}\n\nafter", filler(ROW - shift));
            let rows = rows_of(name, &doc);
            assert_eq!(rows.len(), 2);
            let texts = split(&doc);
            let last = blocks(&rows[1], texts[1]);
            let RichBlock::Paragraph(after) = last.last().expect("a block") else {
                panic!("{name}: the text after it is no paragraph");
            };
            assert_eq!(&**after, "after", "{name}");
        }
    }
}

#[test]
fn at_most_two_kilobytes_move() {
    let cases = [
        (
            "a head of 3,300 bytes",
            format!("x | {}\n--- | ---\n1 | 2", "y".repeat(3_296)),
            3_310,
        ),
        ("a line of 8 KiB", "z".repeat(ROW), 4_000),
        (
            "a mark that never closes",
            format!("**{}", "word ".repeat(2_000)),
            5_000,
        ),
        ("line ends only", "\r".repeat(ROW), 4_000),
    ];
    for (name, block, shift) in cases {
        let doc = format!("{}{block}\n\nafter", filler(ROW - shift));
        rows_of(name, &doc);
    }
}

#[test]
fn a_carriage_return_at_the_end_of_a_row_moves_along() {
    let table = "| a | b |\r\n|---|---|\r";
    let first = filler(ROW - table.len()) + table;
    let next = "\n| 1 | 2 |\r\n\r\nafter";
    let rows = compute(&[&first, next]);
    let (carry, moved, cut) = known(&rows[1]);
    assert_eq!((moved, cut), (table, next.len()));
    assert_eq!(carry.open, Open::None);
    let blocks = blocks(&rows[1], next);
    let RichBlock::TableBlock { rows: cells, .. } = &blocks[0] else {
        panic!("expected a table");
    };
    assert_eq!(cells.len(), 1);
    assert_eq!(&*cells[0][1], "2");
    assert_eq!(blocks.len(), 2);
}

#[test]
fn a_table_that_begins_with_the_last_line_moves_when_the_next_row_comes() {
    let head = "| a | b |\n";
    let first = filler(ROW - head.len()) + head;
    let second = format!("|---|---|\n{}", "| 1 | 2 |\n".repeat(818));
    let alone = compute(&[&first]);
    assert_eq!(known(&alone[0]).2, ROW);
    let two = compute(&[&first, &second]);
    assert_eq!(known(&two[0]).0, known(&alone[0]).0);
    assert_eq!(known(&two[0]).2, ROW - head.len());
    assert_eq!(known(&two[1]).1, head);
    let RichBlock::TableBlock { rows, .. } = &blocks(&two[1], &second)[0] else {
        panic!("expected a table");
    };
    assert_eq!(rows.len(), 818);
    let three = compute(&[&first, &second, "| 3 | 4 |\n"]);
    assert!(matches!(known(&three[2]).0.open, Open::Table { .. }));
}

#[test]
fn a_rule_is_not_made_from_the_start_of_a_line() {
    // The line begins just before the first place for a cut, and its only space just behind it.
    let before = "w".repeat(ROW - MAX_MOVED - 3);
    let long = "x".repeat(ROW);
    let doc = format!("{before}\n--- {long}");
    let texts = split(&doc);
    let rows = rows_of("a line like a rule", &doc);
    assert!(!blocks(&rows[0], texts[0]).contains(&RichBlock::Rule));
}

#[test]
fn a_nested_item_keeps_its_depth() {
    // The line before could still be the head of a table, so the row cannot end behind it.
    let start = "a|b\n    ";
    let first = "word ".repeat(ROW)[..ROW - start.len() - 1].to_owned() + " " + start;
    let next = "- nested";
    let rows = compute(&[&first, next]);
    let last = blocks(&rows[1], next).pop();
    assert!(
        matches!(last, Some(RichBlock::Item { depth: 2, .. })),
        "{last:?}"
    );
}

#[test]
fn a_mark_that_never_closed_does_not_hold_the_next_block() {
    let next = format!("- **more words\n{}", "x".repeat(1_000));
    let item = "- **open words\n";
    let first = filler(ROW - MAX_MOVED - 500) + &"w".repeat(MAX_MOVED + 500);
    let first = first[..ROW - item.len() - next.len() - 1].to_owned() + "\n" + item + &next;
    let rows = compute(&[&first, "after"]);
    assert_eq!(known(&rows[0]).2, ROW - next.len());
}
