use super::*;

fn only_block(text: &str) -> PreparedRichBlock {
    let mut blocks = prepare_rich_message(text).blocks;
    assert_eq!(blocks.len(), 1, "{text}");
    blocks.remove(0)
}

#[test]
fn prose_between_rich_blocks_gets_its_own_blocks() {
    let text = "# Title\n- a\n  - b\n> q\n```rust\nlet a = 1;\n```\nafter\n\n| a |\n|---|\n| 1 |";
    let blocks = parse_rich_blocks(text);
    assert!(matches!(&blocks[0], RichBlock::Heading { level: 1, text } if *text == *"Title"));
    assert!(matches!(&blocks[1], RichBlock::Item { depth: 0, .. }));
    assert!(matches!(&blocks[2], RichBlock::Item { depth: 1, .. }));
    assert!(matches!(&blocks[3], RichBlock::Quote(text) if *text == *"q"));
    assert!(matches!(&blocks[4], RichBlock::CodeBlock { .. }));
    assert!(matches!(&blocks[5], RichBlock::Paragraph(text) if *text == *"after"));
    assert!(matches!(&blocks[6], RichBlock::TableBlock { rows, .. } if rows.len() == 1));
    assert_eq!(blocks.len(), 7);
}

#[test]
fn only_words_in_one_paragraph_are_plain() {
    let is_plain = |text: &str| prepare_rich_message(text).plain().is_some();
    assert!(is_plain(
        "Plain words, 2 * 3 and snake_case.\nA second line."
    ));
    for text in [
        "# Title",
        "- item",
        "**bold**",
        "[a](https://b)",
        "https://b",
        "See src/main.rs:12",
        "See ui/a.akd",
        "one\n\ntwo",
    ] {
        assert!(!is_plain(text), "{text}");
    }
}

#[test]
fn highlights_of_code_stand_at_bytes_of_the_whole_block() {
    let message = "Look:\r\n```rust\r\nlet é = 1;\r\n\r\nlet b = \"ü\";\r\n```";
    let blocks = prepare_rich_message(message).blocks;
    let PreparedRichBlock::Code(code) = &blocks[1] else {
        panic!("expected code");
    };
    assert_eq!(&*code.code, "let é = 1;\n\nlet b = \"ü\";");
    assert_eq!(code.source, "let é = 1;\r\n\r\nlet b = \"ü\";");
    let words = code.tokens.iter();
    let words: Vec<&str> = words.map(|(range, _)| &code.code[range.clone()]).collect();
    assert_eq!(words, ["let", "1", "let", "\"ü\""]);
    let b = code.code.find('b').expect("shown");
    assert!(message[code.code.source_of(b)..].starts_with("b ="));
}

#[test]
fn a_diff_is_one_text_with_stretches_of_lines() {
    let text = "```diff\n@@ -1 +1 @@\n-a\n-b\n+c\n d\n```";
    let PreparedRichBlock::Diff(diff) = only_block(text) else {
        panic!("expected a diff");
    };
    assert_eq!(&*diff.text, "@@ -1 +1 @@\n-a\n-b\n+c\n d");
    assert_eq!(diff.source, "@@ -1 +1 @@\n-a\n-b\n+c\n d");
    let stretches = diff.stretches.iter();
    let stretches: Vec<_> = stretches
        .map(|s| (s.kind, s.lines.clone(), &diff.text[s.bytes.clone()]))
        .collect();
    assert_eq!(
        stretches,
        [
            (DiffLineKind::Hunk, 0..1, "@@ -1 +1 @@"),
            (DiffLineKind::Deletion, 1..3, "-a\n-b"),
            (DiffLineKind::Addition, 3..4, "+c"),
            (DiffLineKind::Context, 4..5, " d"),
        ]
    );
}

#[test]
fn a_fence_that_opens_another_does_not_close_the_first() {
    let PreparedRichBlock::Code(code) = only_block("```\n```rust\nx\n```") else {
        panic!("expected code");
    };
    assert_eq!(&*code.code, "```rust\nx");
    let PreparedRichBlock::Code(empty) = only_block("```\n```") else {
        panic!("expected code");
    };
    assert!(empty.code.is_empty() && empty.source.is_empty());
}
