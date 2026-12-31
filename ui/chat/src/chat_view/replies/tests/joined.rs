//! The rows of a reply, put together by their joints, read like the reply in one piece.

use akort_ui_kit::markdown::{MarkKind, SourceText, inline};
use gpui::SharedString;

use super::generate::{Generator, filler};
use super::*;
use crate::agent_chat::rich_text::{Joint, NOTHING_OPEN, RichBlock, RichPart, read_text};

#[derive(Debug, PartialEq, Eq)]
struct Whole {
    kind: String,
    lines: Vec<String>,
    marks: Vec<(MarkKind, String)>,
}

fn whole(part: &RichPart, is_empty: bool) -> Whole {
    let mut marks = Vec::new();
    let mut lines_of = |text: &SourceText| {
        let inline = inline(text);
        let found = inline.marks.iter();
        marks.extend(found.map(|m| (m.kind.clone(), inline.text[m.range.clone()].to_owned())));
        text.split('\n').map(str::to_owned).collect::<Vec<_>>()
    };
    let (kind, lines) = match &part.block {
        RichBlock::Paragraph(text) => ("paragraph".to_owned(), lines_of(text)),
        RichBlock::Heading { level, text } => (format!("heading {level}"), lines_of(text)),
        RichBlock::Item { depth, text, .. } => (format!("item {depth}"), lines_of(text)),
        RichBlock::Quote(text) => ("quote".to_owned(), lines_of(text)),
        RichBlock::Rule => ("rule".to_owned(), Vec::new()),
        RichBlock::CodeBlock { code, .. } if is_empty && code.is_empty() => {
            ("code".to_owned(), Vec::new())
        }
        RichBlock::CodeBlock { code, .. } => {
            let lines = code.split('\n').map(str::to_owned);
            ("code".to_owned(), lines.collect())
        }
        RichBlock::DiffBlock { lines } => {
            let lines = lines.iter().map(|l| format!("{:?} {}", l.kind, l.text));
            ("diff".to_owned(), lines.collect())
        }
        RichBlock::TableBlock {
            alignments, rows, ..
        } => {
            let rows = rows.iter().map(|cells| {
                let cells: Vec<&str> = cells.iter().map(|cell| &**cell).collect();
                cells.join("\u{1f}")
            });
            (format!("table {alignments:?}"), rows.collect())
        }
        other => panic!("a picture is not generated: {other:?}"),
    };
    Whole { kind, lines, marks }
}

/// What the first part of a block says for all of them.
fn first_words(part: &RichPart) -> String {
    match &part.block {
        RichBlock::Item { marker, .. } => marker.clone(),
        RichBlock::CodeBlock { language, .. } => language.clone().unwrap_or_default(),
        RichBlock::TableBlock { headers, .. } => {
            let headers: Vec<&str> = headers.iter().map(|header| &**header).collect();
            headers.join("|")
        }
        _ => String::new(),
    }
}

fn join(rows: &[Row], texts: &[&str]) -> Vec<(String, Whole)> {
    let mut joined: Vec<(String, Whole)> = Vec::new();
    for (row, text) in rows.iter().zip(texts) {
        let shown = shown(row, text);
        let opener = SharedString::default();
        let reading = read_text(&shown, known(row).0, &opener, true);
        for part in &reading.parts {
            let is = whole(part, part.source.start == shown.len());
            let last = joined.last_mut().filter(|(_, last)| last.kind == is.kind);
            let Some((joint, (_, last))) = part.joint.zip(last) else {
                joined.push((first_words(part), is));
                continue;
            };
            let mut lines = is.lines.into_iter();
            if joint == Joint::MidLine
                && let Some(end) = last.lines.last_mut()
            {
                end.push_str(&lines.next().unwrap_or_default());
            }
            last.lines.extend(lines);
            last.marks.extend(is.marks);
        }
    }
    joined
}

fn assert_joined(name: &str, doc: &str) {
    let texts = split(doc);
    let rows = compute(&texts);
    assert_bytes(name, doc, &texts, &rows);
    let opener = SharedString::default();
    let reading = read_text(doc, &NOTHING_OPEN, &opener, false);
    let parts = reading.parts.iter();
    let want: Vec<_> = parts
        .map(|part| {
            let is_empty = part.source.start == doc.len();
            (first_words(part), whole(part, is_empty))
        })
        .collect();
    let got = join(&rows, &texts);
    if let Some((got, want)) = got.iter().zip(&want).find(|(got, want)| got != want) {
        panic!("{name}\n got {got:?}\nwant {want:?}");
    }
    assert_eq!(got.len(), want.len(), "{name}");
}

/// Runs `check` for each number below `end` on all cores, as an unoptimized build is slow.
fn in_parallel(end: usize, check: impl Fn(usize) + Sync) {
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    std::thread::scope(|scope| {
        for first in 0..threads {
            let check = &check;
            scope.spawn(move || (first..end).step_by(threads).for_each(check));
        }
    });
}

#[test]
fn a_reply_cut_at_every_place_reads_like_the_whole() {
    in_parallel(ROW, |shift| {
        let mut generator = Generator::new(shift / 16, false);
        let blocks = 2 + generator.below(4);
        let reply = generator.reply(blocks);
        let doc = generator.with_line_ends(&(filler(shift) + &reply));
        assert_joined(&format!("shift {shift}"), &doc);
    });
}

#[test]
fn no_byte_of_a_hostile_reply_is_missing_or_doubled() {
    in_parallel(600, |seed| {
        let mut generator = Generator::new(seed, true);
        let blocks = 3 + generator.below(6);
        let reply = generator.reply(blocks);
        let doc = generator.with_line_ends(&(filler(seed * 13) + &reply));
        let texts = split(&doc);
        assert_bytes(&format!("seed {seed}"), &doc, &texts, &compute(&texts));
    });
}

#[test]
fn a_fence_over_seventy_rows_stays_one_block() {
    let line = "let words = \"# no heading\"; // - no item\n";
    let code = line.repeat(70 * ROW / line.len());
    let doc = format!("Before\n\n```rust\n{code}```\n\nAfter **all**");
    let texts = split(&doc);
    assert!(texts.len() >= 70);
    let joined = join(&compute(&texts), &texts);
    let kinds: Vec<&str> = joined.iter().map(|(_, whole)| &*whole.kind).collect();
    assert_eq!(kinds, ["paragraph", "code", "paragraph"]);
    assert_eq!(joined[1].1.lines.len(), code.lines().count());
    assert_eq!(joined[2].1.lines, ["After **all**"]);
    assert_joined("seventy rows", &doc);
}

#[test]
fn quotes_keep_their_empty_lines_across_a_cut() {
    let quote = "> a\n>\n>\n> b\n>\n> c\n";
    for shift in 0..quote.len() + 2 {
        let doc = filler(ROW - shift) + quote + "\nafter" + &" tail".repeat(ROW);
        assert_joined(&format!("shift {shift}"), &doc);
    }
}

#[test]
fn a_table_whose_first_row_ends_at_any_byte_is_whole() {
    for end in ["\n", "\r\n", "\r"] {
        let table = [
            "| a | b |",
            "|---|---|",
            "| 1 | 2 |",
            "| 3 | 4 |",
            "",
            "after",
        ]
        .join(end);
        for shift in 1..table.len() {
            let doc = filler(ROW - shift) + &table + &" tail".repeat(ROW);
            assert_joined(&format!("{end:?}, shift {shift}"), &doc);
        }
    }
}

#[test]
fn a_long_table_head_is_kept_with_the_line_under_it() {
    let head = format!("x | {}", "y".repeat(1_196));
    let under = format!("--- | {}", "-".repeat(834));
    let tail = " tail".repeat(ROW);
    for shift in (1..head.len() + under.len() + 2).step_by(23) {
        let doc = filler(ROW - shift) + &format!("{head}\n{under}\n1 | 2\n\nafter{tail}");
        assert_joined(&format!("shift {shift}"), &doc);
    }
}

#[test]
fn a_piece_from_the_middle_of_a_line_is_never_a_block_of_its_own() {
    // Only one space is near the end of the row, right before what looks like an item.
    let long = "x".repeat(ROW - 100);
    let doc = format!("{long} - no item\n{}", "y ".repeat(ROW));
    let texts = split(&doc);
    let rows = compute(&texts);
    assert_bytes("mid line", &doc, &texts, &rows);
    assert_joined("mid line", doc.trim_end());
}
