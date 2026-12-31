use super::paragraph::inline_code_ranges;
use super::*;

#[test]
fn parses_paragraphs_code_diff_tables_mermaid_html_svg() {
    let text = "Hello `world` at src/lib.rs:12.\n\n```rust\nfn main() {}\n```\n\n```diff\n@@ -1 +1 @@\n-old\n+new\n```\n\n| Name | Count |\n| :--- | ---: |\n| a | 1 |\n\n```mermaid\ngraph TD\nA[Start] -->|go| B(End)\n```\n\n```html\n<p>Hi</p>\n```\n\n```svg\n<svg width=\"10\" height=\"10\"><rect /></svg>\n```";
    let blocks = parse_rich_blocks(text);
    assert!(matches!(blocks[0], RichBlock::Paragraph(_)));
    assert!(matches!(
        blocks[1],
        RichBlock::CodeBlock {
            language: Some(_),
            ..
        }
    ));
    assert!(matches!(blocks[2], RichBlock::DiffBlock { .. }));
    assert!(matches!(blocks[3], RichBlock::TableBlock { .. }));
    assert!(matches!(blocks[4], RichBlock::MermaidBlock { .. }));
    assert!(matches!(blocks[5], RichBlock::InertHtmlBlock { .. }));
    assert!(matches!(blocks[6], RichBlock::InertSvgBlock { .. }));
}

#[test]
fn standalone_diff_and_raw_svg_parse() {
    let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new";
    let blocks = parse_rich_blocks(diff);
    assert_eq!(blocks.len(), 1);
    let RichBlock::DiffBlock { lines } = &blocks[0] else {
        panic!("expected diff block");
    };
    assert!(lines.iter().any(|l| l.kind == DiffLineKind::Addition));
    assert!(lines.iter().any(|l| l.kind == DiffLineKind::Deletion));

    let svg = "<svg width=\"4\" height=\"4\"><rect /></svg>";
    let blocks = parse_rich_blocks(svg);
    assert!(matches!(blocks[0], RichBlock::InertSvgBlock { .. }));
}

#[test]
fn table_alignment_parses() {
    let blocks = parse_rich_blocks("| a | b | c |\n| :--- | :---: | ---: |\n| 1 | 2 | 3 |");
    let RichBlock::TableBlock {
        headers,
        alignments,
        rows,
    } = &blocks[0]
    else {
        panic!("expected table");
    };
    assert_eq!(
        headers,
        &vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]
    );
    assert_eq!(
        alignments,
        &vec![TableAlign::Left, TableAlign::Center, TableAlign::Right]
    );
    assert_eq!(rows.len(), 1);
}

#[test]
fn highlight_handles_multibyte_and_languages() {
    let line = "let s = \"héllo 🚀\"; // ok";
    let tokens = highlight_code_line(Some("rust"), line);
    assert!(tokens.iter().any(|(_, k)| *k == SyntaxTokenKind::Keyword));
    assert!(tokens.iter().any(|(_, k)| *k == SyntaxTokenKind::String));
    assert!(tokens.iter().any(|(_, k)| *k == SyntaxTokenKind::Comment));
    for (range, _) in &tokens {
        assert!(line.is_char_boundary(range.start));
        assert!(line.is_char_boundary(range.end));
    }
    let json = highlight_code_line(Some("json"), "{\"a\": 12, \"b\": true}");
    assert!(json.iter().any(|(_, k)| *k == SyntaxTokenKind::String));
    assert!(json.iter().any(|(_, k)| *k == SyntaxTokenKind::Number));
    let sql = highlight_code_line(Some("sql"), "SELECT * FROM users WHERE id = 1");
    assert!(sql.iter().any(|(_, k)| *k == SyntaxTokenKind::Keyword));
    let py = highlight_code_line(Some("python"), "def f(x): return x # note");
    assert!(py.iter().any(|(_, k)| *k == SyntaxTokenKind::Comment));
}

#[test]
fn mermaid_parser_handles_flow_sequence_state_and_blocks_unsafe() {
    let flow = parse_inert_mermaid("graph TD\nA[Start] -->|go| B(End)").expect("valid");
    let MermaidDiagram::Flowchart { edges, nodes, .. } = flow else {
        panic!("expected flowchart");
    };
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].label.as_deref(), Some("go"));
    assert_eq!(nodes.len(), 2);

    let seq =
        parse_inert_mermaid("sequenceDiagram\nparticipant A as Alice\nA->>B: hi").expect("valid");
    let MermaidDiagram::Sequence { messages, .. } = seq else {
        panic!("expected sequence");
    };
    assert_eq!(messages.len(), 1);

    let state = parse_inert_mermaid("stateDiagram-v2\nIdle --> Busy : start").expect("valid");
    let MermaidDiagram::State { transitions } = state else {
        panic!("expected state");
    };
    assert_eq!(transitions.len(), 1);

    let raw = parse_inert_mermaid("pie title Pets\n\"Dogs\" : 386").expect("valid");
    assert!(matches!(raw, MermaidDiagram::RawInert { .. }));

    assert!(matches!(
        parse_inert_mermaid("graph TD\nclick A href \"javascript:alert(1)\""),
        Err(SanitizeViolation::DangerousUriScheme(_))
    ));
    assert!(matches!(
        parse_inert_mermaid("graph TD\nA[\"<script>x</script>\"]"),
        Err(SanitizeViolation::ScriptElement)
    ));
}

#[test]
fn inline_code_ranges_do_not_panic() {
    let ranges = inline_code_ranges("a `b 🚀 c` d `unclosed");
    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges[0].end - ranges[0].start, "b 🚀 c".len());
}
