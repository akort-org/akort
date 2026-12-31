use super::*;

fn fence(language: &str) -> Carry {
    Carry {
        open: Open::Fence {
            ticks: 3,
            language: Some(language.to_owned()),
            opener: "row-1".into(),
        },
        joint: Joint::LineBreak,
    }
}

fn edges(is_cut_above: bool, is_cut_below: bool) -> Edges {
    Edges {
        is_cut_above,
        is_cut_below,
    }
}

#[test]
fn code_is_cut_where_it_goes_on() {
    let first = prepare_rich_message(BodyText {
        goes_on: true,
        ..BodyText::from("Look:\n```rust\nlet a = 1;\n")
    });
    let [_, PreparedRichBlock::Code(code)] = &first.blocks[..] else {
        panic!("expected words and code");
    };
    assert_eq!(code.edges, edges(false, true));
    let carry = fence("rust");
    let last = prepare_rich_message(BodyText {
        moved: "let b",
        carry: &carry,
        ..BodyText::from(" = 2;\n```\nafter")
    });
    let [PreparedRichBlock::Code(code), _] = &last.blocks[..] else {
        panic!("expected code and words");
    };
    assert_eq!(code.edges, edges(true, false));
    assert_eq!(code.source, "let b = 2;");
    assert_eq!(code.language.as_deref(), Some("rust"));
}

#[test]
fn a_table_goes_on_without_a_second_head() {
    let carry = Carry {
        open: Open::Table {
            columns: vec![TableAlign::Left, TableAlign::Right],
        },
        joint: Joint::LineBreak,
    };
    let message = prepare_rich_message(BodyText {
        carry: &carry,
        ..BodyText::from("| 1 | 2 |")
    });
    let [PreparedRichBlock::Table(table)] = &message.blocks[..] else {
        panic!("expected a table");
    };
    assert!(table.headers.is_empty() && table.rows.len() == 1);
    assert_eq!(table.edges, edges(true, false));
}

#[test]
fn a_picture_is_drawn_once_and_only_when_it_is_whole() {
    let opening = BodyText {
        goes_on: true,
        ..BodyText::from("```mermaid\ngraph TD\n")
    };
    let half = prepare_rich_message(opening);
    assert!(matches!(&half.blocks[..], [PreparedRichBlock::Code(_)]));
    let alone = prepare_rich_message("```mermaid\ngraph TD\n");
    assert!(matches!(&alone.blocks[..], [PreparedRichBlock::Code(_)]));
    let source = SharedString::from("graph TD\r\nA --> B");
    let whole = prepare_rich_message(BodyText {
        picture: Some(&source),
        ..opening
    });
    assert!(matches!(
        &whole.blocks[..],
        [PreparedRichBlock::MermaidOk(_)]
    ));

    let carry = fence("mermaid");
    let later = |own| {
        prepare_rich_message(BodyText {
            carry: &carry,
            is_drawn_above: true,
            ..BodyText::from(own)
        })
    };
    let inside = later("A --> B\n");
    assert!(inside.blocks.is_empty() && inside.plain().is_none());
    assert_eq!(later("A --> B\n```\nafter").blocks.len(), 1);
}

#[test]
fn source_is_shown_as_typed() {
    let message = prepare_rich_message(BodyText {
        is_source: true,
        ..BodyText::from("# not **read**")
    });
    assert!(
        message
            .plain()
            .is_some_and(|text| *text == *"# not **read**")
    );
}

#[test]
fn a_prepared_row_serves_only_the_same_row() {
    let carry = fence("rust");
    let body = BodyText {
        moved: "ab",
        carry: &carry,
        ..BodyText::from("c")
    };
    let from = PreparedFrom::from(body);
    assert!(from.is(body));
    assert!(from.is(BodyText {
        moved: "a",
        own: "bc",
        ..body
    }));
    assert!(!from.is(BodyText { own: "d", ..body }));
    assert!(!from.is(BodyText {
        carry: &NOTHING_OPEN,
        ..body
    }));
    assert!(!from.is(BodyText {
        goes_on: true,
        ..body
    }));
}
